//! Core session-to-markdown renderer.
//!
//! Converts session event streams into human-readable markdown output.
//! Uses the unified parser pipeline: JSONL → parse_events() → SessionData → markdown.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use anyhow::{bail, Result};
use chrono::{DateTime, FixedOffset, Utc};
use regex::Regex;
use rusqlite::{named_params, Connection};
use serde_json::Value;

use crate::parser::event::{
    ContentBlock as ParserContentBlock, EventKind, SessionEvent, ToolUseEvent,
};
use crate::parser::types::Engine;
use crate::parser::{agy, claude, codex, detect_engine, gemini, grok, hermes};

// Dubai timezone: UTC+4.
const DUBAI_OFFSET_SECS: i32 = 4 * 3600;

/// Render format version. Bump when the output format changes materially
/// (e.g., adding Agent tool result rendering, changing frontmatter fields).
/// Cached transcripts with a different version are considered stale and re-rendered.
pub const RENDER_VERSION: u32 = 3;

/// Default truncation limit for turn content (chars).
const TRUNCATION_LIMIT: usize = 100_000;
/// Preview size when truncation applies.
const TRUNCATION_PREVIEW: usize = 5_000;
const TOOL_RESULT_LIMIT: usize = 20_000;
const TOOL_RESULT_PREVIEW: usize = 4_000;

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------

/// A single content block within a turn.
#[derive(Debug, Clone)]
enum ContentBlock {
    Text {
        text: String,
    },
    Thinking,
    ToolUse {
        name: String,
        input: Value,
        id: String,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
    },
}

/// A conversation turn (one user message + one or more assistant responses).
#[derive(Debug, Clone)]
struct Turn {
    #[allow(dead_code)]
    turn_number: i32,
    user_content: Vec<ContentBlock>,
    assistant_content: Vec<ContentBlock>,
    timestamps: Vec<String>,
    timestamp_start: Option<String>,
    timestamp_end: Option<String>,
    #[allow(dead_code)]
    model: Option<String>,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
}

impl Turn {
    fn new(turn_number: i32, timestamp: &Option<String>, user_content: Vec<ContentBlock>) -> Self {
        Self {
            turn_number,
            user_content,
            assistant_content: Vec::new(),
            timestamps: timestamp.iter().cloned().collect(),
            timestamp_start: timestamp.clone(),
            timestamp_end: None,
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }
    }
}

/// Parsed session ready for rendering.
#[derive(Debug)]
struct SessionData {
    session_id: String,
    summary: Option<String>,
    engine: Engine,
    turns: Vec<Turn>,
    timestamp_start: Option<String>,
    timestamp_end: Option<String>,
    duration_seconds: Option<f64>,
    models_used: Vec<String>,
    total_input_tokens: i64,
    total_output_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    subagent_deltas: Vec<SubagentDelta>,
}

/// Half-open time window for activity rendering.
#[derive(Debug, Clone)]
pub struct TimeWindow {
    pub since: String,
    pub before: String,
}

/// Rendered activity slice plus source-derived metadata.
#[derive(Debug, Clone)]
pub struct ActivityRender {
    pub markdown: String,
    pub has_activity: bool,
    pub carried_in: bool,
    pub continues_after: bool,
    pub session_latest_event_at: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderKind {
    Transcript,
    ActivitySlice,
}

#[derive(Debug, Clone)]
struct ActivityMeta {
    slice_since: String,
    slice_before: String,
    session_started_at: Option<String>,
    session_latest_event_at: Option<String>,
    carried_in: bool,
    continues_after: bool,
    source_state: String,
    warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct RenderOptions {
    kind: RenderKind,
    heading_offset: usize,
    include_frontmatter: bool,
    activity: Option<ActivityMeta>,
}

impl RenderOptions {
    fn transcript() -> Self {
        Self {
            kind: RenderKind::Transcript,
            heading_offset: 0,
            include_frontmatter: true,
            activity: None,
        }
    }

    fn activity_slice(meta: ActivityMeta) -> Self {
        Self {
            kind: RenderKind::ActivitySlice,
            heading_offset: 0,
            include_frontmatter: true,
            activity: Some(meta),
        }
    }
}

/// Rich Task annotation returned by tool annotation formatting.
#[derive(Debug, Clone)]
struct TaskInfo {
    description: String,
    prompt: String,
    model: String,
    #[allow(dead_code)]
    subagent_type: String,
    tool_id: String,
}

/// Tool annotation: either a simple string or a rich Task.
#[derive(Debug, Clone)]
enum ToolAnnotation {
    Simple { text: String, tool_id: String },
    Task(TaskInfo),
}

/// Subagent activity delta extracted from progress records.
#[derive(Debug, Clone)]
struct SubagentDelta {
    agent_id: String,
    #[allow(dead_code)]
    prompt: String,
    files_read: Vec<String>,
    files_written: Vec<(String, String)>,
    commands: Vec<String>,
    tool_counts: HashMap<String, usize>,
    timestamps: Vec<String>,
    total_tokens: Option<i64>,
    total_duration_ms: Option<i64>,
    total_tool_use_count: Option<i64>,
}

/// Collected subagent info from Task tool calls.
#[derive(Debug)]
struct SubagentInfo {
    #[allow(dead_code)]
    description: String,
    #[allow(dead_code)]
    prompt: String,
    model: String,
    /// The tool_use_id from the Task/Agent tool call, used to link to agent_id
    /// via tool_result content (which contains agentId).
    tool_use_id: String,
}

/// Aggregated stats pulled from subagent tool results.
#[derive(Debug, Clone, Default)]
struct SubagentToolResultStats {
    total_tokens: Option<i64>,
    total_duration_ms: Option<i64>,
    total_tool_use_count: Option<i64>,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Render a JSONL session file to a markdown string.
///
/// Uses the unified pipeline: JSONL → parse_events() → SessionData → markdown.
pub fn render_session_markdown(path: &Path) -> Result<String> {
    let engine = detect_engine(path)?;
    let events = match engine {
        Engine::Claude => claude::parse_events(path)?,
        Engine::Codex => codex::parse_events(path)?,
        Engine::Gemini => gemini::parse_events(path)?,
        Engine::Agy => agy::parse_events(path)?,
        Engine::Hermes => {
            bail!("Hermes sessions require a session id; use render_hermes_session_markdown")
        }
        Engine::Grok => {
            bail!("Grok sessions require native session-directory rendering")
        }
    };
    let session = checked_session_data(&events, path, engine, None, None)?;
    Ok(session_to_markdown(&session))
}

/// A short database ID can replace the native ID in frontmatter only after
/// validating the actual parsed stream, even if a pre-render probe succeeded.
fn checked_session_data(
    events: &[SessionEvent],
    path: &Path,
    engine: Engine,
    conn: Option<&Connection>,
    override_id: Option<&str>,
) -> Result<SessionData> {
    let mut session = events_to_session_data(events, path, engine);
    if engine == Engine::Codex {
        crate::source::validate_codex_identity(conn, override_id, path, Some(&session.session_id))?;
    } else if crate::discovery::codex::rollout_uuid(path).is_some() {
        bail!("Codex rollout identity conflicts with the parsed engine");
    }
    if let Some(id) = override_id {
        session.session_id = id.to_owned();
    }
    Ok(session)
}

/// Render a JSONL session file to markdown, enriching subagent data from the DB.
///
/// Falls back to the legacy SubagentProgress pipeline when DB data is unavailable.
/// When `override_session_id` is provided, it replaces the JSONL-derived session_id
/// in frontmatter — needed for subagents whose JSONL contains the parent's sessionId.
pub fn render_session_markdown_with_db(
    path: &Path,
    conn: &Connection,
    override_session_id: Option<&str>,
) -> Result<String> {
    let engine = detect_engine(path)?;
    let events = match engine {
        Engine::Claude => claude::parse_events(path)?,
        Engine::Codex => codex::parse_events(path)?,
        Engine::Gemini => gemini::parse_events(path)?,
        Engine::Agy => agy::parse_events(path)?,
        Engine::Hermes => {
            let Some(session_id) = override_session_id else {
                bail!("Hermes sessions require override_session_id")
            };
            hermes::parse_events(path, session_id)?
        }
        Engine::Grok => {
            bail!("Grok sessions require native session-directory rendering")
        }
    };
    let mut session = checked_session_data(&events, path, engine, Some(conn), override_session_id)?;

    if session.subagent_deltas.is_empty() {
        if let Some(db_deltas) = load_subagent_deltas_from_db(conn, &session.session_id) {
            session.subagent_deltas = db_deltas;
        }
    }

    Ok(session_to_markdown(&session))
}

/// Render one logical Hermes session from a SQLite `state.db`.
pub fn render_hermes_session_markdown(
    path: &Path,
    conn: &Connection,
    session_id: &str,
) -> Result<String> {
    let events = hermes::parse_events(path, session_id)?;
    let mut session = events_to_session_data(&events, path, Engine::Hermes);
    session.session_id = session_id.to_string();

    if session.subagent_deltas.is_empty() {
        if let Some(db_deltas) = load_subagent_deltas_from_db(conn, &session.session_id) {
            session.subagent_deltas = db_deltas;
        }
    }

    Ok(session_to_markdown(&session))
}

/// Render one native Grok session directory.
pub fn render_grok_session_markdown(path: &Path, session_id: &str) -> Result<String> {
    let events = grok::parse_events(path, session_id)?;
    let mut session = events_to_session_data(&events, path, Engine::Grok);
    session.session_id = session_id.to_string();
    Ok(session_to_markdown(&session))
}

/// Render a source-backed activity slice for one session.
///
/// The full source is parsed first, then the normalized SessionData is sliced.
/// This preserves logical tool/result turns across the requested boundary.
pub fn render_session_activity_markdown_with_db(
    path: &Path,
    conn: Option<&Connection>,
    override_session_id: Option<&str>,
    window: &TimeWindow,
) -> Result<ActivityRender> {
    let engine = detect_engine(path)?;
    let events = match engine {
        Engine::Claude => claude::parse_events(path)?,
        Engine::Codex => codex::parse_events(path)?,
        Engine::Gemini => gemini::parse_events(path)?,
        Engine::Agy => agy::parse_events(path)?,
        Engine::Hermes => {
            let Some(session_id) = override_session_id else {
                bail!("Hermes activity rendering requires override_session_id")
            };
            hermes::parse_events(path, session_id)?
        }
        Engine::Grok => {
            bail!("Grok sessions require native session-directory activity rendering")
        }
    };
    let mut session = checked_session_data(&events, path, engine, conn, override_session_id)?;

    if session.subagent_deltas.is_empty() {
        if let Some(conn) = conn {
            if let Some(db_deltas) =
                load_subagent_deltas_from_db_window(conn, &session.session_id, window)
            {
                session.subagent_deltas = db_deltas;
            }
        }
    }

    Ok(render_activity_slice(session, window))
}

/// Render an activity slice for one logical Hermes session from a SQLite state DB.
pub fn render_hermes_session_activity_markdown(
    path: &Path,
    conn: &Connection,
    session_id: &str,
    window: &TimeWindow,
) -> Result<ActivityRender> {
    let events = hermes::parse_events(path, session_id)?;
    let mut session = events_to_session_data(&events, path, Engine::Hermes);
    session.session_id = session_id.to_string();

    if session.subagent_deltas.is_empty() {
        if let Some(db_deltas) =
            load_subagent_deltas_from_db_window(conn, &session.session_id, window)
        {
            session.subagent_deltas = db_deltas;
        }
    }

    Ok(render_activity_slice(session, window))
}

/// Render an activity slice for one native Grok session directory.
pub fn render_grok_session_activity_markdown(
    path: &Path,
    session_id: &str,
    window: &TimeWindow,
) -> Result<ActivityRender> {
    let events = grok::parse_events(path, session_id)?;
    let mut session = events_to_session_data(&events, path, Engine::Grok);
    session.session_id = session_id.to_string();
    Ok(render_activity_slice(session, window))
}

// ---------------------------------------------------------------------------
// Truncation helpers
// ---------------------------------------------------------------------------

/// Truncate human prompt: full if <= limit, else first preview chars + note.
fn truncate_human(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() <= TRUNCATION_LIMIT {
        return trimmed.to_string();
    }
    let preview: String = trimmed.chars().take(TRUNCATION_PREVIEW).collect();
    format!(
        "{}\n\n[... truncated from {} chars]",
        preview,
        trimmed.len()
    )
}

/// Truncate Claude response: full if <= limit, else first preview chars + note.
fn truncate_claude(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() <= TRUNCATION_LIMIT {
        return trimmed.to_string();
    }
    let preview: String = trimmed.chars().take(TRUNCATION_PREVIEW).collect();
    format!(
        "{}\n\n[... continued, {} chars total]",
        preview,
        trimmed.len()
    )
}

fn strip_xml_tags(text: &str) -> String {
    let re = Regex::new(r"</?[^>]+>").expect("xml tag regex");
    re.replace_all(text, "").to_string()
}

/// Detect skill injection messages and replace with succinct note.
fn filter_skill_injection(text: &str) -> String {
    if text.is_empty() {
        return text.to_string();
    }
    let trimmed = text.trim();
    if trimmed.starts_with("Base directory for this skill:") {
        if let Some(first_line) = trimmed.lines().next() {
            if let Some((_prefix, path)) = first_line.split_once(':') {
                return format!("[Skill loaded: `{}`]", path.trim());
            }
        }
    }
    text.to_string()
}

// ---------------------------------------------------------------------------
// Time formatting
// ---------------------------------------------------------------------------

fn dubai_offset() -> FixedOffset {
    FixedOffset::east_opt(DUBAI_OFFSET_SECS).expect("Dubai UTC+4 offset is valid")
}

/// Parse ISO timestamp and convert to Dubai time (UTC+4).
fn parse_ts(ts: Option<&str>) -> Option<DateTime<FixedOffset>> {
    let raw = ts?;
    // Try RFC3339 first (handles Z and offset suffixes).
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&dubai_offset()));
    }
    // Fallback: replace Z with +00:00 and retry.
    let normalized = raw.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.with_timezone(&dubai_offset()));
    }
    // Last resort: try parsing as UTC naive.
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        let utc = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
        return Some(utc.with_timezone(&dubai_offset()));
    }
    None
}

