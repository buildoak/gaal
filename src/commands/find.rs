use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde_json::json;
use serde_json::Value;

use crate::db;
use crate::error::GaalError;
use crate::parser;

/// Arguments for `gaal find-salt`.
#[derive(Debug, Clone)]
pub struct FindArgs {
    /// Salt token to search for.
    pub salt: String,
    /// Human-readable output mode.
    pub human: bool,
    /// Optional engine filter.
    pub engine: Option<String>,
    /// Include cold Codex rollouts after trying plain files.
    pub include_compressed: bool,
}

/// Find the first JSONL session file containing the provided salt token (`find-salt` command).
pub fn run(args: FindArgs) -> Result<(), GaalError> {
    let Some(home) = dirs::home_dir() else {
        return Err(GaalError::NotFound(args.salt));
    };

    let codex = crate::discovery::codex::codex_home().unwrap_or_else(|| home.join(".codex"));
    let roots = [
        (
            "claude",
            home.join(".claude").join("projects"),
            SaltRootKind::AnyJsonl,
        ),
        ("codex", codex.join("sessions"), SaltRootKind::CodexPlain),
        (
            "codex",
            codex.join("archived_sessions"),
            SaltRootKind::CodexPlain,
        ),
        (
            "agy",
            home.join(".gemini").join("antigravity-cli").join("brain"),
            SaltRootKind::AgyBrainTranscripts,
        ),
        (
            "grok",
            grok_sessions_root(&home),
            SaltRootKind::GrokVisibleSources,
        ),
        (
            "codex",
            codex.join("sessions"),
            SaltRootKind::CodexCompressed,
        ),
        (
            "codex",
            codex.join("archived_sessions"),
            SaltRootKind::CodexCompressed,
        ),
    ];

    for (engine_name, root, root_kind) in roots {
        if matches!(root_kind, SaltRootKind::CodexCompressed) && !args.include_compressed {
            continue;
        }
        if args
            .engine
            .as_deref()
            .is_some_and(|engine| engine != engine_name)
        {
            continue;
        }
        let Some(path) = find_matching_jsonl(&root, root_kind, &args.salt)? else {
            continue;
        };

        // The root is authoritative. Content-based detection can misclassify
        // Grok chat_history rows as Claude because both use user/assistant types.
        let engine = engine_name;
        let session_id = infer_session_id(&path, engine)?;
        let source_path = reported_source_path(&path, engine);
        let source_role = matched_source_role(&path, engine);

        // Try enriching from DB
        let enriched = try_enrich(&session_id, engine, &home);

        if args.human {
            print_human(
                &session_id,
                engine,
                &source_path,
                &path,
                source_role,
                &enriched,
            );
        } else {
            print_json(
                &session_id,
                engine,
                &source_path,
                &path,
                source_role,
                &enriched,
            );
        }
        return Ok(());
    }

    Err(GaalError::NotFound(args.salt))
}

#[derive(Copy, Clone)]
enum SaltRootKind {
    AnyJsonl,
    CodexPlain,
    CodexCompressed,
    AgyBrainTranscripts,
    GrokVisibleSources,
}

/// Enriched session data from the DB, if available.
struct Enrichment {
    model: Option<String>,
    cwd: Option<String>,
    session_type: String,
    last_event_at: Option<String>,
    turns: i64,
    total_input_tokens: i64,
    total_output_tokens: i64,
    transcript_path: Option<String>,
    transcript_exists: bool,
    handoff_exists: bool,
    handoff_generated_at: Option<String>,
}

fn to_db_id(raw_id: &str, engine: &str) -> String {
    match engine {
        "claude" => raw_id.chars().take(8).collect(),
        "codex" => crate::discovery::codex::truncate_codex_id(raw_id),
        "grok" => raw_id.to_string(),
        _ => raw_id.chars().take(8).collect(),
    }
}

fn try_enrich(session_id: &str, engine: &str, home: &Path) -> Option<Enrichment> {
    let conn = db::open_existing_db_strict().ok()?;
    let db_id = to_db_id(session_id, engine);
    let session = db::queries::get_session(&conn, &db_id).ok()??;
    if session.engine != engine
        || (engine == "codex"
            && session_id.len() == 36
            && crate::discovery::codex::rollout_uuid(Path::new(&session.jsonl_path))
                != Some(session_id))
    {
        return None;
    }

    // Compute transcript path (uses short DB ID, not raw filename stem)
    let (transcript_path, transcript_exists) =
        compute_transcript_path(home, engine, &session.started_at, &db_id);

    // Check for handoff (uses DB ID)
    let handoff = db::queries::get_handoff(&conn, &db_id).ok().flatten();

    Some(Enrichment {
        model: session.model,
        cwd: session.cwd,
        session_type: session.session_type,
        last_event_at: session.last_event_at,
        turns: session.total_turns,
        total_input_tokens: session.total_input_tokens,
        total_output_tokens: session.total_output_tokens,
        transcript_path,
        transcript_exists,
        handoff_exists: handoff.is_some(),
        handoff_generated_at: handoff.and_then(|h| h.generated_at),
    })
}

