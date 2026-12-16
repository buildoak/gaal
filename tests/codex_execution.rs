//! Synthetic Codex rollouts. No external model or real session is needed.
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use gaal::model::fact::{Fact, FactType};
use gaal::parser::{codex, facts, parse_session, Engine, ParsedSession};
use gaal::render::session_md::{
    render_session_activity_markdown_with_db, render_session_markdown, TimeWindow,
};
use serde_json::{json, Value};

const THREAD: &str = "019f0000-0000-7000-8000-000000001777";
const SHORT: &str = "00001777";

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("gaal-codex-execution-{}", rand::random::<u64>()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn trace(&self, rows: &[Value]) -> PathBuf {
        let dir = self.0.join("home/.codex/sessions/2026/09/19");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("rollout-2026-09-19T12-00-00-{THREAD}.jsonl"));
        fs::write(&path, lines(rows)).unwrap();
        path
    }

    fn cli(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", self.0.join("home"))
            .env_remove("CODEX_HOME")
            .env("GAAL_HOME", self.0.join("gaal"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("OMIT_"), "private field leaked for {args:?}");
        text
    }

    fn cli_json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(args)).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn row(kind: &str, payload: Value) -> Value {
    json!({"type":kind, "payload":payload})
}

fn lines(rows: &[Value]) -> String {
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let mut row = row.clone();
            row["ordinal"] = json!(i);
            row["timestamp"] = json!(format!("2026-09-19T12:00:{i:02}Z"));
            format!("{row}\n")
        })
        .collect()
}

fn context(id: &str, model: &str, effort: &str) -> Value {
    row(
        "turn_context",
        json!({"turn_id":id,"model":model,"effort":effort}),
    )
}

fn item(turn: &str, item: Value) -> Value {
    row(
        "event_msg",
        json!({"type":"item_completed","thread_id":THREAD,"turn_id":turn,
        "item":item,"started_at_ms":1800,"completed_at_ms":1850}),
    )
}

fn command(id: &str, turn: &str, command: Value, status: &str, exit: Option<i32>) -> Value {
    item(
        turn,
        json!({
            "type":"CommandExecution","id":id,"command":command,"cwd":"/synthetic/work",
            "status":status,"exit_code":exit,"duration":{"secs":1,"nanos":234000000},
            "aggregated_output":"OMIT_AGGREGATE", "stderr":"OMIT_STDERR",
            "stdout":"OMIT_STDOUT", "parsed_cmd":[{"cmd":"OMIT_PARSED_CMD"}]
        }),
    )
}

fn prompt(text: &str) -> Value {
    row(
        "response_item",
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]}),
    )
}

fn commands(parsed: &ParsedSession) -> Vec<&Fact> {
    parsed
        .facts
        .iter()
        .filter(|f| matches!(f.fact_type, FactType::Command))
        .collect()
}

fn modern() -> Vec<Value> {
    let failure = command(
        "exec-two",
        "t1",
        json!(["/bin/zsh", "-lc", "checkwidget auditcue"]),
        "failed",
        Some(9),
    );
    vec![
        row(
            "session_meta",
            json!({"id":THREAD,"cwd":"/synthetic","cli_version":"0.177.3"}),
        ),
        row("event_msg", json!({"type":"task_started","turn_id":"t1"})),
        context("t1", "test-model-a", "ultra"),
        prompt("Check the widget"),
        row(
            "response_item",
            json!({"type":"custom_tool_call","name":"exec","call_id":"wrapper","input":"OMIT_JAVASCRIPT"}),
        ),
        command(
            "exec-one",
            "t1",
            json!(["/bin/bash", "-lc", "git commit -m widget"]),
            "completed",
            Some(0),
        ),
        failure.clone(),
        failure,
        row(
            "response_item",
            json!({"type":"custom_tool_call_output","call_id":"wrapper","output":"OMIT_WRAPPER_RESULT"}),
        ),
        row(
            "compacted",
            json!({"replacement_history":[prompt("OMIT_REPLACEMENT")]}),
        ),
        context("t1", "test-model-a", "ultra"),
        row("event_msg", json!({"type":"task_started","turn_id":"t2"})),
        context("t2", "test-model-b", "persistent"),
        prompt("Run it again"),
        row(
            "response_item",
            json!({"type":"custom_tool_call","name":"exec","call_id":"wrapper-two","input":"OMIT_SECOND"}),
        ),
        command(
            "exec-three",
            "t2",
            json!(["checkwidget", "auditcue"]),
            "failed",
            Some(9),
        ),
        command("exec-late", "t1", json!("echo oldturn"), "cancelled", None),
        row("event_msg", json!({"type":"task_started","turn_id":"t3"})),
        context("t3", "test-model-c", "max"),
        row("event_msg", json!({"type":"task_started","turn_id":"t4"})),
    ]
}

