use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{named_params, Connection, ErrorCode, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{Map as JsonMap, Number, Value};

use crate::error::GaalError;
use crate::model::{Fact, HandoffRecord};

const HERMES_ALIAS_SCHEME: &str = "hermes-fnv64-base32-8-v1";
const GROK_ALIAS_SCHEME: &str = "grok-uuid-last8-v1";
const GROK_ALIAS_UNAVAILABLE_SCHEME: &str = "grok-uuid-last8-unavailable-v1";
const MAX_ALIAS_COLLISION_RETRIES: u32 = 1024;

/// Database-level session row, flattened to only SQLite-backed fields.
#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: String,
    pub engine: String,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub exit_signal: Option<String>,
    pub last_event_at: Option<String>,
    pub parent_id: Option<String>,
    pub session_type: String,
    pub jsonl_path: String,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tools: i64,
    pub total_turns: i64,
    pub peak_context: i64,
    pub last_indexed_offset: i64,
    /// Subagent type from Agent tool_use input (e.g. "gsd-heavy", "Explore").
    pub subagent_type: Option<String>,
    /// Root-level session summary (e.g. Gemini `summary` field), used as headline fallback.
    pub gemini_summary: Option<String>,
}

/// Filters for listing sessions.
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub engine: Option<String>,
    pub turn_model: Option<String>,
    pub effort: Option<String>,
    pub hide_noise: bool,
    pub session_type: Option<String>,
    pub since: Option<String>,
    pub before: Option<String>,
    pub cwd: Option<String>,
    pub tag: Option<String>,
    pub sort_by: Option<String>,
    pub limit: Option<i64>,
    pub include_subagents: bool,
    pub subagent_type: Option<String>,
}

/// Filters for source-rendered activity slices.
#[derive(Debug, Clone, Default)]
pub struct ActivityFilter {
    pub engine: Option<String>,
    pub since: String,
    pub before: String,
    pub cwd: Option<String>,
    pub include_subagents: bool,
    pub limit: Option<i64>,
}

/// Supported fact types for `who` queries and fact filtering.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FactType {
    FileRead,
    FileWrite,
    Command,
    Error,
    GitOp,
    UserPrompt,
    AssistantReply,
    TaskSpawn,
}

impl FactType {
    fn as_str(&self) -> &'static str {
        match self {
            Self::FileRead => "file_read",
            Self::FileWrite => "file_write",
            Self::Command => "command",
            Self::Error => "error",
            Self::GitOp => "git_op",
            Self::UserPrompt => "user_prompt",
            Self::AssistantReply => "assistant_reply",
            Self::TaskSpawn => "task_spawn",
        }
    }
}

impl std::fmt::Display for FactType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Filters for `query_who`.
#[derive(Debug, Clone, Default)]
pub struct WhoFilter {
    pub fact_types: Vec<FactType>,
    pub subject_pattern: Option<String>,
    pub since: Option<String>,
    pub before: Option<String>,
    pub cwd: Option<String>,
    pub engine: Option<String>,
    pub tag: Option<String>,
    pub failed_only: bool,
    pub limit: Option<i64>,
}

/// A single match row for `query_who`.
#[derive(Debug, Clone)]
pub struct WhoResult {
    pub session_id: String,
    pub engine: String,
    pub ts: String,
    pub fact_type: String,
    pub subject: Option<String>,
    pub detail: Option<String>,
    pub exit_code: Option<i64>,
    pub success: Option<bool>,
    pub session_headline: Option<String>,
    pub session_type: String,
    pub parent_id: Option<String>,
}