/// Compute expected transcript path: ~/.gaal/data/{engine}/sessions/YYYY/MM/DD/{short_id}.md
fn compute_transcript_path(
    home: &Path,
    engine: &str,
    started_at: &str,
    session_id: &str,
) -> (Option<String>, bool) {
    // Parse YYYY-MM-DD from started_at (RFC3339 or date prefix)
    if started_at.len() < 10 {
        return (None, false);
    }
    let date_part = &started_at[..10]; // "YYYY-MM-DD"
    let parts: Vec<&str> = date_part.split('-').collect();
    if parts.len() != 3 {
        return (None, false);
    }

    let artifact_id = crate::util::session_artifact_id(engine, session_id);
    let gaal_home = std::env::var("GAAL_HOME")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".gaal"));

    let path = gaal_home
        .join("data")
        .join(engine)
        .join("sessions")
        .join(parts[0])
        .join(parts[1])
        .join(parts[2])
        .join(format!("{artifact_id}.md"));

    let exists = path.exists();
    (Some(path.to_string_lossy().to_string()), exists)
}

fn print_json(
    session_id: &str,
    engine: &str,
    jsonl_path: &Path,
    matched_source_path: &Path,
    source_role: &str,
    enriched: &Option<Enrichment>,
) {
    let output = match enriched {
        Some(e) => {
            let total_tokens = e.total_input_tokens + e.total_output_tokens;
            let mut obj = json!({
                "session_id": session_id,
                "engine": engine,
                "jsonl_path": jsonl_path,
                "matched_source_path": matched_source_path,
                "source_role": source_role,
                "indexed": true,
                "model": e.model,
                "cwd": e.cwd,
                "session_type": e.session_type,
                "last_event_at": e.last_event_at,
                "turns": e.turns,
                "total_tokens": total_tokens,
                "input_tokens": e.total_input_tokens,
                "output_tokens": e.total_output_tokens,
            });
            if let Some(tp) = &e.transcript_path {
                obj["transcript_path"] = json!(tp);
                obj["transcript_exists"] = json!(e.transcript_exists);
            }
            obj["handoff"] = json!({
                "exists": e.handoff_exists,
                "generated_at": e.handoff_generated_at,
            });
            obj
        }
        None => json!({
            "session_id": session_id,
            "engine": engine,
            "jsonl_path": jsonl_path,
            "matched_source_path": matched_source_path,
            "source_role": source_role,
            "indexed": false,
        }),
    };
    println!("{output}");
}

fn print_human(
    session_id: &str,
    engine: &str,
    jsonl_path: &Path,
    matched_source_path: &Path,
    source_role: &str,
    enriched: &Option<Enrichment>,
) {
    match enriched {
        Some(e) => {
            let total_tokens = e.total_input_tokens + e.total_output_tokens;
            let model_label = e.model.as_deref().unwrap_or("unknown");
            let cwd_label = e.cwd.as_deref().unwrap_or("unknown");
            let last_label = e.last_event_at.as_deref().unwrap_or("unknown");
            let total_k = format_tokens_k(total_tokens);
            let in_k = format_tokens_k(e.total_input_tokens);
            let out_k = format_tokens_k(e.total_output_tokens);

            println!("Session: {session_id}");
            println!("Engine:  {engine} ({model_label})");
            println!("Type:    {}", e.session_type);
            println!("CWD:     {cwd_label}");
            println!(
                "Tokens:  {total_k} ({in_k} in / {out_k} out) | {} turns",
                e.turns
            );
            println!("Last:    {last_label}");
            println!("Source:  {}", jsonl_path.display());
            println!("Matched: {} ({source_role})", matched_source_path.display());

            if let Some(tp) = &e.transcript_path {
                let exists_label = if e.transcript_exists {
                    ""
                } else {
                    " (not rendered)"
                };
                println!("Transcript: {tp}{exists_label}");
            }

            let handoff_label = if e.handoff_exists {
                let gen = e.handoff_generated_at.as_deref().unwrap_or("unknown time");
                format!("yes (generated {gen})")
            } else {
                "no".to_string()
            };
            println!("Handoff: {handoff_label}");
        }
        None => {
            println!("Session: {session_id}");
            println!("Engine:  {engine}");
            println!("Source:  {}", jsonl_path.display());
            println!("Matched: {} ({source_role})", matched_source_path.display());
            println!("Status:  not indexed (run 'gaal index backfill' to index)");
        }
    }
}