#[test]
fn execution_identity_status_turn_attribution_and_offsets() {
    let scratch = Scratch::new();
    let rows = modern();
    let path = scratch.trace(&rows);
    let parsed = parse_session(&path).unwrap();
    assert!(!serde_json::to_string(&parsed).unwrap().contains("OMIT_"));
    assert_eq!((parsed.total_tools, parsed.total_turns), (2, 2));
    assert_eq!(parsed.meta.model.as_deref(), Some("test-model-a"));
    assert_eq!(parsed.codex_turns.len(), 4);
    assert_eq!(
        parsed.codex_turns[0].ts.as_deref(),
        Some("2026-09-19T12:00:01Z")
    );
    assert_eq!(parsed.codex_turns[2].effort.as_deref(), Some("max"));
    assert!(parsed.codex_turns[3].model.is_none());
    let cmds = commands(&parsed);
    assert_eq!(cmds.len(), 4);
    assert_eq!(cmds[0].detail.as_deref(), Some("git commit -m widget"));
    assert_eq!(cmds[0].success, Some(true));
    let first = cmds[0].execution.as_ref().unwrap();
    assert_eq!(first.thread_id, THREAD);
    assert_eq!(first.duration_ms, Some(1234));
    assert_eq!(first.cwd.as_deref(), Some("/synthetic/work"));
    assert_eq!(cmds[1].detail, cmds[2].detail);
    assert_ne!(cmds[1].execution, cmds[2].execution);
    assert_eq!(
        cmds[2].execution.as_ref().unwrap().effort.as_deref(),
        Some("persistent")
    );
    assert_eq!(cmds[2].turn_number, Some(2));
    assert_eq!(cmds[3].turn_number, Some(1));
    assert_eq!(
        cmds[3].execution.as_ref().unwrap().model.as_deref(),
        Some("test-model-a")
    );
    assert_eq!((cmds[3].exit_code, cmds[3].success), (None, Some(false)));
    assert_eq!(
        parsed
            .facts
            .iter()
            .filter(|f| matches!(f.fact_type, FactType::Error))
            .count(),
        3
    );
    assert_eq!(
        parsed
            .facts
            .iter()
            .filter(|f| matches!(f.fact_type, FactType::GitOp))
            .count(),
        1
    );

    // Stitch at every boundary, including between a completion and its mirror.
    for split in 0..=rows.len() {
        let prefix = lines(&rows[..split]);
        fs::write(&path, &prefix).unwrap();
        let mut stitched = codex::parse_events(&path).unwrap();
        fs::write(&path, lines(&rows)).unwrap();
        stitched.extend(codex::parse_events_from_offset(&path, prefix.len() as u64).unwrap());
        let replayed = facts::extract_parsed_session(&stitched, Engine::Codex, &path);
        assert_eq!(
            serde_json::to_value(&replayed).unwrap(),
            serde_json::to_value(&parsed).unwrap(),
            "split {split}"
        );
    }
}

