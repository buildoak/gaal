//! Optional source boundary for workflows which only authorize a time range.
//! Gaal summarizes the entire rendered transcript. Never trim it silently or
//! publish partial input as a whole-session handoff.
use crate::commands::index::CodexSourceStamp;
use std::collections::BTreeMap;
use std::env;
use std::io::BufRead;
use std::path::Path;

use anyhow::{anyhow, ensure, Result};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

const START: &str = "GAAL_HANDOFF_WINDOW_START";
const END: &str = "GAAL_HANDOFF_WINDOW_END";

#[derive(Deserialize)]
struct Record<'a> {
    timestamp: &'a str,
}

const REVIEW: &str = "GAAL_HANDOFF_REVIEW_ONLY";
const APPROVED: &str = "GAAL_HANDOFF_REVIEWED_SOURCES";

#[derive(Debug, Serialize)]
pub(super) struct Extent {
    first: DateTime<FixedOffset>,
    last: DateTime<FixedOffset>,
    in_window: usize,
    outside_window: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reviewed {
    start: String,
    end: String,
    sources: BTreeMap<String, CodexSourceStamp>,
}

/// Reject incompatible modes before opening a writable database. The
/// separate batch preview only lists candidates and cannot attest to scope.
pub(super) fn check_mode(dry_run: bool, batch: bool) -> Result<()> {
    let has = |key| env::var_os(key).is_some();
    if [REVIEW, APPROVED, START, END].iter().copied().any(has) {
        ensure!(!batch, "bounded handoffs require individual session plans");
        ensure!(
            has(START) && has(END),
            "both handoff window bounds are required"
        );
        ensure!(
            !has(REVIEW) || (dry_run && !has(APPROVED)),
            "scope review requires --dry-run without prior approvals"
        );
    }
    Ok(())
}

/// A metadata review may describe a stable source whose index is behind.
/// Bounded generation must be able to prove coverage before spending tokens.
pub(super) fn require_current_index(current: bool) -> Result<()> {
    ensure!(
        current || env::var_os(REVIEW).is_some(),
        "Codex index checkpoint is stale for bounded extraction. Preview gaal index backfill --engine codex --dry-run first."
    );
    Ok(())
}

/// An outer workflow can preview metadata for names it is authorized to
/// inspect. An exception applies only to the specific reviewed source,
/// current session and time interval. There is no blanket allow flag.
pub(super) fn validate(
    path: &Path,
    engine: &str,
    session: &str,
    before: Option<&CodexSourceStamp>,
    dry_run: bool,
) -> Result<Option<Extent>> {
    let review = env::var_os(REVIEW).is_some();
    let approval = env::var_os(APPROVED);
    if !review && approval.is_none() && env::var_os(START).is_none() && env::var_os(END).is_none() {
        return Ok(None);
    }
    ensure!(
        !review || (dry_run && approval.is_none()),
        "scope review requires --dry-run without prior approvals"
    );
    ensure!(
        engine == "codex",
        "bounded handoff input requires a Codex source with timestamped records"
    );
    let bound =
        |key| env::var(key).map_err(|_| anyhow!("missing or invalid {key} in handoff window"));
    let (start, end) = (bound(START)?, bound(END)?);
    let mut reviewed = false;
    if let Some(raw) = approval {
        let record: Reviewed = serde_json::from_str(
            raw.to_str()
                .ok_or_else(|| anyhow!("invalid handoff review"))?,
        )?;
        ensure!(
            record.start == start && record.end == end,
            "reviewed handoff window changed"
        );
        if let Some(expected) = record.sources.get(session) {
            ensure!(
                expected.changed_ns.is_some() && Some(expected) == before,
                "reviewed source snapshot changed for {session}"
            );
            reviewed = true;
        }
    }
    let extent = check(
        crate::source::open_jsonl(path)?,
        &start,
        &end,
        review || reviewed,
    )?;
    ensure!(
        review || extent.in_window > 0,
        "source has no records in authorized handoff window"
    );
    Ok(Some(extent))
}

fn check(mut reader: impl BufRead, start: &str, end: &str, allow_outside: bool) -> Result<Extent> {
    let parse = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .map_err(|_| anyhow!("handoff window requires RFC 3339 boundaries with offsets"))
    };
    let (start, end) = (parse(start)?, parse(end)?);
    ensure!(start < end, "handoff window must have a positive duration");

    let mut line = String::new();
    let mut extent: Option<Extent> = None;
    let mut row = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        row += 1;
        if line.trim().is_empty() {
            continue;
        }
        // Check the entire raw source, including metadata and any inherited
        // context. This deliberately errs on the side of holding a handoff.
        let ts = serde_json::from_str::<Record<'_>>(&line)
            .ok()
            .and_then(|r| DateTime::parse_from_rfc3339(r.timestamp).ok())
            .ok_or_else(|| anyhow!("missing or invalid timestamp on handoff source row {row}"))?;
        let inside = start <= ts && ts < end;
        ensure!(
            inside || allow_outside,
            "source row {row} outside authorized handoff window [{start}, {end})"
        );
        let range = extent.get_or_insert(Extent {
            first: ts,
            last: ts,
            in_window: 0,
            outside_window: 0,
        });
        range.first = range.first.min(ts);
        range.last = range.last.max(ts);
        if inside {
            range.in_window += 1;
        } else {
            range.outside_window += 1;
        }
    }
    extent.ok_or_else(|| anyhow!("handoff window cannot verify an empty source"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINCE: &str = "2026-07-21T05:00:00+04:00";
    const UNTIL: &str = "2026-07-22T05:00:00+04:00";

    fn row(ts: &str) -> String {
        format!("{{\"timestamp\":\"{ts}\"}}\n")
    }

    #[test]
    fn verifies_each_record_in_a_half_open_window() {
        let valid = row(SINCE) + &row("2026-07-22T00:59:59.999Z");
        check(valid.as_bytes(), SINCE, UNTIL, false).unwrap();
        for outside in ["2026-07-21T00:59:59.999Z", UNTIL] {
            let mixed = valid.clone() + &row(outside) + &row(SINCE);
            let err = check(mixed.as_bytes(), SINCE, UNTIL, false).unwrap_err();
            assert!(err.to_string().contains("row 3 outside authorized"));
        }
    }

    #[test]
    fn rejects_incomplete_evidence_or_invalid_bounds() {
        for data in ["", "\n ", "{}", "{bad}", "{\"timestamp\":\"no\"}"] {
            assert!(check(data.as_bytes(), SINCE, UNTIL, false).is_err());
        }
        for (start, end) in [(UNTIL, SINCE), (SINCE, SINCE), ("", UNTIL), (SINCE, "no")] {
            assert!(check(row(SINCE).as_bytes(), start, end, false).is_err());
        }
    }
}