fn format_tokens_k(tokens: i64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        format!("{tokens}")
    }
}

fn find_matching_jsonl(
    root: &Path,
    root_kind: SaltRootKind,
    salt: &str,
) -> Result<Option<PathBuf>, GaalError> {
    if !root.exists() {
        return Ok(None);
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };

        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();

            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() || !root_kind.allows_file(&path) {
                continue;
            }
            if file_contains_salt(&path, salt)? {
                return Ok(Some(path));
            }
        }
    }

    Ok(None)
}

fn file_contains_salt(path: &Path, salt: &str) -> Result<bool, GaalError> {
    let mut reader = crate::source::open_jsonl(path)?;
    let mut line = String::new();

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line).map_err(GaalError::from)?;
        if bytes_read == 0 {
            return Ok(false);
        }
        if let Some(thread) = crate::discovery::codex::rollout_uuid(path) {
            if !line.contains(salt) {
                continue;
            }
            let Ok(record) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if record
                .pointer("/payload/thread_id")
                .and_then(Value::as_str)
                .is_some_and(|owner| owner != thread)
            {
                continue;
            }
            if codex_salt_match(&record, salt) {
                return Ok(true);
            }
        } else if line_contains_salt_output(&line, salt) {
            return Ok(true);
        }
    }
}

fn line_contains_salt_output(line: &str, salt: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };

    claude_salt_match(&value, salt)
        || codex_salt_match(&value, salt)
        || agy_salt_match(&value, salt)
        || grok_salt_match(&value, salt)
}

fn claude_salt_match(value: &Value, salt: &str) -> bool {
    if value
        .get("toolUseResult")
        .and_then(|result| result.get("stdout"))
        .and_then(Value::as_str)
        .is_some_and(|stdout| stdout.trim() == salt)
    {
        return true;
    }

    value
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("tool_result")
                    && item
                        .get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|content| content.trim() == salt)
            })
        })
}

fn codex_salt_match(value: &Value, salt: &str) -> bool {
    let payload = match value.get("payload") {
        Some(payload) => payload,
        None => return false,
    };

    if value["type"] == "event_msg"
        && payload["type"] == "item_completed"
        && payload["item"]["type"] == "CommandExecution"
    {
        return payload["item"]["aggregated_output"]
            .as_str()
            .is_some_and(|output| output.trim() == salt);
    }
    payload.get("type").and_then(Value::as_str) == Some("exec_command_end")
        && payload
            .get("aggregated_output")
            .and_then(Value::as_str)
            .is_some_and(|output| output.trim() == salt)
}

fn agy_salt_match(value: &Value, salt: &str) -> bool {
    if !parser::is_agy_record(value) {
        return false;
    }

    let record_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !is_agy_output_type(record_type) {
        return false;
    }

    ["content", "text", "stdout", "stderr", "output", "result"]
        .iter()
        .any(|key| {
            value
                .get(*key)
                .is_some_and(|field| text_value_contains(field, salt))
        })
}

fn grok_salt_match(value: &Value, salt: &str) -> bool {
    match value
        .pointer("/params/update/sessionUpdate")
        .and_then(Value::as_str)
    {
        Some("tool_call_update") => ["rawOutput", "output"].iter().any(|field| {
            value
                .pointer(&format!("/params/update/{field}"))
                .is_some_and(|output| grok_visible_output_contains(output, salt))
        }),
        _ => {
            value.get("type").and_then(Value::as_str) == Some("tool_result")
                && value
                    .get("content")
                    .is_some_and(|content| text_value_contains(content, salt))
        }
    }
}

fn grok_visible_output_contains(output: &Value, salt: &str) -> bool {
    if output.is_string() && text_value_contains(output, salt) {
        return true;
    }

    [
        "/content",
        "/text",
        "/output_for_prompt",
        "/FileContent/content_concise",
        "/FileContent/content",
        "/EditsApplied/tool_output_for_prompt_concise",
        "/EditsApplied/tool_output_for_prompt",
        "/Content/content",
        "/Result/output",
        "/Result/message",
        "/file_matches",
        "/stdout",
        "/output",
    ]
    .iter()
    .any(|pointer| {
        output
            .pointer(pointer)
            .is_some_and(|value| text_value_contains(value, salt))
    })
}