/// Format timestamp as HH:MM in Dubai time.
fn fmt_time(ts: Option<&str>) -> String {
    match parse_ts(ts) {
        Some(dt) => dt.format("%H:%M").to_string(),
        None => "??:??".to_string(),
    }
}

/// Format duration in seconds as Xh Ym or Xm.
fn fmt_duration(seconds: Option<f64>) -> String {
    let Some(secs) = seconds else {
        return "unknown".to_string();
    };
    if secs <= 0.0 {
        return "unknown".to_string();
    }
    let total = secs as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// Return the proper-cased assistant label for a given engine.
fn engine_label(engine: Engine) -> &'static str {
    match engine {
        Engine::Claude => "Claude",
        Engine::Codex => "Codex",
        Engine::Gemini => "Gemini",
        Engine::Agy => "Agy",
        Engine::Hermes => "Hermes",
        Engine::Grok => "Grok",
    }
}

/// Simplify model name for display.
fn fmt_model(model: &str) -> String {
    if model.is_empty() {
        return "unknown".to_string();
    }
    let lower = model.to_lowercase();
    // Claude model families.
    if lower.contains("opus") {
        return "Opus".to_string();
    }
    if lower.contains("sonnet") {
        return "Sonnet".to_string();
    }
    if lower.contains("haiku") {
        return "Haiku".to_string();
    }
    // Codex models (e.g. "gpt-5.3-codex", "codex-1", "o4-mini").
    if lower.contains("codex") {
        // Extract version prefix before "codex" if present (e.g. "GPT-5.3").
        if let Some(pos) = lower.find("codex") {
            let prefix = model[..pos].trim_end_matches('-');
            if prefix.is_empty() {
                return "Codex".to_string();
            }
            return format!("{} Codex", prefix.to_uppercase());
        }
        return "Codex".to_string();
    }
    // o-series models (e.g. "o4-mini", "o3").
    if lower.starts_with("o") && lower.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) {
        return model.to_string();
    }
    if model.contains('-') {
        model.split('-').next().unwrap_or(model).to_string()
    } else {
        model.to_string()
    }
}

// ---------------------------------------------------------------------------
// Tool annotation formatters
// ---------------------------------------------------------------------------

/// Format a tool_use content block as an inline annotation.
fn fmt_tool_annotation(name: &str, input: &Value, tool_id: &str) -> Option<ToolAnnotation> {
    let inp = resolve_input(input);

    let simple = |text: String| ToolAnnotation::Simple {
        text,
        tool_id: tool_id.to_string(),
    };

    match name {
        "Read" => {
            let path = get_str(&inp, "file_path").unwrap_or("?");
            let offset = inp.get("offset").and_then(Value::as_i64);
            let limit = inp.get("limit").and_then(Value::as_i64);
            let annotation = match (offset, limit) {
                (Some(off), Some(lim)) => {
                    format!("-> Read: `{path}` (lines {off}-{})", off + lim)
                }
                (None, Some(lim)) => {
                    format!("-> Read: `{path}` (first {lim} lines)")
                }
                _ => format!("-> Read: `{path}`"),
            };
            Some(simple(annotation))
        }
        "Write" => {
            let path = get_str(&inp, "file_path").unwrap_or("?");
            Some(simple(format!("-> Write: `{path}`")))
        }
        "Edit" => {
            let path = get_str(&inp, "file_path").unwrap_or("?");
            match (get_str(&inp, "change_type"), get_str(&inp, "move_path")) {
                (Some("delete"), _) => Some(simple(format!("-> Delete: `{path}`"))),
                (_, Some(dest)) => Some(simple(format!("-> Move: `{path}` to `{dest}`"))),
                _ => Some(simple(format!("-> Edit: `{path}`"))),
            }
        }
        "Grep" | "Glob" => {
            let pattern = get_str(&inp, "pattern").unwrap_or("?");
            Some(simple(format!("-> Search: `{pattern}`")))
        }
        "Bash" | "exec_command" => {
            let cmd = get_str(&inp, "command")
                .or_else(|| get_str(&inp, "cmd"))
                .unwrap_or("?");
            let display = if cmd.chars().count() > 60 {
                let short: String = cmd.chars().take(57).collect();
                format!("{short}...")
            } else {
                cmd.to_string()
            };
            let outcome = match (
                get_str(&inp, "status"),
                inp.get("exit_code").and_then(Value::as_i64),
            ) {
                (Some(status), Some(exit)) => format!(" ({status}, exit {exit})"),
                (Some(status), None) => format!(" ({status}, exit unknown)"),
                _ => String::new(),
            };
            Some(simple(format!("-> Bash: `{display}`{outcome}")))
        }
        "apply_patch" => Some(simple("-> Patch (apply_patch)".to_string())),
        "Task" | "Agent" => {
            let desc = get_str(&inp, "description").unwrap_or("").to_string();
            let prompt = get_str(&inp, "prompt").unwrap_or("").to_string();
            let model = get_str(&inp, "model").unwrap_or("sonnet").to_string();
            let subagent_type = get_str(&inp, "subagent_type").unwrap_or("").to_string();
            Some(ToolAnnotation::Task(TaskInfo {
                description: desc,
                prompt,
                model,
                subagent_type,
                tool_id: tool_id.to_string(),
            }))
        }
        "WebFetch" => {
            let url = get_str(&inp, "url").unwrap_or("?");
            Some(simple(format!("-> WebFetch: `{url}`")))
        }
        "WebSearch" => {
            let query = get_str(&inp, "query").unwrap_or("?");
            Some(simple(format!("-> WebSearch: `{query}`")))
        }
        _ => Some(simple(format!("-> {name}"))),
    }
}

/// Resolve tool input, handling truncated inputs.
fn resolve_input(input: &Value) -> Value {
    if let Some(obj) = input.as_object() {
        if obj.contains_key("_truncated") {
            if let Some(raw) = obj.get("_truncated").and_then(Value::as_str) {
                // Try to extract useful info from truncated string.
                if raw.contains("file_path") {
                    let attempt =
                        format!("{}}}", raw.trim_end_matches("...").trim_end_matches('}'));
                    if let Ok(parsed) = serde_json::from_str::<Value>(&format!("{attempt}}}")) {
                        return parsed;
                    }
                }
            }
            return Value::Object(serde_json::Map::new());
        }
    }
    input.clone()
}

fn get_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Format an integer with comma separators (e.g., 1234567 -> "1,234,567").
fn format_with_commas(n: i64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len <= 3 {
        return s;
    }
    let mut result = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(b as char);
    }
    result
}

// ---------------------------------------------------------------------------
// Content extraction
// ---------------------------------------------------------------------------

/// Extract concatenated text from content blocks.
fn extract_text_from_blocks(blocks: &[ContentBlock]) -> String {
    let texts: Vec<&str> = blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            }
            _ => None,
        })
        .collect();
    texts.join("\n\n")
}

/// Extract tool annotations from content blocks.
fn extract_tool_annotations(blocks: &[ContentBlock]) -> Vec<ToolAnnotation> {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { name, input, id } => fmt_tool_annotation(name, input, id),
            _ => None,
        })
        .collect()
}

/// Extract tool_result blocks indexed by tool_use_id.
fn extract_tool_results(blocks: &[ContentBlock]) -> HashMap<String, String> {
    let mut results = HashMap::new();
    for block in blocks {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
        } = block
        {
            if !tool_use_id.is_empty() {
                results.insert(tool_use_id.clone(), content.clone());
            }
        }
    }
    results
}

// ---------------------------------------------------------------------------
// Task block formatting
// ---------------------------------------------------------------------------

/// Format a Task (subagent) block with prompt, result, and inline delta.
fn fmt_task_block(task: &TaskInfo, result: Option<&str>, delta: Option<&SubagentDelta>) -> String {
    let mut lines = Vec::new();
    let model = fmt_model(&task.model);
    let agent_label = if task.subagent_type.is_empty() {
        String::new()
    } else {
        format!("{} ", task.subagent_type)
    };
    lines.push(format!(
        "-> **Subagent** ({agent_label}{model}): {}",
        task.description
    ));
    lines.push(String::new());

    // Full prompt.
    if !task.prompt.is_empty() {
        lines.push("**Prompt given:**".to_string());
        lines.push(format!("> {}", task.prompt.replace('\n', "\n> ")));
        lines.push(String::new());
    }

    // Full result.
    if let Some(raw_content) = result {
        let mut content = raw_content.to_string();

        // Strip <usage> block.
        if content.contains("<usage>") {
            let re = Regex::new(r"(?s)<usage>.*?</usage>").expect("usage regex");
            content = re.replace_all(&content, "").trim().to_string();
        }

        // Strip agentId line.
        if content.contains("agentId:") {
            let re = Regex::new(r"agentId: \w+[^\n]*\n?").expect("agentId regex");
            content = re.replace_all(&content, "").trim().to_string();
        }

        lines.push("**Result returned:**".to_string());
        lines.push(format!("> {}", content.replace('\n', "\n> ")));
        lines.push(String::new());

        // Delta info.
        if let Some(d) = delta {
            let mut delta_parts = Vec::new();

            // Files written.
            if !d.files_written.is_empty() {
                if d.files_written.len() == 1 {
                    let filename = Path::new(&d.files_written[0].0)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&d.files_written[0].0);
                    delta_parts.push(format!("1 file written (`{filename}`)"));
                } else {
                    delta_parts.push(format!("{} files written", d.files_written.len()));
                }
            }

            // Commands.
            if !d.commands.is_empty() {
                if d.commands.len() == 1 {
                    let cmd = &d.commands[0];
                    let cmd_short = if cmd.chars().count() > 40 {
                        let short: String = cmd.chars().take(37).collect();
                        format!("{short}...")
                    } else {
                        cmd.clone()
                    };
                    delta_parts.push(format!("1 command (`{cmd_short}`)"));
                } else {
                    delta_parts.push(format!("{} commands", d.commands.len()));
                }
            }

            // Key tool counts.
            for tool in &["WebSearch", "WebFetch", "Read", "Edit", "Grep", "Glob"] {
                if let Some(&count) = d.tool_counts.get(*tool) {
                    if count > 0 {
                        delta_parts.push(format!("{count} {tool}"));
                    }
                }
            }

            // Stats line.
            let mut stats_parts = Vec::new();
            if let Some(duration_ms) = d.total_duration_ms {
                let secs = duration_ms / 1000;
                let mins = secs / 60;
                let rem = secs % 60;
                if mins > 0 {
                    stats_parts.push(format!("{mins}m {rem}s"));
                } else {
                    stats_parts.push(format!("{secs}s"));
                }
            }
            if let Some(tokens) = d.total_tokens {
                if tokens >= 1000 {
                    stats_parts.push(format!("{}k tokens", tokens / 1000));
                } else {
                    stats_parts.push(format!("{tokens} tokens"));
                }
            }
            if let Some(tool_count) = d.total_tool_use_count {
                stats_parts.push(format!("{tool_count} tool calls"));
            }

            if !delta_parts.is_empty() {
                lines.push(format!("**Delta:** {}", delta_parts.join(", ")));
            }
            if !stats_parts.is_empty() {
                lines.push(format!("*({})*", stats_parts.join(", ")));
            }
        }
    }

    lines.push(String::new());
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// File / command / subagent collection
// ---------------------------------------------------------------------------

