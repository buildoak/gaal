//! Black-box tests use an isolated profile and a local fixture provider. No
//! agent executable, account files, network or live index are involved.

#![cfg(unix)]
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::{TimeDelta, Utc};
use gaal::commands::recall::coverage_status;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

const NATIVE: &str = "01911111-1111-7111-8111-1111aabbccdd";
const ID: &str = "aabbccdd";
const LAST: &str = "2025-04-02T00:01:00Z";

struct Profile {
    root: PathBuf,
    db: PathBuf,
    source: PathBuf,
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Profile {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "gaal-coverage-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let codex = root.join("custom-codex");
        let gaal = root.join("gaal");
        fs::create_dir_all(&gaal).unwrap();
        let source = codex
            .join("sessions/2025/04/01")
            .join(format!("rollout-2025-04-01T00-00-00-{NATIVE}.jsonl"));
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let records = [
            json!({"type":"session_meta","timestamp":"2025-04-01T00:00:00Z","payload":{"id":NATIVE,"cwd":root,"source":"cli"}}),
            json!({"type":"turn_context","timestamp":"2025-04-02T00:00:00Z","payload":{"turn_id":"t1","model":"fixture-astra","effort":"ultra"}}),
            json!({"type":"event_msg","timestamp":"2025-04-02T00:00:01Z","payload":{"type":"user_message","message":"Read the checklist"}}),
            json!({"type":"event_msg","timestamp":LAST,"payload":{"type":"agent_message","message":"Read the checklist and confirmed the item."}}),
        ];
        fs::write(
            &source,
            records.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
        fs::write(codex.join("models_cache.json"),json!({"models":[
            {"slug":"fixture-worker","visibility":"list","supported_reasoning_levels":[{"effort":"ultra"},{"effort":"max"}]},
            {"slug":"fixture-hidden","visibility":"hide","supported_reasoning_levels":[{"effort":"ultra"}]}
        ]}).to_string()).unwrap();
        let provider = root.join("fixture-mux");
        fs::write(&provider, r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$GAAL_HOME/invocations"
case "$ACTION" in
  grow) printf '%s\n' '{"type":"event_msg","timestamp":"2025-04-02T00:02:00Z","payload":{"type":"user_message","message":"new task"}}' >> "$SOURCE" ;;
  swap) /bin/cp "$SOURCE" "$SOURCE.new"; /bin/mv "$SOURCE.new" "$SOURCE" ;;
  race) ACTION=winner "$GAAL_BIN" create-handoff aabbccdd > "$GAAL_HOME/winner" ;;
  fail) exit 1 ;;
  legacy-partial) printf '%s\n' '{"completed":true,"partial":true,"response":"private-fragment"}'; exit 0 ;;
  contradictory-timeout) printf '%s\n' '{"schema_version":1,"status":"completed","timed_out":true,"response":"private-fragment"}'; exit 0 ;;
  contradictory-failure) printf '%s\n' '{"status":"completed","failed":true,"response":"private-fragment"}'; exit 0 ;;
  nested-partial) printf '%s\n' '{"success":true,"data":{"partial":true,"response":"private-fragment"}}'; exit 0 ;;
  rejected) printf '%s\n' '{"schema_version":1,"status":"failed","error":{"message":"unsupported model"}}'; exit 0 ;;
  timeout) printf '%s\n' '{"schema_version":1,"status":"timed_out","partial":true,"response":"private-fragment"}'; exit 0 ;;
  partial) printf '%s\n' '{"schema_version":1,"status":"completed","partial":true,"response":"private-fragment"}'; exit 0 ;;
  blank) printf '%s\n' '{"schema_version":1,"status":"completed","response":"   "}'; exit 0 ;;
  invalid) printf '%s\n' '{"schema_version":1,"status":"completed","response":"{}"}'; exit 0 ;;
