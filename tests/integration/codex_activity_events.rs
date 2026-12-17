//! Synthetic Codex activity command fixtures with isolated index and sources.
use super::*;
use std::io::Write;
use std::process::Output;

const SHORT: &str = "00000011";
const START: &str = "2026-09-19T12:00:00Z";
const END: &str = "2026-09-19T12:00:01Z";

fn at(ts: &str, mut row: Value) -> Value {
    row["timestamp"] = json!(ts);
    row
}

fn fixture(rows: &[Value]) -> (Scratch, PathBuf) {
    fixture_with_meta(json!({"id": ROOT_ID}), rows)
}

fn fixture_with_meta(meta: Value, rows: &[Value]) -> (Scratch, PathBuf) {
    let scratch = Scratch::new();
    let dir = scratch.0.join("home/.codex/sessions/2026/09/19");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-2026-09-19T12-00-00-{ROOT_ID}.jsonl"));
    let mut file = fs::File::create(&path).unwrap();
    let meta = record("session_meta", meta);
    writeln!(file, "{}", at("2026-09-19T11:00:00Z", meta)).unwrap();
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
    let indexed: Value =
        serde_json::from_str(&cli(&scratch, &["index", "backfill", "--engine", "codex"])).unwrap();
    assert_eq!(indexed["indexed"], 1, "{indexed}");
    assert_eq!(indexed["errors"], 0, "{indexed}");
    (scratch, path)
}

fn run(scratch: &Scratch, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gaal"))
        .args(args)
        .env("HOME", scratch.0.join("home"))
        .env("GAAL_HOME", scratch.0.join("gaal"))
        .env_remove("CODEX_HOME")
        .output()
        .unwrap()
}

fn read_events(scratch: &Scratch, session: &str, since: &str, before: &str) -> Value {
    serde_json::from_str(&cli(scratch, &event_args(session, since, before))).unwrap()
}

fn event_args<'a>(session: &'a str, since: &'a str, before: &'a str) -> Vec<&'a str> {
    vec![
        "activity",
        "--session",
        session,
        "--since",
        since,
        "--before",
        before,
        "--events",
    ]
}

fn task_event_args() -> Vec<&'static str> {
    let mut args = event_args(SHORT, START, END);
    args.push("--include-tasks");
    args
}

fn reject(output: Output, reason: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(stderr.contains(reason), "{stderr}");
}

fn reject_source(scratch: &Scratch, reason: &str) {
    reject(
        run(
            scratch,
            &[
                "activity",
                "--session",
                SHORT,
                "--since",
                START,
                "--before",
                END,
                "--events",
            ],
        ),
        reason,
    );
}

#[test]
fn events_keep_exact_boundaries_and_source_order_without_turn_context() {
    let since = "2026-09-19T16:00:00.1234567891+04:00";
    let lower = "2026-09-19T12:00:00.1234567891Z";
    let later = "2026-09-19T12:00:00.1234567892Z";
    let before = "2026-09-19T12:00:00.1234567893Z";
    let long_message = format!("  {}\n", "Report detail. ".repeat(2048));
    let mut reasoning = message("assistant", "OMIT_REASONING");
    reasoning["payload"]["phase"] = json!("analysis");
    let mut prompt = at(lower, message("user", "At the lower bound"));
    prompt["payload"]["timestamp"] = json!(since);
    let (scratch, path) = fixture(&[
        at(
            "2026-09-19T12:00:00.1234567890Z",
            message("user", "OMIT_CARRIED_IN_PROMPT"),
        ),
        at(lower, legacy("user", "OMIT_CARRIED_IN_PROMPT")),
        at(later, message("assistant", &long_message)),
        at(lower, legacy("assistant", "  Legacy reply.\n")),
        prompt,
        at(before, message("assistant", "OMIT_AT_UPPER_BOUND")),
        at(later, reasoning),
        at(later, setup()),
        at(later, completion("OMIT_TASK_COMPLETE_COPY")),
        at(
            later,
            record(
                "inter_agent_communication_metadata",
                json!({"trigger_turn":true}),
            ),
        ),
        at(later, task("OMIT_INHERITED_TASK")),
        at(
            later,
            record(
                "event_msg",
                json!({"type":"item_completed","item":{"type":"AgentMessage","text":"OMIT_ITEM_MIRROR"}}),
            ),
        ),
        at(
            later,
            record(
                "response_item",
                json!({"type":"function_call","name":"exec_command","call_id":"a","arguments":"OMIT_COMMAND"}),
            ),
        ),
        at(
            later,
            record(
                "response_item",
                json!({"type":"function_call_output","call_id":"a","output":"OMIT_TOOL_RESULT"}),
            ),
        ),
        at(
            later,
            record("compacted", json!({"message":"OMIT_SUMMARY"})),
        ),
        at(
            later,
            record(
                "response_item",
                json!({"type":"message","role":"user","content":[{"type":"input_image","image_url":"OMIT_IMAGE"}]}),
            ),
        ),
    ]);
    let output = read_events(&scratch, ROOT_ID, since, before);
    assert_eq!(
        output,
        json!({
            "schema":"gaal.activity.events.v1",
            "session_id":SHORT,
            "thread_id":ROOT_ID,
            "engine":"codex",
            "source_path":path,
            "query_window":{"since":since,"before":before,"semantics":"[since,before)"},
            "events":[
                {"ts":later,"role":"assistant","text":long_message},
                {"ts":lower,"role":"assistant","text":"  Legacy reply.\n"},
                {"ts":lower,"role":"user","text":"At the lower bound"}
            ]
        })
    );
    assert!(!scratch.0.join("gaal/data/activity").exists());
}

