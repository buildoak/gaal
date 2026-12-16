//! Large active rollouts can span gigabytes. Replaying just the open task
//! keeps its prompt mirrors, native completions and tool results together.
//! A checkpoint is an optimization only: any ambiguous boundary falls back to
//! the canonical full parser. Compressed sources are never byte-seeked.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::discovery::DiscoveredSession;
use crate::error::GaalError;
use crate::parser::{
    codex::{parse_checked_snapshot, SnapshotHints},
    facts::{extract_parsed_session, extract_session_with_turn_offset},
    Engine, EventKind, ParsedSession, SessionEvent,
};
use crate::source::{is_compressed, open_jsonl};

const REPLAY_THRESHOLD: u64 = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Checkpoint {
    offset: u64,
    crc32: u32,
    committed_end: u64,
    committed_crc32: u32,
    // Aggregate counters and metadata only. No prompts, commands or replies.
    prefix: ParsedSession,
    facts: usize,
    last_fact_id: i64,
    usage: HashSet<String>,
    identities: HashSet<String>,
    fork_baseline: Option<i64>,
}

pub(super) struct Snapshot {
    pub malformed_rows: usize,
    pub parsed: ParsedSession,
    pub keep_through: Option<i64>,
    pub next: Option<Checkpoint>,
}

impl Checkpoint {
    // Cover the mutable task too. If it was rewritten in place before an
    // append, a full replacement must remove any disappeared native turn IDs.
    pub fn seal(&mut self, path: &Path, end: u64) -> io::Result<()> {
        self.committed_crc32 = checksum(path, end, Some(self))?;
        self.committed_end = end;
        Ok(())
    }

    pub fn record_boundary(&mut self, conn: &Connection, id: &str) -> Result<(), GaalError> {
        self.last_fact_id = conn.query_row(
            "SELECT id FROM facts WHERE session_id=?1 ORDER BY id LIMIT 1 OFFSET ?2",
            rusqlite::params![id, self.facts - 1],
            |r| r.get(0),
        )?;
        Ok(())
    }

    fn valid(
        &self,
        conn: &Connection,
        session: &DiscoveredSession,
        end: u64,
    ) -> Result<bool, GaalError> {
        if self.offset >= self.committed_end
            || self.committed_end > end
            || self.facts == 0
            || self.last_fact_id <= 0
        {
            return Ok(false);
        }
        let matches: bool = conn.query_row(
            "SELECT count(*)=?3 AND max(id)=?2 FROM facts WHERE session_id=?1 AND id<=?2",
            rusqlite::params![session.id, self.last_fact_id, self.facts],
            |r| r.get(0),
        )?;
        Ok(matches && checksum(&session.path, self.committed_end, None)? == self.committed_crc32)
    }

    fn merge(&self, parsed: &mut ParsedSession) {
        let old = &self.prefix;
        // The canonical parser chooses the first observed session metadata.
        // Individual model changes are retained separately in codex_turns.
        let mut meta = old.meta.clone();
        meta.model = meta.model.or_else(|| parsed.meta.model.take());
        meta.cwd = meta.cwd.or_else(|| parsed.meta.cwd.take());
        parsed.meta = meta;
        parsed.total_tools += old.total_tools;
        parsed.total_input_tokens += old.total_input_tokens;
        parsed.total_output_tokens += old.total_output_tokens;
        parsed.cache_read_tokens += old.cache_read_tokens;
        parsed.cache_creation_tokens += old.cache_creation_tokens;
        parsed.reasoning_tokens += old.reasoning_tokens;
        parsed.peak_context = old.peak_context.max(parsed.peak_context);
        parsed.exit_signal = parsed
            .exit_signal
            .take()
            .or_else(|| old.exit_signal.clone());
        parsed.ended_at = parsed.ended_at.take().or_else(|| old.ended_at.clone());
        parsed.last_event_at = parsed
            .last_event_at
            .take()
            .or_else(|| old.last_event_at.clone());
        parsed.session_summary = old
            .session_summary
            .clone()
            .or_else(|| parsed.session_summary.take());
    }
}

