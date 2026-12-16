//! Explicit repair for old full-UUID tag links. Indexing never moves user tags.
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::{indexed_codex_stamp, print_json, resolve_session_ids, CodexSourceStamp, GaalError};
use crate::db::{db_path, open_preview_db, queries::table_exists};
use crate::discovery::codex::{read_codex_head, rollout_uuid};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Assignment {
    thread_id: String,
    session_id: String,
    tag: String,
    source: CodexSourceStamp,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Review {
    version: u32,
    database: PathBuf,
    dry_run: bool,
    orphaned: usize,
    repairable: usize,
    repaired: usize,
    remaining: usize,
    assignments: Vec<Assignment>,
}

fn orphan_count(conn: &Connection) -> Result<usize, GaalError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM session_tags t
         WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id=t.session_id)",
        [],
        |row| row.get(0),
    )?)
}

fn preview(conn: &Connection) -> Result<Review, GaalError> {
    let orphaned = orphan_count(conn)?;
    let mut review = Review {
        version: 1,
        database: db_path().canonicalize().unwrap_or_else(|_| db_path()),
        dry_run: true,
        orphaned,
        repairable: 0,
        repaired: 0,
        remaining: orphaned,
        assignments: Vec::new(),
    };
    if orphaned == 0 || !table_exists(conn, "session_aliases")? || !table_exists(conn, "meta")? {
        return Ok(review);
    }
    // The suffix only narrows the scan. Require the full UUID independently in
    // the filename and header, and a unique resolution in the current index.
    let mut stmt = conn.prepare(
        "SELECT t.session_id,t.tag,s.id,s.jsonl_path
         FROM session_tags t JOIN sessions s ON s.id=substr(t.session_id,-8) AND s.engine='codex'
         WHERE length(t.session_id)=36 AND lower(t.session_id)=t.session_id
         AND NOT EXISTS (SELECT 1 FROM sessions old WHERE old.id=t.session_id)
         AND NOT EXISTS (SELECT 1 FROM session_aliases a WHERE a.alias=t.session_id)
         AND NOT EXISTS (SELECT 1 FROM session_tags d WHERE d.session_id=s.id AND d.tag=t.tag)
         ORDER BY t.session_id,t.tag",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let thread_id: String = row.get(0)?;
        let session_id: String = row.get(2)?;
        let path = PathBuf::from(row.get::<_, String>(3)?);
        if rollout_uuid(&path) != Some(&thread_id)
            || resolve_session_ids(conn, &thread_id, None)? != [session_id.as_str()]
        {
            continue;
        }
        let Some(source) = indexed_codex_stamp(conn, &session_id)? else {
            continue;
        };
        if CodexSourceStamp::read(&path).ok().as_ref() != Some(&source)
            || read_codex_head(&path).id.as_ref() != Some(&thread_id)
            || CodexSourceStamp::read(&path).ok().as_ref() != Some(&source)
        {
            continue;
        }
        review.assignments.push(Assignment {
            thread_id,
            session_id,
            tag: row.get(1)?,
            source,
        });
    }
    review.repairable = review.assignments.len();
    Ok(review)
}

/// Read a consistent snapshot. An explicit apply re-derives the entire plan
/// under the writer lock and never executes user-supplied rows directly.
pub fn run_repair_codex_tags(apply: Option<&Path>, human: bool) -> Result<(), GaalError> {
    let review = if let Some(file) = apply {
        let approved: Review = serde_json::from_reader(std::fs::File::open(file)?)
            .map_err(|e| GaalError::ParseError(format!("Invalid tag repair preview: {e}")))?;
        let mut conn = Connection::open_with_flags(db_path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut current = preview(&tx)?;
        if current != approved {
            return Err(GaalError::ParseError(
                "Review a fresh JSON preview. This index or its current sources differ from the tag repair plan.".into()
            ));
        }
        for a in &current.assignments {
            let changed = tx.execute(
                "UPDATE session_tags SET session_id=?1 WHERE session_id=?2 AND tag=?3",
                [&a.session_id, &a.thread_id, &a.tag],
            )?;
            if changed != 1 {
                return Err(GaalError::Internal(
                    "Unexpected tag update count, rolling back".into(),
                ));
            }
        }
        current.remaining = orphan_count(&tx)?;
        if current.remaining.checked_add(current.repairable) != Some(current.orphaned) {
            return Err(GaalError::Internal(
                "Unexpected orphan count, rolling back".into(),
            ));
        }
        tx.commit()?;
        current.dry_run = false;
        current.repaired = current.repairable;
        current
    } else {
        let mut conn = open_preview_db()?;
        let tx = conn.transaction()?;
        let review = preview(&tx)?;
        tx.commit()?;
        review
    };
    if human {
        if review.dry_run {
            println!(
                "{} orphaned tag links, {} verified Codex links. No changes. Save JSON without -H for review.",
                review.orphaned, review.repairable
            );
        } else {
            println!(
                "Repaired {} Codex tag links. {} orphaned tag links remain.",
                review.repaired, review.remaining
            );
        }
    } else {
        print_json(&review)?;
    }
    Ok(())
}
