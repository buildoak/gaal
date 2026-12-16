//! A scheduled backfill may land between Claude tool calls and results or
//! between the original session and a resume. Both must match a clean replay.
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use rusqlite::Connection;
use serde_json::{json, Value};

const FIXTURE: &str = "ca11ab1e-0000-4000-8000-000000000001.jsonl";

struct Profile(PathBuf);

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Profile {
    fn backfill(&self, force: bool) -> Value {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaal"));
        cmd.env("HOME", &self.0)
            .env("GAAL_HOME", self.0.join("gaal"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .args(["index", "backfill", "--engine", "claude"]);
        if force {
            cmd.arg("--force");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["errors"], 0);
        report
    }

    fn db(&self) -> Connection {
        Connection::open(self.0.join("gaal/index.db")).unwrap()
    }

    fn snapshot(&self) -> String {
        // SQLite fact IDs are generated afresh. Compare all evidence in order.
        self.db()
            .query_row(
                "SELECT json_array(
                (SELECT json_array(model, cwd, started_at, ended_at, exit_signal,
                    last_event_at, total_turns, total_tools, total_input_tokens,
                    total_output_tokens, cache_read_tokens, cache_creation_tokens,
                    peak_context, reasoning_tokens, last_indexed_offset,
                    parent_id, session_type, subagent_type)
                 FROM sessions WHERE id='ca11ab1e'),
                (SELECT json_group_array(json_array(ts, turn_number, fact_type,
                    subject, detail, exit_code, success) ORDER BY id)
                 FROM facts WHERE session_id='ca11ab1e'))",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }
}

#[test]
fn claude_backfills_across_tool_results_and_resume_match_forced_replay() {
    let profile =
        Profile(std::env::temp_dir().join(format!("gaal-claude-replay-{}", rand::random::<u64>())));
    let project = profile.0.join(".claude/projects/-project");
    fs::create_dir_all(&project).unwrap();
    let mut file = fs::File::create(project.join(FIXTURE)).unwrap();
    let source = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude-2.1.349")
            .join(FIXTURE),
    )
    .unwrap();
    let mut rows = source
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .peekable();
    // Stop after Bash, before its result.
    for row in rows.by_ref() {
        writeln!(file, "{row}").unwrap();
        if row["message"]["content"][0]["name"] == "Bash" {
            break;
        }
    }
    assert_eq!(
        rows.peek().unwrap()["message"]["content"][0]["type"],
        "tool_result"
    );
    assert_eq!(profile.backfill(false)["indexed"], 1);
    profile.db().execute_batch(
        "INSERT INTO sessions(id,engine,started_at,jsonl_path) VALUES('parent','claude','2026-01-01','/fixture/parent');
         UPDATE sessions SET parent_id='parent',session_type='subagent',subagent_type='reader' WHERE id='ca11ab1e';"
    ).unwrap();

    // Make the fixture's outcome explicit and repeat one usage ledger across
    // the boundary. Neither is recoverable from a stateless tail alone.
    let mut result = rows.next().unwrap();
    result["message"]["content"][0]["content"] = json!("Exit code 7");
    result["message"]["content"][0]["is_error"] = json!(true);
    writeln!(file, "{result}").unwrap();
    let repeated = json!({"type":"assistant","message":{"id":"msg_fixtureinitial3",
        "content":[],"usage":{"input_tokens":12,"output_tokens":7}}});
    writeln!(file, "{repeated}").unwrap();
    while rows.peek().is_some_and(|row| row["type"] != "user") {
        writeln!(file, "{}", rows.next().unwrap()).unwrap();
    }
    assert_eq!(profile.backfill(false)["indexed"], 1);
    let split = profile.snapshot();
    let code: i64 = profile
        .db()
        .query_row(
            "SELECT exit_code FROM facts WHERE fact_type='command' AND turn_number=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(code, 7);
    assert_eq!(profile.backfill(true)["indexed"], 1);
    assert_eq!(split, profile.snapshot());

    // Resume in another pass and check the original turn and lineage survived.
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
    assert_eq!(profile.backfill(false)["indexed"], 1);
    let resumed = profile.snapshot();
    let valid: bool = profile
        .db()
        .query_row(
            "SELECT total_turns=2 AND total_tools=4 AND total_input_tokens=72
             AND total_output_tokens=42 AND parent_id='parent'
             AND session_type='subagent' AND subagent_type='reader'
             AND (SELECT count(*) FROM facts WHERE fact_type='user_prompt' AND turn_number=2)=1
         FROM sessions WHERE id='ca11ab1e'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(valid, "{resumed}");
    assert_eq!(profile.backfill(false)["indexed"], 0);
    assert_eq!(profile.backfill(true)["indexed"], 1);
    assert_eq!(resumed, profile.snapshot());
}
