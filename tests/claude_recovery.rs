//! Recovery must never replace a sibling's evidence or claim an unrelated parent.
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command};

struct Home(PathBuf);
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Home {
    fn new() -> Self {
        let p =
            std::env::temp_dir().join(format!("gaal-claude-recovery-{}", rand::random::<u64>()));
        fs::create_dir(&p).unwrap();
        Self(p.canonicalize().unwrap())
    }
    fn child(&self, parent: &str, agent: &str) {
        let d = self
            .0
            .join(".claude/projects/sample")
            .join(parent)
            .join("subagents");
        fs::create_dir_all(&d).unwrap();
        let msg = json!({
            "type": "user", "isSidechain": true, "agentId": agent, "sessionId": parent,
            "cwd": "/sample", "timestamp": "2026-12-16T10:00:04.000Z",
            "message": {"role": "user", "content": format!("Hello {parent} {agent}")}
        });
        fs::write(d.join(format!("agent-{agent}.jsonl")), format!("{msg}\n")).unwrap();
    }
    fn recover(&self, dry: bool) -> Value {
        let mut p = Command::new(env!("CARGO_BIN_EXE_gaal"));
        p.env("HOME", &self.0)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("GAAL_HOME", self.0.join("gaal"))
            .args(["index", "recover-orphans"]);
        if dry {
            p.arg("--dry-run");
        }
        let out = p.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn db(&self) -> Connection {
        Connection::open(self.0.join("gaal/index.db")).unwrap()
    }
}
const ONE: &str = "a1111111-0000-4000-8000-000000000001";
const TWO: &str = "b2222222-0000-4000-8000-000000000002";
const THREE: &str = "c3333333-0000-4000-8000-000000000003";

#[test]
fn preview_does_not_create_an_index() {
    let h = Home::new();
    h.child(ONE, "deadbeef");
    assert_eq!(h.recover(true)["orphan_files"], 1);
    assert!(!h.0.join("gaal/index.db").exists());
}

#[test]
fn shared_prefixes_survive_recovery_and_repeated_scans() {
    let h = Home::new();
    for parent in [ONE, TWO, THREE] {
        for child in [
            "aprompt_suggestion-012345",
            "aprompt_suggestion-789abc",
            "abc1234",
        ] {
            h.child(parent, child);
        }
    }
    let r = h.recover(false);
    assert_eq!(r["errors"], 0);
    assert_eq!(r["subagents_indexed"], 9);
    let db = h.db();
    let rows: Vec<(String, String, String, String)> = db
        .prepare(
            "SELECT s.id, s.parent_id, s.jsonl_path, f.detail
             FROM sessions s JOIN facts f ON s.id = f.session_id
             WHERE f.fact_type = 'user_prompt' ORDER BY s.id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 9);
    let mut artifacts = std::collections::HashSet::new();
    for (id, parent, path, prompt) in rows {
        assert!(artifacts.insert(id.chars().take(8).collect::<String>()));
        assert!(path.contains(&parent));
        assert!(prompt.contains(&parent));
        assert!(path.contains(&format!(
            "agent-{}.jsonl",
            prompt.split_whitespace().last().unwrap()
        )));
    }
    drop(db);
    assert_eq!(h.recover(true)["orphan_files"], 0);
    assert_eq!(h.recover(false)["subagents_indexed"], 0);
}
#[test]
fn foreign_parent_cannot_claim_claude_children() {
    let h = Home::new();
    h.child(ONE, "abc1234");
    let _ = h.recover(false);
    let db = h.db();
    db.execute(
        "UPDATE sessions SET engine = 'codex', jsonl_path = 'other.jsonl',
         session_type = 'standalone' WHERE id = 'a1111111'",
        [],
    )
    .unwrap();
    drop(db);
    h.child(ONE, "def5678");
    let result = h.recover(false);
    assert_eq!(result["errors"], 1);
    let db = h.db();
    let actual: (String, i64) = db
        .query_row(
            "SELECT session_type, (SELECT count(*) FROM sessions WHERE parent_id = 'a1111111')
         FROM sessions WHERE id = 'a1111111'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(actual, ("standalone".to_owned(), 1));
}

#[test]
fn detached_legacy_ids_keep_their_own_transcript_files() {
    let h = Home::new();
    h.child(ONE, "acompact-001abc");
    h.child(ONE, "acompact-002abc");
    assert_eq!(h.recover(false)["subagents_indexed"], 2);
    let db = h.db();
    // Simulate two rows created by the older 12-character collision resolver.
    db.execute("DELETE FROM facts", []).unwrap();
    for n in ["001", "002"] {
        let id = format!("acompact-{n}");
        let path = format!("%agent-{id}abc.jsonl");
        assert_eq!(
            db.execute(
                "UPDATE sessions SET id=?1,parent_id=NULL WHERE jsonl_path LIKE ?2",
                [&id, &path]
            )
            .unwrap(),
            1
        );
    }
    drop(db);
    let report = h.recover(false);
    assert_eq!(report["subagents_indexed"], 2);
    assert_eq!(report["errors"], 0);
    for (n, other) in [("001", "002"), ("002", "001"), ("001", "002")] {
        let id = format!("acompact-{n}");
        let output = Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", &h.0)
            .env("GAAL_HOME", h.0.join("gaal"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .args(["transcript", &id, "--stdout"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains(&format!("session_id: {id}\n")),
            "{}",
            text.lines().take(2).collect::<Vec<_>>().join(" ")
        );
        assert!(text.contains(&format!("{id}abc")));
        assert!(!text.contains(&format!("acompact-{other}abc")));
    }
}

#[test]
fn imported_parent_stub_needs_matching_metadata_and_unambiguous_source() {
    let h = Home::new();
    for p in [ONE, TWO, THREE] {
        h.child(p, "01234ab");
    }
    assert_eq!(h.recover(false)["errors"], 0);
    let db = h.db();
    db.execute(
        "UPDATE sessions SET jsonl_path='eywa://'||id WHERE session_type='coordinator'",
        [],
    )
    .unwrap();
    db.execute("INSERT INTO handoffs(session_id,headline) VALUES ('a1111111','preserve'),('c3333333','wrong key')",[]).unwrap();
    db.execute(
        "UPDATE sessions SET jsonl_path='eywa://ffffffff' WHERE id='c3333333'",
        [],
    )
    .unwrap();
    drop(db);
    for p in [ONE, TWO, THREE] {
        h.child(p, "01234ac");
    }
    let r = h.recover(false);
    assert_eq!(r["subagents_indexed"], 1);
    assert_eq!(r["errors"], 2);
    // Another full parent with the same short prefix cannot inherit a linked sibling.
    h.child("a1111111-9999-4000-8000-000000000002", "01234ad");
    let r = h.recover(false);
    assert_eq!(r["subagents_indexed"], 0);
    assert_eq!(r["errors"], 3);
    let db = h.db();
    let preserved: (String, String, i64) = db.query_row(
        "SELECT h.headline, s.jsonl_path, (SELECT count(*) FROM sessions WHERE parent_id = s.id)
         FROM handoffs h JOIN sessions s ON s.id = h.session_id WHERE s.id = 'a1111111'",
        [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).unwrap();
    assert_eq!(
        preserved,
        ("preserve".to_owned(), "eywa://a1111111".to_owned(), 2)
    );
}
