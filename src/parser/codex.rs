use std::collections::HashMap;
use std::io::BufRead;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use serde_json::{json, Value};

use super::types::CodexTurn;
use crate::model::fact::ExecutionMeta;

use super::common::{as_i64, mask_command};
use super::event::{ContentBlock, EventKind, SessionEvent, ToolUseEvent};

/// Parses a full Codex JSONL session file into canonical events.
pub fn parse_events(path: &Path) -> Result<Vec<SessionEvent>> {
    parse_events_from_offset(path, 0)
}

/// Parses Codex JSONL events starting from a byte offset.
pub fn parse_events_from_offset(path: &Path, offset: u64) -> Result<Vec<SessionEvent>> {
    if offset != 0 && crate::source::is_compressed(path) {
        anyhow::bail!("compressed Codex traces require a full parse");
    }
    let reader = crate::source::open_jsonl(path)
        .with_context(|| format!("failed to open Codex session file: {}", path.display()))?;
    parse_events_from_reader(reader, path, offset)
}

/// Parse a bounded source snapshot, retaining prefix state across the offset.
pub(crate) fn parse_events_from_reader(
    reader: impl BufRead,
    path: &Path,
    offset: u64,
) -> Result<Vec<SessionEvent>> {
    parse_checked_snapshot(reader, path, offset, &mut SnapshotHints::default())
}

/// Snapshot evidence needed for safe checkpoint replay. A replay can seed
/// the inherited token baseline even when its reader starts after the fork.
#[derive(Default)]
pub(crate) struct SnapshotHints {
    pub starts: Vec<(u64, String)>,
    pub malformed: usize,
    pub skipped_fork_baseline_total: Option<i64>,
}

/// Count malformed nonempty rows separately from valid but unknown records.
pub(crate) fn parse_checked_snapshot(
    reader: impl BufRead,
    path: &Path,
    offset: u64,
    hints: &mut SnapshotHints,
) -> Result<Vec<SessionEvent>> {
    parse_snapshot(reader, path, offset, hints, None)
}

#[derive(serde::Serialize)]
pub(crate) struct ConversationMessage {
    pub ts: String,
    pub role: &'static str,
    pub text: String,
    #[serde(flatten)]
    pub evidence: Option<MessageEvidence>,
}

#[derive(serde::Serialize)]
pub(crate) struct MessageEvidence {
    pub phase: Option<String>,
    pub turn_id: Option<String>,
    pub status: Option<String>,
}

impl ConversationMessage {
    pub fn is_final(&self) -> bool {
        self.role == "assistant"
            && self.evidence.as_ref().is_some_and(|e| {
                e.phase.as_deref() == Some("final_answer")
                    && matches!(e.status.as_deref(), None | Some("completed"))
            })
    }
}

struct ConversationCapture<'a> {
    thread: &'a str,
    include_tasks: bool,
    active_turn: Option<String>,
    pending: Option<ConversationMessage>,
    emit: &'a mut dyn FnMut(ConversationMessage),
}

impl ConversationCapture<'_> {
    fn observe_boundary(&mut self, kind: &str, payload: &Value) {
        match (kind, payload["type"].as_str()) {
            ("turn_context", _) | ("event_msg", Some("task_started")) => {
                self.active_turn = field(payload, "turn_id");
            }
            ("session_meta", _)
            | ("event_msg", Some("task_complete" | "turn_aborted" | "task_aborted")) => {
                self.active_turn = None;
            }
            _ => {}
        }
    }

    fn message(
        &mut self,
        fresh: bool,
        role: &'static str,
        ts: Option<String>,
        text: String,
        payload: &Value,
    ) {
        let nested = field(
            &payload["internal_chat_message_metadata_passthrough"],
            "turn_id",
        );
        let direct = field(payload, "turn_id");
        // A message's own native ID takes priority. If the source
        // switches IDs without a boundary, do not leak an old context
        // into subsequent unlabelled messages.
        let turn_id = match (nested, direct) {
            (Some(a), Some(b)) if a != b => {
                self.active_turn = None;
                None
            }
            (Some(id), _) | (_, Some(id)) => {
                if self
                    .active_turn
                    .as_ref()
                    .is_some_and(|active| active != &id)
                {
                    self.active_turn = None;
                }
                Some(id)
            }
            _ => self.active_turn.clone(),
        };
        let evidence = MessageEvidence {
            phase: field(payload, "phase"),
            turn_id,
            status: field(payload, "status"),
        };
        if !fresh {
            // Either representation may arrive first. Keep the original
            // timestamp/text, enriching only from its verified mirror.
            if let Some(previous) = self.pending.as_mut().and_then(|m| m.evidence.as_mut()) {
                merge_claim(&mut previous.phase, evidence.phase);
                merge_claim(&mut previous.turn_id, evidence.turn_id);
                if previous.status.is_none()
                    || previous.status.as_deref() == Some("completed") && evidence.status.is_some()
                {
                    previous.status = evidence.status;
                }
            }
            return;
        }
        self.flush();
        self.pending = Some(ConversationMessage {
            ts: ts.unwrap_or_default(),
            role,
            text,
            evidence: Some(evidence),
        });
    }

    fn flush(&mut self) {
        if let Some(message) = self.pending.take() {
            (self.emit)(message);
        }
    }
}

// Disagreement cannot establish a phase or a native turn.
fn merge_claim(previous: &mut Option<String>, next: Option<String>) {
    if let Some(next) = next {
        *previous = match previous {
            Some(old) if *old != next => None,
            _ => Some(next),
        };
    }
}

/// Apply the normal ownership and mirror rules, retaining just one pending
/// message so a narrow view never needs to hold the entire conversation.
pub(crate) fn parse_conversation_snapshot(
    reader: impl BufRead,
    path: &Path,
    expected_thread: &str,
    include_tasks: bool,
    mut emit: impl FnMut(ConversationMessage),
) -> Result<()> {
    let mut capture = ConversationCapture {
        thread: expected_thread,
        include_tasks,
        active_turn: None,
        pending: None,
        emit: &mut emit,
    };
    parse_snapshot(
        reader,
        path,
        0,
        &mut SnapshotHints::default(),
        Some(&mut capture),
    )?;
    capture.flush();
    Ok(())
}

