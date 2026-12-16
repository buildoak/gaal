//! Some early Codex indexes used the first eight UUID characters, then
//! indexed that same file again under its final eight. Only retire a proven
//! duplicate of the *same active file*, with no user-maintained dependencies.
use std::path::Path;

use rusqlite::{params, Connection};

use super::{indexed_codex_stamp, mark_search_pending, CodexSourceStamp};
use crate::db::queries::{delete_session, get_session};
use crate::discovery::codex::{resolve_rollout_path, rollout_uuid, truncate_codex_id};
use crate::error::GaalError;

pub(super) fn candidates(conn: &Connection) -> Result<Vec<String>, GaalError> {
    // A preview against a pre-migration DB cannot prove that all
    // dependencies are absent. Report the unmatched ID and leave it alone.
    let ready: bool = conn.query_row(
        "SELECT count(*)=4 FROM sqlite_master WHERE type='table'
         AND name IN ('session_aliases','source_artifacts','parser_observations','meta')",
        [],
        |r| r.get(0),
    )?;
    if !ready {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT s.id, s.jsonl_path FROM sessions s
         WHERE s.engine='codex' AND length(s.id)=8
         AND instr(s.jsonl_path,'-'||s.id||'-')>0
         AND NOT EXISTS (SELECT 1 FROM handoffs WHERE session_id=s.id)
         AND NOT EXISTS (SELECT 1 FROM session_tags WHERE session_id=s.id)
         AND NOT EXISTS (SELECT 1 FROM sessions WHERE parent_id=s.id)
         AND NOT EXISTS (SELECT 1 FROM session_aliases WHERE session_id=s.id OR alias=s.id)
         AND NOT EXISTS (SELECT 1 FROM source_artifacts WHERE session_id=s.id)
         AND NOT EXISTS (SELECT 1 FROM parser_observations WHERE session_id=s.id)
         AND NOT EXISTS (SELECT 1 FROM meta WHERE key='codex:source:'||s.id)
         ORDER BY s.id",
    )?;
    let mut candidates = Vec::new();
    for item in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (old, path) = item?;
        let Some(native) = rollout_uuid(Path::new(&path)) else {
            continue;
        };
        let suffix = truncate_codex_id(native);
        if native[..8] != old || old == suffix {
            continue;
        }
        let Some(other) = get_session(conn, &suffix)? else {
            continue;
        };
        if other.engine != "codex" || rollout_uuid(Path::new(&other.jsonl_path)) != Some(native) {
            continue;
        }
        let Some(current) = resolve_rollout_path(Path::new(&path)) else {
            continue;
        };
        if resolve_rollout_path(Path::new(&other.jsonl_path)).as_ref() == Some(&current) {
            candidates.push(old);
        }
    }
    Ok(candidates)
}

pub(super) fn repair(conn: &mut Connection) -> Result<(), GaalError> {
    let tx = conn.transaction()?;
    for old in candidates(&tx)? {
        let Some(row) = get_session(&tx, &old)? else {
            continue;
        };
        let Some(path) = resolve_rollout_path(Path::new(&row.jsonl_path)) else {
            continue;
        };
        let Some(native) = rollout_uuid(&path) else {
            continue;
        };
        let canonical = truncate_codex_id(native);
        let Some(verified) = indexed_codex_stamp(&tx, &canonical)? else {
            continue;
        };
        if CodexSourceStamp::read(&path)? != verified {
            continue;
        }
        // Aliases never replace a real ID. An alias conflict rolls back the
        // entire consolidation, including the obsolete row and its facts.
        mark_search_pending(&tx)?;
        delete_session(&tx, &old)?;
        tx.execute(
            "INSERT INTO session_aliases(alias,session_id,engine,scheme,created_at)
             VALUES (?1,?2,'codex','codex-legacy-prefix-v1',strftime('%s','now'))",
            params![old, canonical],
        )?;
        eprintln!("Consolidated duplicate Codex row {old} into {canonical}, retaining its alias.");
    }
    tx.commit()?;
    Ok(())
}
