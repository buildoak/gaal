//! Black-box repair tests. All logs and databases are synthetic, each run gets
//! its own CODEX_HOME, HOME, GAAL_HOME and search directory.
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::{json, Value};

const ROOT: &str = "019e0000-0000-7000-8000-00000000a001";
const CHILD: &str = "019e0000-0000-7000-8000-00000000a002";
const OTHER: &str = "019e0001-0000-7000-8000-00000000a001";
const SHORT: &str = "0000a001";
const TS: &str = "2026-12-01T11:00:00Z";

struct Profile(PathBuf);

impl Profile {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("gaal-repair-{:x}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        fs::create_dir_all(dir.join("codex/sessions/2026/12/01")).unwrap();
        fs::create_dir(dir.join("codex/archived_sessions")).unwrap();
        Self(dir)
    }
    fn path(&self, id: &str) -> PathBuf {
        self.0.join(format!(
            "codex/sessions/2026/12/01/rollout-2026-12-01T11-00-00-{id}.jsonl"
        ))
    }
    fn db(&self) -> Connection {
        Connection::open(self.0.join("gaal/index.db")).unwrap()
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gaal"))
            .args(args)
            .env("HOME", &self.0)
            .env("CODEX_HOME", self.0.join("codex"))
            .env("GAAL_HOME", self.0.join("gaal"))
            .output()
            .unwrap()
    }
    fn cli(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn backfill(&self, options: &[&str]) -> Value {
        let mut args = vec!["index", "backfill", "--engine", "codex"];
        args.extend_from_slice(options);
        self.cli(&args)
    }
    fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |row| row.get(0)).unwrap()
    }
    fn text(&self, sql: &str) -> String {
        self.db().query_row(sql, [], |row| row.get(0)).unwrap()
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn record(kind: &str, payload: Value) -> String {
    format!(
        "{}\n",
        json!({"timestamp":TS,"type":kind,"payload":payload})
    )
}
fn header(id: &str) -> String {
    record("session_meta", json!({"id":id,"cwd":"/example"}))
}
fn start(turn: &str, model: &str) -> String {
    record("event_msg", json!({"type":"task_started","turn_id":turn}))
        + &record(
            "turn_context",
            json!({"turn_id":turn,"model":model,"effort":"high"}),
        )
        + &record(
            "event_msg",
            json!({"type":"user_message","message":format!("prompt-{turn}")}),
        )
}
fn command(turn: &str, id: &str) -> String {
    record(
        "event_msg",
        json!({"type":"item_completed","turn_id":turn,"item":{
            "type":"CommandExecution","id":id,"command":"printf evidence","status":"completed","exit_code":0
        }}),
    )
}
fn usage(total: i64) -> String {
    record(
        "event_msg",
        json!({"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total},
            "last_token_usage":{"input_tokens":10,"cached_input_tokens":3,"output_tokens":2}
        }}),
    )
}
fn completion(turn: &str) -> String {
    record(
        "event_msg",
        json!({"type":"task_complete","turn_id":turn,"last_agent_message":format!("answer-{turn}")}),
    )
}
fn plain() -> String {
    header(ROOT)
        + &start("one", "astra")
        + &command("one", "exec-1")
        + &usage(12)
        + &completion("one")
}
fn append(path: &Path, text: &str) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}
fn assert_failed(out: Output, expected: &str) {
    assert!(!out.status.success(), "expected failure for {expected}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(expected), "{err}");
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["errors"], 1, "{summary}");
}

#[test]
fn dry_run_is_read_only_and_force_repairs_past_the_cursor() {
    let p = Profile::new();
    let path = p.path(ROOT);
    fs::write(&path, plain()).unwrap();
    let out = p.0.join("markdown");
    let plan = p.backfill(&[
        "--dry-run",
        "--force",
        "--output-dir",
        out.to_str().unwrap(),
    ]);
    assert_eq!(plan["would_index"], 1);
    assert_eq!(plan["indexed"], 0);
    assert_eq!(plan["missing_rows"], 1);
    assert!(!p.0.join("gaal").exists());
    assert!(!out.exists());

    assert_eq!(p.backfill(&[])["indexed"], 1);
    p.db()
        .execute_batch(
            "
        UPDATE meta SET value='4102444800' WHERE key='backfill:codex';
        DELETE FROM command_executions;
        DELETE FROM facts WHERE fact_type='command';
        INSERT INTO session_tags VALUES('0000a001','audited');
        INSERT INTO handoffs(session_id,headline) VALUES('0000a001','preserve');
        INSERT INTO session_aliases VALUES('oldalias','0000a001','codex','legacy',0,0);
    ",
        )
        .unwrap();
    let before = fs::read(p.0.join("gaal/index.db")).unwrap();
    assert_eq!(p.backfill(&["--dry-run"])["would_index"], 0);
    assert_eq!(p.backfill(&["--force", "--dry-run"])["would_index"], 1);
    assert_eq!(fs::read(p.0.join("gaal/index.db")).unwrap(), before);

    for _ in 0..2 {
        assert_eq!(p.backfill(&["--force"])["indexed"], 1);
        for table in [
            "command_executions",
            "codex_turns",
            "session_tags",
            "handoffs",
            "session_aliases",
        ] {
            assert_eq!(
                p.count(&format!("SELECT count(*) FROM {table}")),
                1,
                "{table}"
            );
        }
        assert_eq!(
            p.count("SELECT count(*) FROM facts WHERE fact_type='command'"),
            1
        );
        assert_eq!(p.count("SELECT count(*) FROM pragma_foreign_key_check"), 0);
    }
    assert_eq!(p.backfill(&[])["indexed"], 0);
}

#[test]
fn moves_and_compression_use_full_uuid_preserve_facts_and_reject_collisions() {
    let p = Profile::new();
    let path = p.path(ROOT);
    fs::write(&path, plain()).unwrap();
    p.backfill(&[]);
    let archive =
        p.0.join("codex/archived_sessions")
            .join(path.file_name().unwrap())
            .with_extension("jsonl.zst");
    fs::write(&archive, zstd::encode_all(plain().as_bytes(), 1).unwrap()).unwrap();
    fs::remove_file(&path).unwrap();
    let plan = p.backfill(&["--dry-run", "--force"]);
    assert_eq!(plan["moved"], 1);
    assert_eq!(plan["compressed"], 1);
    p.cli(&["index", "reindex", SHORT]);
    assert_eq!(
        p.text("SELECT jsonl_path FROM sessions"),
        archive.to_string_lossy()
    );
    assert_eq!(
        p.count("SELECT last_indexed_offset FROM sessions") as u64,
        archive.metadata().unwrap().len()
    );
    assert_eq!(p.backfill(&[])["indexed"], 0);

    fs::write(&archive, b"invalid zstd").unwrap();
    assert_failed(
        p.run(&["index", "backfill", "--engine", "codex", "--force"]),
        "error 0000a001",
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);
    fs::remove_file(&archive).unwrap();
    fs::write(p.path(OTHER), plain().replace(ROOT, OTHER)).unwrap();
    assert_failed(
        p.run(&[
            "index",
            "backfill",
            "--engine",
            "codex",
            "--dry-run",
            "--force",
        ]),
        "index collision",
    );
    assert_failed(
        p.run(&["index", "backfill", "--engine", "codex", "--force"]),
        "index collision",
    );
    assert_eq!(
        p.text("SELECT jsonl_path FROM sessions"),
        archive.to_string_lossy()
    );
    fs::remove_file(p.path(OTHER)).unwrap();
    fs::write(&path, plain()).unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 1);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='codex:rescan' OR key LIKE 'codex:retry:%'"),
        0
    );
}