fn parse_snapshot(
    mut reader: impl BufRead,
    path: &Path,
    offset: u64,
    hints: &mut SnapshotHints,
    mut capture: Option<&mut ConversationCapture<'_>>,
) -> Result<Vec<SessionEvent>> {
    let expected_thread = capture.as_ref().map(|capture| capture.thread);
    let include_tasks = capture
        .as_ref()
        .is_some_and(|capture| capture.include_tasks);
    let strict = expected_thread.is_some();
    let mut events: Vec<SessionEvent> = Vec::new();
    let mut tool_meta_by_call_id: HashMap<String, (String, Value)> = HashMap::new();
    let mut line_offset = 0_u64;
    let mut scope = CodexScope::for_path(path);
    let mut native = NativeState::default();
    let mut conversation = ConversationState::default();
    let mut identity = ConversationIdentity::default();
    let mut pending_task_trigger = false;

    loop {
        let mut line = String::new();
        let bytes_read = reader
            .read_line(&mut line)
            .with_context(|| format!("failed to read Codex JSONL line: {}", path.display()))?;
        if bytes_read == 0 {
            break;
        }

        let line_start = line_offset;
        line_offset = line_offset.saturating_add(bytes_read as u64);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let record: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) if strict => anyhow::bail!("malformed Codex JSON at byte {line_start}"),
            Err(_) => {
                hints.malformed += 1;
                continue;
            }
        };
        let payload = &record["payload"];
        if let Some(expected) = expected_thread {
            validate_conversation_record(
                &record,
                expected,
                scope.header_seen,
                &mut identity,
                line_start,
            )?;
        }
        // A task trigger belongs to the immediately following source record.
        // Consume it even when that record is outside the child scope.
        let paired_task = std::mem::take(&mut pending_task_trigger);
        if !scope.accepts(&record) {
            if payload["type"] == "token_count" {
                if let Some(total) = payload
                    .pointer("/info/total_token_usage/total_tokens")
                    .and_then(Value::as_i64)
                {
                    hints.skipped_fork_baseline_total = Some(total);
                }
            }
            continue;
        }

        let ts = codex_event_timestamp(&record);
        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let should_emit = line_start >= offset;
        if let Some(capture) = capture.as_deref_mut() {
            capture.observe_boundary(record_type, payload);
        }

        match record_type {
            "session_meta" => {
                let session_id = scope.thread_id.clone();
                let cwd = field(payload, "cwd");
                let version = field(payload, "cli_version");
                let forked_from_id = parent_id(payload);
                conversation = ConversationState::default();
                if strict || !should_emit {
                    continue;
                }
                let agent_role = record
                    .pointer("/payload/agent_role")
                    .or_else(|| record.pointer("/payload/source/subagent/thread_spawn/agent_role"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let agent_nickname = record
                    .pointer("/payload/agent_nickname")
                    .or_else(|| {
                        record.pointer("/payload/source/subagent/thread_spawn/agent_nickname")
                    })
                    .and_then(Value::as_str)
                    .map(str::to_string);
                events.push(SessionEvent {
                    timestamp: ts.clone(),
                    kind: EventKind::Meta {
                        session_id,
                        model: None,
                        cwd,
                        version,
                        forked_from_id,
                        agent_role,
                        agent_nickname,
                    },
                });
            }
            "turn_context" => {
                conversation.observe_turn(payload["turn_id"].as_str());
                if strict {
                    identity.inherited_thread = None;
                    continue;
                }
                if let Some(id) = conversation.turn_id.as_deref() {
                    let turn = native.observe_turn(id, payload, ts.as_deref());
                    if should_emit {
                        events.push(SessionEvent {
                            timestamp: ts.clone(),
                            kind: EventKind::CodexTurn(turn.clone()),
                        });
                    }
                }
                if !should_emit {
                    continue;
                }
                let session_id = scope.thread_id.clone().or_else(|| field(payload, "id"));
                let cwd = field(payload, "cwd");
                let model = field(payload, "model");
                events.push(SessionEvent {
                    timestamp: ts.clone(),
                    kind: EventKind::Meta {
                        session_id,
                        model,
                        cwd,
                        version: None,
                        forked_from_id: None,
                        agent_role: None,
                        agent_nickname: None,
                    },
                });
            }
            "event_msg" => {
                let event_type = record
                    .pointer("/payload/type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match event_type {
                    "task_started" => {
                        identity.inherited_thread = None;
                        if let Some(id) = record.pointer("/payload/turn_id").and_then(Value::as_str)
                        {
                            conversation.observe_turn(Some(id));
                            if strict {
                                continue;
                            }
                            let turn = native.observe_turn(id, payload, ts.as_deref());
                            if should_emit {
                                hints.starts.push((line_start, id.to_owned()));
                                events.push(SessionEvent {
                                    timestamp: ts.clone(),
                                    kind: EventKind::CodexTurn(turn.clone()),
                                });
                            }
                        } else {
                            conversation = ConversationState::default();
                        }
                    }
                    "item_completed" => {
                        if strict {
                            continue;
                        }
                        native.observe_item(
                            payload,
                            scope.thread_id.as_deref(),
                            conversation.turn_id.as_deref(),
                            |kind| {
                                if should_emit {
                                    events.push(SessionEvent {
                                        timestamp: ts.clone(),
                                        kind,
                                    });
                                }
                            },
                        );
                    }
                    "user_message" => {
                        if let Some(text) = legacy_user_text(&record, !strict) {
                            if strict {
                                validate_conversation_timestamp(&record, line_start)?;
                                identity.inherited_thread = None;
                            }
                            let fresh =
                                conversation.message(true, &text, &record, MessageSource::Legacy);
                            if let Some(capture) = capture.as_deref_mut() {
                                capture.message(fresh, "user", ts.clone(), text, payload);
                            } else if fresh && should_emit {
                                events.push(SessionEvent {
                                    timestamp: ts.clone(),
                                    kind: EventKind::UserMessage {
                                        content: vec![ContentBlock::Text(text)],
                                    },
                                });
                            }
                        }
                    }
                    "agent_message" => {
                        if !is_reasoning_message(&record) {
                            if let Some(text) = extract_assistant_text(&record, event_type, !strict)
                            {
                                if strict {
                                    validate_conversation_timestamp(&record, line_start)?;
                                    identity.inherited_thread = None;
                                }
                                let fresh = conversation.message(
                                    false,
                                    &text,
                                    &record,
                                    MessageSource::Legacy,
                                );
                                if let Some(capture) = capture.as_deref_mut() {
                                    capture.message(fresh, "assistant", ts.clone(), text, payload);
                                } else if fresh && should_emit {
                                    events.push(SessionEvent {
                                        timestamp: ts.clone(),
                                        kind: assistant_message(text, &record, None),
                                    });
                                }
                            }
                        }
                    }
                    "task_complete" => {
                        conversation.pending_trigger = None;
                        if strict {
                            // The completion carries a copy of an earlier reply.
                            conversation.pending_mirror = None;
                            continue;
                        }
                        let assistant_text = extract_assistant_text(&record, event_type, true);
                        let stop_reason = extract_codex_stop_reason(&record);

                        // Compare only the latest reply in this turn, including
                        // prefix records before an incremental offset.
                        if let Some(text) = assistant_text {
                            if conversation.latest_assistant.as_deref() != Some(text.as_str()) {
                                conversation.latest_assistant = Some(text.clone());
                                if should_emit {
                                    events.push(SessionEvent {
                                        timestamp: ts.clone(),
                                        kind: assistant_message(
                                            text,
                                            &record,
                                            Some(stop_reason.clone()),
                                        ),
                                    });
                                }
                            }
                        }
                        conversation.pending_mirror = None;
                        if should_emit {
                            events.push(SessionEvent {
                                timestamp: ts.clone(),
                                kind: EventKind::StopSignal {
                                    reason: stop_reason,
                                },
                            });
                        }
                    }
                    "token_count" => {
                        if strict || !should_emit {
                            continue;
                        }
                        // Codex emits duplicate token_count events per turn
                        // (one per rate-limit bucket: "codex", "codex_bengalfox",
                        // etc.).  All duplicates carry identical token counts but
                        // different rate_limits metadata.  Without dedup the
                        // totals inflate 2-3x.
                        //
                        // payload.id is always null on token_count events, so we
                        // build a dedup key from total_token_usage.total_tokens
                        // which is the running cumulative total — identical
                        // across duplicates for the same turn, unique across
                        // different turns.
                        let dedup_key = record
                            .pointer("/payload/info/total_token_usage/total_tokens")
                            .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)))
                            .map(|n| format!("codex_tc_{n}"));
                        let total_tokens = record
                            .pointer("/payload/info/total_token_usage/total_tokens")
                            .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)));
                        if hints.skipped_fork_baseline_total.is_some()
                            && total_tokens == hints.skipped_fork_baseline_total
                        {
                            continue;
                        }

                        events.push(SessionEvent {
                            timestamp: ts.clone(),
                            kind: usage_event(&payload["info"]["last_token_usage"], dedup_key),
                        });
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let payload_type = record
                    .pointer("/payload/type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                // Inter-agent metadata belongs to the next response item only.
                let trigger_turn = conversation.pending_trigger.take().unwrap_or(false);
                if payload_type == "message" {
                    let role = record.pointer("/payload/role").and_then(Value::as_str);
                    if matches!(role, Some("user" | "assistant")) && !is_reasoning_message(&record)
                    {
                        let user = role == Some("user");
                        if strict {
                            validate_conversation_content(payload, user, line_start)?;
                        }
                        if let Some(text) = response_message_text(&record, user, !strict) {
                            if strict {
                                validate_conversation_timestamp(&record, line_start)?;
                                identity.inherited_thread = None;
                            }
                            conversation.observe_turn(record.pointer("/payload/internal_chat_message_metadata_passthrough/turn_id").and_then(Value::as_str));
                            let fresh =
                                conversation.message(user, &text, &record, MessageSource::Response);
                            if let Some(capture) = capture.as_deref_mut() {
                                capture.message(
                                    fresh,
                                    if user { "user" } else { "assistant" },
                                    ts.clone(),
                                    text,
                                    payload,
                                );
                            } else if fresh && should_emit {
                                events.push(SessionEvent {
                                    timestamp: ts.clone(),
                                    kind: if user {
                                        EventKind::UserMessage {
                                            content: vec![ContentBlock::Text(text)],
                                        }
                                    } else {
                                        assistant_message(text, &record, None)
                                    },
                                });
                            }
                        }
                    }
                } else if payload_type == "agent_message" {
                    if let Some(capture) = capture
                        .as_deref_mut()
                        .filter(|_| paired_task && !is_reasoning_message(&record))
                    {
                        validate_conversation_content(payload, false, line_start)?;
                        let blocks = payload["content"].as_array().into_iter().flatten();
                        let texts: Vec<_> = blocks
                            .filter(|block| block["type"] == "input_text")
                            .filter_map(|block| block["text"].as_str())
                            .filter(|text| !text.trim().is_empty())
                            .collect();
                        if !texts.is_empty() {
                            validate_conversation_timestamp(&record, line_start)?;
                            capture.message(true, "task", ts.clone(), texts.join("\n"), payload);
                            conversation.pending_mirror = None;
                        }
                    } else if let Some(text) = (!strict && trigger_turn)
                        .then(|| response_message_text(&record, false, true))
                        .flatten()
                    {
                        // A delivered task is a new user turn, not a mirror of
                        // an ordinary response_item/message or legacy event.
                        conversation.pending_mirror = None;
                        conversation.latest_assistant = None;
                        if should_emit {
                            events.push(SessionEvent {
                                timestamp: ts.clone(),
                                kind: EventKind::UserMessage {
                                    content: vec![ContentBlock::Text(text)],
                                },
                            });
                        }
                    }
                }

                if matches!(payload_type, "function_call" | "custom_tool_call") {
                    conversation.pending_mirror = None;
                    if strict {
                        continue;
                    }
                    let id = record
                        .pointer("/payload/call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = extract_tool_name(&record, payload_type);
                    // Code-mode "exec" is a JavaScript wrapper, not a command.
                    // Neither wrapper code nor its combined output is shell evidence.
                    let input = match name.as_str() {
                        "exec" | "wait" => Value::Null,
                        "exec_command" | "Bash" => {
                            let mut input = extract_tool_input_event(&record, payload_type);
                            for key in ["cmd", "command"] {
                                if let Some(cmd) = input.get(key).and_then(Value::as_str) {
                                    input[key] = Value::String(mask_command(cmd));
                                }
                            }
                            input
                        }
                        _ => extract_tool_input_event(&record, payload_type),
                    };
                    if !id.is_empty() {
                        tool_meta_by_call_id.insert(id.clone(), (name.clone(), input.clone()));
                    }
                    if should_emit {
                        events.push(SessionEvent {
                            timestamp: ts.clone(),
                            kind: EventKind::ToolUse(ToolUseEvent { id, name, input }),
                        });
                    }
                }

                if matches!(
                    payload_type,
                    "function_call_output" | "custom_tool_call_output"
                ) {
                    conversation.pending_mirror = None;
                    if strict || !should_emit {
                        continue;
                    }
                    let tool_use_id = record
                        .pointer("/payload/call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let (tool_name, tool_input) = tool_meta_by_call_id
                        .get(&tool_use_id)
                        .cloned()
                        .map(|(name, input)| (Some(name), Some(input)))
                        .unwrap_or((None, None));
                    let content = match tool_name.as_deref() {
                        Some("exec" | "wait") => None,
                        None if payload_type == "custom_tool_call_output" => None,
                        _ => codex_tool_result_content(record.pointer("/payload/output")),
                    };
                    let is_error = record
                        .pointer("/payload/is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    events.push(SessionEvent {
                        timestamp: ts.clone(),
                        kind: EventKind::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            tool_name,
                            tool_input,
                        },
                    });
                }

                if !strict && should_emit {
                    if let Some(usage) = extract_response_item_usage_event(&record) {
                        events.push(SessionEvent {
                            timestamp: ts.clone(),
                            kind: usage,
                        });
                    }
                }
            }
            "inter_agent_communication_metadata" => {
                conversation.pending_trigger = payload["trigger_turn"].as_bool();
                pending_task_trigger = include_tasks && conversation.pending_trigger == Some(true);
            }
            _ => {}
        }
    }

    if strict && !scope.header_seen {
        anyhow::bail!("Codex source has no session header to verify its thread identity");
    }
    native.remove_mirrors(&mut events);
    Ok(events)
}

