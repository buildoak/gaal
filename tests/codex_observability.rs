//! Public CLI and storage contracts for mixed and resumed Codex sessions.
use gaal::db::{init_db, queries::*};
use gaal::model::{fact::ExecutionMeta, Fact, FactType as ModelFactType};
use gaal::parser::types::CodexTurn;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command};

const THREAD: &str = "01a10000-1111-7111-8888-5555c0ffee42";
const ID: &str = "c0ffee42";
const ORIGINAL: &str = "01a10000";
const T: &str = "2026-12-01T18:10:00Z";

fn session(db: &Connection, id: &str, path: &str) {
    db.execute("INSERT INTO sessions(id,engine,started_at,ended_at,jsonl_path) VALUES (?1,'codex',?2,?2,?3)",params![id,T,path]).unwrap();
}

fn sample(id: &str) -> Fact {
    Fact {
        id: None,
        session_id: ID.to_owned(),
        ts: T.to_owned(),
        turn_number: Some(1),
        fact_type: ModelFactType::Command,
        subject: Some("build".into()),
        detail: Some("build docs".into()),
        exit_code: None,
        success: Some(false),
        execution: Some(ExecutionMeta {
            id: id.into(),
            thread_id: THREAD.into(),
            turn_id: Some("t1".into()),
            model: Some("mixed".into()),
            effort: Some("ultra".into()),
            cwd: Some("/example".into()),
            status: "failed".into(),
            duration_ms: Some(101),
        }),
    }
}

#[test]
fn transactional_evidence_survives_duplicates_and_legacy_reads() {
    let db = Connection::open_in_memory().unwrap();
    init_db(&db).unwrap();
    session(&db, ID, "old");
    let first = insert_fact(&db, &sample("a")).unwrap();
    assert_eq!(first, insert_fact(&db, &sample("a")).unwrap());
    let second = insert_fact(&db, &sample("b")).unwrap();
    assert_ne!(first, second);
    let facts = get_facts(&db, ID, Some(FactType::Command)).unwrap();
    assert_eq!(facts.len(), 2);
    let mut first_fact = facts[0].clone();
    first_fact.id = None;
    assert_eq!(json!(first_fact), json!(sample("a")));
    // Roll the entire batch back, including native evidence already inserted.
    let mut invalid = sample("d");
    invalid.session_id = "missing".into();
    assert!(insert_facts_batch(&db, &[sample("c"), invalid]).is_err());
    assert_eq!(get_facts(&db, ID, None).unwrap().len(), 2);
    let announced = CodexTurn {
        turn_id: "t1".into(),
        ts: Some(T.into()),
        effort: None,
        model: None,
    };
    let enriched = CodexTurn {
        turn_id: "t1".into(),
        ts: Some("later".into()),
        effort: Some("ultra".into()),
        model: Some("mixed".into()),
    };
    store_codex_turns(&db, ID, &[announced], true).unwrap();
    store_codex_turns(&db, ID, &[enriched], false).unwrap();
    let turns = codex_turns(&db, ID).unwrap().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn.ts.as_deref(), Some(T));
    assert_eq!(turns[0].turn.effort.as_deref(), Some("ultra"));
    assert_eq!((turns[0].commands, turns[0].failed_commands), (2, 2));
    db.execute("DELETE FROM facts WHERE id=?1", [first])
        .unwrap();
    assert_eq!(codex_turns(&db, ID).unwrap().unwrap()[0].commands, 1);
    store_codex_turns(&db, ID, &[], true).unwrap();
    assert!(codex_turns(&db, ID).unwrap().unwrap().is_empty());
    db.execute_batch("DROP TABLE command_executions; DROP TABLE codex_turns;")
        .unwrap();
    assert!(get_facts(&db, ID, None).unwrap()[0].execution.is_none());
    assert!(codex_turns(&db, ID).unwrap().is_none());
    init_db(&db).unwrap();
    assert!(codex_turns(&db, ID).unwrap().unwrap().is_empty());
}

