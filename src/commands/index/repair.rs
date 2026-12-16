//! Historical repair planning. A dry run selects the same candidates but never
//! opens the writable database, runs migrations, or builds derived artifacts.

use std::collections::HashSet;
use std::time::SystemTime;

use rusqlite::Connection;
use serde::Serialize;

use super::{
    backfill_cursor_key, discover_sessions_with_cutoff, get_meta, index_plan,
    load_codex_invalid_error_sessions, parse_unix_seconds, print_json, session_on_or_after,
    set_meta, BackfillArgs, DiscoveredSession, Engine, GaalError, BACKFILL_CURSOR_SAFETY_MARGIN,
};

const RESCAN: &str = "codex:rescan";

const FORCE: &str = "force:";
const FORCE_CODEX: &str = "force-codex:";
const FORCE_SINCE: &str = "force-since:";

/// A forced historical scan must survive process interruption even if every
/// source stamp already matches. A successful per-source commit records the
/// generation so the next ordinary scan can resume without redoing that work.
#[derive(Clone, Copy)]
pub(super) struct Intent<'a> {
    pub force: bool,
    pub restore_pruned: bool,
    pub generation: Option<&'a str>,
}

impl<'a> Intent<'a> {
    pub fn backfill(force: bool, pending: Option<&'a str>) -> Self {
        Self {
            force,
            restore_pruned: force,
            generation: pending.filter(|token| forced(token)),
        }
    }

    pub fn for_source(mut self, source: &DiscoveredSession) -> Self {
        self.generation = self
            .generation
            .filter(|token| scope(token).is_none_or(|since| session_on_or_after(source, since)));
        self
    }
}

fn forced(token: &str) -> bool {
    token.starts_with(FORCE) || token.starts_with(FORCE_CODEX) || scope(token).is_some()
}

pub(super) fn scope(token: &str) -> Option<&str> {
    // Split off only the nonce. An RFC3339 lower bound contains colons too.
    token
        .strip_prefix(FORCE_SINCE)?
        .split_once(':')
        .map(|(_, since)| since)
}

pub(super) fn consolidates_aliases(token: &str) -> bool {
    token.starts_with(FORCE_CODEX)
}

pub(super) fn pending_force(conn: &Connection) -> Result<Option<String>, GaalError> {
    Ok(get_meta(conn, RESCAN)?.filter(|token| forced(token)))
}

pub(super) fn begin(
    conn: &Connection,
    engine: Engine,
    force: bool,
    since: Option<&str>,
    only_codex: bool,
) -> Result<Option<String>, GaalError> {
    if engine != Engine::Codex {
        return Ok(None);
    }
    if !force {
        return if since.is_some() {
            Ok(None)
        } else {
            Ok(get_meta(conn, RESCAN)?)
        };
    }
    let nonce = rand::random::<u128>();
    let token = if let Some(since) = since {
        // A bounded invocation must not retire an earlier, broader request.
        // A retry of this exact range or a wider range can supersede it.
        if get_meta(conn, RESCAN)?
            .as_deref()
            .is_some_and(|prior| scope(prior).is_none_or(|prior_since| prior_since < since))
        {
            return Ok(None);
        }
        format!("{FORCE_SINCE}{nonce}:{since}")
    } else if only_codex {
        format!("{FORCE_CODEX}{nonce}")
    } else {
        format!("{FORCE}{nonce}")
    };
    set_meta(conn, RESCAN, &token)?;
    Ok(Some(token))
}

pub(super) fn request_rescan(conn: &Connection) -> Result<(), GaalError> {
    // An individual failure must never downgrade an interrupted forced pass
    // to a mere discovery rescan, even if another writer has just requested it.
    conn.execute(
        "INSERT INTO meta(key,value,updated_at) VALUES(?1,?2,unixepoch())
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at
         WHERE meta.value NOT GLOB 'force:*' AND meta.value NOT GLOB 'force-*:*'",
        [RESCAN, &rand::random::<u128>().to_string()],
    )?;
    Ok(())
}

pub(super) fn complete(conn: &Connection, token: &str) -> Result<(), GaalError> {
    conn.execute(
        "DELETE FROM meta WHERE key=?1 AND value=?2",
        [RESCAN, token],
    )?;
    Ok(())
}

pub(super) fn cutoff(
    conn: &Connection,
    engine: Engine,
    force: bool,
    since: Option<&str>,
) -> Result<Option<SystemTime>, GaalError> {
    if force || since.is_some() || (engine == Engine::Codex && get_meta(conn, RESCAN)?.is_some()) {
        return Ok(None);
    }
    Ok(get_meta(conn, backfill_cursor_key(engine))?
        .and_then(|raw| parse_unix_seconds(&raw))
        .and_then(|cursor| cursor.checked_sub(BACKFILL_CURSOR_SAFETY_MARGIN)))
}

pub(super) struct Inventory {
    pub sessions: Vec<DiscoveredSession>,
    pub ambiguous: usize,
    pub unmatched: Option<Vec<String>>,
}