#[test]
fn failed_replacement_rolls_back_then_retries_even_if_stamp_matches() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    p.backfill(&[]);
    let old = p.count("SELECT fact_id FROM command_executions");
    p.db()
        .execute_batch(
            "
        UPDATE meta SET value='4102444800' WHERE key='backfill:codex';
        CREATE TRIGGER interrupt BEFORE INSERT ON command_executions
        BEGIN SELECT RAISE(ABORT,'fixture interrupted'); END;
    ",
        )
        .unwrap();
    assert_failed(
        p.run(&["index", "backfill", "--engine", "codex", "--force"]),
        "fixture interrupted",
    );
    assert_eq!(p.count("SELECT fact_id FROM command_executions"), old);
    assert_eq!(p.count("SELECT count(*) FROM codex_turns"), 1);
    assert_eq!(
        p.text("SELECT value FROM meta WHERE key='backfill:codex'"),
        "4102444800"
    );
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='search:pending'"),
        0
    );
    p.db().execute_batch("DROP TRIGGER interrupt;").unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 1);
    assert_ne!(p.count("SELECT fact_id FROM command_executions"), old);
    assert_eq!(p.backfill(&[])["indexed"], 0);
}

#[test]
fn partial_tail_same_size_rewrite_and_stale_offset_are_repaired() {
    let p = Profile::new();
    let path = p.path(ROOT);
    let first = header(ROOT) + &start("one", "astra");
    let item = command("one", "exec-1");
    fs::write(&path, first.clone() + &item[..35]).unwrap();
    p.backfill(&[]);
    assert_eq!(
        p.count("SELECT last_indexed_offset FROM sessions"),
        first.len() as i64
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 0);
    append(&path, item[35..].trim_end());
    p.backfill(&[]);
    assert_eq!(
        p.count("SELECT last_indexed_offset FROM sessions") as u64,
        path.metadata().unwrap().len()
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);

    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("exec-1", "exec-2")).unwrap();
    File::open(&path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(1))
        .unwrap();
    p.backfill(&["--since", "2026-01-01"]);
    assert_eq!(
        p.text("SELECT execution_id FROM command_executions"),
        "exec-2"
    );
    #[cfg(unix)]
    {
        let old = path.metadata().unwrap().modified().unwrap();
        fs::write(&path, text.replace("exec-1", "exec-3")).unwrap();
        File::open(&path).unwrap().set_modified(old).unwrap();
        assert_eq!(p.backfill(&[])["indexed"], 1);
        assert_eq!(
            p.text("SELECT execution_id FROM command_executions"),
            "exec-3"
        );
    }

    p.db()
        .execute_batch("UPDATE sessions SET last_indexed_offset=-1;")
        .unwrap();
    assert_eq!(p.backfill(&["--since", "2026-01-01"])["indexed"], 1);
    assert_eq!(
        p.count("SELECT last_indexed_offset FROM sessions") as u64,
        path.metadata().unwrap().len()
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);
}

#[test]
fn filtered_pass_does_not_skip_old_parent_or_discard_command_only_child() {
    let p = Profile::new();
    let child = record(
        "session_meta",
        json!({"id":CHILD,"parent_thread_id":ROOT,"agent_role":"scout"}),
    ) + &command("two", "exec-2");
    fs::write(p.path(CHILD), child).unwrap();
    fs::write(p.path(ROOT), plain().replace("2026-12-01", "2026-11-01")).unwrap();
    let plan = p.backfill(&["--since", "2026-12-01", "--force"]);
    assert_eq!(plan["indexed"], 1);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='backfill:codex'"),
        0
    );
    assert_eq!(
        p.count(
            "SELECT count(*) FROM sessions WHERE session_type='subagent' AND parent_id IS NULL"
        ),
        1
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);
    p.backfill(&[]);
    assert_eq!(
        p.count("SELECT count(*) FROM sessions WHERE session_type='coordinator'"),
        1
    );
    assert_eq!(
        p.text("SELECT parent_id FROM sessions WHERE subagent_type='scout'"),
        SHORT
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 2);
    assert_eq!(p.count("SELECT count(*) FROM pragma_foreign_key_check"), 0);
}

// Ignore only generated SQLite ids. Turn numbers, prompt order, per-turn model
// provenance, command attribution and aggregate counters must agree exactly.
fn normalized(p: &Profile) -> Value {
    let sql = "
      SELECT json_array(
        (SELECT json_array(model,cwd,started_at,ended_at,exit_signal,last_event_at,
          total_input_tokens,total_output_tokens,cache_read_tokens,cache_creation_tokens,
          reasoning_tokens,total_tools,total_turns,peak_context,last_indexed_offset)
         FROM sessions),
        (SELECT json_group_array(json_array(ts,turn_number,fact_type,subject,detail,
          exit_code,success,execution_id,turn_id,model,effort) ORDER BY f.id)
         FROM facts f LEFT JOIN command_executions c ON c.fact_id=f.id),
        (SELECT json_group_array(json_array(turn_id,model,effort,ts) ORDER BY turn_id)
         FROM codex_turns)
      )";
    serde_json::from_str(&p.text(sql)).unwrap()
}

#[test]
fn active_multi_turn_replay_matches_a_clean_rebuild_and_falls_back_on_rewrite() {
    let p = Profile::new();
    let path = p.path(ROOT);
    // Historical roots can carry an ordinal even though all records belong
    // to the root. It must not suppress the first task or later appends.
    let root = record(
        "session_meta",
        json!({"id": ROOT,"cwd":"/example","subagent_history_start_ordinal":99}),
    );
    let text = plain().replace(&header(ROOT), &root)
        + &record("ignored", json!({"padding":"x".repeat(8 * 1024 * 1024)}))
        + &start("two", "astra-next")
        + &usage(12) // repeated cumulative total across the checkpoint
        + &command("two", "exec-2");
    fs::write(&path, &text).unwrap();
    p.backfill(&[]);
    let immutable = p.count("SELECT min(id) FROM facts");
    assert!(p.count("SELECT json_extract(value,'$.replay.offset') FROM meta WHERE key='codex:source:0000a001'") > 0);
    append(
        &path,
        &(command("two", "exec-2")
            + &usage(24)
            + &completion("two")
            + &start("three", "astra-latest")
            + &command("three", "exec-3")),
    );
    p.backfill(&[]);
    assert_eq!(
        p.count("SELECT min(id) FROM facts"),
        immutable,
        "prefix must not be reinserted"
    );
    append(&path, &(usage(24) + &usage(36) + &completion("three")));
    p.backfill(&[]);
    assert_eq!(p.count("SELECT min(id) FROM facts"), immutable);
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 3);
    assert_eq!(p.count("SELECT total_input_tokens FROM sessions"), 21);
    assert_eq!(p.count("SELECT total_turns FROM sessions"), 3);
    let incremental = normalized(&p);
    p.backfill(&["--force"]);
    assert_eq!(normalized(&p), incremental);

    // A late item for an older turn needs its original model and mirror state.
    let before = p.count("SELECT min(id) FROM facts");
    append(&path, &command("one", "late"));
    p.backfill(&[]);
    assert_ne!(p.count("SELECT min(id) FROM facts"), before);
    assert_eq!(
        p.text("SELECT model FROM command_executions WHERE execution_id='late'"),
        "astra"
    );
    let late = normalized(&p);
    p.backfill(&["--force"]);
    assert_eq!(normalized(&p), late);

    // Replace bytes in the middle of the same inode, then grow it. The
    // checkpoint must not hide edits earlier than the replay boundary.
    fs::write(&path, &text).unwrap();
    p.backfill(&["--force"]);
    let mut writer = OpenOptions::new().write(true).open(&path).unwrap();
    writer
        .seek(SeekFrom::Start(text.find("prompt-one").unwrap() as u64))
        .unwrap();
    writer.write_all(b"prompt-new").unwrap();
    append(&path, &completion("two"));
    p.backfill(&[]);
    assert_eq!(
        p.text("SELECT detail FROM facts WHERE fact_type='user_prompt' ORDER BY id LIMIT 1"),
        "prompt-new"
    );
    let edited = normalized(&p);
    p.backfill(&["--force"]);
    assert_eq!(normalized(&p), edited);
}