#[derive(Default)]
struct ConversationIdentity {
    inherited_thread: Option<String>,
    root_session: Option<String>,
}

fn validate_conversation_record(
    record: &Value,
    expected: &str,
    header_seen: bool,
    identity: &mut ConversationIdentity,
    byte: u64,
) -> Result<()> {
    let kind = record["type"].as_str().filter(|kind| !kind.is_empty());
    let payload = &record["payload"];
    anyhow::ensure!(
        kind.is_some() && payload.is_object(),
        "invalid Codex record at byte {byte}"
    );
    if kind == Some("session_meta") {
        let spawn = payload
            .pointer("/source/subagent/thread_spawn")
            .filter(|_| payload["multi_agent_version"] == "v2");
        let id = if spawn.is_some() {
            field(payload, "id")
        } else {
            thread_id_from_meta(record)
        }
        .filter(|id| crate::util::is_uuid(id))
        .with_context(|| format!("missing native Codex thread ID at byte {byte}"))?;
        let inherited_header = identity
            .inherited_thread
            .as_deref()
            .is_some_and(|parent| id.eq_ignore_ascii_case(parent));
        anyhow::ensure!(
            id.eq_ignore_ascii_case(expected) || inherited_header,
            "Codex source identity does not match indexed thread {expected} at byte {byte}"
        );
        for claim in [
            payload.get("id"),
            payload.get("session_id").filter(|_| spawn.is_none()),
            record.get("session_id"),
        ]
        .into_iter()
        .flatten()
        .filter(|claim| !claim.is_null())
        {
            anyhow::ensure!(
                claim
                    .as_str()
                    .is_some_and(|claim| claim.eq_ignore_ascii_case(&id)),
                "conflicting native Codex thread IDs at byte {byte}"
            );
        }
        if let Some(spawn) = spawn {
            if let Some(root) = validate_spawn_session(payload, spawn, &id, byte)? {
                let root_session = identity.root_session.get_or_insert_with(|| root.to_owned());
                anyhow::ensure!(
                    root.eq_ignore_ascii_case(root_session),
                    "conflicting Codex root session IDs at byte {byte}"
                );
            }
        } else if inherited_header && parent_id(payload).is_none() {
            anyhow::ensure!(
                identity
                    .root_session
                    .as_deref()
                    .is_none_or(|root| root.eq_ignore_ascii_case(&id)),
                "conflicting Codex root session IDs at byte {byte}"
            );
        }
        if !header_seen || inherited_header {
            identity.inherited_thread = parent_id(payload);
        }
    } else {
        anyhow::ensure!(
            header_seen,
            "Codex source has no session header before the record at byte {byte}"
        );
        if matches!(kind, Some("event_msg" | "response_item")) {
            anyhow::ensure!(
                payload["type"].is_string(),
                "missing Codex payload type at byte {byte}"
            );
        }
        if kind == Some("response_item") && payload["type"] == "message" {
            anyhow::ensure!(
                payload["role"].is_string(),
                "missing Codex message role at byte {byte}"
            );
        }
    }
    Ok(())
}