pub(super) fn candidates(
    conn: &Connection,
    engine: Engine,
    newer_than: Option<SystemTime>,
    since: Option<&str>,
) -> Result<Inventory, GaalError> {
    let mut sessions = discover_sessions_with_cutoff(Some(engine), newer_than)?;
    if let Some(since) = since {
        sessions.retain(|session| session_on_or_after(session, since));
    }
    if engine == Engine::Claude {
        for session in &mut sessions {
            session.id = super::claude_parent_key(conn, &session.id, &session.path)?;
        }
    }
    let mut unmatched = None;
    let mut ambiguous = 0;
    if engine == Engine::Codex {
        // Two distinct UUIDs can share eight trailing characters. Never assign
        // either source to a fresh DB based on arbitrary discovery order.
        let mut ids = HashSet::new();
        let mut conflicts = HashSet::new();
        for session in &sessions {
            if !ids.insert(session.id.as_str()) {
                conflicts.insert(session.id.clone());
            }
        }
        // Comparing a filtered inventory to the DB would misclassify healthy
        // rows. Retain unmatched rows even during a complete forced repair.
        if newer_than.is_none() && since.is_none() {
            let mut stmt =
                conn.prepare("SELECT id FROM sessions WHERE engine='codex' ORDER BY id")?;
            let mut missing = Vec::new();
            for id in stmt.query_map([], |row| row.get::<_, String>(0))? {
                let id = id?;
                if !ids.contains(id.as_str()) {
                    missing.push(id);
                }
            }
            unmatched = Some(missing);
        }
        sessions.retain(|session| {
            if conflicts.contains(&session.id) {
                eprintln!(
                    "index collision for Codex session {} at {}",
                    session.id,
                    session.path.display()
                );
                ambiguous += 1;
                false
            } else {
                true
            }
        });
    }
    Ok(Inventory {
        sessions,
        ambiguous,
        unmatched,
    })
}

#[derive(Default, Serialize)]
struct Preview {
    dry_run: bool,
    indexed: usize,
    discovered: usize,
    would_index: usize,
    skipped: usize,
    errors: usize,
    physical_bytes_to_read: u64,
    compressed: usize,
    missing_rows: usize,
    moved: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    unmatched_codex_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    legacy_duplicate_candidates: Option<Vec<String>>,
}

pub(super) fn preview(args: &BackfillArgs, engines: &[Engine]) -> Result<(), GaalError> {
    let conn = crate::db::open_preview_db()?;
    let invalid = load_codex_invalid_error_sessions(&conn)?;
    let mut summary = Preview {
        dry_run: true,
        ..Preview::default()
    };
    for &engine in engines {
        let pending = if engine == Engine::Codex && args.since.is_none() {
            pending_force(&conn)?
        } else {
            None
        };
        if (engines == [Engine::Codex] && args.force && args.since.is_none())
            || (!args.force && pending.as_deref().is_some_and(consolidates_aliases))
        {
            summary.legacy_duplicate_candidates = Some(super::legacy::candidates(&conn)?);
        }
        let intent = Intent::backfill(args.force, pending.as_deref());
        let newer_than = cutoff(&conn, engine, args.force, args.since.as_deref())?;
        let Inventory {
            sessions,
            ambiguous,
            unmatched,
        } = candidates(&conn, engine, newer_than, args.since.as_deref())?;
        summary.discovered += sessions.len() + ambiguous;
        summary.errors += ambiguous;
        if unmatched.is_some() {
            summary.unmatched_codex_ids = unmatched;
        }

        // A Hermes database is shared by all its logical sessions. A Grok
        // directory carries a fingerprint in file_size, not a byte length.
        let mut shared_sources = HashSet::new();
        for session in sessions {
            match index_plan(&conn, &session, intent.for_source(&session), &invalid) {
                Ok(Some(plan)) => {
                    // Discovery preserves unreadable inputs as candidates. A
                    // missing head deserves a cheap decoder probe, never a
                    // complete second pass over every compressed transcript.
                    if engine == Engine::Codex && session.started_at.is_none() {
                        if let Err(err) = crate::source::open_jsonl(&session.path)
                            .and_then(|mut reader| reader.fill_buf().map(|_| ()))
                        {
                            summary.errors += 1;
                            eprintln!(
                                "cannot read {} ({}): {err}",
                                session.id,
                                session.path.display()
                            );
                            continue;
                        }
                    }
                    summary.would_index += 1;
                    let bytes = match engine {
                        Engine::Grok => crate::discovery::grok::session_source_bytes(&session.path),
                        Engine::Hermes if !shared_sources.insert(session.path.clone()) => 0,
                        _ => session.file_size,
                    };
                    summary.physical_bytes_to_read =
                        summary.physical_bytes_to_read.saturating_add(bytes);
                    if crate::source::is_compressed(&session.path) {
                        summary.compressed += 1;
                    }
                    match plan.existing {
                        None => summary.missing_rows += 1,
                        Some(row) if std::path::Path::new(&row.jsonl_path) != session.path => {
                            summary.moved += 1;
                        }
                        Some(_) => {}
                    }
                }
                Ok(None) => summary.skipped += 1,
                Err(err) => {
                    summary.errors += 1;
                    eprintln!(
                        "cannot plan {} ({}): {err}",
                        session.id,
                        session.path.display()
                    );
                }
            }
        }
    }
    print_json(&summary).map_err(GaalError::from)?;
    check_errors(
        engines.first().copied().filter(|_| engines.len() == 1),
        summary.errors,
    )
}

// Preserve the mixed-engine best-effort CLI contract. A specifically requested
// Codex repair, including its preview, must fail closed for automation.
pub(super) fn check_errors(engine: Option<Engine>, errors: usize) -> Result<(), GaalError> {
    if engine == Some(Engine::Codex) && errors > 0 {
        return Err(GaalError::Internal(format!(
            "Codex backfill incomplete ({errors} errors). Review source diagnostics and retry."
        )));
    }
    Ok(())
}