#[test]
fn proven_legacy_mirrors_do_not_hide_unrelated_calls() {
    let scratch = Scratch::new();
    let call = |id: &str| {
        row(
            "response_item",
            json!({"type":"function_call","name":"exec_command","call_id":id,"arguments":{"cmd":"checkwidget"}}),
        )
    };
    let output = |id: &str, text: &str| {
        row(
            "response_item",
            json!({"type":"function_call_output","call_id":id,"output":text}),
        )
    };
    let path = scratch.trace(&[
        row("session_meta", json!({"id":THREAD})),
        context("t1", "older-model", "medium"),
        prompt("Test"),
        call("intent"),
        output(
            "intent",
            "OMIT_CONFLICTING_OUTPUT\nProcess exited with code 1",
        ),
        command(
            "intent",
            "t1",
            json!(["sh", "-c", "checkwidget"]),
            "completed",
            Some(0),
        ),
        call("second"),
        output("second", "Process exited with code 2"),
        call("unconfirmed"),
    ]);
    let parsed = parse_session(&path).unwrap();
    let cmds = commands(&parsed);
    assert_eq!(parsed.total_tools, 3);
    assert_eq!(cmds.len(), 3);
    assert_eq!(
        cmds.iter().map(|f| f.exit_code).collect::<Vec<_>>(),
        [Some(0), Some(2), None]
    );
    assert!(cmds[0].execution.is_some());
    assert!(cmds[1].execution.is_none());
    assert!(cmds[2].success.is_none());
    assert_eq!(
        parsed
            .facts
            .iter()
            .filter(|f| matches!(f.fact_type, FactType::Error))
            .count(),
        1
    );
    assert!(!serde_json::to_string(&parsed).unwrap().contains("OMIT_"));
    let rendered = render_session_markdown(&path).unwrap();
    assert_eq!(rendered.matches("-> Bash:").count(), 3);
    assert!(!rendered.contains("OMIT_"));
}

#[test]
fn fork_ordinal_excludes_parent_turns_and_foreign_items() {
    let scratch = Scratch::new();
    let mut foreign = command(
        "exec-id",
        "parent-turn",
        json!("OMIT_PARENT"),
        "completed",
        Some(0),
    );
    foreign["payload"]["thread_id"] = json!("parent");
    let path = scratch.trace(&[
        row(
            "session_meta",
            json!({"id":THREAD,"parent_thread_id":"parent","subagent_history_start_ordinal":7}),
        ),
        row(
            "session_meta",
            json!({"id":"parent","forked_from_id":"grandparent"}),
        ),
        row(
            "event_msg",
            json!({"type":"task_started","turn_id":"parent-turn"}),
        ),
        context("parent-turn", "OMIT_MODEL", "high"),
        prompt("OMIT_PARENT_PROMPT"),
        foreign.clone(),
        row("compacted", json!({"message":"OMIT_COMPACTION"})),
        row(
            "event_msg",
            json!({"type":"task_started","turn_id":"child-turn"}),
        ),
        context("child-turn", "test-model", "persistent"),
        row(
            "inter_agent_communication_metadata",
            json!({"trigger_turn":true}),
        ),
        row(
            "response_item",
            json!({"type":"agent_message","content":[{"type":"input_text","text":"Child task"}]}),
        ),
        foreign,
        command(
            "exec-id",
            "child-turn",
            json!("checkwidget"),
            "completed",
            Some(0),
        ),
    ]);
    let parsed = parse_session(&path).unwrap();
    assert_eq!(parsed.meta.id, THREAD);
    assert_eq!(parsed.meta.forked_from_id.as_deref(), Some("parent"));
    assert_eq!(parsed.codex_turns.len(), 1);
    assert_eq!(parsed.total_turns, 1);
    assert_eq!(commands(&parsed).len(), 1);
    assert!(!serde_json::to_string(&parsed).unwrap().contains("OMIT_"));
    let transcript = render_session_markdown(&path).unwrap();
    let window = TimeWindow {
        since: "2026-09-19T12:00:00Z".to_owned(),
        before: "2026-09-19T12:01:00Z".to_owned(),
    };
    let activity = render_session_activity_markdown_with_db(&path, None, None, &window).unwrap();
    for output in [transcript, activity.markdown] {
        assert!(!output.contains("OMIT_"));
        assert!(output.contains("Child task"));
        assert!(output.contains("checkwidget"));
    }
}

