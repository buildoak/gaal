//! Indexed Codex candidate inventories without reading transcript sources.
use super::*;
use rusqlite::{params, Connection};
use std::process::Output;

const SINCE: &str = "2026-09-19T16:00:00+04:00";
const BEFORE: &str = "2026-09-20T12:00:00Z";
const INSIDE: &str = "2026-09-19T13:00:00Z";

fn run(scratch: &Scratch, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gaal"))
        .args(args)
        .env("HOME", scratch.0.join("home"))
        .env("GAAL_HOME", scratch.0.join("gaal"))
        .env_remove("CODEX_HOME")
        .output()
        .unwrap()
}

fn new_db(scratch: &Scratch) -> Connection {
    let dir = scratch.0.join("gaal");
    fs::create_dir(&dir).unwrap();
    let conn = Connection::open(dir.join("index.db")).unwrap();
    gaal::db::init_db(&conn).unwrap();
    conn
}

fn indexed(conn: &Connection, id: &str, started: &str, latest: Option<&str>, source: &Path) {
    conn.execute(
        "INSERT INTO sessions
            (id, engine, started_at, last_event_at, jsonl_path, model, total_input_tokens)
         VALUES (?1, 'codex', ?2, ?3, ?4, 'PRIVATE_MODEL', 12345)",
        params![id, started, latest, source.to_str().unwrap()],
    )
    .unwrap();
}

fn inventory(scratch: &Scratch, since: &str, before: &str) -> Value {
    serde_json::from_str(&cli(
        scratch,
        &[
            "activity",
            "--inventory",
            "--since",
            since,
            "--before",
            before,
        ],
    ))
    .unwrap()
}

fn dispatch(scratch: &Scratch, id: &str, session: &str, engine: &str) {
    let dir = scratch.0.join("home/.agent-mux/dispatches").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("meta.json"),
        json!({"session_id":session, "engine":engine, "dispatch_id":id}).to_string(),
    )
    .unwrap();
}

