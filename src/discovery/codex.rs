use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::discovery::DiscoveredSession;
use crate::parser::types::Engine;
use crate::source::{is_compressed, open_jsonl};

const HEAD_LINES: usize = 30;
// A copied parent history or inline image can be much larger than the metadata.
// Keep discovery bounded. Full parsing always reads the entire stream.
pub(crate) const HEAD_BYTES: u64 = 1024 * 1024;

/// Resolve the active Codex data root without consulting the CLI or its state DB.
pub fn codex_home() -> Option<PathBuf> {
    match std::env::var_os("CODEX_HOME").filter(|s| !s.is_empty()) {
        Some(path) => std::path::absolute(path).ok(),
        None => dirs::home_dir().map(|home| home.join(".codex")),
    }
}

/// Return the full native UUID in a standard rollout filename, ignoring storage
/// format. Eight-character display IDs are insufficient to resolve a moved file.
pub fn rollout_uuid(path: &Path) -> Option<&str> {
    let name = rollout_stem(path)?;
    let (prefix, uuid) = name.split_at_checked(name.len().checked_sub(36)?)?;
    if !prefix.ends_with('-') {
        return None;
    }
    uuid.bytes()
        .enumerate()
        .all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
        .then_some(uuid)
}

fn rollout_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))?;
    stem.starts_with("rollout-").then_some(stem)
}

/// Recover an indexed source that Codex has since compressed, archived or
/// restored. Only probe the exact basename beside the old path and within the
/// same Codex tree. Never search by suffix alone or scan across user profiles.
pub fn resolve_rollout_path(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    rollout_uuid(path)?;
    let stem = rollout_stem(path)?;
    let sibling = if is_compressed(path) {
        path.with_extension("")
    } else {
        path.with_extension("jsonl.zst")
    };
    if regular_file(&sibling) {
        return Some(sibling);
    }

    let root = path.parent()?.ancestors().find(|dir| {
        dir.file_name()
            .is_some_and(|name| name == "sessions" || name == "archived_sessions")
    })?;
    let home = root.parent()?;
    let alternate = if root.ends_with("sessions") {
        home.join("archived_sessions")
    } else {
        let date = stem.strip_prefix("rollout-")?.get(..10)?;
        let day = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
        home.join("sessions")
            .join(day.format("%Y/%m/%d").to_string())
    };
    ["jsonl", "jsonl.zst"]
        .into_iter()
        .map(|ext| alternate.join(format!("{stem}.{ext}")))
        .find(|candidate| regular_file(candidate))
}

fn regular_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}

/// Discover Codex rollout files from both active and archived sessions. A
/// compression or archive move may preserve the old mtime. On Unix the metadata
/// change time also lets the incremental scan notice that transition.
pub fn discover_codex_sessions(newer_than: Option<SystemTime>) -> Result<Vec<DiscoveredSession>> {
    let Some(home) = codex_home() else {
        return Ok(Vec::new());
    };
    discover_in(&home, newer_than)
}

fn discover_in(home: &Path, newer_than: Option<SystemTime>) -> Result<Vec<DiscoveredSession>> {
    let mut sessions = Vec::new();
    let mut selected = HashSet::new();
    for folder in ["sessions", "archived_sessions"] {
        let mut paths = collect_rollouts(&home.join(folder))?;
        // A live rollout beats an archived copy. Within a tree prefer plain
        // over compressed during the brief overlap when packaging a rollout.
        // Apply this before the cutoff so a new mirror cannot replace an
        // authoritative but quiet source. Distinct full UUIDs always survive.
        paths.sort_unstable_by(|a, b| {
            is_compressed(a)
                .cmp(&is_compressed(b))
                .then_with(|| a.cmp(b))
        });
        for path in paths {
            let meta = match path.symlink_metadata() {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("cannot stat rollout {}", path.display()))
                }
            };
            if let Some(uuid) = rollout_uuid(&path) {
                if !selected.insert(uuid.to_ascii_lowercase()) {
                    continue;
                }
            }
            if newer_than.is_some_and(|cutoff| !changed_since(&meta, cutoff)) {
                continue;
            }

            let head = read_codex_head(&path);
            let Some(id) = head.id.as_deref().or_else(|| rollout_stem(&path)) else {
                continue;
            };
            sessions.push(DiscoveredSession {
                id: truncate_codex_id(id),
                engine: Engine::Codex,
                path,
                model: head.model,
                cwd: head.cwd,
                started_at: head.started_at,
                forked_from_id: head.forked_from_id,
                file_size: meta.len(),
            });
        }
    }
    Ok(sessions)
}

fn changed_since(meta: &fs::Metadata, cutoff: SystemTime) -> bool {
    if meta.modified().map_or(true, |time| time >= cutoff) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        use std::time::UNIX_EPOCH;
        let Ok(bound) = cutoff.duration_since(UNIX_EPOCH) else {
            return true;
        };
        (meta.ctime(), meta.ctime_nsec())
            >= (bound.as_secs() as i64, i64::from(bound.subsec_nanos()))
    }
    #[cfg(not(unix))]
    {
        meta.created().is_ok_and(|time| time >= cutoff)
    }
}