#[test]
fn events_drop_copied_parent_messages_even_when_their_timestamps_match() {
    let parent = "019e0000-0000-7000-8000-000000000099";
    let (scratch, _) = fixture_with_meta(
        json!({"id": ROOT_ID, "forked_from_id": parent, "subagent_history_start_ordinal": 4}),
        &[
            at(START, record("session_meta", json!({"id": parent}))),
            at(START, message("user", "Inherited prompt")),
            at(START, message("assistant", "Inherited reply")),
            at(START, message("assistant", "Local reply")),
        ],
    );
    let output = read_events(&scratch, SHORT, START, END);
    assert_eq!(
        output["events"],
        json!([{"ts":START,"role":"assistant","text":"Local reply"}])
    );
}

fn spawned_meta(thread: &str, parent: &str, session: &str, depth: u64) -> Value {
    json!({
        "id":thread,
        "session_id":session,
        "parent_thread_id":parent,
        "thread_source":"subagent",
        "multi_agent_version":"v2",
        "history_mode":"paginated",
        "source":{"subagent":{"thread_spawn":{"parent_thread_id":parent,"depth":depth}}}
    })
}

fn trigger(enabled: bool) -> Value {
    record(
        "inter_agent_communication_metadata",
        json!({"trigger_turn":enabled}),
    )
}

#[test]
fn events_read_v2_child_turns_without_importing_task_messages() {
    let (scratch, path) = fixture_with_meta(
        spawned_meta(ROOT_ID, CHILD_ID, CHILD_ID, 1),
        &[
            at(
                START,
                record(
                    "event_msg",
                    json!({"type":"task_started","turn_id":ROOT_ID}),
                ),
            ),
            at(START, setup()),
            at(START, message("system", "OMIT_SYSTEM")),
            at(START, message("developer", "OMIT_DEVELOPER")),
            at(START, trigger(true)),
            at(
                START,
                task("Message Type: NEW_TASK\nPayload:\nReview the draft."),
            ),
            at(START, trigger(false)),
            at(START, task("OMIT_STATUS")),
            at(START, task("OMIT_UNPAIRED")),
            at(START, trigger(true)),
            at(
                START,
                record(
                    "response_item",
                    json!({"type":"reasoning","summary":[{"type":"summary_text","text":"OMIT_REASONING"}]}),
                ),
            ),
            at(START, task("OMIT_NOT_ADJACENT")),
            at(
                START,
                record(
                    "response_item",
                    json!({"type":"function_call_output","call_id":"x","output":"OMIT_TOOL_OUTPUT"}),
                ),
            ),
            at(START, message("assistant", "  Child response.\n")),
            at(START, trigger(true)),
            at(START, task("Review the appendix.")),
            at(
                START,
                message("user", "Message Type: NEW_TASK is printed in my log."),
            ),
            at(END, trigger(true)),
            at(END, task("OMIT_AT_UPPER_BOUND")),
        ],
    );
    let output = read_events(&scratch, ROOT_ID, START, END);
    assert_eq!(output["thread_id"], ROOT_ID);
    assert_eq!(
        output["events"],
        json!([
            {"ts":START,"role":"assistant","text":"  Child response.\n"},
            {"ts":START,"role":"user","text":"Message Type: NEW_TASK is printed in my log."}
        ])
    );

    let args = task_event_args();
    let opted_in: Value = serde_json::from_str(&cli(&scratch, &args)).unwrap();
    assert_eq!(
        opted_in["events"],
        json!([
            {"ts":START,"role":"task","text":"Message Type: NEW_TASK\nPayload:\nReview the draft."},
            {"ts":START,"role":"assistant","text":"  Child response.\n"},
            {"ts":START,"role":"task","text":"Review the appendix."},
            {"ts":START,"role":"user","text":"Message Type: NEW_TASK is printed in my log."}
        ])
    );

    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{}", at(START, trigger(true))).unwrap();
    writeln!(file, "{}", task("Task with no source timestamp")).unwrap();
    let default_after: Value = read_events(&scratch, ROOT_ID, START, END);
    assert_eq!(output, default_after);
    reject(
        run(&scratch, &args),
        "missing or invalid Codex message timestamp",
    );
}

