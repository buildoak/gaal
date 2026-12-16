//! Handoff provenance. A generation timestamp is not a source watermark.
//! Capture the input before rendering and re-check it under a short write
//! transaction at publication. No database lock is held during provider work.

use std::path::{Path, PathBuf};

use anyhow::anyhow;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use super::{extract_session_id_from_jsonl, planned_handoff_path, truncate_session_id};
use crate::commands::index::{indexed_codex_stamp, CodexSourceStamp};
use crate::db::queries::{get_session, SessionRow};
use crate::discovery::codex::rollout_uuid;
use crate::error::GaalError;
use crate::parser::types::Engine;

pub(super) fn check_source_id(
    conn: &Connection,
    path: &Path,
    id: &str,
) -> Result<String, GaalError> {
    let native = extract_session_id_from_jsonl(path, "codex")
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            GaalError::ParseError("Codex source has no readable session_meta identity".into())
        })?;
    // A previously indexed import can have an arbitrary filename. Its
    // recorded thread UUID is authoritative even before its first handoff.
    crate::source::validate_codex_identity(Some(conn), Some(id), path, Some(&native))?;
    Ok(native)
}

pub(crate) fn timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value).ok().map(|t| t.to_utc())
}

pub(crate) fn latest_event(last: Option<&str>, ended: Option<&str>) -> Option<DateTime<Utc>> {
    last.and_then(timestamp).max(ended.and_then(timestamp))
}

#[derive(Debug, Serialize, Deserialize)]
struct Snapshot {
    version: u8,
    captured_at: DateTime<Utc>,
    native_id: String,
    source: CodexSourceStamp,
    covered_through: Option<DateTime<Utc>>,
    changed_during_generation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artifact_crc32: Option<u32>,
}

#[derive(PartialEq, Eq)]
struct Previous {
    generated_at: Option<String>,
    content_path: Option<String>,
    snapshot: Option<String>,
}

fn previous(conn: &Connection, id: &str) -> Result<Option<Previous>, GaalError> {
    Ok(conn
        .query_row(
            "SELECT h.generated_at, h.content_path, c.snapshot FROM handoffs h
             LEFT JOIN handoff_coverage c ON c.session_id=h.session_id AND c.generated_at=h.generated_at
             WHERE h.session_id=?1",
            [id],
            |row| Ok(Previous {
                generated_at: row.get(0)?, content_path: row.get(1)?, snapshot: row.get(2)?,
            }),
        )
        .optional()?)
}

