use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::util::is_uuid;

#[derive(Debug, Clone)]
pub struct SubagentFile {
    pub agent_id: String,
    pub path: PathBuf,
    pub parent_session_dir: PathBuf,
    pub file_size: u64,
}

fn agent_name(path: &Path) -> Option<&str> {
    let id = path
        .file_name()?
        .to_str()?
        .strip_prefix("agent-")?
        .strip_suffix(".jsonl")?;
    (id.as_bytes().first()?.is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    .then_some(id)
}

fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn nested_files(session_dir: &Path) -> Vec<SubagentFile> {
    let dir = session_dir.join("subagents");
    if !real_dir(session_dir) || !real_dir(&dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let agent_id = agent_name(&path)?.to_owned();
            let meta = fs::symlink_metadata(&path).ok()?;
            meta.is_file().then(|| SubagentFile {
                agent_id,
                path,
                parent_session_dir: session_dir.to_path_buf(),
                file_size: meta.len(),
            })
        })
        .collect()
}

// Older Claude clients kept a child beside the parent JSONL. The filename
// alone cannot establish parentage. Require the native identity fields,
// allowing them to arrive on separate header rows. Bound malformed input.
fn flat_child(path: &Path, id: &str) -> Option<SubagentFile> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let reader = BufReader::new(fs::File::open(path).ok()?.take(1024 * 1024));
    let mut parent_uuid = None;
    let mut agent = false;
    let mut sidechain = false;
    for line in reader.lines().take(30) {
        let line = line.ok()?;
        if line.trim().is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(&line).ok()?;
        if let Some(field) = record.get("agentId") {
            let value = field.as_str()?;
            if value != id && value.strip_prefix("agent-") != Some(id) {
                return None;
            }
            agent = true;
        }
        if let Some(field) = record.get("isSidechain") {
            if field.as_bool() != Some(true) {
                return None;
            }
            sidechain = true;
        }
        if let Some(field) = record.get("sessionId") {
            let uuid = field.as_str()?;
            if !is_uuid(uuid) || parent_uuid.as_deref().is_some_and(|old| old != uuid) {
                return None;
            }
            parent_uuid = Some(uuid.to_owned());
        }
        if let Some(uuid) = parent_uuid.as_deref().filter(|_| agent && sidechain) {
            let parent_session_dir = path.parent()?.join(uuid);
            let parent = parent_session_dir.with_extension("jsonl");
            if !fs::symlink_metadata(parent).ok()?.is_file() {
                return None;
            }
            return Some(SubagentFile {
                agent_id: id.to_owned(),
                path: path.to_owned(),
                parent_session_dir,
                file_size: meta.len(),
            });
        }
    }
    None
}

pub(crate) fn verified_flat_parent(path: &Path) -> Option<PathBuf> {
    let child = flat_child(path, agent_name(path)?)?;
    Some(child.parent_session_dir.with_extension("jsonl"))
}

pub(super) fn related_ids(left: &str, right: &str) -> bool {
    !left.is_empty() && !right.is_empty() && (left.starts_with(right) || right.starts_with(left))
}

/// Scan a parent directory for nested children and verified flat siblings.
pub fn collect_subagent_files(session_dir: &Path) -> Vec<SubagentFile> {
    collect_for_parent(session_dir, None)
}

pub(super) fn collect_for_parent(
    session_dir: &Path,
    wanted: Option<&HashSet<&str>>,
) -> Vec<SubagentFile> {
    let mut files = nested_files(session_dir);
    if !session_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_uuid)
        || wanted.is_some_and(|ids| ids.iter().all(|id| files.iter().any(|f| f.agent_id == *id)))
    {
        return files;
    }
    let Some(project) = session_dir.parent().filter(|p| real_dir(p)) else {
        return files;
    };
    let Ok(entries) = fs::read_dir(project) else {
        return files;
    };
    // Opening every sidechain for every parent is quadratic on old archives.
    // Probe only plausible filenames and never replace a nested exact match.
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = agent_name(&path) else {
            continue;
        };
        if wanted.is_some_and(|ids| !ids.iter().any(|query| related_ids(id, query)))
            || files.iter().any(|f| f.agent_id == id)
        {
            continue;
        }
        if let Some(file) = flat_child(&path, id).filter(|f| f.parent_session_dir == session_dir) {
            files.push(file);
        }
    }
    files
}

/// Visit every project once. A nested file takes precedence over an older
/// copy only when both the complete parent path and agent ID agree.
pub fn collect_all_subagent_files(projects_root: &Path) -> Vec<SubagentFile> {
    let Ok(projects) = fs::read_dir(projects_root) else {
        return Vec::new();
    };
    let mut files = BTreeMap::new();
    for project in projects.flatten() {
        if !project.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(project.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if entry.file_name().to_str().is_some_and(is_uuid) {
                    for child in nested_files(&path) {
                        files.insert((path.clone(), child.agent_id.clone()), child);
                    }
                }
            } else if let Some(child) = agent_name(&path).and_then(|id| flat_child(&path, id)) {
                files
                    .entry((child.parent_session_dir.clone(), child.agent_id.clone()))
                    .or_insert(child);
            }
        }
    }
    files.into_values().collect()
}