#[test]
fn search_invalidated_by_an_interrupted_build_is_repaired_without_reindexing() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    p.backfill(&[]);
    p.db()
        .execute_batch(
            "
        UPDATE facts SET detail='uniquerepairword' WHERE fact_type='user_prompt';
        INSERT INTO meta(key,value,updated_at) VALUES('search:pending','interrupted',0);
    ",
        )
        .unwrap();
    assert_eq!(p.backfill(&["--dry-run"])["would_index"], 0);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='search:pending'"),
        1
    );
    assert_eq!(p.backfill(&[])["indexed"], 0);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='search:pending'"),
        0
    );
    let results = p.cli(&["search", "uniquerepairword"]);
    assert!(results.to_string().contains(SHORT), "{results}");
}

#[test]
fn corrupt_appended_records_do_not_erase_a_valid_snapshot() {
    let p = Profile::new();
    let path = p.path(ROOT);
    fs::write(&path, plain()).unwrap();
    p.backfill(&[]);
    let snapshot = normalized(&p);

    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[0xff, b'\n'])
        .unwrap();
    assert_failed(
        p.run(&["index", "backfill", "--engine", "codex"]),
        "error 0000a001",
    );
    assert_eq!(normalized(&p), snapshot);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='codex:retry:0000a001'"),
        1
    );

    for broken in ["{invalid}\n", "{partial"] {
        fs::write(&path, header(ROOT) + broken).unwrap();
        assert_failed(
            p.run(&["index", "backfill", "--engine", "codex"]),
            "would lose indexed evidence",
        );
        assert_eq!(normalized(&p), snapshot);
    }

    fs::write(
        &path,
        plain() + &start("two", "astra-next") + &command("two", "new"),
    )
    .unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 1);
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 2);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key LIKE 'codex:retry:%'"),
        0
    );
    assert_eq!(p.backfill(&[])["indexed"], 0);
}

#[test]
fn new_ambiguous_sources_are_quarantined_and_unrelated_files_still_index() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    fs::write(p.path(OTHER), plain().replace(ROOT, OTHER)).unwrap();
    fs::write(p.path(CHILD), plain().replace(ROOT, CHILD)).unwrap();
    for flag in ["--dry-run", "--force"] {
        let out = p.run(&["index", "backfill", "--engine", "codex", flag]);
        assert!(!out.status.success());
        let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(summary["errors"], 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("index collision"));
    }
    assert_eq!(p.count("SELECT count(*) FROM sessions"), 1);
    assert_eq!(p.text("SELECT id FROM sessions"), "0000a002");
    fs::remove_file(p.path(OTHER)).unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 1);
    fs::remove_file(p.path(CHILD)).unwrap();
    let unmatched = json!(["0000a002"]);
    assert_eq!(
        p.backfill(&["--dry-run", "--force"])["unmatched_codex_ids"],
        unmatched
    );
    assert_eq!(p.backfill(&["--force"])["unmatched_codex_ids"], unmatched);
    assert_eq!(p.count("SELECT count(*) FROM sessions"), 2);
}

#[test]
fn a_new_parent_can_arrive_after_the_child_has_been_relinked() {
    let p = Profile::new();
    let later = "019e0000-0000-7000-8000-00000000a003";
    fs::write(p.path(ROOT), plain()).unwrap();
    let original = record(
        "session_meta",
        json!({"id":CHILD,"parent_thread_id":ROOT,"agent_role":"lifter"}),
    ) + &start("two", "astra-next")
        + &command("two", "child");
    fs::write(p.path(CHILD), &original).unwrap();
    p.backfill(&[]);
    assert_eq!(
        p.text("SELECT parent_id FROM sessions WHERE id='0000a002'"),
        SHORT
    );
    fs::write(p.path(CHILD), original.replace(ROOT, later)).unwrap();
    p.backfill(&["--force"]);
    assert_eq!(
        p.count("SELECT count(*) FROM sessions WHERE id='0000a002' AND parent_id IS NULL"),
        1
    );
    assert_eq!(
        p.text("SELECT value FROM meta WHERE key='codex:parent:0000a002'"),
        later
    );
    fs::write(p.path(later), plain().replace(ROOT, later)).unwrap();
    p.backfill(&[]);
    assert_eq!(
        p.text("SELECT parent_id FROM sessions WHERE id='0000a002'"),
        "0000a003"
    );
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key LIKE 'codex:parent:%'"),
        0
    );
    assert_eq!(p.count("SELECT count(*) FROM pragma_foreign_key_check"), 0);
}

#[test]
fn legacy_tool_result_after_the_replay_boundary_updates_the_original_command() {
    let p = Profile::new();
    let path = p.path(ROOT);
    let call = record(
        "response_item",
        json!({
            "type":"function_call","name":"exec_command","call_id":"legacy",
            "arguments":json!({"cmd":"printf legacy"}).to_string()
        }),
    );
    let body = header(ROOT)
        + &start("one", "astra")
        + &call
        + &completion("one")
        + &record("ignored", json!({"padding":"x".repeat(8 * 1024 * 1024)}))
        + &start("two", "astra-next");
    fs::write(&path, body).unwrap();
    p.backfill(&[]);
    append(
        &path,
        &record(
            "response_item",
            json!({
                "type":"function_call_output","call_id":"legacy","output":"Process exited with code 9\nOutput:\nfixture"
            }),
        ),
    );
    p.backfill(&[]);
    assert_eq!(
        p.count("SELECT count(*) FROM facts WHERE fact_type='command'"),
        1
    );
    assert_eq!(
        p.count("SELECT count(*) FROM facts WHERE fact_type='command' AND exit_code=9"),
        1
    );
    let after = normalized(&p);
    p.backfill(&["--force"]);
    assert_eq!(normalized(&p), after);
}