#[test]
fn native_file_and_subagent_facts_are_narrow_and_do_not_inflate_tools() {
    let scratch = Scratch::new();
    let patch = item(
        "t1",
        json!({"type":"FileChange","id":"patch","status":"completed","changes":{
        "a.txt":{"type":"add","content":"OMIT_CONTENT"},
        "b.txt":{"type":"update","unified_diff":"OMIT_DIFF","move_path":"c.txt"},
        "d.txt":{"type":"delete","content":"OMIT_OLD"}
    },"stdout":"OMIT_OUTPUT","stderr":"OMIT_ERROR"}),
    );
    let path = scratch.trace(&[
        row("session_meta",json!({"id":THREAD})),
        context("t1","test-model","medium"),
        prompt("Synthetic"),
        row("response_item",json!({"type":"custom_tool_call","call_id":"patch","name":"apply_patch","input":"OMIT_RAW_PATCH"})),
        patch.clone(),patch,
        item("t1",json!({"type":"FileChange","id":"bad","status":"failed","changes":{"OMIT_FAILED":{"type":"add"}}})),
        item("t1",json!({"type":"ImageView","id":"im","path":"example.png"})),
        item("t1",json!({"type":"SubAgentActivity","id":"agent","kind":"started","agent_thread_id":"child","agent_path":"helper","model":"test-child","reasoning_effort":"ultra","prompt":"OMIT_TASK"})),
        item("t1",json!({"type":"SubAgentActivity","id":"agent-exit","kind":"completed","agent_thread_id":"child","result":"OMIT_RESULT"})),
    ]);
    let parsed = parse_session(&path).unwrap();
    assert_eq!(parsed.total_tools, 1);
    let kinds: Vec<&str> = parsed.facts.iter().map(|f| f.fact_type.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "user_prompt",
            "file_write",
            "file_write",
            "file_write",
            "file_read",
            "task_spawn"
        ]
    );
    assert!(!serde_json::to_string(&parsed).unwrap().contains("OMIT_"));
    let rendered = render_session_markdown(&path).unwrap();
    for expected in ["Write:", "Move:", "Delete:", "example.png", "helper"] {
        assert!(rendered.contains(expected), "{rendered}");
    }
    assert!(!rendered.contains("OMIT_"));
}

#[test]
fn argv_masking_partial_rows_and_unrecognized_variants() {
    let scratch = Scratch::new();
    let mut unknown = command(
        "exec-unknown",
        "t1",
        json!(["printf", "two words", "'", ""]),
        "future",
        None,
    );
    unknown["payload"]["item"]["duration"] = Value::Null;
    let rows = [
        row("session_meta",json!({"id":THREAD})),
        context("t1","test-model","medium"),
        command("secret","t1",json!(["bash","-lc","API_TOKEN='OMIT_SECRET VALUE' curl --password OMIT_PASS -H 'Authorization: Bearer OMIT_CREDENTIAL' https://user:OMIT_URI@example.org"]),"failed",None),
        command("extra","t1",json!(["sh","-c","printf hello","extra"]),"completed",None),
        unknown,
        command("contradictory","t1",json!("true"),"completed",Some(1)),
        command("masked-flags","t1",json!(["widget","--api-key=OMIT_PREFIX OMIT_SUFFIX","--password","OMIT_QUOTE'OMIT_CONTINUED"]),"failed",Some(2)),
        command("malformed","t1",json!({"raw":"OMIT_OPAQUE"}),"failed",None),
        item("t1", json!({"type":"Reasoning","id":"reason","raw_content":"OMIT_REASON"})),
        item("t1", json!({"type":"FutureItem","id":"other","output":"OMIT_FUTURE"})),
    ];
    let path = scratch.trace(&rows);
    let partial = format!("{}{{\"type\":\"event_msg\",", lines(&rows));
    fs::write(&path, &partial).unwrap();
    let parsed = parse_session(&path).unwrap();
    let cmds = commands(&parsed);
    assert_eq!(cmds.len(), 5);
    assert_eq!(cmds[0].success, Some(false));
    assert_eq!(cmds[1].success, Some(true));
    assert_eq!(
        cmds[1].detail.as_deref(),
        Some("sh -c 'printf hello' extra")
    );
    assert_eq!(
        cmds[2].detail.as_deref(),
        Some("printf 'two words' ''\\''' ''")
    );
    assert_eq!(cmds[2].execution.as_ref().unwrap().duration_ms, Some(50));
    assert!(cmds[2].success.is_none());
    assert_eq!(cmds[3].success, Some(false));
    let display = serde_json::to_string(&parsed).unwrap();
    assert!(display.contains("[REDACTED]"));
    assert!(!display.contains("OMIT_"));
    let rendered = render_session_markdown(&path).unwrap();
    assert!(!rendered.contains("OMIT_"));
    assert!(rendered.contains("printf"));
}

