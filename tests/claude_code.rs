//! Reduced transcripts emitted by Claude Code against a scripted loopback API.
//! Provenance and boundaries are in docs/experimental-claude.md.
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use gaal::model::fact::FactType;
use gaal::parser::{parse_session, Engine};
use gaal::render::session_md::render_session_markdown;
use serde_json::Value;

fn fixture(short: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude-2.1.349")
        .join(format!("{short}-0000-4000-8000-000000000001.jsonl"))
}

#[test]
fn claude_headless_and_resumed_turns_keep_tool_attribution() {
    let path = fixture("ca11ab1e");
    let parsed = parse_session(&path).unwrap();
    assert_eq!(parsed.meta.engine, Engine::Claude);
    assert_eq!(parsed.meta.cwd.as_deref(), Some("/project"));
    assert_eq!(parsed.meta.version.as_deref(), Some("2.1.349"));
    assert_eq!(parsed.meta.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(parsed.total_tools, 4);
    assert_eq!(parsed.total_turns, 2);
    assert_eq!(
        (parsed.total_input_tokens, parsed.total_output_tokens),
        (72, 42)
    );

    let mut prompts = Vec::new();
    let mut action_count = 0;
    for fact in &parsed.facts {
        match fact.fact_type {
            FactType::UserPrompt => prompts.push(fact.detail.as_deref().unwrap()),
            FactType::FileRead | FactType::FileWrite | FactType::Command => {
                assert_eq!(fact.turn_number, Some(1));
                action_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(
        prompts,
        ["Run the local fixture.", "Resume the local fixture."]
    );
    assert_eq!(action_count, 4);
    let md = render_session_markdown(&path).unwrap();
    assert!(md.contains("turns: 2\n"), "{md}");
    for needle in ["printf fixture-sentinel", "FIXTURE_DONE", "FIXTURE_RESUMED"] {
        assert!(md.contains(needle), "{md}");
    }
}

#[test]
fn claude_explicit_api_error_is_visible_without_a_fake_tool_or_model() {
    let path = fixture("ca11ab31");
    let parsed = parse_session(&path).unwrap();
    assert_eq!(parsed.meta.model, None);
    assert_eq!(parsed.total_tools, 0);
    let errors: Vec<_> = parsed
        .facts
        .iter()
        .filter(|f| matches!(f.fact_type, FactType::Error))
        .collect();
    assert_eq!(errors.len(), 1);
    let error = errors[0];
    assert_eq!(error.turn_number, Some(1));
    assert_eq!(error.detail.as_deref(), Some("Claude API error (HTTP 400)"));
    assert_eq!(error.success, Some(false));
    assert_eq!(error.exit_code, None);
    let markdown = render_session_markdown(&path).unwrap();
    assert_eq!(markdown.matches("fixture_rejection").count(), 1);
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn claude_index_replays_command_and_provider_error_once() {
    let tmp = Scratch(std::env::temp_dir().join(format!("gaal-claude-{}", rand::random::<u64>())));
    let project = tmp.0.join(".claude/projects/-project");
    fs::create_dir_all(&project).unwrap();
    for short in ["ca11ab1e", "ca11ab31"] {
        let path = fixture(short);
        fs::copy(&path, project.join(path.file_name().unwrap())).unwrap();
    }
    let legacy = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude-2.1.199/ca11ab19-0000-4000-8000-000000000001.jsonl");
    fs::copy(&legacy, project.join(legacy.file_name().unwrap())).unwrap();
    fs::write(
        project.join("ca11ab00-0000-4000-8000-000000000001.jsonl"),
        r#"{"type":"file-history-snapshot","sessionId":"ca11ab00-0000-4000-8000-000000000001"}"#,
    )
    .unwrap();
    let cli = |args: &[&str]| -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", &tmp.0)
            .env("GAAL_HOME", tmp.0.join("gaal"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    for _ in 0..2 {
        let indexed = cli(&["index", "backfill", "--engine", "claude", "--force"]);
        assert_eq!(indexed["indexed"], 3);
        assert_eq!(indexed["skipped"], 1);
        assert_eq!(indexed["errors"], 0);
        assert_eq!(cli(&["who", "ran", "printf"])["total"], 1);
        assert_eq!(cli(&["who", "wrote", "note.txt"])["total"], 1);
        let failed = cli(&["inspect", "ca11ab31"]);
        assert_eq!(failed["error_count"], 1);
        assert_ne!(failed["model"], "<synthetic>");
        let legacy_error = cli(&["inspect", "ca11ab19"]);
        assert_eq!(legacy_error["turns"], 0);
        assert_eq!(legacy_error["error_count"], 1);
    }
}

#[test]
fn explicit_claude_profile_never_falls_back_to_default_projects() {
    let tmp =
        Scratch(std::env::temp_dir().join(format!("gaal-claude-roots-{}", rand::random::<u64>())));
    let alt = tmp.0.join("alternate profile");
    for (profile, short) in [
        (tmp.0.join(".claude"), "ca11ab31"),
        (alt.clone(), "ca11ab1e"),
    ] {
        let project = profile.join("projects/named-project");
        fs::create_dir_all(&project).unwrap();
        let src = fixture(short);
        fs::copy(&src, project.join(src.file_name().unwrap())).unwrap();
    }
    for (i, dir) in [alt, tmp.0.join("empty"), PathBuf::new()]
        .into_iter()
        .enumerate()
    {
        let out = Command::new(env!("CARGO_BIN_EXE_gaal"))
            .env("HOME", &tmp.0)
            .env("CLAUDE_CONFIG_DIR", dir)
            .env("GAAL_HOME", tmp.0.join(format!("gaal-{i}")))
            .args(["index", "backfill", "--engine", "claude", "--force"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(summary["indexed"], if i == 0 { 1 } else { 0 });
        let db = rusqlite::Connection::open(tmp.0.join(format!("gaal-{i}/index.db"))).unwrap();
        let default_count: i64 = db
            .query_row(
                "SELECT count(*) FROM sessions WHERE id='ca11ab31'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(default_count, 0);
    }
}