#[test]
fn events_verify_v2_nested_threads_without_reading_inherited_turns() {
    let parent = "019e0001-0000-7000-8000-000000000012";
    let root = "019e0000-0000-7000-8000-000000000013";
    let other = "019e0000-0000-7000-8000-000000000014";
    let mut meta = spawned_meta(ROOT_ID, parent, root, 2);
    meta["forked_from_id"] = json!(parent);
    meta["subagent_history_start_ordinal"] = json!(9);
    let mut inherited = spawned_meta(parent, root, root, 1);
    inherited["forked_from_id"] = json!(root);
    inherited["subagent_history_start_ordinal"] = json!(3);
    let (scratch, path) = fixture_with_meta(
        meta,
        &[
            at(START, record("session_meta", inherited)),
            at(
                START,
                record("session_meta", json!({"id":root,"session_id":root})),
            ),
            at(
                START,
                record("event_msg", json!({"type":"task_started","turn_id":parent})),
            ),
            at(START, message("user", "OMIT_COPIED_PROMPT")),
            at(START, message("assistant", "OMIT_COPIED_REPLY")),
            at(START, trigger(true)),
            at(START, task("OMIT_COPIED_TASK")),
            at(START, trigger(true)),
            at(START, task("OMIT_TRIGGER_BEFORE_CHILD_SCOPE")),
            at(START, message("assistant", "Child reply")),
        ],
    );
    let output = read_events(&scratch, SHORT, START, END);
    assert_eq!(
        output["events"],
        json!([{"ts":START,"role":"assistant","text":"Child reply"}])
    );
    let opted_in: Value = serde_json::from_str(&cli(&scratch, &task_event_args())).unwrap();
    assert_eq!(opted_in, output);

    let source = fs::read_to_string(&path).unwrap();
    let (first, rest) = source.split_once('\n').unwrap();
    let meta: Value = serde_json::from_str(first).unwrap();
    let rewrite = |meta: &Value| fs::write(&path, format!("{meta}\n{rest}")).unwrap();

    let mut wrong = meta.clone();
    wrong["session_id"] = json!(parent);
    rewrite(&wrong);
    reject_source(&scratch, "conflicting native Codex thread IDs");

    let mut wrong = meta.clone();
    wrong["payload"]["parent_thread_id"] = json!(other);
    rewrite(&wrong);
    reject_source(&scratch, "conflicting Codex parent thread IDs");

    let mut wrong = meta;
    wrong["payload"]["session_id"] = json!(other);
    rewrite(&wrong);
    reject_source(&scratch, "conflicting Codex root session IDs");
}

#[test]
fn events_support_moved_compressed_sources_and_stable_growth() {
    let (scratch, path) = fixture(&[at(START, message("user", "First"))]);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", at(START, message("assistant", "Appended"))).unwrap();
    drop(file);
    let before_move = read_events(&scratch, SHORT, START, END);
    assert_eq!(before_move["events"].as_array().unwrap().len(), 2);
    let archive = path.with_extension("jsonl.zst");
    let source = fs::read(&path).unwrap();
    let (first, rest) = source.split_at(42);
    let mut compressed = zstd::encode_all(first, 1).unwrap();
    compressed.extend(zstd::encode_all(rest, 1).unwrap());
    fs::write(&archive, &compressed).unwrap();
    fs::remove_file(path).unwrap();
    let output = read_events(&scratch, SHORT, START, END);
    assert_eq!(output["source_path"], json!(archive));
    assert_eq!(output["events"], before_move["events"]);

    compressed.pop();
    fs::write(archive, &compressed).unwrap();
    reject_source(&scratch, "failed to read Codex JSONL line");
}