#[test]
fn compressed_and_plain_rollouts_have_identical_execution_evidence() {
    let scratch = Scratch::new();
    let path = scratch.trace(&modern());
    let compressed = path.with_extension("jsonl.zst");
    let bytes = fs::read(&path).unwrap();
    fs::write(
        &compressed,
        zstd::stream::encode_all(&bytes[..], 1).unwrap(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(parse_session(&path).unwrap()).unwrap(),
        serde_json::to_value(parse_session(&compressed).unwrap()).unwrap()
    );
    assert!(codex::parse_events_from_offset(&compressed, 1).is_err());
}

#[test]
fn isolated_cli_exposes_native_commands_across_views() {
    let scratch = Scratch::new();
    scratch.trace(&modern());
    let index = scratch.cli_json(&["index", "backfill", "--engine", "codex"]);
    assert_eq!(index["indexed"], 1);
    let inspect = scratch.cli_json(&[
        "inspect",
        SHORT,
        "--commands",
        "--errors",
        "--git",
        "--trace",
    ]);
    assert_eq!(inspect["commands"].as_array().unwrap().len(), 4);
    assert_eq!(inspect["errors"].as_array().unwrap().len(), 3);
    assert_eq!(inspect["git_ops"].as_array().unwrap().len(), 1);
    assert_eq!(inspect["commands"][0]["execution"]["id"], "exec-one");
    assert_eq!(inspect["commands"][0]["success"], true);
    assert_eq!(inspect["commands"][3]["success"], false);
    assert_eq!(inspect["commands"][2]["execution"]["effort"], "persistent");
    assert_eq!(inspect["commands"][3]["execution"]["turn_id"], "t1");
    assert_eq!(inspect["commands"][3]["execution"]["status"], "cancelled");
    assert!(inspect["commands"][3].get("exit_code").is_none());
    let who = scratch.cli_json(&[
        "who",
        "ran",
        "checkwidget",
        "--full",
        "--failed",
        "--since",
        "2026-09-01",
        "--before",
        "2027-01-01",
    ]);
    assert_eq!(who["total"], 2);
    let search = scratch.cli_json(&[
        "search",
        "auditcue",
        "--field",
        "commands",
        "--since",
        "2026-09-01",
    ]);
    assert_eq!(search["total"], 2);
    let transcript = scratch.cli(&["transcript", SHORT, "--stdout", "--force"]);
    let activity = scratch.cli(&[
        "activity",
        "--session",
        SHORT,
        "--since",
        "2026-09-19T12:00:00Z",
        "--before",
        "2026-09-19T12:01:00Z",
        "--stdout",
        "--force",
    ]);
    for rendered in [&transcript, &activity] {
        assert_eq!(rendered.matches("-> Bash:").count(), 4);
        assert!(rendered.contains("(failed, exit 9)"));
        assert!(rendered.contains("cancelled, exit unknown"));
    }
}

#[test]
fn legacy_end_marker_preserves_own_turns_and_ignores_synthetic_parent_timestamps() {
    const PARENT_TURN: &str = "019e0000-0000-7000-8000-000000001777";
    const OWN_TURN: &str = "01a00000-0000-7000-8000-000000001777";
    let scratch = Scratch::new();
    let mut rows = vec![
        row(
            "session_meta",
            json!({"id":THREAD,"forked_from_id":"parent","history_mode":"paginated"}),
        ),
        context(PARENT_TURN, "OMIT_PREVIOUS", "ultra"),
        // Old parent copies can have a synthetic ID and a *rewritten* time.
        row(
            "event_msg",
            json!({"type":"task_started","turn_id":"rollout-4","started_at":2_000_000_000}),
        ),
        row(
            "response_item",
            json!({"type":"function_call","call_id":"copied","name":"exec_command","arguments":{"cmd":"OMIT_PARENT_CALL"}}),
        ),
        row(
            "event_msg",
            json!({"type":"task_started","turn_id":PARENT_TURN}),
        ),
        context(PARENT_TURN, "OMIT_MODEL", "high"),
        prompt("OMIT_PARENT_PROMPT"),
        row(
            "event_msg",
            json!({"type":"task_started","turn_id":OWN_TURN}),
        ),
        context(OWN_TURN, "local-model", "ultra"),
        prompt("Local task"),
        row(
            "response_item",
            json!({"type":"function_call","call_id":"local","name":"exec_command","arguments":{"cmd":"checkwidget"}}),
        ),
    ];
    rows[0]["payload"]["subagent_history_start_ordinal"] = json!(rows.len());
    let path = scratch.trace(&rows);
    let parsed = parse_session(&path).unwrap();
    assert_eq!(parsed.meta.model.as_deref(), Some("local-model"));
    assert_eq!(parsed.codex_turns.len(), 1);
    assert_eq!(parsed.codex_turns[0].turn_id, OWN_TURN);
    assert_eq!((parsed.total_turns, parsed.total_tools), (1, 1));
    assert_eq!(commands(&parsed).len(), 1);
    assert!(!serde_json::to_string(&parsed).unwrap().contains("OMIT_"));
    assert!(!render_session_markdown(&path).unwrap().contains("OMIT_"));

    // A root without a parent must never be filtered by an incidental marker.
    rows[0]["payload"] = json!({"id":THREAD,"subagent_history_start_ordinal":rows.len()});
    let root = parse_session(&scratch.trace(&rows)).unwrap();
    assert_eq!((root.total_turns, root.total_tools), (2, 2));
}

#[test]
fn index_reconciles_split_intent_completion_and_output_without_recounting() {
    let scratch = Scratch::new();
    let mut rows = vec![
        row("session_meta", json!({"id":THREAD,"cwd":"/synthetic"})),
        context("t1", "test-model", "high"),
        prompt("Test"),
        row(
            "response_item",
            json!({"type":"function_call","name":"exec_command","call_id":"legacy","arguments":{"cmd":"checkwidget"}}),
        ),
    ];
    scratch.trace(&rows);
    scratch.cli(&["index", "backfill", "--engine", "codex"]);
    let pending = scratch.cli_json(&["inspect", SHORT, "--commands"]);
    assert_eq!(pending["commands"].as_array().unwrap().len(), 1);
    assert!(pending["commands"][0].get("execution").is_none());
    assert!(pending["commands"][0].get("success").is_none());
    assert!(scratch
        .cli(&["inspect", SHORT, "--commands", "-H"])
        .contains("outcome unknown"));

    let completion = command(
        "legacy",
        "t1",
        json!(["bash", "-c", "checkwidget"]),
        "failed",
        Some(3),
    );
    for next in [
        completion.clone(),
        completion,
        row(
            "response_item",
            json!({"type":"function_call_output","call_id":"legacy","output":"OMIT_OUTPUT\nProcess exited with code 0"}),
        ),
    ] {
        rows.push(next);
        scratch.trace(&rows);
        scratch.cli(&["index", "backfill", "--engine", "codex"]);
        let result = scratch.cli_json(&["inspect", SHORT, "--commands", "--errors", "--trace"]);
        assert_eq!(result["commands"].as_array().unwrap().len(), 1);
        assert_eq!(result["errors"].as_array().unwrap().len(), 1);
        assert_eq!(result["commands"][0]["execution"]["id"], "legacy");
        assert_eq!(result["commands"][0]["exit_code"], 3);
        assert_eq!(result["commands"][0]["success"], false);
        assert_eq!(result["tools_used"], 1);
    }
}

#[test]
fn standard_rollout_filename_recovers_missing_identity_on_compressed_traces() {
    let scratch = Scratch::new();
    let mut execution = command("native", "t1", json!("checkwidget"), "completed", Some(0));
    execution["payload"]
        .as_object_mut()
        .unwrap()
        .remove("thread_id");
    let path = scratch.trace(&[context("t1", "test-model", "persistent"), execution]);
    let compressed = path.with_extension("jsonl.zst");
    let bytes = fs::read(&path).unwrap();
    fs::write(
        &compressed,
        zstd::stream::encode_all(&bytes[..], 1).unwrap(),
    )
    .unwrap();
    for source in [&path, &compressed] {
        let parsed = parse_session(source).unwrap();
        assert_eq!(parsed.meta.id, THREAD);
        let cmds = commands(&parsed);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].execution.as_ref().unwrap().thread_id, THREAD);
        assert!(render_session_markdown(source)
            .unwrap()
            .contains(&format!("session_id: {SHORT}")));
    }
}

