use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use super::common::as_i64;
use super::event::{ContentBlock, EventKind, SessionEvent, ToolUseEvent};

/// Parses a full Claude JSONL session file into canonical events.
pub fn parse_events(path: &Path) -> Result<Vec<SessionEvent>> {
    parse_events_from_offset(path, 0)
}

/// Parses Claude JSONL events starting from a byte offset.
pub fn parse_events_from_offset(path: &Path, offset: u64) -> Result<Vec<SessionEvent>> {
    let file = File::open(path)
        .with_context(|| format!("failed to open Claude session file: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    if offset > 0 {
        reader
            .seek(SeekFrom::Start(offset))
            .with_context(|| format!("failed to seek Claude session file: {}", path.display()))?;
    }

    let mut events: Vec<SessionEvent> = Vec::new();
    // Recent CLI versions start with a sessionId-only row. The first actual
    // user/assistant messages carry the cwd, version and resolved model.
    let mut head = ClaudeHeader::default();

    for line_result in reader.lines() {
        let line = line_result.context("failed to read Claude JSONL line")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let record: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => continue,
        };

        let ts = record
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_string);

        head.observe(&record);

        if let Some(usage) = extract_claude_usage_event(&record) {
            events.push(SessionEvent {
                timestamp: ts.clone(),
                kind: usage,
            });
        }

        if let Some(stop_reason) = record
            .pointer("/message/stop_reason")
            .and_then(Value::as_str)
        {
            events.push(SessionEvent {
                timestamp: ts.clone(),
                kind: EventKind::StopSignal {
                    reason: stop_reason.to_string(),
                },
            });
        }

        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        match record_type {
            "user" => {
                let content = record.pointer("/message/content").unwrap_or(&Value::Null);
                let blocks = extract_claude_user_blocks(content);
                // Claude writes tool completions in user envelopes. A tool
                // result already has its own event and does not start a turn.
                if !blocks.is_empty() {
                    events.push(SessionEvent {
                        timestamp: ts.clone(),
                        kind: EventKind::UserMessage { content: blocks },
                    });
                }

                for result in extract_claude_tool_result_events(content) {
                    events.push(SessionEvent {
                        timestamp: ts.clone(),
                        kind: result,
                    });
                }
            }
            "assistant" => {
                if record.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                    let mut message = "Claude API error".to_string();
                    if let Some(status) = record.get("apiErrorStatus").and_then(Value::as_u64) {
                        message.push_str(&format!(" (HTTP {status})"));
                    }
                    events.push(SessionEvent {
                        timestamp: ts.clone(),
                        kind: EventKind::ProviderError { message },
                    });
                }
                let content = record.pointer("/message/content").unwrap_or(&Value::Null);
                let blocks = extract_claude_assistant_blocks(content);
                let model = record
                    .pointer("/message/model")
                    .and_then(Value::as_str)
                    .and_then(filter_model);
                let stop_reason = record
                    .pointer("/message/stop_reason")
                    .and_then(Value::as_str)
                    .map(str::to_string);

                events.push(SessionEvent {
                    timestamp: ts.clone(),
                    kind: EventKind::AssistantMessage {
                        content: blocks,
                        model,
                        stop_reason,
                    },
                });
            }
            "progress" => {
                if let Some(progress) = extract_agent_progress_event(&record) {
                    events.push(SessionEvent {
                        timestamp: ts.clone(),
                        kind: progress,
                    });
                }
            }
            "summary" => {
                if let Some(text) = record.get("summary").and_then(Value::as_str) {
                    events.push(SessionEvent {
                        timestamp: ts.clone(),
                        kind: EventKind::Summary {
                            text: text.to_string(),
                        },
                    });
                }
            }
            _ => {}
        }
    }

    if head.session_id.is_some()
        || head.cwd.is_some()
        || head.version.is_some()
        || head.model.is_some()
    {
        events.insert(
            0,
            SessionEvent {
                timestamp: head.started_at,
                kind: EventKind::Meta {
                    session_id: head.session_id,
                    model: head.model,
                    cwd: head.cwd,
                    version: head.version,
                    forked_from_id: None,
                    agent_role: None,
                    agent_nickname: None,
                },
            },
        );
    }
    Ok(events)
}

/// The same fields determine both discovery and direct transcript metadata.
#[derive(Default)]
pub(crate) struct ClaudeHeader {
    pub(crate) session_id: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) started_at: Option<String>,
}

