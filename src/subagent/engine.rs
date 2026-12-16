use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::discovery::{collect_for_parent, related_ids};
use super::parent_parser::{
    extract_codex_spawn_summaries, extract_subagent_summaries, SubagentMeta,
};

#[derive(Debug, Clone)]
pub struct SubagentSummary {
    pub meta: SubagentMeta,
    pub jsonl_path: Option<PathBuf>,
    pub has_jsonl: bool,
}

pub fn get_subagent_summaries(
    parent_jsonl: &Path,
    session_dir: &Path,
) -> Result<Vec<SubagentSummary>> {
    let parent_path = parent_jsonl.to_string_lossy();
    let is_codex_parent = parent_path.contains("/.codex/")
        || crate::discovery::codex::rollout_uuid(parent_jsonl).is_some()
        || crate::discovery::codex::codex_home().is_some_and(|root| parent_jsonl.starts_with(root));
    let metas = if is_codex_parent {
        extract_codex_spawn_summaries(parent_jsonl)?
    } else {
        extract_subagent_summaries(parent_jsonl)?
    };
    if metas.is_empty() {
        return Ok(Vec::new());
    }

    if is_codex_parent {
        return Ok(metas
            .into_iter()
            .map(|meta| SubagentSummary {
                meta,
                jsonl_path: None,
                has_jsonl: false,
            })
            .collect());
    }

    // Indexing receives the session directory, while ls and inspect pass
    // its project. For native UUID filenames the parent path is authoritative.
    let native = parent_jsonl.with_extension("");
    let dir = if parent_jsonl
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(crate::util::is_uuid)
    {
        &native
    } else {
        session_dir
    };
    let ids: HashSet<_> = metas.iter().map(|m| agent_id(&m.agent_id)).collect();
    let files = collect_for_parent(dir, Some(&ids));
    let paths: Vec<_> = metas
        .iter()
        .map(|meta| {
            let id = agent_id(&meta.agent_id);
            if let Some(exact) = files.iter().find(|f| f.agent_id == id) {
                return Some(exact.path.clone());
            }
            // A prefix must identify one file, and that file must identify one
            // parent result. Never choose whichever sibling the filesystem listed first.
            let mut candidates = files.iter().filter(|f| related_ids(id, &f.agent_id));
            let file = candidates.next()?;
            if candidates.next().is_some()
                || ids
                    .iter()
                    .any(|other| *other != id && related_ids(other, &file.agent_id))
            {
                return None;
            }
            Some(file.path.clone())
        })
        .collect();
    Ok(metas
        .into_iter()
        .zip(paths)
        .map(|(meta, jsonl_path)| SubagentSummary {
            meta,
            has_jsonl: jsonl_path.is_some(),
            jsonl_path,
        })
        .collect())
}

fn agent_id(value: &str) -> &str {
    value.strip_prefix("agent-").unwrap_or(value)
}