fn collect_rollouts(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("cannot scan {}", dir.display())),
        };
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() && rollout_stem(&entry.path()).is_some() {
                out.push(entry.path());
            }
        }
    }
    Ok(out)
}

/// Bounded discovery hints. Never treat absent metadata as a full parse.
#[derive(Default)]
pub(crate) struct CodexHead {
    pub(crate) id: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) started_at: Option<String>,
    pub(crate) forked_from_id: Option<String>,
}

pub(crate) fn read_codex_head(path: &Path) -> CodexHead {
    // A broken source is still a discovery candidate. Full parsing reports
    // decoder or I/O errors per session, leaving unrelated sources usable.
    let Ok(reader) = open_jsonl(path) else {
        return CodexHead::default();
    };
    parse_codex_head(reader)
}

fn parse_codex_head(reader: impl BufRead) -> CodexHead {
    let mut head = CodexHead::default();
    let mut scope = crate::parser::codex::CodexScope::default();
    let mut history_start = 0;
    for line in reader
        .take(HEAD_BYTES)
        .split(b'\n')
        .take(HEAD_LINES)
        .map_while(Result::ok)
    {
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let kind = record["type"].as_str();
        if !scope.accepts(&record) {
            // A second header confirms the prefix belongs to a parent.
            // Avoid decoding it when it fills the whole discovery budget.
            if kind == Some("session_meta") && history_start >= HEAD_LINES as u64 {
                break;
            }
            continue;
        }

        let payload = &record["payload"];
        if head.started_at.is_none() {
            head.started_at = payload["timestamp"]
                .as_str()
                .or_else(|| record["timestamp"].as_str())
                .map(str::to_owned);
        }
        match kind {
            Some("session_meta") => {
                history_start = payload["subagent_history_start_ordinal"]
                    .as_u64()
                    .unwrap_or_default();
                head.id = payload["id"]
                    .as_str()
                    .or_else(|| payload["session_id"].as_str())
                    .or_else(|| record["session_id"].as_str())
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                head.forked_from_id = crate::parser::codex::parent_id(payload);
            }
            Some("turn_context") => {}
            _ => continue,
        }
        if head.cwd.is_none() {
            head.cwd = payload["cwd"]
                .as_str()
                .or_else(|| record["cwd"].as_str())
                .map(str::to_owned);
        }
        if head.model.is_none() {
            head.model = payload["model"].as_str().map(str::to_owned);
        }
        if head.id.is_some()
            && head.model.is_some()
            && head.cwd.is_some()
            && head.started_at.is_some()
        {
            break;
        }
    }
    head
}

/// Codex UUIDv7 identifiers share timestamp prefixes. Use their last eight
/// characters as the historical display key and keep full identity for moves.
pub fn truncate_codex_id(raw: &str) -> String {
    let hex: String = raw.chars().filter(|c| *c != '-').collect();
    let skip = hex.chars().count().saturating_sub(8);
    hex.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_context_never_supplies_child_identity_or_model() {
        let prefix = r#"{"type":"session_meta","payload":{"id":"child","subagent_history_start_ordinal":3,"source":{"subagent":{"thread_spawn":{"parent_thread_id":"root"}}}}}
{"type":"session_meta","payload":{"id":"root","cwd":"/root"}}
{"type":"turn_context","payload":{"model":"inherited"}}
"#;
        let head = parse_codex_head(prefix.as_bytes());
        assert_eq!(head.id.as_deref(), Some("child"));
        assert_eq!(head.forked_from_id.as_deref(), Some("root"));
        assert!(head.model.is_none());
        assert!(head.cwd.is_none());
        let own = r#"{"type":"turn_context","payload":{"model":"own","cwd":"/child"}}"#;
        let head = parse_codex_head(format!("{prefix}{own}").as_bytes());
        assert_eq!(head.model.as_deref(), Some("own"));
        assert_eq!(head.cwd.as_deref(), Some("/child"));
    }

    #[test]
    fn legacy_eof_marker_hides_only_older_context() {
        let body = r#"{"type":"session_meta","payload":{"id":"019f0000-0010-7000-8000-000000000011","parent_thread_id":"root","subagent_history_start_ordinal":4}}
{"type":"turn_context","payload":{"turn_id":"019f0000-0000-7000-8000-000000000021","model":"inherited"}}
{"type":"event_msg","payload":{"type":"task_started","turn_id":"019f0000-0020-7000-8000-000000000022"}}
{"type":"turn_context","payload":{"model":"own"}}
"#;
        let head = parse_codex_head(body.as_bytes());
        assert_eq!(head.model.as_deref(), Some("own"));
    }

    #[test]
    fn head_probe_is_byte_bounded_even_without_newlines() {
        let mut data = std::io::Cursor::new(vec![b'a'; HEAD_BYTES as usize + 10]);
        let head = parse_codex_head(&mut data);
        assert!(head.id.is_none());
        assert_eq!(data.position(), HEAD_BYTES);
    }
}