impl ClaudeHeader {
    pub(crate) fn observe(&mut self, record: &Value) {
        if self.session_id.is_none() {
            self.session_id = record
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if self.cwd.is_none() {
            self.cwd = record.get("cwd").and_then(Value::as_str).map(str::to_owned);
        }
        if self.version.is_none() {
            self.version = record
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if self.model.is_none() {
            self.model = record
                .get("model")
                .and_then(Value::as_str)
                .and_then(filter_model)
                .or_else(|| {
                    record
                        .pointer("/message/model")
                        .and_then(Value::as_str)
                        .and_then(filter_model)
                });
        }
        if self.started_at.is_none() {
            self.started_at = record
                .get("timestamp")
                .and_then(Value::as_str)
                .or_else(|| {
                    record
                        .pointer("/snapshot/timestamp")
                        .and_then(Value::as_str)
                })
                .map(str::to_owned);
        }
    }
}

fn filter_model(model: &str) -> Option<String> {
    (!model.is_empty() && !model.starts_with('<')).then(|| model.to_string())
}

fn extract_claude_usage_event(record: &Value) -> Option<EventKind> {
    let usage = record.pointer("/message/usage")?;
    if usage.is_null() {
        return None;
    }
    // input_tokens from Claude API is the raw non-cached input only.
    // Cache fields are separate — do NOT sum them into input_tokens.
    let input_tokens = as_i64(usage.get("input_tokens"));
    let cache_creation_input_tokens = as_i64(usage.get("cache_creation_input_tokens"));
    let cache_read_input_tokens = as_i64(usage.get("cache_read_input_tokens"));
    // Future-proofing: Claude may emit reasoning_tokens in usage.
    let reasoning_tokens = as_i64(usage.get("reasoning_tokens"));
    Some(EventKind::Usage {
        input_tokens,
        output_tokens: as_i64(record.pointer("/message/usage/output_tokens")),
        cache_read_input_tokens,
        cache_creation_input_tokens,
        reasoning_tokens,
        dedup_key: record
            .pointer("/message/id")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn extract_claude_user_blocks(content: &Value) -> Vec<ContentBlock> {
    if let Some(text) = content.as_str() {
        return vec![ContentBlock::Text(text.to_string())];
    }

    let Some(items) = content.as_array() else {
        return Vec::new();
    };

    let mut blocks = Vec::new();
    for item in items {
        if let Some(text) = item.as_str() {
            blocks.push(ContentBlock::Text(text.to_string()));
            continue;
        }

        if item.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                blocks.push(ContentBlock::Text(text.to_owned()));
            }
        }
    }

    blocks
}

fn extract_claude_assistant_blocks(content: &Value) -> Vec<ContentBlock> {
    if let Some(text) = content.as_str() {
        return vec![ContentBlock::Text(text.to_string())];
    }

    let Some(items) = content.as_array() else {
        return Vec::new();
    };

    let mut blocks = Vec::new();
    for item in items {
        if let Some(text) = item.as_str() {
            blocks.push(ContentBlock::Text(text.to_string()));
            continue;
        }

        let block_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        match block_type {
            "text" => {
                let text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                blocks.push(ContentBlock::Text(text));
            }
            "thinking" => {
                blocks.push(ContentBlock::Thinking);
            }
            "tool_use" => {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input = item
                    .get("input")
                    .cloned()
                    .unwrap_or(Value::Object(serde_json::Map::new()));
                blocks.push(ContentBlock::ToolUse(ToolUseEvent { id, name, input }));
            }
            _ => {}
        }
    }

    blocks
}

fn extract_claude_tool_result_events(content: &Value) -> Vec<EventKind> {
    let Some(items) = content.as_array() else {
        return Vec::new();
    };

    let mut events = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let tool_use_id = item
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let content = tool_result_event_content(item.get("content"));
        let is_error = item
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        events.push(EventKind::ToolResult {
            tool_use_id,
            content,
            is_error,
            tool_name: None,
            tool_input: None,
        });
    }

    events
}

fn tool_result_event_content(content: Option<&Value>) -> Option<String> {
    let value = content?;
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let joined = items
                .iter()
                .filter_map(|item| {
                    (item.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| item.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

fn extract_agent_progress_event(record: &Value) -> Option<EventKind> {
    if record.get("type").and_then(Value::as_str) != Some("progress") {
        return None;
    }

    let data = record.get("data")?;
    if data.get("type").and_then(Value::as_str) != Some("agent_progress") {
        return None;
    }

    let agent_id = data
        .get("agentId")
        .or_else(|| data.get("agent_id"))
        .and_then(Value::as_str)?
        .to_string();
    let prompt = data
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message = data.get("message").filter(|v| !v.is_null()).cloned();
    let timestamp = data
        .get("timestamp")
        .and_then(Value::as_str)
        .or_else(|| record.get("timestamp").and_then(Value::as_str))
        .map(str::to_string);
    let total_tokens = as_i64_opt(data.get("totalTokens").or_else(|| data.get("total_tokens")));
    let total_duration_ms = as_i64_opt(
        data.get("totalDurationMs")
            .or_else(|| data.get("total_duration_ms")),
    );
    let total_tool_use_count = as_i64_opt(
        data.get("totalToolUseCount")
            .or_else(|| data.get("total_tool_use_count")),
    );

    Some(EventKind::SubagentProgress {
        agent_id,
        prompt,
        message,
        timestamp,
        total_tokens,
        total_duration_ms,
        total_tool_use_count,
    })
}

fn as_i64_opt(value: Option<&Value>) -> Option<i64> {
    value.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|raw| i64::try_from(raw).ok()))
    })
}

#[cfg(test)]
mod tests {
    use super::tool_result_event_content;
    use serde_json::json;

    #[test]
    fn claude_tool_results_exclude_binary_and_unknown_payloads() {
        let image = json!({"type":"image", "source":{"data":"OMIT_IMAGE_SENTINEL"}});
        assert_eq!(tool_result_event_content(Some(&json!([image]))), None);
        assert_eq!(tool_result_event_content(Some(&image)), None);
        let mixed = json!([image, {"type":"text","text":"visible"}, {"type":"unknown","text":"OMIT_PRIVATE"}]);
        assert_eq!(
            tool_result_event_content(Some(&mixed)).as_deref(),
            Some("visible")
        );
    }
}
