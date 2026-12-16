use serde_json::Value;

use super::types::CodexTurn;
use crate::model::fact::ExecutionMeta;

#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub timestamp: Option<String>,
    pub kind: EventKind,
}

#[derive(Debug, Clone)]
pub enum EventKind {
    Meta {
        session_id: Option<String>,
        model: Option<String>,
        cwd: Option<String>,
        version: Option<String>,
        forked_from_id: Option<String>,
        agent_role: Option<String>,
        agent_nickname: Option<String>,
    },
    UserMessage {
        content: Vec<ContentBlock>,
    },
    AssistantMessage {
        content: Vec<ContentBlock>,
        model: Option<String>,
        stop_reason: Option<String>,
    },
    /// An explicit provider failure, independent of any tool call. The source
    /// adapter supplies a short diagnostic without raw request or response data.
    ProviderError {
        message: String,
    },
    /// Native turn start or metadata update, independent of prompt counting.
    CodexTurn(CodexTurn),
    /// One observed process, distinct from its outer tool invocation.
    CommandExecution {
        command: String,
        exit_code: Option<i32>,
        execution: ExecutionMeta,
    },
    /// Path-only file or child-session evidence, not a new tool invocation.
    /// The optional native turn ID can precede the currently active task.
    ObservedTool(ToolUseEvent, Option<String>),
    /// A tool call whose evidence is supplied by a matching native item.
    ToolCallMirror,
    ToolUse(ToolUseEvent),
    ToolResult {
        tool_use_id: String,
        content: Option<String>,
        is_error: bool,
        tool_name: Option<String>,
        tool_input: Option<Value>,
    },
    Usage {
        input_tokens: i64,
        output_tokens: i64,
        cache_read_input_tokens: i64,
        cache_creation_input_tokens: i64,
        reasoning_tokens: i64,
        dedup_key: Option<String>,
    },
    SubagentProgress {
        agent_id: String,
        prompt: String,
        message: Option<Value>,
        timestamp: Option<String>,
        total_tokens: Option<i64>,
        total_duration_ms: Option<i64>,
        total_tool_use_count: Option<i64>,
    },
    SubagentCompletion {
        tool_use_id: String,
        result: Option<String>,
    },
    Summary {
        text: String,
    },
    StopSignal {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct ToolUseEvent {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone)]
pub enum ContentBlock {
    Text(String),
    Thinking,
    ToolUse(ToolUseEvent),
    ToolResult {
        tool_use_id: String,
        content: String,
    },
}