/// Collect files read and written from all turns.
fn collect_files(turns: &[Turn]) -> (Vec<String>, Vec<(String, String)>) {
    let mut reads = Vec::new();
    // Keep the last action per path in a deterministic order. Both the
    // visible top twenty and the handoff chunk plan depend on that order.
    let mut writes = BTreeMap::new();

    for turn in turns {
        for block in &turn.assistant_content {
            let ContentBlock::ToolUse { name, input, .. } = block else {
                continue;
            };
            if input
                .as_object()
                .is_some_and(|o| o.contains_key("_truncated"))
            {
                continue;
            }
            match name.as_str() {
                "Read" => {
                    if let Some(path) = get_str(input, "file_path") {
                        if !reads.contains(&path.to_string()) {
                            reads.push(path.to_string());
                        }
                    }
                }
                "Write" => {
                    if let Some(path) = get_str(input, "file_path") {
                        writes.insert(path.to_string(), "created".to_string());
                    }
                }
                "Edit" => {
                    if let Some(path) = get_str(input, "file_path") {
                        let action = match get_str(input, "change_type") {
                            Some("delete") => "deleted",
                            _ => "edited",
                        };
                        writes.insert(path.to_string(), action.to_string());
                    }
                }
                _ => {}
            }
        }
    }

    (reads, writes.into_iter().collect())
}

/// Collect bash commands from all turns.
fn collect_commands(turns: &[Turn]) -> Vec<String> {
    let mut commands = Vec::new();
    let mut seen = BTreeSet::new();
    for turn in turns {
        for block in &turn.assistant_content {
            if let ContentBlock::ToolUse { name, input, .. } = block {
                if matches!(name.as_str(), "Bash" | "exec_command") {
                    if let Some(cmd) = get_str(input, "command").or_else(|| get_str(input, "cmd")) {
                        if seen.insert(cmd) {
                            commands.push(cmd.to_string());
                        }
                    }
                }
            }
        }
    }
    commands
}

/// Collect subagent info from Task tool calls (for model mapping).
fn collect_subagents(turns: &[Turn]) -> Vec<SubagentInfo> {
    let mut agents = Vec::new();
    for turn in turns {
        for block in &turn.assistant_content {
            if let ContentBlock::ToolUse { name, input, id } = block {
                if name == "Task" || name == "Agent" {
                    let desc = get_str(input, "description").unwrap_or("").to_string();
                    let prompt_raw = get_str(input, "prompt").unwrap_or("");
                    let prompt: String = prompt_raw.chars().take(100).collect();
                    let model = get_str(input, "model").unwrap_or("sonnet").to_string();
                    agents.push(SubagentInfo {
                        description: desc,
                        prompt,
                        model,
                        tool_use_id: id.clone(),
                    });
                }
            }
        }
    }
    agents
}

/// Build a map from agent_id to model by joining Task tool_use_ids with their
/// tool_result content (which contains agentId). This replaces fragile positional
/// indexing between `collect_subagents()` ordering and `subagent_deltas` ordering.
fn build_agent_model_map(turns: &[Turn]) -> HashMap<String, String> {
    let task_infos = collect_subagents(turns);

    // Collect tool_result content keyed by tool_use_id from user content blocks.
    let mut tool_results: HashMap<String, String> = HashMap::new();
    for turn in turns {
        for block in &turn.user_content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
            } = block
            {
                if !tool_use_id.is_empty() {
                    tool_results.insert(tool_use_id.clone(), content.clone());
                }
            }
        }
    }

    let mut model_map: HashMap<String, String> = HashMap::new();
    for info in &task_infos {
        if let Some(result_content) = tool_results.get(&info.tool_use_id) {
            if let Some(agent_id) = extract_agent_id_from_result(result_content) {
                // Store both full and 8-char prefix keys: SubagentDelta.agent_id
                // is the full ID when from JSONL progress events, but the short
                // 8-char DB ID when loaded via load_subagent_deltas_from_db.
                let short: String = agent_id.chars().take(8).collect();
                model_map.insert(agent_id.clone(), info.model.clone());
                model_map.insert(short, info.model.clone());
            }
        }
    }
    model_map
}

// ---------------------------------------------------------------------------
// Open threads extraction
// ---------------------------------------------------------------------------

/// Extract TODOs and next steps from final responses.
fn extract_open_threads(turns: &[Turn]) -> Vec<String> {
    let mut threads = Vec::new();
    if turns.is_empty() {
        return threads;
    }

    let start = if turns.len() >= 2 { turns.len() - 2 } else { 0 };

    for turn in &turns[start..] {
        let text = extract_text_from_blocks(&turn.assistant_content);
        for line in text.lines() {
            let lower = line.to_lowercase();
            let trimmed = lower.trim();
            if ["todo", "fixme", "next step", "remain", "still need"]
                .iter()
                .any(|marker| trimmed.contains(marker))
            {
                let clean = line.trim().trim_start_matches(&['-', '*', '#'][..]).trim();
                if !clean.is_empty() && clean.len() < 200 {
                    threads.push(clean.to_string());
                }
            }
        }
    }

    threads.truncate(5);
    threads
}

// ---------------------------------------------------------------------------
// Event-to-SessionData conversion
// ---------------------------------------------------------------------------

