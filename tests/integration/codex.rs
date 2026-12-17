//! Synthetic rollout shapes; no private session content is used here.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gaal::parser::{codex, ContentBlock, EventKind, SessionEvent};
use serde_json::{json, Value};

#[path = "codex_activity_events.rs"]
mod codex_activity_events;
#[path = "codex_activity_inventory.rs"]
mod codex_activity_inventory;
#[path = "codex_identity.rs"]
mod codex_identity;
#[path = "codex_sources.rs"]
mod codex_sources;

const ROOT_ID: &str = "019f0000-0000-7000-8000-000000000011";
const CHILD_ID: &str = "019f0000-0000-7000-8000-000000000012";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        // Parallel test threads can receive the same wall-clock timestamp.
        let root = std::env::temp_dir().join(format!("gaal-codex-{:x}", rand::random::<u128>()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn record(kind: &str, payload: Value) -> Value {
    json!({"type":kind,"payload":payload})
}

fn message(role: &str, text: &str) -> Value {
    record(
        "response_item",
        json!({"type":"message","role":role,"content":[{"type":if role == "user" {"input_text"} else {"output_text"},"text":text}]}),
    )
}

fn legacy(role: &str, text: &str) -> Value {
    record(
        "event_msg",
        json!({"type":if role == "user" {"user_message"} else {"agent_message"},"message":text}),
    )
}

fn completion(text: &str) -> Value {
    record(
        "event_msg",
        json!({"type":"task_complete","last_agent_message":text}),
    )
}

fn task(text: &str) -> Value {
    record(
        "response_item",
        json!({"type":"agent_message","author":"parent","recipient":"child","content":[{"type":"input_text","text":text},{"type":"encrypted_content","encrypted_content":"SECRET_ENCRYPTED"}]}),
    )
}

fn setup() -> Value {
    record(
        "response_item",
        json!({"type":"message","role":"user","content":[
        {"type":"input_text","text":"<recommended_plugins>SETUP_PLUGINS</recommended_plugins>"},
        {"type":"input_text","text":"# AGENTS.md instructions for /synthetic\n<INSTRUCTIONS>SETUP_RULES</INSTRUCTIONS>"},
        {"type":"input_text","text":"<environment_context>SETUP_ENV</environment_context>"}
    ],"internal_chat_message_metadata_passthrough":{"content_item_kinds":["plugins.recommendations","agents_md.instructions","environments.environment_context"]}}),
    )
}

fn modern_rows(child: bool) -> Vec<Value> {
    let mut meta = json!({"id":if child {CHILD_ID} else {ROOT_ID},"cwd":"/synthetic","cli_version":"synthetic"});
    if child {
        meta["forked_from_id"] = json!(ROOT_ID);
    }
    let mut rows = vec![
        record("session_meta", meta),
        setup(),
        record(
            "turn_context",
            json!({"turn_id":"turn-one","model":"synthetic-model"}),
        ),
    ];
    if child {
        rows.push(record(
            "inter_agent_communication_metadata",
            json!({"trigger_turn":true}),
        ));
        rows.push(task("CHILD_TASK inspect parser"));
    } else {
        rows.push(record("response_item", json!({"type":"message","role":"user","content":[
            {"type":"input_text","text":"ROOT_PROMPT fix parser"},
            {"type":"input_text","text":"Keep timestamps."},
            {"type":"input_image","image_url":"data:image/png;base64,SECRET_IMAGE"}
        ],"internal_chat_message_metadata_passthrough":{"content_item_kinds":["user.text","user.text","user.image"]}})));
    }
    for (i, text) in [
        "Reading parser.",
        "Reproduced failure.",
        "Checking patch.",
        "FINAL_RESULT parser repaired.",
    ]
    .iter()
    .enumerate()
    {
        let id = format!("reply-{i}");
        rows.push(record(
            "event_msg",
            json!({"type":"item_completed","item":{"type":"AgentMessage","id":id,"text":text}}),
        ));
        let mut reply = message("assistant", text);
        reply["payload"]["id"] = json!(id);
        reply["payload"]["phase"] = json!(if i == 3 { "final_answer" } else { "commentary" });
        rows.push(reply);
    }
    rows.push(completion("FINAL_RESULT parser repaired."));
    rows
}

fn lines(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let mut row = row.clone();
            row["timestamp"] = json!(format!("2026-09-19T12:00:{i:02}Z"));
            format!("{row}\n")
        })
        .collect()
}