#[test]
fn resumed_child_replay_keeps_fork_token_baseline_and_promptless_turns() {
    let p = Profile::new();
    let path = p.path(CHILD);
    let copied = record(
        "session_meta",
        json!({
            "id":CHILD, "parent_thread_id":ROOT,"subagent_history_start_ordinal":4
        }),
    ) + &header(ROOT)
        + &usage(999)
        + &command("parent", "inherited");
    let first = start("one", "astra") + &usage(12) + &command("one", "own") + &completion("one");
    let continued = record(
        "event_msg",
        json!({"type":"task_started","turn_id":"resumed"}),
    ) + &record(
        "turn_context",
        json!({"turn_id":"resumed","model":"astra-latest"}),
    );
    fs::write(
        &path,
        copied
            + &first
            + &record("ignored", json!({"padding":"x".repeat(8 * 1024 * 1024)}))
            + &continued,
    )
    .unwrap();
    p.backfill(&[]);
    let first_id = p.count("SELECT min(id) FROM facts");
    let late = record(
        "event_msg",
        json!({"type":"item_completed","turn_id":"resumed","item":{
            "type":"CommandExecution","id":"retry","command":"git commit -m synthetic","status":"failed","exit_code":1
        }}),
    );
    append(&path, &(usage(999) + &late + &completion("resumed")));
    p.backfill(&[]);
    assert_eq!(p.count("SELECT min(id) FROM facts"), first_id);
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 2);
    assert_eq!(p.count("SELECT total_input_tokens FROM sessions"), 7);
    assert_eq!(p.count("SELECT count(*) FROM facts WHERE fact_type IN ('command','error','git_op') AND turn_number IS NULL"),3);
    let incremental = normalized(&p);
    p.backfill(&["--force"]);
    assert_eq!(normalized(&p), incremental);
}

#[test]
fn one_writer_cannot_clear_a_newer_repair_request() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    p.backfill(&[]);
    // Simulate a second invalidation landing between discovery and completion.
    p.db()
        .execute_batch(
            "
        CREATE TRIGGER another_request AFTER INSERT ON command_executions
        BEGIN UPDATE meta SET value='later' WHERE key='codex:rescan'; END;
    ",
        )
        .unwrap();
    p.backfill(&["--force"]);
    assert_eq!(
        p.text("SELECT value FROM meta WHERE key='codex:rescan'"),
        "later"
    );
    p.db()
        .execute_batch("DROP TRIGGER another_request;")
        .unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 0);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='codex:rescan'"),
        0
    );
}

#[cfg(unix)]
#[test]
fn transcript_cache_detects_a_same_size_edit_with_the_original_mtime() {
    let p = Profile::new();
    let source = p.path(ROOT);
    fs::write(&source, plain()).unwrap();
    p.backfill(&[]);
    let path = PathBuf::from(p.cli(&["transcript", SHORT])["path"].as_str().unwrap());
    let stamp = path.with_extension("md.source.json");
    let old = fs::read(&stamp).unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains("prompt-one"));
    let modified = source.metadata().unwrap().modified().unwrap();
    fs::write(&source, plain().replace("prompt-one", "prompt-new")).unwrap();
    File::open(&source).unwrap().set_modified(modified).unwrap();
    p.cli(&["transcript", SHORT]);
    assert_ne!(fs::read(&stamp).unwrap(), old);
    let rendered = fs::read_to_string(path).unwrap();
    assert!(rendered.contains("prompt-new"));
    assert!(!rendered.contains("prompt-one"));
}

#[test]
fn a_parser_revision_change_repairs_unchanged_rows_without_migrating_on_preview() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    p.backfill(&[]);
    p.db()
        .execute_batch(
            "
        DROP TABLE command_executions;
        DROP TABLE codex_turns;
        DELETE FROM facts WHERE fact_type='command';
        UPDATE meta SET value=json_set(value,'$.revision',0) WHERE key='codex:source:0000a001';
        UPDATE meta SET value='4102444800' WHERE key='backfill:codex';
    ",
        )
        .unwrap();
    let opts = ["--since", "2026-01-01"];
    assert_eq!(
        p.backfill(&["--since", "2026-01-01", "--dry-run"])["would_index"],
        1
    );
    assert_eq!(
        p.count(
            "SELECT count(*) FROM sqlite_schema WHERE name IN ('command_executions','codex_turns')"
        ),
        0
    );
    assert_eq!(p.backfill(&opts)["indexed"], 1);
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);
    assert_eq!(p.count("SELECT count(*) FROM codex_turns"), 1);
    assert_eq!(
        p.text("SELECT value FROM meta WHERE key='backfill:codex'"),
        "4102444800"
    );
    assert_eq!(p.backfill(&opts)["indexed"], 0);
}

#[test]
fn backfill_and_transcript_share_only_the_private_verified_cache() {
    let p = Profile::new();
    let path = p.path(ROOT);
    fs::write(&path, plain()).unwrap();
    p.backfill(&["--with-markdown"]);
    let private = p.0.join("gaal/data/codex/sessions/2026/12/01/0000a001.md");
    let sidecar = private.with_extension("md.source.json");
    let original_stamp = fs::read(&sidecar).unwrap();
    assert_eq!(
        p.cli(&["transcript", SHORT])["path"],
        private.to_str().unwrap()
    );
    assert_eq!(
        fs::read(&sidecar).unwrap(),
        original_stamp,
        "cache should be reused"
    );
    let original = fs::read_to_string(&private).unwrap();
    assert!(original.contains("prompt-one"));

    // A second writer (or a manual edit) can replace only the Markdown.
    fs::write(&private, original.replace("prompt-one", "wrong-text")).unwrap();
    p.cli(&["transcript", SHORT]);
    assert_eq!(fs::read_to_string(&private).unwrap(), original);
    fs::remove_file(&sidecar).unwrap();
    assert_eq!(p.backfill(&["--with-markdown"])["indexed"], 0);
    assert!(sidecar.exists());

    // Configured exports contain no local file identity metadata. Even when
    // the internal output disappears, an old export must not shadow new text.
    let export = p.0.join("exports");
    fs::write(
        p.0.join("gaal/config.toml"),
        format!("markdown_output_dir = {:?}\n", export),
    )
    .unwrap();
    p.backfill(&["--force"]);
    let exported = export.join("2026/12/01/0000a001.md");
    assert!(exported.exists());
    assert!(!exported.with_extension("md.source.json").exists());
    fs::remove_file(&private).unwrap();
    fs::write(&path, plain().replace("prompt-one", "prompt-new")).unwrap();
    assert_eq!(
        p.cli(&["transcript", SHORT])["path"],
        private.to_str().unwrap()
    );
    assert!(fs::read_to_string(&private).unwrap().contains("prompt-new"));
    assert!(fs::read_to_string(&exported)
        .unwrap()
        .contains("prompt-one"));
}

#[test]
fn direct_import_cannot_be_reassigned_to_a_different_native_thread() {
    let p = Profile::new();
    let path = p.0.join("codex/sessions/rollout-import.jsonl");
    fs::write(&path, plain()).unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 1);
    fs::write(&path, plain().replace(ROOT, OTHER)).unwrap();
    let out = p.run(&["index", "reindex", SHORT]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("conflicts with recorded thread"));
    assert_eq!(p.text("SELECT thread_id FROM command_executions"), ROOT);
}