/// Check all bytes in the immutable prefix. Size and inode alone also match an
/// in-place rewrite followed by growth. The fast checksum avoids reparsing JSON.
fn checksum(path: &Path, end: u64, old: Option<&Checkpoint>) -> io::Result<u32> {
    let mut file = File::open(path)?;
    let (start, crc) = old.map_or((0, 0), |cp| (cp.offset, cp.crc32));
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = end - start;
    let mut buffer = vec![0; 128 * 1024];
    let mut hash = crc32fast::Hasher::new_with_initial(crc);
    while bytes > 0 {
        let n = bytes.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        hash.update(&buffer[..n]);
        bytes -= n as u64;
    }
    Ok(hash.finalize())
}

fn identity(kind: &EventKind) -> Option<&str> {
    match kind {
        EventKind::CodexTurn(turn) => Some(&turn.turn_id),
        EventKind::CommandExecution { execution, .. } => Some(&execution.id),
        EventKind::ToolUse(tool) | EventKind::ObservedTool(tool, _) => Some(&tool.id),
        EventKind::ToolResult { tool_use_id, .. } => Some(tool_use_id),
        _ => None,
    }
}

fn crosses_boundary(events: &[SessionEvent], identities: &HashSet<String>) -> bool {
    events.iter().any(|e| {
        identity(&e.kind).is_some_and(|id| identities.contains(id))
            || match &e.kind {
                EventKind::CommandExecution { execution, .. } => execution
                    .turn_id
                    .as_ref()
                    .is_none_or(|id| identities.contains(id)),
                EventKind::ObservedTool(_, turn_id) => {
                    turn_id.as_ref().is_none_or(|id| identities.contains(id))
                }
                _ => false,
            }
    })
}

fn prepare_tail(events: &mut [SessionEvent], checkpoint: &Checkpoint) {
    // A repeated token_count may be the first item in the next task. Preserve
    // its timestamp but contribute no usage already counted by the prefix.
    for event in events {
        if let EventKind::Usage {
            dedup_key: Some(key),
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
            reasoning_tokens,
        } = &mut event.kind
        {
            if checkpoint.usage.contains(key) {
                *input_tokens = 0;
                *output_tokens = 0;
                *cache_read_input_tokens = 0;
                *cache_creation_input_tokens = 0;
                *reasoning_tokens = 0;
            }
        }
    }
}

// A task_started event and its subsequent turn_context each emit a native
// turn event. Context preceding task_started cannot be recovered by a seek.
fn has_turn_context(events: &[SessionEvent], id: &str) -> bool {
    let mut seen = 0;
    for event in events {
        match &event.kind {
            EventKind::CodexTurn(turn) if turn.turn_id == id => seen += 1,
            EventKind::CodexTurn(_) => return false,
            EventKind::Meta { model, .. } => return seen >= 2 && model.is_some(),
            _ => {}
        }
    }
    false
}

