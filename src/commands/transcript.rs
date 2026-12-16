use std::fs;
use std::path::{Path, PathBuf};

use chrono::Local;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::commands::index::CodexSourceStamp;
use crate::commands::inspect::resolve_one;
use crate::config::{gaal_home, load_config};
use crate::db::open_db_readonly;
use crate::db::queries::{codex_thread_id, SessionRow};
use crate::discovery::codex::{read_codex_head, rollout_uuid};
use crate::error::GaalError;
use crate::output::json::print_json;

/// CLI arguments for `gaal transcript`.
#[derive(Debug, Clone)]
pub struct TranscriptArgs {
    /// Session reference. Use `latest` to resolve the newest session.
    pub id: Option<String>,
    /// Re-render even if cached file exists.
    pub force: bool,
    /// Dump markdown to stdout instead of returning file path JSON.
    pub stdout: bool,
    /// Render human-readable output.
    pub human: bool,
}

#[derive(Debug, Serialize)]
struct TranscriptResult {
    path: String,
    size_bytes: u64,
    estimated_tokens: u64,
    warning: String,
}

#[derive(Debug, Clone)]
struct TranscriptPaths {
    gaal_path: PathBuf,
    external_path: Option<PathBuf>,
}

/// Execute the `gaal transcript` command.
pub fn run(args: TranscriptArgs) -> Result<(), GaalError> {
    let Some(raw_id) = args.id else {
        print_transcript_help();
        return Ok(());
    };

    let conn = open_db_readonly()?;
    let session = resolve_one(&conn, &raw_id).map_err(map_session_resolution_error)?;
    let config = load_config();
    let paths = transcript_paths(&conn, &session, config.markdown_output_dir.as_deref())?;
    let md_path = resolve_markdown_path(&conn, &session, &paths, args.force)?;

    if args.stdout {
        let markdown = read_markdown_file(&md_path)?;
        print!("{markdown}");
        return Ok(());
    }

    let size_bytes = file_size_bytes(&md_path)?;
    let estimated_tokens = size_bytes / 4;
    let warning = build_warning(estimated_tokens);
    let result = TranscriptResult {
        path: absolute_display_path(&md_path)?,
        size_bytes,
        estimated_tokens,
        warning,
    };

    if args.human {
        println!("Transcript: {}", result.path);
        println!("Size: {} bytes", result.size_bytes);
        println!("Estimated tokens: {}", result.estimated_tokens);
        println!("{}", result.warning);
        return Ok(());
    }

    print_json(&result).map_err(GaalError::from)
}

fn map_session_resolution_error(err: GaalError) -> GaalError {
    match err {
        GaalError::NotFound(id) => GaalError::NotFound(format!(
            "{id}; hint: run 'gaal ls' to see available sessions"
        )),
        other => other,
    }
}

fn resolve_markdown_path(
    conn: &Connection,
    session: &SessionRow,
    paths: &TranscriptPaths,
    force: bool,
) -> Result<PathBuf, GaalError> {
    let source = Path::new(&session.jsonl_path);
    let codex = session.engine == "codex";
    let before = if codex {
        CodexSourceStamp::read(source).ok()
    } else {
        None
    };
    if before.is_some() {
        crate::source::validate_codex_source(conn, &session.id, source)?;
    }
    if !force {
        if codex {
            // Exports in markdown_output_dir are user-managed, and cannot
            // establish freshness after a thread resumes. Only consult the
            // private Gaal cache for Codex.
            let thread = codex_thread_id(conn, &session.id, source)?;
            if verified_codex_markdown(&paths.gaal_path, before.as_ref(), thread.as_deref()) {
                if before.is_none() {
                    eprintln!("Codex source unavailable. Using the last cached transcript.");
                }
                return Ok(paths.gaal_path.clone());
            }
        } else {
            for cached in std::iter::once(&paths.gaal_path).chain(paths.external_path.iter()) {
                if cached.is_file() && !is_stale_render(cached) {
                    return Ok(cached.to_owned());
                }
            }
        }
    }
    let markdown = render_markdown(session, Some(conn))?;
    if let Some(captured) = &before {
        if CodexSourceStamp::read(source).as_ref().ok() != Some(captured) {
            // An ordinary append may race a render. A different thread at
            // the same path must never receive this session's cache entry.
            crate::source::validate_codex_source(conn, &session.id, source)?;
        }
    }
    write_markdown_file(&paths.gaal_path, &markdown)?;
    if let Some(captured) = before {
        write_source_stamp(&paths.gaal_path, source, captured)?;
    }
    Ok(paths.gaal_path.clone())
}

