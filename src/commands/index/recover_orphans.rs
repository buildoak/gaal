//! `gaal index recover-orphans` — recover subagent JSONL files orphaned by CC's 30-day cleanup.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use rusqlite::named_params;
use serde_json::json;

use crate::db::queries::{add_tag, get_session, insert_facts_batch, upsert_session, SessionRow};
use crate::db::{open_db, open_preview_db};
use crate::error::GaalError;
use crate::output::json::print_json;
use crate::parser::parse_session;
use crate::subagent::collect_all_subagent_files;

use super::{file_len_i64, normalize_facts, resolve_subagent_session_id, EPOCH_RFC3339};

/// Arguments for `gaal index recover-orphans`.
#[derive(Debug, Clone)]
pub struct RecoverOrphansArgs {
    /// Preview mode — report findings without DB writes.
    pub dry_run: bool,
}

fn matching_parent(
    conn: &rusqlite::Connection,
    row: &SessionRow,
    parent_uuid: &str,
) -> Result<bool, GaalError> {
    if row.engine != "claude" || row.parent_id.is_some() || row.session_type == "subagent" {
        return Ok(false);
    }
    if row.jsonl_path == "(recovered)"
        || std::path::Path::new(&row.jsonl_path)
            .file_stem()
            .and_then(|s| s.to_str())
            == Some(parent_uuid)
    {
        return Ok(true);
    }
    // Early imports created a local handoff stub instead of a source path.
    // Accept only that exact format, with a corroborating saved handoff and
    // no indexed conversation of its own. Preserve its original metadata.
    if row.jsonl_path != format!("eywa://{}", row.id)
        || row.total_turns != 0
        || row.total_tools != 0
        || row.last_indexed_offset != 0
    {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM handoffs WHERE session_id=?1)",
        [&row.id],
        |r| r.get(0),
    )?)
}