fn signatures(events: &[SessionEvent]) -> Vec<(String, String, Option<String>)> {
    events
        .iter()
        .filter_map(|event| {
            let (role, content) = match &event.kind {
                EventKind::UserMessage { content } => ("user", content),
                EventKind::AssistantMessage { content, .. } => ("assistant", content),
                EventKind::StopSignal { reason } => {
                    return Some(("stop".into(), reason.clone(), event.timestamp.clone()))
                }
                _ => return None,
            };
            let text = content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some((role.into(), text, event.timestamp.clone()))
        })
        .collect()
}

fn parse_rows(rows: &[Value]) -> Vec<SessionEvent> {
    let scratch = Scratch::new();
    let path = scratch.0.join("rollout.jsonl");
    fs::write(&path, lines(rows).concat()).unwrap();
    codex::parse_events(&path).unwrap()
}

#[test]
fn modern_codex_root_and_child_conversations_exclude_setup_and_mirrors() {
    for child in [false, true] {
        let events = parse_rows(&modern_rows(child));
        let visible = signatures(&events);
        assert_eq!(
            visible.iter().filter(|(role, _, _)| role == "user").count(),
            1,
            "child={child}: {visible:?}"
        );
        assert_eq!(
            visible
                .iter()
                .filter(|(role, _, _)| role == "assistant")
                .count(),
            4
        );
        assert_eq!(
            visible.iter().filter(|(role, _, _)| role == "stop").count(),
            1
        );
        assert_eq!(
            visible[0].1,
            if child {
                "CHILD_TASK inspect parser"
            } else {
                "ROOT_PROMPT fix parser\nKeep timestamps."
            }
        );
        assert_eq!(
            visible[0].2.as_deref(),
            Some(if child {
                "2026-09-19T12:00:04Z"
            } else {
                "2026-09-19T12:00:03Z"
            })
        );
        assert_eq!(
            visible[4].2.as_deref(),
            Some(if child {
                "2026-09-19T12:00:12Z"
            } else {
                "2026-09-19T12:00:11Z"
            })
        );
        assert!(!format!("{visible:?}").contains("SECRET"));
        assert!(!format!("{visible:?}").contains("SETUP"));
    }
}

fn cli(scratch: &Scratch, args: &[&str]) -> String {
    cli_with_codex_home(scratch, None, args)
}