/// Codex multi-agent v2 stores the root conversation in payload.session_id.
/// The native child thread is payload.id and its direct parent is thread_spawn.
fn validate_spawn_session<'a>(
    payload: &'a Value,
    spawn: &Value,
    thread: &str,
    byte: u64,
) -> Result<Option<&'a str>> {
    let parent = spawn["parent_thread_id"]
        .as_str()
        .filter(|id| crate::util::is_uuid(id) && !id.eq_ignore_ascii_case(thread))
        .with_context(|| format!("invalid Codex parent thread ID at byte {byte}"))?;
    for claim in [
        payload.get("parent_thread_id"),
        payload.get("forked_from_id"),
    ]
    .into_iter()
    .flatten()
    .filter(|claim| !claim.is_null())
    {
        anyhow::ensure!(
            claim
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(parent)),
            "conflicting Codex parent thread IDs at byte {byte}"
        );
    }
    let Some(root) = payload.get("session_id").filter(|claim| !claim.is_null()) else {
        return Ok(None);
    };
    let root = root
        .as_str()
        .filter(|id| crate::util::is_uuid(id) && !id.eq_ignore_ascii_case(thread))
        .with_context(|| format!("invalid Codex root session ID at byte {byte}"))?;
    anyhow::ensure!(
        match spawn["depth"].as_u64() {
            Some(1) => root.eq_ignore_ascii_case(parent),
            Some(2..) => !root.eq_ignore_ascii_case(parent),
            _ => false,
        },
        "conflicting Codex root session and parent thread IDs at byte {byte}"
    );
    Ok(Some(root))
}

fn validate_conversation_content(payload: &Value, user: bool, byte: u64) -> Result<()> {
    let blocks = payload["content"]
        .as_array()
        .with_context(|| format!("missing Codex message content at byte {byte}"))?;
    for block in blocks {
        let kind = block["type"]
            .as_str()
            .with_context(|| format!("invalid Codex message content at byte {byte}"))?;
        anyhow::ensure!(
            !matches!(kind, "input_text" | "output_text" | "text") || block["text"].is_string(),
            "invalid Codex message text at byte {byte}"
        );
    }
    if let Some(kinds) = user
        .then(|| payload.pointer("/internal_chat_message_metadata_passthrough/content_item_kinds"))
        .flatten()
    {
        let unambiguous = kinds.as_array().is_some_and(|labels| {
            (labels.len() == blocks.len() && labels.iter().all(Value::is_string))
                || (!labels.is_empty()
                    && labels
                        .iter()
                        .all(|label| label.as_str().is_some_and(setup_kind)))
        });
        anyhow::ensure!(unambiguous, "ambiguous Codex message labels at byte {byte}");
    }
    Ok(())
}

/// Chrono compares instants at nanosecond resolution. Retain any finer decimal
/// digits so exact boundary comparisons never round an otherwise valid time.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ConversationTime<'a> {
    instant: DateTime<FixedOffset>,
    subnanoseconds: &'a str,
}

pub(crate) fn parse_conversation_time(raw: &str) -> Option<ConversationTime<'_>> {
    if !matches!(raw.as_bytes().get(10), Some(b'T' | b't')) {
        return None;
    }
    let instant = DateTime::parse_from_rfc3339(raw).ok()?;
    let subnanoseconds = if raw.as_bytes().get(19) == Some(&b'.') {
        let fraction = &raw[20..];
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        fraction[digits.min(9)..digits].trim_end_matches('0')
    } else {
        ""
    };
    Some(ConversationTime {
        instant,
        subnanoseconds,
    })
}

fn validate_conversation_timestamp(record: &Value, byte: u64) -> Result<()> {
    let mut stamps = [
        record.get("timestamp"),
        record.pointer("/payload/timestamp"),
    ]
    .into_iter()
    .flatten()
    .map(|value| value.as_str().and_then(parse_conversation_time));
    let first = stamps
        .next()
        .flatten()
        .with_context(|| format!("missing or invalid Codex message timestamp at byte {byte}"))?;
    anyhow::ensure!(
        stamps.all(|stamp| stamp.as_ref() == Some(&first)),
        "conflicting or invalid Codex message timestamps at byte {byte}"
    );
    Ok(())
}