#[test]
fn markdown_activity_keeps_fractional_windows_and_distinct_paths() {
    let (scratch, _) = fixture(&[
        at("2026-09-19T12:00:00.15Z", message("user", "Prompt")),
        at("2026-09-19T12:00:00.25Z", message("assistant", "Reply")),
    ]);
    let render = |since: &str, before: &str| -> Value {
        serde_json::from_str(&cli(
            &scratch,
            &[
                "activity",
                "--session",
                SHORT,
                "--since",
                since,
                "--before",
                before,
            ],
        ))
        .unwrap()
    };
    let first = render("2026-09-19T12:00:00.1Z", "2026-09-19T12:00:00.2Z");
    let second = render("2026-09-19T12:00:00.2Z", "2026-09-19T12:00:00.3Z");
    assert_eq!(first["query_window"]["since"], "2026-09-19T12:00:00.100Z");
    assert_eq!(first["query_window"]["before"], "2026-09-19T12:00:00.200Z");
    assert_ne!(first["path"], second["path"]);
    let second_md = fs::read_to_string(second["path"].as_str().unwrap()).unwrap();
    assert!(second_md.contains("Prompt") && second_md.contains("Reply"));
}

#[test]
fn events_tool_only_windows_succeed_and_unsupported_engines_fail() {
    let (scratch, _) = fixture(&[at(
        START,
        record(
            "response_item",
            json!({"type":"function_call","name":"exec_command","call_id":"a"}),
        ),
    )]);
    let output = read_events(&scratch, SHORT, START, END);
    assert_eq!(output["events"], json!([]));
    let conn = rusqlite::Connection::open(scratch.0.join("gaal/index.db")).unwrap();
    conn.execute("UPDATE sessions SET engine = 'claude'", [])
        .unwrap();
    reject_source(&scratch, "supports only Codex");
}

#[test]
fn events_refuse_invalid_windows_and_incompatible_flags() {
    let scratch = Scratch::new();
    reject(run(&scratch, &["activity", "--include-tasks"]), "--events");
    reject(
        run(
            &scratch,
            &[
                "activity",
                "--inventory",
                "--since",
                START,
                "--before",
                END,
                "--include-tasks",
            ],
        ),
        "--events",
    );
    reject(
        run(
            &scratch,
            &["activity", "--events", "--session", SHORT, "--before", END],
        ),
        "--since",
    );
    reject(
        run(
            &scratch,
            &["activity", "--events", "--session", SHORT, "--since", START],
        ),
        "--before",
    );
    for invalid in ["1d", "2026-09-19T12:00:00", END] {
        reject(
            run(
                &scratch,
                &[
                    "activity",
                    "--events",
                    "--session",
                    SHORT,
                    "--since",
                    invalid,
                    "--before",
                    END,
                ],
            ),
            "--since",
        );
    }
    for other in [
        vec!["--stdout"],
        vec!["--human"],
        vec!["--force"],
        vec!["--skip-subagents"],
        vec!["--limit", "250"],
        vec!["--engine", "codex"],
        vec!["--cwd", "/synthetic"],
    ] {
        let mut args = vec![
            "activity",
            "--events",
            "--session",
            SHORT,
            "--since",
            START,
            "--before",
            END,
        ];
        args.extend(&other);
        reject(run(&scratch, &args), other[0]);
    }
    reject(
        run(
            &scratch,
            &[
                "--human",
                "activity",
                "--events",
                "--session",
                SHORT,
                "--since",
                START,
                "--before",
                END,
            ],
        ),
        "conflicts with --human",
    );
}

#[test]
fn events_reject_wrong_threads_corruption_and_ambiguous_message_timestamps() {
    let (scratch, path) = fixture(&[at(START, message("user", "An indexed prompt"))]);
    let source = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        source.replace(ROOT_ID, "019f0001-0000-7000-8000-000000000011"),
    )
    .unwrap();
    reject_source(&scratch, "source identity does not match indexed thread");
    fs::write(&path, format!("{source}{{\"type\":")).unwrap();
    reject_source(&scratch, "malformed Codex JSON");
    fs::write(
        &path,
        format!("{source}{}\n", message("assistant", "No source timestamp")),
    )
    .unwrap();
    reject_source(&scratch, "invalid Codex message timestamp");
    let mut conflicted = at(START, message("assistant", "Two different timestamps"));
    conflicted["payload"]["timestamp"] = json!(END);
    fs::write(&path, format!("{source}{conflicted}\n")).unwrap();
    reject_source(&scratch, "conflicting or invalid Codex message timestamps");
    fs::write(&path, source.lines().next().unwrap()).unwrap();
    reject_source(&scratch, "shorter than its indexed prefix");
}