esac
printf '%s\n' '{"schema_version":1,"status":"completed","response":"{\"headline\":\"Checklist '"$ACTION"'\",\"projects\":[\"factory\"],\"keywords\":[\"review\"],\"substance\":2}"}'
"#).unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(gaal.join("config.toml"), format!(
            "[llm]\ndefault_engine = \"codex\"\ndefault_model = \"fixture-worker\"\n[agent-mux]\neffort = \"ultra\"\nprofile = \"fixture\"\npath = {:?}\n", provider
        )).unwrap();
        Self {
            root,
            source,
            db: gaal.join("index.db"),
        }
    }

    fn command(&self, action: &str, args: &[&str]) -> Output {
        self.run_with_env(action, args, &[])
    }

    fn run_with_env(&self, action: &str, args: &[&str], overrides: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.root)
            .env("GAAL_HOME", self.root.join("gaal"))
            .env("CODEX_HOME", self.root.join("custom-codex"))
            .env("TMPDIR", &self.root)
            .env("GAAL_BIN", env!("CARGO_BIN_EXE_gaal"))
            .env("SOURCE", &self.source)
            .env("ACTION", action)
            .envs(overrides.iter().copied())
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        parse(self.command("normal", args))
    }

    fn generate(&self) -> Value {
        self.json(&["create-handoff", "--jsonl", self.source.to_str().unwrap()])[0].clone()
    }

    fn summary(&self) -> Value {
        self.json(&["recall", "--id", ID, "--format", "summary"])[0].clone()
    }

    fn conn(&self) -> Connection {
        Connection::open(&self.db).unwrap()
    }

    fn seed_legacy(&self) -> Connection {
        let conn = self.conn();
        gaal::db::init_db(&conn).unwrap();
        conn.execute_batch("
            DROP TABLE handoff_coverage;
            INSERT INTO sessions(id, engine, started_at, last_event_at,jsonl_path)
            VALUES ('aabbccdd','codex','2025-04-01T00:00:00Z','2025-04-01T10:00:00+04:00','fixture.jsonl');
            INSERT INTO handoffs(session_id,headline,projects,keywords,substance,generated_at)
            VALUES ('aabbccdd','Проверка завода','[\"factory\"]','[\"review\"]',2,'2025-04-01T06:00:01Z');
        ").unwrap();
        conn
    }

    fn check_no_worker(&self) {
        assert!(!self.root.join("gaal/invocations").exists());
    }
}

fn parse(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn disabling_handoffs_blocks_every_create_mode_before_side_effects() {
    let profile = Profile::new();
    let gaal_home = profile.root.join("gaal");
    let config_path = gaal_home.join("config.toml");
    let default_config = fs::read_to_string(&config_path).unwrap();
    let disabled_config = format!("{default_config}\n[handoff]\nenabled = false\n");
    fs::write(&config_path, &disabled_config).unwrap();

    for selection in [
        vec![ID],
        vec!["--jsonl", profile.source.to_str().unwrap()],
        vec!["--this"],
        vec!["--batch"],
    ] {
        for mode in [None, Some("--dry-run")] {
            let args: Vec<_> = std::iter::once("create-handoff")
                .chain(selection.iter().copied())
                .chain(mode)
                .collect();
            let output = profile.command("normal", &args);
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["ok"], false);
            assert!(error["error"].as_str().unwrap().contains("enabled = false"));
            assert_eq!(error["example"], "gaal activity --since 1d -H");
        }
    }
    profile.check_no_worker();
    assert!(!profile.db.exists());
    assert!(!gaal_home.join("data").exists());

    profile.json(&["index", "backfill", "--engine", "codex"]);
    profile.json(&[
        "activity",
        "--session",
        ID,
        "--since",
        "2025-04-02T00:00:00Z",
        "--before",
        "2025-04-03T00:00:00Z",
    ]);

    fs::write(&config_path, default_config).unwrap();
    assert_eq!(profile.generate()["session_id"], ID);
    let invocations_path = gaal_home.join("invocations");
    let invocations = fs::read(&invocations_path).unwrap();

    fs::write(&config_path, disabled_config).unwrap();
    assert_eq!(profile.summary()["coverage"], "current");
    assert_eq!(fs::read(invocations_path).unwrap(), invocations);
}

#[test]
fn strict_queries_never_substitute_and_legacy_read_does_not_migrate() {
    let profile = Profile::new();
    let conn = profile.seed_legacy();
    let rows = profile.json(&["recall", "ПРОВЕРКА", "--strict", "--format", "summary"]);
    assert_eq!(rows[0]["match_kind"], "query");
    assert!(rows[0]["score"].as_f64().unwrap() > 0.0);
    assert_eq!(rows[0]["coverage"], "unknown");
    assert_eq!(profile.summary()["match_kind"], "direct_id");
    for format in ["brief", "summary", "handoff", "full"] {
        let output = profile.command(
            "normal",
            &["recall", "unrelatedtopic", "--strict", "--format", format],
        );
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let rows = profile.json(&["recall", "unrelatedtopic", "--format", format]);
        assert_eq!(rows.as_array().unwrap().len(), 1);
        if format == "brief" {
            let text = rows[0].as_str().unwrap();
            assert!(
                text.contains("recent_fallback")
                    && text.contains("no query match")
                    && text.contains("gaal activity")
            );
        } else {
            let summary = if format == "summary" {
                &rows[0]
            } else {
                &rows[0]["summary"]
            };
            assert_eq!(summary["match_kind"], "recent_fallback");
            assert_eq!(summary["coverage"], "unknown");
            assert!(summary["source_hint"].is_string());
        }
        let human = profile.command(
            "normal",
            &["recall", "unrelatedtopic", "--format", format, "-H"],
        );
        let text = String::from_utf8(human.stdout).unwrap();
        assert!(text.contains("no query match") && text.contains("coverage: unknown"));
    }
    assert!(profile.command("normal", &["recall"]).status.success());
    let count: i32 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='handoff_coverage'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    profile.check_no_worker();
}

