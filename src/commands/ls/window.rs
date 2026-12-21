//! Half-open discovery windows. Compare UTC instants, never source strings.
use chrono::{
    DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, Offset, TimeDelta, TimeZone, Utc,
};
use rusqlite::Connection;

use super::{parse_timestamp, LsArgs, LsSort, SessionRow};
use crate::db::queries::{self, ListFilter};
use crate::error::GaalError;

pub(super) struct Window {
    pub since: Option<DateTime<Utc>>,
    pub before: DateTime<Utc>,
    pub started: bool,
}

impl Window {
    pub fn new(args: &LsArgs, now: DateTime<Utc>) -> Result<Option<Self>, GaalError> {
        let offset = match args.tz.to_ascii_lowercase().as_str() {
            "local" => None,
            "utc" | "z" => Some(Utc.fix()),
            _ => Some(args.tz.parse::<FixedOffset>().map_err(|_| {
                GaalError::ParseError("use --tz local, utc or a fixed offset like +04:00".into())
            })?),
        };
        if args.since.is_none() && args.before.is_none() {
            return Ok(None);
        }
        let parse = |s: &str| match offset {
            Some(zone) => bound(s, now, zone),
            None => bound(s, now, Local),
        };
        let since = args.since.as_deref().map(parse).transpose()?;
        let before = args
            .before
            .as_deref()
            .map(parse)
            .transpose()?
            .unwrap_or(now);
        if since.is_some_and(|t| t >= before) {
            return Err(GaalError::ParseError(
                "--since must be earlier than --before".into(),
            ));
        }
        Ok(Some(Self {
            since,
            before,
            started: args.started,
        }))
    }

    pub fn field(&self) -> &'static str {
        if self.started {
            "started"
        } else {
            "activity"
        }
    }

    fn contains(&self, t: DateTime<Utc>) -> bool {
        self.since.is_none_or(|lower| t >= lower) && t < self.before
    }

    // Indexed endpoints are evidence in their own right. An interval spanning
    // the window, by itself, is not. Probe the covering facts index for the
    // interior, including resumed work and imports with stale endpoints.
    pub fn select(
        &self,
        conn: &Connection,
        filter: &ListFilter,
        args: &LsArgs,
    ) -> Result<Selection, GaalError> {
        let mut rows = Vec::new();
        let mut unfiltered = 0;
        let mut matched = std::collections::HashMap::new();
        let first = self
            .since
            .and_then(|t| t.date_naive().pred_opt())
            .map(|d| d.to_string())
            .unwrap_or_default();
        let last = self
            .before
            .date_naive()
            .succ_opt()
            .map(|d| format!("{d}~"))
            .unwrap_or_else(|| "~".into());
        // One covering scan avoids a cold B-tree seek per historical session.
        // Leave a day's slack on either side for non-UTC source offsets.
        let mut activity = std::collections::HashMap::new();
        if !self.started {
            let mut collect = |sql: &str| -> Result<(), GaalError> {
                let mut stmt = conn.prepare(sql)?;
                let mut times = stmt.query([&first, &last])?;
                while let Some(row) = times.next()? {
                    let raw = row.get_ref(1)?.as_str().unwrap_or_default();
                    if let Some(t) = parse_timestamp(raw).filter(|&t| self.contains(t)) {
                        let id = row.get_ref(0)?.as_str().unwrap_or_default();
                        if let Some(prev) = activity.get_mut(id) {
                            *prev = std::cmp::max(*prev, t);
                        } else {
                            activity.insert(id.to_owned(), t);
                        }
                    }
                }
                Ok(())
            };
            collect("SELECT session_id,ts FROM facts INDEXED BY idx_facts_session_ts WHERE ts>=?1 AND ts<?2")?;
            if queries::table_exists(conn, "codex_turns")? {
                collect("SELECT session_id,ts FROM codex_turns WHERE ts>=?1 AND ts<?2")?;
            }
        }
        for (row, visible) in queries::listing_candidates(conn, filter)? {
            let mut latest = parse_timestamp(&row.started_at).filter(|&t| self.contains(t));
            if !self.started {
                latest = [row.ended_at.as_deref(), row.last_event_at.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter_map(parse_timestamp)
                    .filter(|&t| self.contains(t))
                    .chain(latest)
                    .chain(activity.get(&row.id).copied())
                    .max();
            }
            let Some(time) = latest else { continue };
            if !super::has_all_tags(conn, &row, &args.tag)? {
                continue;
            }
            unfiltered += 1;
            if visible {
                matched.insert(row.id.clone(), time);
                rows.push(row);
            }
        }
        match args.sort {
            None => rows.sort_by(|a, b| matched[&b.id].cmp(&matched[&a.id]).then(a.id.cmp(&b.id))),
            Some(LsSort::Started) => rows.sort_by_cached_key(|r| {
                (
                    std::cmp::Reverse(parse_timestamp(&r.started_at)),
                    r.id.clone(),
                )
            }),
            _ => {} // preserve the requested SQL sort
        }
        Ok(Selection {
            rows,
            unfiltered,
            matched,
        })
    }
}