/// Convert a canonical event stream into a `SessionData` ready for rendering.
///
/// Replaces the old `parse_jsonl_to_session` — works with both Claude and
/// Codex events since both emit the same `SessionEvent` types.
fn events_to_session_data<'a>(
    events: &'a [SessionEvent],
    path: &Path,
    engine: Engine,
) -> SessionData {
    let mut session_id: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut timestamps: Vec<String> = Vec::new();
    let mut models: BTreeSet<String> = BTreeSet::new();
    let mut total_input_tokens = 0i64;
    let mut total_output_tokens = 0i64;
    let mut cache_read_tokens = 0i64;
    let mut cache_creation_tokens = 0i64;
    let mut usage_keys_seen: BTreeSet<String> = BTreeSet::new();

    // -- Build turns from events --
    let mut turns: Vec<Turn> = Vec::new();
    let mut current_turn: Option<Turn> = None;
    let mut turn_number = 0i32;
    let mut native_turn = None;
    let mut native_indices = HashMap::new();

    // Subagent tracking.
    let mut subagent_deltas_map: HashMap<String, SubagentDelta> = HashMap::new();
    // Extracted from tool_result payloads (legacy toolUseResult parity).
    let mut subagent_stats_by_agent_id: HashMap<String, SubagentToolResultStats> = HashMap::new();
    // Map tool_use_id → tool_result content for Task matching.
    let mut tool_result_contents: HashMap<String, String> = HashMap::new();

    for event in events {
        if let Some(ts) = &event.timestamp {
            timestamps.push(ts.clone());
        }

        // Late native completions belong to their original task. If that
        // task had no prompt or earlier activity, give it its own turn.
        let mut attach_tool = |owner: Option<&'a str>, block: ContentBlock| {
            if engine != Engine::Codex && current_turn.is_none() {
                return;
            }
            let mut new_turn = || {
                turn_number += 1;
                Turn::new(turn_number, &event.timestamp, Vec::new())
            };
            let turn = if let Some(id) = owner.filter(|id| Some(*id) != native_turn) {
                let index = native_indices.entry(id).or_insert_with(|| {
                    turns.push(new_turn());
                    turns.len() - 1
                });
                &mut turns[*index]
            } else {
                current_turn.get_or_insert_with(new_turn)
            };
            if let Some(ts) = &event.timestamp {
                turn.timestamps.push(ts.clone());
                turn.timestamp_end = Some(ts.clone());
            }
            turn.assistant_content.push(block);
        };

        match &event.kind {
            EventKind::Meta {
                session_id: sid,
                model,
                ..
            } => {
                if session_id.is_none() {
                    if let Some(id) = sid {
                        session_id = Some(id.clone());
                    }
                }
                if let Some(m) = model {
                    if !m.starts_with('<') {
                        models.insert(m.clone());
                    }
                }
            }

            EventKind::Summary { text } => {
                summary = Some(text.clone());
            }

            EventKind::Usage {
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                cache_creation_input_tokens,
                dedup_key,
                ..
            } => {
                let should_count = dedup_key
                    .as_ref()
                    .map(|key| usage_keys_seen.insert(key.clone()))
                    .unwrap_or(true);
                if should_count {
                    total_input_tokens += input_tokens;
                    total_output_tokens += output_tokens;
                    cache_read_tokens += cache_read_input_tokens;
                    cache_creation_tokens += cache_creation_input_tokens;
                    if let Some(ref mut turn) = current_turn {
                        turn.input_tokens += input_tokens;
                        turn.output_tokens += output_tokens;
                        turn.cache_read_tokens += cache_read_input_tokens;
                        turn.cache_creation_tokens += cache_creation_input_tokens;
                        if let Some(ts) = &event.timestamp {
                            turn.timestamps.push(ts.clone());
                            turn.timestamp_end = Some(ts.clone());
                        }
                    }
                }
            }

            EventKind::UserMessage { content } => {
                // Check for interruption.
                let is_interrupt = content.iter().any(|block| {
                    if let ParserContentBlock::Text(text) = block {
                        text.contains("[Request interrupted by user]")
                    } else {
                        false
                    }
                });
                if is_interrupt {
                    continue;
                }

                // Save previous turn.
                if let Some(t) = current_turn.take() {
                    turns.push(t);
                }

                turn_number += 1;
                let user_blocks = convert_content_blocks(content);

                // Also extract tool results from user message (Claude sends them here).
                for block in content {
                    if let ParserContentBlock::ToolResult {
                        tool_use_id,
                        content: result_content,
                    } = block
                    {
                        if !tool_use_id.is_empty() {
                            tool_result_contents
                                .insert(tool_use_id.clone(), result_content.clone());
                        }
                        if let Some((agent_id, stats)) =
                            extract_subagent_tool_result_stats(result_content)
                        {
                            subagent_stats_by_agent_id.insert(agent_id, stats);
                        }
                    }
                }

                current_turn = Some(Turn::new(turn_number, &event.timestamp, user_blocks));
            }

            EventKind::AssistantMessage { content, model, .. } => {
                if current_turn.is_none() {
                    turn_number += 1;
                    current_turn = Some(Turn::new(turn_number, &event.timestamp, Vec::new()));
                }

                if let Some(m) = model {
                    if !m.starts_with('<') {
                        models.insert(m.clone());
                    }
                }

                let blocks = convert_content_blocks(content);
                if let Some(ref mut turn) = current_turn {
                    if let Some(ts) = &event.timestamp {
                        turn.timestamps.push(ts.clone());
                    }
                    turn.assistant_content.extend(blocks);
                    turn.timestamp_end = event.timestamp.clone();
                    turn.model = model.clone();
                }
            }

            EventKind::ToolResult {
                tool_use_id,
                content: result_content,
                ..
            } => {
                // Store for Task matching.
                if !tool_use_id.is_empty() {
                    if let Some(text) = result_content {
                        tool_result_contents.insert(tool_use_id.clone(), text.clone());
                        if let Some((agent_id, stats)) = extract_subagent_tool_result_stats(text) {
                            subagent_stats_by_agent_id.insert(agent_id, stats);
                        }
                    }
                }
                if let Some(ref mut turn) = current_turn {
                    if let Some(ts) = &event.timestamp {
                        turn.timestamps.push(ts.clone());
                        turn.timestamp_end = Some(ts.clone());
                    }
                }
            }

            EventKind::SubagentProgress {
                agent_id,
                prompt,
                message,
                timestamp: progress_timestamp,
                total_tokens,
                total_duration_ms,
                total_tool_use_count,
                ..
            } => {
                let entry = subagent_deltas_map
                    .entry(agent_id.clone())
                    .or_insert_with(|| SubagentDelta {
                        agent_id: agent_id.clone(),
                        prompt: prompt.clone(),
                        files_read: Vec::new(),
                        files_written: Vec::new(),
                        commands: Vec::new(),
                        tool_counts: HashMap::new(),
                        timestamps: Vec::new(),
                        total_tokens: None,
                        total_duration_ms: None,
                        total_tool_use_count: None,
                    });

                if let Some(ts) = event.timestamp.as_deref().or(progress_timestamp.as_deref()) {
                    entry.timestamps.push(ts.to_string());
                }

                // Update stats (take latest non-None).
                if total_tokens.is_some() {
                    entry.total_tokens = *total_tokens;
                }
                if total_duration_ms.is_some() {
                    entry.total_duration_ms = *total_duration_ms;
                }
                if total_tool_use_count.is_some() {
                    entry.total_tool_use_count = *total_tool_use_count;
                }

                // Extract tool usage from the progress message content.
                if let Some(msg) = message {
                    extract_subagent_tool_usage(entry, msg);
                }
            }

            EventKind::CodexTurn(turn) => {
                // A new native task may start with tools and no user message.
                // Close the previous turn once, preserving repeated contexts
                // from the same task and the owner of late completions.
                let id = turn.turn_id.as_str();
                if let Some(previous) = native_turn.replace(id).filter(|old| *old != id) {
                    if let Some(finished) = current_turn.take() {
                        native_indices.insert(previous, turns.len());
                        turns.push(finished);
                    }
                }
            }
            EventKind::ToolCallMirror => {}
            EventKind::CommandExecution {
                command,
                exit_code,
                execution,
            } => {
                attach_tool(
                    execution.turn_id.as_deref(),
                    ContentBlock::ToolUse {
                        name: "exec_command".to_owned(),
                        input: serde_json::json!({"cmd": command, "status": execution.status, "exit_code": exit_code}),
                        id: execution.id.clone(),
                    },
                );
            }

            EventKind::ToolUse(tool_event) | EventKind::ObservedTool(tool_event, _) => {
                let owner = match &event.kind {
                    EventKind::ObservedTool(_, turn_id) => turn_id.as_deref(),
                    _ => None,
                };
                attach_tool(
                    owner,
                    ContentBlock::ToolUse {
                        name: tool_event.name.clone(),
                        input: tool_event.input.clone(),
                        id: tool_event.id.clone(),
                    },
                );
            }

            // Provider errors are indexed separately. Render any user-visible
            // assistant message once, through the ordinary message path.
            EventKind::ProviderError { .. }
            | EventKind::SubagentCompletion { .. }
            | EventKind::StopSignal { .. } => {}
        }
    }

    if let Some(t) = current_turn.take() {
        turns.push(t);
    }

    // Apply tool-result-derived aggregate stats to matching agents.
    for (agent_id, stats) in subagent_stats_by_agent_id {
        if let Some(entry) = subagent_deltas_map.get_mut(&agent_id) {
            if stats.total_tokens.is_some() {
                entry.total_tokens = stats.total_tokens;
            }
            if stats.total_duration_ms.is_some() {
                entry.total_duration_ms = stats.total_duration_ms;
            }
            if stats.total_tool_use_count.is_some() {
                entry.total_tool_use_count = stats.total_tool_use_count;
            }
        }
    }

    // Merge tool_result_contents into turn user_content for Task matching.
    // The rendering code looks up tool results by ID in user_content blocks.
    // We already captured ToolResult events above; now inject them into
    // the appropriate turn's user_content if not already present.
    for turn in &mut turns {
        // Check which tool_use_ids appear in assistant_content
        let tool_ids: Vec<String> = turn
            .assistant_content
            .iter()
            .filter_map(|b| {
                if let ContentBlock::ToolUse { id, .. } = b {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();

        for tid in tool_ids {
            // If there's a result for this tool but it's not in user_content, add it.
            let already_has = turn.user_content.iter().any(|b| {
                if let ContentBlock::ToolResult { tool_use_id, .. } = b {
                    tool_use_id == &tid
                } else {
                    false
                }
            });
            if !already_has {
                if let Some(content) = tool_result_contents.get(&tid) {
                    turn.user_content.push(ContentBlock::ToolResult {
                        tool_use_id: tid,
                        content: content.clone(),
                    });
                }
            }
        }
    }

    // Timestamps and duration.
    timestamps.sort();
    let ts_start = timestamps.first().cloned();
    let ts_end = timestamps.last().cloned();
    let duration_seconds = compute_duration(ts_start.as_deref(), ts_end.as_deref());

    // Subagent deltas sorted by first timestamp.
    let mut subagent_deltas: Vec<SubagentDelta> = subagent_deltas_map.into_values().collect();
    subagent_deltas.sort_by(|a, b| {
        let a_min = a.timestamps.iter().min().cloned().unwrap_or_default();
        let b_min = b.timestamps.iter().min().cloned().unwrap_or_default();
        a_min.cmp(&b_min).then_with(|| a.agent_id.cmp(&b.agent_id))
    });

    SessionData {
        session_id: session_id
            .unwrap_or_else(|| crate::parser::common::fallback_session_id(path, engine)),
        summary,
        engine,
        turns,
        timestamp_start: ts_start,
        timestamp_end: ts_end,
        duration_seconds,
        models_used: models.into_iter().collect(),
        total_input_tokens,
        total_output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        subagent_deltas,
    }
}

fn load_subagent_deltas_from_db(conn: &Connection, session_id: &str) -> Option<Vec<SubagentDelta>> {
    // Try full session_id first, then fall back to the 8-char short prefix.
    // Note: load_child_sessions returns Some(vec![]) (not None) when no rows
    // match — so we must check for empty vecs, not just None, before falling back.
    let child_rows = {
        let rows = load_child_sessions(conn, session_id)?;
        if rows.is_empty() {
            let short_id: String = session_id.chars().take(8).collect();
            if short_id == session_id {
                return None;
            }
            let fallback = load_child_sessions(conn, &short_id)?;
            if fallback.is_empty() {
                return None;
            }
            fallback
        } else {
            rows
        }
    };

    let mut deltas = Vec::with_capacity(child_rows.len());
    for (
        child_id,
        input_tokens,
        output_tokens,
        cache_read,
        cache_creation,
        tool_count,
        started_at,
        ended_at,
    ) in child_rows
    {
        let (files_read, files_written, commands) = load_child_facts(conn, &child_id)?;
        let prompt = load_first_user_prompt(conn, &child_id).unwrap_or_default();
        deltas.push(SubagentDelta {
            agent_id: child_id,
            prompt,
            files_read,
            files_written,
            commands,
            tool_counts: HashMap::new(),
            timestamps: vec![started_at.clone()],
            total_tokens: Some(input_tokens + output_tokens + cache_read + cache_creation),
            total_duration_ms: calculate_duration_ms(&started_at, ended_at.as_deref()),
            total_tool_use_count: Some(tool_count),
        });
    }

    Some(deltas)
}

fn load_subagent_deltas_from_db_window(
    conn: &Connection,
    session_id: &str,
    window: &TimeWindow,
) -> Option<Vec<SubagentDelta>> {
    let child_rows = {
        let rows = load_child_sessions_window(conn, session_id, window)?;
        if rows.is_empty() {
            let short_id: String = session_id.chars().take(8).collect();
            if short_id == session_id {
                return None;
            }
            let fallback = load_child_sessions_window(conn, &short_id, window)?;
            if fallback.is_empty() {
                return None;
            }
            fallback
        } else {
            rows
        }
    };

    let mut deltas = Vec::with_capacity(child_rows.len());
    for (
        child_id,
        input_tokens,
        output_tokens,
        cache_read,
        cache_creation,
        tool_count,
        started_at,
        ended_at,
    ) in child_rows
    {
        let (files_read, files_written, commands) =
            load_child_facts_window(conn, &child_id, window)?;
        let prompt = load_first_user_prompt(conn, &child_id).unwrap_or_default();
        deltas.push(SubagentDelta {
            agent_id: child_id,
            prompt,
            files_read,
            files_written,
            commands,
            tool_counts: HashMap::new(),
            timestamps: vec![started_at.clone()],
            total_tokens: Some(input_tokens + output_tokens + cache_read + cache_creation),
            total_duration_ms: calculate_duration_ms(&started_at, ended_at.as_deref()),
            total_tool_use_count: Some(tool_count),
        });
    }

    Some(deltas)
}

/// Load the first user_prompt fact's detail text for a subagent session.
/// Returns a truncated version suitable for the Task column in transcripts.
fn load_first_user_prompt(conn: &Connection, session_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT detail FROM facts
         WHERE session_id = :sid AND fact_type = 'user_prompt'
         ORDER BY turn_number ASC, ts ASC
         LIMIT 1",
        named_params! { ":sid": session_id },
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()?
    .map(|text| {
        let trimmed = text.trim().replace('\n', " ");
        if trimmed.len() > 80 {
            let truncated: String = trimmed.chars().take(80).collect();
            format!("{truncated}...")
        } else {
            trimmed
        }
    })
}

type ChildSessionRow = (String, i64, i64, i64, i64, i64, String, Option<String>);
type FileWriteRow = (String, String);
type ChildFacts = (Vec<String>, Vec<FileWriteRow>, Vec<String>);

fn load_child_sessions(conn: &Connection, parent_id: &str) -> Option<Vec<ChildSessionRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, total_input_tokens, total_output_tokens,
                    COALESCE(cache_read_tokens, 0), COALESCE(cache_creation_tokens, 0),
                    total_tools, started_at, ended_at
             FROM sessions
             WHERE parent_id = :parent_id
             ORDER BY started_at ASC",
        )
        .ok()?;

    let rows = stmt
        .query_map(named_params! { ":parent_id": parent_id }, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .ok()?;

    rows.collect::<std::result::Result<Vec<_>, _>>().ok()
}

fn load_child_sessions_window(
    conn: &Connection,
    parent_id: &str,
    window: &TimeWindow,
) -> Option<Vec<ChildSessionRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, total_input_tokens, total_output_tokens,
                    COALESCE(cache_read_tokens, 0), COALESCE(cache_creation_tokens, 0),
                    total_tools, started_at, ended_at
             FROM sessions
             WHERE parent_id = :parent_id
               AND started_at < :before
               AND COALESCE(ended_at, last_event_at, started_at) >= :since
             ORDER BY started_at ASC",
        )
        .ok()?;

    let rows = stmt
        .query_map(
            named_params! {
                ":parent_id": parent_id,
                ":since": &window.since,
                ":before": &window.before,
            },
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .ok()?;

    rows.collect::<std::result::Result<Vec<_>, _>>().ok()
}