#[test]
fn resumed_activity_does_not_promote_legacy_handoff_or_inflate_lead_count() {
    let profile = Profile::new();
    let conn = profile.seed_legacy();
    let now = (Utc::now() - TimeDelta::minutes(5)).to_rfc3339();
    conn.execute("UPDATE sessions SET last_event_at=?1", [&now])
        .unwrap();
    for (id, kind) in [
        ("10000000", "standalone"),
        ("20000000", "subagent"),
        ("30000000", "coordinator"),
    ] {
        conn.execute("INSERT INTO sessions(id,engine,session_type,started_at,last_event_at,jsonl_path) VALUES (?1,'codex',?2,'2025-05-01T00:00:00Z',?3,'other.jsonl')",params![id,kind,now]).unwrap();
    }
    conn.execute(
        "INSERT INTO handoffs(session_id,substance) VALUES ('10000000',2)",
        [],
    )
    .unwrap();
    assert_eq!(profile.summary()["coverage"], "stale");
    let rows = profile.json(&["recall", "unrelatedtopic", "--format", "summary"]);
    assert_eq!(rows[0]["session_id"], "10000000");
    let status = coverage_status(&conn).unwrap();
    assert_eq!(
        status,
        profile.json(&["index", "status"])["handoff_coverage"]
    );
    assert_eq!(status["unknown_generation_timestamps"], 1);
    assert_eq!(status["last_generated_at"], "2025-04-01T06:00:01Z");
    assert_eq!(
        status["by_scope"]["all"],
        json!({"total":4,"current":0,"stale":1,"unknown":1,"absent":2})
    );
    assert_eq!(
        status["by_scope"]["recent_leads_7d"],
        json!({"total":3,"current":0,"stale":1,"unknown":1,"absent":1})
    );
    profile.check_no_worker();
}

#[test]
fn preview_uses_custom_codex_home_and_never_creates_disk_index() {
    let profile = Profile::new();
    let path = profile.source.to_str().unwrap();
    let base = ["create-handoff", "--jsonl", path, "--dry-run"];
    let plan = &profile.json(&base)[0];
    assert_eq!(plan["source_engine"], "codex");
    assert_eq!(plan["worker_profile"], "fixture");
    assert_eq!(plan["model"], "fixture-worker");
    assert_eq!(plan["model_check"], "listed_in_cache");
    assert_eq!(plan["effort"], "ultra");
    assert!(plan["provider_timeout_secs"].as_u64().unwrap() > 2700);
    assert_eq!(plan["indexed"], false);
    let hidden = profile.json(&[base.as_slice(), &["--model", "fixture-hidden"]].concat());
    assert_eq!(hidden[0]["model_check"], "model_not_visible");
    let level = profile.json(&[base.as_slice(), &["--effort", "low"]].concat());
    assert_eq!(level[0]["model_check"], "effort_not_listed");
    let high = profile.json(&[base.as_slice(), &["--effort", "max"]].concat());
    assert_eq!(high[0]["model_check"], "listed_in_cache");
    fs::write(profile.root.join("gaal/config.toml"), "bad = [").unwrap();
    assert!(!profile.command("normal", &base).status.success());
    assert!(!profile.db.exists());
    profile.check_no_worker();
}

