use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, TimeDelta};
use serde::Serialize;

use super::{dispatch_matches, load_agent_mux_links, QueryWindow};
use crate::db::{
    open_existing_db_strict,
    queries::{codex_thread_id, list_sessions_overlapping_window, ActivityFilter},
};
use crate::error::GaalError;
use crate::output::json::print_json;
use crate::parser::codex::{parse_conversation_time, ConversationTime};
use crate::source::current_path;

#[derive(Serialize)]
struct ActivityInventory {
    schema: &'static str,
    engine: &'static str,
    query_window: QueryWindow,
    sessions: Vec<InventorySession>,
}

#[derive(Serialize)]
struct InventorySession {
    id: String,
    thread_id: Option<String>,
    session_type: String,
    dispatch_ids: Vec<String>,
    carried_in: bool,
    source_path: PathBuf,
}

pub fn run(since: String, before: Option<String>) -> Result<(), GaalError> {
    let before = before.unwrap_or_default();
    let since_time = parse_conversation_time(&since).ok_or_else(|| invalid_bound("--since"))?;
    let before_time = parse_conversation_time(&before).ok_or_else(|| invalid_bound("--before"))?;
    if since_time >= before_time {
        return Err(GaalError::ParseError(
            "activity --inventory requires --since earlier than --before".to_string(),
        ));
    }

    let mut conn = open_existing_db_strict()?;
    let tx = conn.transaction()?;
    let mut candidates = list_sessions_overlapping_window(
        &tx,
        &ActivityFilter {
            engine: Some("codex".to_string()),
            since: since.clone(),
            before: coarse_before(&before)?,
            cwd: None,
            include_subagents: true,
            limit: Some(i64::MAX),
        },
    )?;
    candidates.sort_unstable_by(|left, right| left.id.cmp(&right.id));
    let agent_mux_links = load_agent_mux_links();
    let mut sessions = Vec::with_capacity(candidates.len());
    for session in candidates {
        if compare_indexed_time(&session.started_at, &before_time)
            .is_some_and(|order| order != Ordering::Less)
        {
            continue;
        }
        let since_order = compare_indexed_time(&session.started_at, &since_time);
        if has_subnanoseconds(&since)
            && since_order.is_none_or(|order| order == Ordering::Less)
            && ![
                session.ended_at.as_deref(),
                session.last_event_at.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|raw| {
                compare_indexed_time(raw, &since_time).is_some_and(|order| order != Ordering::Less)
            })
        {
            continue;
        }

        let thread_id = codex_thread_id(&tx, &session.id, Path::new(&session.jsonl_path))?
            .filter(|id| crate::util::is_uuid(id));
        let mut dispatch_ids = agent_mux_links
            .iter()
            .filter(|link| {
                link.engine == "codex"
                    && dispatch_matches(
                        "codex",
                        &link.session_id,
                        &session.id,
                        thread_id.as_deref(),
                    )
            })
            .map(|link| link.dispatch_id.clone())
            .collect::<Vec<_>>();
        dispatch_ids.sort_unstable();
        dispatch_ids.dedup();
        sessions.push(InventorySession {
            id: session.id,
            thread_id,
            session_type: session.session_type,
            dispatch_ids,
            carried_in: since_order == Some(Ordering::Less),
            source_path: std::path::absolute(current_path("codex", &session.jsonl_path))?,
        });
    }
    tx.commit()?;

    print_json(&ActivityInventory {
        schema: "gaal.activity.inventory.v1",
        engine: "codex",
        query_window: QueryWindow {
            since,
            before,
            semantics: "[since,before)",
        },
        sessions,
    })?;
    Ok(())
}

fn has_subnanoseconds(raw: &str) -> bool {
    raw.as_bytes().get(29).is_some_and(u8::is_ascii_digit)
}

/// The indexed overlap filter uses Chrono's nanosecond precision. Round the
/// upper bound up for candidate selection, then apply exact bounds above.
fn coarse_before(raw: &str) -> Result<String, GaalError> {
    if !has_subnanoseconds(raw) {
        return Ok(raw.to_string());
    }
    let time = DateTime::parse_from_rfc3339(raw).map_err(|_| invalid_bound("--before"))?;
    let upper = time
        .checked_add_signed(TimeDelta::nanoseconds(1))
        .ok_or_else(|| invalid_bound("--before"))?;
    Ok(upper.to_rfc3339())
}

fn compare_indexed_time(raw: &str, bound: &ConversationTime<'_>) -> Option<Ordering> {
    if let Some(time) = parse_conversation_time(raw) {
        return Some(time.cmp(bound));
    }
    // The index can contain older timestamps without an explicit timezone.
    let utc = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()?
        .and_utc()
        .to_rfc3339();
    parse_conversation_time(&utc).map(|time| time.cmp(bound))
}

fn invalid_bound(flag: &str) -> GaalError {
    GaalError::ParseError(format!(
        "activity --inventory needs an explicit RFC3339 timestamp with a timezone for {flag}"
    ))
}