#[test]
fn inventory_returns_all_indexed_candidates_and_only_inventory_fields() {
    let scratch = Scratch::new();
    let mut conn = new_db(&scratch);
    let tx = conn.transaction().unwrap();
    let session_dir = scratch.0.join("home/.codex/sessions/2026/09/17");
    let archive_dir = scratch.0.join("home/.codex/archived_sessions");
    fs::create_dir_all(&session_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();

    let root_name = format!("rollout-2026-09-17T11-00-00-{ROOT_ID}.jsonl");
    let archive = archive_dir.join(format!("{root_name}.zst"));
    // An unusable source remains an indexed candidate, and an archive move
    // can be found without decoding the archive or validating its header.
    fs::write(&archive, "PROTECTED_BODY_IN_AN_UNREADABLE_ARCHIVE").unwrap();
    indexed(
        &tx,
        "00000011",
        "2026-09-17T11:00:00Z",
        Some("2026-09-21T12:00:00Z"),
        &session_dir.join(root_name),
    );
    let child = session_dir.join(format!("rollout-2026-09-17T11-00-00-{CHILD_ID}.jsonl"));
    fs::write(&child, "PROTECTED_CHILD_SOURCE").unwrap();
    indexed(&tx, "00000012", INSIDE, None, &child);
    tx.execute(
        "UPDATE sessions SET session_type = 'subagent', parent_id = '00000011' WHERE id = '00000012'",
        [],
    )
    .unwrap();

    // Noise and missing rollout paths remain visible above the Markdown cap.
    for number in 1000..1251 {
        let thread = format!("019f0000-0000-7000-8000-{number:012x}");
        let path = session_dir.join(format!("rollout-2026-09-17T11-00-00-{thread}.jsonl"));
        indexed(&tx, &format!("{number:08x}"), INSIDE, None, &path);
    }

    let imported = "019f0000-0000-7000-8000-000000000013";
    let import_path = session_dir.join("rollout-import.jsonl");
    let mut meta = record("session_meta", json!({"id": imported}));
    meta["timestamp"] = json!(INSIDE);
    fs::write(
        &import_path,
        format!(
            "{meta}\n{}\n",
            message("assistant", "PROTECTED_BODY_WITHOUT_TIMESTAMP")
        ),
    )
    .unwrap();
    indexed(&tx, "00000013", INSIDE, None, &import_path);
    tx.execute(
        "INSERT INTO meta (key, value, updated_at) VALUES ('codex:source:00000013', ?1, 0)",
        [json!({"imported_thread": imported}).to_string()],
    )
    .unwrap();
    let legacy_path = session_dir.join("rollout-legacy-import.jsonl");
    indexed(&tx, "00000014", INSIDE, None, &legacy_path);

    let lower = session_dir.join("rollout-lower.jsonl");
    indexed(&tx, "lower", "2026-09-19T12:00:00Z", None, &lower);
    for (id, start) in [
        ("outside-old", "2026-09-19T11:59:59Z"),
        ("outside-boundary", BEFORE),
        ("outside-late", "2026-09-20T12:00:01Z"),
        ("no-indexed-timestamp", ""),
    ] {
        indexed(
            &tx,
            id,
            start,
            None,
            &session_dir.join("rollout-leak.jsonl"),
        );
    }
    tx.execute(
        "INSERT INTO sessions (id, engine, started_at, jsonl_path)
         VALUES ('wrong-engine', 'claude', ?1, 'private-claude.jsonl')",
        [INSIDE],
    )
    .unwrap();
    tx.commit().unwrap();
    drop(conn);

    let collision = "019f0001-0000-7000-8000-000000000011";
    for (id, session, engine) in [
        ("root", ROOT_ID, "codex"),
        ("child", CHILD_ID, "codex"),
        ("compact", ROOT_ID.replace('-', "").as_str(), "codex"),
        ("legacy", "00000011", "codex"),
        ("wrong-native", collision, "codex"),
        ("cross-engine", ROOT_ID, "claude"),
        ("later-dispatch", "outside-late", "codex"),
    ] {
        dispatch(&scratch, id, session, engine);
    }

    let db_path = scratch.0.join("gaal/index.db");
    let original_db = fs::read(&db_path).unwrap();
    let report = inventory(&scratch, SINCE, BEFORE);
    let rows = report["sessions"].as_array().unwrap();
    assert_eq!(
        report,
        json!({
            "schema": "gaal.activity.inventory.v1",
            "engine": "codex",
            "query_window": {"since": SINCE, "before": BEFORE, "semantics": "[since,before)"},
            "sessions": rows
        }),
    );
    assert_eq!(rows.len(), 256);
    assert!(rows
        .windows(2)
        .all(|pair| pair[0]["id"].as_str() < pair[1]["id"].as_str()));
    assert_eq!(
        rows[0],
        json!({
            "id": "00000011",
            "thread_id": ROOT_ID,
            "session_type": "standalone",
            "dispatch_ids": ["compact", "legacy", "root"],
            "carried_in": true,
            "source_path": archive
        }),
    );
    assert_eq!(
        rows[1],
        json!({
            "id": "00000012",
            "thread_id": CHILD_ID,
            "session_type": "subagent",
            "dispatch_ids": ["child"],
            "carried_in": false,
            "source_path": child
        }),
    );
    assert_eq!(rows[2]["thread_id"], imported);
    assert_eq!(rows[2]["source_path"], json!(import_path));
    assert!(rows[3]["thread_id"].is_null());
    assert_eq!(rows[3]["source_path"], json!(legacy_path));
    assert_eq!(rows.last().unwrap()["id"], "lower");
    assert_eq!(rows.last().unwrap()["carried_in"], false);
    assert_eq!(fs::read(&db_path).unwrap(), original_db);
    assert!(!scratch.0.join("gaal/data").exists());

    let body = report.to_string();
    for excluded in [
        "PROTECTED_BODY",
        "PRIVATE_MODEL",
        "wrong-native",
        "cross-engine",
        "later-dispatch",
        "rollout-leak",
        "wrong-engine",
    ] {
        assert!(!body.contains(excluded), "{excluded}");
    }
    let output = run(
        &scratch,
        &[
            "activity",
            "--events",
            "--session",
            imported,
            "--since",
            SINCE,
            "--before",
            BEFORE,
        ],
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("timestamp"));

    // Reindexing an already-overlapping thread's newer events cannot reorder
    // the inventory or leak its latest timestamp.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE sessions SET last_event_at = '2026-10-21T12:00:00Z' WHERE id = '00000012'",
        [],
    )
    .unwrap();
    drop(conn);
    assert_eq!(inventory(&scratch, SINCE, BEFORE), report);
}

