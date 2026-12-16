//! Quiet inspection of indexed native turns, including mixed-model sessions.
//! Reading this view does not reparse a potentially multi-gigabyte rollout.

use serde::Serialize;

use super::index::{indexed_codex_stamp, CodexSourceStamp};
use super::inspect::{collect_commands, print_commands, resolve_sessions, InspectArgs};
use crate::db::open_preview_db;
use crate::db::queries::{codex_thread_id, codex_turns, get_facts, FactType, TurnEvidence};
use crate::error::GaalError;
use crate::model::CommandEntry;
use crate::output::json::print_json;
use std::path::Path;

#[derive(Serialize)]
struct Report {
    id: String,
    engine: String,
    thread_id: Option<String>,
    coverage: &'static str,
    turns: Vec<TurnEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commands: Option<Vec<CommandEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

/// Show native Codex turns from the index, including a freshness check.
pub fn run(args: InspectArgs) -> Result<(), GaalError> {
    if args.id.is_none() && args.ids.is_none() && args.tag.is_none() {
        return Err(GaalError::ParseError(
            "inspect requires a session id, `latest`, --ids, or --tag".to_string(),
        ));
    }
    let conn = open_preview_db()?;
    let rows = resolve_sessions(&conn, &args)?;
    let mut reports = Vec::with_capacity(rows.len());
    for row in rows {
        let path = Path::new(&row.jsonl_path);
        let turns = if row.engine == "codex" {
            codex_turns(&conn, &row.id)?
        } else {
            None
        };
        let coverage = if row.engine != "codex" {
            "unsupported"
        } else if turns.is_none() {
            "unknown"
        } else {
            match (
                indexed_codex_stamp(&conn, &row.id)?,
                CodexSourceStamp::read(path),
            ) {
                (Some(indexed), Ok(actual)) if indexed == actual => "current",
                (Some(_), Ok(_)) => "stale",
                (_, Err(_)) => "source_unavailable",
                (None, _) => "unknown",
            }
        };
        let hint = match coverage {
            "unknown" | "stale" => Some(format!(
                "Check the source and refresh with gaal index reindex {}",
                row.id
            )),
            "unsupported" => Some("Native turn metadata is available for Codex only.".into()),
            "source_unavailable" => Some(
                "Showing indexed evidence only. Check the source path with gaal resolve.".into(),
            ),
            _ => None,
        };
        reports.push(Report {
            thread_id: if row.engine == "codex" {
                codex_thread_id(&conn, &row.id, path)?
            } else {
                None
            },
            commands: if args.commands {
                Some(collect_commands(&get_facts(
                    &conn,
                    &row.id,
                    Some(FactType::Command),
                )?))
            } else {
                None
            },
            engine: row.engine,
            id: row.id,
            coverage,
            turns: turns.unwrap_or_default(),
            hint,
        });
    }
    if args.human {
        for report in reports {
            println!(
                "{}  {}  {}  {} turns",
                report.id,
                report.engine,
                report.coverage,
                report.turns.len()
            );
            if let Some(thread) = report.thread_id {
                println!("Thread {thread}");
            }
            if let Some(hint) = report.hint {
                println!("{hint}");
            }
            for evidence in report.turns {
                let turn = evidence.turn;
                println!(
                    "{}  {}  {}  {}  {} commands ({} failed)",
                    turn.ts.as_deref().unwrap_or("-"),
                    turn.turn_id,
                    turn.model.as_deref().unwrap_or("-"),
                    turn.effort.as_deref().unwrap_or("-"),
                    evidence.commands,
                    evidence.failed_commands
                );
            }
            if let Some(entries) = report.commands {
                print_commands(&entries);
            }
        }
    } else if args.ids.is_some() || args.tag.is_some() {
        print_json(&reports)?;
    } else {
        print_json(reports.first().ok_or(GaalError::NoResults)?)?;
    }
    Ok(())
}