#[test]
fn filename_ownership_rejects_foreign_commands_and_spawns_without_header_id() {
    let scratch = Scratch::new();
    for meta in [None, Some(row("session_meta", json!({"cwd":"/fixture"})))] {
        let mut rows: Vec<_> = meta.into_iter().collect();
        rows.push(context("local", "test-model", "high"));
        let mut foreign = command("shared", "local", json!("OMIT_FOREIGN"), "failed", Some(2));
        foreign["payload"]["thread_id"] = json!("foreign");
        let mut spawn = item(
            "local",
            json!({"type":"SubAgentActivity","id":"foreign-spawn","kind":"started","agent_thread_id":"OMIT_SUBAGENT"}),
        );
        spawn["payload"]["thread_id"] = json!("foreign");
        rows.extend([
            foreign,
            spawn,
            command("shared","local",json!("localcommand"),"completed",Some(0)),
            item("local",json!({"type":"SubAgentActivity","id":"own-spawn","kind":"started","agent_thread_id":"ownagent"})),
        ]);
        let path = scratch.trace(&rows);
        let parsed = parse_session(&path).unwrap();
        assert_eq!(commands(&parsed).len(), 1);
        assert_eq!(commands(&parsed)[0].detail.as_deref(), Some("localcommand"));
        assert!(!serde_json::to_string(&parsed).unwrap().contains("OMIT_"));
        assert!(!render_session_markdown(&path).unwrap().contains("OMIT_"));
        let agents = gaal::subagent::parent_parser::extract_codex_spawn_summaries(&path).unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].agent_id, "ownagent");
    }
}