#[test]
fn mixed_preview_counts_approved_files_and_shared_databases_once() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    let grok = p.0.join(".grok/sessions/project").join(OTHER);
    fs::create_dir_all(&grok).unwrap();
    fs::write(grok.join("summary.json"), "{}").unwrap();
    fs::write(grok.join("updates.jsonl"), "{}\n").unwrap();
    fs::write(grok.join("unrelated.txt"), "not a session artifact").unwrap();
    let db = p.0.join("shared.db");
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "
        CREATE TABLE sessions(id TEXT,model TEXT,started_at REAL,parent_session_id TEXT);
        INSERT INTO sessions VALUES ('one','model',1,NULL),('two','model',2,NULL);
    ",
        )
        .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_gaal"))
        .env_clear()
        .env("HOME", &p.0)
        .env("CODEX_HOME", p.0.join("codex"))
        .env("GAAL_HOME", p.0.join("gaal"))
        .env("HERMES_STATE_DB", &db)
        .env("GROK_HOME", p.0.join(".grok"))
        .args(["index", "backfill", "--force", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let preview: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(preview["would_index"], 4, "{preview}");
    assert_eq!(
        preview["physical_bytes_to_read"],
        plain().len() as u64 + db.metadata().unwrap().len() + 5
    );
    assert!(!p.0.join("gaal").exists());
}

#[test]
fn force_never_replaces_evidence_with_a_matching_header_or_malformed_swap() {
    let p = Profile::new();
    let path = p.path(ROOT);
    fs::write(&path, plain()).unwrap();
    p.backfill(&[]);
    let snapshot = normalized(&p);
    for broken in [
        header(ROOT),
        plain().replace(
            &command("one", "exec-1"),
            &("{broken}\n".to_owned() + &command("one", "impostor")),
        ),
    ] {
        fs::write(&path, broken).unwrap();
        assert_failed(
            p.run(&["index", "backfill", "--engine", "codex", "--force"]),
            "would lose indexed evidence",
        );
        assert_eq!(normalized(&p), snapshot);
        assert!(!p.run(&["index", "reindex", SHORT]).status.success());
        assert_eq!(normalized(&p), snapshot);
        assert_ne!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "current");
    }
    fs::write(&path, plain()).unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 1);
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "current");
}

#[test]
fn damaged_first_import_is_partial_and_cannot_be_laundered_by_append() {
    let p = Profile::new();
    let path = p.path(ROOT);
    let valid = plain()
        + &record("ignored", json!({"padding":"x".repeat(8 * 1024 * 1024)}))
        + &start("two", "next");
    fs::write(&path, valid.clone() + "{broken}\n").unwrap();
    assert_eq!(p.backfill(&[])["indexed"], 1);
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);
    assert_eq!(p.count("SELECT json_extract(value,'$.malformed_rows') FROM meta WHERE key='codex:source:0000a001'"),1);
    assert_eq!(p.count("SELECT json_extract(value,'$.replay') IS NULL FROM meta WHERE key='codex:source:0000a001'"),1);
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "unknown");
    let later = command("two", "exec-2");
    append(&path, &later);
    assert_failed(
        p.run(&["index", "backfill", "--engine", "codex"]),
        "would lose indexed evidence",
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);
    assert_ne!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "current");
    fs::write(&path, valid + &later).unwrap();
    p.backfill(&[]);
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 2);
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "current");
}

#[test]
fn interrupted_force_resumes_only_uncommitted_sources_even_with_current_stamps() {
    let p = Profile::new();
    let third = "019e0000-0000-7000-8000-00000000a003";
    for id in [ROOT, CHILD, third] {
        fs::write(p.path(id), plain().replace(ROOT, id)).unwrap();
    }
    p.backfill(&[]);
    // Interrupt immediately after an earlier source commits, before the later
    // ones can even get a per-source retry marker. Simulate a stale index whose
    // source timestamps, sizes and parser revision have not changed.
    p.db()
        .execute_batch(
            "
        UPDATE meta SET value='4102444800' WHERE key='backfill:codex';
        DELETE FROM command_executions WHERE session_id='0000a003';
        DELETE FROM facts WHERE session_id='0000a003' AND fact_type='command';
        CREATE TRIGGER crash BEFORE INSERT ON command_executions WHEN NEW.session_id='0000a002'
        BEGIN SELECT RAISE(ABORT,'fixture fault'); END;
        CREATE TRIGGER stop_scan BEFORE INSERT ON meta WHEN NEW.key='codex:retry:0000a002'
        BEGIN SELECT RAISE(ABORT,'fixture interrupted'); END;
    ",
        )
        .unwrap();
    assert_failed(
        p.run(&["index", "backfill", "--engine", "codex", "--force"]),
        "fixture interrupted",
    );
    let first = p.count("SELECT fact_id FROM command_executions WHERE session_id='0000a001'");
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key LIKE 'codex:retry:%'"),
        0
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 2);
    assert_eq!(
        p.cli(&["inspect", "0000a003", "--turns"])["coverage"],
        "unknown"
    );
    p.db()
        .execute_batch("DROP TRIGGER crash; DROP TRIGGER stop_scan;")
        .unwrap();
    let preview = p.backfill(&["--dry-run"]);
    assert_eq!(preview["would_index"], 2, "{preview}");
    assert_eq!(preview["skipped"], 1);
    assert_eq!(p.backfill(&[])["indexed"], 2);
    assert_eq!(
        p.count("SELECT fact_id FROM command_executions WHERE session_id='0000a001'"),
        first
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 3);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='codex:rescan'"),
        0
    );
    assert_eq!(
        p.cli(&["inspect", "0000a003", "--turns"])["coverage"],
        "current"
    );
}

#[test]
fn prune_marks_only_affected_sources_incomplete_and_survives_ordinary_growth() {
    let p = Profile::new();
    let path = p.path(ROOT);
    fs::write(&path, plain()).unwrap();
    let today = "2026-12-03T12:00:00Z";
    fs::write(
        p.path(CHILD),
        plain().replace(ROOT, CHILD).replace(TS, today),
    )
    .unwrap();
    p.backfill(&[]);
    p.cli(&["index", "prune", "--before", "2026-12-02"]);
    assert_eq!(
        p.count("SELECT count(*) FROM facts WHERE session_id='0000a001'"),
        0
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 1);
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "unknown");
    assert_eq!(
        p.cli(&["inspect", "0000a002", "--turns"])["coverage"],
        "current"
    );
    assert_eq!(p.backfill(&[])["indexed"], 0);
    append(
        &path,
        &(start("two", "next") + &command("two", "exec-2")).replace(TS, today),
    );
    p.backfill(&[]);
    assert_eq!(
        p.count("SELECT count(*) FROM facts WHERE ts < '2026-12-02'"),
        0
    );
    assert_eq!(
        p.text("SELECT execution_id FROM command_executions WHERE session_id='0000a001'"),
        "exec-2"
    );
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "unknown");
    p.cli(&["index", "reindex", SHORT]);
    assert_eq!(
        p.count("SELECT count(*) FROM command_executions WHERE session_id='0000a001'"),
        2
    );
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "current");
    p.cli(&["index", "prune", "--before", "2026-12-02"]);
    p.backfill(&["--force"]);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key LIKE 'codex:prune:%'"),
        0
    );
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 3);
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "current");
}