#[test]
fn inventory_keeps_exact_offset_and_fractional_bounds() {
    let scratch = Scratch::new();
    let conn = new_db(&scratch);
    let since = "2026-09-19T16:00:00.0000000001+04:00";
    let before = "2026-09-19T12:00:00.0000000004Z";
    for (id, start, latest) in [
        ("out-early", "2026-09-19T12:00:00.0000000000Z", None),
        (
            "carried",
            "2026-09-19T12:00:00.0000000000Z",
            Some("2026-09-19T12:00:00.0000000001Z"),
        ),
        ("lower", "2026-09-19T12:00:00.0000000001Z", None),
        ("inside", "2026-09-19T12:00:00.0000000003Z", None),
        ("out-upper", before, None),
        ("out-late", "2026-09-19T12:00:00.0000000005Z", None),
    ] {
        indexed(
            &conn,
            id,
            start,
            latest,
            Path::new("/synthetic/rollout.jsonl"),
        );
    }
    drop(conn);
    let actual = inventory(&scratch, since, before);
    let rows = actual["sessions"].as_array().unwrap();
    let ids = rows
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["carried", "inside", "lower"]);
    assert_eq!(rows[0]["carried_in"], true);
    assert_eq!(rows[2]["carried_in"], false);
}

#[test]
fn inventory_requires_explicit_bounds_and_rejects_other_flags() {
    let scratch = Scratch::new();
    let args = [
        "activity",
        "--inventory",
        "--since",
        SINCE,
        "--before",
        BEFORE,
    ];
    for extra in [
        &["--engine", "codex"][..],
        &["--cwd", "repo"],
        &["--session", ROOT_ID],
        &["--skip-subagents"],
        &["--events"],
        &["--force"],
        &["--stdout"],
        &["--limit", "250"],
        &["--human"],
    ] {
        let mut attempt = args.to_vec();
        attempt.extend(extra);
        let result = run(&scratch, &attempt);
        assert!(!result.status.success(), "{attempt:?}");
        assert!(result.stdout.is_empty(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains(extra[0]));
    }
    for (attempt, issue) in [
        (
            &["activity", "--inventory", "--before", BEFORE][..],
            "--since",
        ),
        (&["activity", "--inventory", "--since", SINCE], "--before"),
        (
            &[
                "activity",
                "--inventory",
                "--since",
                "1d",
                "--before",
                BEFORE,
            ],
            "RFC3339",
        ),
        (
            &[
                "activity",
                "--inventory",
                "--since",
                SINCE,
                "--before",
                "2026-09-20T12:00:00",
            ],
            "timezone",
        ),
        (
            &[
                "activity",
                "--inventory",
                "--since",
                BEFORE,
                "--before",
                SINCE,
            ],
            "earlier",
        ),
    ] {
        let result = run(&scratch, attempt);
        assert!(!result.status.success(), "{attempt:?}");
        assert!(result.stdout.is_empty(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(issue),
            "{result:?}"
        );
    }
    let result = run(&scratch, &args);
    assert_eq!(result.status.code(), Some(10));
    assert!(!scratch.0.join("gaal").exists());

    drop(new_db(&scratch));
    let empty = inventory(&scratch, SINCE, BEFORE);
    assert_eq!(empty["sessions"], json!([]));
    assert!(!scratch.0.join("gaal/data").exists());
}