fn existing_file(path: &Path) -> Result<Option<CodexSourceStamp>, GaalError> {
    match CodexSourceStamp::read(path) {
        Ok(stamp) => Ok(Some(stamp)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) struct Generation {
    previous: Option<Previous>,
    output: PathBuf,
    original_output: Option<CodexSourceStamp>,
    snapshot: Option<Snapshot>,
}

pub(super) struct Publication {
    pub path: PathBuf,
    pub generated_at: String,
    pub snapshot: Option<String>,
    pub coverage: Coverage,
}

impl Generation {
    pub fn start(
        conn: &Connection,
        session: &SessionRow,
        missing_only: bool,
    ) -> Result<Self, GaalError> {
        let previous = previous(conn, &session.id)?;
        let output = planned_handoff_path(conn, &session.id, &session.engine, &session.started_at)?;
        let original_output = existing_file(&output)?;
        if missing_only && (previous.is_some() || original_output.is_some()) {
            return Err(anyhow!("handoff already exists; a batch cannot overwrite it").into());
        }
        let snapshot = if session.engine == "codex" {
            let path = Path::new(&session.jsonl_path);
            let source = CodexSourceStamp::read(path)?;
            let captured_at = Utc::now();
            let native_id = check_source_id(conn, path, &session.id)?;
            // Explicitly supplied sources can have nonstandard filenames.
            // Check the last verified full identity in addition to the short ID.
            let prior = previous
                .as_ref()
                .and_then(|p| p.snapshot.as_deref())
                .and_then(|v| serde_json::from_str::<Snapshot>(v).ok());
            if prior.is_some_and(|p| !p.native_id.eq_ignore_ascii_case(&native_id)) {
                return Err(anyhow!("native Codex identity differs from the previous handoff; check the indexed source").into());
            }
            // Only ascribe an event time if the indexed cursor belongs to
            // the input we are about to render. Never use generation finish.
            let covered_through = if session.last_indexed_offset > 0
                && source.size == session.last_indexed_offset as u64
                && indexed_codex_stamp(conn, &session.id)?.as_ref() == Some(&source)
            {
                latest_event(
                    session.last_event_at.as_deref(),
                    session.ended_at.as_deref(),
                )
            } else {
                None
            };
            Some(Snapshot {
                version: 1,
                captured_at,
                native_id,
                source,
                covered_through,
                changed_during_generation: false,
                artifact_crc32: None,
            })
        } else {
            // Other backends can fall back to cached markdown or DB facts.
            // These do not yet establish a verified native source cursor.
            None
        };
        Ok(Self {
            previous,
            output,
            original_output,
            snapshot,
        })
    }

    pub fn input_stamp(&self) -> Option<&CodexSourceStamp> {
        self.snapshot.as_ref().map(|snapshot| &snapshot.source)
    }

    pub fn check(
        mut self,
        tx: &Transaction<'_>,
        session: &SessionRow,
    ) -> Result<Publication, GaalError> {
        if self.previous != previous(tx, &session.id)?
            || self.original_output != existing_file(&self.output)?
        {
            return Err(anyhow!(
                "another writer changed this handoff during generation; kept the newer result"
            )
            .into());
        }
        let latest =
            get_session(tx, &session.id)?.ok_or_else(|| GaalError::NotFound(session.id.clone()))?;
        if latest.engine != session.engine || latest.started_at != session.started_at {
            return Err(anyhow!(
                "indexed session identity changed during generation; kept previous handoff"
            )
            .into());
        }
        if let Some(snap) = &mut self.snapshot {
            let path = crate::source::current_path(&latest.engine, &latest.jsonl_path);
            let now = CodexSourceStamp::read(&path)?;
            if check_source_id(tx, &path, &session.id)? != snap.native_id
                || now.device != snap.source.device
                || now.inode != snap.source.inode
                || (now != snap.source && now.size <= snap.source.size)
            {
                return Err(anyhow!("Codex source was replaced or rewritten during generation; kept previous handoff").into());
            }
            snap.changed_during_generation = now != snap.source;
        }
        let generated_at = Utc::now().to_rfc3339();
        let snapshot = self
            .snapshot
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| GaalError::Internal(format!("encode handoff provenance: {e}")))?;
        let coverage = evaluate(
            &latest.id,
            &latest.engine,
            &latest.jsonl_path,
            Some(latest.last_indexed_offset),
            latest_event(latest.last_event_at.as_deref(), latest.ended_at.as_deref()),
            Some(&generated_at),
            snapshot.as_deref(),
        );
        Ok(Publication {
            path: self.output,
            generated_at,
            snapshot,
            coverage,
        })
    }
}

impl Publication {
    /// Bind the exact emitted metadata and body to the DB record. Exclude the
    /// snapshot line itself from the checksum and compare it verbatim on read.
    /// CRC32 detects accidental edits or replacement, not hostile forgery.
    pub fn bind_document(&mut self, frontmatter: &mut String, body: &str) -> Result<(), GaalError> {
        let Some(raw) = self.snapshot.as_mut() else {
            return Ok(());
        };
        let mut snapshot: Snapshot = serde_json::from_str(raw)
            .map_err(|e| GaalError::Internal(format!("decode handoff provenance: {e}")))?;
        snapshot.artifact_crc32 = Some(document_crc(frontmatter, body));
        *raw = serde_json::to_string(&snapshot)
            .map_err(|e| GaalError::Internal(format!("encode handoff provenance: {e}")))?;
        let end = frontmatter
            .strip_suffix("---\n\n")
            .ok_or_else(|| GaalError::Internal("handoff frontmatter is not closed".into()))?
            .len();
        frontmatter.insert_str(end, &format!("coverage_snapshot: {raw}\n"));
        Ok(())
    }

    pub fn upsert(&self, tx: &Transaction<'_>, id: &str) -> Result<(), GaalError> {
        if let Some(snapshot) = &self.snapshot {
            tx.execute(
                "INSERT INTO handoff_coverage(session_id, generated_at, snapshot) VALUES (?1, ?2, ?3)
                ON CONFLICT(session_id) DO UPDATE SET generated_at=excluded.generated_at, snapshot=excluded.snapshot",
                [id, &self.generated_at, snapshot],
            )?;
        } else {
            tx.execute("DELETE FROM handoff_coverage WHERE session_id=?1", [id])?;
        }
        Ok(())
    }
}

fn document_crc(prefix: &str, suffix: &str) -> u32 {
    let mut checksum = crc32fast::Hasher::new();
    checksum.update(prefix.as_bytes());
    checksum.update(suffix.as_bytes());
    checksum.finalize()
}

pub(crate) fn document_matches(
    text: &str,
    id: &str,
    generated_at: Option<&str>,
    expected_snapshot: &str,
) -> bool {
    let Some((header, _)) = text
        .strip_prefix("---\n")
        .and_then(|s| s.split_once("\n---\n\n"))
    else {
        return false;
    };
    let field = |name: &str| {
        let mut matches = header
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim());
        let value = matches.next()?;
        matches.next().is_none().then_some(value)
    };
    if field("session_id") != Some(crate::util::session_artifact_id("codex", id).as_str())
        || field("engine") != Some("codex")
        || generated_at.is_none()
        || field("generated_at") != generated_at
        || field("coverage_snapshot") != Some(expected_snapshot)
    {
        return false;
    }
    let Some((prefix, suffix)) =
        text.split_once(&format!("coverage_snapshot: {expected_snapshot}\n"))
    else {
        return false;
    };
    serde_json::from_str::<Snapshot>(expected_snapshot).is_ok_and(|snapshot| {
        snapshot.version == 1
            && (snapshot.native_id == id
                || truncate_session_id(&snapshot.native_id, &Engine::Codex) == id)
            && snapshot.artifact_crc32 == Some(document_crc(prefix, suffix))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Current,
    Stale,
    Unknown,
}

impl State {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Coverage {
    pub coverage: State,
    pub coverage_reason: &'static str,
    pub covered_through: Option<DateTime<Utc>>,
    pub latest_activity_at: Option<DateTime<Utc>>,
}

pub(crate) fn evaluate(
    id: &str,
    engine: &str,
    path: &str,
    indexed_offset: Option<i64>,
    latest_activity_at: Option<DateTime<Utc>>,
    generated_at: Option<&str>,
    snapshot: Option<&str>,
) -> Coverage {
    let generated = generated_at.and_then(timestamp);
    let snapshot = snapshot
        .and_then(|value| serde_json::from_str::<Snapshot>(value).ok())
        .filter(|s| {
            s.version == 1
                && engine == "codex"
                && (s.native_id == id || truncate_session_id(&s.native_id, &Engine::Codex) == id)
        });
    let covered_through = snapshot.as_ref().and_then(|s| s.covered_through);
    let result = |coverage, coverage_reason| Coverage {
        coverage,
        coverage_reason,
        covered_through,
        latest_activity_at,
    };
    if snapshot
        .as_ref()
        .is_some_and(|s| s.changed_during_generation)
    {
        return result(State::Stale, "source_grew_during_generation");
    }
    if latest_activity_at
        .zip(covered_through.or(generated))
        .is_some_and(|(last, at)| last > at)
    {
        return result(State::Stale, "newer_indexed_activity");
    }
    let Some(snap) = snapshot else {
        return result(State::Unknown, "no_verified_snapshot");
    };
    let source = crate::source::current_path(engine, path);
    let Ok(now) = CodexSourceStamp::read(&source) else {
        return result(State::Unknown, "source_unavailable");
    };
    if now != snap.source
        || rollout_uuid(&source).is_some_and(|uuid| !uuid.eq_ignore_ascii_case(&snap.native_id))
    {
        return result(State::Stale, "source_changed");
    }
    if indexed_offset.and_then(|value| u64::try_from(value).ok()) != Some(snap.source.size)
        || latest_activity_at
            .zip(covered_through)
            .is_some_and(|(latest, covered)| latest < covered)
    {
        return result(State::Unknown, "index_behind_snapshot");
    }
    if generated.is_none()
        || latest_activity_at.is_none()
        || covered_through.is_none()
        || generated.is_some_and(|at| at < snap.captured_at)
    {
        return result(State::Unknown, "incomplete_watermark");
    }
    result(State::Current, "source_snapshot_matches")
}