#[test]
fn generation_provenance_uses_the_input_cursor_and_detects_unindexed_growth() {
    let profile = Profile::new();
    let generated = profile.generate();
    assert_eq!(generated["coverage"], "current", "{generated}");
    let summary = profile.summary();
    assert_eq!(summary["coverage"], "current");
    assert_eq!(
        profile.json(&["recall", "--id", NATIVE, "--format", "summary"])[0],
        summary
    );
    let wrong = profile.command(
        "normal",
        &["recall", "--id", "01922222-2222-7222-8222-2222aabbccdd"],
    );
    assert_eq!(wrong.status.code(), Some(3));
    assert_eq!(summary["covered_through"], LAST);
    assert_eq!(summary["generated_at"], generated["generated_at"]);
    let path = Path::new(generated["handoff_path"].as_str().unwrap());
    let markdown = fs::read_to_string(path).unwrap();
    let snapshot = markdown
        .lines()
        .find_map(|line| line.strip_prefix("coverage_snapshot: "))
        .unwrap();
    let recorded: String = profile
        .conn()
        .query_row(
            "SELECT snapshot FROM handoff_coverage WHERE session_id=?1",
            [ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, snapshot);
    let snapshot: Value = serde_json::from_str(snapshot).unwrap();
    assert_eq!(snapshot["native_id"], NATIVE);
    assert_eq!(snapshot["covered_through"], LAST);
    assert_eq!(
        snapshot["source"]["size"],
        fs::metadata(&profile.source).unwrap().len()
    );
    let result = parse(profile.command("grow", &["create-handoff", ID]));
    assert_eq!(result[0]["coverage"], "stale");
    assert_eq!(
        profile.summary()["coverage_reason"],
        "source_grew_during_generation"
    );
    assert_eq!(
        coverage_status(&profile.conn()).unwrap()["by_scope"]["all"]["stale"],
        1
    );
    // A write after completion also invalidates the summary before indexing.
    let second = Profile::new();
    second.generate();
    let mut contents = fs::read_to_string(&second.source).unwrap();
    contents.push_str("{}\n");
    fs::write(&second.source, contents).unwrap();
    assert_eq!(second.summary()["coverage_reason"], "source_changed");
    let plan = second.json(&["create-handoff", ID, "--dry-run"]);
    assert!(plan[0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning.as_str().unwrap().contains("index checkpoint")));
    fs::remove_file(&second.source).unwrap();
    assert_eq!(second.summary()["coverage_reason"], "source_unavailable");
}

#[test]
fn a_late_worker_cannot_overwrite_a_newer_publication_or_follow_a_source_swap() {
    let profile = Profile::new();
    let old = profile.generate();
    let path = Path::new(old["handoff_path"].as_str().unwrap());
    let original = fs::read(path).unwrap();
    let race = profile.command("race", &["create-handoff", ID]);
    assert!(!race.status.success());
    assert!(String::from_utf8_lossy(&race.stderr).contains("another writer"));
    assert_eq!(profile.summary()["headline"], "Checklist winner");
    let winner = fs::read(path).unwrap();
    assert_ne!(winner, original);
    for action in ["fail", "swap"] {
        assert!(!profile
            .command(action, &["create-handoff", ID])
            .status
            .success());
        assert_eq!(fs::read(path).unwrap(), winner);
        assert_eq!(profile.summary()["headline"], "Checklist winner");
    }
    assert_eq!(profile.summary()["coverage"], "stale");
}

#[test]
fn relocated_compressed_source_and_direct_archive_plan_use_the_decoded_trace() {
    let profile = Profile::new();
    let direct = |p: &Path| {
        profile.json(&[
            "create-handoff",
            "--jsonl",
            p.to_str().unwrap(),
            "--dry-run",
        ])
    };
    let plain = direct(&profile.source);
    let generated = profile.generate();
    let archive = profile
        .root
        .join("custom-codex/archived_sessions")
        .join(profile.source.file_name().unwrap())
        .with_extension("jsonl.zst");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    let compressed = zstd::stream::encode_all(&fs::read(&profile.source).unwrap()[..], 1).unwrap();
    fs::write(&archive, &compressed).unwrap();
    fs::remove_file(&profile.source).unwrap();
    let by_id = profile.json(&["create-handoff", ID, "--dry-run"]);
    let explicit = direct(&archive);
    for plan in [&by_id[0], &explicit[0]] {
        assert_eq!(plan["source_engine"], "codex");
        assert_eq!(plan["indexed"], true);
        assert_eq!(plan["jsonl_path"], archive.to_str().unwrap());
        assert_eq!(
            plan["estimated_transcript_chars"],
            plain[0]["estimated_transcript_chars"]
        );
    }
    assert_eq!(generated["coverage"], "current");
    assert_eq!(profile.summary()["coverage"], "stale");
    fs::write(&archive, &compressed[..compressed.len() / 2]).unwrap();
    assert!(!profile
        .command("normal", &["create-handoff", ID, "--dry-run"])
        .status
        .success());
    assert!(!profile
        .command("normal", &["create-handoff", ID])
        .status
        .success());
    assert_eq!(
        fs::read_to_string(profile.root.join("gaal/invocations"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn a_shared_suffix_is_not_sufficient_identity_for_direct_jsonl() {
    let profile = Profile::new();
    let generated = profile.generate();
    let duplicate = profile.root.join("other.jsonl");
    let file = fs::read_to_string(&profile.source)
        .unwrap()
        .replace(NATIVE, "01922222-2222-7222-8222-2222aabbccdd");
    fs::write(&duplicate, &file).unwrap();
    for args in [
        vec![
            "create-handoff",
            "--jsonl",
            duplicate.to_str().unwrap(),
            "--dry-run",
        ],
        vec!["create-handoff", "--jsonl", duplicate.to_str().unwrap()],
    ] {
        assert!(!profile.command("normal", &args).status.success());
    }
    fs::write(&profile.source, &file).unwrap();
    assert!(!profile
        .command("normal", &["create-handoff", ID])
        .status
        .success());
    assert_eq!(profile.summary()["generated_at"], generated["generated_at"]);
    assert_eq!(
        fs::read_to_string(profile.root.join("gaal/invocations"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn an_empty_profile_does_not_create_an_index_or_start_a_worker() {
    let profile = Profile::new();
    let miss = profile.command("normal", &["recall", "topic", "--strict"]);
    assert_eq!(miss.status.code(), Some(1));
    let miss = profile.command("normal", &["recall", "--id", ID]);
    assert_eq!(miss.status.code(), Some(3));
    let unsupported = profile.command(
        "normal",
        &[
            "create-handoff",
            "--jsonl",
            profile.source.to_str().unwrap(),
            "--provider",
            "openrouter",
        ],
    );
    assert!(!unsupported.status.success());
    let plan = profile.json(&["create-handoff", "--batch", "--dry-run"]);
    assert_eq!(plan, json!([]));
    fs::write(
        profile.root.join("gaal/config.toml"),
        "[agent-mux]\neffort='persistent'\n",
    )
    .unwrap();
    let rejected = profile.command(
        "normal",
        &[
            "create-handoff",
            "--jsonl",
            profile.source.to_str().unwrap(),
        ],
    );
    assert!(!rejected.status.success());
    profile.check_no_worker();
    assert!(!profile.db.exists());
}

#[test]
fn unsuccessful_json_from_a_zero_exit_provider_never_overwrites_a_valid_handoff() {
    let profile = Profile::new();
    let handoff = profile.generate();
    let path = Path::new(handoff["handoff_path"].as_str().unwrap());
    let original = fs::read(path).unwrap();
    let argv = fs::read_to_string(profile.root.join("gaal/invocations")).unwrap();
    assert!(argv.contains("--engine codex --model fixture-worker -P fixture --effort ultra"));
    assert!(argv.contains("--sandbox read-only --codex-leaf"));
    assert!(argv.contains("--prompt-file") && !argv.contains("Read the checklist"));
    for action in [
        "rejected",
        "timeout",
        "partial",
        "blank",
        "invalid",
        "legacy-partial",
        "contradictory-timeout",
        "contradictory-failure",
        "nested-partial",
    ] {
        let output = profile.command(action, &["create-handoff", ID]);
        assert!(!output.status.success(), "{action}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-fragment"));
        assert_eq!(fs::read(path).unwrap(), original);
    }
    assert_eq!(profile.summary()["generated_at"], handoff["generated_at"]);
    assert!(!fs::read_dir(&profile.root).unwrap().flatten().any(|e| e
        .file_name()
        .to_string_lossy()
        .starts_with("gaal-agent-mux-")));
}

#[test]
fn a_snapshot_cannot_be_reattached_to_a_different_generation() {
    let profile = Profile::new();
    profile.generate();
    let direct = || profile.json(&["recall", "--id", ID, "--format", "handoff"]);
    assert!(direct()[0]["handoff"].is_string());
    profile
        .conn()
        .execute("UPDATE sessions SET last_indexed_offset = 0", [])
        .unwrap();
    assert_eq!(
        profile.summary()["coverage_reason"],
        "index_behind_snapshot"
    );
    profile
        .conn()
        .execute(
            "UPDATE handoffs SET generated_at = '2025-04-03T00:00:00Z'",
            [],
        )
        .unwrap();
    let rows = direct();
    assert_eq!(rows[0]["summary"]["coverage"], "unknown");
    assert!(rows[0]["handoff"].is_null());
}

#[test]
fn reindexing_preserves_provenance_and_stale_session_requires_explicit_refresh() {
    let profile = Profile::new();
    let handoff = profile.generate();
    let mut source = fs::read_to_string(&profile.source).unwrap();
    source.push_str("{\"type\":\"event_msg\",\"timestamp\":\"2025-04-02T00:02:00Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"Review again\"}}\n");
    fs::write(&profile.source, &source).unwrap();
    profile.json(&["index", "backfill", "--engine", "codex", "--force"]);
    let summary = profile.summary();
    assert_eq!(summary["generated_at"], handoff["generated_at"]);
    assert_eq!(summary["coverage"], "stale");
    assert_eq!(summary["coverage_reason"], "newer_indexed_activity");
    assert_eq!(summary["covered_through"], LAST);
    assert_eq!(summary["latest_activity_at"], "2025-04-02T00:02:00Z");
    let candidates = profile.json(&[
        "create-handoff",
        "--batch",
        "--dry-run",
        "--since",
        "2025-01-01",
        "--min-turns",
        "0",
    ]);
    assert_eq!(candidates, json!([]));
    assert_eq!(
        profile.json(&["create-handoff", ID])[0]["coverage"],
        "current"
    );
    assert_eq!(profile.summary()["covered_through"], "2025-04-02T00:02:00Z");
}

#[test]
fn an_unindexed_compressed_rollout_can_be_previewed_and_covered() {
    let profile = Profile::new();
    let archive = profile.source.with_extension("jsonl.zst");
    let raw = fs::read(&profile.source).unwrap();
    fs::write(&archive, zstd::stream::encode_all(&raw[..], 1).unwrap()).unwrap();
    fs::remove_file(&profile.source).unwrap();
    let args = ["create-handoff", "--jsonl", archive.to_str().unwrap()];
    let plan = profile.json(&[args.as_slice(), &["--dry-run"]].concat());
    assert_eq!(plan[0]["line_basis"], "rendered_transcript");
    assert_eq!(plan[0]["indexed"], false);
    assert!(!profile.db.exists());
    let handoff = profile.json(&args);
    assert_eq!(handoff[0]["coverage"], "current");
    assert_eq!(profile.summary()["covered_through"], LAST);
}

#[test]
fn batch_checks_for_an_existing_artifact_on_disk_and_never_refreshes_stale_rows() {
    let profile = Profile::new();
    profile.json(&["index", "backfill", "--engine", "codex", "--force"]);
    let args = [
        "create-handoff",
        "--batch",
        "--since",
        "2025-01-01",
        "--min-turns",
        "0",
    ];
    let pending = profile.json(&[args.as_slice(), &["--dry-run"]].concat());
    assert_eq!(pending[0]["status"], "pending");
    let plan = profile.json(&["create-handoff", ID, "--dry-run"]);
    let orphan = Path::new(plan[0]["handoff_path"].as_str().unwrap());
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(orphan, "Prior handoff without an index row").unwrap();
    let refused = profile.json(&args);
    assert_eq!(refused[0]["status"], "error");
    assert_eq!(
        fs::read_to_string(orphan).unwrap(),
        "Prior handoff without an index row"
    );
    profile.check_no_worker();
    fs::remove_file(orphan).unwrap();
    let generated = parse(profile.command("grow", &args));
    assert_eq!(generated[0]["status"], "success");
    assert_eq!(generated[0]["coverage"], "stale");
    assert_eq!(
        generated[0]["generated_at"],
        profile.summary()["generated_at"]
    );
    assert_eq!(profile.json(&args), json!([]));
}

#[test]
fn a_nonstandard_path_cannot_be_reused_for_another_native_id() {
    let profile = Profile::new();
    let path = profile.root.join("export.jsonl");
    fs::rename(&profile.source, &path).unwrap();
    let row = profile.json(&["create-handoff", "--jsonl", "export.jsonl"]);
    let changed = fs::read_to_string(&path)
        .unwrap()
        .replace(NATIVE, "01922222-2222-7222-8222-2222aabbccdd");
    fs::write(&path, changed).unwrap();
    let refused = profile.command("normal", &["create-handoff", ID]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("identity"));
    assert_eq!(profile.summary()["generated_at"], row[0]["generated_at"]);
}

#[test]
fn chunked_generation_keeps_the_original_watermark_if_the_source_grows() {
    let profile = Profile::new();
    let mut source = fs::read_to_string(&profile.source).unwrap();
    let long_request = "Please verify this item.\n".repeat(3550);
    let record = json!({"type":"event_msg","timestamp":"2025-04-02T00:01:30Z","payload":{"type":"user_message","message":long_request}});
    source.push_str(&format!("{record}\n"));
    fs::write(&profile.source, source).unwrap();
    let args = [
        "create-handoff",
        "--jsonl",
        profile.source.to_str().unwrap(),
    ];
    let preview = profile.json(&[args.as_slice(), &["--dry-run"]].concat());
    assert_eq!(preview[0]["strategy"], "chunked_turn_split");
    let row = parse(profile.command("grow", &args));
    assert_eq!(row[0]["coverage"], "stale");
    assert_eq!(row[0]["covered_through"], "2025-04-02T00:01:30Z");
    let calls = fs::read_to_string(profile.root.join("gaal/invocations")).unwrap();
    assert_eq!(
        calls.lines().count() as u64,
        preview[0]["estimated_llm_calls"].as_u64().unwrap()
    );
    let text = fs::read_to_string(row[0]["handoff_path"].as_str().unwrap()).unwrap();
    assert!(text.contains("## Coverage Manifest") && text.contains("rendered_transcript"));
    let expected = preview[0]["jsonl_lines"].as_u64().unwrap();
    for key in ["source_jsonl_lines", "planned_input_lines"] {
        let field = format!("- {key}: {expected}");
        assert_eq!(
            text.lines().filter(|line| *line == field).count(),
            1,
            "{field}"
        );
    }
    assert!(text
        .lines()
        .any(|line| line == "- line_basis: rendered_transcript"));
}

#[test]
fn recall_withholds_replaced_or_unverifiable_markdown_in_all_body_formats() {
    let profile = Profile::new();
    let generated = profile.generate();
    let path = Path::new(generated["handoff_path"].as_str().unwrap());
    let original = fs::read_to_string(path).unwrap();
    let body = original.split_once("\n---\n\n").unwrap().1;
    for altered in [
        body.to_string(),
        original.replacen("session_id: aabbccdd", "session_id: ddeeff00", 1),
        original.replacen(
            "session_id: aabbccdd",
            "session_id: aabbccdd\nsession_id: ddeeff00",
            1,
        ),
        original.replacen("generated_at:", "was_generated_at:", 1),
        original.replacen("coverage_snapshot:", "other_snapshot:", 1),
        original.replacen(NATIVE, "01922222-2222-7222-8222-2222aabbccdd", 1),
        original.replacen("Checklist normal", "Checklist altered", 1),
        original.replace(body, "unrelated body"),
    ] {
        assert_ne!(altered, original);
        fs::write(path, altered).unwrap();
        for format in ["handoff", "full"] {
            let row = profile.json(&["recall", "--id", ID, "--format", format]);
            assert!(row[0]["handoff"].is_null(), "{format}");
            assert_eq!(row[0]["summary"]["coverage"], "unknown");
        }
        assert_eq!(profile.summary()["coverage"], "unknown");
    }
    fs::write(path, original).unwrap();
    assert_eq!(profile.summary()["coverage"], "current");
    fs::remove_file(path).unwrap();
    assert_eq!(profile.summary()["coverage"], "unknown");
}

#[test]
fn unverified_legacy_markdown_is_still_readable_without_provenance() {
    let profile = Profile::new();
    let conn = profile.seed_legacy();
    let path = profile.root.join("legacy.md");
    fs::write(&path, "Legacy summary").unwrap();
    conn.execute(
        "UPDATE handoffs SET content_path=?1",
        [path.to_str().unwrap()],
    )
    .unwrap();
    let row = profile.json(&["recall", "--id", ID, "--format", "handoff"]);
    assert_eq!(row[0]["handoff"], "Legacy summary");
    assert_eq!(row[0]["summary"]["coverage"], "unknown");
}

#[test]
fn a_recorded_import_identity_blocks_swaps_before_first_successful_generation() {
    let profile = Profile::new();
    let path = profile.root.join("export.jsonl");
    fs::rename(&profile.source, &path).unwrap();
    let failed = profile.command("fail", &["create-handoff", "--jsonl", "export.jsonl"]);
    assert!(!failed.status.success());
    let conn = profile.conn();
    let prior: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key='codex:source:aabbccdd'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let prior: Value = serde_json::from_str(&prior).unwrap();
    assert_eq!(prior["imported_thread"], NATIVE);
    let swapped = fs::read_to_string(&path)
        .unwrap()
        .replace(NATIVE, "01922222-2222-7222-8222-2222aabbccdd");
    fs::write(&path, swapped).unwrap();
    for mut args in [
        vec!["create-handoff", ID],
        vec!["create-handoff", "--jsonl", "export.jsonl"],
    ] {
        assert!(!profile.command("normal", &args).status.success());
        args.push("--dry-run");
        assert!(!profile.command("normal", &args).status.success());
    }
    assert_eq!(
        fs::read_to_string(profile.root.join("gaal/invocations"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn an_explicit_window_applies_in_preview_and_again_before_a_worker_can_start() {
    let profile = Profile::new();
    let window = [
        ("GAAL_HANDOFF_WINDOW_START", "2025-04-01T00:00:00Z"),
        ("GAAL_HANDOFF_WINDOW_END", "2025-04-02T00:01:01Z"),
    ];
    let args = [
        "create-handoff",
        "--jsonl",
        profile.source.to_str().unwrap(),
    ];
    let preview = [args.as_slice(), &["--dry-run"]].concat();
    let plan = parse(profile.run_with_env("normal", &preview, &window));
    assert_eq!(plan[0]["session_id"], ID);
    assert!(!profile.db.exists());
    // A new event at the exclusive upper bound arrives after the preview.
    let mut content = fs::read_to_string(&profile.source).unwrap();
    content.push_str("{\"type\":\"event_msg\",\"timestamp\":\"2025-04-02T00:01:01Z\",\"payload\":{\"type\":\"user_message\",\"message\":\"new day\"}}\n");
    fs::write(&profile.source, content).unwrap();
    for command in [preview.as_slice(), args.as_slice()] {
        let result = profile.run_with_env("normal", command, &window);
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("outside authorized handoff window")
        );
        assert!(!profile
            .run_with_env("normal", command, &window[..1])
            .status
            .success());
    }
    profile.check_no_worker();
    assert!(!Path::new(plan[0]["handoff_path"].as_str().unwrap()).exists());
    // An authorized, stable input can be sent to the fixture worker.
    let broader = [
        window[0],
        ("GAAL_HANDOFF_WINDOW_END", "2025-04-03T00:00:00Z"),
    ];
    let row = parse(profile.run_with_env("normal", &args, &broader));
    assert_eq!(row[0]["coverage"], "current");
}

#[test]
fn bounded_handoff_rejects_a_non_codex_source_even_with_a_codex_worker() {
    let profile = Profile::new();
    let source = profile.root.join("claude.jsonl");
    fs::write(&source,format!("{}\n",json!({"timestamp":"2025-04-01T12:00:00Z","sessionId":"abc12345","type":"user","message":{"role":"user","content":"read the checklist"}}))).unwrap();
    let env = [
        ("GAAL_HANDOFF_WINDOW_START", "2025-04-01T00:00:00Z"),
        ("GAAL_HANDOFF_WINDOW_END", "2025-04-02T00:00:00Z"),
    ];
    let args = [
        "create-handoff",
        "--jsonl",
        source.to_str().unwrap(),
        "--engine",
        "codex",
    ];
    for query in [[args.as_slice(), &["--dry-run"]].concat(), args.to_vec()] {
        let result = profile.run_with_env("normal", &query, &env);
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("requires a Codex source"),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    profile.check_no_worker();
}

#[test]
#[cfg(unix)]
fn scoped_review_is_dry_only_and_a_named_exception_expires_on_growth() {
    let p = Profile::new();
    let args = ["create-handoff", "--jsonl", p.source.to_str().unwrap()];
    let preview = [args.as_slice(), &["--dry-run"]].concat();
    let start = ("GAAL_HANDOFF_WINDOW_START", "2025-04-02T00:00:00Z");
    let end = ("GAAL_HANDOFF_WINDOW_END", "2025-04-03T00:00:00Z");
    let review = [start, end, ("GAAL_HANDOFF_REVIEW_ONLY", "1")];
    let r = parse(p.run_with_env("normal", &preview, &review));
    assert_eq!(r[0]["source_extent"]["in_window"], 3);
    assert_eq!(r[0]["source_extent"]["outside_window"], 1);
    assert!(!p.db.exists());
    assert!(!p.run_with_env("normal", &args, &review).status.success());
    let batch = ["create-handoff", "--batch", "--dry-run"];
    assert!(!p.run_with_env("normal", &batch, &review).status.success());
    assert!(!p.db.exists());
    let stamp = &r[0]["source_stamp"];
    let auth = "GAAL_HANDOFF_REVIEWED_SOURCES";
    let record = |id: &str| json!({"start":start.1,"end":end.1,"sources":{(id):stamp}}).to_string();
    let approved = record(ID);
    let wrong = record("different");
    let grant = (auth, approved.as_str());
    for env in [
        [start, end, (auth, wrong.as_str())],
        [start, (end.0, "2025-04-02T13:00:00Z"), grant],
        [start, end, (auth, "{}")],
    ] {
        assert!(!p.run_with_env("normal", &args, &env).status.success());
    }
    p.check_no_worker();
    let env = [start, end, grant];
    let result = parse(p.run_with_env("normal", &args, &env));
    assert_eq!(result[0]["coverage"], "current");
    let calls = p.root.join("gaal/invocations");
    let prior = fs::read(&calls).unwrap();
    let data = fs::read_to_string(&p.source).unwrap();
    fs::write(&p.source, data + "\n").unwrap();
    for command in [preview.as_slice(), args.as_slice()] {
        let failed = p.run_with_env("normal", command, &env);
        assert!(!failed.status.success());
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("reviewed source snapshot changed")
        );
    }
    assert_eq!(fs::read(&calls).unwrap(), prior);
}

#[test]
fn bounded_generation_holds_an_in_day_change_until_index_catches_up() {
    let p = Profile::new();
    let window = [
        ("GAAL_HANDOFF_WINDOW_START", "2025-04-01T00:00:00Z"),
        ("GAAL_HANDOFF_WINDOW_END", "2025-04-03T00:00:00Z"),
    ];
    let repair = ["index", "backfill", "--engine", "codex"];
    p.json(&repair);
    let args = ["create-handoff", ID];
    let preview = ["create-handoff", ID, "--dry-run"];
    let prior = parse(p.run_with_env("normal", &preview, &window));
    assert_eq!(prior[0]["session_id"], ID);
    let data = fs::read_to_string(&p.source).unwrap();
    let next = json!({"type":"event_msg","timestamp":"2025-04-02T00:02:00Z","payload":{"type":"user_message","message":"Follow up"}});
    fs::write(&p.source, format!("{data}{next}\n")).unwrap();
    for cmd in [preview.as_slice(), args.as_slice()] {
        let held = p.run_with_env("normal", cmd, &window);
        assert!(!held.status.success());
        assert!(String::from_utf8_lossy(&held.stderr).contains("index checkpoint"));
    }
    p.check_no_worker();
    let review = [window[0], window[1], ("GAAL_HANDOFF_REVIEW_ONLY", "1")];
    let report = parse(p.run_with_env("normal", &preview, &review));
    assert_eq!(report[0]["source_index_current"], false);
    p.json(&repair);
    let latest = parse(p.run_with_env("normal", &preview, &window));
    assert_eq!(latest[0]["source_index_current"], true);
    assert_eq!(
        parse(p.run_with_env("normal", &args, &window))[0]["coverage"],
        "current"
    );
}