/// Database index status snapshot.
#[derive(Debug, Clone, Default)]
pub struct IndexStatus {
    pub db_size_bytes: u64,
    pub sessions_total: i64,
    pub sessions_by_engine: HashMap<String, i64>,
    pub facts_total: i64,
    pub handoffs_total: i64,
    pub last_indexed_at: Option<String>,
    pub oldest_session: Option<String>,
    pub newest_session: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceArtifactRecord {
    pub session_id: String,
    pub role: String,
    pub rel_path: String,
    pub visibility: String,
    pub size_bytes: i64,
    pub mtime_unix: Option<i64>,
    pub fingerprint: i64,
    pub parse_status: String,
    pub visible_count: i64,
    pub private_count: i64,
    pub redacted_count: i64,
    pub unknown_count: i64,
    pub malformed_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrokSessionMetaRecord {
    pub session_id: String,
    pub agent_name: Option<String>,
    pub chat_format_version: Option<i64>,
    pub current_model_id: Option<String>,
    pub reasoning_effort: Option<String>,
    pub sandbox_profile: Option<String>,
    pub source_schema_version: String,
    pub visibility_policy_version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParserObservationRecord {
    pub session_id: String,
    pub parser: String,
    pub severity: String,
    pub kind: String,
    pub message: String,
    pub source_role: Option<String>,
    pub source_ref: Option<String>,
    pub count: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GrokSourceState {
    pub meta: Option<GrokSessionMetaRecord>,
    pub artifacts: Vec<SourceArtifactRecord>,
    pub observations: Vec<ParserObservationRecord>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GrokDiagnosticSummary {
    pub sessions_with_artifacts: i64,
    pub source_artifacts: i64,
    pub parser_observations: i64,
    pub unknown_records: i64,
    pub malformed_records: i64,
    pub private_records: i64,
    pub redacted_records: i64,
}

/// Aggregate counters for a filtered session set.
#[derive(Debug, Clone, Default)]
pub struct AggregateResult {
    pub sessions: i64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub estimated_cost_usd: Option<f64>,
    pub by_engine: HashMap<String, i64>,
}

/// Insert or update a session row by primary key.
pub fn upsert_session(conn: &Connection, session: &SessionRow) -> Result<(), GaalError> {
    conn.execute(
        r#"
        INSERT INTO sessions (
            id, engine, model, cwd, started_at, ended_at, exit_signal, last_event_at,
            parent_id, session_type, jsonl_path, total_input_tokens, total_output_tokens,
            cache_read_tokens, cache_creation_tokens, reasoning_tokens,
            total_tools, total_turns, peak_context, last_indexed_offset, subagent_type,
            gemini_summary
        )
        VALUES (
            :id, :engine, :model, :cwd, :started_at, :ended_at, :exit_signal, :last_event_at,
            :parent_id, :session_type, :jsonl_path, :total_input_tokens, :total_output_tokens,
            :cache_read_tokens, :cache_creation_tokens, :reasoning_tokens,
            :total_tools, :total_turns, :peak_context, :last_indexed_offset, :subagent_type,
            :gemini_summary
        )
        ON CONFLICT(id) DO UPDATE SET
            engine = excluded.engine,
            model = excluded.model,
            cwd = excluded.cwd,
            started_at = excluded.started_at,
            ended_at = excluded.ended_at,
            exit_signal = excluded.exit_signal,
            last_event_at = excluded.last_event_at,
            parent_id = excluded.parent_id,
            session_type = excluded.session_type,
            jsonl_path = excluded.jsonl_path,
            total_input_tokens = excluded.total_input_tokens,
            total_output_tokens = excluded.total_output_tokens,
            cache_read_tokens = excluded.cache_read_tokens,
            cache_creation_tokens = excluded.cache_creation_tokens,
            reasoning_tokens = excluded.reasoning_tokens,
            total_tools = excluded.total_tools,
            total_turns = excluded.total_turns,
            peak_context = excluded.peak_context,
            last_indexed_offset = excluded.last_indexed_offset,
            subagent_type = excluded.subagent_type,
            gemini_summary = excluded.gemini_summary
        "#,
        named_params! {
            ":id": &session.id,
            ":engine": &session.engine,
            ":model": &session.model,
            ":cwd": &session.cwd,
            ":started_at": &session.started_at,
            ":ended_at": &session.ended_at,
            ":exit_signal": &session.exit_signal,
            ":last_event_at": &session.last_event_at,
            ":parent_id": &session.parent_id,
            ":session_type": &session.session_type,
            ":jsonl_path": &session.jsonl_path,
            ":total_input_tokens": session.total_input_tokens,
            ":total_output_tokens": session.total_output_tokens,
            ":cache_read_tokens": session.cache_read_tokens,
            ":cache_creation_tokens": session.cache_creation_tokens,
            ":reasoning_tokens": session.reasoning_tokens,
            ":total_tools": session.total_tools,
            ":total_turns": session.total_turns,
            ":peak_context": session.peak_context,
            ":last_indexed_offset": session.last_indexed_offset,
            ":subagent_type": &session.subagent_type,
            ":gemini_summary": &session.gemini_summary,
        },
    )
    .map_err(db_err)?;
    match session.engine.as_str() {
        "hermes" => {
            register_hermes_alias(conn, &session.id)?;
        }
        "grok" => {
            register_grok_alias(conn, &session.id)?;
        }
        _ => {}
    }
    Ok(())
}

pub fn replace_grok_source_state(
    conn: &Connection,
    session_id: &str,
    state: &GrokSourceState,
) -> Result<(), GaalError> {
    conn.execute(
        "DELETE FROM source_artifacts WHERE session_id = :session_id",
        named_params! { ":session_id": session_id },
    )
    .map_err(db_err)?;
    conn.execute(
        "DELETE FROM grok_session_meta WHERE session_id = :session_id",
        named_params! { ":session_id": session_id },
    )
    .map_err(db_err)?;
    conn.execute(
        "DELETE FROM parser_observations WHERE session_id = :session_id AND parser = 'grok'",
        named_params! { ":session_id": session_id },
    )
    .map_err(db_err)?;

    if let Some(meta) = &state.meta {
        conn.execute(
            r#"
            INSERT INTO grok_session_meta (
                session_id, agent_name, chat_format_version, current_model_id,
                reasoning_effort, sandbox_profile, source_schema_version,
                visibility_policy_version
            )
            VALUES (
                :session_id, :agent_name, :chat_format_version, :current_model_id,
                :reasoning_effort, :sandbox_profile, :source_schema_version,
                :visibility_policy_version
            )
            "#,
            named_params! {
                ":session_id": session_id,
                ":agent_name": &meta.agent_name,
                ":chat_format_version": meta.chat_format_version,
                ":current_model_id": &meta.current_model_id,
                ":reasoning_effort": &meta.reasoning_effort,
                ":sandbox_profile": &meta.sandbox_profile,
                ":source_schema_version": &meta.source_schema_version,
                ":visibility_policy_version": &meta.visibility_policy_version,
            },
        )
        .map_err(db_err)?;
    }

    for artifact in &state.artifacts {
        conn.execute(
            r#"
            INSERT INTO source_artifacts (
                session_id, role, rel_path, visibility, size_bytes, mtime_unix,
                fingerprint, parse_status, visible_count, private_count,
                redacted_count, unknown_count, malformed_count
            )
            VALUES (
                :session_id, :role, :rel_path, :visibility, :size_bytes, :mtime_unix,
                :fingerprint, :parse_status, :visible_count, :private_count,
                :redacted_count, :unknown_count, :malformed_count
            )
            "#,
            named_params! {
                ":session_id": session_id,
                ":role": &artifact.role,
                ":rel_path": &artifact.rel_path,
                ":visibility": &artifact.visibility,
                ":size_bytes": artifact.size_bytes,
                ":mtime_unix": artifact.mtime_unix,
                ":fingerprint": artifact.fingerprint,
                ":parse_status": &artifact.parse_status,
                ":visible_count": artifact.visible_count,
                ":private_count": artifact.private_count,
                ":redacted_count": artifact.redacted_count,
                ":unknown_count": artifact.unknown_count,
                ":malformed_count": artifact.malformed_count,
            },
        )
        .map_err(db_err)?;
    }

    for observation in &state.observations {
        conn.execute(
            r#"
            INSERT INTO parser_observations (
                session_id, parser, severity, kind, message, source_role, source_ref, count
            )
            VALUES (
                :session_id, :parser, :severity, :kind, :message, :source_role, :source_ref, :count
            )
            "#,
            named_params! {
                ":session_id": session_id,
                ":parser": &observation.parser,
                ":severity": &observation.severity,
                ":kind": &observation.kind,
                ":message": &observation.message,
                ":source_role": &observation.source_role,
                ":source_ref": &observation.source_ref,
                ":count": observation.count,
            },
        )
        .map_err(db_err)?;
    }

    Ok(())
}

pub fn get_grok_source_state(
    conn: &Connection,
    session_id: &str,
) -> Result<GrokSourceState, GaalError> {
    let meta = conn
        .query_row(
            r#"
            SELECT session_id, agent_name, chat_format_version, current_model_id,
                   reasoning_effort, sandbox_profile, source_schema_version,
                   visibility_policy_version
            FROM grok_session_meta
            WHERE session_id = :session_id
            "#,
            named_params! { ":session_id": session_id },
            |row| {
                Ok(GrokSessionMetaRecord {
                    session_id: row.get(0)?,
                    agent_name: row.get(1)?,
                    chat_format_version: row.get(2)?,
                    current_model_id: row.get(3)?,
                    reasoning_effort: row.get(4)?,
                    sandbox_profile: row.get(5)?,
                    source_schema_version: row.get(6)?,
                    visibility_policy_version: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(db_err)?;

    let mut artifacts_stmt = conn
        .prepare(
            r#"
            SELECT session_id, role, rel_path, visibility, size_bytes, mtime_unix,
                   fingerprint, parse_status, visible_count, private_count,
                   redacted_count, unknown_count, malformed_count
            FROM source_artifacts
            WHERE session_id = :session_id
            ORDER BY role, rel_path
            "#,
        )
        .map_err(db_err)?;
    let artifacts = artifacts_stmt
        .query_map(named_params! { ":session_id": session_id }, |row| {
            Ok(SourceArtifactRecord {
                session_id: row.get(0)?,
                role: row.get(1)?,
                rel_path: row.get(2)?,
                visibility: row.get(3)?,
                size_bytes: row.get(4)?,
                mtime_unix: row.get(5)?,
                fingerprint: row.get(6)?,
                parse_status: row.get(7)?,
                visible_count: row.get(8)?,
                private_count: row.get(9)?,
                redacted_count: row.get(10)?,
                unknown_count: row.get(11)?,
                malformed_count: row.get(12)?,
            })
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;

    let mut observations_stmt = conn
        .prepare(
            r#"
            SELECT session_id, parser, severity, kind, message, source_role, source_ref, count
            FROM parser_observations
            WHERE session_id = :session_id AND parser = 'grok'
            ORDER BY severity DESC, kind, source_role
            "#,
        )
        .map_err(db_err)?;
    let observations = observations_stmt
        .query_map(named_params! { ":session_id": session_id }, |row| {
            Ok(ParserObservationRecord {
                session_id: row.get(0)?,
                parser: row.get(1)?,
                severity: row.get(2)?,
                kind: row.get(3)?,
                message: row.get(4)?,
                source_role: row.get(5)?,
                source_ref: row.get(6)?,
                count: row.get(7)?,
            })
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;

    Ok(GrokSourceState {
        meta,
        artifacts,
        observations,
    })
}

pub fn get_grok_diagnostic_summary(conn: &Connection) -> Result<GrokDiagnosticSummary, GaalError> {
    let sessions_with_artifacts = conn
        .query_row(
            "SELECT COUNT(DISTINCT session_id) FROM source_artifacts",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(db_err)?;
    let source_artifacts = conn
        .query_row("SELECT COUNT(*) FROM source_artifacts", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(db_err)?;
    let parser_observations = conn
        .query_row(
            "SELECT COUNT(*) FROM parser_observations WHERE parser = 'grok'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(db_err)?;
    let (unknown_records, malformed_records, private_records, redacted_records) = conn
        .query_row(
            r#"
            SELECT
                COALESCE(SUM(unknown_count), 0),
                COALESCE(SUM(malformed_count), 0),
                COALESCE(SUM(private_count), 0),
                COALESCE(SUM(redacted_count), 0)
            FROM source_artifacts
            "#,
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .map_err(db_err)?;

    Ok(GrokDiagnosticSummary {
        sessions_with_artifacts,
        source_artifacts,
        parser_observations,
        unknown_records,
        malformed_records,
        private_records,
        redacted_records,
    })
}

/// Ensure every existing Hermes session has a durable alias row.
///
/// This is invoked during DB initialization so databases created before the
/// alias registry can resolve existing Hermes sessions by alias without a
/// forced reindex.
pub fn backfill_hermes_aliases(conn: &Connection) -> Result<(), GaalError> {
    let mut stmt = conn
        .prepare(
            r#"
            SELECT id
            FROM sessions
            WHERE engine = 'hermes'
            ORDER BY started_at ASC, id ASC
            "#,
        )
        .map_err(db_err)?;
    let mut rows = stmt.query([]).map_err(db_err)?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        ids.push(row.get::<_, String>(0).map_err(db_err)?);
    }
    drop(rows);
    drop(stmt);

    for id in ids {
        register_hermes_alias(conn, &id)?;
    }
    Ok(())
}

/// Ensure every existing Grok session has its last-8 lookup alias when unique.
pub fn backfill_grok_aliases(conn: &Connection) -> Result<(), GaalError> {
    let mut stmt = conn
        .prepare(
            r#"
            SELECT id
            FROM sessions
            WHERE engine = 'grok'
            ORDER BY started_at ASC, id ASC
            "#,
        )
        .map_err(db_err)?;
    let mut rows = stmt.query([]).map_err(db_err)?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        ids.push(row.get::<_, String>(0).map_err(db_err)?);
    }
    drop(rows);
    drop(stmt);

    for id in ids {
        register_grok_alias(conn, &id)?;
    }
    Ok(())
}

/// Register or fetch the deterministic 8-character alias for a Hermes session.
///
/// The first candidate hashes `hermes:` plus the full native session id. If the
/// alias is already assigned to a different session, subsequent candidates add a
/// deterministic counter salt until a free alias is found.
pub fn register_hermes_alias(conn: &Connection, session_id: &str) -> Result<String, GaalError> {
    if let Some(alias) = get_session_alias(conn, "hermes", session_id)? {
        return Ok(alias);
    }

    for counter in 0..=MAX_ALIAS_COLLISION_RETRIES {
        let alias = crate::util::hermes_alias_candidate(session_id, counter);
        if canonical_session_id_exists(conn, &alias)? {
            continue;
        }
        let existing = session_id_for_alias(conn, &alias, Some("hermes"))?;
        match existing.as_deref() {
            Some(existing_id) if existing_id == session_id => return Ok(alias),
            Some(_) => continue,
            None => {
                let inserted = insert_alias_row(
                    conn,
                    &alias,
                    session_id,
                    "hermes",
                    HERMES_ALIAS_SCHEME,
                    counter,
                );
                match inserted {
                    Ok(()) => return Ok(alias),
                    Err(err) if is_constraint_violation(&err) => {
                        if let Some(alias) = get_session_alias(conn, "hermes", session_id)? {
                            return Ok(alias);
                        }
                        continue;
                    }
                    Err(err) => return Err(db_err(err)),
                }
            }
        }
    }

    Err(GaalError::Internal(format!(
        "failed to allocate Hermes alias for {session_id} after {MAX_ALIAS_COLLISION_RETRIES} retries"
    )))
}

/// Register the Codex-style last-8 lookup alias for a Grok session.
///
/// Grok aliases are convenience handles only. If a collision appears, the
/// shared alias is removed so it cannot silently resolve to the wrong full UUID.
pub fn register_grok_alias(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<String>, GaalError> {
    if let Some(alias) = get_session_alias(conn, "grok", session_id)? {
        return Ok(Some(alias));
    }

    let Some(alias) = crate::util::grok_alias_candidate(session_id) else {
        mark_grok_alias_unavailable(conn, session_id)?;
        return Ok(None);
    };
    if canonical_session_id_exists(conn, &alias)? {
        mark_grok_alias_unavailable(conn, session_id)?;
        return Ok(None);
    }

    let existing = session_id_for_alias(conn, &alias, Some("grok"))?;
    match existing.as_deref() {
        Some(existing_id) if existing_id == session_id => {
            clear_grok_alias_unavailable(conn, session_id)?;
            Ok(Some(alias))
        }
        Some(_) => {
            conn.execute(
                r#"
                DELETE FROM session_aliases
                WHERE alias = :alias
                  AND engine = 'grok'
                  AND scheme = :scheme
                "#,
                named_params! {
                    ":alias": &alias,
                    ":scheme": GROK_ALIAS_SCHEME,
                },
            )
            .map_err(db_err)?;
            mark_grok_alias_unavailable(conn, existing.as_deref().unwrap_or_default())?;
            mark_grok_alias_unavailable(conn, session_id)?;
            Ok(None)
        }
        None => match insert_alias_row(conn, &alias, session_id, "grok", GROK_ALIAS_SCHEME, 0) {
            Ok(()) => {
                clear_grok_alias_unavailable(conn, session_id)?;
                Ok(Some(alias))
            }
            Err(err) if is_constraint_violation(&err) => {
                mark_grok_alias_unavailable(conn, session_id)?;
                Ok(None)
            }
            Err(err) => Err(db_err(err)),
        },
    }
}

pub fn get_session_alias(
    conn: &Connection,
    engine: &str,
    session_id: &str,
) -> Result<Option<String>, GaalError> {
    let Some(scheme) = alias_scheme(engine) else {
        return Ok(None);
    };
    conn.query_row(
        r#"
        SELECT alias
        FROM session_aliases
        WHERE session_id = :session_id
          AND engine = :engine
          AND scheme = :scheme
        LIMIT 1
        "#,
        named_params! {
            ":session_id": session_id,
            ":engine": engine,
            ":scheme": scheme,
        },
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(db_err)
}

pub fn artifact_id_for_session(
    conn: &Connection,
    session: &SessionRow,
) -> Result<String, GaalError> {
    if session.engine == "hermes" {
        return Ok(get_session_alias(conn, &session.engine, &session.id)?
            .unwrap_or_else(|| crate::util::session_artifact_id(&session.engine, &session.id)));
    }

    Ok(crate::util::session_artifact_id(
        &session.engine,
        &session.id,
    ))
}

pub fn display_id_for_session(
    conn: &Connection,
    engine: &str,
    session_id: &str,
) -> Result<String, GaalError> {
    if engine == "hermes" {
        return Ok(get_session_alias(conn, engine, session_id)?
            .unwrap_or_else(|| crate::util::session_artifact_id(engine, session_id)));
    }

    Ok(crate::util::session_artifact_id(engine, session_id))
}

pub(crate) fn codex_source_key(id: &str) -> String {
    format!("codex:source:{id}")
}

/// Resolve the original native identity without consulting a mutable file.
/// Imports can lack a UUID in their filename. Read only the identity field
/// from the stored source state so changes in replay format do not matter.
pub(crate) fn codex_thread_id(
    conn: &Connection,
    id: &str,
    indexed_path: &std::path::Path,
) -> Result<Option<String>, GaalError> {
    if let Some(uuid) = crate::discovery::codex::rollout_uuid(indexed_path) {
        return Ok(Some(uuid.to_owned()));
    }
    if id.len() == 36 {
        return Ok(Some(id.to_owned()));
    }
    if !table_exists(conn, "meta")? {
        return Ok(None);
    }
    let Some(raw) = get_meta(conn, &codex_source_key(id))? else {
        return Ok(None);
    };
    #[derive(serde::Deserialize)]
    struct Identity {
        imported_thread: Option<String>,
    }
    let identity: Identity = serde_json::from_str(&raw)
        .map_err(|_| GaalError::ParseError(format!("Invalid Codex source state for {id}")))?;
    Ok(identity.imported_thread)
}

pub fn resolve_session_ids(
    conn: &Connection,
    reference: &str,
    engine: Option<&str>,
) -> Result<Vec<String>, GaalError> {
    let mut ids = Vec::new();

    let exact_ids = exact_session_ids(conn, reference, engine)?;
    let has_exact = !exact_ids.is_empty();
    for id in exact_ids {
        push_unique(&mut ids, id);
    }

    // Preserve exact DB IDs and aliases. For a full native Codex UUID, verify
    // the entire identifier against the rollout rather than trusting its suffix.
    if !has_exact
        && engine.is_none_or(|name| name == "codex")
        && reference.len() == 36
        && reference.is_ascii()
    {
        let suffix = reference[28..].to_ascii_lowercase();
        let mut stmt = conn.prepare(
            "SELECT id,jsonl_path FROM sessions
            WHERE engine='codex' AND (id=?1 OR length(id)>8)",
        )?;
        let candidates = stmt.query_map([suffix], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for candidate in candidates {
            let (id, path) = candidate?;
            if codex_thread_id(conn, &id, std::path::Path::new(&path))?
                .is_some_and(|uuid| uuid.eq_ignore_ascii_case(reference))
            {
                push_unique(&mut ids, id);
            }
        }
        if !ids.is_empty() {
            return Ok(ids);
        }
    }

    let alias_reference = reference.to_ascii_lowercase();
    if !has_exact
        && (crate::util::is_hermes_alias(&alias_reference)
            || crate::util::is_grok_alias(&alias_reference))
    {
        if let Some(id) = session_id_for_alias(conn, &alias_reference, engine)? {
            push_unique(&mut ids, id);
        }
    }

    if !has_exact {
        for id in prefix_session_ids(conn, reference, engine)? {
            push_unique(&mut ids, id);
        }
    }

    Ok(ids)
}

/// Return true when the alias registry is missing rows for Grok sessions.
pub fn grok_alias_registry_needs_migration(conn: &Connection) -> Result<bool, GaalError> {
    if !table_exists(conn, "sessions")? {
        return Ok(true);
    }
    if !table_exists(conn, "session_aliases")? {
        return Ok(true);
    }

    conn.query_row(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM sessions s
            WHERE s.engine = 'grok'
              AND NOT EXISTS (
                  SELECT 1
                  FROM session_aliases a
                  WHERE a.session_id = s.id
                    AND a.engine = 'grok'
                    AND a.scheme IN (:alias_scheme, :unavailable_scheme)
              )
            LIMIT 1
        )
        "#,
        named_params! {
            ":alias_scheme": GROK_ALIAS_SCHEME,
            ":unavailable_scheme": GROK_ALIAS_UNAVAILABLE_SCHEME,
        },
        |row| row.get::<_, bool>(0),
    )
    .map_err(db_err)
}

/// Return true when the alias registry is absent or missing rows for Hermes sessions.
pub fn hermes_alias_registry_needs_migration(conn: &Connection) -> Result<bool, GaalError> {
    if !table_exists(conn, "sessions")? {
        return Ok(true);
    }
    if !table_exists(conn, "session_aliases")? {
        return Ok(true);
    }

    conn.query_row(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM sessions s
            WHERE s.engine = 'hermes'
              AND NOT EXISTS (
                  SELECT 1
                  FROM session_aliases a
                  WHERE a.session_id = s.id
                    AND a.engine = 'hermes'
                    AND a.scheme = :scheme
              )
            LIMIT 1
        )
        "#,
        named_params! { ":scheme": HERMES_ALIAS_SCHEME },
        |row| row.get::<_, bool>(0),
    )
    .map_err(db_err)
}

/// Persist Codex turn evidence in the same transaction as session facts.
/// An append can supply the missing model of a previously announced turn.
pub fn store_codex_turns(
    conn: &Connection,
    session_id: &str,
    turns: &[crate::parser::types::CodexTurn],
    replace: bool,
) -> Result<(), GaalError> {
    let tx = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    if replace {
        conn.execute(
            "DELETE FROM codex_turns WHERE session_id = ?1",
            [session_id],
        )?;
    }
    if !turns.is_empty() {
        let mut stmt = conn.prepare_cached(
            "INSERT INTO codex_turns(session_id,turn_id,ts,model,effort)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(session_id,turn_id) DO UPDATE SET
                ts=COALESCE(codex_turns.ts, excluded.ts),
                model=COALESCE(excluded.model, codex_turns.model),
                effort=COALESCE(excluded.effort, codex_turns.effort)",
        )?;
        for turn in turns {
            stmt.execute(rusqlite::params![
                session_id,
                turn.turn_id,
                turn.ts,
                turn.model,
                turn.effort
            ])?;
        }
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(())
}

/// A native turn plus the number of uniquely attributed modern executions.
#[derive(Debug, Serialize)]
pub struct TurnEvidence {
    #[serde(flatten)]
    pub turn: crate::parser::types::CodexTurn,
    pub commands: u64,
    pub failed_commands: u64,
}

/// None distinguishes pre-migration databases from a session with no turns.
pub fn codex_turns(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<Vec<TurnEvidence>>, GaalError> {
    if !table_exists(conn, "codex_turns")? || !table_exists(conn, "command_executions")? {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(
        "WITH counts AS (
           SELECT e.turn_id, COUNT(*) AS commands,
                  SUM(CASE WHEN f.success=0 OR f.exit_code <> 0 THEN 1 ELSE 0 END) AS failed
           FROM command_executions e JOIN facts f ON e.fact_id=f.id
           WHERE e.session_id=?1 GROUP BY e.turn_id
         )
         SELECT t.turn_id,t.ts,t.model,t.effort,COALESCE(c.commands,0),COALESCE(c.failed,0)
         FROM codex_turns t LEFT JOIN counts c ON c.turn_id=t.turn_id
         WHERE t.session_id=?1 ORDER BY t.rowid",
    )?;
    let rows = stmt
        .query_map([session_id], |row| {
            Ok(TurnEvidence {
                turn: crate::parser::types::CodexTurn {
                    turn_id: row.get(0)?,
                    ts: row.get(1)?,
                    model: row.get(2)?,
                    effort: row.get(3)?,
                },
                commands: row.get(4)?,
                failed_commands: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(rows))
}

/// Insert one fact, or return the existing id for a replayed native execution.
pub fn insert_fact(conn: &Connection, fact: &Fact) -> Result<i64, GaalError> {
    write_facts(conn, std::slice::from_ref(fact))
}

/// Insert a batch atomically. Indexing normally owns a transaction already.
pub fn insert_facts_batch(conn: &Connection, facts: &[Fact]) -> Result<(), GaalError> {
    write_facts(conn, facts).map(|_| ())
}

fn write_facts(conn: &Connection, facts: &[Fact]) -> Result<i64, GaalError> {
    let mut last_id = 0;
    if facts.is_empty() {
        return Ok(last_id);
    }
    let tx = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    let mut insert = conn.prepare_cached(
        "INSERT INTO facts (session_id,ts,turn_number,fact_type,subject,detail,exit_code,success)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?;
    for fact in facts {
        if let Some(exec) = &fact.execution {
            // Distinct script invocations often have identical text and timestamps.
            // Only a repeated native id in this session identifies the same event.
            if let Some(id) = conn
                .prepare_cached(
                    "SELECT fact_id FROM command_executions
                 WHERE session_id=?1 AND thread_id=?2 AND execution_id=?3",
                )?
                .query_row([&fact.session_id, &exec.thread_id, &exec.id], |row| {
                    row.get(0)
                })
                .optional()?
            {
                last_id = id;
                continue;
            }
        }
        last_id = insert.insert(rusqlite::params![
            fact.session_id,
            fact.ts,
            fact.turn_number,
            fact.fact_type.as_str(),
            fact.subject,
            fact.detail,
            fact.exit_code,
            fact.success,
        ])?;
        if let Some(exec) = &fact.execution {
            conn.prepare_cached(
                "INSERT INTO command_executions
                  (fact_id,session_id,thread_id,execution_id,turn_id,model,effort,cwd,status,duration_ms)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            )?.execute(rusqlite::params![
                last_id, fact.session_id, exec.thread_id, exec.id, exec.turn_id, exec.model,
                exec.effort, exec.cwd, exec.status, exec.duration_ms,
            ])?;
        }
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(last_id)
}

/// Insert or update a handoff row by session id.
pub fn upsert_handoff(conn: &Connection, handoff: &HandoffRecord) -> Result<(), GaalError> {
    let map = to_json_object(handoff)?;
    let session_id = required_json_string(&map, "session_id")?;
    let headline = optional_json_string(&map, "headline");
    let projects = optional_json_text(&map, "projects")?;
    let keywords = optional_json_text(&map, "keywords")?;
    let substance = optional_json_i64(&map, "substance").unwrap_or(0);
    let duration_minutes = optional_json_i64(&map, "duration_minutes").unwrap_or(0);
    let generated_at = optional_json_string(&map, "generated_at");
    let generated_by = optional_json_string(&map, "generated_by");
    let content_path = optional_json_string(&map, "content_path");

    conn.execute(
        r#"
        INSERT INTO handoffs (
            session_id, headline, projects, keywords, substance, duration_minutes,
            generated_at, generated_by, content_path
        )
        VALUES (
            :session_id, :headline, :projects, :keywords, :substance, :duration_minutes,
            :generated_at, :generated_by, :content_path
        )
        ON CONFLICT(session_id) DO UPDATE SET
            headline = excluded.headline,
            projects = excluded.projects,
            keywords = excluded.keywords,
            substance = excluded.substance,
            duration_minutes = excluded.duration_minutes,
            generated_at = excluded.generated_at,
            generated_by = excluded.generated_by,
            content_path = excluded.content_path
        "#,
        named_params! {
            ":session_id": &session_id,
            ":headline": &headline,
            ":projects": &projects,
            ":keywords": &keywords,
            ":substance": substance,
            ":duration_minutes": duration_minutes,
            ":generated_at": &generated_at,
            ":generated_by": &generated_by,
            ":content_path": &content_path,
        },
    )
    .map_err(db_err)?;
    Ok(())
}

/// Add a tag to a session.
pub fn add_tag(conn: &Connection, session_id: &str, tag: &str) -> Result<(), GaalError> {
    conn.execute(
        "INSERT OR IGNORE INTO session_tags (session_id, tag) VALUES (:session_id, :tag)",
        named_params! {
            ":session_id": session_id,
            ":tag": tag,
        },
    )
    .map_err(db_err)?;
    Ok(())
}

/// Remove a tag from a session.
pub fn remove_tag(conn: &Connection, session_id: &str, tag: &str) -> Result<(), GaalError> {
    conn.execute(
        "DELETE FROM session_tags WHERE session_id = :session_id AND tag = :tag",
        named_params! {
            ":session_id": session_id,
            ":tag": tag,
        },
    )
    .map_err(db_err)?;
    Ok(())
}

/// Delete a session and its associated facts by id.
pub fn delete_session(conn: &Connection, id: &str) -> Result<(), GaalError> {
    conn.execute(
        "DELETE FROM session_aliases WHERE session_id = :id",
        named_params! { ":id": id },
    )
    .map_err(db_err)?;
    conn.execute(
        "DELETE FROM facts WHERE session_id = :id",
        named_params! { ":id": id },
    )
    .map_err(db_err)?;
    conn.execute(
        "DELETE FROM sessions WHERE id = :id",
        named_params! { ":id": id },
    )
    .map_err(db_err)?;
    Ok(())
}

/// Fetch one session by id.
pub fn get_session(conn: &Connection, id: &str) -> Result<Option<SessionRow>, GaalError> {
    conn.query_row(
        r#"
        SELECT
            id, engine, model, cwd, started_at, ended_at, exit_signal, last_event_at,
            parent_id, session_type, jsonl_path, total_input_tokens, total_output_tokens,
            cache_read_tokens, cache_creation_tokens, reasoning_tokens,
            total_tools, total_turns, peak_context, last_indexed_offset, subagent_type,
            gemini_summary
        FROM sessions
        WHERE id = :id
        "#,
        named_params! { ":id": id },
        row_to_session,
    )
    .optional()
    .map_err(db_err)
}

/// Resolve sessions by an ID prefix, optionally filtering by engine.
pub fn resolve_by_prefix(
    conn: &Connection,
    prefix: &str,
    engine: Option<&str>,
) -> Result<Vec<SessionRow>, GaalError> {
    let ids = resolve_session_ids(conn, prefix, engine)?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(session) = get_session(conn, &id)? {
            out.push(session);
        }
    }
    Ok(out)
}

// Build a predicate shared by list, count, and aggregate. A database from a
// previous release remains readable without auto-migration or spurious misses.
fn turn_condition(conn: &Connection, filter: &ListFilter) -> Result<&'static str, GaalError> {
    if filter.turn_model.is_none() && filter.effort.is_none() {
        return Ok("(:turn_model IS NULL AND :effort IS NULL)");
    }
    if !table_exists(conn, "codex_turns")? {
        return Err(GaalError::ParseError("No Codex turn index. Preview repair with gaal index backfill --engine codex --force --dry-run".into()));
    }
    Ok("s.id IN (SELECT session_id FROM codex_turns
         WHERE (:turn_model IS NULL OR model=:turn_model)
           AND (:effort IS NULL OR effort=:effort))")
}

// Without statistics SQLite can probe every command in the corpus for each
// short Codex session. Limit this correlated probe to the session's own facts.
const NOISE_FILTER: &str = "(:hide_noise=0 OR s.total_tools>0
               OR julianday(COALESCE(s.ended_at,'now')) >= julianday(s.started_at,'+30 seconds')
               OR (s.engine='codex' AND EXISTS (
                   SELECT 1 FROM facts f INDEXED BY idx_facts_session_ts
                   WHERE f.session_id=s.id AND f.fact_type='command'
               )))";

/// List sessions with DB-level filtering.
pub fn list_sessions(conn: &Connection, filter: &ListFilter) -> Result<Vec<SessionRow>, GaalError> {
    query_sessions(conn, filter, false, |row, _| row)
}

/// A bounded listing needs the pre-noise population for its exact totals.
/// Defer pagination until after the caller checks source timestamp offsets.
pub(crate) fn listing_candidates(
    conn: &Connection,
    filter: &ListFilter,
) -> Result<Vec<(SessionRow, bool)>, GaalError> {
    let mut all = filter.clone();
    all.limit = Some(i64::MAX);
    query_sessions(conn, &all, true, |row, visible| (row, visible))
}

fn query_sessions<T>(
    conn: &Connection,
    filter: &ListFilter,
    retain_hidden: bool,
    map: impl Fn(SessionRow, bool) -> T,
) -> Result<Vec<T>, GaalError> {
    let (visibility, keep) = if retain_hidden {
        (NOISE_FILTER, "1")
    } else {
        ("1", NOISE_FILTER)
    };
    let cwd_like = filter.cwd.as_ref().map(|value| format!("%{value}%"));
    let limit = filter.limit.unwrap_or(50).max(1);

    let sort_key = filter
        .sort_by
        .as_deref()
        .unwrap_or("started")
        .to_ascii_lowercase();
    let order_by = match sort_key.as_str() {
        "ended" => "s.ended_at DESC",
        "tokens" => "(s.total_input_tokens + s.total_output_tokens) DESC",
        "cost" => "(s.total_input_tokens + s.total_output_tokens) DESC",
        "duration" => "(strftime('%s', COALESCE(s.ended_at, CURRENT_TIMESTAMP)) - strftime('%s', s.started_at)) DESC",
        _ => "s.started_at DESC",
    };

    let turns = turn_condition(conn, filter)?;
    let sql = format!(
        r#"
        SELECT
            s.id, s.engine, s.model, s.cwd, s.started_at, s.ended_at, s.exit_signal, s.last_event_at,
            s.parent_id, s.session_type, s.jsonl_path, s.total_input_tokens, s.total_output_tokens,
            s.cache_read_tokens, s.cache_creation_tokens, s.reasoning_tokens,
            s.total_tools, s.total_turns, s.peak_context, s.last_indexed_offset, s.subagent_type,
            s.gemini_summary, COALESCE({visibility}, 0) AS visible
        FROM sessions s
        WHERE (:engine IS NULL OR s.engine = :engine)
          AND (:session_type IS NULL OR s.session_type = :session_type)
          AND (:since IS NULL OR s.started_at >= :since)
          AND (:before IS NULL OR s.started_at <= :before)
          AND (:cwd_like IS NULL OR s.cwd LIKE :cwd_like)
          AND (
              :tag IS NULL OR EXISTS (
                  SELECT 1 FROM session_tags t
                  WHERE t.session_id = s.id AND t.tag = :tag
              )
          )
          AND (:include_subagents = 1 OR s.session_type != 'subagent')
          AND (:subagent_type IS NULL OR s.subagent_type = :subagent_type)
          AND {turns}
          AND {keep}
        ORDER BY {order_by}, s.id ASC
        LIMIT :limit
        "#
    );

    let mut stmt = conn.prepare(&sql).map_err(db_err)?;
    let mut rows = stmt
        .query(named_params! {
            ":engine": filter.engine.as_deref(),
            ":session_type": filter.session_type.as_deref(),
            ":since": filter.since.as_deref(),
            ":before": filter.before.as_deref(),
            ":cwd_like": cwd_like.as_deref(),
            ":tag": filter.tag.as_deref(),
            ":include_subagents": filter.include_subagents as i64,
            ":subagent_type": filter.subagent_type.as_deref(),
            ":turn_model":filter.turn_model.as_deref(),
            ":effort":filter.effort.as_deref(),
            ":hide_noise":filter.hide_noise,
            ":limit": limit,
        })
        .map_err(db_err)?;

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        out.push(map(
            row_to_session(row).map_err(db_err)?,
            row.get("visible")?,
        ));
    }

    Ok(out)
}

/// List coarse session candidates whose indexed interval overlaps a half-open window.
///
/// Parsed source events are still authoritative for final inclusion; this query
/// only avoids rendering clearly unrelated sessions.
pub fn list_sessions_overlapping_window(
    conn: &Connection,
    filter: &ActivityFilter,
) -> Result<Vec<SessionRow>, GaalError> {
    use chrono::{DateTime, Datelike, NaiveDateTime, Utc};

    fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(raw)
            .map(|ts| ts.with_timezone(&Utc))
            .ok()
            .or_else(|| {
                NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                    .ok()
                    .map(|ts| ts.and_utc())
            })
    }

    let since = parse_timestamp(&filter.since)
        .ok_or_else(|| GaalError::ParseError(format!("invalid activity time: {}", filter.since)))?;
    let before = parse_timestamp(&filter.before).ok_or_else(|| {
        GaalError::ParseError(format!("invalid activity time: {}", filter.before))
    })?;
    // SQLite stores the original timestamp strings. Local dates can be one
    // day away from UTC, so use date slack for the SQL prefilter and compare
    // exact instants below, before applying the candidate limit.
    let earliest_date = since.date_naive().pred_opt().map(|date| date.to_string());
    let latest_date = before
        .date_naive()
        .succ_opt()
        .filter(|date| date.year() <= 9999)
        .map(|date| format!("{date}~"));
    let cwd_like = filter.cwd.as_ref().map(|value| format!("%{value}%"));
    let limit = usize::try_from(filter.limit.unwrap_or(250).max(1)).unwrap_or(usize::MAX);

    let mut stmt = conn
        .prepare(
            r#"
            SELECT
                s.id, s.engine, s.model, s.cwd, s.started_at, s.ended_at, s.exit_signal, s.last_event_at,
                s.parent_id, s.session_type, s.jsonl_path, s.total_input_tokens, s.total_output_tokens,
                s.cache_read_tokens, s.cache_creation_tokens, s.reasoning_tokens,
                s.total_tools, s.total_turns, s.peak_context, s.last_indexed_offset, s.subagent_type,
                s.gemini_summary
            FROM sessions s
            WHERE (:engine IS NULL OR s.engine = :engine)
              AND (:cwd_like IS NULL OR s.cwd LIKE :cwd_like)
              AND (:include_subagents = 1 OR s.session_type != 'subagent')
              AND s.started_at < COALESCE(:latest_date, '~')
              AND (
                    s.started_at >= COALESCE(:earliest_date, '')
                    OR s.ended_at >= COALESCE(:earliest_date, '')
                    OR s.last_event_at >= COALESCE(:earliest_date, '')
                  )
            "#,
        )
        .map_err(db_err)?;

    let mut rows = stmt
        .query(named_params! {
            ":engine": filter.engine.as_deref(),
            ":cwd_like": cwd_like.as_deref(),
            ":include_subagents": filter.include_subagents as i64,
            ":earliest_date": earliest_date,
            ":latest_date": latest_date,
        })
        .map_err(db_err)?;

    let mut retained = BTreeMap::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        let started = parse_timestamp(&row.get::<_, String>("started_at").map_err(db_err)?);
        if started.is_some_and(|ts| ts >= before) {
            continue;
        }
        let ended = row.get::<_, Option<String>>("ended_at").map_err(db_err)?;
        let last_event = row
            .get::<_, Option<String>>("last_event_at")
            .map_err(db_err)?;
        // A resumed session can have newer events after a recorded end.
        let latest = started
            .into_iter()
            .chain(ended.as_deref().and_then(parse_timestamp))
            .chain(last_event.as_deref().and_then(parse_timestamp))
            .max();
        let Some(latest) = latest.filter(|&ts| ts >= since) else {
            continue;
        };
        let id = row.get::<_, String>("id").map_err(db_err)?;
        let key = (latest, std::cmp::Reverse(id));
        if retained.len() == limit
            && retained
                .first_key_value()
                .is_some_and(|(oldest, _)| key <= *oldest)
        {
            continue;
        }
        retained.insert(key, row_to_session(row).map_err(db_err)?);
        if retained.len() > limit {
            retained.pop_first();
        }
    }

    Ok(retained.into_values().rev().collect())
}

/// Count sessions matching the filter (ignoring LIMIT) for "Showing N of M" messages.
pub fn count_sessions(conn: &Connection, filter: &ListFilter) -> Result<i64, GaalError> {
    let cwd_like = filter.cwd.as_ref().map(|value| format!("%{value}%"));

    let turns = turn_condition(conn, filter)?;
    let sql = format!(
        r#"
        SELECT COUNT(*)
        FROM sessions s
        WHERE (:engine IS NULL OR s.engine = :engine)
          AND (:session_type IS NULL OR s.session_type = :session_type)
          AND (:since IS NULL OR s.started_at >= :since)
          AND (:before IS NULL OR s.started_at <= :before)
          AND (:cwd_like IS NULL OR s.cwd LIKE :cwd_like)
          AND (
              :tag IS NULL OR EXISTS (
                  SELECT 1 FROM session_tags t
                  WHERE t.session_id = s.id AND t.tag = :tag
              )
          )
          AND (:include_subagents = 1 OR s.session_type != 'subagent')
          AND (:subagent_type IS NULL OR s.subagent_type = :subagent_type)
          AND {turns}
          AND {NOISE_FILTER}
    "#
    );

    let count: i64 = conn
        .query_row(
            &sql,
            named_params! {
                ":engine": filter.engine.as_deref(),
                ":session_type": filter.session_type.as_deref(),
                ":since": filter.since.as_deref(),
                ":before": filter.before.as_deref(),
                ":cwd_like": cwd_like.as_deref(),
                ":tag": filter.tag.as_deref(),
                ":include_subagents": filter.include_subagents as i64,
                ":subagent_type": filter.subagent_type.as_deref(),
            ":turn_model":filter.turn_model.as_deref(),
            ":effort":filter.effort.as_deref(),
            ":hide_noise":filter.hide_noise,
            },
            |row| row.get(0),
        )
        .map_err(db_err)?;

    Ok(count)
}

// List headings group unknown turn numbers with zero. The transcript
// preserves SQLite's NULL-first ordering. Keep the two orders distinct.
pub(crate) const LIST_FIRST_PROMPT: &str = "SELECT detail FROM facts
     WHERE session_id = ?1 AND fact_type = 'user_prompt'
     ORDER BY COALESCE(turn_number, 0), ts, id LIMIT 1";
pub(crate) const CHILD_FIRST_PROMPT: &str = "SELECT detail FROM facts
     WHERE session_id = ?1 AND fact_type = 'user_prompt'
     ORDER BY turn_number, ts LIMIT 1";

/// Get facts for a session, optionally filtered by fact type.
pub fn get_facts(
    conn: &Connection,
    session_id: &str,
    fact_type_filter: Option<FactType>,
) -> Result<Vec<Fact>, GaalError> {
    let fact_type = fact_type_filter.as_ref().map(FactType::as_str);

    // Read old indexes without forcing a schema migration for a query.
    let with_execution = table_exists(conn, "command_executions")?;
    let execution = if with_execution {
        ", e.thread_id, e.execution_id, e.turn_id, e.model, e.effort, e.cwd, e.status, e.duration_ms"
    } else {
        ""
    };
    let join = if with_execution {
        "LEFT JOIN command_executions e ON e.fact_id=f.id"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT f.id, f.session_id, f.ts, f.turn_number, f.fact_type, f.subject, f.detail,
                f.exit_code, f.success {execution}
         FROM facts f {join}
         WHERE f.session_id=?1 AND (?2 IS NULL OR f.fact_type=?2)
         ORDER BY f.ts ASC, f.id ASC"
    ))?;
    let mut rows = stmt.query(rusqlite::params![session_id, fact_type])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let execution =
            if with_execution && row.get_ref("execution_id")? != rusqlite::types::ValueRef::Null {
                Some(crate::model::fact::ExecutionMeta {
                    thread_id: row.get("thread_id")?,
                    id: row.get("execution_id")?,
                    turn_id: row.get("turn_id")?,
                    model: row.get("model")?,
                    effort: row.get("effort")?,
                    cwd: row.get("cwd")?,
                    status: row.get("status")?,
                    duration_ms: row.get("duration_ms")?,
                })
            } else {
                None
            };
        out.push(Fact {
            id: row.get("id")?,
            session_id: row.get("session_id")?,
            ts: row.get("ts")?,
            turn_number: row.get("turn_number")?,
            fact_type: row.get::<_, String>("fact_type")?.parse()?,
            subject: row.get("subject")?,
            detail: row.get("detail")?,
            exit_code: row.get("exit_code")?,
            success: row.get("success")?,
            execution,
        });
    }

    Ok(out)
}

/// Get the handoff record for a session.
pub fn get_handoff(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<HandoffRecord>, GaalError> {
    let row = conn
        .query_row(
            r#"
            SELECT
                session_id, headline, projects, keywords, substance, duration_minutes,
                generated_at, generated_by, content_path
            FROM handoffs
            WHERE session_id = :session_id
            "#,
            named_params! { ":session_id": session_id },
            |row| {
                Ok((
                    row.get::<_, String>("session_id")?,
                    row.get::<_, Option<String>>("headline")?,
                    row.get::<_, Option<String>>("projects")?,
                    row.get::<_, Option<String>>("keywords")?,
                    row.get::<_, i64>("substance")?,
                    row.get::<_, i64>("duration_minutes")?,
                    row.get::<_, Option<String>>("generated_at")?,
                    row.get::<_, Option<String>>("generated_by")?,
                    row.get::<_, Option<String>>("content_path")?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?;

    let Some((
        session_id_val,
        headline,
        projects_text,
        keywords_text,
        substance,
        duration_minutes,
        generated_at,
        generated_by,
        content_path,
    )) = row
    else {
        return Ok(None);
    };

    let mut map = JsonMap::new();
    map.insert("session_id".to_string(), Value::String(session_id_val));
    insert_opt_string(&mut map, "headline", headline);
    map.insert("projects".to_string(), parse_embedded_json(projects_text));
    map.insert("keywords".to_string(), parse_embedded_json(keywords_text));
    map.insert(
        "substance".to_string(),
        Value::Number(Number::from(substance)),
    );
    map.insert(
        "duration_minutes".to_string(),
        Value::Number(Number::from(duration_minutes)),
    );
    insert_opt_string(&mut map, "generated_at", generated_at);
    insert_opt_string(&mut map, "generated_by", generated_by);
    insert_opt_string(&mut map, "content_path", content_path);

    let handoff = serde_json::from_value::<HandoffRecord>(Value::Object(map))
        .map_err(|e| GaalError::Internal(format!("failed to deserialize handoff row: {e}")))?;
    Ok(Some(handoff))
}

/// Get all tags for a session.
pub fn get_tags(conn: &Connection, session_id: &str) -> Result<Vec<String>, GaalError> {
    let mut stmt = conn
        .prepare("SELECT tag FROM session_tags WHERE session_id = :session_id ORDER BY tag ASC")
        .map_err(db_err)?;
    let mut rows = stmt
        .query(named_params! { ":session_id": session_id })
        .map_err(db_err)?;

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        out.push(row.get::<_, String>(0).map_err(db_err)?);
    }
    Ok(out)
}

/// Run an inverted "who did what" query over facts joined with sessions/handoffs.
pub fn query_who(conn: &Connection, filter: &WhoFilter) -> Result<Vec<WhoResult>, GaalError> {
    query_who_matching(conn, filter, |_| true).map(|(rows, _)| rows)
}

/// Only these borrowed fields are needed for verb matching. A large command
/// history should not copy every script, headline and session ID into Rust.
pub(crate) struct WhoCandidate<'a> {
    pub fact_type: &'a str,
    pub subject: Option<&'a str>,
    pub detail: Option<&'a str>,
}

/// Stream all candidates through the verb predicate. SQLite timestamps retain
/// their original offsets, so lexical ordering or bounds would skip valid
/// matches. Keep a small UTC-ordered set while counting the entire result.
pub(crate) fn query_who_matching(
    conn: &Connection,
    filter: &WhoFilter,
    accepts: impl Fn(WhoCandidate<'_>) -> bool,
) -> Result<(Vec<WhoResult>, usize), GaalError> {
    use chrono::{DateTime, NaiveDate, Utc};

    fn bound(raw: &str, upper: bool) -> Result<DateTime<Utc>, GaalError> {
        if let Ok(ts) = DateTime::parse_from_rfc3339(raw) {
            return Ok(ts.with_timezone(&Utc));
        }
        NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .ok()
            .and_then(|d| {
                if upper {
                    d.and_hms_nano_opt(23, 59, 59, 999_999_999)
                } else {
                    d.and_hms_opt(0, 0, 0)
                }
            })
            .map(|dt| dt.and_utc())
            .ok_or_else(|| GaalError::ParseError(format!("invalid time value: {raw}")))
    }

    let since = filter
        .since
        .as_deref()
        .map(|v| bound(v, false))
        .transpose()?;
    let before = filter
        .before
        .as_deref()
        .map(|v| bound(v, true))
        .transpose()?;
    // A day of slack on either side admits every RFC3339 UTC offset while
    // allowing idx_facts_type_ts to skip old history. Check exact instants below.
    let earliest = since
        .and_then(|d| d.date_naive().pred_opt())
        .map(|d| d.to_string());
    let latest = before
        .and_then(|d| d.date_naive().succ_opt())
        .map(|d| format!("{d}~"));
    let subject_pattern = filter
        .subject_pattern
        .as_ref()
        .map(|pattern| format!("%{pattern}%"));
    let cwd_like = filter.cwd.as_ref().map(|value| format!("%{value}%"));
    let limit = usize::try_from(filter.limit.unwrap_or(10))
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| GaalError::ParseError("--limit must be at least 1".to_string()))?;
    let failed_only = if filter.failed_only { 1_i64 } else { 0_i64 };

    // Build a fact_type IN (...) clause from the enum-derived strings.
    // Values come from FactType::as_str() (hardcoded &'static str), so
    // embedding them directly is safe from injection.
    let fact_type_clause = if filter.fact_types.is_empty() {
        "1 = 1".to_string()
    } else {
        let quoted: Vec<String> = filter
            .fact_types
            .iter()
            .map(|ft| format!("'{}'", ft.as_str()))
            .collect();
        format!("f.fact_type IN ({})", quoted.join(", "))
    };

    let sql = format!(
        r#"
            SELECT
                f.id,
                f.session_id,
                s.engine,
                f.ts,
                f.fact_type,
                f.subject,
                f.detail,
                f.exit_code,
                f.success,
                h.headline,
                COALESCE(s.session_type, 'standalone') AS session_type,
                s.parent_id
            FROM facts f
            INNER JOIN sessions s ON s.id = f.session_id
            LEFT JOIN handoffs h ON h.session_id = f.session_id
            WHERE f.ts >= COALESCE(:since, '')
              AND f.ts <= COALESCE(:before, '~')
              AND (:engine IS NULL OR s.engine = :engine)
              AND (:cwd_like IS NULL OR s.cwd LIKE :cwd_like)
              AND (
                    :subject_pattern IS NULL
                    OR COALESCE(f.subject, '') LIKE :subject_pattern
                    OR COALESCE(f.detail, '') LIKE :subject_pattern
                  )
              AND (
                    :tag IS NULL OR EXISTS (
                        SELECT 1
                        FROM session_tags t
                        WHERE t.session_id = s.id AND t.tag = :tag
                    )
                  )
              AND (
                    :failed_only = 0
                    OR (f.exit_code IS NOT NULL AND f.exit_code != 0)
                    OR f.success = 0
                  )
              AND {fact_type_clause}
            ORDER BY f.fact_type DESC, f.ts DESC, f.id DESC
            "#,
    );

    let mut stmt = conn.prepare(&sql).map_err(db_err)?;

    // Read idx_facts_type_ts backwards to see recent candidates early.
    // Resolve column names once before walking potentially millions of rows.
    let time_col = stmt.column_index("ts").map_err(db_err)?;
    let id_col = stmt.column_index("id").map_err(db_err)?;
    let kind_col = stmt.column_index("fact_type").map_err(db_err)?;
    let subject_col = stmt.column_index("subject").map_err(db_err)?;
    let detail_col = stmt.column_index("detail").map_err(db_err)?;
    let mut rows = stmt
        .query(named_params! {
            ":since": earliest,
            ":before": latest,
            ":engine": filter.engine.as_deref(),
            ":cwd_like": cwd_like.as_deref(),
            ":subject_pattern": subject_pattern.as_deref(),
            ":tag": filter.tag.as_deref(),
            ":failed_only": failed_only,
        })
        .map_err(db_err)?;

    let mut retained = BTreeMap::new();
    let mut total = 0;
    while let Some(row) = rows.next().map_err(db_err)? {
        let text = |column: usize| {
            let value = row.get_ref(column).map_err(db_err)?;
            value.as_str_or_null().map_err(|err| {
                db_err(rusqlite::Error::FromSqlConversionFailure(
                    column,
                    value.data_type(),
                    Box::new(err),
                ))
            })
        };
        let ts = text(time_col)?.unwrap_or_default();
        let Ok(time) = DateTime::parse_from_rfc3339(ts) else {
            continue;
        };
        if since.is_some_and(|start| time < start) || before.is_some_and(|end| time > end) {
            continue;
        }
        let candidate = WhoCandidate {
            fact_type: text(kind_col)?.unwrap_or_default(),
            subject: text(subject_col)?,
            detail: text(detail_col)?,
        };
        if !accepts(candidate) {
            continue;
        }
        total += 1;
        let id: i64 = row.get(id_col).map_err(db_err)?;
        let key = (time, id);
        if retained.len() == limit
            && retained
                .first_key_value()
                .is_some_and(|(oldest, _)| key <= *oldest)
        {
            continue;
        }
        let result = WhoResult {
            session_id: row.get("session_id").map_err(db_err)?,
            engine: row.get("engine").map_err(db_err)?,
            ts: ts.to_owned(),
            fact_type: row.get("fact_type").map_err(db_err)?,
            subject: row.get("subject").map_err(db_err)?,
            detail: row.get("detail").map_err(db_err)?,
            exit_code: row.get("exit_code").map_err(db_err)?,
            success: row.get("success").map_err(db_err)?,
            session_headline: row.get("headline").map_err(db_err)?,
            session_type: row
                .get::<_, Option<String>>("session_type")
                .map_err(db_err)?
                .unwrap_or_else(|| "standalone".to_string()),
            parent_id: row.get("parent_id").map_err(db_err)?,
        };

        retained.insert(key, result);
        if retained.len() > limit {
            retained.pop_first();
        }
    }

    Ok((retained.into_values().rev().collect(), total))
}

/// Return high-level index status and row counts.
pub fn get_index_status(conn: &Connection) -> Result<IndexStatus, GaalError> {
    let db_size_bytes = match std::fs::metadata(crate::db::db_path()) {
        Ok(metadata) => metadata.len(),
        Err(_) => 0,
    };

    let sessions_total: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .map_err(db_err)?;
    let facts_total: i64 = conn
        .query_row("SELECT COUNT(*) FROM facts", [], |row| row.get(0))
        .map_err(db_err)?;
    let handoffs_total: i64 = conn
        .query_row("SELECT COUNT(*) FROM handoffs", [], |row| row.get(0))
        .map_err(db_err)?;

    let mut sessions_by_engine = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT engine, COUNT(*) as count FROM sessions GROUP BY engine")
            .map_err(db_err)?;
        let mut rows = stmt.query([]).map_err(db_err)?;
        while let Some(row) = rows.next().map_err(db_err)? {
            let engine: String = row.get(0).map_err(db_err)?;
            let count: i64 = row.get(1).map_err(db_err)?;
            sessions_by_engine.insert(engine, count);
        }
    }

    let last_indexed_at: Option<String> = conn
        .query_row("SELECT MAX(last_event_at) FROM sessions", [], |row| {
            row.get(0)
        })
        .map_err(db_err)?;
    let oldest_session: Option<String> = conn
        .query_row("SELECT MIN(started_at) FROM sessions", [], |row| row.get(0))
        .map_err(db_err)?;
    let newest_session: Option<String> = conn
        .query_row("SELECT MAX(started_at) FROM sessions", [], |row| row.get(0))
        .map_err(db_err)?;

    Ok(IndexStatus {
        db_size_bytes,
        sessions_total,
        sessions_by_engine,
        facts_total,
        handoffs_total,
        last_indexed_at,
        oldest_session,
        newest_session,
    })
}

/// Aggregate token/cost and bucket counts over a filtered session set.
pub fn get_aggregate(conn: &Connection, filter: &ListFilter) -> Result<AggregateResult, GaalError> {
    let mut aggregate_filter = filter.clone();
    // Override limit to fetch all matching sessions — list_sessions defaults
    // None to 50, which silently truncated aggregate results.
    aggregate_filter.limit = Some(i64::MAX);
    let sessions = list_sessions(conn, &aggregate_filter)?;
    Ok(aggregate_rows(&sessions))
}

pub(crate) fn aggregate_rows(sessions: &[SessionRow]) -> AggregateResult {
    let mut by_engine: HashMap<String, i64> = HashMap::new();
    let mut total_input_tokens = 0_i64;
    let mut total_output_tokens = 0_i64;

    for session in sessions {
        total_input_tokens += session.total_input_tokens;
        total_output_tokens += session.total_output_tokens;
        *by_engine.entry(session.engine.clone()).or_insert(0) += 1;
    }

    AggregateResult {
        sessions: sessions.len() as i64,
        total_input_tokens,
        total_output_tokens,
        estimated_cost_usd: estimate_total_cost(sessions),
        by_engine,
    }
}

fn row_to_session(row: &Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: row.get("id")?,
        engine: row.get("engine")?,
        model: row.get("model")?,
        cwd: row.get("cwd")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        exit_signal: row.get("exit_signal")?,
        last_event_at: row.get("last_event_at")?,
        parent_id: row.get("parent_id")?,
        session_type: row
            .get::<_, Option<String>>("session_type")?
            .unwrap_or_else(|| "standalone".to_string()),
        jsonl_path: row.get("jsonl_path")?,
        total_input_tokens: row.get("total_input_tokens")?,
        total_output_tokens: row.get("total_output_tokens")?,
        cache_read_tokens: row.get::<_, Option<i64>>("cache_read_tokens")?.unwrap_or(0),
        cache_creation_tokens: row
            .get::<_, Option<i64>>("cache_creation_tokens")?
            .unwrap_or(0),
        reasoning_tokens: row.get::<_, Option<i64>>("reasoning_tokens")?.unwrap_or(0),
        total_tools: row.get("total_tools")?,
        total_turns: row.get("total_turns")?,
        peak_context: row.get::<_, Option<i64>>("peak_context")?.unwrap_or(0),
        last_indexed_offset: row.get("last_indexed_offset")?,
        subagent_type: row
            .get::<_, Option<String>>("subagent_type")?
            .filter(|s| !s.is_empty()),
        gemini_summary: row
            .get::<_, Option<String>>("gemini_summary")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty()),
    })
}

/// Model-aware cost rates: (input, output, cache_read, cache_write) per MTok.
fn cost_rates(model: &str) -> (f64, f64, f64, f64) {
    let m = model.to_lowercase();
    // gpt-5.4-mini must be checked before gpt-5.4
    if m.contains("gpt-5.4-mini") {
        (0.15, 0.60, 0.015, 0.0)
    } else if m.contains("gpt-5.4") {
        (2.50, 10.0, 0.25, 0.0)
    } else if m.contains("opus") {
        (15.0, 75.0, 1.5, 18.75)
    } else if m.contains("haiku") {
        (0.25, 1.25, 0.025, 0.3)
    } else {
        (3.0, 15.0, 0.3, 3.75) // default sonnet
    }
}

/// A partial sum of quoted sessions would understate a mixed selection.
pub(crate) fn estimate_total_cost(sessions: &[SessionRow]) -> Option<f64> {
    let total: f64 = sessions
        .iter()
        .map(estimate_session_cost)
        .sum::<Option<_>>()?;
    Some((total * 100.0).round() / 100.0)
}

/// Legacy estimates apply only to other engines. Codex rollouts do not
/// establish what was billed, can switch models, and report reasoning as
/// part of output. Never substitute another engine's rates.
pub fn estimate_session_cost(row: &SessionRow) -> Option<f64> {
    if row.engine == "codex" {
        return None;
    }
    let model = row.model.as_deref().unwrap_or("sonnet");
    let (rate_in, rate_out, rate_cr, rate_cw) = cost_rates(model);
    let mtok = 1_000_000.0_f64;
    let cost = (row.total_input_tokens as f64 / mtok) * rate_in
        + (row.total_output_tokens as f64 / mtok) * rate_out
        + (row.cache_read_tokens as f64 / mtok) * rate_cr
        + (row.cache_creation_tokens as f64 / mtok) * rate_cw
        + (row.reasoning_tokens as f64 / mtok) * rate_out;
    Some((cost * 100.0).round() / 100.0)
}

fn to_json_object<T: Serialize>(value: &T) -> Result<JsonMap<String, Value>, GaalError> {
    let serialized = serde_json::to_value(value)
        .map_err(|e| GaalError::Internal(format!("serialization error: {e}")))?;
    match serialized {
        Value::Object(map) => Ok(map),
        _ => Err(GaalError::Internal(
            "expected serialized value to be a JSON object".to_string(),
        )),
    }
}

fn required_json_string(map: &JsonMap<String, Value>, key: &str) -> Result<String, GaalError> {
    match map.get(key).and_then(Value::as_str) {
        Some(value) => Ok(value.to_string()),
        None => Err(GaalError::Internal(format!(
            "missing required string field `{key}`"
        ))),
    }
}

fn optional_json_string(map: &JsonMap<String, Value>, key: &str) -> Option<String> {
    let value = map.get(key)?;
    if value.is_null() {
        return None;
    }

    match value.as_str() {
        Some(text) => Some(text.to_string()),
        None => Some(value.to_string()),
    }
}

fn optional_json_i64(map: &JsonMap<String, Value>, key: &str) -> Option<i64> {
    let value = map.get(key)?;
    if value.is_null() {
        return None;
    }

    if let Some(int_value) = value.as_i64() {
        return Some(int_value);
    }

    value.as_str().and_then(|text| text.parse::<i64>().ok())
}

fn optional_json_text(
    map: &JsonMap<String, Value>,
    key: &str,
) -> Result<Option<String>, GaalError> {
    let Some(value) = map.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    serde_json::to_string(value)
        .map(Some)
        .map_err(|e| GaalError::Internal(format!("failed to serialize `{key}`: {e}")))
}

fn insert_opt_string(map: &mut JsonMap<String, Value>, key: &str, value: Option<String>) {
    match value {
        Some(text) => {
            map.insert(key.to_string(), Value::String(text));
        }
        None => {
            map.insert(key.to_string(), Value::Null);
        }
    }
}

fn parse_embedded_json(value: Option<String>) -> Value {
    let Some(raw) = value else {
        return Value::Null;
    };

    match serde_json::from_str::<Value>(&raw) {
        Ok(parsed) => parsed,
        Err(_) => Value::String(raw),
    }
}

fn insert_alias_row(
    conn: &Connection,
    alias: &str,
    session_id: &str,
    engine: &str,
    scheme: &str,
    counter: u32,
) -> rusqlite::Result<()> {
    conn.execute(
        r#"
        INSERT INTO session_aliases (alias, session_id, engine, scheme, counter, created_at)
        VALUES (:alias, :session_id, :engine, :scheme, :counter, :created_at)
        "#,
        named_params! {
            ":alias": alias,
            ":session_id": session_id,
            ":engine": engine,
            ":scheme": scheme,
            ":counter": i64::from(counter),
            ":created_at": unix_now(),
        },
    )?;
    Ok(())
}

fn mark_grok_alias_unavailable(conn: &Connection, session_id: &str) -> Result<(), GaalError> {
    if session_id.is_empty() {
        return Ok(());
    }
    let marker = format!("__grok_noalias_{}", session_id.replace('-', ""));
    conn.execute(
        r#"
        INSERT INTO session_aliases (alias, session_id, engine, scheme, counter, created_at)
        VALUES (:alias, :session_id, 'grok', :scheme, 0, :created_at)
        ON CONFLICT(session_id, engine, scheme) DO UPDATE SET
            alias = excluded.alias,
            created_at = excluded.created_at
        "#,
        named_params! {
            ":alias": marker,
            ":session_id": session_id,
            ":scheme": GROK_ALIAS_UNAVAILABLE_SCHEME,
            ":created_at": unix_now(),
        },
    )
    .map_err(db_err)?;
    Ok(())
}

fn clear_grok_alias_unavailable(conn: &Connection, session_id: &str) -> Result<(), GaalError> {
    conn.execute(
        r#"
        DELETE FROM session_aliases
        WHERE session_id = :session_id
          AND engine = 'grok'
          AND scheme = :scheme
        "#,
        named_params! {
            ":session_id": session_id,
            ":scheme": GROK_ALIAS_UNAVAILABLE_SCHEME,
        },
    )
    .map_err(db_err)?;
    Ok(())
}

fn session_id_for_alias(
    conn: &Connection,
    alias: &str,
    engine: Option<&str>,
) -> Result<Option<String>, GaalError> {
    conn.query_row(
        r#"
        SELECT session_id
        FROM session_aliases
        WHERE alias = :alias
          AND (:engine IS NULL OR engine = :engine)
        "#,
        named_params! {
            ":alias": alias,
            ":engine": engine,
        },
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(db_err)
}

fn alias_scheme(engine: &str) -> Option<&'static str> {
    match engine {
        "hermes" => Some(HERMES_ALIAS_SCHEME),
        "grok" => Some(GROK_ALIAS_SCHEME),
        _ => None,
    }
}

fn canonical_session_id_exists(conn: &Connection, id: &str) -> Result<bool, GaalError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = :id LIMIT 1)",
        named_params! { ":id": id },
        |row| row.get::<_, bool>(0),
    )
    .map_err(db_err)
}

pub(crate) fn table_exists(conn: &Connection, table_name: &str) -> Result<bool, GaalError> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [table_name],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .map_err(db_err)
}

fn exact_session_ids(
    conn: &Connection,
    reference: &str,
    engine: Option<&str>,
) -> Result<Vec<String>, GaalError> {
    let mut stmt = conn
        .prepare(
            r#"
            SELECT id
            FROM sessions
            WHERE id = :id
              AND (:engine IS NULL OR engine = :engine)
            ORDER BY started_at DESC
            "#,
        )
        .map_err(db_err)?;
    let mut rows = stmt
        .query(named_params! {
            ":id": reference,
            ":engine": engine,
        })
        .map_err(db_err)?;

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        out.push(row.get::<_, String>(0).map_err(db_err)?);
    }
    Ok(out)
}

fn prefix_session_ids(
    conn: &Connection,
    reference: &str,
    engine: Option<&str>,
) -> Result<Vec<String>, GaalError> {
    let like = format!("{reference}%");
    let mut stmt = conn
        .prepare(
            r#"
            SELECT id
            FROM sessions
            WHERE id LIKE :prefix
              AND (:engine IS NULL OR engine = :engine)
            ORDER BY started_at DESC
            "#,
        )
        .map_err(db_err)?;
    let mut rows = stmt
        .query(named_params! {
            ":prefix": like,
            ":engine": engine,
        })
        .map_err(db_err)?;

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        out.push(row.get::<_, String>(0).map_err(db_err)?);
    }
    Ok(out)
}

fn push_unique(ids: &mut Vec<String>, id: String) {
    if !ids.iter().any(|existing| existing == &id) {
        ids.push(id);
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_constraint_violation(err: &rusqlite::Error) -> bool {
    err.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
}

fn db_err(err: rusqlite::Error) -> GaalError {
    GaalError::Db(err)
}

/// Fetch a value from the `meta` key/value table.
///
/// Returns `Ok(None)` when the key is absent, `Ok(Some(value))` otherwise.
/// Used for durable cursors such as incremental-backfill timestamps.
pub fn get_meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = :key",
        named_params! { ":key": key },
        |row| row.get::<_, String>(0),
    )
    .optional()
}

/// Upsert a value into the `meta` key/value table.
///
/// Stamps `updated_at` with the current unix-second timestamp.  Callers should
/// treat this as authoritative persistence — failure propagates to the caller
/// so the cursor does not silently skip forward on a half-written row.
pub fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value, updated_at) VALUES (:key, :value, :updated_at)",
        named_params! {
            ":key": key,
            ":value": value,
            ":updated_at": now,
        },
    )?;
    Ok(())
}

#[test]
fn noise_probe_ignores_unrelated_commands() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(
        "INSERT INTO sessions (id,engine,started_at,ended_at,jsonl_path)
         VALUES ('short','codex','2026-01-01','2026-01-01','a'),
                ('other','codex','2026-01-01','2026-01-01','b');",
    )
    .unwrap();
    let check = || {
        let mut stmt = db
            .prepare(&format!(
                "SELECT count(*) FROM sessions s WHERE s.id='short' AND {NOISE_FILTER}"
            ))
            .unwrap();
        let n: i64 = stmt.query_row([true], |row| row.get(0)).unwrap();
        assert_eq!(n, 0);
        stmt.get_status(rusqlite::StatementStatus::VmStep)
    };
    let before = check();
    db.execute_batch(
        "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<4096)
         INSERT INTO facts (session_id,ts,fact_type) SELECT 'other','a','command' FROM seq;",
    )
    .unwrap();
    assert!(check() <= before + 32);
    let filter = ListFilter {
        hide_noise: true,
        ..Default::default()
    };
    assert_eq!(count_sessions(&db, &filter).unwrap(), 1);
    assert_eq!(list_sessions(&db, &filter).unwrap()[0].id, "other");
    assert_eq!(get_aggregate(&db, &filter).unwrap().sessions, 1);
}

#[test]
fn first_prompt_lookups_ignore_unrelated_sessions() {
    use rusqlite::StatementStatus;

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(
        "INSERT INTO sessions (id,engine,started_at,jsonl_path)
         VALUES ('child','codex','a','a'),('other','codex','b','b');
         INSERT INTO facts (session_id,ts,turn_number,fact_type,detail)
         VALUES ('child','a',0,'assistant_reply','ignore'),
                ('child','c',NULL,'user_prompt','unknown'),
                ('child','b',0,'user_prompt','zero'),
                ('child','a',1,'user_prompt','later');",
    )
    .unwrap();
    let check = |sql: &str, expected: &str| {
        let mut stmt = db.prepare(sql).unwrap();
        let text = stmt
            .query_row(["child"], |row| row.get::<_, String>(0))
            .unwrap();
        assert_eq!(text, expected);
        stmt.get_status(StatementStatus::VmStep)
    };
    let before = [
        check(LIST_FIRST_PROMPT, "zero"),
        check(CHILD_FIRST_PROMPT, "unknown"),
    ];
    db.execute_batch(
        "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<4096)
         INSERT INTO facts (session_id,ts,turn_number,fact_type,detail)
         SELECT 'other','a',i,'user_prompt','unrelated' FROM seq;",
    )
    .unwrap();
    let after = [
        check(LIST_FIRST_PROMPT, "zero"),
        check(CHILD_FIRST_PROMPT, "unknown"),
    ];
    // Check actual work, independent of the machine's speed or SQLite's
    // wording of EXPLAIN QUERY PLAN. Allow small planner differences.
    assert!(
        after.iter().zip(before).all(|(a, b)| *a <= b + 32),
        "before {before:?}, after {after:?}"
    );
}

#[cfg(test)]
mod meta_tests {
    use super::*;
    use crate::db::init_db;
    use rusqlite::Connection;

    fn fresh_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        init_db(&conn).expect("init schema");
        conn
    }

    #[test]
    fn meta_roundtrip_get_set() {
        let conn = fresh_conn();
        assert_eq!(get_meta(&conn, "backfill:claude").unwrap(), None);
        set_meta(&conn, "backfill:claude", "1234567890").unwrap();
        assert_eq!(
            get_meta(&conn, "backfill:claude").unwrap(),
            Some("1234567890".to_string())
        );
        set_meta(&conn, "backfill:claude", "9999999999").unwrap();
        assert_eq!(
            get_meta(&conn, "backfill:claude").unwrap(),
            Some("9999999999".to_string())
        );
    }

    #[test]
    fn hermes_upsert_registers_alias_and_resolves_it() {
        let conn = fresh_conn();
        let session = hermes_session("20260504_141414_childbb", "2026-05-04T14:14:14Z");

        upsert_session(&conn, &session).unwrap();

        let alias = get_session_alias(&conn, "hermes", &session.id)
            .unwrap()
            .expect("alias should exist");
        assert_eq!(alias.len(), 8);
        assert!(crate::util::is_hermes_alias(&alias));
        assert_eq!(
            resolve_session_ids(&conn, &alias, None).unwrap(),
            vec![session.id.clone()]
        );
        assert_eq!(
            resolve_session_ids(&conn, &session.id, None).unwrap(),
            vec![session.id.clone()]
        );
        assert!(!grok_alias_registry_needs_migration(&conn).unwrap());
    }

    #[test]
    fn hermes_alias_collision_uses_next_deterministic_counter() {
        let conn = fresh_conn();
        let existing = hermes_session("20260504_111111_existing", "2026-05-04T11:11:11Z");
        let collided = hermes_session("20260504_121212_collided", "2026-05-04T12:12:12Z");
        upsert_session(&conn, &existing).unwrap();
        upsert_session(&conn, &collided).unwrap();

        let candidate = crate::util::hermes_alias_candidate(&collided.id, 0);
        conn.execute(
            "DELETE FROM session_aliases WHERE session_id = :session_id",
            named_params! { ":session_id": &collided.id },
        )
        .unwrap();
        conn.execute(
            "DELETE FROM session_aliases WHERE session_id = :session_id",
            named_params! { ":session_id": &existing.id },
        )
        .unwrap();
        conn.execute(
            "DELETE FROM session_aliases WHERE alias = :alias",
            named_params! { ":alias": &candidate },
        )
        .unwrap();
        insert_alias_row(
            &conn,
            &candidate,
            &existing.id,
            "hermes",
            HERMES_ALIAS_SCHEME,
            0,
        )
        .unwrap();

        let alias = register_hermes_alias(&conn, &collided.id).unwrap();

        assert_ne!(alias, candidate);
        assert_eq!(alias, crate::util::hermes_alias_candidate(&collided.id, 1));
        assert_eq!(
            resolve_session_ids(&conn, &alias, Some("hermes")).unwrap(),
            vec![collided.id.clone()]
        );
    }

    #[test]
    fn hermes_alias_collision_with_canonical_session_id_uses_next_counter() {
        let conn = fresh_conn();
        let hermes = hermes_session("20260504_121212_collided", "2026-05-04T12:12:12Z");
        let candidate = crate::util::hermes_alias_candidate(&hermes.id, 0);
        upsert_session(
            &conn,
            &SessionRow {
                id: candidate.clone(),
                engine: "codex".to_string(),
                model: None,
                cwd: None,
                started_at: "2026-05-04T12:00:00Z".to_string(),
                ended_at: None,
                exit_signal: None,
                last_event_at: None,
                parent_id: None,
                session_type: "standalone".to_string(),
                jsonl_path: "/tmp/codex.jsonl".to_string(),
                total_input_tokens: 0,
                total_output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                reasoning_tokens: 0,
                total_tools: 0,
                total_turns: 1,
                peak_context: 0,
                last_indexed_offset: 0,
                subagent_type: None,
                gemini_summary: None,
            },
        )
        .unwrap();
        upsert_session(&conn, &hermes).unwrap();

        let alias = get_session_alias(&conn, "hermes", &hermes.id)
            .unwrap()
            .expect("alias should exist");
        assert_ne!(alias, candidate);
        assert_eq!(alias, crate::util::hermes_alias_candidate(&hermes.id, 1));
        assert_eq!(
            resolve_session_ids(&conn, &candidate, None).unwrap(),
            vec![candidate]
        );
        assert_eq!(
            resolve_session_ids(&conn, &alias, Some("hermes")).unwrap(),
            vec![hermes.id.clone()]
        );
    }

    #[test]
    fn grok_upsert_registers_last8_alias_and_resolves_it() {
        let conn = fresh_conn();
        let session = grok_session(
            "019f4711-2e99-78a3-a9ec-6fd31874b168",
            "2026-07-09T13:28:56Z",
        );

        upsert_session(&conn, &session).unwrap();

        let alias = get_session_alias(&conn, "grok", &session.id)
            .unwrap()
            .expect("alias should exist");
        assert_eq!(alias, "1874b168");
        assert_eq!(
            resolve_session_ids(&conn, &alias, Some("grok")).unwrap(),
            vec![session.id.clone()]
        );
        assert_eq!(
            resolve_session_ids(&conn, &session.id, None).unwrap(),
            vec![session.id.clone()]
        );
    }

    #[test]
    fn grok_alias_collision_removes_shared_alias() {
        let conn = fresh_conn();
        let first = grok_session(
            "019f4711-2e99-78a3-a9ec-6fd31874b168",
            "2026-07-09T13:28:56Z",
        );
        let second = grok_session(
            "019f477f-4874-7341-bccb-22931874b168",
            "2026-07-09T15:29:11Z",
        );

        upsert_session(&conn, &first).unwrap();
        assert_eq!(
            get_session_alias(&conn, "grok", &first.id)
                .unwrap()
                .as_deref(),
            Some("1874b168")
        );

        upsert_session(&conn, &second).unwrap();

        assert_eq!(get_session_alias(&conn, "grok", &first.id).unwrap(), None);
        assert_eq!(get_session_alias(&conn, "grok", &second.id).unwrap(), None);
        assert_eq!(
            resolve_session_ids(&conn, "1874b168", Some("grok")).unwrap(),
            Vec::<String>::new()
        );
        assert!(!grok_alias_registry_needs_migration(&conn).unwrap());
    }

    #[test]
    fn grok_alias_does_not_shadow_canonical_session_id() {
        let conn = fresh_conn();
        let grok = grok_session(
            "019f4711-2e99-78a3-a9ec-6fd31874b168",
            "2026-07-09T13:28:56Z",
        );
        upsert_session(
            &conn,
            &SessionRow {
                id: "1874b168".to_string(),
                engine: "codex".to_string(),
                model: None,
                cwd: None,
                started_at: "2026-07-09T13:00:00Z".to_string(),
                ended_at: None,
                exit_signal: None,
                last_event_at: None,
                parent_id: None,
                session_type: "standalone".to_string(),
                jsonl_path: "/tmp/codex.jsonl".to_string(),
                total_input_tokens: 0,
                total_output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                reasoning_tokens: 0,
                total_tools: 0,
                total_turns: 1,
                peak_context: 0,
                last_indexed_offset: 0,
                subagent_type: None,
                gemini_summary: None,
            },
        )
        .unwrap();
        upsert_session(&conn, &grok).unwrap();

        assert_eq!(get_session_alias(&conn, "grok", &grok.id).unwrap(), None);
        assert_eq!(
            resolve_session_ids(&conn, "1874b168", None).unwrap(),
            vec!["1874b168".to_string()]
        );
        assert!(!grok_alias_registry_needs_migration(&conn).unwrap());
    }

    #[test]
    fn hermes_alias_registry_reports_pre_alias_schema_needs_migration() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                engine TEXT NOT NULL,
                started_at TEXT NOT NULL,
                jsonl_path TEXT NOT NULL
            );
            INSERT INTO sessions (id, engine, started_at, jsonl_path)
            VALUES ('20260504_121212_oldschema', 'hermes', '2026-05-04T12:12:12Z', '/tmp/hermes.db');
            "#,
        )
        .expect("seed old schema");

        assert!(hermes_alias_registry_needs_migration(&conn).unwrap());
    }