fn load_child_facts(conn: &Connection, child_id: &str) -> Option<ChildFacts> {
    let mut stmt = conn
        .prepare(
            "SELECT fact_type, subject, detail
             FROM facts
             WHERE session_id = :sid
               AND fact_type IN ('file_read', 'file_write', 'command')
             ORDER BY ts ASC",
        )
        .ok()?;

    let rows = stmt
        .query_map(named_params! { ":sid": child_id }, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .ok()?
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;

    let mut files_read = Vec::new();
    let mut files_written = Vec::new();
    let mut commands = Vec::new();

    for (fact_type, subject, detail) in rows {
        match fact_type.as_str() {
            "file_read" => {
                if let Some(path) = subject {
                    if !files_read.contains(&path) {
                        files_read.push(path);
                    }
                }
            }
            "file_write" => {
                if let Some(path) = subject {
                    files_written.push((path, detail.unwrap_or_default()));
                }
            }
            "command" => {
                let command = detail.or(subject);
                if let Some(command) = command {
                    commands.push(command);
                }
            }
            _ => {}
        }
    }

    Some((files_read, files_written, commands))
}

fn load_child_facts_window(
    conn: &Connection,
    child_id: &str,
    window: &TimeWindow,
) -> Option<ChildFacts> {
    let mut stmt = conn
        .prepare(
            "SELECT fact_type, subject, detail
             FROM facts
             WHERE session_id = :sid
               AND ts >= :since
               AND ts < :before
               AND fact_type IN ('file_read', 'file_write', 'command')
             ORDER BY ts ASC",
        )
        .ok()?;

    let rows = stmt
        .query_map(
            named_params! {
                ":sid": child_id,
                ":since": &window.since,
                ":before": &window.before,
            },
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .ok()?
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;

    Some(child_facts_from_rows(rows))
}

fn child_facts_from_rows(rows: Vec<(String, Option<String>, Option<String>)>) -> ChildFacts {
    let mut files_read = Vec::new();
    let mut files_written = Vec::new();
    let mut commands = Vec::new();

    for (fact_type, subject, detail) in rows {
        match fact_type.as_str() {
            "file_read" => {
                if let Some(path) = subject {
                    if !files_read.contains(&path) {
                        files_read.push(path);
                    }
                }
            }
            "file_write" => {
                if let Some(path) = subject {
                    files_written.push((path, detail.unwrap_or_default()));
                }
            }
            "command" => {
                let command = detail.or(subject);
                if let Some(command) = command {
                    commands.push(command);
                }
            }
            _ => {}
        }
    }

    (files_read, files_written, commands)
}

fn calculate_duration_ms(started: &str, ended: Option<&str>) -> Option<i64> {
    let start = DateTime::parse_from_rfc3339(started).ok()?;
    let end = DateTime::parse_from_rfc3339(ended?).ok()?;
    Some((end - start).num_milliseconds())
}

/// Convert parser content blocks to renderer content blocks.
fn convert_content_blocks(blocks: &[ParserContentBlock]) -> Vec<ContentBlock> {
    blocks
        .iter()
        .map(|block| match block {
            ParserContentBlock::Text(text) => ContentBlock::Text { text: text.clone() },
            ParserContentBlock::Thinking => ContentBlock::Thinking,
            ParserContentBlock::ToolUse(ToolUseEvent { id, name, input }) => {
                ContentBlock::ToolUse {
                    name: name.clone(),
                    input: input.clone(),
                    id: id.clone(),
                }
            }
            ParserContentBlock::ToolResult {
                tool_use_id,
                content,
            } => ContentBlock::ToolResult {
                tool_use_id: tool_use_id.clone(),
                content: content.clone(),
            },
        })
        .collect()
}

/// Extract tool usage from a subagent progress message.
fn extract_subagent_tool_usage(entry: &mut SubagentDelta, msg: &Value) {
    // Progress messages can have nested assistant message with tool_use blocks.
    if msg.get("type").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    let inner_msg = msg.get("message").unwrap_or(msg);
    let Some(content) = inner_msg.get("content").and_then(Value::as_array) else {
        return;
    };

    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let tool_name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let inp = block.get("input").cloned().unwrap_or(Value::Null);

        *entry.tool_counts.entry(tool_name.clone()).or_insert(0) += 1;

        match tool_name.as_str() {
            "Read" => {
                if let Some(path) = get_str(&inp, "file_path") {
                    if !entry.files_read.contains(&path.to_string()) {
                        entry.files_read.push(path.to_string());
                    }
                }
            }
            "Write" => {
                if let Some(path) = get_str(&inp, "file_path") {
                    let existing = entry.files_written.iter().any(|(p, _)| p == path);
                    if !existing {
                        entry
                            .files_written
                            .push((path.to_string(), "created".to_string()));
                    }
                }
            }
            "Edit" => {
                if let Some(path) = get_str(&inp, "file_path") {
                    let existing = entry.files_written.iter().any(|(p, _)| p == path);
                    if !existing {
                        entry
                            .files_written
                            .push((path.to_string(), "edited".to_string()));
                    }
                }
            }
            "Bash" => {
                if let Some(cmd) = get_str(&inp, "command") {
                    if !entry.commands.contains(&cmd.to_string()) {
                        entry.commands.push(cmd.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Extract aggregate subagent stats from tool_result content.
///
/// This preserves legacy behavior where markdown parsing also consumed
/// `toolUseResult` totals in addition to progress records.
fn extract_subagent_tool_result_stats(content: &str) -> Option<(String, SubagentToolResultStats)> {
    let parsed_json = serde_json::from_str::<Value>(content).ok();

    let agent_id = parsed_json
        .as_ref()
        .and_then(|value| {
            value
                .get("agentId")
                .or_else(|| value.get("agent_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| extract_agent_id_from_result(content))
        .or_else(|| extract_string_field(content, &["agentId", "agent_id"]))?;

    let mut stats = SubagentToolResultStats::default();
    if let Some(json) = parsed_json.as_ref() {
        stats.total_tokens =
            extract_i64_from_value(json.get("totalTokens").or_else(|| json.get("total_tokens")));
        stats.total_duration_ms = extract_i64_from_value(
            json.get("totalDurationMs")
                .or_else(|| json.get("total_duration_ms")),
        );
        stats.total_tool_use_count = extract_i64_from_value(
            json.get("totalToolUseCount")
                .or_else(|| json.get("total_tool_use_count")),
        );
    }

    if stats.total_tokens.is_none() {
        stats.total_tokens = extract_i64_field(content, &["totalTokens", "total_tokens"]);
    }
    if stats.total_duration_ms.is_none() {
        stats.total_duration_ms =
            extract_i64_field(content, &["totalDurationMs", "total_duration_ms"]);
    }
    if stats.total_tool_use_count.is_none() {
        stats.total_tool_use_count =
            extract_i64_field(content, &["totalToolUseCount", "total_tool_use_count"]);
    }

    Some((agent_id, stats))
}

fn extract_i64_from_value(value: Option<&Value>) -> Option<i64> {
    value.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|raw| i64::try_from(raw).ok()))
            .or_else(|| v.as_str().and_then(|raw| raw.parse::<i64>().ok()))
    })
}

fn extract_string_field(content: &str, keys: &[&str]) -> Option<String> {
    for key in keys {
        let pattern = format!(
            r#"(?i)(?:"{}"|{})\s*[:=]\s*"([^"]+)""#,
            regex::escape(key),
            regex::escape(key)
        );
        let Ok(re) = Regex::new(&pattern) else {
            continue;
        };
        if let Some(caps) = re.captures(content) {
            if let Some(m) = caps.get(1) {
                return Some(m.as_str().to_string());
            }
        }
    }
    None
}

fn extract_i64_field(content: &str, keys: &[&str]) -> Option<i64> {
    for key in keys {
        let pattern = format!(
            r#"(?i)(?:"{}"|{})\s*[:=]\s*"?(?P<num>\d+)"?"#,
            regex::escape(key),
            regex::escape(key)
        );
        let Ok(re) = Regex::new(&pattern) else {
            continue;
        };
        if let Some(caps) = re.captures(content) {
            if let Some(num) = caps.name("num") {
                if let Ok(value) = num.as_str().parse::<i64>() {
                    return Some(value);
                }
            }
        }
    }
    None
}

/// Compute duration in seconds between two timestamps.
fn compute_duration(start: Option<&str>, end: Option<&str>) -> Option<f64> {
    let s = parse_ts(start)?;
    let e = parse_ts(end)?;
    let diff = e.signed_duration_since(s);
    Some(diff.num_seconds() as f64)
}

fn render_activity_slice(mut session: SessionData, window: &TimeWindow) -> ActivityRender {
    let source_started_at = session.timestamp_start.clone();
    let source_latest_event_at = session.timestamp_end.clone();
    let mut warnings = Vec::new();

    let selected_turns: Vec<Turn> = session
        .turns
        .iter()
        .filter(|turn| turn_overlaps_window(turn, window))
        .cloned()
        .collect();

    let selected_deltas: Vec<SubagentDelta> = session
        .subagent_deltas
        .iter()
        .filter(|delta| {
            delta
                .timestamps
                .iter()
                .any(|ts| timestamp_in_window(ts, window))
        })
        .cloned()
        .collect();

    let has_activity = !selected_turns.is_empty() || !selected_deltas.is_empty();
    let carried_in = source_started_at
        .as_deref()
        .is_some_and(|ts| timestamp_before(ts, &window.since))
        && has_activity;
    let continues_after = source_latest_event_at
        .as_deref()
        .is_some_and(|ts| !timestamp_before(ts, &window.before));

    if has_activity {
        warnings.push("token totals are best-effort from selected turns".to_string());
    }

    session.turns = selected_turns;
    session.subagent_deltas = selected_deltas;
    session.timestamp_start = session
        .turns
        .iter()
        .flat_map(|turn| turn.timestamps.iter().cloned())
        .chain(
            session
                .subagent_deltas
                .iter()
                .flat_map(|delta| delta.timestamps.iter().cloned()),
        )
        .filter(|ts| timestamp_in_window(ts, window))
        .min()
        .or_else(|| Some(window.since.clone()));
    session.timestamp_end = session
        .turns
        .iter()
        .flat_map(|turn| turn.timestamps.iter().cloned())
        .chain(
            session
                .subagent_deltas
                .iter()
                .flat_map(|delta| delta.timestamps.iter().cloned()),
        )
        .filter(|ts| timestamp_in_window(ts, window))
        .max()
        .or_else(|| Some(window.before.clone()));
    session.duration_seconds = compute_duration(
        session.timestamp_start.as_deref(),
        session.timestamp_end.as_deref(),
    );
    session.total_input_tokens = session.turns.iter().map(|turn| turn.input_tokens).sum();
    session.total_output_tokens = session.turns.iter().map(|turn| turn.output_tokens).sum();
    session.cache_read_tokens = session
        .turns
        .iter()
        .map(|turn| turn.cache_read_tokens)
        .sum();
    session.cache_creation_tokens = session
        .turns
        .iter()
        .map(|turn| turn.cache_creation_tokens)
        .sum();

    let meta = ActivityMeta {
        slice_since: window.since.clone(),
        slice_before: window.before.clone(),
        session_started_at: source_started_at,
        session_latest_event_at: source_latest_event_at.clone(),
        carried_in,
        continues_after,
        source_state: if continues_after {
            "continues_after_window".to_string()
        } else {
            "complete".to_string()
        },
        warnings: warnings.clone(),
    };
    let options = RenderOptions::activity_slice(meta);

    ActivityRender {
        markdown: session_to_markdown_with_options(&session, &options),
        has_activity,
        carried_in,
        continues_after,
        session_latest_event_at: source_latest_event_at,
        warnings,
    }
}

fn turn_overlaps_window(turn: &Turn, window: &TimeWindow) -> bool {
    turn.timestamps
        .iter()
        .any(|ts| timestamp_in_window(ts, window))
        || turn
            .timestamp_start
            .as_deref()
            .is_some_and(|ts| timestamp_in_window(ts, window))
        || turn
            .timestamp_end
            .as_deref()
            .is_some_and(|ts| timestamp_in_window(ts, window))
}

fn timestamp_in_window(ts: &str, window: &TimeWindow) -> bool {
    !timestamp_before(ts, &window.since) && timestamp_before(ts, &window.before)
}

fn timestamp_before(left: &str, right: &str) -> bool {
    match (parse_ts(Some(left)), parse_ts(Some(right))) {
        (Some(left), Some(right)) => left < right,
        _ => left < right,
    }
}

// ---------------------------------------------------------------------------
// Subagent delta extraction
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Markdown rendering
// ---------------------------------------------------------------------------

/// Convert a SessionData to a markdown string.
fn session_to_markdown(session: &SessionData) -> String {
    session_to_markdown_with_options(session, &RenderOptions::transcript())
}

fn session_to_markdown_with_options(session: &SessionData, options: &RenderOptions) -> String {
    let mut parts = Vec::new();

    // Frontmatter.
    if options.include_frontmatter {
        parts.push(render_frontmatter(session, options));
        parts.push(String::new());
    }

    // Title.
    let summary = session
        .summary
        .clone()
        .or_else(|| get_first_user_prompt(&session.turns))
        .unwrap_or_else(|| "Untitled".to_string());
    let summary = strip_xml_tags(summary.trim()).trim().to_string();
    let title = if summary.len() > 80 {
        let truncated: String = summary.chars().take(77).collect();
        format!("{truncated}...")
    } else {
        summary
    };
    parts.push(heading(options, 1, &format!("Session: {title}")));
    parts.push(String::new());

    // Executive Summary.
    let exec = render_executive_summary(&session.turns, &session.subagent_deltas, options);
    if !exec.is_empty() {
        parts.push(exec);
    }

    // Conversation.
    parts.push(render_conversation(
        &session.turns,
        &session.subagent_deltas,
        session.engine,
        options,
    ));

    // Open Threads.
    let threads = render_open_threads(&session.turns, options);
    if !threads.is_empty() {
        parts.push(threads);
    }

    // Subagent Activity.
    let subagent_section =
        render_subagent_activity(&session.subagent_deltas, &session.turns, options);
    if !subagent_section.is_empty() {
        parts.push(subagent_section);
    }

    parts.join("\n")
}

fn heading(options: &RenderOptions, level: usize, title: &str) -> String {
    format!("{} {title}", "#".repeat(level + options.heading_offset))
}

/// Render YAML frontmatter.
fn render_frontmatter(session: &SessionData, options: &RenderOptions) -> String {
    let sid = crate::util::session_artifact_id(&session.engine.to_string(), &session.session_id);
    let ts_start = parse_ts(session.timestamp_start.as_deref());
    let ts_end = parse_ts(session.timestamp_end.as_deref());

    let date_str = ts_start
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let start_str = ts_start
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let end_str = ts_end
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let duration_str = fmt_duration(session.duration_seconds);
    let model_str = session
        .models_used
        .first()
        .cloned()
        .unwrap_or_else(|| "unknown".to_string());

    let mut frontmatter = format!(
        "---\nsession_id: {sid}\ndate: {date_str}\nstart: {start_str}\nend: {end_str}\nduration: {duration_str}\nmodel: {model_str}\nturns: {}\ntotal_input_tokens: {}\ntotal_output_tokens: {}\ncache_read_tokens: {}\ncache_creation_tokens: {}\nrender_version: {}\n---",
        session.turns.len(),
        session.total_input_tokens,
        session.total_output_tokens,
        session.cache_read_tokens,
        session.cache_creation_tokens,
        RENDER_VERSION
    );

    if options.kind != RenderKind::Transcript {
        if let Some(activity) = &options.activity {
            let warnings = if activity.warnings.is_empty() {
                "[]".to_string()
            } else {
                format!(
                    "[{}]",
                    activity
                        .warnings
                        .iter()
                        .map(|w| format!("\"{}\"", w.replace('"', "\\\"")))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            frontmatter = frontmatter.trim_end_matches("---").trim_end().to_string();
            frontmatter.push_str(&format!(
                "\nrender_kind: activity_slice\nslice_since: {}\nslice_before: {}\nwindow_semantics: \"[since,before)\"\nsession_started_at: {}\nsession_latest_event_at: {}\ncarried_in: {}\ncontinues_after: {}\nsource_state: {}\nwarnings: {}\n---",
                activity.slice_since,
                activity.slice_before,
                activity.session_started_at.as_deref().unwrap_or("unknown"),
                activity.session_latest_event_at.as_deref().unwrap_or("unknown"),
                activity.carried_in,
                activity.continues_after,
                activity.source_state,
                warnings
            ));
        }
    }

    frontmatter
}

/// Extract agentId from tool result content string.
fn extract_agent_id_from_result(content: &str) -> Option<String> {
    if !content.contains("agentId:") {
        return None;
    }
    let re = Regex::new(r"agentId: (\w+)").ok()?;
    re.captures(content).map(|c| c[1].to_string())
}

/// Look up a subagent delta for a given task tool_id.
fn lookup_delta_for_task<'a>(
    tool_id: &str,
    all_tool_results: &HashMap<String, String>,
    deltas_by_agent_id: &'a HashMap<String, &'a SubagentDelta>,
) -> Option<&'a SubagentDelta> {
    let content = all_tool_results.get(tool_id)?;
    let agent_id = extract_agent_id_from_result(content)?;
    deltas_by_agent_id.get(&agent_id).copied()
}

/// Flush accumulated tool-only annotations into output lines.
#[allow(clippy::too_many_arguments)]
fn flush_pending_tools(
    lines: &mut Vec<String>,
    pending_tools: &mut Vec<ToolAnnotation>,
    pending_time: &mut Option<String>,
    all_tool_results: &HashMap<String, String>,
    deltas_by_agent_id: &HashMap<String, &SubagentDelta>,
    engine_label: &str,
    include_tool_results: bool,
    options: &RenderOptions,
) {
    if pending_tools.is_empty() {
        return;
    }
    let time = pending_time.as_deref().unwrap_or("??:??");
    lines.push(heading(options, 3, &format!("[{time}] {engine_label}")));
    for ann in pending_tools.drain(..) {
        match ann {
            ToolAnnotation::Simple { text, tool_id } => {
                lines.push(text);
                render_generic_tool_result(lines, &tool_id, all_tool_results, include_tool_results);
            }
            ToolAnnotation::Task(task) => {
                let result = all_tool_results.get(&task.tool_id).map(String::as_str);
                let delta =
                    lookup_delta_for_task(&task.tool_id, all_tool_results, deltas_by_agent_id);
                lines.push(fmt_task_block(&task, result, delta));
            }
        }
    }
    lines.push(String::new());
    *pending_time = None;
}

/// Render tool annotations inline.
fn render_tool_annotations_inline(
    lines: &mut Vec<String>,
    annotations: &[ToolAnnotation],
    all_tool_results: &HashMap<String, String>,
    deltas_by_agent_id: &HashMap<String, &SubagentDelta>,
    include_tool_results: bool,
) {
    for ann in annotations {
        match ann {
            ToolAnnotation::Simple { text, tool_id } => {
                lines.push(text.clone());
                render_generic_tool_result(lines, tool_id, all_tool_results, include_tool_results);
            }
            ToolAnnotation::Task(task) => {
                let result = all_tool_results.get(&task.tool_id).map(String::as_str);
                let delta =
                    lookup_delta_for_task(&task.tool_id, all_tool_results, deltas_by_agent_id);
                lines.push(fmt_task_block(task, result, delta));
            }
        }
    }
    lines.push(String::new());
}

fn render_generic_tool_result(
    lines: &mut Vec<String>,
    tool_id: &str,
    all_tool_results: &HashMap<String, String>,
    include_tool_results: bool,
) {
    if !include_tool_results {
        return;
    }
    let Some(content) = all_tool_results.get(tool_id).map(|raw| raw.trim()) else {
        return;
    };
    if content.is_empty() {
        return;
    }
    lines.push("   Result:".to_string());
    lines.push(format!(
        "   {}",
        truncate_tool_result(content).replace('\n', "\n   ")
    ));
}

fn truncate_tool_result(text: &str) -> String {
    if text.len() <= TOOL_RESULT_LIMIT {
        return text.to_string();
    }
    let preview: String = text.chars().take(TOOL_RESULT_PREVIEW).collect();
    format!(
        "{}\n\n[... tool result truncated from {} chars]",
        preview,
        text.len()
    )
}

/// Render the conversation section.
fn render_conversation(
    turns: &[Turn],
    subagent_deltas: &[SubagentDelta],
    engine: Engine,
    options: &RenderOptions,
) -> String {
    let engine_label = engine_label(engine);
    let mut lines = vec![heading(options, 2, "Conversation"), String::new()];

    // Build index of tool_results across all turns for Task matching.
    let mut all_tool_results: HashMap<String, String> = HashMap::new();
    for turn in turns {
        let results = extract_tool_results(&turn.user_content);
        all_tool_results.extend(results);
    }

    // Build index of subagent deltas by agentId.
    let mut deltas_by_agent_id: HashMap<String, &SubagentDelta> = HashMap::new();
    for delta in subagent_deltas {
        deltas_by_agent_id.insert(delta.agent_id.clone(), delta);
    }

    // Accumulator for merging tool-only assistant turns.
    let mut pending_tools: Vec<ToolAnnotation> = Vec::new();
    let mut pending_time: Option<String> = None;
    let include_tool_results = matches!(engine, Engine::Hermes | Engine::Agy | Engine::Grok);

    for turn in turns {
        let ts = turn.timestamp_start.as_deref();
        let time_str = fmt_time(ts);

        // User message.
        let user_text = extract_text_from_blocks(&turn.user_content);
        if !user_text.is_empty() {
            flush_pending_tools(
                &mut lines,
                &mut pending_tools,
                &mut pending_time,
                &all_tool_results,
                &deltas_by_agent_id,
                engine_label,
                include_tool_results,
                options,
            );
            let filtered = filter_skill_injection(&user_text);
            lines.push(heading(options, 3, &format!("[{time_str}] User")));
            lines.push(truncate_human(&filtered));
            lines.push(String::new());
        }

        // Claude response.
        let claude_text = extract_text_from_blocks(&turn.assistant_content);
        let tool_annotations = extract_tool_annotations(&turn.assistant_content);

        if !claude_text.is_empty() || !tool_annotations.is_empty() {
            let ts_end = turn.timestamp_end.as_deref().or(ts);
            let time_str_end = fmt_time(ts_end);

            if !claude_text.is_empty() {
                // Has text -- flush pending and render normally.
                flush_pending_tools(
                    &mut lines,
                    &mut pending_tools,
                    &mut pending_time,
                    &all_tool_results,
                    &deltas_by_agent_id,
                    engine_label,
                    include_tool_results,
                    options,
                );
                lines.push(heading(
                    options,
                    3,
                    &format!("[{time_str_end}] {engine_label}"),
                ));
                lines.push(truncate_claude(&claude_text));
                lines.push(String::new());

                if !tool_annotations.is_empty() {
                    render_tool_annotations_inline(
                        &mut lines,
                        &tool_annotations,
                        &all_tool_results,
                        &deltas_by_agent_id,
                        include_tool_results,
                    );
                }
            } else if !tool_annotations.is_empty() {
                // Tool-only turn -- accumulate for merging.
                if pending_tools.is_empty() {
                    pending_time = Some(time_str_end);
                }
                pending_tools.extend(tool_annotations);
            }
        }
    }

    // Flush remaining.
    flush_pending_tools(
        &mut lines,
        &mut pending_tools,
        &mut pending_time,
        &all_tool_results,
        &deltas_by_agent_id,
        engine_label,
        include_tool_results,
        options,
    );

    lines.join("\n")
}

/// Render the Executive Summary section.
fn render_executive_summary(
    turns: &[Turn],
    subagent_deltas: &[SubagentDelta],
    options: &RenderOptions,
) -> String {
    let mut lines = vec![heading(options, 2, "Executive Summary"), String::new()];

    // Files Touched (Main Session).
    let (reads, writes) = collect_files(turns);
    if !reads.is_empty() || !writes.is_empty() {
        lines.push(heading(options, 3, "Files Touched (Main Session)"));
        lines.push(String::new());

        if !reads.is_empty() {
            lines.push(format!("**Read ({}):**", reads.len()));
            for path in reads.iter().take(20) {
                lines.push(format!("- `{path}`"));
            }
            if reads.len() > 20 {
                lines.push(format!("- ... and {} more", reads.len() - 20));
            }
            lines.push(String::new());
        }

        if !writes.is_empty() {
            lines.push(format!("**Written ({}):**", writes.len()));
            for (path, action) in writes.iter().take(20) {
                lines.push(format!("- `{path}` ({action})"));
            }
            if writes.len() > 20 {
                lines.push(format!("- ... and {} more", writes.len() - 20));
            }
            lines.push(String::new());
        }
    }

    // Files Touched by Subagents.
    let mut subagent_reads: Vec<(&str, &str)> = Vec::new();
    let mut subagent_writes: Vec<(&str, &str)> = Vec::new();
    for agent in subagent_deltas {
        let short_id: &str = if agent.agent_id.len() > 7 {
            &agent.agent_id[..7]
        } else {
            &agent.agent_id
        };
        for path in &agent.files_read {
            subagent_reads.push((path.as_str(), short_id));
        }
        for (path, _) in &agent.files_written {
            subagent_writes.push((path.as_str(), short_id));
        }
    }

    if !subagent_reads.is_empty() || !subagent_writes.is_empty() {
        lines.push(heading(options, 3, "Files Touched by Subagents"));
        lines.push(String::new());

        if !subagent_writes.is_empty() {
            lines.push(format!("**Written ({}):**", subagent_writes.len()));
            for (path, agent_id) in subagent_writes.iter().take(20) {
                lines.push(format!("- `{path}` (by {agent_id})"));
            }
            if subagent_writes.len() > 20 {
                lines.push(format!("- ... and {} more", subagent_writes.len() - 20));
            }
            lines.push(String::new());
        }

        if !subagent_reads.is_empty() {
            lines.push(format!("**Read ({}):**", subagent_reads.len()));
            for (path, agent_id) in subagent_reads.iter().take(20) {
                lines.push(format!("- `{path}` (by {agent_id})"));
            }
            if subagent_reads.len() > 20 {
                lines.push(format!("- ... and {} more", subagent_reads.len() - 20));
            }
            lines.push(String::new());
        }
    }

    // Commands Executed.
    let commands = collect_commands(turns);
    if !commands.is_empty() {
        lines.push(heading(options, 3, "Commands Executed"));
        lines.push(String::new());
        for cmd in commands.iter().take(15) {
            let display = if cmd.len() > 120 {
                let truncated: String = cmd.chars().take(117).collect();
                format!("{truncated}...")
            } else {
                cmd.clone()
            };
            lines.push(format!("- `{display}`"));
        }
        if commands.len() > 15 {
            lines.push(format!("- ... and {} more", commands.len() - 15));
        }
        lines.push(String::new());
    }

    // Subagents table.
    if !subagent_deltas.is_empty() {
        let agent_model_map = build_agent_model_map(turns);

        lines.push(heading(
            options,
            3,
            &format!("Subagents ({})", subagent_deltas.len()),
        ));
        lines.push(String::new());
        lines.push(
            "| Agent | Task | Model | Duration | Tokens | Files Written | Commands |".to_string(),
        );
        lines.push(
            "|-------|------|-------|----------|--------|---------------|----------|".to_string(),
        );

        for agent in subagent_deltas.iter() {
            let short_id: &str = if agent.agent_id.len() > 8 {
                &agent.agent_id[..8]
            } else {
                &agent.agent_id
            };

            let prompt_raw = agent.prompt.replace('\n', " ");
            let prompt_short = if prompt_raw.len() > 40 {
                let truncated: String = prompt_raw.chars().take(40).collect();
                format!("{truncated}...")
            } else {
                prompt_raw
            };
            let prompt_escaped = prompt_short.replace('|', "/");

            let model = agent_model_map
                .get(&agent.agent_id)
                .map(|m| fmt_model(m))
                .unwrap_or_else(|| "-".to_string());

            let duration_str = match agent.total_duration_ms {
                Some(ms) => {
                    let secs = ms / 1000;
                    let mins = secs / 60;
                    let rem = secs % 60;
                    if mins > 0 {
                        format!("{mins}m {rem}s")
                    } else {
                        format!("{secs}s")
                    }
                }
                None => "-".to_string(),
            };

            let tokens_str = match agent.total_tokens {
                Some(t) if t >= 1000 => format!("{}k", t / 1000),
                Some(t) => t.to_string(),
                None => "-".to_string(),
            };

            let files_str = if agent.files_written.is_empty() {
                "-".to_string()
            } else {
                agent.files_written.len().to_string()
            };

            let commands_str = if agent.commands.is_empty() {
                "-".to_string()
            } else {
                agent.commands.len().to_string()
            };

            lines.push(format!(
                "| {short_id} | {prompt_escaped} | {model} | {duration_str} | {tokens_str} | {files_str} | {commands_str} |"
            ));
        }
        lines.push(String::new());
    }

    lines.push("---".to_string());
    lines.push(String::new());

    lines.join("\n")
}

/// Render the Open Threads section.
fn render_open_threads(turns: &[Turn], options: &RenderOptions) -> String {
    let threads = extract_open_threads(turns);
    if threads.is_empty() {
        return String::new();
    }

    let mut lines = vec![
        "---".to_string(),
        String::new(),
        heading(options, 2, "Open Threads"),
    ];
    for thread in &threads {
        lines.push(format!("- {thread}"));
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Render detailed Subagent Activity section at end of document.
fn render_subagent_activity(
    subagent_deltas: &[SubagentDelta],
    _turns: &[Turn],
    options: &RenderOptions,
) -> String {
    if subagent_deltas.is_empty() {
        return String::new();
    }

    let mut lines = vec![
        "---".to_string(),
        String::new(),
        heading(options, 2, "Subagent Activity"),
        String::new(),
    ];

    for agent in subagent_deltas {
        let short_id: &str = if agent.agent_id.len() > 7 {
            &agent.agent_id[..7]
        } else {
            &agent.agent_id
        };

        let prompt_raw = agent.prompt.replace('\n', " ");
        let prompt_short = if prompt_raw.len() > 60 {
            let truncated: String = prompt_raw.chars().take(60).collect();
            format!("{truncated}...")
        } else {
            prompt_raw
        };

        lines.push(heading(
            options,
            3,
            &format!("Agent {short_id} ({prompt_short})"),
        ));

        // Duration and tokens.
        let mut stats_parts = Vec::new();
        if let Some(ms) = agent.total_duration_ms {
            let secs = ms / 1000;
            let mins = secs / 60;
            let rem = secs % 60;
            if mins > 0 {
                stats_parts.push(format!("**Duration:** {mins}m {rem}s"));
            } else {
                stats_parts.push(format!("**Duration:** {secs}s"));
            }
        }
        if let Some(tokens) = agent.total_tokens {
            stats_parts.push(format!("**Tokens:** {}", format_with_commas(tokens)));
        }
        if !stats_parts.is_empty() {
            lines.push(format!("- {}", stats_parts.join(" | ")));
        }

        // Files written.
        if !agent.files_written.is_empty() {
            let filenames: Vec<String> = agent
                .files_written
                .iter()
                .map(|(path, _)| format!("`{path}`"))
                .collect();
            lines.push(format!("- **Files written:** {}", filenames.join(", ")));
        } else {
            lines.push("- **Files written:** (none)".to_string());
        }

        // Files read.
        if !agent.files_read.is_empty() {
            let filenames: Vec<String> = agent
                .files_read
                .iter()
                .take(5)
                .map(|p| format!("`{p}`"))
                .collect();
            let suffix = if agent.files_read.len() > 5 {
                format!(" (+{} more)", agent.files_read.len() - 5)
            } else {
                String::new()
            };
            lines.push(format!(
                "- **Files read:** {}{}",
                filenames.join(", "),
                suffix
            ));
        } else {
            lines.push("- **Files read:** (none)".to_string());
        }

        // Commands.
        if !agent.commands.is_empty() {
            let cmd = &agent.commands[0];
            let cmd_short = if cmd.len() > 60 {
                let truncated: String = cmd.chars().take(57).collect();
                format!("{truncated}...")
            } else {
                cmd.clone()
            };
            let suffix = if agent.commands.len() > 1 {
                format!(" (+{} more)", agent.commands.len() - 1)
            } else {
                String::new()
            };
            lines.push(format!("- **Commands:** `{cmd_short}`{suffix}"));
        } else {
            lines.push("- **Commands:** (none)".to_string());
        }

        // Tool call breakdown.
        if !agent.tool_counts.is_empty() {
            let mut sorted: Vec<(&String, &usize)> = agent.tool_counts.iter().collect();
            sorted.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            let parts: Vec<String> = sorted
                .iter()
                .map(|(name, count)| format!("{count} {name}"))
                .collect();
            lines.push(format!("- **Tool calls:** {}", parts.join(", ")));
        }

        lines.push(String::new());
    }

    lines.join("\n")
}

/// Extract first user prompt text for fallback title.
fn get_first_user_prompt(turns: &[Turn]) -> Option<String> {
    for turn in turns {
        let text = extract_text_from_blocks(&turn.user_content);
        if !text.is_empty() {
            // Strip XML before truncation so tags cannot leak into the title.
            let clean = strip_xml_tags(&text).trim().replace('\n', " ");
            let truncated: String = if clean.len() > 50 {
                let prefix: String = clean.chars().take(47).collect();
                format!("{prefix}...")
            } else {
                clean
            };
            return Some(truncated);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_human_short() {
        let text = "Hello world";
        assert_eq!(truncate_human(text), "Hello world");
    }

    #[test]
    fn test_truncate_human_long() {
        let text = "a".repeat(200_000);
        let result = truncate_human(&text);
        assert!(result.contains("[... truncated from 200000 chars]"));
        assert!(result.len() < 10_000);
    }

    #[test]
    fn test_truncate_claude_short() {
        let text = "Response text";
        assert_eq!(truncate_claude(text), "Response text");
    }

    #[test]
    fn test_truncate_claude_long() {
        let text = "b".repeat(200_000);
        let result = truncate_claude(&text);
        assert!(result.contains("[... continued, 200000 chars total]"));
    }

    #[test]
    fn test_filter_skill_injection() {
        let text = "Base directory for this skill: /path/to/skill\nMore content here";
        let result = filter_skill_injection(text);
        assert_eq!(result, "[Skill loaded: `/path/to/skill`]");
    }

    #[test]
    fn test_filter_skill_injection_normal_text() {
        let text = "Just a normal message";
        assert_eq!(filter_skill_injection(text), "Just a normal message");
    }

    #[test]
    fn test_fmt_time_valid() {
        let result = fmt_time(Some("2026-03-07T10:30:00Z"));
        assert_eq!(result, "14:30"); // UTC+4
    }

    #[test]
    fn test_fmt_time_invalid() {
        assert_eq!(fmt_time(None), "??:??");
        assert_eq!(fmt_time(Some("garbage")), "??:??");
    }

    #[test]
    fn test_fmt_duration() {
        assert_eq!(fmt_duration(Some(3700.0)), "1h 1m");
        assert_eq!(fmt_duration(Some(300.0)), "5m");
        assert_eq!(fmt_duration(None), "unknown");
    }

    #[test]
    fn test_fmt_model() {
        assert_eq!(fmt_model("claude-opus-4-20250514"), "Opus");
        assert_eq!(fmt_model("claude-sonnet-4-20250514"), "Sonnet");
        assert_eq!(fmt_model("claude-3-haiku-20240307"), "Haiku");
        assert_eq!(fmt_model("gpt-4o"), "gpt");
        assert_eq!(fmt_model(""), "unknown");
    }

    #[test]
    fn test_render_frontmatter() {
        let session = SessionData {
            session_id: "abcdef1234567890".to_string(),
            summary: None,
            engine: Engine::Claude,
            turns: vec![],
            timestamp_start: Some("2026-03-07T10:00:00Z".to_string()),
            timestamp_end: Some("2026-03-07T11:30:00Z".to_string()),
            duration_seconds: Some(5400.0),
            models_used: vec!["claude-opus-4-20250514".to_string()],
            total_input_tokens: 123,
            total_output_tokens: 456,
            cache_read_tokens: 78,
            cache_creation_tokens: 90,
            subagent_deltas: vec![],
        };
        let fm = render_frontmatter(&session, &RenderOptions::transcript());
        assert!(fm.contains("session_id: abcdef12"));
        assert!(fm.contains("date: 2026-03-07"));
        assert!(fm.contains("start: 14:00")); // UTC+4
        assert!(fm.contains("end: 15:30"));
        assert!(fm.contains("duration: 1h 30m"));
        assert!(fm.contains("model: claude-opus-4-20250514"));
        assert!(fm.contains("turns: 0"));
        assert!(fm.contains("total_input_tokens: 123"));
        assert!(fm.contains("total_output_tokens: 456"));
        assert!(fm.contains("cache_read_tokens: 78"));
        assert!(fm.contains("cache_creation_tokens: 90"));
    }

    #[test]
    fn test_strip_xml_tags() {
        let text = "<environment_context>Hello <b>world</b></environment_context>";
        assert_eq!(strip_xml_tags(text), "Hello world");
    }

    #[test]
    fn test_get_first_user_prompt_strips_xml_before_truncation() {
        let turns = vec![Turn {
            turn_number: 1,
            user_content: vec![ContentBlock::Text {
                text: "<environment_context>Caveat: The messages below include <b>XML</b> tags and more context than fits in the title.</environment_context>"
                    .to_string(),
            }],
            assistant_content: vec![],
            timestamp_start: None,
            timestamp_end: None,
            model: None,
            timestamps: vec![],
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }];

        assert_eq!(
            get_first_user_prompt(&turns),
            Some("Caveat: The messages below include XML tags and...".to_string())
        );
    }

    #[test]
    fn test_tool_annotation_read() {
        let input = serde_json::json!({"file_path": "/src/main.rs"});
        let ann = fmt_tool_annotation("Read", &input, "id1");
        match ann {
            Some(ToolAnnotation::Simple { text, tool_id }) => {
                assert_eq!(text, "-> Read: `/src/main.rs`");
                assert_eq!(tool_id, "id1");
            }
            _ => panic!("expected Simple annotation"),
        }
    }

    #[test]
    fn test_tool_annotation_bash_truncate() {
        let long_cmd = "a".repeat(100);
        let input = serde_json::json!({"command": long_cmd});
        let ann = fmt_tool_annotation("Bash", &input, "id2");
        match ann {
            Some(ToolAnnotation::Simple { text, .. }) => {
                assert!(text.contains("..."));
                assert!(text.len() < 80);
            }
            _ => panic!("expected Simple annotation"),
        }
    }

    /// Regression: byte-index slicing panicked when a multi-byte UTF-8 codepoint
    /// (e.g. U+2019 curly apostrophe, 3 bytes) straddled the truncation boundary.
    /// The codepoint-safe `chars().take(N)` replacement must not panic.
    #[test]
    fn test_tool_annotation_bash_truncate_utf8_at_boundary() {
        // Craft a command where the curly apostrophe lands across the 57-char
        // byte cutoff. Each "x" is 1 byte; U+2019 is 3 bytes in UTF-8.
        let prefix = "x".repeat(56); // 56 bytes before the multi-byte char
        let cmd = format!("{prefix}\u{2019}tail padding to exceed 60 char threshold");
        assert!(cmd.chars().count() > 60);
        let input = serde_json::json!({"command": cmd});
        // Must not panic.
        let ann = fmt_tool_annotation("Bash", &input, "idu8");
        match ann {
            Some(ToolAnnotation::Simple { text, .. }) => assert!(text.contains("...")),
            _ => panic!("expected Simple annotation"),
        }
    }

    #[test]
    fn test_interruption_detection() {
        use crate::parser::event::{ContentBlock as PB, EventKind as EK, SessionEvent as SE};
        // An interruption user message should be skipped during conversion.
        let events = vec![SE {
            timestamp: Some("2026-03-07T10:00:00Z".to_string()),
            kind: EK::UserMessage {
                content: vec![PB::Text("[Request interrupted by user]".to_string())],
            },
        }];
        let session = events_to_session_data(&events, Path::new("test.jsonl"), Engine::Claude);
        assert!(
            session.turns.is_empty(),
            "interruption turn should be skipped"
        );

        // A normal user message should produce a turn.
        let events2 = vec![SE {
            timestamp: Some("2026-03-07T10:00:00Z".to_string()),
            kind: EK::UserMessage {
                content: vec![PB::Text("Hello".to_string())],
            },
        }];
        let session2 = events_to_session_data(&events2, Path::new("test.jsonl"), Engine::Claude);
        assert_eq!(
            session2.turns.len(),
            1,
            "normal message should produce a turn"
        );
    }

    #[test]
    fn test_extract_open_threads() {
        let turn = Turn {
            turn_number: 1,
            user_content: vec![],
            assistant_content: vec![ContentBlock::Text {
                text: "- TODO: fix the build\n- FIXME: handle edge case".to_string(),
            }],
            timestamp_start: None,
            timestamp_end: None,
            model: None,
            timestamps: vec![],
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };
        let threads = extract_open_threads(&[turn]);
        assert_eq!(threads.len(), 2);
        assert!(threads[0].contains("fix the build"));
    }

    #[test]
    fn test_subagent_stats_merged_from_tool_result_payload() {
        use crate::parser::event::{ContentBlock as PB, EventKind as EK, SessionEvent as SE};

        let events = vec![
            SE {
                timestamp: Some("2026-03-07T10:00:00Z".to_string()),
                kind: EK::SubagentProgress {
                    agent_id: "agent123".to_string(),
                    prompt: "Investigate parser output".to_string(),
                    message: None,
                    timestamp: Some("2026-03-07T10:00:00Z".to_string()),
                    total_tokens: None,
                    total_duration_ms: None,
                    total_tool_use_count: None,
                },
            },
            SE {
                timestamp: Some("2026-03-07T10:01:00Z".to_string()),
                kind: EK::UserMessage {
                    content: vec![
                        PB::Text("tool result incoming".to_string()),
                        PB::ToolResult {
                            tool_use_id: "task_1".to_string(),
                            content: r#"{"agentId":"agent123","totalTokens":1200,"totalDurationMs":3000,"totalToolUseCount":4}"#.to_string(),
                        },
                    ],
                },
            },
        ];

        let session = events_to_session_data(&events, Path::new("test.jsonl"), Engine::Claude);
        assert_eq!(session.subagent_deltas.len(), 1);
        let delta = &session.subagent_deltas[0];
        assert_eq!(delta.agent_id, "agent123");
        assert_eq!(delta.total_tokens, Some(1200));
        assert_eq!(delta.total_duration_ms, Some(3000));
        assert_eq!(delta.total_tool_use_count, Some(4));
    }

    #[test]
    fn test_subagent_table_model_lookup_uses_agent_id_not_position() {
        let turns = vec![Turn {
            turn_number: 1,
            user_content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "tool_a".to_string(),
                    content: "agentId: agenta\nresult".to_string(),
                },
                ContentBlock::ToolResult {
                    tool_use_id: "tool_b".to_string(),
                    content: "agentId: agentb\nresult".to_string(),
                },
            ],
            assistant_content: vec![
                ContentBlock::ToolUse {
                    name: "Agent".to_string(),
                    input: serde_json::json!({
                        "description": "Investigate A",
                        "prompt": "Prompt A",
                        "model": "claude-opus-4-20250514",
                    }),
                    id: "tool_a".to_string(),
                },
                ContentBlock::ToolUse {
                    name: "Agent".to_string(),
                    input: serde_json::json!({
                        "description": "Investigate B",
                        "prompt": "Prompt B",
                        "model": "claude-sonnet-4-20250514",
                    }),
                    id: "tool_b".to_string(),
                },
            ],
            timestamp_start: None,
            timestamp_end: None,
            model: None,
            timestamps: vec![],
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }];

        let subagent_deltas = vec![
            SubagentDelta {
                agent_id: "agentb".to_string(),
                prompt: "Prompt B".to_string(),
                files_read: vec![],
                files_written: vec![],
                commands: vec![],
                tool_counts: HashMap::new(),
                timestamps: vec![],
                total_tokens: Some(20),
                total_duration_ms: Some(2000),
                total_tool_use_count: Some(2),
            },
            SubagentDelta {
                agent_id: "agenta".to_string(),
                prompt: "Prompt A".to_string(),
                files_read: vec![],
                files_written: vec![],
                commands: vec![],
                tool_counts: HashMap::new(),
                timestamps: vec![],
                total_tokens: Some(10),
                total_duration_ms: Some(1000),
                total_tool_use_count: Some(1),
            },
        ];

        let summary =
            render_executive_summary(&turns, &subagent_deltas, &RenderOptions::transcript());
        assert!(
            summary.contains("| agentb | Prompt B | Sonnet | 2s | 20 | - | - |"),
            "agent-b should keep its own model even when deltas are reordered"
        );
        assert!(
            summary.contains("| agenta | Prompt A | Opus | 1s | 10 | - | - |"),
            "agent-a should keep its own model even when deltas are reordered"
        );
    }

    #[test]
    fn test_hermes_conversation_renders_generic_tool_result() {
        let turns = vec![Turn {
            turn_number: 1,
            user_content: vec![
                ContentBlock::Text {
                    text: "Run the synthetic command.".to_string(),
                },
                ContentBlock::ToolResult {
                    tool_use_id: "tool_1".to_string(),
                    content: "synthetic hermes tool output".to_string(),
                },
            ],
            assistant_content: vec![ContentBlock::ToolUse {
                name: "Bash".to_string(),
                input: serde_json::json!({"command": "printf synthetic"}),
                id: "tool_1".to_string(),
            }],
            timestamp_start: Some("2026-05-04T10:00:00Z".to_string()),
            timestamp_end: Some("2026-05-04T10:00:01Z".to_string()),
            model: None,
            timestamps: vec![
                "2026-05-04T10:00:00Z".to_string(),
                "2026-05-04T10:00:01Z".to_string(),
            ],
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }];

        let rendered =
            render_conversation(&turns, &[], Engine::Hermes, &RenderOptions::transcript());
        assert!(rendered.contains("-> Bash: `printf synthetic`"));
        assert!(rendered.contains("Result:"));
        assert!(rendered.contains("synthetic hermes tool output"));
    }

    #[test]
    fn test_claude_conversation_keeps_generic_tool_result_compact() {
        let turns = vec![Turn {
            turn_number: 1,
            user_content: vec![ContentBlock::ToolResult {
                tool_use_id: "tool_1".to_string(),
                content: "synthetic claude tool output".to_string(),
            }],
            assistant_content: vec![ContentBlock::ToolUse {
                name: "Bash".to_string(),
                input: serde_json::json!({"command": "printf synthetic"}),
                id: "tool_1".to_string(),
            }],
            timestamp_start: Some("2026-05-04T10:00:00Z".to_string()),
            timestamp_end: Some("2026-05-04T10:00:01Z".to_string()),
            model: None,
            timestamps: vec![
                "2026-05-04T10:00:00Z".to_string(),
                "2026-05-04T10:00:01Z".to_string(),
            ],
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }];

        let rendered =
            render_conversation(&turns, &[], Engine::Claude, &RenderOptions::transcript());
        assert!(rendered.contains("-> Bash: `printf synthetic`"));
        assert!(!rendered.contains("synthetic claude tool output"));
    }

    #[test]
    fn activity_slice_uses_half_open_turn_boundaries() {
        let session = SessionData {
            session_id: "activitytest".to_string(),
            summary: None,
            engine: Engine::Codex,
            turns: vec![
                test_turn("2026-05-25T00:00:00Z", "included at since"),
                test_turn("2026-05-26T00:00:00Z", "excluded at before"),
            ],
            timestamp_start: Some("2026-05-25T00:00:00Z".to_string()),
            timestamp_end: Some("2026-05-26T00:00:00Z".to_string()),
            duration_seconds: None,
            models_used: vec!["gpt-5.5".to_string()],
            total_input_tokens: 0,
            total_output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            subagent_deltas: vec![],
        };

        let rendered = render_activity_slice(
            session,
            &TimeWindow {
                since: "2026-05-25T00:00:00Z".to_string(),
                before: "2026-05-26T00:00:00Z".to_string(),
            },
        );

        assert!(rendered.has_activity);
        assert!(rendered.markdown.contains("included at since"));
        assert!(!rendered.markdown.contains("excluded at before"));
    }

    #[test]
    fn rendered_file_summary_has_stable_membership_and_keeps_last_action() {
        // Only twenty paths are printed. Random map order previously changed
        // which files were visible and changed handoff estimates across runs.
        let mut turn = Turn::new(1, &None, vec![]);
        for n in (0..31).rev() {
            turn.assistant_content.push(ContentBlock::ToolUse {
                id: format!("id-{n}"),
                name: "Write".into(),
                input: serde_json::json!({"file_path": format!("{n:02}-{}", "x".repeat(n))}),
            });
        }
        turn.assistant_content.push(ContentBlock::ToolUse {
            id: "delete".into(),
            name: "Edit".into(),
            input: serde_json::json!({"file_path":"01-x", "change_type":"delete"}),
        });
        let (_, writes) = collect_files(&[turn]);
        assert_eq!(writes.len(), 31);
        assert!(writes.is_sorted());
        assert_eq!(writes[1], ("01-x".to_string(), "deleted".to_string()));
        assert_eq!(writes[19].0, format!("19-{}", "x".repeat(19)));
    }

    fn test_turn(ts: &str, text: &str) -> Turn {
        Turn {
            turn_number: 1,
            user_content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            assistant_content: vec![],
            timestamps: vec![ts.to_string()],
            timestamp_start: Some(ts.to_string()),
            timestamp_end: Some(ts.to_string()),
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }
    }
}
