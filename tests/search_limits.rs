//! End-to-end checks for exact fact counts, attribution and safe search upgrades.
//! All CLI calls run against isolated, synthetic homes.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use gaal::db::init_db;
use rusqlite::Connection;
use serde_json::Value;
use tantivy::schema::{Schema, INDEXED, STORED, STRING, TEXT};
use tantivy::{doc, Index};

struct Fixture {
    root: PathBuf,
    conn: Connection,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("gaal-limits-{:x}", rand::random::<u128>()));
        fs::create_dir(&root).unwrap();
        let conn = Connection::open(root.join("index.db")).unwrap();
        init_db(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO sessions(id,engine,cwd,started_at,jsonl_path) VALUES
             ('aaaaaaaa','codex','/project/Pilot','2026-12-01T00:00:00Z','a.jsonl'),
             ('bbbbbbbb','codex','/project/Pilot/work','2026-12-01T00:00:00Z','b.jsonl'),
             ('cccccccc','codex','/other','2026-12-01T00:00:00Z','c.jsonl'),
             ('dddddddd','claude','/project/Pilot','2026-12-01T00:00:00Z','d.jsonl');
             UPDATE sessions SET session_type='subagent',parent_id='aaaaaaaa' WHERE id='bbbbbbbb';
             INSERT INTO session_tags VALUES('aaaaaaaa','pilot');",
        )
        .unwrap();
        Self { root, conn }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", &self.root)
            .env("GAAL_HOME", &self.root)
            .env("CODEX_HOME", self.root.join(".codex"))
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn error(&self, args: &[&str], code: i32) -> Value {
        let output = self.run(args);
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["exit_code"], code);
        error
    }

    fn build(&self) {
        // Trigger a rebuild over the seeded SQLite rows without discovering
        // source files. The cutoff predates every synthetic fact.
        let result = self.json(&["index", "prune", "--before", "1900-01-01"]);
        assert_eq!(result["deleted"], 0);
    }

    /// Totals must cover the whole population. Each limit returns a stable
    /// prefix even when every score and timestamp ties.
    fn prefixes(&self, base: &[&str], key: &str, total: usize) -> Value {
        let mut previous = Vec::new();
        let mut last = Value::Null;
        for limit in [1_usize, 10, 12, 100, 500] {
            let limit_arg = limit.to_string();
            let mut args = base.to_vec();
            args.extend(["--limit", &limit_arg]);
            last = self.json(&args);
            assert_eq!(last["total"], total, "{args:?}");
            assert_eq!(last["shown"], total.min(limit));
            let rows = last[key].as_array().unwrap();
            assert_eq!(rows.len(), total.min(limit));
            assert!(rows.starts_with(&previous), "unstable prefix for {args:?}");
            previous = rows.clone();
        }
        last
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn search_counts_eligible_facts_before_limit_and_keeps_ties_stable() {
    let f = Fixture::new();
    f.conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<4096)
         INSERT INTO sessions(id,engine,cwd,started_at,jsonl_path)
         SELECT 'extra-'||n,'codex','/project/Pilot','2026-12-01T00:00:00Z','extra.jsonl' FROM seq;
         WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<5200)
         INSERT INTO facts(session_id,ts,fact_type,detail)
         SELECT 'aaaaaaaa','2026-12-05T01:00:00.123456788+01:00','user_prompt','tennissignal tennissignal' FROM seq;
         WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<513)
         INSERT INTO facts(session_id,ts,turn_number,fact_type,detail)
         SELECT CASE WHEN n%2=1 THEN 'bbbbbbbb' ELSE 'aaaaaaaa' END,
                '2026-12-04T19:00:00.123456789-05:00',n,'user_prompt','review the tennissignal schedule' FROM seq;
         INSERT INTO facts(session_id,ts,fact_type,detail) VALUES
          ('aaaaaaaa','invalid-time','user_prompt','tennissignal'),
          ('aaaaaaaa','2026-12-06T00:00:00Z','assistant_reply','tennissignal'),
          ('cccccccc','2026-12-06T00:00:00Z','user_prompt','tennissignal'),
          ('dddddddd','2026-12-06T00:00:00Z','user_prompt','tennissignal');",
    ).unwrap();
    f.build();
    let args = [
        "search",
        "tennissignal",
        "--field",
        "prompts",
        "--engine",
        "codex",
        "--cwd",
        "/pilot",
        "--since",
        "2026-12-05T00:00:00.123456789Z",
    ];
    let last = f.prefixes(&args, "results", 513);
    assert_eq!(last["skipped_invalid_timestamps"], 1);
    let first = &last["results"][0];
    assert_eq!(first["turn"], 513);
    assert_eq!(first["ts"], "2026-12-04T19:00:00.123456789-05:00");
    assert_eq!(first["parent_id"], "aaaaaaaa");
    assert_eq!(first["session_type"], "subagent");
    assert_eq!(last["results"][499]["turn"], 14);
    let mut human = args.to_vec();
    human.extend(["-H", "--limit", "1"]);
    let output = f.run(&human);
    assert!(output.status.success());
    let hints = String::from_utf8(output.stderr).unwrap();
    assert!(hints.contains("Showing 1 of 513"));
    assert!(hints.contains("invalid timestamps"));
    f.error(
        &[
            "search",
            "tennissignal",
            "--cwd",
            "nonexistent",
            "--since",
            "2026-01-01",
        ],
        1,
    );
    f.error(&["search", "tennissignal", "--since", "2026-12-07"], 1);
    f.error(&["search", "tennissignal", "--limit", "0"], 11);
    f.build();
    assert_eq!(
        f.json(&args)["results"][0],
        *first,
        "rebuild changed ordering"
    );
}