/// UUIDv7 carries its creation time in the high 48 bits. Ignore other UUID
/// versions and unfamiliar identifiers rather than comparing arbitrary IDs.
fn uuid_v7_millis(id: &str) -> Option<u64> {
    let bytes = id.as_bytes();
    if !crate::util::is_uuid(id)
        || bytes[14] != b'7'
        || !matches!(bytes[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
    {
        return None;
    }
    let high = u64::from_str_radix(&id[..8], 16).ok()?;
    let low = u64::from_str_radix(&id[9..13], 16).ok()?;
    Some((high << 16) | low)
}

pub(crate) fn turn_belongs_to_child(thread_id: &str, turn_id: &str) -> Option<bool> {
    Some(uuid_v7_millis(turn_id)? >= uuid_v7_millis(thread_id)?)
}

pub(crate) fn parent_id(payload: &Value) -> Option<String> {
    field(payload, "forked_from_id")
        .or_else(|| field(payload, "parent_thread_id"))
        .or_else(|| {
            payload
                .pointer("/source/subagent/thread_spawn/parent_thread_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

/// Shared by the event and subagent parsers. A newer copied history can
/// contain several complete parent turns and even another session header.
/// In older paginated files the marker may instead be the *end* of the file.
/// Across ~4,400 marked children, shared parent turns (including older turns
/// copied into two siblings) predated the child's native creation time.
#[derive(Default)]
pub(crate) struct CodexScope {
    next_ordinal: u64,
    header_seen: bool,
    has_parent: bool,
    thread_id: Option<String>,
    marker: Option<u64>,
    nested_header: bool,
    wait_for_context: bool,
}

impl CodexScope {
    /// A standard filename is an ownership hint even when the header is
    /// absent or incomplete. Preserve explicit metadata for conflict checks.
    pub(crate) fn for_path(path: &Path) -> Self {
        Self {
            thread_id: crate::discovery::codex::rollout_uuid(path).map(str::to_owned),
            ..Self::default()
        }
    }

    pub(crate) fn accepts(&mut self, record: &Value) -> bool {
        let ordinal = record["ordinal"].as_u64().unwrap_or(self.next_ordinal);
        self.next_ordinal = ordinal.saturating_add(1);
        let payload = &record["payload"];
        let kind = record["type"].as_str().unwrap_or_default();
        if kind == "session_meta" {
            let id = thread_id_from_meta(record);
            if self.header_seen {
                // Even unmarked thread_spawn children can copy a parent
                // preamble. A repeated header for our own ID is harmless.
                if id.is_none() || id != self.thread_id {
                    self.nested_header = true;
                    self.wait_for_context |= self.has_parent && self.marker.is_none();
                }
                return false;
            }
            self.header_seen = true;
            if id.is_some() {
                self.thread_id = id;
            }
            self.has_parent = parent_id(payload).is_some();
            if self.has_parent {
                self.marker = payload["subagent_history_start_ordinal"].as_u64();
                self.wait_for_context =
                    self.marker.is_none() && payload["forked_from_id"].is_string();
            }
            return true;
        }
        if kind == "event_msg"
            && self
                .thread_id
                .as_deref()
                .zip(payload["thread_id"].as_str())
                .is_some_and(|(own, source)| own != source)
        {
            return false;
        }
        let context = kind == "turn_context";
        let task = kind == "event_msg" && payload["type"] == "task_started";
        if let Some(marker) = self.marker {
            // A nested header positively identifies a copied prefix. Otherwise
            // unlock early only on a child-local task, never on command text,
            // a copied message or a wall timestamp rewritten during a fork.
            // Synthetic "rollout-N" tasks can even have a rewritten started_at.
            if ordinal < marker
                && (self.nested_header
                    || !(task || context)
                    || self.own_turn(payload) != Some(true))
            {
                return false;
            }
            self.marker = None;
        }
        if self.wait_for_context {
            // Legacy forks with no ordinal can start directly at turn_context.
            let own = self.own_turn(payload);
            // Some command-only children omit both task_started and context.
            // A matching native completion can establish ownership only when
            // there is no nested header indicating an inherited preamble.
            let local_item = !self.nested_header
                && kind == "event_msg"
                && payload["type"] == "item_completed"
                && self.thread_id.is_some()
                && payload["thread_id"].as_str() == self.thread_id.as_deref();
            if !((context || local_item) && own != Some(false) || task && own == Some(true)) {
                return false;
            }
            self.wait_for_context = false;
        }
        true
    }

    fn own_turn(&self, payload: &Value) -> Option<bool> {
        self.thread_id
            .as_deref()
            .zip(payload["turn_id"].as_str())
            .and_then(|(thread, turn)| turn_belongs_to_child(thread, turn))
    }
}

fn thread_id_from_meta(record: &Value) -> Option<String> {
    field(&record["payload"], "id")
        .or_else(|| field(&record["payload"], "session_id"))
        .or_else(|| field(record, "session_id"))
}

fn field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Copy, PartialEq)]
enum Observation {
    Command,
    Patch,
    Image,
    Spawn,
}

impl Observation {
    fn matches(self, name: &str) -> bool {
        matches!(
            (self, name),
            (Self::Command, "Bash" | "exec_command")
                | (Self::Patch, "apply_patch")
                | (Self::Image, "view_image")
                | (Self::Spawn, "spawn_agent")
        )
    }
}

#[derive(Default)]
struct NativeState {
    turns: HashMap<String, CodexTurn>,
    observed: HashMap<String, Observation>,
}

impl NativeState {
    fn observe_turn(&mut self, id: &str, payload: &Value, ts: Option<&str>) -> &CodexTurn {
        let turn = self
            .turns
            .entry(id.to_owned())
            .or_insert_with(|| CodexTurn {
                turn_id: id.to_owned(),
                ts: ts.map(str::to_owned),
                model: None,
                effort: None,
            });
        if let Some(model) = field(payload, "model") {
            turn.model = Some(model);
        }
        if let Some(effort) =
            field(payload, "effort").or_else(|| field(payload, "reasoning_effort"))
        {
            turn.effort = Some(effort);
        }
        if turn.ts.is_none() {
            turn.ts = ts.map(str::to_owned);
        }
        turn
    }

    fn observe_item(
        &mut self,
        payload: &Value,
        owner: Option<&str>,
        current_turn: Option<&str>,
        mut emit: impl FnMut(EventKind),
    ) {
        let item = &payload["item"];
        let kind = match item["type"].as_str() {
            Some("CommandExecution") => Observation::Command,
            Some("FileChange") if item["status"] == "completed" => Observation::Patch,
            Some("ImageView") => Observation::Image,
            Some("SubAgentActivity") if item["kind"] == "started" => Observation::Spawn,
            // User and agent messages already have canonical response_item
            // records. Never stringify reasoning, extension or result bodies.
            _ => return,
        };
        let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        if self.observed.contains_key(id) {
            return;
        }
        let turn_id = || field(payload, "turn_id").or_else(|| current_turn.map(str::to_owned));
        let observed_tool = |name: &str, input: Value| {
            EventKind::ObservedTool(
                ToolUseEvent {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    input,
                },
                turn_id(),
            )
        };
        match kind {
            Observation::Command => {
                let Some(command) = normalize_command(&item["command"]) else {
                    return;
                };
                let Some(thread_id) =
                    field(payload, "thread_id").or_else(|| owner.map(str::to_owned))
                else {
                    return;
                };
                let turn_id = turn_id();
                let turn = turn_id.as_ref().and_then(|id| self.turns.get(id));
                let execution = ExecutionMeta {
                    id: id.to_owned(),
                    thread_id,
                    turn_id,
                    model: turn.and_then(|t| t.model.clone()),
                    effort: turn.and_then(|t| t.effort.clone()),
                    cwd: field(item, "cwd"),
                    status: field(item, "status").unwrap_or_else(|| "unknown".to_owned()),
                    duration_ms: duration_ms(item, payload),
                };
                let exit_code = item["exit_code"]
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok());
                emit(EventKind::CommandExecution {
                    command,
                    exit_code,
                    execution,
                });
            }
            Observation::Patch => {
                let Some(changes) = item["changes"].as_object() else {
                    return;
                };
                let mut emitted = false;
                for (path, change) in changes {
                    let action = change["type"].as_str();
                    let name = match action {
                        Some("add") => "Write",
                        Some("update" | "delete") => "Edit",
                        _ => continue,
                    };
                    let mut input = json!({"file_path": path, "change_type": action});
                    if let Some(dest) = change["move_path"].as_str() {
                        input["move_path"] = json!(dest);
                    }
                    emit(observed_tool(name, input));
                    emitted = true;
                }
                if !emitted {
                    return;
                }
            }
            Observation::Image => {
                let Some(path) = item["path"].as_str() else {
                    return;
                };
                emit(observed_tool("Read", json!({"file_path": path})));
            }
            Observation::Spawn => {
                let Some(child) = item["agent_thread_id"].as_str() else {
                    return;
                };
                emit(observed_tool(
                    "Task",
                    json!({
                        "description": item["agent_path"].as_str().unwrap_or(child),
                        "agent_thread_id": child,
                        "model": item["model"].as_str().unwrap_or("unknown"),
                        "reasoning_effort": item["reasoning_effort"].as_str(),
                    }),
                ));
            }
        }
        self.observed.insert(id.to_owned(), kind);
    }

    /// A terminal item supersedes an intent only on an exact ID and tool
    /// match. Several executions can share one JS wrapper and command text.
    fn remove_mirrors(&self, events: &mut Vec<SessionEvent>) {
        if self.observed.is_empty() {
            return;
        }
        let matches =
            |id: &str, name: &str| self.observed.get(id).is_some_and(|kind| kind.matches(name));
        events.retain_mut(|event| {
            match &event.kind {
                EventKind::ToolUse(tool) if matches(&tool.id, &tool.name) => {
                    event.kind = EventKind::ToolCallMirror;
                }
                EventKind::ToolResult {
                    tool_use_id,
                    tool_name: Some(name),
                    ..
                } if matches(tool_use_id, name) => return false,
                _ => {}
            }
            true
        });
    }
}

fn duration_ms(item: &Value, payload: &Value) -> Option<u64> {
    if let Some(ms) = item["duration_ms"].as_u64() {
        return Some(ms);
    }
    let duration = &item["duration"];
    if let Some(secs) = duration["secs"].as_u64() {
        let nanos = duration["nanos"].as_u64().unwrap_or(0);
        return secs.checked_mul(1000)?.checked_add(nanos / 1_000_000);
    }
    payload["completed_at_ms"]
        .as_u64()?
        .checked_sub(payload["started_at_ms"].as_u64()?)
}

/// Recognize a shell's script argument only for an unambiguous shell
/// invocation. Preserve all other argv boundaries using inert display quotes.
fn normalize_command(command: &Value) -> Option<String> {
    if let Some(text) = command.as_str().filter(|s| !s.trim().is_empty()) {
        return Some(mask_command(text));
    }
    let argv = command
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    if argv.first()?.is_empty() {
        return None;
    }
    if let [shell, flags, script] = argv.as_slice() {
        let name = shell.rsplit('/').next()?;
        if matches!(name, "sh" | "bash" | "dash" | "ksh" | "zsh" | "fish")
            && matches!(*flags, "-c" | "-lc" | "-cl")
            && !script.trim().is_empty()
        {
            return Some(mask_command(script));
        }
    }
    let display = argv
        .iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
            {
                (*arg).to_owned()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    Some(mask_command(&display))
}

#[derive(Clone, Copy, PartialEq)]
enum MessageSource {
    Legacy,
    Response,
}

struct PendingMirror {
    user: bool,
    text: String,
    id: Option<String>,
    source: MessageSource,
}

#[derive(Default)]
struct ConversationState {
    pending_mirror: Option<PendingMirror>,
    latest_assistant: Option<String>,
    turn_id: Option<String>,
    pending_trigger: Option<bool>,
}

impl ConversationState {
    fn observe_turn(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            if self
                .turn_id
                .as_deref()
                .is_some_and(|previous| previous != id)
            {
                self.pending_mirror = None;
                self.latest_assistant = None;
                self.pending_trigger = None;
            }
            self.turn_id = Some(id.to_string());
        }
    }

    fn message(&mut self, user: bool, text: &str, record: &Value, source: MessageSource) -> bool {
        self.pending_trigger = None;
        let id = record.pointer("/payload/id").and_then(Value::as_str);
        let text = text.trim();
        if self.pending_mirror.as_ref().is_some_and(|previous| {
            previous.source != source
                && previous.user == user
                && previous.text == text
                && match (previous.id.as_deref(), id) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
        }) {
            // Consume one counterpart. Repeated same-source messages remain real.
            self.pending_mirror = None;
            return false;
        }
        self.pending_mirror = Some(PendingMirror {
            user,
            text: text.to_string(),
            id: id.map(str::to_string),
            source,
        });
        self.latest_assistant = if user { None } else { Some(text.to_string()) };
        true
    }
}

fn assistant_message(text: String, record: &Value, stop_reason: Option<String>) -> EventKind {
    EventKind::AssistantMessage {
        content: vec![ContentBlock::Text(text)],
        model: record
            .pointer("/payload/model")
            .and_then(Value::as_str)
            .map(str::to_string),
        stop_reason,
    }
}

fn legacy_user_text(record: &Value, include_image: bool) -> Option<String> {
    record
        .pointer("/payload/message")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty() && (include_image || !whole_setup_block(text)))
        .map(str::to_string)
        .or_else(|| {
            (include_image
                && ["/payload/images", "/payload/local_images"]
                    .iter()
                    .any(|path| {
                        record
                            .pointer(path)
                            .and_then(Value::as_array)
                            .is_some_and(|images| !images.is_empty())
                    }))
            .then(|| "[Image]".to_string())
        })
}

fn is_reasoning_message(record: &Value) -> bool {
    ["/payload/channel", "/payload/phase"].iter().any(|path| {
        matches!(
            record.pointer(path).and_then(Value::as_str),
            Some("analysis" | "reasoning")
        )
    })
}

fn setup_kind(kind: &str) -> bool {
    matches!(
        kind,
        "plugins.recommendations" | "agents_md.instructions" | "environments.environment_context"
    )
}

fn whole_setup_block(text: &str) -> bool {
    let text = text.trim();
    (text.starts_with("# AGENTS.md instructions for ")
        && text.contains("\n<INSTRUCTIONS>")
        && text.ends_with("</INSTRUCTIONS>"))
        || [
            ("<environment_context>", "</environment_context>"),
            ("<recommended_plugins>", "</recommended_plugins>"),
        ]
        .iter()
        .any(|(start, end)| text.starts_with(start) && text.ends_with(end))
}

/// Verify an old desktop import whose only "prompts" were setup injections.
/// Re-read only this rare migration candidate. Never retain prompt bodies in
/// the source checkpoint, and reject any record outside the observed shape.
pub(crate) fn matches_legacy_setup(
    mut reader: impl BufRead,
    thread: &str,
    decoded_len: i64,
    prompts: &[(String, String)],
) -> std::io::Result<bool> {
    let mut line = String::new();
    let mut bytes = 0;
    let mut prompts = prompts.iter();
    let mut saw_header = false;
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        bytes += n as i64;
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            return Ok(false);
        };
        let payload = &record["payload"];
        if !saw_header {
            if record["type"] != "session_meta" || payload["id"] != thread {
                return Ok(false);
            }
            saw_header = true;
            continue;
        }
        if record["type"] != "response_item" || payload["type"] != "message" {
            return Ok(false);
        }
        if payload["role"] == "developer" {
            continue;
        }
        let Some((ts, text)) = prompts.next() else {
            return Ok(false);
        };
        let Some([block]) = payload["content"].as_array().map(Vec::as_slice) else {
            return Ok(false);
        };
        if payload["role"] != "user"
            || record["timestamp"].as_str() != Some(ts.as_str())
            || block["type"] != "input_text"
            || block["text"].as_str() != Some(text.as_str())
            || !whole_setup_block(text)
            || response_message_text(&record, true, true).is_some()
        {
            return Ok(false);
        }
    }
    Ok(saw_header && bytes == decoded_len && prompts.next().is_none())
}