#[test]
fn interrupted_scoped_force_does_not_expand_its_date_range() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    fs::write(
        p.path(CHILD),
        plain()
            .replace(ROOT, CHILD)
            .replace(TS, "2026-12-01T13:00:00Z"),
    )
    .unwrap();
    p.backfill(&[]);
    let untouched = p.count("SELECT fact_id FROM command_executions WHERE session_id='0000a001'");
    p.db()
        .execute_batch(
            "
        UPDATE meta SET value='4102444800' WHERE key='backfill:codex';
        DELETE FROM command_executions WHERE session_id='0000a002';
        DELETE FROM facts WHERE session_id='0000a002' AND fact_type='command';
        CREATE TRIGGER crash BEFORE INSERT ON command_executions
        BEGIN SELECT RAISE(ABORT,'broken'); END;
        CREATE TRIGGER stop_scan BEFORE INSERT ON meta WHEN NEW.key='codex:retry:0000a002'
        BEGIN SELECT RAISE(ABORT,'fixture interrupted'); END;
    ",
        )
        .unwrap();
    assert_failed(
        p.run(&[
            "index",
            "backfill",
            "--engine",
            "codex",
            "--force",
            "--since",
            "2026-12-01T12:00:00Z",
        ]),
        "fixture interrupted",
    );
    p.db()
        .execute_batch("DROP TRIGGER crash; DROP TRIGGER stop_scan;")
        .unwrap();
    assert_eq!(p.cli(&["inspect", SHORT, "--turns"])["coverage"], "current");
    assert_eq!(
        p.cli(&["inspect", "0000a002", "--turns"])["coverage"],
        "unknown"
    );
    assert_eq!(p.backfill(&["--dry-run"])["would_index"], 1);
    assert_eq!(p.backfill(&[])["indexed"], 1);
    assert_eq!(p.count("SELECT count(*) FROM command_executions"), 2);
    assert_eq!(
        p.count("SELECT fact_id FROM command_executions WHERE session_id='0000a001'"),
        untouched
    );
}

#[test]
fn forced_repair_completes_only_after_search_refresh_succeeds() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    p.backfill(&[]);
    p.db()
        .execute_batch(
            "
        CREATE TRIGGER interrupt BEFORE DELETE ON meta WHEN OLD.key='search:pending'
        BEGIN SELECT RAISE(ABORT,'interrupted refresh'); END;
    ",
        )
        .unwrap();
    let out = p.run(&["index", "backfill", "--engine", "codex", "--force"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("interrupted refresh"));
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key IN ('codex:rescan','search:pending')"),
        2
    );
    p.db().execute_batch("DROP TRIGGER interrupt;").unwrap();
    let previous = p.count("SELECT fact_id FROM command_executions");
    assert_eq!(p.backfill(&[])["indexed"], 0);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key IN ('codex:rescan','search:pending')"),
        0
    );
    assert_eq!(p.count("SELECT fact_id FROM command_executions"), previous);
}

#[test]
fn resuming_force_respects_the_order_of_explicit_repair_and_prune() {
    for prune_after_repair_started in [false, true] {
        let p = Profile::new();
        fs::write(p.path(ROOT), plain()).unwrap();
        p.backfill(&[]);
        let prune = ["index", "prune", "--before", "2026-12-02"];
        if !prune_after_repair_started {
            p.cli(&prune);
        }
        p.db()
            .execute_batch(
                "
            CREATE TRIGGER interruption BEFORE INSERT ON command_executions
            BEGIN SELECT RAISE(ABORT,'forced retry'); END;
        ",
            )
            .unwrap();
        assert_failed(
            p.run(&["index", "backfill", "--engine", "codex", "--force"]),
            "forced retry",
        );
        p.db().execute_batch("DROP TRIGGER interruption;").unwrap();
        if prune_after_repair_started {
            p.cli(&prune);
        }
        p.backfill(&[]);
        let current = !prune_after_repair_started;
        assert_eq!(
            p.count("SELECT count(*) FROM command_executions"),
            i64::from(current)
        );
        assert_eq!(
            p.cli(&["inspect", SHORT, "--turns"])["coverage"] == "current",
            current
        );
    }
}

fn tagged_profile() -> Profile {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    p.backfill(&[]);
    let c = p.db();
    c.pragma_update(None, "foreign_keys", false).unwrap();
    for (id, tag) in [
        (ROOT, "design"),
        (ROOT, "review"),
        (SHORT, "shared"),
        (ROOT, "shared"),
        (OTHER, "collision"),
    ] {
        c.execute(
            "INSERT INTO session_tags(session_id,tag) VALUES(?1,?2)",
            [id, tag],
        )
        .unwrap();
    }
    p
}

#[test]
fn codex_tag_preview_is_read_only_and_exact() {
    let empty = Profile::new();
    assert_eq!(empty.cli(&["index", "repair-codex-tags"])["repairable"], 0);
    assert!(!empty.0.join("gaal").exists());
    let p = tagged_profile();
    p.backfill(&["--force"]);
    let plan = p.cli(&["index", "repair-codex-tags", "--dry-run"]);
    assert_eq!(plan, p.cli(&["index", "repair-codex-tags"]));
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["orphaned"], 4);
    assert_eq!(plan["repairable"], 2);
    assert_eq!(plan["assignments"][0]["tag"], "design");
    assert_eq!(plan["assignments"][0]["thread_id"], ROOT);
    assert_eq!(plan["assignments"][0]["session_id"], SHORT);
    assert_eq!(p.count("SELECT count(*) FROM pragma_foreign_key_check"), 4);
    let file = p.0.join("plan.json");
    fs::write(&file, plan.to_string()).unwrap();
    let apply = [
        "index",
        "repair-codex-tags",
        "--apply",
        file.to_str().unwrap(),
    ];
    let out = p.cli(&apply);
    assert_eq!(out["dry_run"], false);
    assert_eq!(out["repaired"], 2);
    assert_eq!(out["remaining"], 2);
    assert_eq!(p.count("SELECT count(*) FROM session_tags"), 5);
    assert_eq!(
        p.count("SELECT count(*) FROM session_tags WHERE session_id='0000a001'"),
        3
    );
    assert_eq!(p.count("SELECT count(*) FROM pragma_foreign_key_check"), 2);
    assert_eq!(p.cli(&["index", "repair-codex-tags"])["repairable"], 0);
    assert!(!p.run(&apply).status.success());
}

#[test]
fn codex_tag_repair_rejects_changed_reviews_and_sources() {
    let p = tagged_profile();
    let file = p.0.join("plan.json");
    let apply = [
        "index",
        "repair-codex-tags",
        "--apply",
        file.to_str().unwrap(),
    ];
    let preview = ["index", "repair-codex-tags"];
    let plan = p.cli(&preview);
    let mut altered = plan.clone();
    altered["assignments"][0]["tag"] = json!("new");
    fs::write(&file, altered.to_string()).unwrap();
    assert!(!p.run(&apply).status.success());
    fs::write(&file, plan.to_string()).unwrap();
    let other = tagged_profile();
    assert!(!other.run(&apply).status.success());
    append(&p.path(ROOT), &start("more", "next"));
    assert_eq!(p.cli(&preview)["repairable"], 0);
    assert!(!p.run(&apply).status.success());
    p.backfill(&[]);
    assert_eq!(p.cli(&preview)["repairable"], 2);
    assert!(!p.run(&apply).status.success());
    p.db().execute("INSERT INTO session_aliases(alias,session_id,engine,scheme,counter,created_at) VALUES(?1,?2,'codex','test',0,1)",[ROOT,SHORT]).unwrap();
    assert_eq!(p.cli(&preview)["repairable"], 0);
    assert_eq!(p.count("SELECT count(*) FROM pragma_foreign_key_check"), 4);
}

