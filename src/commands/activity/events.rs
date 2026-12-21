use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::QueryWindow;
use crate::commands::inspect::resolve_one;
use crate::db::{open_db_readonly, queries::codex_thread_id};
use crate::error::GaalError;
use crate::output::json::print_json;
use crate::parser::codex::{
    parse_conversation_snapshot, parse_conversation_time, ConversationMessage,
};
use crate::source::{current_path, is_compressed, jsonl_reader};

#[derive(Clone, Copy, Debug, clap::ValueEnum, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum EventView {
    /// All messages with source phase, status and native turn ID.
    All,
    /// Only explicit assistant final answers.
    Finals,
    /// User messages and explicit finals in source order, including steering.
    Dialogue,
}

impl EventView {
    fn accepts(self, m: &ConversationMessage) -> bool {
        match self {
            Self::All => true,
            Self::Finals => m.is_final(),
            Self::Dialogue => m.role != "assistant" || m.is_final(),
        }
    }
}

#[derive(Serialize)]
struct ActivityEvents {
    schema: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    view: Option<EventView>,
    session_id: String,
    thread_id: String,
    engine: &'static str,
    source_path: PathBuf,
    query_window: QueryWindow,
    events: Vec<ConversationMessage>,
}

pub fn run(
    session: Option<String>,
    since: String,
    before: Option<String>,
    include_tasks: bool,
) -> Result<(), GaalError> {
    run_view(session, since, before, include_tasks, None)
}

pub fn run_view(
    session: Option<String>,
    since: String,
    before: Option<String>,
    include_tasks: bool,
    view: Option<EventView>,
) -> Result<(), GaalError> {
    if include_tasks && view == Some(EventView::Finals) {
        return Err(GaalError::ParseError(
            "activity --events --view finals excludes --include-tasks".into(),
        ));
    }
    let Some(id) = session.as_deref().filter(|id| *id != "latest") else {
        return Err(GaalError::ParseError(
            "activity --events needs a specific Codex session reference".to_string(),
        ));
    };
    let before = before.unwrap_or_default();
    let since_time = parse_conversation_time(&since).ok_or_else(|| invalid_bound("--since"))?;
    let before_time = parse_conversation_time(&before).ok_or_else(|| invalid_bound("--before"))?;
    if since_time >= before_time {
        return Err(GaalError::ParseError(
            "activity --events requires --since earlier than --before".to_string(),
        ));
    }

    let mut conn = open_db_readonly()?;
    let tx = conn.transaction()?;
    let session = resolve_one(&tx, id)?;
    if session.engine != "codex" {
        return Err(GaalError::ParseError(
            "activity --events supports only Codex sessions".to_string(),
        ));
    }
    let indexed_path = Path::new(&session.jsonl_path);
    let thread_id = codex_thread_id(&tx, &session.id, indexed_path)?
        .filter(|id| crate::util::is_uuid(id))
        .ok_or_else(|| {
            GaalError::ParseError("the indexed Codex thread has no full native UUID".to_string())
        })?;
    tx.commit()?;

    let source_path = std::path::absolute(current_path("codex", &session.jsonl_path))?;
    if crate::discovery::codex::rollout_uuid(&source_path)
        .is_some_and(|id| !id.eq_ignore_ascii_case(&thread_id))
    {
        return Err(GaalError::ParseError(
            "Codex source filename does not match its indexed thread identity".to_string(),
        ));
    }
    let indexed_size = (!is_compressed(indexed_path))
        .then(|| u64::try_from(session.last_indexed_offset).ok())
        .flatten();
    let mut events = Vec::new();
    let mut invalid_timestamp = false;
    read_source(
        &source_path,
        &thread_id,
        indexed_size,
        include_tasks,
        |mut message| {
            // The strict reader validates every message, even outside this view.
            if view.is_some_and(|v| !v.accepts(&message)) {
                return;
            }
            let Some(instant) = parse_conversation_time(&message.ts) else {
                invalid_timestamp = true;
                return;
            };
            if since_time <= instant && instant < before_time {
                if view.is_none() {
                    message.evidence = None;
                }
                events.push(message);
            }
        },
    )?;
    if std::path::absolute(current_path("codex", &session.jsonl_path))? != source_path {
        return Err(changed_source());
    }

    if invalid_timestamp {
        return Err(GaalError::ParseError(
            "missing or invalid Codex message timestamp".into(),
        ));
    }
    print_json(&ActivityEvents {
        schema: if view.is_some() {
            "gaal.activity.events.v2"
        } else {
            "gaal.activity.events.v1"
        },
        view,
        session_id: session.id,
        thread_id,
        engine: "codex",
        source_path,
        query_window: QueryWindow {
            since,
            before,
            semantics: "[since,before)",
        },
        events,
    })?;
    Ok(())
}

fn invalid_bound(flag: &str) -> GaalError {
    GaalError::ParseError(format!(
        "activity --events needs an explicit RFC3339 timestamp with a timezone for {flag}"
    ))
}

fn changed_source() -> GaalError {
    GaalError::ParseError("Codex source changed while reading. Retry the same window.".to_string())
}

fn read_source(
    path: &Path,
    thread: &str,
    indexed_size: Option<u64>,
    include_tasks: bool,
    emit: impl FnMut(ConversationMessage),
) -> Result<(), GaalError> {
    let initial = fs::metadata(path)?;
    if !initial.is_file() {
        return Err(GaalError::ParseError(
            "activity --events needs a regular Codex rollout file".to_string(),
        ));
    }
    if !is_compressed(path) && indexed_size.is_some_and(|size| initial.len() < size) {
        return Err(GaalError::ParseError(
            "Codex source is shorter than its indexed prefix".to_string(),
        ));
    }
    let file = File::open(path)?;
    if !same_source(&initial, &file.metadata()?)? {
        return Err(changed_source());
    }
    let mut bounded = (&file).take(initial.len());
    let parsed = jsonl_reader(&mut bounded, path)
        .map_err(anyhow::Error::from)
        .and_then(|reader| parse_conversation_snapshot(reader, path, thread, include_tasks, emit));
    let current = fs::metadata(path).map_err(|_| changed_source())?;
    if !same_source(&initial, &file.metadata()?)? || !same_source(&initial, &current)? {
        return Err(changed_source());
    }
    parsed.map_err(|err| GaalError::ParseError(format!("{err:#}")))?;
    if bounded.limit() != 0 {
        return Err(changed_source());
    }
    Ok(())
}

fn same_source(initial: &Metadata, current: &Metadata) -> std::io::Result<bool> {
    let unchanged = current.is_file()
        && initial.len() == current.len()
        && initial.modified()? == current.modified()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(unchanged
            && initial.dev() == current.dev()
            && initial.ino() == current.ino()
            && initial.ctime() == current.ctime()
            && initial.ctime_nsec() == current.ctime_nsec())
    }
    #[cfg(not(unix))]
    Ok(unchanged && initial.created().ok() == current.created().ok())
}