/// Run `gaal index recover-orphans`.
pub fn run_recover_orphans(args: RecoverOrphansArgs) -> Result<(), GaalError> {
    let claude_projects_root = crate::discovery::claude::projects_root()
        .ok_or_else(|| GaalError::Internal("Claude profile directory unavailable".to_string()))?;
    let subagent_files = collect_all_subagent_files(&claude_projects_root);

    let mut seen_paths = HashSet::new();
    let mut deduped_files = Vec::new();
    for subagent_file in subagent_files {
        let canonical_path = match fs::canonicalize(&subagent_file.path) {
            Ok(path) => path,
            Err(err) => {
                eprintln!(
                    "recover-orphans warning: failed to canonicalize {}: {}",
                    subagent_file.path.display(),
                    err
                );
                continue;
            }
        };

        if !seen_paths.insert(canonical_path.clone()) {
            continue;
        }

        deduped_files.push((subagent_file, canonical_path));
    }

    // Include already linked siblings. A new child with a colliding parent
    // prefix must not inherit an old placeholder's unrelated children.
    let mut parents = HashMap::new();
    let mut ambiguous = HashSet::new();
    for (file, _) in &deduped_files {
        let Some(parent) = file.parent_session_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let prefix = parent.chars().take(8).collect::<String>();
        if parents
            .insert(prefix.clone(), parent)
            .is_some_and(|prior| prior != parent)
        {
            ambiguous.insert(prefix);
        }
    }
    let mut conn = if args.dry_run {
        open_preview_db()?
    } else {
        open_db()?
    };
    let mut orphan_groups: HashMap<String, Vec<(crate::subagent::SubagentFile, PathBuf)>> =
        HashMap::new();

    {
        // A read-only preview may be looking at a database with no path index.
        // One scan works there too, without migrating the live store.
        let mut stmt = conn.prepare(
            "SELECT jsonl_path FROM sessions WHERE engine='claude'
            AND session_type='subagent' AND parent_id IS NOT NULL",
        )?;
        let linked: HashSet<PathBuf> = stmt
            .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?
            .collect::<Result<_, _>>()?;

        for (subagent_file, canonical_path) in deduped_files {
            let Some(parent_uuid) = subagent_file
                .parent_session_dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
            else {
                eprintln!(
                    "recover-orphans warning: missing parent UUID for {}",
                    canonical_path.display()
                );
                continue;
            };

            if linked.contains(&canonical_path) {
                continue;
            }

            orphan_groups
                .entry(parent_uuid)
                .or_default()
                .push((subagent_file, canonical_path));
        }
    }

    let orphan_files = orphan_groups.values().map(Vec::len).sum::<usize>();
    let parent_groups = orphan_groups.len();

    if args.dry_run {
        eprintln!(
            "recover-orphans dry-run: found {} orphan files across {} parent groups",
            orphan_files, parent_groups
        );
        let payload = json!({
            "orphan_files": orphan_files,
            "parent_groups": parent_groups,
            "dry_run": true
        });
        return print_json(&payload).map_err(GaalError::from);
    }

    let total = orphan_files;
    let mut processed = 0usize;
    let mut ghosts_created = 0usize;
    let mut subagents_indexed = 0usize;
    let mut errors = 0usize;
    let mut parent_ids = orphan_groups.keys().cloned().collect::<Vec<_>>();
    parent_ids.sort();

    for parent_uuid in parent_ids {
        let Some(group) = orphan_groups.get(&parent_uuid) else {
            continue;
        };
        let parent_short_id: String = parent_uuid.chars().take(8).collect();
        if parent_short_id.is_empty() {
            errors += group.len();
            eprintln!("recover-orphans warning: invalid parent UUID {parent_uuid}");
            continue;
        }

        let native_path = group[0].0.parent_session_dir.with_extension("jsonl");
        let natural_key = parent_short_id;
        let parent_short_id = super::claude_parent_key(&conn, &natural_key, &native_path)?;
        let parent_exists = get_session(&conn, &parent_short_id)?;
        let unrelated = match parent_exists.as_ref() {
            Some(row) => !matching_parent(&conn, row, &parent_uuid)?,
            None => false,
        };
        if unrelated
            || ambiguous.contains(&natural_key)
            || (parent_exists.is_none() && super::session_name_taken(&conn, &parent_short_id)?)
        {
            errors += group.len();
            eprintln!("recover-orphans warning: conflicting parent identity {parent_short_id}");
            continue;
        }
        if parent_exists.is_none() {
            let mut ghost_cwd = None;
            let mut ghost_started_at: Option<String> = None;

            for (_, canonical_path) in group {
                match parse_session(canonical_path) {
                    Ok(parsed) => {
                        let candidate_started_at = if parsed.meta.started_at == EPOCH_RFC3339 {
                            None
                        } else {
                            Some(parsed.meta.started_at.clone())
                        };
                        let replace = match (&ghost_started_at, &candidate_started_at) {
                            (None, Some(_)) => true,
                            (None, None) => ghost_cwd.is_none(),
                            (Some(current), Some(candidate)) => candidate < current,
                            _ => false,
                        };
                        if replace {
                            ghost_cwd = parsed.meta.cwd.clone();
                            ghost_started_at =
                                Some(candidate_started_at.unwrap_or(parsed.meta.started_at));
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "recover-orphans warning: failed to parse {} while creating ghost {}: {}",
                            canonical_path.display(),
                            parent_short_id,
                            err
                        );
                    }
                }
            }

            let Some(started_at) = ghost_started_at else {
                errors += group.len();
                eprintln!(
                    "recover-orphans warning: no parseable subagents for ghost parent {}",
                    parent_short_id
                );
                continue;
            };

            let ghost = SessionRow {
                id: parent_short_id.clone(),
                engine: "claude".to_string(),
                model: None,
                cwd: ghost_cwd,
                started_at,
                ended_at: None,
                exit_signal: None,
                last_event_at: None,
                parent_id: None,
                session_type: "coordinator".to_string(),
                jsonl_path: if parent_short_id == natural_key {
                    "(recovered)".to_owned()
                } else {
                    native_path.to_string_lossy().into_owned()
                },
                total_input_tokens: 0,
                total_output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                reasoning_tokens: 0,
                total_tools: 0,
                total_turns: 0,
                peak_context: 0,
                last_indexed_offset: 0,
                subagent_type: None,
                gemini_summary: None,
            };
            upsert_session(&conn, &ghost)?;
            add_tag(&conn, &parent_short_id, "_recovered")?;
            ghosts_created += 1;
        } else if parent_exists
            .as_ref()
            .map(|row| row.session_type == "standalone")
            .unwrap_or(false)
        {
            conn.execute(
                "UPDATE sessions SET session_type = 'coordinator' WHERE id = :id",
                named_params! { ":id": &parent_short_id },
            )
            .map_err(GaalError::from)?;
        }

        for (subagent_file, canonical_path) in group {
            processed += 1;
            if processed.is_multiple_of(100) {
                eprintln!("[{}/{}] processing orphans...", processed, total);
            }

            let parsed = match parse_session(canonical_path) {
                Ok(parsed) => parsed,
                Err(err) => {
                    errors += 1;
                    eprintln!(
                        "recover-orphans warning: failed to parse {}: {}",
                        canonical_path.display(),
                        err
                    );
                    continue;
                }
            };

            let Some(child_id) =
                resolve_subagent_session_id(&conn, canonical_path, &parent_short_id)?
            else {
                errors += 1;
                eprintln!(
                    "recover-orphans warning: id collision for agent {} under parent {}",
                    subagent_file.agent_id, parent_short_id
                );
                continue;
            };

            let last_indexed_offset = match file_len_i64(canonical_path) {
                Ok(len) => len,
                Err(err) => {
                    errors += 1;
                    eprintln!(
                        "recover-orphans warning: failed to stat {}: {}",
                        canonical_path.display(),
                        err
                    );
                    continue;
                }
            };

            let child_facts = normalize_facts(parsed.facts, &child_id);
            let child_row = SessionRow {
                id: child_id.clone(),
                engine: "claude".to_string(),
                model: parsed.meta.model.clone(),
                cwd: parsed.meta.cwd.clone(),
                started_at: parsed.meta.started_at.clone(),
                ended_at: parsed.ended_at.clone(),
                exit_signal: parsed.exit_signal.clone(),
                last_event_at: parsed.last_event_at.clone(),
                parent_id: Some(parent_short_id.clone()),
                session_type: "subagent".to_string(),
                jsonl_path: canonical_path.to_string_lossy().to_string(),
                total_input_tokens: parsed.total_input_tokens,
                total_output_tokens: parsed.total_output_tokens,
                cache_read_tokens: parsed.cache_read_tokens,
                cache_creation_tokens: parsed.cache_creation_tokens,
                reasoning_tokens: parsed.reasoning_tokens,
                total_tools: i64::from(parsed.total_tools),
                total_turns: i64::from(parsed.total_turns),
                peak_context: parsed.peak_context,
                last_indexed_offset,
                subagent_type: None, // orphan recovery doesn't have parent context
                gemini_summary: parsed.session_summary.clone(),
            };

            let tx = match conn.savepoint_with_name("recover_orphan") {
                Ok(tx) => tx,
                Err(err) => {
                    errors += 1;
                    eprintln!(
                        "recover-orphans warning: savepoint failed for {}: {}",
                        canonical_path.display(),
                        err
                    );
                    continue;
                }
            };

            let save_result: Result<(), GaalError> = (|| {
                tx.execute(
                    "DELETE FROM facts WHERE session_id = :session_id",
                    named_params! { ":session_id": &child_id },
                )
                .map_err(GaalError::from)?;
                upsert_session(&tx, &child_row)?;
                if !child_facts.is_empty() {
                    insert_facts_batch(&tx, &child_facts)?;
                }
                super::mark_search_pending(&tx)?;
                tx.commit().map_err(GaalError::from)?;
                Ok(())
            })();

            match save_result {
                Ok(()) => subagents_indexed += 1,
                Err(err) => {
                    errors += 1;
                    eprintln!(
                        "recover-orphans warning: failed to save {}: {}",
                        canonical_path.display(),
                        err
                    );
                }
            }
        }
    }

    super::refresh_search(&conn)?;

    let payload = json!({
        "ghosts_created": ghosts_created,
        "subagents_indexed": subagents_indexed,
        "errors": errors
    });
    print_json(&payload).map_err(GaalError::from)
}