#[test]
fn codex_tag_repair_is_atomic_on_database_failure() {
    let p = tagged_profile();
    let plan = p.cli(&["index", "repair-codex-tags"]);
    p.db().execute_batch("CREATE TRIGGER stop_repair BEFORE UPDATE ON session_tags WHEN OLD.tag='review' BEGIN SELECT RAISE(ABORT,'stop'); END;").unwrap();
    let file = p.0.join("plan.json");
    fs::write(&file, plan.to_string()).unwrap();
    let out = p.run(&[
        "index",
        "repair-codex-tags",
        "--apply",
        file.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stop"));
    assert_eq!(p.cli(&["index", "repair-codex-tags"]), plan);
    assert_eq!(p.count("SELECT count(*) FROM pragma_foreign_key_check"), 4);
}

#[test]
fn codex_usage_separates_cache_writes_across_replay_without_inflating_context() {
    let p = Profile::new();
    // Codex 0.178.0 responses.rs parses_cache_write_token_usage.
    let usage = json!({"input_tokens":100,"cached_input_tokens":40,
        "cache_write_input_tokens":60,"output_tokens":10,
        "reasoning_output_tokens":5,"total_tokens":110});
    let event = record(
        "event_msg",
        json!({"type":"token_count","info":{
            "total_token_usage":usage,"last_token_usage":usage
        }}),
    );
    let path = p.path(ROOT);
    fs::write(
        &path,
        header(ROOT) + &start("first", "gpt-6.3-astra") + &event + &completion("first"),
    )
    .unwrap();
    p.backfill(&[]);
    let first = p.cli(&["inspect", ROOT, "--tokens"]);
    let b = &first["token_breakdown"];
    assert_eq!(b["cache_creation_input_tokens"], 60);
    assert_eq!(b["cache_read_input_tokens"], 40);
    assert_eq!(b["input_total"], 0);
    assert_eq!(b["peak_context"], 100);
    assert_eq!(b["output_total"], 10);
    assert_eq!(b["reasoning_tokens"], 5);
    // A repeated cumulative total may arrive after the resume boundary.
    let second = record(
        "event_msg",
        json!({"type":"token_count","info":{
            "total_token_usage":{"total_tokens":220},
            "last_token_usage":{"input_tokens":100,"cached_input_tokens":30,
                "cache_write_input_tokens":20,"output_tokens":10}
        }}),
    );
    append(
        &path,
        &(start("second", "gpt-6.2-sol") + &event + &second + &completion("second")),
    );
    p.backfill(&[]);
    let full = p.cli(&["inspect", ROOT, "--tokens"]);
    let b = &full["token_breakdown"];
    assert_eq!(b["input_total"], 50);
    assert_eq!(b["cache_read_input_tokens"], 70);
    assert_eq!(b["cache_creation_input_tokens"], 80);
    assert_eq!(b["output_total"], 20);
    assert_eq!(b["peak_context"], 100);
    let before = normalized(&p);
    p.backfill(&["--force"]);
    assert_eq!(before, normalized(&p));
}

#[test]
fn codex_usage_supports_response_items_without_double_counting_invalid_cache_detail() {
    let p = Profile::new();
    let item = record(
        "response_item",
        json!({"type":"message","id":"test-response","role":"assistant","content":[{"type":"output_text","text":"ok"}],
       "usage":{"input_tokens":32,"cache_read_input_tokens":7,"cache_write_input_tokens":30,"output_tokens":4}}),
    );
    fs::write(
        p.path(ROOT),
        header(ROOT) + &start("r", "astra") + &item + &item,
    )
    .unwrap();
    p.backfill(&[]);
    let full = p.cli(&["inspect", ROOT, "--tokens"]);
    let b = &full["token_breakdown"];
    assert_eq!(b["cache_creation_input_tokens"], 25);
    assert_eq!(b["cache_read_input_tokens"], 7);
    assert_eq!(b["input_total"], 0);
    assert_eq!(b["peak_context"], 32);
    assert_eq!(b["output_total"], 4);
}

#[test]
fn codex_usage_does_not_quote_another_engines_price() {
    let p = Profile::new();
    fs::write(p.path(ROOT), plain()).unwrap();
    p.backfill(&[]);
    let tokens = p.cli(&["inspect", ROOT, "--tokens"]);
    assert_eq!(
        tokens["token_breakdown"].get("estimated_cost_usd"),
        Some(&Value::Null)
    );
    let human = p.run(&["inspect", ROOT, "--tokens", "-H"]);
    assert!(human.status.success());
    assert!(String::from_utf8_lossy(&human.stdout).contains("cost=unavailable"));
    for params in [
        vec!["ls", "--since", "2020-01-01", "--aggregate", "--all"],
        vec![
            "ls",
            "--since",
            "2020-01-01",
            "--aggregate",
            "--engine",
            "codex",
            "--all",
            "--turn-model",
            "astra",
        ],
    ] {
        let rollup = p.cli(&params);
        assert_eq!(rollup["sessions"], 1);
        assert_eq!(rollup.get("estimated_cost_usd"), Some(&Value::Null));
        assert_eq!(rollup["total_input_tokens"], 7);
    }

    // A partial estimate must not look like the total for a mixed fleet.
    p.db()
        .execute_batch(
            "INSERT INTO sessions(id,engine,model,started_at,jsonl_path,total_input_tokens)
         VALUES('other','claude','sonnet','2026-07-01T10:00:00Z','isolated',1000000)",
        )
        .unwrap();
    let args = ["ls", "--since", "2020-01-01", "--aggregate", "--all"];
    let mixed = p.cli(&args);
    assert_eq!(mixed["sessions"], 2);
    assert_eq!(mixed.get("estimated_cost_usd"), Some(&Value::Null));
    let other = p.cli(&[args.as_slice(), &["--engine", "claude"]].concat());
    assert_eq!(other["sessions"], 1);
    assert!(other["estimated_cost_usd"].is_number());
}

/// Older desktop imports counted injected setup as two actual prompts. An
/// archive move changes the physical offset but preserves the original JSONL.
fn legacy_setup_profile() -> Profile {
    let p = Profile::new();
    let setup = [
        "# AGENTS.md instructions for /example\n<INSTRUCTIONS>\nlocal rules\n</INSTRUCTIONS>",
        "<environment_context>\n  <cwd>/example</cwd>\n</environment_context>",
    ];
    let mut source = header(ROOT);
    for text in setup {
        source += &record(
            "response_item",
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]}),
        );
    }
    let path = p.path(ROOT);
    fs::write(
        path.with_extension("jsonl.zst"),
        zstd::encode_all(source.as_bytes(), 1).unwrap(),
    )
    .unwrap();
    p.backfill(&[]);
    let db = p.db();
    db.execute("DELETE FROM meta WHERE key='codex:source:0000a001'", [])
        .unwrap();
    db.execute(
        "UPDATE sessions SET jsonl_path=?1, total_turns=2, last_indexed_offset=?2 WHERE id=?3",
        rusqlite::params![path.to_str().unwrap(), source.len(), SHORT],
    )
    .unwrap();
    for (i, text) in setup.iter().enumerate() {
        db.execute("INSERT INTO facts (session_id,ts,turn_number,fact_type,detail) VALUES (?1,?2,?3,'user_prompt',?4)",
            rusqlite::params![SHORT,TS,i+1,text]).unwrap();
    }
    p
}