fn cli_with_codex_home(scratch: &Scratch, codex_home: Option<&Path>, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gaal"));
    command
        .args(args)
        .env("HOME", scratch.0.join("home"))
        .env_remove("CODEX_HOME")
        .env("GAAL_HOME", scratch.0.join("gaal"));
    if let Some(path) = codex_home {
        command.env("CODEX_HOME", path);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn write_rollout(dir: &Path, id: &str, rows: &[Value]) {
    fs::write(
        dir.join(format!("rollout-2026-09-19T12-00-00-{id}.jsonl")),
        lines(rows).concat(),
    )
    .unwrap();
}

#[test]
fn modern_codex_isolated_index_uses_real_prompts() {
    let scratch = Scratch::new();
    let dir = scratch.0.join("home/.codex/sessions/2026/09/19");
    fs::create_dir_all(&dir).unwrap();
    write_rollout(&dir, ROOT_ID, &modern_rows(false));
    write_rollout(&dir, CHILD_ID, &modern_rows(true));
    let summary: Value =
        serde_json::from_str(&cli(&scratch, &["index", "backfill", "--engine", "codex"])).unwrap();
    assert_eq!(summary["indexed"], 2, "{summary}");
    assert_eq!(summary["errors"], 0);
    let sessions: Value = serde_json::from_str(&cli(&scratch, &["ls", "--all"])).unwrap();
    let sessions = sessions["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    for (suffix, prompt) in [
        ("00000011", "ROOT_PROMPT fix parser\nKeep timestamps."),
        ("00000012", "CHILD_TASK inspect parser"),
    ] {
        let session = sessions
            .iter()
            .find(|s| s["id"].as_str().unwrap().ends_with(suffix))
            .unwrap();
        assert_eq!(session["task"], prompt.replace('\n', " "), "{session}");
        let inspect: Value = serde_json::from_str(&cli(&scratch, &["inspect", suffix])).unwrap();
        assert_eq!(inspect["turns"], 1, "{inspect}");
        let conn = rusqlite::Connection::open_with_flags(
            scratch.0.join("gaal/index.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let first_prompt: String = conn.query_row("SELECT detail FROM facts WHERE session_id = ?1 AND fact_type = 'user_prompt' ORDER BY id LIMIT 1", [suffix], |row| row.get(0)).unwrap();
        assert_eq!(first_prompt, prompt);
        let replies: i64 = conn.query_row("SELECT count(*) FROM facts WHERE session_id = ?1 AND fact_type = 'assistant_reply'", [suffix], |row| row.get(0)).unwrap();
        assert_eq!(replies, 4);
        let transcript = cli(&scratch, &["transcript", suffix, "--stdout", "--force"]);
        let activity = cli(
            &scratch,
            &[
                "activity",
                "--session",
                suffix,
                "--since",
                "2026-09-19T12:00:00Z",
                "--before",
                "2026-09-19T12:01:00Z",
                "--stdout",
                "--force",
            ],
        );
        for rendered in [&transcript, &activity] {
            let conversation = rendered
                .split_once("Conversation\n")
                .expect("conversation section")
                .1;
            for text in [
                prompt,
                "Reading parser.",
                "Reproduced failure.",
                "Checking patch.",
                "FINAL_RESULT parser repaired.",
            ] {
                assert_eq!(
                    conversation.matches(text).count(),
                    1,
                    "text={text:?}\n{rendered}"
                );
            }
            assert!(!rendered.contains("SETUP"));
            assert!(!rendered.contains("SECRET"));
            assert!(rendered.contains("16:00"), "timestamp missing: {rendered}");
        }
    }
}

#[test]
fn codex_local_mirror_pairing_preserves_repeated_messages_and_turns() {
    let rows = vec![
        record("event_msg", json!({"type":"task_started","turn_id":"one"})),
        message("user", "Repeat prompt"),
        legacy("user", "Repeat prompt"),
        legacy("assistant", "Same reply"),
        message("assistant", "Same reply"),
        message("assistant", "Same reply"),
        message("assistant", "Same reply"),
        record("turn_context", json!({"turn_id":"one"})),
        completion("Same reply"),
        record("event_msg", json!({"type":"task_started","turn_id":"two"})),
        legacy("user", "Repeat prompt"),
        message("user", "Repeat prompt"),
        message("assistant", "Same reply"),
        legacy("assistant", "Same reply"),
        completion("Same reply"),
        legacy("user", "Legacy only"),
        legacy("assistant", "Legacy answer"),
        message("user", "Modern only"),
        message("assistant", "Modern answer"),
        message("user", "Completion only"),
        completion("Same reply"),
    ];
    let visible = signatures(&parse_rows(&rows));
    let conversation: Vec<_> = visible
        .iter()
        .filter(|(role, _, _)| role != "stop")
        .map(|(role, text, _)| (role.as_str(), text.as_str()))
        .collect();
    assert_eq!(
        conversation,
        vec![
            ("user", "Repeat prompt"),
            ("assistant", "Same reply"),
            ("assistant", "Same reply"),
            ("assistant", "Same reply"),
            ("user", "Repeat prompt"),
            ("assistant", "Same reply"),
            ("user", "Legacy only"),
            ("assistant", "Legacy answer"),
            ("user", "Modern only"),
            ("assistant", "Modern answer"),
            ("user", "Completion only"),
            ("assistant", "Same reply"),
        ]
    );
    assert_eq!(visible[0].2.as_deref(), Some("2026-09-19T12:00:01Z"));
    assert_eq!(visible[1].2.as_deref(), Some("2026-09-19T12:00:03Z"));
    assert_every_offset(&rows);
}

fn assert_every_offset(rows: &[Value]) {
    let scratch = Scratch::new();
    let path = scratch.0.join("rollout.jsonl");
    let lines = lines(rows);
    let full = lines.concat();
    fs::write(&path, &full).unwrap();
    let expected = signatures(&codex::parse_events(&path).unwrap());
    for split in 0..=lines.len() {
        let prefix = lines[..split].concat();
        fs::write(&path, &prefix).unwrap();
        let mut stitched = signatures(&codex::parse_events(&path).unwrap());
        fs::write(&path, &full).unwrap();
        stitched.extend(signatures(
            &codex::parse_events_from_offset(&path, prefix.len() as u64).unwrap(),
        ));
        assert_eq!(stitched, expected, "split after row {split}");
    }
}

#[test]
fn codex_offsets_preserve_modern_task_and_final_state() {
    assert_every_offset(&modern_rows(false));
    assert_every_offset(&modern_rows(true));
}

#[test]
fn codex_completion_compares_trimmed_text_but_preserves_response_whitespace() {
    let rows = vec![
        message("user", "A task"),
        message("assistant", "  Final answer.\n"),
        completion("Final answer.\n"),
        message("assistant", "A later reply"),
        completion("Final answer."),
    ];
    let visible = signatures(&parse_rows(&rows));
    assert_eq!(
        visible
            .iter()
            .filter(|(role, _, _)| role == "assistant")
            .count(),
        3
    );
    assert_eq!(visible[1].1, "  Final answer.\n");
    assert_eq!(visible[1].2.as_deref(), Some("2026-09-19T12:00:01Z"));
    assert_every_offset(&rows);
}

#[test]
fn codex_repeated_same_source_prompts_and_idless_task_boundaries_are_real() {
    let rows = vec![
        message("user", "Again"),
        message("user", "Again"),
        legacy("user", "Once more"),
        legacy("user", "Once more"),
        completion("Done"),
        record("event_msg", json!({"type":"task_started"})),
        completion("Done"),
    ];
    let visible = signatures(&parse_rows(&rows));
    assert_eq!(
        visible.iter().filter(|(role, _, _)| role == "user").count(),
        4
    );
    assert_eq!(
        visible
            .iter()
            .filter(|(role, _, _)| role == "assistant")
            .count(),
        2
    );
    assert_every_offset(&rows);
}

#[test]
fn codex_image_only_user_mirrors_have_a_placeholder_without_image_data() {
    let rows = vec![
        record(
            "response_item",
            json!({"type":"message","role":"user","content":[{"type":"input_image","image_url":"SECRET_IMAGE"}]}),
        ),
        record(
            "event_msg",
            json!({"type":"user_message","message":"","images":["SECRET_IMAGE"]}),
        ),
    ];
    let visible = signatures(&parse_rows(&rows));
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].1, "[Image]");
    assert_every_offset(&rows);
}

#[test]
fn codex_task_carrier_requires_and_consumes_trigger() {
    let rows = vec![
        task("No metadata"),
        record(
            "inter_agent_communication_metadata",
            json!({"trigger_turn":false}),
        ),
        task("Report"),
        record(
            "inter_agent_communication_metadata",
            json!({"trigger_turn":true}),
        ),
        task("Real task"),
        task("No reused trigger"),
        record(
            "inter_agent_communication_metadata",
            json!({"trigger_turn":true}),
        ),
        message("assistant", "Intervening reply"),
        task("Stale task"),
    ];
    let visible = signatures(&parse_rows(&rows));
    assert_eq!(visible.len(), 2);
    assert_eq!(
        (&visible[0].0, &visible[0].1),
        (&"user".into(), &"Real task".into())
    );
    assert_eq!(visible[1].1, "Intervening reply");
    assert_every_offset(&rows);
}

#[test]
fn codex_text_filtering_is_block_scoped_and_does_not_expose_opaque_data() {
    let mut mixed = setup();
    mixed["payload"]["content"][1]["text"] = json!("<instructions>Actual request</instructions>");
    mixed["payload"]["internal_chat_message_metadata_passthrough"]["content_item_kinds"][1] =
        json!("user.text");
    let mut explicit = message(
        "user",
        "<environment_context>Quoted actual request</environment_context>",
    );
    explicit["payload"]["internal_chat_message_metadata_passthrough"] =
        json!({"content_item_kinds":["user.text"]});
    let mut misaligned = setup();
    misaligned["payload"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"input_text","text":"SETUP_EXTRA"}));
    let mut fallback = setup();
    fallback["payload"]
        .as_object_mut()
        .unwrap()
        .remove("internal_chat_message_metadata_passthrough");
    let mut analysis = message("assistant", "SECRET_REASONING");
    analysis["payload"]["channel"] = json!("analysis");
    let mut reasoning = message("assistant", "SECRET_REASONING");
    reasoning["payload"]["phase"] = json!("reasoning");
    let rows = vec![
        setup(),
        fallback,
        misaligned,
        mixed,
        explicit,
        message("user", "<custom>Keep arbitrary XML</custom>"),
        message(
            "user",
            "# AGENTS.md instructions for a requested example, not a setup wrapper",
        ),
        message("system", "SECRET_SYSTEM"),
        message("developer", "SECRET_DEVELOPER"),
        analysis,
        reasoning,
        record(
            "response_item",
            json!({"type":"message","role":"user","content":[{"type":"unknown","text":"SECRET_UNKNOWN"},{"type":"encrypted_content","encrypted_content":"SECRET_CIPHER"}]}),
        ),
        record(
            "response_item",
            json!({"type":"message","role":"user","content":[{"type":"input_image","image_url":"SECRET_IMAGE"}]}),
        ),
    ];
    let visible = signatures(&parse_rows(&rows));
    assert_eq!(
        visible
            .iter()
            .map(|(_, text, _)| text.as_str())
            .collect::<Vec<_>>(),
        vec![
            "<instructions>Actual request</instructions>",
            "<environment_context>Quoted actual request</environment_context>",
            "<custom>Keep arbitrary XML</custom>",
            "# AGENTS.md instructions for a requested example, not a setup wrapper",
            "[Image]",
        ]
    );
    assert!(!format!("{visible:?}").contains("SECRET"));
}