fn checkpoint(
    path: &Path,
    events: &[SessionEvent],
    hints: &SnapshotHints,
    previous: Option<Checkpoint>,
) -> Result<Option<Checkpoint>, GaalError> {
    let starts = &hints.starts;
    let Some((offset, id)) = starts.last() else {
        return Ok(previous);
    };
    if previous.as_ref().is_some_and(|old| *offset <= old.offset) {
        return Ok(previous);
    }
    let Some(split) = events
        .iter()
        .position(|e| matches!(&e.kind, EventKind::CodexTurn(t) if &t.turn_id == id))
    else {
        return Ok(previous);
    };
    let (before, after) = events.split_at(split);
    // A fresh native task after a completed task, with its own turn context.
    // Missing context and reused turn IDs are deliberately handled by full replay.
    if !matches!(before.first().map(|event| &event.kind),
        Some(EventKind::Meta { session_id: Some(native), .. }) if !native.is_empty())
        || starts.iter().filter(|(_, turn)| turn == id).count() != 1
        || !before
            .iter()
            .rev()
            .take_while(|e| !matches!(e.kind, EventKind::CodexTurn(_)))
            .any(|e| matches!(e.kind, EventKind::StopSignal { .. }))
        || !has_turn_context(after, id)
    {
        return Ok(previous);
    }
    let mut identities = previous
        .as_ref()
        .map(|p| p.identities.clone())
        .unwrap_or_default();
    identities.extend(
        before
            .iter()
            .filter_map(|e| identity(&e.kind).map(str::to_owned)),
    );
    if crosses_boundary(after, &identities) {
        return Ok(previous);
    }
    let mut usage = previous
        .as_ref()
        .map(|p| p.usage.clone())
        .unwrap_or_default();
    for event in before {
        if let EventKind::Usage {
            dedup_key: Some(key),
            ..
        } = &event.kind
        {
            usage.insert(key.clone());
        }
    }
    let initial_turns = previous.as_ref().map_or(0, |old| old.prefix.total_turns);
    let mut prefix = extract_session_with_turn_offset(before, Engine::Codex, path, initial_turns);
    let facts = prefix.facts.len() + previous.as_ref().map_or(0, |old| old.facts);
    if facts == 0 {
        return Ok(previous);
    }
    prefix.facts = Vec::new();
    prefix.codex_turns = Vec::new();
    if let Some(old) = &previous {
        old.merge(&mut prefix);
    }
    Ok(Some(Checkpoint {
        offset: *offset,
        crc32: checksum(path, *offset, previous.as_ref())?,
        committed_end: 0,
        committed_crc32: 0,
        prefix,
        facts,
        last_fact_id: 0,
        usage,
        identities,
        fork_baseline: hints.skipped_fork_baseline_total,
    }))
}

/// Before the source checkpoint existed, Codex setup blocks could be stored
/// as user turns. Never let an empty replacement erase any other evidence.
fn only_legacy_setup(conn: &Connection, discovered: &DiscoveredSession) -> Result<bool, GaalError> {
    let id = &discovered.id;
    let Some(thread) = super::rollout_uuid(&discovered.path) else {
        return Ok(false);
    };
    if super::get_meta(conn, &super::source_key(id))?.is_some() {
        return Ok(false);
    }
    let Some(old) = super::get_session(conn, id)? else {
        return Ok(false);
    };
    if old.total_turns <= 0
        || old.total_tools != 0
        || old.total_input_tokens != 0
        || old.total_output_tokens != 0
        || old.reasoning_tokens != 0
        || old.cache_read_tokens != 0
        || old.cache_creation_tokens != 0
        || old.peak_context != 0
        || conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM codex_turns WHERE session_id=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(false);
    }
    let mut stmt = conn.prepare(
        "SELECT ts, detail, turn_number, fact_type='user_prompt' AND subject IS NULL
            AND detail IS NOT NULL AND exit_code IS NULL AND success IS NULL
         FROM facts WHERE session_id=?1 ORDER BY id",
    )?;
    let mut rows = stmt.query([id])?;
    let mut prompts = Vec::new();
    while let Some(row) = rows.next()? {
        if !row.get::<_, bool>(3)?
            || row.get::<_, Option<i64>>(2)? != Some(prompts.len() as i64 + 1)
        {
            return Ok(false);
        }
        prompts.push((row.get(0)?, row.get(1)?));
    }
    Ok(prompts.len() as i64 == old.total_turns
        && crate::parser::codex::matches_legacy_setup(
            open_jsonl(&discovered.path)?,
            thread,
            old.last_indexed_offset,
            &prompts,
        )?)
}