struct Lab {
    root: PathBuf,
    path: PathBuf,
}
impl Lab {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("gaal-observe-{}", rand::random::<u64>()));
        let folder = root.join("custom/sessions/2026/12/01");
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("rollout-2026-12-01T18-10-00-{THREAD}.jsonl"));
        let lab = Self { root, path };
        lab.write();
        lab
    }
    fn write(&self) {
        let records = [
            json!({"type":"session_meta","payload":{"id":THREAD,"cwd":"/demo","timestamp":T,"cli_version":"0.178.0"}}),
            json!({"type":"turn_context","payload":{"turn_id":"t1","model":"first-model","effort":"persistent"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"A short test"}]}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":THREAD,"turn_id":"t1","item":{"type":"CommandExecution","id":"exec1","command":["/bin/sh","-lc","echo example"],"aggregated_output":"PROBE_8448\n","status":"completed","exit_code":0}}}),
            json!({"type":"turn_context","payload":{"turn_id":"t2","model":"second-model","effort":"ultra"}}),
        ];
        let mut payload = String::new();
        for mut row in records {
            row["timestamp"] = json!(T);
            payload.push_str(&format!("{row}\n"));
        }
        fs::write(&self.path, payload).unwrap();
    }
    fn db(&self) -> Connection {
        Connection::open(self.root.join("gaal/index.db")).unwrap()
    }
    fn run(&self, args: &[&str], exit: i32) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env_clear()
            .env("HOME", &self.root)
            .env("CODEX_HOME", self.root.join("custom"))
            .env("GAAL_HOME", self.root.join("gaal"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(exit),
            "{args:?}: {} / {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(if exit == 0 { out.stdout } else { out.stderr }).unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(args, 0)).unwrap()
    }
    fn backfill(&self) {
        let summary = self.json(&["index", "backfill", "--engine", "codex", "--force"]);
        assert_eq!(summary["errors"], 0);
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn same_turn_filters_native_identity_and_resumed_source_freshness() {
    let lab = Lab::new();
    lab.json(&["index", "status"]);
    assert!(!lab.root.join("gaal/index.db").exists());
    lab.backfill();
    let view = lab.json(&["inspect", THREAD, "--turns"]);
    assert_eq!(view["coverage"], "current");
    assert_eq!(view["thread_id"], THREAD);
    assert_eq!(view["turns"][0]["commands"], 1);
    assert_eq!(view["turns"][1]["commands"], 0);
    assert_eq!(view["turns"][1]["effort"], "ultra");
    assert!(view.get("commands").is_none());
    let combined = lab.json(&["inspect", THREAD, "--turns", "--commands"]);
    assert_eq!(combined["turns"], view["turns"]);
    assert_eq!(
        combined["commands"],
        lab.json(&["inspect", ID, "--commands"])["commands"]
    );
    assert_eq!(combined["commands"][0]["execution"]["turn_id"], "t1");
    let readable = lab.run(&["inspect", ID, "--turns", "--commands", "-H"], 0);
    assert!(
        readable.contains("t1") && readable.contains("echo example") && readable.contains("ultra")
    );
    assert_eq!(lab.json(&["inspect", "--ids", ID, "--turns"])[0], view);
    lab.run(
        &["inspect", "01a20000-1111-7111-8888-5555c0ffee42", "--turns"],
        3,
    );
    assert!(lab
        .run(&["inspect", ID, "--turns", "-H"], 0)
        .contains("persistent"));
    assert_eq!(
        lab.json(&[
            "ls",
            "--turn-model",
            "first-model",
            "--effort",
            "persistent",
            "--all"
        ])["total"],
        1
    );
    assert_eq!(
        lab.json(&[
            "ls",
            "--turn-model",
            "second-model",
            "--effort",
            "ultra",
            "--aggregate"
        ])["sessions"],
        1
    );
    lab.run(
        &[
            "ls",
            "--turn-model",
            "first-model",
            "--effort",
            "ultra",
            "--all",
        ],
        1,
    );
    let status = lab.json(&["index", "status"]);
    assert_eq!(status["codex"]["source_checkpoints"], 1);
    assert_eq!(status["search_refresh_pending"], false);
    assert_eq!(status["handoff_coverage"]["by_scope"]["all"]["absent"], 1);
    let first = lab.run(&["transcript", ID, "--stdout"], 0);
    assert!(first.contains("A short test"));
    let old_time = fs::metadata(&lab.path).unwrap().modified().unwrap();
    let mut data = fs::read_to_string(&lab.path).unwrap();
    data.push_str(&format!("{}\n",json!({"type":"response_item","timestamp":"2026-12-01T18:20:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"New material after resume"}]}})));
    fs::write(&lab.path, data).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&lab.path)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    assert_eq!(lab.json(&["inspect", ID, "--turns"])["coverage"], "stale");
    assert!(lab
        .run(&["transcript", ID, "--stdout"], 0)
        .contains("New material after resume"));
    lab.json(&["index", "reindex", THREAD]);
    assert_eq!(lab.json(&["inspect", ID, "--turns"])["coverage"], "current");
}

#[test]
fn full_repair_consolidates_only_an_unowned_legacy_duplicate() {
    let lab = Lab::new();
    lab.backfill();
    let db = lab.db();
    session(&db, ORIGINAL, lab.path.to_str().unwrap());
    db.execute("INSERT INTO session_tags VALUES(?1,'keep')", [ORIGINAL])
        .unwrap();
    let preview = [
        "index",
        "backfill",
        "--engine",
        "codex",
        "--force",
        "--dry-run",
    ];
    assert_eq!(lab.json(&preview)["legacy_duplicate_candidates"], json!([]));
    lab.backfill();
    assert_eq!(get_tags(&db, ORIGINAL).unwrap(), vec!["keep"]);
    db.execute("DELETE FROM session_tags WHERE session_id=?1", [ORIGINAL])
        .unwrap();
    assert_eq!(
        lab.json(&preview)["legacy_duplicate_candidates"],
        json!([ORIGINAL])
    );
    assert!(get_session(&db, ORIGINAL).unwrap().is_some());
    lab.json(&["index", "backfill", "--engine", "codex"]);
    assert!(get_session(&db, ORIGINAL).unwrap().is_some());
    lab.backfill();
    assert!(get_session(&db, ORIGINAL).unwrap().is_none());
    assert_eq!(lab.json(&["inspect", ORIGINAL, "--turns"])["id"], ID);
    assert_eq!(lab.json(&["ls", "--all"])["total"], 1);
    lab.backfill();
    assert_eq!(lab.json(&["inspect", ORIGINAL, "--turns"])["id"], ID);
}

#[test]
fn salt_uses_current_codex_outputs_and_an_explicit_cold_scan() {
    let lab = Lab::new();
    let live = ["find-salt", "PROBE_8448", "--engine", "codex"];
    assert_eq!(lab.json(&live)["session_id"], THREAD);
    lab.run(&["find-salt", "A short test", "--engine", "codex"], 3);
    let compressed = zstd::stream::encode_all(fs::read(&lab.path).unwrap().as_slice(), 1).unwrap();
    fs::write(lab.path.with_extension("jsonl.zst"), compressed).unwrap();
    fs::remove_file(&lab.path).unwrap();
    lab.run(&live, 3);
    assert_eq!(
        lab.json(&[
            "find-salt",
            "PROBE_8448",
            "--engine",
            "codex",
            "--include-compressed"
        ])["session_id"],
        THREAD
    );
}

#[test]
fn noise_and_multiple_tags_are_filtered_before_the_page_limit() {
    let lab = Lab::new();
    lab.backfill();
    let db = lab.db();
    db.execute("INSERT INTO session_tags VALUES (?1,'a'),(?1,'b')", [ID])
        .unwrap();
    for n in 0..40 {
        let id = format!("f{n:07}");
        session(&db, &id, "fake");
        db.execute("UPDATE sessions SET started_at='2026-12-03T10:10:00Z',ended_at='2026-12-03T10:10:01Z' WHERE id=?1",[&id]).unwrap();
        db.execute("INSERT INTO session_tags VALUES (?1,'a')", [&id])
            .unwrap();
    }
    let filtered = lab.json(&["ls", "--limit", "1"]);
    assert_eq!(filtered["sessions"][0]["id"], ID);
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["total_unfiltered"], 41);
    let all = lab.json(&["ls", "--all", "--limit", "1"]);
    assert_eq!(all["shown"], 1);
    assert_eq!(all["total"], 41);
    assert_eq!(
        lab.json(&["ls", "--all", "--tag", "a", "--tag", "b", "--limit", "1"])["sessions"][0]["id"],
        ID
    );
}

#[test]
fn status_surfaces_broken_tag_links_without_reassigning_them() {
    let lab = Lab::new();
    lab.backfill();
    let db = lab.db();
    db.execute_batch("PRAGMA foreign_keys=OFF;
        INSERT INTO session_tags VALUES('unknown-old-id','a'),('unknown-old-id','b'),('c0ffee42','a');
        INSERT INTO meta(key,value,updated_at) VALUES('codex:source:gone','{}',0);").unwrap();
    let status = lab.json(&["index", "status"]);
    assert_eq!(status["orphaned_tag_assignments"], 2);
    assert_eq!(status["orphaned_tag_session_ids"], 1);
    assert_eq!(status["codex"]["source_checkpoints"], 1);
    assert!(lab
        .run(&["index", "status", "-H"], 0)
        .contains("2 tag assignments"));
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM session_tags", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
}

#[test]
fn stale_search_neither_serves_old_hits_nor_claims_absence() {
    let lab = Lab::new();
    lab.backfill();
    let db = lab.db();
    db.execute_batch(
        "UPDATE facts SET detail='replacedprompt' WHERE fact_type='user_prompt';
        INSERT INTO meta(key,value,updated_at) VALUES('search:pending','interrupted',0);",
    )
    .unwrap();
    for q in ["short", "replacedprompt"] {
        let payload: Value =
            serde_json::from_str(&lab.run(&["search", q, "--since", "2020-01-01"], 10)).unwrap();
        assert_eq!(payload["ok"], false);
        assert!(payload["error"].as_str().unwrap().contains("refresh"));
        assert!(payload["example"]
            .as_str()
            .unwrap()
            .contains("index backfill"));
    }
    let summary = lab.json(&["index", "backfill", "--engine", "codex"]);
    assert_eq!(summary["indexed"], 0);
    assert_eq!(
        lab.json(&["search", "replacedprompt", "--since", "2020-01-01"])["total"],
        1
    );
}

#[test]
fn status_does_not_migrate_old_sources_for_a_preview() {
    let lab = Lab::new();
    lab.backfill();
    let db = lab.db();
    db.execute_batch("DROP TABLE meta").unwrap();
    let status = lab.json(&["index", "status"]);
    assert_eq!(status["codex"]["source_checkpoints"], 0);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='meta'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn listing_uses_indexed_evidence_before_pagination_and_aggregation() {
    let lab = Lab::new();
    lab.backfill();
    let db = lab.db();
    db.execute_batch(
        "INSERT INTO sessions(id,engine,started_at,ended_at,last_event_at,jsonl_path,total_input_tokens) VALUES
        ('carried','codex','2026-12-01T00:00:00Z','2026-12-07T00:00:00Z',NULL,'a',1),
        ('dormant','codex','2026-12-01T00:00:00Z','2026-12-07T00:00:00Z',NULL,'b',2),
        ('started','claude','2026-12-04T15:00:00-05:00','2026-12-06T00:00:00Z',NULL,'c',4),
        ('resumed','codex','2026-12-01T00:00:00Z','2026-12-01T10:00:00Z','2026-12-05T05:00:00','d',8),
        ('ended','codex','2026-12-01T00:00:00Z','2026-12-05T01:00:00Z',NULL,'e',16),
        ('silent','codex','2026-12-01T00:00:00Z',NULL,NULL,'f',32),
        ('noise','codex','2026-12-05T03:00:00Z','2026-12-05T03:00:01Z',NULL,'g',64),
        ('boundary','codex','2026-12-06T00:00:00+04:00',NULL,NULL,'h',128);
        INSERT INTO facts(session_id,ts,fact_type) VALUES
        ('carried','2026-12-05T23:59:59.999999999+04:00','assistant_reply'),
        ('dormant','2026-12-04T19:59:59.999999999Z','command'),
        ('dormant','2026-12-05T20:00:00.000Z','command'),
        ('dormant','bad','user_prompt');
        INSERT INTO codex_turns VALUES('silent','t','2026-12-05T06:00:00Z','demo','high');
        INSERT INTO session_tags VALUES('carried','x'),('carried','y'),('ended','x');"
    ).unwrap();
    let window = [
        "ls",
        "--since",
        "2026-12-05",
        "--before",
        "2026-12-06",
        "--tz",
        "+04:00",
    ];
    let query = |extra: &[&str]| lab.json(&[window.as_slice(), extra].concat());
    let page = query(&["--limit", "1"]);
    assert_eq!(
        page["query_window"],
        json!({"from":"2026-12-04T20:00:00Z","to":"2026-12-05T20:00:00Z","field":"activity","semantics":"[from,to)"})
    );
    assert_eq!(page["shown"], 1);
    assert_eq!(page["total"], 5);
    assert_eq!(page["total_unfiltered"], 6);
    assert_eq!(page["sessions"][0]["id"], "carried");
    assert_eq!(
        page["sessions"][0]["matched_at"],
        "2026-12-05T19:59:59.999999999Z"
    );
    assert_eq!(page["sessions"][0]["carried_in"], true);
    let agg = query(&["--aggregate", "--limit", "1"]);
    assert_eq!(agg["sessions"], page["total"]);
    assert_eq!(agg["query_window"], page["query_window"]);
    assert_eq!(agg["total_input_tokens"], 61);
    assert_eq!(query(&["--all", "--aggregate"])["sessions"], 6);
    assert_eq!(query(&["--started"])["total"], 1);
    assert_eq!(query(&["--started", "--all"])["total"], 2);
    assert_eq!(
        query(&["--sort", "started"])["sessions"][0]["id"],
        "started"
    );
    assert_eq!(query(&["--tag", "x", "--tag", "y"])["total"], 1);
    assert_eq!(
        query(&["--turn-model", "demo", "--effort", "high"])["sessions"][0]["id"],
        "silent"
    );
    assert!(lab
        .run(&[window.as_slice(), &["-H"]].concat(), 0)
        .contains("Matched"));
    let inventory = lab.json(&[
        "activity",
        "--inventory",
        "--since",
        "2026-12-04T20:00:00Z",
        "--before",
        "2026-12-05T20:00:00Z",
    ]);
    assert!(inventory["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "dormant"));
    assert!(!query(&["--all"])["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "dormant"));
    let instant = lab.json(&[
        "ls",
        "--since",
        "2026-12-05T19:59:59.999999999Z",
        "--before",
        "2026-12-05T20:00:00Z",
        "--tz",
        "-08:00",
    ]);
    assert_eq!(instant["total"], 1);
    lab.run(&["ls", "--since", "today", "--before", "today"], 11);
    lab.run(&["ls", "--since", "today", "--tz", "+28:00"], 11);
}