fn response_message_text(record: &Value, user: bool, include_image: bool) -> Option<String> {
    let blocks = record.pointer("/payload/content")?.as_array()?;
    let kinds = record
        .pointer("/payload/internal_chat_message_metadata_passthrough/content_item_kinds")
        .and_then(Value::as_array);
    // Misaligned labels cannot safely identify individual blocks. Entirely
    // setup-labelled payloads are still unambiguously setup; otherwise use the
    // narrow legacy wrapper fallback rather than assign a label to wrong text.
    if user
        && kinds.is_some_and(|kinds| {
            !kinds.is_empty()
                && kinds
                    .iter()
                    .all(|kind| kind.as_str().is_some_and(setup_kind))
        })
    {
        return None;
    }
    let aligned_kinds = kinds.filter(|kinds| kinds.len() == blocks.len());
    let mut texts = Vec::new();
    let mut image = false;
    for (index, block) in blocks.iter().enumerate() {
        let kind = aligned_kinds.and_then(|kinds| kinds[index].as_str());
        if user && kind.is_some_and(|kind| !kind.starts_with("user.")) {
            continue;
        }
        match block.get("type").and_then(Value::as_str) {
            Some("input_text" | "output_text" | "text") => {
                if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                {
                    if !user || kind == Some("user.text") || !whole_setup_block(text) {
                        texts.push(text);
                    }
                }
            }
            Some("input_image" | "image") if user => image = true,
            _ => {} // Never stringify encrypted, media, reasoning, or unknown blocks.
        }
    }
    if !texts.is_empty() {
        Some(texts.join("\n"))
    } else if include_image && image {
        Some("[Image]".to_string())
    } else {
        None
    }
}