/// A stable input alone is insufficient if another writer replaced the cache
/// after rendering. Both files must still match the same published generation.
#[derive(Serialize, Deserialize)]
struct TranscriptStamp {
    source: CodexSourceStamp,
    markdown: CodexSourceStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
}

pub(super) fn current_codex_markdown(path: &Path, source: &CodexSourceStamp) -> bool {
    verified_codex_markdown(path, Some(source), None)
}

/// Without a readable source, the cached file still needs to match the
/// published Markdown and the original thread identity in the index.
fn verified_codex_markdown(
    path: &Path,
    source: Option<&CodexSourceStamp>,
    thread: Option<&str>,
) -> bool {
    let recorded = fs::read(path.with_extension("md.source.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<TranscriptStamp>(&bytes).ok());
    recorded.is_some_and(|stamp| {
        source.is_none_or(|current| stamp.source == *current)
            && thread.is_none_or(|id| {
                stamp
                    .thread_id
                    .is_some_and(|uuid| uuid.eq_ignore_ascii_case(id))
            })
            && CodexSourceStamp::read(path).is_ok_and(|current| current == stamp.markdown)
            && !is_stale_render(path)
    })
}

/// Called only for internal Codex Markdown by transcript and index backfill.
/// An explicit --output-dir (or configured export directory) stays Markdown-only.
pub(super) fn write_source_stamp(
    markdown_path: &Path,
    source: &Path,
    captured: CodexSourceStamp,
) -> Result<(), GaalError> {
    let markdown = CodexSourceStamp::read(markdown_path)?;
    let thread_id = rollout_uuid(source)
        .map(str::to_owned)
        .or_else(|| read_codex_head(source).id);
    if CodexSourceStamp::read(source).ok().as_ref() != Some(&captured) {
        eprintln!("Source changed during transcript rendering. Retry for the latest activity.");
        return Ok(());
    }
    let evidence = serde_json::to_string(&TranscriptStamp {
        source: captured,
        markdown,
        thread_id,
    })
    .map_err(anyhow::Error::from)?;
    write_markdown_file(&markdown_path.with_extension("md.source.json"), &evidence)
}

/// Check if a cached transcript was rendered with an older version.
/// Reads the first 20 lines looking for `render_version: N` in frontmatter.
/// Missing version field means pre-versioning cache (always stale).
fn is_stale_render(path: &Path) -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(file) = fs::File::open(path) else {
        return true;
    };
    let reader = BufReader::new(file);
    let mut in_frontmatter = false;
    for (i, line) in reader.lines().enumerate() {
        if i > 20 {
            break;
        }
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed == "---" {
            if !in_frontmatter {
                in_frontmatter = true;
                continue;
            } else {
                // End of frontmatter — no render_version found.
                return true;
            }
        }
        if in_frontmatter {
            if let Some(version_str) = trimmed.strip_prefix("render_version:") {
                let version: u32 = version_str.trim().parse().unwrap_or(0);
                return version != crate::render::session_md::RENDER_VERSION;
            }
        }
    }
    // No frontmatter or no render_version field found.
    true
}

fn render_markdown(session: &SessionRow, conn: Option<&Connection>) -> Result<String, GaalError> {
    let source_path = Path::new(&session.jsonl_path);
    if !source_path.exists() {
        return Err(GaalError::NotFound(format!(
            "session source file not found: {}",
            session.jsonl_path
        )));
    }

    if session.engine == "hermes" {
        let Some(conn) = conn else {
            return Err(GaalError::Internal(
                "Hermes transcript rendering requires DB context".to_string(),
            ));
        };
        return crate::render::session_md::render_hermes_session_markdown(
            source_path,
            conn,
            &session.id,
        )
        .map_err(|e| GaalError::Internal(format!("failed to render session markdown: {e}")));
    }
    if session.engine == "grok" {
        return crate::render::session_md::render_grok_session_markdown(source_path, &session.id)
            .map_err(|e| GaalError::Internal(format!("failed to render session markdown: {e}")));
    }

    // Pass the DB session ID as override — subagent JSONLs contain the parent's
    // sessionId field, so the JSONL-derived ID would be wrong in frontmatter.
    let rendered = match conn {
        Some(conn) => crate::render::session_md::render_session_markdown_with_db(
            source_path,
            conn,
            Some(&session.id),
        ),
        None => crate::render::session_md::render_session_markdown(source_path),
    };

    rendered.map_err(|e| GaalError::Internal(format!("failed to render session markdown: {e}")))
}

fn write_markdown_file(path: &Path, content: &str) -> Result<(), GaalError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            GaalError::Internal(format!(
                "failed to write transcript file at {}: {}",
                path.display(),
                err
            ))
        })?;
    }

    crate::util::atomic_write(path, content).map_err(|err| {
        GaalError::Internal(format!(
            "failed to write transcript file at {}: {}",
            path.display(),
            err
        ))
    })
}