#[test]
fn compressed_legacy_setup_only_import_recovers_exact_injected_prompts() {
    let p = legacy_setup_profile();
    assert_eq!(p.backfill(&["--force"])["indexed"], 1);
    assert_eq!(p.count("SELECT total_turns FROM sessions"), 0);
    assert_eq!(p.count("SELECT count(*) FROM facts"), 0);
    assert_eq!(
        p.count("SELECT count(*) FROM meta WHERE key='codex:source:0000a001'"),
        1
    );
    assert_eq!(p.backfill(&[])["indexed"], 0);
}

#[test]
fn legacy_setup_migration_rejects_any_evidence_mismatch() {
    for change in [
        "UPDATE facts SET detail='actual user task' WHERE turn_number=2",
        "UPDATE facts SET detail='<environment_context>different</environment_context>' WHERE turn_number=2",
        "UPDATE facts SET fact_type='command' WHERE turn_number=2",
        "UPDATE sessions SET last_indexed_offset=last_indexed_offset+1",
        "UPDATE sessions SET total_input_tokens=10",
        "UPDATE sessions SET total_tools=1",
        "DELETE FROM facts WHERE turn_number=1",
        "UPDATE sessions SET total_turns=3",
    ] {
        let p = legacy_setup_profile();
        p.db().execute(change, []).unwrap();
        let before = normalized(&p);
        assert_failed(p.run(&["index","backfill","--engine","codex","--force"]),"would lose indexed evidence");
        assert_eq!(normalized(&p), before, "{change}");
    }
}

fn search_prompt(p: &Profile, query: &str) -> i64 {
    let args = [
        "search",
        query,
        "--field",
        "prompts",
        "--since",
        "2020-01-01",
        "--limit",
        "1",
    ];
    let out = p.run(&args);
    if out.status.code() == Some(1) {
        return 0;
    }
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["total"]
        .as_i64()
        .unwrap()
}

#[test]
fn small_codex_refresh_replaces_only_changed_sessions_and_retries_idempotently() {
    let p = Profile::new();
    fs::write(p.path(ROOT), header(ROOT) + &start("earlyneedle", "astra")).unwrap();
    fs::write(
        p.path(CHILD),
        header(CHILD) + &start("stableneedle", "astra"),
    )
    .unwrap();
    p.backfill(&[]);
    assert_eq!(search_prompt(&p, "earlyneedle"), 1);
    // Any full scan would try to deserialize the unrelated row and fail.
    p.db()
        .execute(
            "UPDATE facts SET detail=X'ff' WHERE session_id != ?1",
            [SHORT],
        )
        .unwrap();
    fs::write(p.path(ROOT), header(ROOT) + &start("freshneedle", "astra")).unwrap();
    p.backfill(&[]);
    assert_eq!(search_prompt(&p, "earlyneedle"), 0);
    assert_eq!(search_prompt(&p, "freshneedle"), 1);
    assert_eq!(search_prompt(&p, "stableneedle"), 1);
    p.db().execute_batch("CREATE TRIGGER stop_publication BEFORE DELETE ON meta WHEN OLD.key='search:pending' BEGIN SELECT RAISE(ABORT,'interrupted publication'); END;").unwrap();
    append(&p.path(ROOT), &start("thirdneedle", "astra"));
    let out = p.run(&["index", "backfill", "--engine", "codex"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("interrupted publication"));
    assert_eq!(p.run(&["search", "freshneedle"]).status.code(), Some(10));
    p.db().execute("DROP TRIGGER stop_publication", []).unwrap();
    p.backfill(&[]);
    for word in ["stableneedle", "freshneedle", "thirdneedle"] {
        assert_eq!(search_prompt(&p, word), 1);
    }
}

#[test]
fn missing_search_snapshot_forces_complete_recovery_even_for_one_change() {
    let p = Profile::new();
    fs::write(p.path(ROOT), header(ROOT) + &start("beforeword", "astra")).unwrap();
    fs::write(
        p.path(CHILD),
        header(CHILD) + &start("stableneedle", "astra"),
    )
    .unwrap();
    p.backfill(&[]);
    fs::rename(p.0.join("gaal/tantivy"), p.0.join("lost")).unwrap();
    fs::write(p.path(ROOT), header(ROOT) + &start("afterword", "astra")).unwrap();
    p.backfill(&[]);
    for word in ["stableneedle", "afterword"] {
        assert_eq!(search_prompt(&p, word), 1);
    }
    assert_eq!(search_prompt(&p, "beforeword"), 0);
}

#[test]
fn changed_pending_generation_cannot_acknowledge_an_older_publication() {
    let p = Profile::new();
    fs::write(p.path(ROOT), header(ROOT) + &start("oldleft", "astra")).unwrap();
    fs::write(p.path(CHILD), header(CHILD) + &start("oldright", "astra")).unwrap();
    p.backfill(&[]);
    // Another refresh wins the comparison after publication but before the
    // marker is cleared. The caller must see the remaining work.
    p.db().execute_batch("CREATE TRIGGER keep_pending BEFORE DELETE ON meta WHEN OLD.key='search:pending'
       BEGIN UPDATE meta SET value=json_set(value,'$.nonce','anotherwriter') WHERE key='search:pending'; SELECT RAISE(IGNORE); END;").unwrap();
    fs::write(p.path(ROOT), header(ROOT) + &start("newleft", "astra")).unwrap();
    fs::write(p.path(CHILD), header(CHILD) + &start("newright", "astra")).unwrap();
    let attempt = p.run(&["index", "backfill", "--engine", "codex"]);
    assert_eq!(attempt.status.code(), Some(10));
    assert_eq!(
        p.count(
            "SELECT json_array_length(value,'$.sessions') FROM meta WHERE key='search:pending'"
        ),
        2
    );
    assert_eq!(
        p.text("SELECT json_extract(value,'$.nonce') FROM meta WHERE key='search:pending'"),
        "anotherwriter"
    );
    p.db().execute("DROP TRIGGER keep_pending", []).unwrap();
    p.backfill(&[]);
    for term in ["newleft", "newright"] {
        assert_eq!(search_prompt(&p, term), 1);
    }
    for term in ["oldleft", "oldright"] {
        assert_eq!(search_prompt(&p, term), 0);
    }
}

#[test]
fn internal_transcripts_wait_for_search_publication() {
    let p = Profile::new();
    p.backfill(&[]);
    p.db()
        .execute_batch(
            "CREATE TRIGGER halt_index BEFORE DELETE ON meta WHEN OLD.key='search:pending'
        BEGIN SELECT RAISE(ABORT,'stop before markdown'); END;",
        )
        .unwrap();
    fs::write(p.path(ROOT), plain()).unwrap();
    let result = p.run(&["index", "backfill", "--engine", "codex", "--with-markdown"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("stop before markdown"));
    let output = p.0.join("gaal/data/codex/sessions/2026/12/01/0000a001.md");
    assert!(!output.exists());
    p.db().execute("DROP TRIGGER halt_index", []).unwrap();
    p.backfill(&["--with-markdown", "--force"]);
    assert!(fs::read_to_string(output).unwrap().contains("prompt-one"));
    assert_eq!(search_prompt(&p, "prompt"), 1);
}