fn child_header() -> Value {
    row(
        "session_meta",
        json!({"id":THREAD,"source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent"}}}}),
    )
}

#[test]
fn unmarked_subagent_excludes_nested_parent_but_keeps_a_standalone_execution() {
    let scratch = Scratch::new();
    let local = command(
        "local",
        "child-turn",
        json!("childcommand"),
        "completed",
        Some(0),
    );
    let path=scratch.trace(&[
        child_header(),
        row("session_meta",json!({"id":"parent"})),
        prompt("OMIT_PARENT_PROMPT"),
        row("response_item",json!({"type":"function_call","name":"exec_command","arguments":{"cmd":"OMIT_PARENT_COMMAND"},"call_id":"foreign"})),
        item("parent-turn",json!({"type":"SubAgentActivity","kind":"started","agent_thread_id":"OMIT_AGENT","id":"foreign-agent"})),
        context("child-turn","local-model","persistent"),
        local.clone(),
    ]);
    let parsed = parse_session(&path).unwrap();
    assert_eq!(parsed.total_turns, 0);
    assert_eq!(parsed.total_tools, 0);
    assert_eq!(commands(&parsed).len(), 1);
    assert!(!serde_json::to_string(&parsed).unwrap().contains("OMIT_"));
    assert!(!render_session_markdown(&path).unwrap().contains("OMIT_"));
    assert!(
        gaal::subagent::parent_parser::extract_codex_spawn_summaries(&path)
            .unwrap()
            .is_empty()
    );

    for header in [
        child_header(),
        row(
            "session_meta",
            json!({"id":THREAD,"forked_from_id":"parent"}),
        ),
    ] {
        let own = scratch.trace(&[header, local.clone()]);
        assert_eq!(commands(&parse_session(&own).unwrap()).len(), 1);
        assert!(render_session_markdown(&own)
            .unwrap()
            .contains("childcommand"));
    }
}