fn read_markdown_file(path: &Path) -> Result<String, GaalError> {
    fs::read_to_string(path).map_err(|err| {
        GaalError::Internal(format!(
            "failed to read transcript file at {}: {}",
            path.display(),
            err
        ))
    })
}

fn transcript_paths(
    conn: &Connection,
    session: &SessionRow,
    output_dir: Option<&Path>,
) -> Result<TranscriptPaths, GaalError> {
    let artifact_id = crate::db::queries::artifact_id_for_session(conn, session)?;
    let (year, month, day) = date_parts(&session.started_at);

    let gaal_path = gaal_home()
        .join("data")
        .join(&session.engine)
        .join("sessions")
        .join(&year)
        .join(&month)
        .join(&day)
        .join(format!("{artifact_id}.md"));

    let external_path = output_dir.map(|dir| {
        dir.join(&year)
            .join(&month)
            .join(&day)
            .join(format!("{artifact_id}.md"))
    });

    Ok(TranscriptPaths {
        gaal_path,
        external_path,
    })
}

fn file_size_bytes(path: &Path) -> Result<u64, GaalError> {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|err| {
            GaalError::Internal(format!(
                "failed to read transcript file size at {}: {}",
                path.display(),
                err
            ))
        })
}

fn absolute_display_path(path: &Path) -> Result<String, GaalError> {
    if path.is_absolute() {
        return Ok(path.to_string_lossy().to_string());
    }

    let cwd = std::env::current_dir().map_err(|err| {
        GaalError::Internal(format!(
            "failed to resolve absolute transcript path for {}: {}",
            path.display(),
            err
        ))
    })?;
    Ok(cwd.join(path).to_string_lossy().to_string())
}

fn build_warning(estimated_tokens: u64) -> String {
    let tokens_k = estimated_tokens / 1_000;
    format!(
        "~{}K tokens. Recommend reading via subagent, not coordinator context.",
        tokens_k
    )
}

fn date_parts(started_at: &str) -> (String, String, String) {
    let fallback = || {
        let now = Local::now();
        (
            now.format("%Y").to_string(),
            now.format("%m").to_string(),
            now.format("%d").to_string(),
        )
    };

    let Some(prefix) = started_at.get(0..10) else {
        return fallback();
    };
    let mut parts = prefix.split('-');
    let year = parts.next().unwrap_or_default();
    let month = parts.next().unwrap_or_default();
    let day = parts.next().unwrap_or_default();

    if year.len() == 4 && month.len() == 2 && day.len() == 2 {
        (year.to_string(), month.to_string(), day.to_string())
    } else {
        fallback()
    }
}

fn print_transcript_help() {
    eprintln!("gaal transcript — Get session transcript markdown (replaces inspect --markdown)");
    eprintln!();
    eprintln!("Usage: gaal transcript <session-reference> [flags]");
    eprintln!();
    eprintln!("Arguments:");
    eprintln!("  <session-reference>    Full ID, unique prefix, registered alias, or `latest`");
    eprintln!();
    eprintln!("Flags:");
    eprintln!("  --force         Re-render even if cached markdown exists");
    eprintln!("  --stdout        Print markdown to stdout (no JSON wrapper)");
    eprintln!("  -H, --human     Print a human-readable summary instead of JSON");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  gaal transcript latest");
    eprintln!("  gaal transcript 249aad1e");
    eprintln!("  gaal transcript latest --stdout");
    eprintln!("  gaal transcript latest --force");
    eprintln!("  gaal ls    # if session resolution fails");
}