#[test]
fn files_include_both_read_and_write_without_boosting_the_score() {
    let f = Fixture::new();
    f.conn
        .execute_batch(
            "INSERT INTO facts(session_id,ts,turn_number,fact_type,subject,detail) VALUES
         ('aaaaaaaa','2026-12-05T00:00:00Z',1,'file_read','src/report.rs','report'),
         ('aaaaaaaa','2026-12-05T03:59:59+04:00',2,'file_write','src/report.rs','report'),
         ('aaaaaaaa','2026-12-04T20:00:01-04:00',3,'file_write','src/report.rs','report'),
         ('aaaaaaaa','2026-12-05T00:01:11Z',4,'command','src/report.rs','report'),
         ('aaaaaaaa','2026-12-05T00:01:12Z',5,'file_read','src/subjectonly.rs',NULL);",
        )
        .unwrap();
    f.build();
    let all = f.json(&["search", "report", "--since", "2026-12-05"]);
    let files = f.json(&[
        "search",
        "report",
        "--field",
        "files",
        "--since",
        "2026-12-05",
    ]);
    assert_eq!(all["total"], 3);
    assert_eq!(files["total"], 2);
    assert_eq!(files["results"][0]["turn"], 3);
    assert_eq!(files["results"][1]["turn"], 1);
    assert_eq!(files["results"][0]["score"], all["results"][1]["score"]);
    let subject = f.json(&[
        "search",
        "subjectonly",
        "--field",
        "files",
        "--since",
        "2026-12-05",
    ]);
    assert_eq!(subject["results"][0]["snippet"], "src/subjectonly.rs");
}

