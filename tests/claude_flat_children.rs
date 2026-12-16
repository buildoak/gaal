//! Synthetic Claude layouts, isolated from installed profiles.
use std::fs;
use std::path::{Path, PathBuf};

use gaal::subagent::{collect_all_subagent_files, collect_subagent_files, get_subagent_summaries};
use serde_json::{json, Value};

const FIRST: &str = "12345678-aaaa-4aaa-8000-111111111111";
const SECOND: &str = "12345678-bbbb-4bbb-8000-222222222222";

struct Projects(PathBuf);

impl Projects {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("gaal-claude-flat-{}", rand::random::<u64>()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Projects {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn parent(project: &Path, uuid: &str, agents: &[&str]) -> PathBuf {
    fs::create_dir_all(project).unwrap();
    let path = project.join(format!("{uuid}.jsonl"));
    let rows = agents
        .iter()
        .map(|id| {
            json!({
                "type":"user", "sessionId":uuid, "toolUseResult":{"agentId":id}
            })
            .to_string()
        })
        .collect::<Vec<_>>();
    fs::write(&path, rows.join("\n")).unwrap();
    path
}

fn flat(project: &Path, id: &str, header: Value) -> PathBuf {
    let path = project.join(format!("agent-{id}.jsonl"));
    fs::write(&path, header.to_string()).unwrap();
    path
}

fn header(uuid: &str, id: &str) -> Value {
    json!({"type":"user","sessionId":uuid,"agentId":id,"isSidechain":true})
}

fn matches(parent: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut paths = get_subagent_summaries(parent, dir)
        .unwrap()
        .into_iter()
        .filter_map(|s| s.jsonl_path)
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

#[test]
fn claude_flat_children_require_native_evidence_and_the_same_project_parent() {
    let root = Projects::new();
    let project = root.0.join("a");
    let path = parent(&project, FIRST, &["agent-work123", "absent", "wrong"]);
    let dir = project.join(FIRST);
    let late = project.join("agent-work123.jsonl");
    let records = [
        json!({"type":"queue-operation"}),
        json!({"type":"user","sessionId":FIRST}),
        json!({"type":"assistant","agentId":"work123","isSidechain":true}),
    ];
    fs::write(&late, records.map(|r| r.to_string()).join("\n")).unwrap();
    // A valid UUID in another project must not grant parentage here.
    parent(&root.0.join("b"), SECOND, &["absent"]);
    flat(&project, "absent", header(SECOND, "absent"));
    flat(&project, "wrong", header(FIRST, "mismatch"));
    flat(&project, "traverse", header("../b/outside", "traverse"));
    flat(&project, "bad.name", header(FIRST, "bad.name"));
    flat(
        &project,
        "false",
        json!({"agentId":"false","sessionId":FIRST,"isSidechain":false}),
    );
    for key in ["agentId", "sessionId", "isSidechain"] {
        let mut record = header(FIRST, key);
        record.as_object_mut().unwrap().remove(key);
        flat(&project, key, record);
    }
    // A second project can contain exactly the same agent and parent IDs.
    let other = root.0.join("b");
    let other_parent = parent(&other, FIRST, &["work123"]);
    let other_child = flat(&other, "work123", header(FIRST, "work123"));
    assert_eq!(matches(&path, &dir), vec![late.clone()]);
    assert_eq!(matches(&path, &project), vec![late.clone()]);
    assert_eq!(
        matches(&other_parent, &other.join(FIRST)),
        vec![other_child]
    );
    let files = collect_subagent_files(&dir);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, late);
    assert_eq!(files[0].parent_session_dir, dir);
    let all = collect_all_subagent_files(&root.0);
    assert_eq!(all.len(), 2);
    assert!(all
        .iter()
        .all(|f| f.agent_id == "work123" && f.parent_session_dir.file_name().unwrap() == FIRST));
}

#[test]
fn claude_nested_priority_is_scoped_to_the_full_parent_and_agent() {
    let root = Projects::new();
    let project = root.0.join("project");
    let first = parent(&project, FIRST, &["same"]);
    let second = parent(&project, SECOND, &["same"]);
    let dir = project.join(FIRST).join("subagents");
    fs::create_dir_all(&dir).unwrap();
    let nested = flat(&dir, "same", header(FIRST, "same"));
    let witness = flat(&project, "same", header(FIRST, "same"));
    assert_eq!(matches(&first, &project.join(FIRST)), vec![nested.clone()]);
    assert!(matches(&second, &project.join(SECOND)).is_empty());
    let files = collect_all_subagent_files(&root.0);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, nested);
    fs::write(&witness, header(SECOND, "same").to_string()).unwrap();
    assert_eq!(matches(&first, &project.join(FIRST)), vec![nested]);
    assert_eq!(matches(&second, &project.join(SECOND)), vec![witness]);
    assert_eq!(collect_all_subagent_files(&root.0).len(), 2);
}

#[test]
fn claude_exact_name_beats_prefix_and_ambiguous_prefixes_do_not_bind() {
    let root = Projects::new();
    let project = root.0.join("project");
    let path = parent(&project, FIRST, &["agent-abc"]);
    let dir = project.join(FIRST);
    fs::create_dir_all(dir.join("subagents")).unwrap();
    let a = flat(&dir.join("subagents"), "abc001", header(FIRST, "abc001"));
    assert_eq!(matches(&path, &dir), vec![a.clone()]);
    flat(&project, "abc002", header(FIRST, "abc002"));
    assert!(matches(&path, &dir).is_empty());
    let exact = flat(&project, "abc", header(FIRST, "abc"));
    assert_eq!(matches(&path, &dir), vec![exact]);
    let path = parent(&project, FIRST, &["abc001"]);
    assert_eq!(matches(&path, &dir), vec![a]);
    // A single short file is also ambiguous when two parent IDs could own it.
    flat(&project, "short", header(FIRST, "short"));
    let path = parent(&project, FIRST, &["short1", "short2"]);
    assert!(matches(&path, &dir).is_empty());
}

#[test]
fn claude_flat_index_and_orphan_recovery_keep_distinct_children_without_reimporting() {
    let home = Projects::new();
    let profile = home.0.join("profile");
    let project = profile.join("projects/project");
    let parent_path = parent(&project, FIRST, &["agent-linked"]);
    let metadata = fs::read_to_string(&parent_path).unwrap();
    let prompt = json!({"type":"user","sessionId":FIRST,"message":{"content":"parent prompt"}});
    fs::write(&parent_path, format!("{prompt}\n{metadata}\n")).unwrap();
    for id in ["linked", "orphan"] {
        let mut row = header(FIRST, id);
        row["message"] = json!({"content": format!("{id} prompt")});
        flat(&project, id, row);
    }
    let invoke = |args: &[&str]| -> Value {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", &home.0)
            .env("CLAUDE_CONFIG_DIR", &profile)
            .env("GAAL_HOME", home.0.join("gaal"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let backfill = ["index", "backfill", "--engine", "claude", "--force"];
    let preview = ["index", "recover-orphans", "--dry-run"];
    assert_eq!(invoke(&backfill)["indexed"], 1);
    assert_eq!(invoke(&preview)["orphan_files"], 1);
    let recovered = invoke(&["index", "recover-orphans"]);
    assert_eq!(recovered["subagents_indexed"], 1);
    assert_eq!(recovered["ghosts_created"], 0);
    assert_eq!(recovered["errors"], 0);
    assert_eq!(invoke(&backfill)["errors"], 0);
    assert_eq!(invoke(&preview)["orphan_files"], 0);
    let db = rusqlite::Connection::open(home.0.join("gaal/index.db")).unwrap();
    let children: String = db
        .query_row(
            "SELECT group_concat(detail,',' ORDER BY detail) FROM sessions s
         JOIN facts f ON f.session_id=s.id WHERE s.parent_id='12345678'
         AND s.session_type='subagent' AND f.fact_type='user_prompt'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(children, "linked prompt,orphan prompt");
}

#[cfg(unix)]
#[test]
fn claude_ignores_linked_files_and_linked_subagent_directories() {
    use std::os::unix::fs::symlink;
    let root = Projects::new();
    let project = root.0.join("project");
    let path = parent(&project, FIRST, &["foreign"]);
    let other = root.0.join("other");
    fs::create_dir_all(&other).unwrap();
    let file = flat(&other, "foreign", header(FIRST, "foreign"));
    symlink(&file, project.join("agent-foreign.jsonl")).unwrap();
    let dir = project.join(FIRST);
    fs::create_dir_all(&dir).unwrap();
    symlink(&other, dir.join("subagents")).unwrap();
    assert!(matches(&path, &dir).is_empty());
    assert!(collect_all_subagent_files(&root.0).is_empty());
    fs::remove_file(dir.join("subagents")).unwrap();
    fs::create_dir(dir.join("subagents")).unwrap();
    symlink(&file, dir.join("subagents/agent-foreign.jsonl")).unwrap();
    assert!(matches(&path, &dir).is_empty());
    assert!(collect_all_subagent_files(&root.0).is_empty());
}

#[test]
fn a_saved_handoff_sharing_a_source_does_not_hide_the_linked_child() {
    let home = Projects::new();
    let profile = home.0.join("profile");
    let project = profile.join("projects/project");
    let path = parent(&project, FIRST, &["agent-linked"]);
    let metadata = fs::read_to_string(&path).unwrap();
    let prompt = json!({"type":"user","sessionId":FIRST,"message":{"content":"parent prompt"}});
    fs::write(&path, format!("{prompt}\n{metadata}\n")).unwrap();
    let write = |word: &str| {
        let mut row = header(FIRST, "linked");
        row["message"] = json!({"content":word});
        flat(&project, "linked", row);
    };
    let backfill = || {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", &home.0)
            .env("CLAUDE_CONFIG_DIR", &profile)
            .env("GAAL_HOME", home.0.join("gaal"))
            .args(["index", "backfill", "--engine", "claude", "--force"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("id collision"));
    };
    write("initial");
    backfill();
    let db = rusqlite::Connection::open(home.0.join("gaal/index.db")).unwrap();
    db.execute(
        "INSERT INTO sessions(id, engine, started_at, jsonl_path)
         SELECT 'aabbccdd', engine, started_at, jsonl_path
         FROM sessions WHERE session_type = 'subagent'",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO handoffs(session_id,headline) VALUES ('aabbccdd','historic')",
        [],
    )
    .unwrap();
    write("updated");
    backfill();
    let facts: String = db
        .query_row(
            "SELECT f.detail FROM facts f JOIN sessions s ON s.id = f.session_id
         WHERE s.session_type = 'subagent' AND fact_type = 'user_prompt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(facts, "updated");
    let preserved: String = db
        .query_row(
            "SELECT headline FROM handoffs JOIN sessions ON sessions.id = handoffs.session_id
         WHERE sessions.id = 'aabbccdd' AND parent_id IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(preserved, "historic");
}

#[test]
fn a_flat_child_that_owns_the_old_parent_key_survives_the_parents_first_real_turn() {
    let home = Projects::new();
    let root = home.0.canonicalize().unwrap();
    let profile = root.join("profile");
    let project = profile.join("projects/project");
    let path = parent(&project, FIRST, &[]);
    let event = json!({"type":"queue-operation","operation":"enqueue","sessionId":FIRST});
    fs::write(&path, format!("{event}\n")).unwrap();
    for name in ["aaaa001", "bbbb002", "cccc003"] {
        let mut row = header(FIRST, name);
        row["message"] = json!({"role":"user","content":format!("child {name}")});
        flat(&project, name, row);
    }
    let invoke = |args: &[&str]| -> Value {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", &root)
            .env("CLAUDE_CONFIG_DIR", &profile)
            .env("GAAL_HOME", root.join("gaal"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let fill = ["index", "backfill", "--engine", "claude", "--force"];
    invoke(&fill);
    let db = rusqlite::Connection::open(root.join("gaal/index.db")).unwrap();
    let old = project
        .join("agent-aaaa001.jsonl")
        .to_string_lossy()
        .to_string();
    db.execute(
        "INSERT INTO sessions(id, engine, started_at, jsonl_path, total_turns)
         VALUES ('12345678', 'claude', '2026-12-01T09:00:00Z', ?1, 1)",
        [&old],
    )
    .unwrap();
    db.execute(
        "INSERT INTO session_tags(session_id,tag) VALUES ('12345678','pinned')",
        [],
    )
    .unwrap();
    let report = invoke(&["index", "recover-orphans"]);
    assert_eq!(report["errors"], 0);
    assert_eq!(report["subagents_indexed"], 3);
    let verify =
        || {
            let state: (String, String, i64) = db.query_row(
            "SELECT c.jsonl_path, p.id, (SELECT count(*) FROM sessions WHERE parent_id = p.id)
             FROM sessions c JOIN sessions p ON p.id = c.parent_id
             JOIN session_tags t ON t.session_id = c.id
             WHERE c.id = '12345678' AND t.tag = 'pinned'
             AND c.session_type = 'subagent' AND p.session_type = 'coordinator'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
            assert_eq!(state.0, old);
            assert_ne!(state.1, "12345678");
            assert_eq!(state.2, 3);
            assert_eq!(
                invoke(&["index", "recover-orphans", "--dry-run"])["orphan_files"],
                0
            );
            state.1
        };
    let id = verify();
    invoke(&fill);
    assert_eq!(verify(), id);
    let msg = json!({"type":"user","sessionId":FIRST,"message":{"role":"user","content":"first real parent prompt"}});
    fs::write(&path, format!("{event}\n{msg}\n")).unwrap();
    assert_eq!(invoke(&fill)["errors"], 0);
    assert_eq!(verify(), id);
    let detail: String = db
        .query_row(
            "SELECT detail FROM facts WHERE session_id=?1 AND fact_type='user_prompt'",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(detail, "first real parent prompt");
}