fn is_agy_output_type(record_type: &str) -> bool {
    matches!(
        record_type,
        "RUN_COMMAND"
            | "VIEW_FILE"
            | "LIST_DIRECTORY"
            | "GREP_SEARCH"
            | "SEARCH_WEB"
            | "GENERATE_IMAGE"
            | "ERROR_MESSAGE"
    ) || record_type.contains("TOOL_RESULT")
        || record_type.contains("COMMAND_OUTPUT")
}

fn text_value_contains(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(text) => text.contains(needle),
        Value::Array(items) => {
            let bytes = items
                .iter()
                .map(Value::as_u64)
                .collect::<Option<Vec<_>>>()
                .filter(|values| values.iter().all(|value| *value <= u8::MAX.into()));
            if let Some(bytes) = bytes {
                let bytes = bytes
                    .into_iter()
                    .map(|value| value as u8)
                    .collect::<Vec<_>>();
                if String::from_utf8_lossy(&bytes).contains(needle) {
                    return true;
                }
            }
            items.iter().any(|item| text_value_contains(item, needle))
        }
        Value::Object(map) => map.values().any(|item| text_value_contains(item, needle)),
        _ => false,
    }
}

fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
        .unwrap_or(false)
}

impl SaltRootKind {
    fn allows_file(self, path: &Path) -> bool {
        match self {
            Self::AnyJsonl | Self::CodexPlain => is_jsonl(path),
            Self::CodexCompressed => {
                crate::source::is_compressed(path)
                    && crate::discovery::codex::rollout_uuid(path).is_some()
            }
            Self::AgyBrainTranscripts => is_agy_brain_transcript(path),
            Self::GrokVisibleSources => is_grok_visible_source(path),
        }
    }
}

fn grok_sessions_root(home: &Path) -> PathBuf {
    std::env::var_os("GROK_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".grok"))
        .join("sessions")
}

fn is_grok_visible_source(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some("updates.jsonl" | "chat_history.jsonl")
    )
}

fn is_agy_brain_transcript(path: &Path) -> bool {
    let file_name = path.file_name().and_then(|name| name.to_str());
    if !matches!(
        file_name,
        Some("transcript_full.jsonl" | "transcript.jsonl")
    ) {
        return false;
    }

    path.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("logs")
        && path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some(".system_generated")
}

fn infer_session_id(path: &Path, engine: &str) -> Result<String, GaalError> {
    if engine == "codex" {
        if let Some(native) = crate::discovery::codex::rollout_uuid(path) {
            return Ok(native.to_string());
        }
    }
    if engine == "agy" {
        if let Some(session_id) = parser::extract_agy_session_id(path) {
            return Ok(session_id);
        }
    }
    if engine == "grok" {
        return path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .ok_or_else(|| GaalError::ParseError("invalid Grok source path".to_string()));
    }

    path.file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| GaalError::ParseError("invalid jsonl filename".to_string()))
        .map(str::to_string)
}

fn reported_source_path(path: &Path, engine: &str) -> PathBuf {
    if engine == "grok" {
        return path.parent().unwrap_or(path).to_path_buf();
    }
    path.to_path_buf()
}

fn matched_source_role(path: &Path, engine: &str) -> &'static str {
    if engine != "grok" {
        return "session_trace";
    }
    match path.file_name().and_then(|name| name.to_str()) {
        Some("updates.jsonl") => "updates",
        Some("chat_history.jsonl") => "chat_history",
        _ => "visible_source",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_salt_matches_observed_terminal_output_fields() {
        let salt = "GAAL_SALT_deadbeef";
        let prompt_output = json!({
            "params": {"update": {
                "sessionUpdate": "tool_call_update",
                "rawOutput": {"output_for_prompt": salt}
            }}
        });
        let byte_output = json!({
            "params": {"update": {
                "sessionUpdate": "tool_call_update",
                "rawOutput": {
                    "output": [71, 65, 65, 76, 95, 83, 65, 76, 84, 95, 100, 101, 97, 100, 98, 101, 101, 102]
                }
            }}
        });

        assert!(grok_salt_match(&prompt_output, salt));
        assert!(grok_salt_match(&byte_output, salt));
    }

    #[test]
    fn grok_salt_does_not_match_user_prompt_echo() {
        let salt = "GAAL_SALT_deadbeef";
        let prompt = json!({
            "params": {"update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": salt}
            }}
        });

        assert!(!grok_salt_match(&prompt, salt));
    }
}