#[test]
fn codex_mirrors_respect_ids_and_distinct_turn_boundaries() {
    let mut old = legacy("assistant", "Identical");
    old["payload"]["id"] = json!("a");
    let mut new = message("assistant", "Identical");
    new["payload"]["id"] = json!("b");
    let rows = vec![
        record("turn_context", json!({"turn_id":"one"})),
        old,
        new,
        record("turn_context", json!({"turn_id":"two"})),
        completion("Identical"),
        record("turn_context", json!({"turn_id":"three"})),
        legacy("user", "Same prompt"),
        record("turn_context", json!({"turn_id":"four"})),
        message("user", "Same prompt"),
    ];
    let visible = signatures(&parse_rows(&rows));
    assert_eq!(
        visible
            .iter()
            .filter(|(role, _, _)| role == "assistant")
            .count(),
        3
    );
    assert_eq!(
        visible.iter().filter(|(role, _, _)| role == "user").count(),
        2
    );
    assert_every_offset(&rows);
}

#[test]
fn codex_inherited_modern_prefix_does_not_seed_child_conversation_state() {
    let mut child = modern_rows(true);
    let inherited = vec![
        message("user", "CHILD_TASK inspect parser"),
        message("assistant", "FINAL_RESULT parser repaired."),
        record(
            "inter_agent_communication_metadata",
            json!({"trigger_turn":true}),
        ),
    ];
    child.splice(1..1, inherited);
    let visible = signatures(&parse_rows(&child));
    assert_eq!(
        visible.iter().filter(|(role, _, _)| role == "user").count(),
        1
    );
    assert_eq!(
        visible
            .iter()
            .filter(|(role, _, _)| role == "assistant")
            .count(),
        4
    );
    assert_every_offset(&child);
}