#[test]
fn who_applies_program_matching_before_limit_and_groups_only_shown_facts() {
    let f = Fixture::new();
    f.conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<4200)
         INSERT INTO facts(session_id,ts,fact_type,detail)
         SELECT 'aaaaaaaa','2026-12-05T10:00:00Z','command','echo \"cargo test && cargo run\"' FROM seq;
         WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<513)
         INSERT INTO facts(session_id,ts,fact_type,detail)
         SELECT CASE WHEN n%2=1 THEN 'bbbbbbbb' ELSE 'aaaaaaaa' END,
          '2026-12-05T00:00:00Z','command','env FOO=1 /usr/bin/cargo test '||n FROM seq;",
    ).unwrap();
    let args = ["who", "ran", "cargo", "--since", "2026-12-05", "--full"];
    let result = f.prefixes(&args, "sessions", 513);
    assert_eq!(
        result["sessions"][0]["detail"],
        "env FOO=1 /usr/bin/cargo test 513"
    );
    assert_eq!(
        result["sessions"][499]["detail"],
        "env FOO=1 /usr/bin/cargo test 14"
    );
    let grouped = f.json(&[
        "who",
        "ran",
        "cargo",
        "--since",
        "2026-12-05",
        "--limit",
        "3",
    ]);
    assert_eq!(grouped["total"], 513);
    assert_eq!(grouped["shown"], 3);
    assert_eq!(grouped["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(grouped["sessions"][0]["fact_count"], 2);
    assert_eq!(grouped["sessions"][0]["parent_id"], "aaaaaaaa");
    assert_eq!(grouped["sessions"][1]["fact_count"], 1);
    f.error(&["who", "ran", "test", "--since", "2026-12-05"], 1);
    f.error(&["who", "ran", "cargo", "--since", "2026-12-06"], 1);
    f.error(&["who", "ran", "cargo", "--limit", "0"], 11);
    let guidance = f.error(&["who", "ran", "cargo test"], 11).to_string();
    assert!(guidance.contains("gaal who ran cargo"));
    assert!(guidance.contains("gaal search --field commands"));
    f.error(&["who", "ran", "cargo", "--since", "7д"], 11);
}

#[test]
fn who_checks_offsets_failures_verb_and_folder_before_reporting_results() {
    let f = Fixture::new();
    f.conn.execute_batch(
        "INSERT INTO facts(session_id,ts,fact_type,detail,exit_code,success) VALUES
         ('aaaaaaaa','2026-12-05T23:59:59.999999999Z','command','git status | /usr/bin/make debug',NULL,0),
         ('aaaaaaaa','2026-12-06T02:00:00+04:00','command','cd work && sudo env BUILD=1 make docs',2,NULL),
         ('aaaaaaaa','2026-12-05T21:00:00-03:00','command','make other',1,0),
         ('aaaaaaaa','2026-12-05T10:00:00Z','command','make intent',NULL,NULL),
         ('aaaaaaaa','2026-12-05T10:00:00Z','command','make done',0,1),
         ('aaaaaaaa','2026-12-05T10:00:00Z','command','printf make',3,0),
         ('bbbbbbbb','2026-12-05T10:00:00Z','command','make untagged',1,0),
         ('dddddddd','2026-12-05T10:00:00Z','command','make otherengine',1,0),
         ('cccccccc','2026-12-05T10:00:00Z','command','make elsewhere',1,0);
         INSERT INTO facts(session_id,ts,fact_type,subject,detail) VALUES
         ('aaaaaaaa','2026-12-05T09:00:00Z','file_write','src/out.rs','write'),
         ('aaaaaaaa','2026-12-05T10:00:00Z','file_write','other/src/out.rs','src/'),
         ('aaaaaaaa','2026-12-05T10:00:00Z','file_read','src/out.rs','read'),
         ('aaaaaaaa','2026-12-05T10:00:00Z','command',NULL,'echo pkg'),
         ('aaaaaaaa','2026-12-05T09:00:00Z','command',NULL,'pip install pkg');",
    ).unwrap();
    let args = [
        "who",
        "ran",
        "make",
        "--failed",
        "--since",
        "2026-12-05",
        "--before",
        "2026-12-05",
        "--engine",
        "codex",
        "--cwd",
        "/pilot",
        "--tag",
        "pilot",
    ];
    let grouped = f.json(&args);
    assert_eq!(grouped["total"], 2);
    assert_eq!(
        grouped["sessions"][0]["latest_ts"],
        "2026-12-05T23:59:59.999999999Z"
    );
    let mut full_args = args.to_vec();
    full_args.push("--full");
    let full = f.json(&full_args);
    assert_eq!(full["sessions"][0]["success"], false);
    assert_eq!(full["sessions"][1]["exit_code"], 2);
    assert_eq!(
        f.json(&[
            "who",
            "wrote",
            "src/",
            "--since",
            "2026-12-05",
            "--limit",
            "1"
        ])["total"],
        1
    );
    assert_eq!(
        f.json(&[
            "who",
            "installed",
            "pkg",
            "--since",
            "2026-12-05",
            "--limit",
            "1"
        ])["total"],
        1
    );
}

fn write_legacy_index(f: &Fixture) -> Vec<u8> {
    // Original public Tantivy schema. No UTC fast fields or SQLite row ID.
    let mut schema = Schema::builder();
    let sid = schema.add_text_field("session_id", STRING | STORED);
    let engine = schema.add_text_field("engine", STRING | STORED);
    let turn = schema.add_u64_field("turn", INDEXED | STORED);
    let kind = schema.add_text_field("fact_type", STRING | STORED);
    schema.add_text_field("subject", TEXT | STORED);
    let detail = schema.add_text_field("detail", TEXT | STORED);
    let ts = schema.add_text_field("ts", STRING | STORED);
    schema.add_text_field("session_headline", TEXT | STORED);
    let path = f.root.join("tantivy");
    fs::create_dir(&path).unwrap();
    let index = Index::create_in_dir(&path, schema.build()).unwrap();
    let mut writer = index.writer(20_000_000).unwrap();
    for n in 0_u64..20 {
        let time = if n < 19 {
            "2026-12-01T00:00:00Z"
        } else {
            "2026-12-05T00:00:00Z"
        };
        writer
            .add_document(doc!(
                sid => "aaaaaaaa", engine => "codex", turn => n, kind => "user_prompt",
                detail => "legacyword", ts => time
            ))
            .unwrap();
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    fs::read(path.join("meta.json")).unwrap()
}

#[test]
fn legacy_index_survives_failed_upgrade_and_successful_retry() {
    let f = Fixture::new();
    let old = write_legacy_index(&f);
    let legacy = [
        "search",
        "legacyword",
        "--limit",
        "1",
        "--since",
        "2026-12-05",
    ];
    let updated = ["search", "updatedword", "--since", "2026-12-05"];
    assert_eq!(f.json(&legacy)["results"][0]["turn"], 19);
    f.conn
        .execute_batch(
            "INSERT INTO facts(session_id, ts, fact_type, detail) VALUES
        ('aaaaaaaa','2026-12-05T00:00:00Z','user_prompt','updatedword'),
        ('aaaaaaaa','2026-12-05T00:00:00Z','user_prompt',X'ff');",
        )
        .unwrap();
    // A non-text detail fails halfway through the upgrade, after creating
    // the sibling. No partial generation should be visible to readers.
    assert!(!f
        .run(&["index", "prune", "--before", "1900-01-01"])
        .status
        .success());
    assert!(f.root.join("tantivy-v2/meta.json").exists());
    // Both stale positives and stale negatives must be visibly unavailable.
    // Check the legacy bytes rather than trusting them after SQLite changed.
    assert_eq!(fs::read(f.root.join("tantivy/meta.json")).unwrap(), old);
    for args in [&legacy[..], &updated[..]] {
        assert!(f.error(args, 10)["error"]
            .as_str()
            .unwrap()
            .contains("refresh"));
    }
    f.conn
        .execute("DELETE FROM facts WHERE typeof(detail)='blob'", [])
        .unwrap();
    f.build();
    assert_eq!(f.json(&updated)["total"], 1);
    f.error(&legacy, 1);
    assert_eq!(fs::read(f.root.join("tantivy/meta.json")).unwrap(), old);

    // A failed subsequent rebuild must preserve committed bytes. The CLI
    // blocks stale reads until the newer committed facts are publishable.
    let published = fs::read(f.root.join("tantivy-v2/meta.json")).unwrap();
    f.conn
        .execute("UPDATE facts SET detail = X'ff'", [])
        .unwrap();
    assert!(!f
        .run(&["index", "prune", "--before", "1900-01-01"])
        .status
        .success());
    assert!(f.error(&updated, 10)["error"]
        .as_str()
        .unwrap()
        .contains("refresh"));
    assert_eq!(
        fs::read(f.root.join("tantivy-v2/meta.json")).unwrap(),
        published
    );
    assert_eq!(fs::read(f.root.join("tantivy/meta.json")).unwrap(), old);
    f.conn
        .execute("UPDATE facts SET detail='repairedword'", [])
        .unwrap();
    f.build();
    assert_eq!(
        f.json(&["search", "repairedword", "--since", "2026-12-05"])["total"],
        1
    );
}

#[test]
fn ran_distinguishes_programs_from_arguments_comments_and_here_documents() {
    let f = Fixture::new();
    let commands = [
        "printf '%s' 'cargo && cargo build'",
        "echo /usr/bin/cargo",
        "command -v cargo",
        "env sh -c 'printf cargo'",
        "echo done # fine; cargo test",
        "printf '\\n' \\; cargo",
        "cat <<'END'\ncargo build; cargo test\nEND\necho done",
        "echo ready\n\"/custom path/bin/cargo\" build",
        "/usr/bin/env -i FOO='two words' /usr/bin/cargo test",
        "sudo -u tester env FOO=1 /usr/bin/cargo fmt",
        "cat <<'END'\ntext\nEND\ncargo check",
        "/bin/bash -lc 'cd work && cargo check'",
        "cd work && \\\n cargo check",
        "if test -f manifest; then cargo check; fi",
    ];
    for cmd in commands {
        f.conn
            .execute(
                "INSERT INTO facts(session_id,ts,fact_type,detail)
             VALUES ('aaaaaaaa','2026-12-05T00:00:00Z','command',?1)",
                [cmd],
            )
            .unwrap();
    }
    let ran = |target: &str| f.json(&["who", "ran", target, "--full", "--since", "2026-12-01"]);
    let all = ran("cargo");
    assert_eq!(all["total"], 7);
    for (i, expected) in commands[7..].iter().rev().enumerate() {
        assert_eq!(all["sessions"][i]["detail"], *expected);
    }
    assert_eq!(ran("/usr/bin/cargo")["total"], 2);
    assert_eq!(ran("/custom path/bin/cargo")["total"], 1);
    f.build();
    // The command-field search remains the way to find argument evidence.
    let args = f.json(&[
        "search",
        "\"cargo test\"",
        "--field",
        "commands",
        "--since",
        "2026-12-01",
    ]);
    assert_eq!(args["total"], 3);
}

#[test]
fn interrupted_first_build_reports_a_missing_index_instead_of_empty_results() {
    let f = Fixture::new();
    f.conn
        .execute(
            "INSERT INTO facts(session_id,ts,fact_type,detail)
         VALUES('aaaaaaaa','2026-12-05T00:00:00Z','user_prompt',X'ff')",
            [],
        )
        .unwrap();
    assert!(!f
        .run(&["index", "prune", "--before", "1900-01-01"])
        .status
        .success());
    f.error(&["search", "needle", "--since", "2026-12-01"], 10);
    f.conn
        .execute("UPDATE facts SET detail='needle'", [])
        .unwrap();
    f.build();
    assert_eq!(
        f.json(&["search", "needle", "--since", "2026-12-01"])["total"],
        1
    );
}

#[test]
fn incompatible_schema_is_never_deleted_or_reused() {
    let f = Fixture::new();
    let primary = f.root.join("tantivy");
    fs::create_dir(&primary).unwrap();
    let mut unknown = Schema::builder();
    unknown.add_text_field("unrecognized", TEXT);
    Index::create_in_dir(&primary, unknown.build()).unwrap();
    let original = fs::read(primary.join("meta.json")).unwrap();
    f.conn
        .execute(
            "INSERT INTO facts(session_id,ts,fact_type,detail)
         VALUES('aaaaaaaa','2026-12-05T00:00:00Z','user_prompt','needle')",
            [],
        )
        .unwrap();
    f.build();
    assert_eq!(
        f.json(&["search", "needle", "--since", "2026-12-01"])["total"],
        1
    );
    assert_eq!(fs::read(primary.join("meta.json")).unwrap(), original);
}

#[test]
fn no_change_backfill_upgrades_legacy_search_only_once() {
    let f = Fixture::new();
    let original = write_legacy_index(&f);
    f.conn
        .execute(
            "INSERT INTO facts(session_id,ts,fact_type,detail)
         VALUES('aaaaaaaa','2026-12-05T00:00:00Z','user_prompt','backfilledword')",
            [],
        )
        .unwrap();
    let backfill = ["index", "backfill", "--engine", "codex"];
    f.json(&backfill);
    let generation = f.root.join("tantivy-v2/meta.json");
    let first = fs::read(&generation).unwrap();
    assert_eq!(
        f.json(&["search", "backfilledword", "--since", "2026-12-01"])["total"],
        1
    );
    f.json(&backfill);
    assert_eq!(fs::read(generation).unwrap(), first);
    assert_eq!(
        fs::read(f.root.join("tantivy/meta.json")).unwrap(),
        original
    );
}

#[test]
fn attribution_uses_the_right_evidence_for_each_verb_across_fact_types() {
    let f = Fixture::new();
    f.conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<20)
         INSERT INTO facts(session_id,ts,fact_type,subject,detail)
         SELECT 'aaaaaaaa','2026-12-05T10:00:00Z','file_read','elsewhere.rs','mentions module.rs' FROM seq;
         INSERT INTO facts(session_id,ts,fact_type,subject,detail) VALUES
          ('aaaaaaaa','2026-12-05T09:00:00Z','file_read','src/module.rs','read'),
          ('aaaaaaaa','2026-12-05T10:00:01Z','file_write','src/module.rs','write'),
          ('aaaaaaaa','2026-12-05T10:00:02Z','git_op','add','git add src/module.rs'),
          ('aaaaaaaa','2026-12-05T10:00:03Z','command',NULL,'cat src/module.rs'),
          ('aaaaaaaa','2026-12-05T11:00:00Z','command',NULL,'echo obsolete.txt'),
          ('aaaaaaaa','2026-12-05T09:00:00Z','command',NULL,'rm obsolete.txt');",
    ).unwrap();
    for (verb, target, total, latest) in [
        ("read", "module.rs", 1, "file_read"),
        ("wrote", "module.rs", 1, "file_write"),
        ("changed", "module.rs", 2, "git_op"),
        ("touched", "module.rs", 23, "command"),
        ("deleted", "obsolete.txt", 1, "command"),
    ] {
        let result = f.json(&[
            "who",
            verb,
            target,
            "--since",
            "2026-12-05",
            "--full",
            "--limit",
            "1",
        ]);
        assert_eq!(result["total"], total, "{verb}");
        assert_eq!(result["sessions"][0]["fact_type"], latest, "{verb}");
    }
}