pub(super) struct Selection {
    pub rows: Vec<SessionRow>,
    pub unfiltered: usize,
    pub matched: std::collections::HashMap<String, DateTime<Utc>>,
}

fn bound<T: TimeZone>(raw: &str, now: DateTime<Utc>, zone: T) -> Result<DateTime<Utc>, GaalError> {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    let lower = raw.to_ascii_lowercase();
    let today = now.with_timezone(&zone).date_naive();
    let date = match lower.as_str() {
        "today" => Some(today),
        "yesterday" => today.pred_opt(),
        _ => NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok(),
    };
    let naive = date.and_then(|d| d.and_hms_opt(0, 0, 0)).or_else(|| {
        ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
            .into_iter()
            .find_map(|fmt| NaiveDateTime::parse_from_str(raw, fmt).ok())
    });
    if let Some(dt) = naive {
        return zone
            .from_local_datetime(&dt)
            .single()
            .map(|d| d.with_timezone(&Utc))
            .ok_or_else(|| {
                GaalError::ParseError(format!(
                    "ambiguous or nonexistent time `{raw}`, supply an RFC3339 offset"
                ))
            });
    }
    relative(&lower)
        .and_then(|d| now.checked_sub_signed(d))
        .ok_or_else(|| {
            GaalError::ParseError(format!(
                "invalid time bound `{raw}` (expected today, duration, date or RFC3339)"
            ))
        })
}

fn relative(raw: &str) -> Option<TimeDelta> {
    let split = raw.find(|c: char| !c.is_ascii_digit())?;
    let n = raw[..split].parse().ok()?;
    match &raw[split..] {
        "s" => TimeDelta::try_seconds(n),
        "m" => TimeDelta::try_minutes(n),
        "h" => TimeDelta::try_hours(n),
        "d" => TimeDelta::try_days(n),
        "w" => TimeDelta::try_weeks(n),
        _ => None,
    }
}

#[test]
fn calendar_bounds_follow_the_selected_day_at_one_instant() {
    let now = parse_timestamp("2026-12-04T21:00:00Z").unwrap();
    let zone = FixedOffset::east_opt(4 * 3600).unwrap();
    for (raw, expected) in [
        ("today", "2026-12-04T20:00:00Z"),
        ("yesterday", "2026-12-03T20:00:00Z"),
        ("2026-12-05T00:15", "2026-12-04T20:15:00Z"),
        ("1d", "2026-12-03T21:00:00Z"),
    ] {
        assert_eq!(
            bound(raw, now, zone).unwrap(),
            parse_timestamp(expected).unwrap()
        );
    }
    assert_eq!(
        bound("today", now, Utc).unwrap(),
        parse_timestamp("2026-12-04T00:00:00Z").unwrap()
    );
}