fn codex_event_timestamp(record: &Value) -> Option<String> {
    record
        .get("timestamp")
        .and_then(Value::as_str)
        .or_else(|| record.pointer("/payload/timestamp").and_then(Value::as_str))
        .map(str::to_string)
}

fn extract_codex_stop_reason(record: &Value) -> String {
    record
        .pointer("/payload/stop_reason")
        .or_else(|| record.pointer("/payload/reason"))
        .and_then(Value::as_str)
        .unwrap_or("task_complete")
        .to_string()
}

fn extract_tool_input_event(record: &Value, payload_type: &str) -> Value {
    if payload_type == "function_call" {
        return parse_json_or_value(record.pointer("/payload/arguments"));
    }
    parse_json_or_value(record.pointer("/payload/input"))
}

fn parse_json_or_value(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(raw)) => {
            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
        }
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

fn codex_tool_result_content(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Null) | None => None,
        Some(Value::String(text)) => Some(text.to_string()),
        Some(other) => Some(other.to_string()),
    }
}

/// Codex includes cache reads and writes inside input_tokens. Gaal adds
/// the three input buckets to compute context, so they must be disjoint.
/// Reasoning is a breakdown of output and never adds to the output count.
fn usage_event(usage: &Value, dedup_key: Option<String>) -> EventKind {
    let raw = as_i64(usage.get("input_tokens")).max(0);
    let read = as_i64(usage.get("cached_input_tokens"))
        .max(as_i64(usage.get("cache_read_input_tokens")))
        .max(0);
    let uncached = raw.saturating_sub(read).max(0);
    let write = as_i64(usage.get("cache_write_input_tokens")).clamp(0, uncached);
    EventKind::Usage {
        input_tokens: uncached - write,
        output_tokens: as_i64(usage.get("output_tokens")),
        cache_read_input_tokens: read,
        cache_creation_input_tokens: write,
        reasoning_tokens: as_i64(usage.get("reasoning_output_tokens")),
        dedup_key,
    }
}

