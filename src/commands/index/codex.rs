//! A Codex cursor describes an exact snapshot of one rollout. Offsets alone
//! cannot tell an append from an archive move, replacement, or parser upgrade.

mod replay;

use std::fs;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{
    build_full_session_row, get_meta, get_session, insert_facts_batch, mark_codex_search_pending,
    normalize_facts, set_meta, u64_to_i64, upsert_session, DiscoveredSession, Engine, GaalError,
    IndexOutcome, SessionRow,
};
use crate::db::queries::{codex_source_key as source_key, codex_thread_id, store_codex_turns};
use crate::discovery::codex::{rollout_uuid, truncate_codex_id};
use crate::parser::codex_snapshot_len;
use crate::source::is_compressed;

const PARSER_REVISION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodexSourceStamp {
    pub(crate) size: u64,
    pub(crate) modified_ns: u64,
    // A rewrite may deliberately restore mtime. Unix metadata change time
    // still advances in that case and matches the discovery cutoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) changed_ns: Option<u64>,
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

impl CodexSourceStamp {
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        let stat = fs::metadata(path)?;
        #[cfg(unix)]
        let (device, inode, changed_ns) = {
            use std::os::unix::fs::MetadataExt;
            let nanos = i128::from(stat.ctime()) * 1_000_000_000 + i128::from(stat.ctime_nsec());
            (stat.dev(), stat.ino(), nanos.try_into().ok())
        };
        #[cfg(not(unix))]
        let (device, inode, changed_ns) = (0, 0, None);
        let modified = stat
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Self {
            size: stat.len(),
            modified_ns: modified.as_nanos().try_into().unwrap_or(u64::MAX),
            changed_ns,
            device,
            inode,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SourceState {
    revision: u32,
    source: CodexSourceStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair_generation: Option<String>,
    #[serde(default)]
    malformed_rows: usize,
    // Direct imports can lack a UUID-bearing rollout filename. Retain the
    // original thread ID so a path reused by another thread cannot take over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    imported_thread: Option<String>,
    offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay: Option<replay::Checkpoint>,
}

pub(super) fn retry_key(id: &str) -> String {
    format!("codex:retry:{id}")
}

fn prune_key(id: &str) -> String {
    format!("codex:prune:{id}")
}

#[derive(Deserialize)]
struct Pruned {
    before: String,
    during_repair: Option<String>,
}

/// Prune affects facts only. Keep the greatest cutoff in the deletion
/// transaction. A retry may finish restoring an earlier prune, but must
/// respect a newer prune issued while that repair was interrupted.
pub(super) fn remember_prune(conn: &Connection, before: &str) -> Result<(), GaalError> {
    let pending = super::repair::pending_force(conn)?;
    conn.execute(
        "INSERT INTO meta(key,value,updated_at)
         SELECT 'codex:prune:' || s.id, json_object('before',?1,'during_repair',?2), unixepoch()
         FROM sessions s WHERE s.engine='codex' AND (
             EXISTS (SELECT 1 FROM facts f WHERE f.session_id=s.id AND f.ts < ?1)
             OR EXISTS (SELECT 1 FROM meta WHERE key='codex:prune:' || s.id)
         )
         ON CONFLICT(key) DO UPDATE SET
             value=json_object('before',max(json_extract(meta.value,'$.before'),?1),'during_repair',?2),
             updated_at=excluded.updated_at",
        rusqlite::params![before, pending],
    )?;
    Ok(())
}

/// An unchanged incomplete source need not be scanned every tick. Its stamp
/// is deliberately unavailable as a claim of coverage (indexed_codex_stamp).
pub(super) fn already_scanned(
    conn: &Connection,
    discovered: &DiscoveredSession,
    existing: &SessionRow,
    generation: Option<&str>,
) -> Result<bool, GaalError> {
    let state = get_meta(conn, &source_key(&discovered.id))?
        .and_then(|s| serde_json::from_str::<SourceState>(&s).ok());
    let Some(state) = state else { return Ok(false) };
    Ok(state.revision == PARSER_REVISION
        && generation.is_none_or(|token| state.repair_generation.as_deref() == Some(token))
        && Some(state.offset) == u64::try_from(existing.last_indexed_offset).ok()
        && state.source == CodexSourceStamp::read(&discovered.path)?)
}

pub(super) fn known_source(row: &SessionRow) -> Result<DiscoveredSession, GaalError> {
    let path = crate::discovery::codex::resolve_rollout_path(Path::new(&row.jsonl_path))
        .ok_or_else(|| GaalError::NotFound(row.jsonl_path.clone()))?;
    Ok(DiscoveredSession {
        id: row.id.clone(),
        engine: Engine::Codex,
        file_size: fs::metadata(&path)?.len(),
        path,
        model: row.model.clone(),
        cwd: row.cwd.clone(),
        started_at: Some(row.started_at.clone()),
        forked_from_id: None,
    })
}

/// A partial final line is still being written, so the physical file is not
/// covered by the index yet. Older snapshots are equally unsuitable as proof.
pub(crate) fn indexed_codex_stamp(
    conn: &Connection,
    id: &str,
) -> Result<Option<CodexSourceStamp>, GaalError> {
    let state =
        get_meta(conn, &source_key(id))?.and_then(|s| serde_json::from_str::<SourceState>(&s).ok());
    let Some(state) = state.filter(|s| {
        s.revision == PARSER_REVISION && s.offset == s.source.size && s.malformed_rows == 0
    }) else {
        return Ok(None);
    };
    if get_meta(conn, &prune_key(id))?.is_some() {
        return Ok(None);
    }
    let pending = super::repair::pending_force(conn)?;
    let committed = get_session(conn, id)?.is_some_and(|row| {
        let outstanding = pending.as_deref().is_some_and(|token| {
            super::repair::scope(token).is_none_or(|since| row.started_at.as_str() >= since)
                && state.repair_generation.as_deref() != Some(token)
        });
        row.engine == "codex"
            && !outstanding
            && Some(state.offset) == u64::try_from(row.last_indexed_offset).ok()
    });
    Ok((committed && get_meta(conn, &retry_key(id))?.is_none()).then_some(state.source))
}

pub(super) fn index(
    conn: &mut Connection,
    discovered: &DiscoveredSession,
    existing: Option<&SessionRow>,
    force_full: bool,
    intent: super::repair::Intent<'_>,
) -> Result<IndexOutcome, GaalError> {
    let path = &discovered.path;
    let id = &discovered.id;
    let key = source_key(id);
    let previous = get_meta(conn, &key)?;
    let prune_marker = get_meta(conn, &prune_key(id))?;
    let pruned = prune_marker
        .as_deref()
        .map(serde_json::from_str::<Pruned>)
        .transpose()
        .map_err(anyhow::Error::from)?;
    let restore_pruned = pruned
        .as_ref()
        .is_some_and(|prune| match intent.generation {
            Some(token) => prune.during_repair.as_deref() != Some(token),
            None => intent.restore_pruned,
        });
    let mut source = CodexSourceStamp::read(path)?;
    let offset = codex_snapshot_len(path)?;
    if offset == 0 && existing.is_none() {
        return Ok(IndexOutcome::Skipped);
    }
    if offset == 0 || (is_compressed(path) && offset != source.size) {
        return Err(GaalError::ParseError(format!(
            "Codex source for {id} is empty, incomplete or changed during discovery"
        )));
    }

    let prior = previous
        .as_deref()
        .and_then(|s| serde_json::from_str::<SourceState>(s).ok());
    let imported_thread = prior.as_ref().and_then(|s| s.imported_thread.clone());
    let checkpoint = prior
        .filter(|_| !force_full && !is_compressed(path) && pruned.is_none())
        .filter(|s| {
            s.revision == PARSER_REVISION
                && s.malformed_rows == 0
                && intent
                    .generation
                    .is_none_or(|token| s.repair_generation.as_deref() == Some(token))
                && s.source.device == source.device
                && s.source.inode == source.inode
                && s.source.size < source.size
                && s.offset <= offset
                && existing.is_some_and(|row| {
                    Some(s.offset) == u64::try_from(row.last_indexed_offset).ok()
                })
        })
        .and_then(|s| s.replay);
    let replay::Snapshot {
        mut parsed,
        keep_through,
        mut next,
        malformed_rows,
    } = replay::read(conn, discovered, offset, checkpoint)?;

    if let Some(pruned) = pruned.filter(|_| !restore_pruned) {
        parsed.facts.retain(|fact| fact.ts >= pruned.before);
        // Checkpoint fact ordinals refer to the complete unfiltered stream.
        next = None;
    }
    if let Some(cp) = &mut next {
        cp.seal(path, offset)?;
    }

    let filename_id = rollout_uuid(path);
    let native = &parsed.meta.id;
    if let Some(expected) = filename_id.or(imported_thread.as_deref()) {
        if native.len() == 36 && !expected.eq_ignore_ascii_case(native) {
            return Err(GaalError::ParseError(format!(
                "Codex session_meta {native} conflicts with recorded thread {expected}"
            )));
        }
    }
    let imported_thread = if filename_id.is_none() && native.len() == 36 {
        if truncate_codex_id(native) != *id {
            return Err(GaalError::ParseError(format!(
                "Codex session_meta {native} does not belong to indexed session {id}"
            )));
        }
        Some(native.clone())
    } else {
        imported_thread
    };
    if parsed.meta.cwd.is_none() {
        parsed.meta.cwd = discovered.cwd.clone();
    }
    if parsed.meta.model.is_none() {
        parsed.meta.model = discovered.model.clone();
    }
    if parsed.meta.started_at.is_empty() || parsed.meta.started_at == super::EPOCH_RFC3339 {
        if let Some(start) = &discovered.started_at {
            parsed.meta.started_at.clone_from(start);
        }
    }

    // A growing plain rollout is fine: the reader was bounded at offset. A
    // replaced or truncated file must be retried from a fresh snapshot.
    let after = CodexSourceStamp::read(path)?;
    if after.size < offset
        || (after != source
            && (is_compressed(path)
                || after.size <= source.size
                || after.device != source.device
                || after.inode != source.inode))
    {
        return Err(GaalError::ParseError(format!(
            "Codex source for {id} changed during indexing"
        )));
    }

    // The file may have grown between the two initial stat calls. Never
    // advance the stamp past the bounded reader, even if more bytes now exist.
    if offset > source.size {
        source.size = offset;
        source.modified_ns = after.modified_ns;
        source.changed_ns = after.changed_ns;
    }
    let mut row = build_full_session_row(&parsed, path, u64_to_i64(offset)?);
    row.id.clone_from(id);
    if let Some(old) = existing {
        row.session_type.clone_from(&old.session_type);
        row.parent_id.clone_from(&old.parent_id);
        row.subagent_type.clone_from(&old.subagent_type);
    }
    let parent = parsed
        .meta
        .forked_from_id
        .as_deref()
        .or(discovered.forked_from_id.as_deref());
    let facts = normalize_facts(parsed.facts, id);

    // Hold the SQLite write lock only during commit. An older process must
    // never rewind the cursor if another writer finished while we parsed.
    let tx = conn.savepoint_with_name("index_codex")?;
    mark_codex_search_pending(&tx, id)?;
    let current = get_session(&tx, id)?;
    if let Some(row) = &current {
        super::guard_index_collision(discovered, row)?;
    }
    if get_meta(&tx, &key)? != previous
        || current.is_some() != existing.is_some()
        || get_meta(&tx, &prune_key(id))? != prune_marker
    {
        return Err(GaalError::Internal(format!(
            "another writer indexed {id}; retrying next pass"
        )));
    }
    if let Some(parent) = parent {
        set_parent(&tx, &mut row, parent)?;
    }
    if parsed.meta.agent_role.is_some() {
        row.subagent_type = parsed.meta.agent_role;
    }
    // Never replace the sessions row. Tags, aliases, handoffs and child links
    // survive both moves and parser repairs.
    upsert_session(&tx, &row)?;
    tx.execute(
        "DELETE FROM facts WHERE session_id=?1 AND id>?2",
        rusqlite::params![id, keep_through.unwrap_or_default()],
    )?;
    insert_facts_batch(&tx, &facts)?;
    store_codex_turns(&tx, id, &parsed.codex_turns, keep_through.is_none())?;
    if let Some(checkpoint) = &mut next {
        checkpoint.record_boundary(&tx, id)?;
    }
    let state = SourceState {
        revision: PARSER_REVISION,
        source,
        malformed_rows,
        repair_generation: intent.generation.map(str::to_owned),
        imported_thread,
        offset,
        replay: next,
    };
    set_meta(
        &tx,
        &key,
        &serde_json::to_string(&state).map_err(anyhow::Error::from)?,
    )?;
    if restore_pruned {
        tx.execute("DELETE FROM meta WHERE key=?1", [prune_key(id)])?;
    }
    tx.execute("DELETE FROM meta WHERE key=?1", [retry_key(id)])?;
    tx.commit()?;
    Ok(IndexOutcome::Indexed)
}

const PARENT_PREFIX: &str = "codex:parent:";

fn matching_parent(conn: &Connection, parent: &str) -> Result<Option<String>, GaalError> {
    let short = truncate_codex_id(parent);
    let Some(row) = get_session(conn, &short)? else {
        return Ok(None);
    };
    if row.engine != "codex"
        || (parent.len() == 36
            && !codex_thread_id(conn, &row.id, Path::new(&row.jsonl_path))?
                .is_some_and(|id| id.eq_ignore_ascii_case(parent)))
    {
        return Ok(None);
    }
    Ok(Some(short))
}

fn set_parent(conn: &Connection, row: &mut SessionRow, parent: &str) -> Result<(), GaalError> {
    let key = format!("{PARENT_PREFIX}{}", row.id);
    row.session_type = "subagent".into();
    if let Some(id) = matching_parent(conn, parent)?.filter(|id| *id != row.id) {
        row.parent_id = Some(id);
        conn.execute("DELETE FROM meta WHERE key=?1", [key])?;
    } else {
        // A child can predate its parent in discovery order, or the parent may
        // be outside --since. Persist the full native ID until the parent arrives.
        row.parent_id = None;
        set_meta(conn, &key, parent)?;
    }
    Ok(())
}

pub(super) fn restore_parent_links(conn: &mut Connection) -> Result<(), GaalError> {
    let pending = {
        let mut stmt =
            conn.prepare("SELECT key,value FROM meta WHERE key GLOB 'codex:parent:*'")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if pending.is_empty() {
        return Ok(());
    }
    let tx = conn.savepoint_with_name("link_codex_children")?;
    for (key, parent) in pending {
        let id = &key[PARENT_PREFIX.len()..];
        let Some(parent_id) = matching_parent(&tx, &parent)?.filter(|short| short != id) else {
            continue;
        };
        tx.execute("UPDATE sessions SET parent_id=?1 WHERE id=?2 AND engine='codex' AND session_type='subagent' AND parent_id IS NULL",
            [parent_id.as_str(), id])?;
        tx.execute("DELETE FROM meta WHERE key=?1 AND value=?2", [key, parent])?;
    }
    tx.commit()?;
    Ok(())
}