#[test]
fn promptless_file_tools_render_in_their_own_native_turn() {
    let scratch = Scratch::new();
    for preceding in [false, true] {
        let mut rows = vec![row("session_meta", json!({"id":THREAD}))];
        if preceding {
            rows.extend([context("first", "model", "high"), prompt("Previous task")]);
        }
        let before = rows.len();
        rows.extend([
            context("second","model","persistent"),
            item("second",json!({"type":"FileChange","id":"patch","status":"completed","changes":{"target.txt":{"type":"add","content":"OMIT_CONTENT"}}})),
            context("second","model","persistent"),
            item("second",json!({"type":"ImageView","id":"view","path":"picture.png"})),
        ]);
        let path = scratch.trace(&rows);
        let parsed = parse_session(&path).unwrap();
        assert_eq!(parsed.total_turns, i32::from(preceding));
        assert_eq!(parsed.total_tools, 0);
        let rendered = render_session_markdown(&path).unwrap();
        assert!(rendered.contains("target.txt"));
        assert!(rendered.contains("picture.png"));
        let window = TimeWindow {
            since: format!("2026-09-19T12:00:{:02}Z", before + 3),
            before: "2026-09-19T12:00:30Z".to_owned(),
        };
        let activity =
            render_session_activity_markdown_with_db(&path, None, None, &window).unwrap();
        assert!(activity.has_activity);
        assert!(activity.markdown.contains("target.txt"));
        assert!(activity.markdown.contains("picture.png"));
        assert!(!activity.markdown.contains("Previous task"));
        assert!(!activity.markdown.contains("OMIT_"));
        for fact in parsed
            .facts
            .iter()
            .filter(|f| matches!(f.fact_type, FactType::FileRead | FactType::FileWrite))
        {
            assert!(fact.turn_number.is_none());
        }
    }
}

#[test]
fn late_native_file_and_command_completions_retain_their_owning_turns() {
    let scratch = Scratch::new();
    let path = scratch.trace(&[
        row("session_meta", json!({"id":THREAD})),
        context("first", "model", "high"),
        prompt("Earlier task"),
        context("second", "model", "persistent"),
        context("third", "model", "high"),
        prompt("Active task"),
        item(
            "first",
            json!({"type":"FileChange","id":"patch","status":"completed","changes":{"earlier.txt":{"type":"add"}}}),
        ),
        item("second", json!({"type":"ImageView","id":"view","path":"later.png"})),
        command("late", "second", json!("latecommand"), "completed", Some(0)),
        command("current", "third", json!("activecommand"), "completed", Some(0)),
    ]);
    let parsed = parse_session(&path).unwrap();
    let file_turns: Vec<_> = parsed
        .facts
        .iter()
        .filter(|f| matches!(f.fact_type, FactType::FileRead | FactType::FileWrite))
        .map(|f| f.turn_number)
        .collect();
    assert_eq!(file_turns, [Some(1), None]);
    assert_eq!(commands(&parsed)[0].turn_number, None);
    assert_eq!(commands(&parsed)[1].turn_number, Some(2));

    let at = |second: u8| {
        let window = TimeWindow {
            since: format!("2026-09-19T12:00:{second:02}Z"),
            before: format!("2026-09-19T12:00:{:02}Z", second + 1),
        };
        render_session_activity_markdown_with_db(&path, None, None, &window)
            .unwrap()
            .markdown
    };
    let earlier = at(6);
    assert!(earlier.contains("Earlier task"));
    assert!(earlier.contains("earlier.txt"));
    assert!(!earlier.contains("Active task"));
    let detached = at(8);
    assert!(detached.contains("latecommand"));
    assert!(detached.contains("later.png"));
    assert!(!detached.contains("Earlier task"));
    assert!(!detached.contains("Active task"));
    let active = at(9);
    assert!(active.contains("Active task"));
    assert!(active.contains("activecommand"));
    assert!(!active.contains("earlier.txt"));
    assert!(!active.contains("later.png"));
    assert!(!active.contains("latecommand"));
}
