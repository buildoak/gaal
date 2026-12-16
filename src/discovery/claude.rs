use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Result;

use crate::discovery::discover::{read_head_lines, DiscoveredSession};
use crate::parser::claude::ClaudeHeader;
use crate::parser::types::Engine;

const HEAD_LINES: usize = 30;

/// Use the selected Claude profile consistently. An explicitly empty or
/// missing profile is never permission to scan the default projects tree.
pub(crate) fn projects_root() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return (!path.is_empty()).then(|| PathBuf::from(path).join("projects"));
    }
    dirs::home_dir().map(|home| home.join(".claude/projects"))
}

/// Discover Claude session JSONL files from the selected projects tree.
///
/// When `newer_than` is set, sessions whose on-disk mtime is older than the
/// cutoff are skipped before any head-read or JSON parsing.  This keeps the
/// incremental-backfill hot path off quiet sessions.
pub fn discover_claude_sessions(newer_than: Option<SystemTime>) -> Result<Vec<DiscoveredSession>> {
    let Some(root) = projects_root() else {
        return Ok(Vec::new());
    };
    if !root.exists() {
        return Ok(Vec::new());
    }

    let mut sessions = Vec::new();
    for path in collect_project_jsonl_files(&root) {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }

        // mtime gate: skip quiet sessions before any expensive work
        // (head read, JSON parse, DB lookup).
        if let Some(cutoff) = newer_than {
            if meta.modified().ok().is_some_and(|m| m < cutoff) {
                continue;
            }
        }

        let head = read_head_lines(&path, HEAD_LINES);
        let mut header = ClaudeHeader::default();
        for line in head {
            if let Ok(record) = serde_json::from_str(&line) {
                header.observe(&record);
            }
            if header.session_id.is_some()
                && header.model.is_some()
                && header.cwd.is_some()
                && header.started_at.is_some()
            {
                break;
            }
        }
        let fallback_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();

        let raw_id = header.session_id.unwrap_or(fallback_id);
        let short_id: String = raw_id.chars().take(8).collect();

        sessions.push(DiscoveredSession {
            id: short_id,
            engine: Engine::Claude,
            path,
            model: header.model,
            cwd: header.cwd,
            started_at: header.started_at,
            forked_from_id: None,
            file_size: meta.len(),
        });
    }

    Ok(sessions)
}

fn collect_project_jsonl_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(project_dirs) = fs::read_dir(root) else {
        return files;
    };

    for project_entry in project_dirs.flatten() {
        let Ok(ft) = project_entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let project_path = project_entry.path();
        let Ok(entries) = fs::read_dir(&project_path) else {
            continue;
        };

        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }

            let path = entry.path();
            let is_jsonl = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false);

            if is_jsonl {
                // Skip agent-*.jsonl — subagents are indexed via index_subagents()
                let dominated_by_parent = entry
                    .file_name()
                    .to_str()
                    .map(|n| n.starts_with("agent-"))
                    .unwrap_or(false);
                if !dominated_by_parent {
                    files.push(path);
                }
            }
        }
    }

    files
}
