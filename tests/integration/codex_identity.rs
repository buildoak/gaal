//! A shared eight-digit suffix never authorizes reading another thread.
use super::*;
use gaal::render::session_md::{
    render_session_activity_markdown_with_db, render_session_markdown_with_db, TimeWindow,
};
use rusqlite::Connection;

const OTHER: &str = "019f0001-0000-7000-8000-000000000011";
const SHORT: &str = "00000011";
const SINCE: &str = "2026-09-19T12:00:00Z";
const BEFORE: &str = "2026-09-19T12:01:00Z";
const ACTIVITY: &[&str] = &[
    "activity",
    "--session",
    SHORT,
    "--since",
    SINCE,
    "--before",
    BEFORE,
    "--stdout",
];

fn source(scratch: &Scratch, imported: bool) -> PathBuf {
    let dir = scratch.0.join("home/.codex/sessions/2026/09/19");
    fs::create_dir_all(&dir).unwrap();
    if imported {
        dir.join("rollout-import.jsonl")
    } else {
        dir.join(format!("rollout-2026-09-19T12-00-00-{ROOT_ID}.jsonl"))
    }
}

fn backfill(scratch: &Scratch) {
    let summary: Value =
        serde_json::from_str(&cli(scratch, &["index", "backfill", "--engine", "codex"])).unwrap();
    assert_eq!(summary["errors"], 0, "{summary}");
}