pub(super) fn read(
    conn: &Connection,
    discovered: &DiscoveredSession,
    end: u64,
    previous: Option<Checkpoint>,
) -> Result<Snapshot, GaalError> {
    let path = &discovered.path;
    if let Some(prior) = previous {
        if prior.valid(conn, discovered, end)? {
            let mut file = File::open(path)?;
            file.seek(SeekFrom::Start(prior.offset))?;
            // The parser needs the thread identity, but not the original child
            // history ordinal: we have already moved past inherited records.
            let header = format!(
                "{}\n",
                serde_json::json!({
                    "type":"session_meta", "payload":{"id":prior.prefix.meta.id}
                })
            );
            let header_len = header.len() as u64;
            let reader = Cursor::new(header).chain(BufReader::new(file.take(end - prior.offset)));
            let mut hints = SnapshotHints {
                skipped_fork_baseline_total: prior.fork_baseline,
                ..Default::default()
            };
            let mut events = parse_checked_snapshot(reader, path, 0, &mut hints)?;
            if hints.malformed == 0
                && hints
                    .starts
                    .first()
                    .is_some_and(|(offset, _)| *offset == header_len)
                && !crosses_boundary(&events, &prior.identities)
            {
                for (offset, _) in &mut hints.starts {
                    *offset = prior.offset + (*offset - header_len);
                }
                prepare_tail(&mut events, &prior);
                let mut parsed = extract_session_with_turn_offset(
                    &events,
                    Engine::Codex,
                    path,
                    prior.prefix.total_turns,
                );
                prior.merge(&mut parsed);
                let keep_through = Some(prior.last_fact_id);
                let next = checkpoint(path, &events, &hints, Some(prior))?;
                return Ok(Snapshot {
                    malformed_rows: 0,
                    parsed,
                    keep_through,
                    next,
                });
            }
        }
    }

    let compressed = is_compressed(path);
    let mut hints = SnapshotHints::default();
    let events = if compressed {
        parse_checked_snapshot(open_jsonl(path)?, path, 0, &mut hints)?
    } else {
        let reader = BufReader::new(File::open(path)?.take(end));
        parse_checked_snapshot(reader, path, 0, &mut hints)?
    };
    if events.is_empty() {
        return Err(GaalError::ParseError(format!(
            "no complete Codex events in {}",
            path.display()
        )));
    }
    let parsed = extract_parsed_session(&events, Engine::Codex, path);
    let malformed = hints.malformed;
    // Equal row counts do not prove an intact replacement. A broken command
    // followed by a different one can leave every aggregate unchanged. Salvage
    // a first import as partial, but never replace a previous snapshot with it.
    if malformed > 0 {
        let replacing: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [&discovered.id],
            |row| row.get(0),
        )?;
        if replacing {
            return Err(GaalError::ParseError(format!(
                "incomplete Codex source for {} would lose indexed evidence ({malformed} malformed rows)",
                discovered.id
            )));
        }
        eprintln!(
            "warning: partial first import of {} ({malformed} malformed Codex rows)",
            discovered.id
        );
    }
    let no_conversation =
        parsed.facts.is_empty() && parsed.total_turns == 0 && parsed.total_tools == 0;
    if no_conversation || end < discovered.file_size {
        // A writer truncating/replacing a rollout can leave a perfectly valid
        // header with the right UUID. Even --force cannot treat it as a reset.
        let loses_evidence: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sessions s WHERE s.id=?1 AND (
                    s.total_turns > ?2 OR s.total_tools > ?3
                    OR (SELECT count(*) FROM facts WHERE session_id=s.id) > ?4
                    OR (SELECT count(*) FROM codex_turns WHERE session_id=s.id) > ?5
                    OR s.total_input_tokens > ?6 OR s.total_output_tokens > ?7
                )
            )",
            rusqlite::params![
                discovered.id,
                parsed.total_turns,
                parsed.total_tools,
                parsed.facts.len(),
                parsed.codex_turns.len(),
                parsed.total_input_tokens,
                parsed.total_output_tokens
            ],
            |row| row.get(0),
        )?;
        if loses_evidence
            && !(no_conversation
                && end == discovered.file_size
                && only_legacy_setup(conn, discovered)?)
        {
            return Err(GaalError::ParseError(format!(
                "incomplete Codex source for {} would lose indexed evidence",
                discovered.id
            )));
        }
    }
    let next = if !compressed && malformed == 0 && end >= REPLAY_THRESHOLD {
        checkpoint(path, &events, &hints, None)?
    } else {
        None
    };
    Ok(Snapshot {
        malformed_rows: malformed,
        parsed,
        keep_through: None,
        next,
    })
}