    #[test]
    fn hermes_alias_registry_reports_missing_alias_rows_need_migration() {
        let conn = fresh_conn();
        let session = hermes_session("20260504_131313_missingalias", "2026-05-04T13:13:13Z");
        upsert_session(&conn, &session).unwrap();

        assert!(!hermes_alias_registry_needs_migration(&conn).unwrap());

        conn.execute(
            "DELETE FROM session_aliases WHERE session_id = :session_id",
            named_params! { ":session_id": &session.id },
        )
        .unwrap();

        assert!(hermes_alias_registry_needs_migration(&conn).unwrap());
    }

    #[test]
    fn artifact_id_for_hermes_prefers_registered_alias() {
        let conn = fresh_conn();
        let session = hermes_session("20260504_131313_aliaspath", "2026-05-04T13:13:13Z");
        upsert_session(&conn, &session).unwrap();

        let alias = get_session_alias(&conn, "hermes", &session.id)
            .unwrap()
            .expect("alias should exist");
        assert_eq!(artifact_id_for_session(&conn, &session).unwrap(), alias);
    }

    #[test]
    fn activity_overlap_query_does_not_let_stale_open_sessions_starve_limit() {
        let conn = fresh_conn();
        upsert_session(
            &conn,
            &test_session("staleopen", "2026-01-01T00:00:00Z", None, None),
        )
        .unwrap();
        upsert_session(
            &conn,
            &test_session(
                "realmay25",
                "2026-05-20T00:00:00Z",
                None,
                Some("2026-05-25T12:00:00Z"),
            ),
        )
        .unwrap();

        let rows = list_sessions_overlapping_window(
            &conn,
            &ActivityFilter {
                since: "2026-05-25T00:00:00Z".to_string(),
                before: "2026-05-26T00:00:00Z".to_string(),
                include_subagents: true,
                limit: Some(1),
                ..ActivityFilter::default()
            },
        )
        .unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "realmay25");
    }

    #[test]
    fn activity_overlap_query_checks_fractional_half_open_bounds() {
        let conn = fresh_conn();
        for (id, ts) in [
            ("early", "2026-05-24T20:00:00.000000099-04:00"),
            ("lower", "2026-05-24T20:00:00.000000100-04:00"),
            ("inside", "2026-05-25T00:00:00.000000199Z"),
            ("upper", "2026-05-25T00:00:00.000000200+00:00"),
        ] {
            upsert_session(&conn, &test_session(id, ts, None, None)).unwrap();
        }
        upsert_session(
            &conn,
            &test_session(
                "whole_second",
                "2026-05-24T23:45:00Z",
                None,
                Some("2026-05-25T00:00:00.000Z"),
            ),
        )
        .unwrap();

        let mut filter = ActivityFilter {
            since: "2026-05-25T00:00:00.000000100Z".to_string(),
            before: "2026-05-25T00:00:00.000000200Z".to_string(),
            include_subagents: true,
            ..ActivityFilter::default()
        };
        let matching = |filter: &ActivityFilter| {
            list_sessions_overlapping_window(&conn, filter)
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(matching(&filter), ["inside", "lower"]);
        filter.since = "2026-05-25T00:00:00Z".to_string();
        assert_eq!(
            matching(&filter),
            ["inside", "lower", "early", "whole_second"]
        );
    }

    #[test]
    fn activity_overlap_query_sorts_resumed_sessions_by_instant_before_limiting() {
        let conn = fresh_conn();
        for session in [
            test_session(
                "resumed",
                "2026-10-31T19:00:00-04:00",
                Some("2026-11-01T04:59:00Z"),
                Some("2026-11-01T01:18:00-05:00"),
            ),
            test_session(
                "ended_later_than_last_event",
                "2026-10-31T19:00:00-04:00",
                Some("2026-11-01T12:10:00+06:00"),
                Some("2026-11-01T04:59:00Z"),
            ),
            test_session("outside", "2026-11-01T01:20:00-05:00", None, None),
        ] {
            upsert_session(&conn, &session).unwrap();
        }
        let mut filter = ActivityFilter {
            since: "2026-11-01T01:10:00-04:00".to_string(),
            before: "2026-11-01T01:20:00-05:00".to_string(),
            include_subagents: true,
            ..ActivityFilter::default()
        };
        let matching = |filter: &ActivityFilter| {
            list_sessions_overlapping_window(&conn, filter)
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            matching(&filter),
            ["resumed", "ended_later_than_last_event"]
        );
        filter.limit = Some(1);
        assert_eq!(matching(&filter), ["resumed"]);
    }

    fn hermes_session(id: &str, started_at: &str) -> SessionRow {
        let mut session = test_session(id, started_at, None, Some(started_at));
        session.engine = "hermes".to_string();
        session.jsonl_path = "/tmp/hermes-state.db".to_string();
        session
    }

    fn grok_session(id: &str, started_at: &str) -> SessionRow {
        let mut session = test_session(id, started_at, None, Some(started_at));
        session.engine = "grok".to_string();
        session.jsonl_path = format!("/tmp/.grok/sessions/%2Ftmp/{id}");
        session.model = Some("grok-4.5".to_string());
        session
    }

    fn test_session(
        id: &str,
        started_at: &str,
        ended_at: Option<&str>,
        last_event_at: Option<&str>,
    ) -> SessionRow {
        SessionRow {
            id: id.to_string(),
            engine: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            cwd: Some("/tmp/gaal-test".to_string()),
            started_at: started_at.to_string(),
            ended_at: ended_at.map(str::to_string),
            exit_signal: None,
            last_event_at: last_event_at.map(str::to_string),
            parent_id: None,
            session_type: "standalone".to_string(),
            jsonl_path: "/tmp/missing.jsonl".to_string(),
            total_input_tokens: 0,
            total_output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            reasoning_tokens: 0,
            total_tools: 0,
            total_turns: 1,
            peak_context: 0,
            last_indexed_offset: 0,
            subagent_type: None,
            gemini_summary: None,
        }
    }
}
