//! All files and databases here are isolated, synthetic test data.
use super::*;
use gaal::discovery::codex::{resolve_rollout_path, rollout_uuid};
use gaal::parser::{detect_engine, parse_session, parse_session_incremental, Engine};
use std::time::UNIX_EPOCH;

fn rollout(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("rollout-2026-09-19T12-00-00-{id}.jsonl"))
}

fn compressed(bytes: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(bytes, 1).unwrap()
}

#[test]
fn multiframe_zstd_matches_plain_and_uses_physical_cursor() {
    let scratch = Scratch::new();
    let plain = rollout(&scratch.0, ROOT_ID);
    let archive = plain.with_extension("jsonl.zst");
    let data = lines(&modern_rows(false)).concat();
    fs::write(&plain, &data).unwrap();
    let expected = parse_session(&plain).unwrap();
    fs::remove_file(&plain).unwrap();

    // Two frames whose boundary cuts through a JSON record.
    let (prefix, rest) = data.as_bytes().split_at(37);
    let bytes = [compressed(prefix), compressed(rest)].concat();
    fs::write(&archive, &bytes).unwrap();
    assert_eq!(detect_engine(&archive).unwrap(), Engine::Codex);
    let actual = parse_session(&archive).unwrap();
    assert_eq!(json!(actual), json!(expected));
    let (indexed, cursor) = parse_session_incremental(&archive, 0).unwrap();
    assert_eq!(json!(indexed), json!(expected));
    assert_eq!(cursor, bytes.len() as u64);
    assert!(parse_session_incremental(&archive, cursor).is_err());
    assert!(codex::parse_events_from_offset(&archive, 37).is_err());
    assert!(!plain.exists(), "archived sources must stay compressed");
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

#[test]
fn truncated_archive_is_an_error_even_after_a_valid_prefix() {
    let scratch = Scratch::new();
    let archive = rollout(&scratch.0, ROOT_ID).with_extension("jsonl.zst");
    let records = lines(&modern_rows(false));
    let mut bytes = compressed(records[0].as_bytes());
    bytes.extend(compressed(records[1..].concat().as_bytes()));
    bytes.pop();
    fs::write(&archive, bytes).unwrap();
    assert!(parse_session(&archive).is_err());
    assert!(parse_session_incremental(&archive, 0).is_err());
}

#[test]
fn oversized_utf8_header_uses_rollout_identity_and_still_parses_in_full() {
    let scratch = Scratch::new();
    let archive = rollout(&scratch.0, ROOT_ID).with_extension("jsonl.zst");
    let mut rows = modern_rows(false);
    rows[0]["payload"]["instructions"] = json!("📑".repeat(300_000));
    let data = lines(&rows).concat();
    fs::write(&archive, compressed(data.as_bytes())).unwrap();
    assert_eq!(detect_engine(&archive).unwrap(), Engine::Codex);
    let parsed = parse_session(&archive).unwrap();
    assert_eq!(parsed.meta.id, ROOT_ID);
    assert_eq!(parsed.total_turns, 1);
}

#[test]
fn incremental_cursor_waits_for_a_whole_final_record() {
    let scratch = Scratch::new();
    let path = rollout(&scratch.0, ROOT_ID);
    let rows = [
        modern_rows(false)[0].clone(),
        message("user", &"a".repeat(20_000)),
    ];
    let records = lines(&rows);
    let complete = records.concat();
    let input = complete.trim_end();
    fs::write(&path, &input[..input.len() - 3]).unwrap();
    let (prefix, cursor) = parse_session_incremental(&path, 0).unwrap();
    assert_eq!(cursor, records[0].len() as u64);
    assert!(prefix.facts.is_empty());
    // A valid final record without a newline must also work for copied traces.
    fs::write(&path, input).unwrap();
    let (tail, end) = parse_session_incremental(&path, cursor).unwrap();
    assert_eq!(tail.total_turns, 1);
    assert_eq!(end, input.len() as u64);
    let (again, second_end) = parse_session_incremental(&path, end).unwrap();
    assert!(again.facts.is_empty());
    assert_eq!(second_end, end);
    fs::write(&path, &records[0]).unwrap();
    assert!(parse_session_incremental(&path, end).is_err());
}

#[test]
fn moved_rollout_resolution_is_exact_and_profile_local() {
    let scratch = Scratch::new();
    let active = scratch.0.join("profile/sessions/2026/09/19");
    let archive = scratch.0.join("profile/archived_sessions");
    let other = scratch.0.join("other/archived_sessions");
    for dir in [&active, &archive, &other] {
        fs::create_dir_all(dir).unwrap();
    }
    let plain = rollout(&active, ROOT_ID);
    let packed = plain.with_extension("jsonl.zst");
    let archived = rollout(&archive, ROOT_ID).with_extension("jsonl.zst");
    assert_eq!(rollout_uuid(&plain), Some(ROOT_ID));
    assert_eq!(rollout_uuid(&archived), Some(ROOT_ID));
    assert_eq!(rollout_uuid(&rollout(&archive, "00000011")), None);
    fs::write(rollout(&other, ROOT_ID), b"").unwrap();
    fs::write(
        rollout(&archive, "019f0001-0000-7000-8000-000000000011"),
        b"",
    )
    .unwrap();
    assert_eq!(resolve_rollout_path(&plain), None);
    fs::write(&packed, compressed(b"")).unwrap();
    assert_eq!(resolve_rollout_path(&plain).as_ref(), Some(&packed));
    fs::rename(&packed, &archived).unwrap();
    assert_eq!(resolve_rollout_path(&plain).as_ref(), Some(&archived));
    assert_eq!(resolve_rollout_path(&packed).as_ref(), Some(&archived));
    fs::remove_file(&archived).unwrap();
    fs::write(&plain, b"").unwrap();
    assert_eq!(resolve_rollout_path(&archived).as_ref(), Some(&plain));
}

#[test]
fn isolated_profile_indexes_archives_once_and_prefers_live_plain_sources() {
    let scratch = Scratch::new();
    let profile = scratch.0.join("custom profile");
    let active = profile.join("sessions/2026/09/19");
    let archive = profile.join("archived_sessions");
    let default = scratch.0.join("home/.codex/sessions/2026/09/19");
    for dir in [&active, &archive, &default] {
        fs::create_dir_all(dir).unwrap();
    }
    let decoy_id = "019f0000-0000-7000-8000-000000000013";
    let mut decoy = modern_rows(false);
    decoy[0]["payload"]["id"] = json!(decoy_id);
    write_rollout(&default, decoy_id, &decoy);

    let root = modern_rows(false);
    write_rollout(&active, ROOT_ID, &root);
    let mirror = lines(&root[..1]).concat();
    fs::write(
        rollout(&active, ROOT_ID).with_extension("jsonl.zst"),
        compressed(mirror.as_bytes()),
    )
    .unwrap();
    write_rollout(&archive, ROOT_ID, &root[..1]);
    let mut child = modern_rows(true);
    child[0]["payload"]
        .as_object_mut()
        .unwrap()
        .remove("forked_from_id");
    child[0]["payload"]["parent_thread_id"] = json!(ROOT_ID);
    child[0]["payload"]["subagent_history_start_ordinal"] = json!(2);
    child.insert(1, root[0].clone());
    let child_archive = rollout(&archive, CHILD_ID).with_extension("jsonl.zst");
    let bytes = compressed(lines(&child).concat().as_bytes());
    fs::write(&child_archive, &bytes).unwrap();
    let run = |args: &[&str]| cli_with_codex_home(&scratch, Some(&profile), args);
    let summary: Value =
        serde_json::from_str(&run(&["index", "backfill", "--engine", "codex"])).unwrap();
    assert_eq!(summary["indexed"], 2, "{summary}");
    assert_eq!(summary["errors"], 0, "{summary}");
    let rows: Value = serde_json::from_str(&run(&["ls", "--all"])).unwrap();
    assert_eq!(rows["sessions"].as_array().unwrap().len(), 2, "{rows}");
    for (key, expected, task) in [
        ("00000011", rollout(&active, ROOT_ID), "ROOT_PROMPT"),
        ("00000012", child_archive.clone(), "CHILD_TASK"),
    ] {
        let resolved: Value = serde_json::from_str(&run(&["resolve", key])).unwrap();
        assert_eq!(resolved["jsonl_path"], json!(expected));
        let transcript = run(&["transcript", key, "--stdout", "--force"]);
        assert!(transcript.contains(task), "{transcript}");
        assert!(!transcript.contains("SECRET"));
    }
    let conn = rusqlite::Connection::open_with_flags(
        scratch.0.join("gaal/index.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (parent, cursor): (String, u64) = conn
        .query_row(
            "SELECT parent_id, last_indexed_offset FROM sessions WHERE id = '00000012'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(parent, "00000011");
    assert_eq!(cursor, bytes.len() as u64);
    assert_eq!(fs::read(child_archive).unwrap(), bytes);
    assert!(!rollout(&archive, CHILD_ID).exists());
}

#[test]
fn read_commands_follow_an_archive_move_without_rewriting_the_index() {
    let scratch = Scratch::new();
    let home = scratch.0.join("home/.codex");
    let active = home.join("sessions/2026/09/19");
    let archive = home.join("archived_sessions");
    fs::create_dir_all(&active).unwrap();
    fs::create_dir_all(&archive).unwrap();
    let plain = rollout(&active, ROOT_ID);
    let packed = rollout(&archive, ROOT_ID).with_extension("jsonl.zst");
    let data = lines(&modern_rows(false)).concat();
    fs::write(&plain, &data).unwrap();
    let backfill = ["index", "backfill", "--engine", "codex"];
    let run = |args: &[&str]| cli(&scratch, args);
    let first: Value = serde_json::from_str(&run(&backfill)).unwrap();
    assert_eq!(first["indexed"], 1);
    fs::write(&packed, compressed(data.as_bytes())).unwrap();
    fs::remove_file(&plain).unwrap();
    // Compression utilities can restore an old mtime on the new source.
    fs::File::options()
        .write(true)
        .open(&packed)
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
        .unwrap();
    let key = "00000011";
    let resolved: Value = serde_json::from_str(&run(&["resolve", key])).unwrap();
    let inspected: Value = serde_json::from_str(&run(&["inspect", key, "--source"])).unwrap();
    assert_eq!(resolved["jsonl_path"], json!(packed));
    assert_eq!(inspected["jsonl_path"], json!(packed));
    let transcript = run(&["transcript", key, "--stdout", "--force"]);
    let activity = run(&[
        "activity",
        "--engine",
        "codex",
        "--since",
        "2026-09-19T12:00:00Z",
        "--before",
        "2026-09-19T12:01:00Z",
        "--stdout",
        "--force",
    ]);
    for output in [transcript, activity] {
        assert!(output.contains("ROOT_PROMPT"), "{output}");
        assert!(output.contains("FINAL_RESULT"), "{output}");
    }
    let stored_path = || {
        let conn = rusqlite::Connection::open_with_flags(
            scratch.0.join("gaal/index.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(
            "SELECT jsonl_path FROM sessions WHERE id=?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(Path::new(&stored_path()), plain);
    let second: Value = serde_json::from_str(&run(&backfill)).unwrap();
    assert_eq!(second["indexed"], 1, "{second}");
    assert_eq!(Path::new(&stored_path()), packed);
    assert!(!plain.exists());
}