fn extract_response_item_usage_event(record: &Value) -> Option<EventKind> {
    let usage = record.pointer("/payload/usage").filter(|v| !v.is_null())?;
    let dedup_key = record
        .pointer("/payload/id")
        .or_else(|| record.pointer("/payload/call_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(usage_event(usage, dedup_key))
}

fn extract_tool_name(record: &Value, payload_type: &str) -> String {
    let fallback = if payload_type == "custom_tool_call" {
        "custom_tool"
    } else {
        "unknown_tool"
    };
    record
        .pointer("/payload/name")
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string()
}

fn extract_assistant_text(record: &Value, event_type: &str, trim: bool) -> Option<String> {
    let primary = if event_type == "task_complete" {
        "/payload/last_agent_message"
    } else {
        "/payload/message"
    };
    let fallback = if event_type == "task_complete" {
        "/payload/message"
    } else {
        "/payload/last_agent_message"
    };

    let text = record
        .pointer(primary)
        .and_then(Value::as_str)
        .or_else(|| record.pointer(fallback).and_then(Value::as_str))
        .map(|text| if trim { text.trim() } else { text })
        .unwrap_or_default();
    (!text.trim().is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("gaal-codex-{unique}-{name}.jsonl"))
    }

    #[test]
    fn snapshot_hints_track_only_local_starts_and_nonempty_malformed_rows() {
        let prefix = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"child\",\"parent_thread_id\":\"parent\",\"subagent_history_start_ordinal\":3}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"parent-turn\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"total_tokens\":17}}}}\n",
            "\nnot-json\n"
        );
        let start = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"local"}});
        let source = format!("{prefix}{start}\n");
        let mut hints = SnapshotHints::default();
        parse_checked_snapshot(source.as_bytes(), Path::new("synthetic"), 0, &mut hints).unwrap();
        assert_eq!(hints.malformed, 1);
        assert_eq!(hints.skipped_fork_baseline_total, Some(17));
        assert_eq!(
            hints.starts,
            vec![(prefix.len() as u64, "local".to_string())]
        );
    }

    #[test]
    fn incremental_parse_keeps_tool_metadata_for_prior_call_ids() {
        let path = temp_path("incremental");
        let call = "{\"timestamp\":\"2026-03-07T10:00:00Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"cargo build\\\"}\",\"call_id\":\"call_1\"}}\n";
        let output = "{\"timestamp\":\"2026-03-07T10:00:01Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"call_1\",\"output\":\"Command failed\\nProcess exited with code 1\"}}\n";
        fs::write(&path, format!("{call}{output}")).unwrap();

        let events = parse_events_from_offset(&path, call.len() as u64).unwrap();
        let _ = fs::remove_file(&path);

        assert_eq!(events.len(), 1);
        match &events[0].kind {
            EventKind::ToolResult {
                tool_use_id,
                tool_name,
                tool_input,
                ..
            } => {
                assert_eq!(tool_use_id, "call_1");
                assert_eq!(tool_name.as_deref(), Some("exec_command"));
                assert_eq!(
                    tool_input
                        .as_ref()
                        .and_then(|value| value.get("cmd"))
                        .and_then(Value::as_str),
                    Some("cargo build")
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn forked_codex_child_skips_inherited_parent_context_before_turn_context() {
        let path = temp_path("forked-child");
        let child_meta = "{\"timestamp\":\"2026-05-05T21:51:57.991Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"child-session\",\"forked_from_id\":\"parent-session\",\"cwd\":\"/repo\",\"cli_version\":\"0.128.0\"}}\n";
        let inherited_parent_meta = "{\"timestamp\":\"2026-05-05T21:51:57.992Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"parent-session\",\"cwd\":\"/repo\",\"cli_version\":\"0.128.0\"}}\n";
        let inherited_user = "{\"timestamp\":\"2026-05-05T21:51:57.993Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"parent prompt copied into child log\"}}\n";
        let inherited_usage = "{\"timestamp\":\"2026-05-05T21:51:57.994Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":116000,\"cached_input_tokens\":114000,\"output_tokens\":1000,\"total_tokens\":117000},\"last_token_usage\":{\"input_tokens\":73000,\"cached_input_tokens\":72000,\"output_tokens\":500,\"total_tokens\":73500}}}}\n";
        let turn_context = "{\"timestamp\":\"2026-05-05T21:51:58.947Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.5\",\"cwd\":\"/repo\"}}\n";
        let repeated_baseline_usage = "{\"timestamp\":\"2026-05-05T21:51:58.947Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":116000,\"cached_input_tokens\":114000,\"output_tokens\":1000,\"total_tokens\":117000},\"last_token_usage\":{\"input_tokens\":73000,\"cached_input_tokens\":72000,\"output_tokens\":500,\"total_tokens\":73500}}}}\n";
        let child_user = "{\"timestamp\":\"2026-05-05T21:51:58.948Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"child-local prompt\"}}\n";
        let child_usage = "{\"timestamp\":\"2026-05-05T21:51:59.253Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":117500,\"cached_input_tokens\":115000,\"output_tokens\":1200,\"total_tokens\":118700},\"last_token_usage\":{\"input_tokens\":1500,\"cached_input_tokens\":1000,\"output_tokens\":200,\"reasoning_output_tokens\":50,\"total_tokens\":1700}}}}\n";
        fs::write(
            &path,
            format!(
                "{child_meta}{inherited_parent_meta}{inherited_user}{inherited_usage}{turn_context}{repeated_baseline_usage}{child_user}{child_usage}"
            ),
        )
        .unwrap();

        let events = parse_events(&path).unwrap();
        let _ = fs::remove_file(&path);

        let user_messages = events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::UserMessage { .. }))
            .count();
        assert_eq!(user_messages, 1);

        let usage = events
            .iter()
            .find_map(|event| {
                if let EventKind::Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_input_tokens,
                    reasoning_tokens,
                    ..
                } = event.kind
                {
                    Some((
                        input_tokens,
                        output_tokens,
                        cache_read_input_tokens,
                        reasoning_tokens,
                    ))
                } else {
                    None
                }
            })
            .expect("child-local usage should be emitted");
        assert_eq!(usage, (500, 200, 1000, 50));

        let model = events.iter().find_map(|event| {
            if let EventKind::Meta { model, .. } = &event.kind {
                model.clone()
            } else {
                None
            }
        });
        assert_eq!(model.as_deref(), Some("gpt-5.5"));
    }

    #[test]
    fn codex_child_uses_thread_spawn_parent_when_forked_from_id_missing() {
        let path = temp_path("thread-spawn-child");
        let meta = "{\"timestamp\":\"2026-05-25T11:51:13.000Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"child-session\",\"thread_source\":\"subagent\",\"agent_role\":\"explorer\",\"agent_nickname\":\"Copernicus\",\"cwd\":\"/repo\",\"source\":{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"parent-session\",\"agent_role\":\"explorer\",\"agent_nickname\":\"Copernicus\"}}}}}\n";
        let turn_context = "{\"timestamp\":\"2026-05-25T11:51:14.000Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.5\",\"cwd\":\"/repo\"}}\n";
        let child_user = "{\"timestamp\":\"2026-05-25T11:51:15.000Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"child-local prompt\"}}\n";
        fs::write(&path, format!("{meta}{turn_context}{child_user}")).unwrap();

        let events = parse_events(&path).unwrap();
        let _ = fs::remove_file(&path);

        let meta = events
            .iter()
            .find_map(|event| {
                if let EventKind::Meta {
                    forked_from_id,
                    agent_role,
                    agent_nickname,
                    ..
                } = &event.kind
                {
                    Some((
                        forked_from_id.clone(),
                        agent_role.clone(),
                        agent_nickname.clone(),
                    ))
                } else {
                    None
                }
            })
            .expect("session meta should be emitted");

        assert_eq!(meta.0.as_deref(), Some("parent-session"));
        assert_eq!(meta.1.as_deref(), Some("explorer"));
        assert_eq!(meta.2.as_deref(), Some("Copernicus"));
    }
}