fn rejected(scratch: &Scratch, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_gaal"))
        .args(args)
        .env("HOME", scratch.0.join("home"))
        .env_remove("CODEX_HOME")
        .env("GAAL_HOME", scratch.0.join("gaal"))
        .output()
        .unwrap();
    assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("OTHER_PROMPT"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("OTHER_PROMPT"));
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn replacement_with_same_suffix_cannot_render_or_replace_cached_transcripts() {
    for imported in [false, true] {
        let scratch = Scratch::new();
        let path = source(&scratch, imported);
        let data = lines(&modern_rows(false)).concat();
        fs::write(&path, &data).unwrap();
        backfill(&scratch);
        let result: Value = serde_json::from_str(&cli(&scratch, &["transcript", SHORT])).unwrap();
        let cache = Path::new(result["path"].as_str().unwrap());
        let prior = fs::read_to_string(cache).unwrap();
        let stamp = fs::read(cache.with_extension("md.source.json")).unwrap();
        assert!(prior.contains("ROOT_PROMPT"));
        fs::write(
            &path,
            data.replace(ROOT_ID, OTHER)
                .replace("ROOT_PROMPT", "OTHER_PROMPT"),
        )
        .unwrap();
        for args in [
            &["transcript", SHORT, "--stdout"][..],
            &["transcript", ROOT_ID, "--stdout", "--force"][..],
            ACTIVITY,
        ] {
            let reason = rejected(&scratch, args);
            assert!(reason.contains("identity"), "{args:?} {reason}");
        }
        assert_eq!(fs::read_to_string(cache).unwrap(), prior);
        assert_eq!(
            fs::read(cache.with_extension("md.source.json")).unwrap(),
            stamp
        );

        // The guard also protects renderers called directly, after parsing
        // the stream and before the indexed short ID overrides frontmatter.
        let conn = Connection::open(scratch.0.join("gaal/index.db")).unwrap();
        assert!(render_session_markdown_with_db(&path, &conn, Some(SHORT)).is_err());
        let window = TimeWindow {
            since: SINCE.into(),
            before: BEFORE.into(),
        };
        assert!(
            render_session_activity_markdown_with_db(&path, Some(&conn), Some(SHORT), &window)
                .is_err()
        );
        let observed: Value =
            serde_json::from_str(&cli(&scratch, &["inspect", ROOT_ID, "--turns"])).unwrap();
        assert_eq!(observed["thread_id"], ROOT_ID);
        assert_eq!(observed["coverage"], "stale");
        rejected(&scratch, &["inspect", OTHER, "--turns"]);

        // A reused path containing a different engine's trace cannot be
        // accepted merely because its filename is still the original one.
        let foreign = json!({
            "type":"user", "sessionId":OTHER, "timestamp":SINCE,
            "message":{"role":"user","content":"OTHER_PROMPT"}
        });
        fs::write(&path, format!("{foreign}\n")).unwrap();
        let reason = rejected(&scratch, &["transcript", SHORT, "--stdout"]);
        assert!(reason.contains("identity"), "{reason}");
        assert_eq!(fs::read_to_string(cache).unwrap(), prior);
    }
}

#[test]
fn imported_thread_keeps_its_full_id_even_offline() {
    let scratch = Scratch::new();
    let path = source(&scratch, true);
    fs::write(&path, lines(&modern_rows(false)).concat()).unwrap();
    backfill(&scratch);
    assert!(cli(&scratch, &["inspect", SHORT, "--turns", "-H"]).contains(ROOT_ID));
    for (id, coverage) in [(SHORT, "current"), (ROOT_ID, "source_unavailable")] {
        if id == ROOT_ID {
            fs::remove_file(&path).unwrap();
        }
        let observed: Value =
            serde_json::from_str(&cli(&scratch, &["inspect", id, "--turns"])).unwrap();
        assert_eq!(observed["id"], SHORT);
        assert_eq!(observed["thread_id"], ROOT_ID);
        assert_eq!(observed["coverage"], coverage);
    }
    rejected(&scratch, &["inspect", OTHER, "--turns"]);
}

#[test]
fn colliding_parent_cannot_claim_an_import_during_immediate_or_deferred_linking() {
    for child_first in [false, true] {
        let scratch = Scratch::new();
        let path = source(&scratch, true);
        let mut child = modern_rows(true);
        child[0]["payload"]["forked_from_id"] = json!(OTHER);
        let write_child = |rows: &[Value]| write_rollout(path.parent().unwrap(), CHILD_ID, rows);
        if child_first {
            write_child(&child);
        } else {
            fs::write(&path, lines(&modern_rows(false)).concat()).unwrap();
        }
        backfill(&scratch);
        if child_first {
            fs::write(&path, lines(&modern_rows(false)).concat()).unwrap();
        } else {
            write_child(&child);
        }
        backfill(&scratch);
        let conn = Connection::open(scratch.0.join("gaal/index.db")).unwrap();
        let linkage = || {
            conn.query_row(
                "SELECT p.session_type, c.parent_id FROM sessions p, sessions c
             WHERE p.id='00000011' AND c.id='00000012'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(linkage(), ("standalone".into(), None));
        child[0]["payload"]["forked_from_id"] = json!(ROOT_ID);
        write_child(&child);
        backfill(&scratch);
        assert_eq!(linkage(), ("coordinator".into(), Some(SHORT.into())));
    }
}

#[test]
fn standard_rollout_without_header_keeps_its_filename_identity() {
    let scratch = Scratch::new();
    let path = source(&scratch, false);
    let mut rows = modern_rows(false);
    // A turn can have its own id. It must not stand in for the thread UUID.
    rows[2]["payload"]["id"] = json!(OTHER);
    fs::write(&path, lines(&rows[1..]).concat()).unwrap();
    backfill(&scratch);
    let text = cli(&scratch, &["transcript", ROOT_ID, "--stdout"]);
    assert!(text.contains("ROOT_PROMPT"), "{text}");
    assert!(cli(&scratch, ACTIVITY).contains("ROOT_PROMPT"));
    let observed: Value =
        serde_json::from_str(&cli(&scratch, &["inspect", SHORT, "--turns"])).unwrap();
    assert_eq!(observed["thread_id"], ROOT_ID);
}

#[test]
fn top_level_legacy_import_is_readable_and_can_regain_full_identity() {
    let scratch = Scratch::new();
    let path = source(&scratch, true);
    let mut rows = modern_rows(false);
    rows[0]["payload"].as_object_mut().unwrap().remove("id");
    rows[0]["session_id"] = json!(ROOT_ID);
    fs::write(&path, lines(&rows).concat()).unwrap();
    backfill(&scratch);
    // Simulate an older local database predating imported_thread.
    let conn = Connection::open(scratch.0.join("gaal/index.db")).unwrap();
    conn.execute("DELETE FROM meta WHERE key = 'codex:source:00000011'", [])
        .unwrap();
    let transcript = cli(&scratch, &["transcript", SHORT, "--stdout", "--force"]);
    assert!(transcript.contains("ROOT_PROMPT"));
    assert!(cli(&scratch, ACTIVITY).contains("ROOT_PROMPT"));
    cli(&scratch, &["index", "reindex", SHORT]);
    let observed: Value =
        serde_json::from_str(&cli(&scratch, &["inspect", ROOT_ID, "--turns"])).unwrap();
    assert_eq!(observed["thread_id"], ROOT_ID);
}

#[test]
fn unavailable_source_only_reuses_a_verified_cache_of_the_original_thread() {
    let scratch = Scratch::new();
    let path = source(&scratch, true);
    fs::write(&path, lines(&modern_rows(false)).concat()).unwrap();
    backfill(&scratch);
    let result: Value = serde_json::from_str(&cli(&scratch, &["transcript", SHORT])).unwrap();
    let cache = Path::new(result["path"].as_str().unwrap());
    let stamp = cache.with_extension("md.source.json");
    let original = fs::read_to_string(&stamp).unwrap();
    fs::remove_file(&path).unwrap();
    let args = ["transcript", ROOT_ID, "--stdout"];
    let prior = cli(&scratch, &args);
    assert!(prior.contains("ROOT_PROMPT"));
    fs::write(&stamp, original.replace(ROOT_ID, OTHER)).unwrap();
    rejected(&scratch, &args);
    fs::write(&stamp, original).unwrap();
    fs::write(cache, prior.replace("ROOT_PROMPT", "OTHER_PROMPT")).unwrap();
    rejected(&scratch, &args);
}

#[test]
fn activity_matches_dispatches_by_complete_native_identity_when_available() {
    let scratch = Scratch::new();
    let path = source(&scratch, true);
    fs::write(&path, lines(&modern_rows(false)).concat()).unwrap();
    backfill(&scratch);
    let compact = ROOT_ID.replace('-', "");
    for (dispatch, session) in [
        ("expected", ROOT_ID),
        ("collision", OTHER),
        ("legacy", SHORT),
        ("compact", compact.as_str()),
    ] {
        let directory = scratch.0.join("home/.agent-mux/dispatches").join(dispatch);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("meta.json"),
            json!({"engine":"codex", "session_id":session, "dispatch_id":dispatch}).to_string(),
        )
        .unwrap();
    }
    let report: Value =
        serde_json::from_str(&cli(&scratch, &ACTIVITY[..ACTIVITY.len() - 1])).unwrap();
    let mut dispatches = report["sessions_rendered"][0]["dispatch_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();
    dispatches.sort_unstable();
    assert_eq!(dispatches, ["compact", "expected", "legacy"]);
}