#[test]
fn plain_search_requires_all_terms_and_preserves_explicit_expressions() {
    let f = Fixture::new();
    f.conn.execute_batch(
        "INSERT INTO facts(session_id,ts,turn_number,fact_type,subject,detail) VALUES
         ('aaaaaaaa','2026-12-05T01:00:00Z',1,'command',NULL,'cargo test'),
         ('aaaaaaaa','2026-12-05T02:00:00Z',2,'command',NULL,'test the entire long example with cargo'),
         ('aaaaaaaa','2026-12-05T03:00:00Z',3,'command',NULL,'cargo build'),
         ('aaaaaaaa','2026-12-05T04:00:00Z',4,'command',NULL,'unit test'),
         ('aaaaaaaa','2026-12-05T05:00:00Z',5,'command','cargo','test'),
         ('aaaaaaaa','2026-12-05T06:00:00Z',6,'command',NULL,'src/main.rs sqrt(36)'),
         ('aaaaaaaa','2026-12-05T07:00:00Z',7,'command',NULL,'src/main.rs sqrt(42)'),
         ('aaaaaaaa','2026-12-05T08:00:00Z',8,'command',NULL,'meeting at 19:25 https://example.org/docs');"
    ).unwrap();
    f.build();
    let search = |q: &str| f.json(&["search", q, "--since", "2026-12-01"]);
    let defaults = f.run(&["search", "--help"]);
    let help = String::from_utf8(defaults.stdout).unwrap();
    for text in ["--any", "30d", "default: all", "default: 20"] {
        assert!(help.contains(text), "{help}");
    }
    let both = search("cargo test");
    assert_eq!(both["total"], 3);
    assert_eq!(both["results"], search("cargo AND test")["results"]);
    let turns: Vec<_> = both["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["turn"].as_u64().unwrap())
        .collect();
    assert!(
        turns.iter().position(|t| *t == 1).unwrap() < turns.iter().position(|t| *t == 2).unwrap()
    );
    assert!(turns.contains(&5));
    let any = f.json(&["search", "cargo test", "--any", "--since", "2026-12-01"]);
    assert_eq!(any["total"], 5);
    assert_eq!(any["results"], search("cargo OR test")["results"]);
    assert_eq!(search("+cargo test")["total"], 4);
    assert_eq!(search("cargo -build")["total"], 3);
    assert_eq!(search("detail:cargo AND detail:test")["total"], 2);
    assert_eq!(search("\"cargo test\"")["total"], 1);
    assert_eq!(search("src/main.rs sqrt(36)")["total"], 1);
    assert_eq!(search("src/main.rs")["total"], 2);
    assert_eq!(search("meeting 19:25")["total"], 1);
    assert_eq!(search("https://example.org/docs")["total"], 1);
    let miss = f.error(&["search", "cargo missing", "--since", "2026-12-01"], 1);
    assert!(miss["hint"].as_str().unwrap().contains("--any"));
    for invalid in ["", "\"cargo test", "badfield:value"] {
        f.error(&["search", invalid, "--since", "2026-12-01"], 11);
    }
}
