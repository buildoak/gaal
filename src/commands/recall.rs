use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use clap::{Args, ValueEnum};
use rusqlite::Connection;
use serde::Serialize;

use crate::commands::handoff::coverage::{self, Coverage, State};
use crate::commands::inspect::{find_latest_session_id, find_session_ids_by_prefix};
use crate::db::queries::get_facts;
use crate::error::GaalError;
use crate::model::{Fact, FactType, HandoffRecord};
use crate::output::json::print_json;

/// CLI arguments for `gaal recall`.
#[derive(Debug, Clone, Args)]
pub struct RecallArgs {
    /// Query text for semantic session lookup.
    pub query: Option<String>,
    /// Direct handoff lookup by session reference. Bypasses semantic search.
    /// Supports full IDs, unique prefixes, aliases, and `latest`. Mutually exclusive with QUERY.
    #[arg(long)]
    pub id: Option<String>,
    /// Suppress unrelated recent handoffs on a query miss.
    #[arg(long)]
    pub strict: bool,
    /// Recency window in days.
    #[arg(long, default_value_t = 14)]
    pub days_back: i64,
    /// Max number of sessions to return.
    #[arg(long, default_value_t = 3)]
    pub limit: usize,
    /// Output format.
    #[arg(long, value_enum, default_value_t = RecallFormat::Brief)]
    pub format: RecallFormat,
    /// Minimum substance score.
    #[arg(long, default_value_t = 1)]
    pub substance: i32,
    /// Print human-readable output.
    #[arg(short = 'H', action = clap::ArgAction::SetTrue)]
    pub human: bool,
}

/// Output format options for recall.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, ValueEnum)]
pub enum RecallFormat {
    /// Structured summary fields.
    Summary,
    /// Condensed 3-5 line block per session.
    #[default]
    Brief,
    /// Raw handoff markdown content.
    Handoff,
    /// Summary + handoff + files + errors.
    Full,
}

#[derive(Debug, Clone)]
struct RecallSession {
    handoff: HandoffRecord,
    snapshot: Option<String>,
    markdown: Option<String>,
    display_id: String,
    session_date: Option<NaiveDate>,
    ranked_at: DateTime<Utc>,
    coverage: Coverage,
    project_tokens: HashSet<String>,
    keyword_tokens: HashSet<String>,
    headline_tokens: HashSet<String>,
}

#[derive(Debug, Clone)]
struct ScoredSession {
    session: RecallSession,
    match_kind: &'static str,
    score: f64,
}

#[derive(Debug, Serialize)]
struct RecallSummary {
    session_id: String,
    short_id: String,
    date: String,
    headline: Option<String>,
    handoff_path: Option<String>,
    projects: Vec<String>,
    keywords: Vec<String>,
    substance: i32,
    duration_minutes: i32,
    score: f64,
    match_kind: &'static str,
    generated_at: Option<String>,
    #[serde(flatten)]
    coverage: Coverage,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_hint: Option<String>,
}

#[derive(Debug, Serialize)]
struct HandoffOutput {
    summary: RecallSummary,
    handoff: Option<String>,
}

#[derive(Debug, Serialize)]
struct FullOutput {
    summary: RecallSummary,
    handoff: Option<String>,
    files: FileSets,
    errors: Vec<ErrorOutput>,
}

#[derive(Debug, Default, Serialize)]
struct FileSets {
    read: Vec<String>,
    written: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ErrorOutput {
    ts: String,
    subject: Option<String>,
    detail: Option<String>,
    exit_code: Option<i32>,
}

/// Execute `gaal recall`.
pub fn run(args: RecallArgs) -> Result<(), GaalError> {
    // --id and QUERY are mutually exclusive
    if args.id.is_some() && args.query.is_some() {
        return Err(GaalError::ParseError(
            "recall --id and QUERY are mutually exclusive; use one or the other".to_string(),
        ));
    }

    // Direct lookup by session ID
    if let Some(ref raw_id) = args.id {
        return run_by_id(raw_id, &args);
    }

    if args.query.is_none() {
        print_recall_help();
        return Ok(());
    }

    let conn = crate::db::open_preview_db()?;
    let sessions = load_handoffs(&conn, None)?;
    if sessions.is_empty() {
        return Err(GaalError::NoResults);
    }

    let min_substance = args.substance.clamp(0, 3);
    let query_tokens = tokenize_query(args.query.as_deref());
    let mut ranked = score_sessions(&sessions, &query_tokens, args.days_back, min_substance);

    if ranked.is_empty() && !args.strict {
        ranked = fallback_recent_substantive(&sessions, min_substance, args.limit);
    } else if ranked.len() > args.limit {
        ranked.truncate(args.limit);
    }

    if ranked.is_empty() {
        return Err(GaalError::NoResults);
    }

    render_selected(&conn, ranked, &args)
}

/// Direct handoff retrieval by session ID. Bypasses semantic search entirely.
fn run_by_id(raw_id: &str, args: &RecallArgs) -> Result<(), GaalError> {
    let conn = crate::db::open_preview_db()?;

    // Resolve the session ID: support `latest` and prefix matching
    let session_id = if raw_id == "latest" {
        find_latest_session_id(&conn)?
    } else {
        let matches = find_session_ids_by_prefix(&conn, raw_id)?;
        match matches.len() {
            0 => return Err(GaalError::NotFound(raw_id.to_string())),
            1 => matches.into_iter().next().unwrap(),
            _ => return Err(GaalError::AmbiguousId(raw_id.to_string())),
        }
    };

    let session = load_handoffs(&conn, Some(&session_id))?
        .pop()
        .ok_or_else(|| GaalError::NotFound(format!("handoff:{session_id}")))?;
    let scored = ScoredSession {
        session,
        score: 0.0,
        match_kind: "direct_id",
    };
    render_selected(&conn, vec![scored], args)
}

/// Read each selected document at most once. The bytes verified here are
/// exactly the ones returned in handoff/full output. Fleet statistics can
/// still report source coverage without opening every Markdown file.
fn render_selected(
    conn: &Connection,
    mut ranked: Vec<ScoredSession>,
    args: &RecallArgs,
) -> Result<(), GaalError> {
    let serve_body = matches!(args.format, RecallFormat::Handoff | RecallFormat::Full);
    for row in &mut ranked {
        let selected = &mut row.session;
        if !serve_body && selected.snapshot.is_none() {
            continue;
        }
        let text = read_handoff_markdown(&selected.handoff);
        if let Some(expected) = selected.snapshot.as_deref() {
            let verified = text.as_deref().is_some_and(|content| {
                coverage::document_matches(
                    content,
                    &selected.handoff.session_id,
                    selected.handoff.generated_at.as_deref(),
                    expected,
                )
            });
            if !verified {
                if selected.coverage.coverage == State::Current {
                    selected.coverage.coverage = State::Unknown;
                }
                selected.coverage.coverage_reason = "artifact_unavailable_or_mismatched";
                continue;
            }
        }
        if serve_body {
            selected.markdown = text;
        }
    }
    match args.format {
        RecallFormat::Summary => render_summary(&ranked, args.human),
        RecallFormat::Brief => render_brief(&ranked, args.human),
        RecallFormat::Handoff => render_handoff(&mut ranked, args.human),
        RecallFormat::Full => render_full(conn, &mut ranked, args.human),
    }
}

// Older databases stay readable without an on-read migration. Only join
// provenance that belongs to this particular generation of the handoff.
fn snapshot_sql(conn: &Connection) -> Result<(&'static str, &'static str), GaalError> {
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='handoff_coverage')",
        [],
        |row| row.get(0),
    )?;
    Ok(if present {
        ("hc.snapshot", "LEFT JOIN handoff_coverage hc ON hc.session_id=h.session_id AND hc.generated_at=h.generated_at")
    } else {
        ("NULL", "")
    })
}

fn row_coverage(row: &rusqlite::Row<'_>) -> rusqlite::Result<Coverage> {
    let event = coverage::latest_event(
        row.get::<_, Option<String>>("last_event_at")?.as_deref(),
        row.get::<_, Option<String>>("ended_at")?.as_deref(),
    );
    Ok(coverage::evaluate(
        &row.get::<_, String>("session_id")?,
        &row.get::<_, String>("engine")?,
        &row.get::<_, String>("jsonl_path")?,
        row.get("last_indexed_offset")?,
        event,
        row.get::<_, Option<String>>("generated_at")?.as_deref(),
        row.get::<_, Option<String>>("snapshot")?.as_deref(),
    ))
}

#[derive(Default, Serialize)]
struct Counts {
    total: usize,
    current: usize,
    stale: usize,
    unknown: usize,
    absent: usize,
}

impl Counts {
    fn count(&mut self, state: Option<State>) {
        self.total += 1;
        match state {
            Some(State::Current) => self.current += 1,
            Some(State::Stale) => self.stale += 1,
            Some(State::Unknown) => self.unknown += 1,
            None => self.absent += 1,
        }
    }
}

/// Factual counts only. The caller decides which sessions need a handoff.
pub fn coverage_status(conn: &Connection) -> Result<serde_json::Value, GaalError> {
    let (snapshot, join) = snapshot_sql(conn)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT h.session_id, h.generated_at, s.engine, s.jsonl_path, s.started_at,
                s.ended_at, s.last_event_at, s.last_indexed_offset, s.session_type, {snapshot} AS snapshot
         FROM sessions s LEFT JOIN handoffs h ON s.id=h.session_id {join}"
    ))?;
    let mut rows = stmt.query([])?;
    let mut all = Counts::default();
    let mut recent_leads = Counts::default();
    let mut last_generated = None;
    let mut latest_activity = None;
    let mut unknown_dates = 0;
    let cutoff = Utc::now() - chrono::TimeDelta::days(7);
    while let Some(row) = rows.next()? {
        let state = if matches!(row.get_ref("session_id")?, rusqlite::types::ValueRef::Null) {
            None
        } else {
            let generated = row
                .get::<_, Option<String>>("generated_at")?
                .as_deref()
                .and_then(coverage::timestamp);
            if generated.is_none() {
                unknown_dates += 1;
            }
            last_generated = last_generated.max(generated);
            Some(row_coverage(row)?.coverage)
        };
        all.count(state);
        let activity = coverage::latest_event(
            row.get::<_, Option<String>>("last_event_at")?.as_deref(),
            row.get::<_, Option<String>>("ended_at")?.as_deref(),
        )
        .or_else(|| coverage::timestamp(row.get_ref("started_at").ok()?.as_str().ok()?));
        latest_activity = latest_activity.max(activity);
        if activity.is_some_and(|at| at >= cutoff)
            && row.get::<_, Option<String>>("session_type")?.as_deref() != Some("subagent")
        {
            recent_leads.count(state);
        }
    }
    Ok(serde_json::json!({
        "last_generated_at": last_generated,
        "latest_indexed_activity_at": latest_activity,
        "unknown_generation_timestamps": unknown_dates,
        "by_scope": {"all": all, "recent_leads_7d": recent_leads},
    }))
}

fn load_handoffs(conn: &Connection, id: Option<&str>) -> Result<Vec<RecallSession>, GaalError> {
    let (snapshot, join) = snapshot_sql(conn)?;
    let mut stmt = conn.prepare(&format!(
        r#"
        SELECT
            h.session_id,
            h.headline,
            h.projects,
            h.keywords,
            h.substance,
            h.duration_minutes,
            h.generated_at,
            h.generated_by,
            h.content_path,
            s.engine,
            s.started_at, s.last_event_at, s.ended_at, s.jsonl_path, s.last_indexed_offset,
            {snapshot} AS snapshot
        FROM handoffs h
        INNER JOIN sessions s ON s.id = h.session_id
        {join}
        WHERE (?1 IS NULL OR h.session_id=?1)
        "#,
    ))?;
    let mut rows = stmt.query([id])?;

    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let session_id: String = row.get("session_id")?;
        let headline: Option<String> = row.get("headline")?;
        let projects_raw: Option<String> = row.get("projects")?;
        let keywords_raw: Option<String> = row.get("keywords")?;
        let substance: i32 = row.get("substance")?;
        let duration_minutes: i32 = row.get("duration_minutes")?;
        let generated_at: Option<String> = row.get("generated_at")?;
        let generated_by: Option<String> = row.get("generated_by")?;
        let content_path: Option<String> = row.get("content_path")?;
        let engine: String = row.get("engine")?;
        let started_at: String = row.get("started_at")?;

        let projects = parse_string_vec(projects_raw);
        let keywords = parse_string_vec(keywords_raw);
        let session_date = parse_session_date(&started_at);
        let coverage = row_coverage(row)?;
        // A resumed thread does not make an old handoff recent. Rank by
        // verified input time, conservatively falling back to session start.
        let ranked_at = coverage
            .covered_through
            .or_else(|| coverage::timestamp(&started_at))
            .unwrap_or_else(|| {
                session_date
                    .unwrap_or_default()
                    .and_time(chrono::NaiveTime::MIN)
                    .and_utc()
            });
        let project_tokens = tokenize_fields(&projects);
        let keyword_tokens = tokenize_fields(&keywords);
        let headline_tokens: HashSet<String> = headline
            .as_deref()
            .map(|h| {
                split_tokens(h)
                    .into_iter()
                    .filter(|t| !STOPWORDS.contains(&t.as_str()))
                    .collect()
            })
            .unwrap_or_default();

        out.push(RecallSession {
            snapshot: row.get("snapshot")?,
            markdown: None,
            handoff: HandoffRecord {
                session_id: session_id.clone(),
                headline,
                projects,
                keywords,
                substance,
                duration_minutes,
                generated_at,
                generated_by,
                content_path,
            },
            display_id: crate::db::queries::display_id_for_session(conn, &engine, &session_id)
                .unwrap_or_else(|_| session_id.chars().take(8).collect()),
            ranked_at,
            coverage,
            session_date,
            project_tokens,
            keyword_tokens,
            headline_tokens,
        });
    }

    Ok(out)
}

fn score_sessions(
    sessions: &[RecallSession],
    query_tokens: &[String],
    days_back: i64,
    min_substance: i32,
) -> Vec<ScoredSession> {
    if query_tokens.is_empty() {
        return Vec::new();
    }

    let n_total = sessions.len() as f64;
    let mut idf = HashMap::with_capacity(query_tokens.len());
    for token in query_tokens {
        let mut df = 0.0_f64;
        for session in sessions {
            if session.project_tokens.contains(token)
                || session.keyword_tokens.contains(token)
                || session.headline_tokens.contains(token)
            {
                df += 1.0;
            }
        }
        let value = if df > 0.0 {
            (n_total / df).ln_1p()
        } else {
            0.0
        };
        idf.insert(token.as_str(), value);
    }

    let today = Utc::now().date_naive();
    let mut scored = Vec::new();
    for session in sessions {
        if session.handoff.substance < min_substance {
            continue;
        }

        let mut score = 0.0_f64;
        for token in query_tokens {
            let token_idf = *idf.get(token.as_str()).unwrap_or(&0.0);
            if session.project_tokens.contains(token) {
                score += 3.0 * token_idf;
            }
            if session.keyword_tokens.contains(token) {
                score += 2.0 * token_idf;
            }
            if session.headline_tokens.contains(token) {
                score += 2.5 * token_idf;
            }
        }
        if score <= 0.0 {
            continue;
        }

        let raw_age = (today - session.ranked_at.date_naive()).num_days();
        let age_days = raw_age.max(1) as f64;
        let window = days_back.max(0) as f64;
        if age_days <= window {
            score *= 1.0 + 1.0 / age_days.sqrt();
        } else {
            score *= 0.5_f64.powf((age_days - window) / 7.0);
        }

        let duration_minutes = f64::from(session.handoff.duration_minutes.max(0));
        score *= 1.0 + 0.1 * (duration_minutes + 1.0).ln();

        scored.push(ScoredSession {
            session: session.clone(),
            match_kind: "query",
            score,
        });
    }

    scored.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| {
            b.session.ranked_at.cmp(&a.session.ranked_at).then_with(|| {
                a.session
                    .handoff
                    .session_id
                    .cmp(&b.session.handoff.session_id)
            })
        })
    });
    scored
}

fn fallback_recent_substantive(
    sessions: &[RecallSession],
    min_substance: i32,
    limit: usize,
) -> Vec<ScoredSession> {
    let mut out: Vec<ScoredSession> = sessions
        .iter()
        .filter(|session| session.handoff.substance >= min_substance)
        .cloned()
        .map(|session| ScoredSession {
            session,
            match_kind: "recent_fallback",
            score: 0.0,
        })
        .collect();
    out.sort_by(|a, b| {
        b.session.ranked_at.cmp(&a.session.ranked_at).then_with(|| {
            a.session
                .handoff
                .session_id
                .cmp(&b.session.handoff.session_id)
        })
    });
    if out.len() > limit {
        out.truncate(limit);
    }
    out
}

fn render_summary(results: &[ScoredSession], human: bool) -> Result<(), GaalError> {
    let summaries: Vec<RecallSummary> = results.iter().map(to_summary).collect();
    if human {
        for (idx, summary) in summaries.iter().enumerate() {
            if idx > 0 {
                println!();
            }
            print_human_session_header(summary);
            println!(
                "Substance: {} | Duration: {}m | Score: {:.1}",
                summary.substance, summary.duration_minutes, summary.score
            );
        }
        Ok(())
    } else {
        print_json(&summaries)?;
        Ok(())
    }
}

fn render_brief(results: &[ScoredSession], human: bool) -> Result<(), GaalError> {
    if human {
        render_summary(results, true)
    } else {
        let briefs: Vec<String> = results.iter().map(to_brief_block).collect();
        print_json(&briefs)?;
        Ok(())
    }
}

fn render_handoff(results: &mut [ScoredSession], human: bool) -> Result<(), GaalError> {
    let payload: Vec<HandoffOutput> = results
        .iter_mut()
        .map(|row| HandoffOutput {
            summary: to_summary(row),
            handoff: row.session.markdown.take(),
        })
        .collect();

    if human {
        for (idx, item) in payload.iter().enumerate() {
            if idx > 0 {
                println!();
            }
            print_human_session_header(&item.summary);
            println!(
                "Substance: {} | Duration: {}m | Score: {:.1}",
                item.summary.substance, item.summary.duration_minutes, item.summary.score
            );
            if let Some(ref content) = item.handoff {
                println!();
                println!("{content}");
            } else {
                println!("(handoff markdown unavailable)");
            }
        }
        Ok(())
    } else {
        print_json(&payload)?;
        Ok(())
    }
}

fn render_full(
    conn: &Connection,
    results: &mut [ScoredSession],
    human: bool,
) -> Result<(), GaalError> {
    let mut out = Vec::with_capacity(results.len());
    for row in results {
        let facts = get_facts(conn, &row.session.handoff.session_id, None)?;
        let (files, errors) = extract_files_and_errors(&facts);
        out.push(FullOutput {
            summary: to_summary(row),
            handoff: row.session.markdown.take(),
            files,
            errors,
        });
    }

    if human {
        for (idx, item) in out.iter().enumerate() {
            if idx > 0 {
                println!();
            }
            print_human_session_header(&item.summary);
            println!(
                "Substance: {} | Duration: {}m | Score: {:.1}",
                item.summary.substance, item.summary.duration_minutes, item.summary.score
            );
            if let Some(ref content) = item.handoff {
                println!();
                println!("{content}");
            } else {
                println!("(handoff markdown unavailable)");
            }
            println!("Files read: {}", comma_list(&item.files.read));
            println!("Files written: {}", comma_list(&item.files.written));
            if item.errors.is_empty() {
                println!("Errors: none");
            } else {
                println!("Errors:");
                for err in &item.errors {
                    println!(
                        "  - [{}] {} | exit={:?}",
                        err.ts,
                        err.subject.as_deref().unwrap_or("unknown"),
                        err.exit_code
                    );
                }
            }
        }
        Ok(())
    } else {
        print_json(&out)?;
        Ok(())
    }
}

/// Print a structured session header for human-readable output.
fn print_human_session_header(summary: &RecallSummary) {
    println!(
        "\u{2501}\u{2501}\u{2501} Session {} ({}) \u{2501}\u{2501}\u{2501}",
        summary.short_id, summary.date
    );
    println!(
        "Headline: {}",
        summary.headline.as_deref().unwrap_or("(no headline)")
    );
    println!("Projects: {}", comma_list(&summary.projects));
    println!("Keywords: {}", comma_list(&summary.keywords));
    println!("{}", coverage_note(summary));
}

fn to_summary(row: &ScoredSession) -> RecallSummary {
    RecallSummary {
        session_id: row.session.handoff.session_id.clone(),
        short_id: row.session.display_id.clone(),
        date: row
            .session
            .session_date
            .map(|d| d.to_string())
            .unwrap_or_else(|| "unknown".into()),
        headline: row.session.handoff.headline.clone(),
        handoff_path: row.session.handoff.content_path.clone(),
        projects: row.session.handoff.projects.clone(),
        keywords: row.session.handoff.keywords.clone(),
        substance: row.session.handoff.substance,
        duration_minutes: row.session.handoff.duration_minutes,
        score: row.score,
        match_kind: row.match_kind,
        generated_at: row.session.handoff.generated_at.clone(),
        coverage: row.session.coverage.clone(),
        source_hint: if row.match_kind == "recent_fallback" {
            Some("Try gaal search with the same topic or gaal activity --since 7d -H".into())
        } else if row.session.coverage.coverage != State::Current {
            Some(format!(
                "Check gaal transcript {} -H or gaal activity --since 7d -H",
                row.session.display_id
            ))
        } else {
            None
        },
    }
}

fn coverage_note(summary: &RecallSummary) -> String {
    let mut text = format!(
        "match: {} | coverage: {} ({})",
        summary.match_kind,
        summary.coverage.coverage.as_str(),
        summary.coverage.coverage_reason
    );
    if let Some(through) = summary.coverage.covered_through {
        text.push_str(&format!(" | through {}", through.to_rfc3339()));
    } else if let Some(at) = summary
        .generated_at
        .as_deref()
        .and_then(coverage::timestamp)
    {
        text.push_str(&format!(" | generated {}", at.to_rfc3339()));
    }
    if summary.match_kind == "recent_fallback" {
        text.push_str("\nWarning: no query match. Showing a recent handoff.");
    }
    if summary.coverage.coverage_reason == "artifact_unavailable_or_mismatched" {
        text.push_str("\nWarning: the Markdown is missing or differs from its saved snapshot. Content withheld.");
    } else if summary.coverage.coverage != State::Current {
        text.push_str("\nWarning: this summary may omit later activity.");
    }
    if let Some(hint) = &summary.source_hint {
        text.push_str(&format!("\n{hint}"));
    }
    text
}

fn to_brief_block(row: &ScoredSession) -> String {
    let summary = to_summary(row);
    let headline = summary.headline.as_deref().unwrap_or("(no headline)");
    let projects = comma_list(&summary.projects);
    let keywords = comma_list(&summary.keywords);
    format!(
        "session: {}\ndate: {}\nheadline: {}\nprojects: {}\nkeywords: {}\nsubstance: {} duration_minutes: {} score: {:.3}\n{}",
        summary.session_id,
        summary.date,
        headline,
        projects,
        keywords,
        summary.substance,
        summary.duration_minutes,
        summary.score,
        coverage_note(&summary)
    )
}

fn extract_files_and_errors(facts: &[Fact]) -> (FileSets, Vec<ErrorOutput>) {
    let mut read_files: HashSet<String> = HashSet::new();
    let mut written_files: HashSet<String> = HashSet::new();
    let mut errors = Vec::new();

    for fact in facts {
        match fact.fact_type {
            FactType::FileRead => {
                if let Some(path) = fact.subject.as_deref() {
                    read_files.insert(path.to_string());
                }
            }
            FactType::FileWrite => {
                if let Some(path) = fact.subject.as_deref() {
                    written_files.insert(path.to_string());
                }
            }
            FactType::Error => {
                errors.push(ErrorOutput {
                    ts: fact.ts.clone(),
                    subject: fact.subject.clone(),
                    detail: fact.detail.clone(),
                    exit_code: fact.exit_code,
                });
            }
            _ => {}
        }
    }

    let mut read = read_files.into_iter().collect::<Vec<_>>();
    let mut written = written_files.into_iter().collect::<Vec<_>>();
    read.sort();
    written.sort();

    (FileSets { read, written }, errors)
}

fn tokenize_query(query: Option<&str>) -> Vec<String> {
    let Some(query_text) = query else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for token in split_tokens(query_text) {
        if STOPWORDS.contains(&token.as_str()) {
            continue;
        }
        if seen.insert(token.clone()) {
            out.push(token);
        }
    }
    out
}

fn tokenize_fields(items: &[String]) -> HashSet<String> {
    let mut set = HashSet::new();
    for item in items {
        for token in split_tokens(item) {
            set.insert(token);
        }
    }
    set
}

fn split_tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_string_vec(raw: Option<String>) -> Vec<String> {
    let Some(value) = raw else {
        return Vec::new();
    };
    if value.trim().is_empty() {
        return Vec::new();
    }

    if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&value) {
        return parsed;
    }
    if let Ok(parsed) = serde_json::from_str::<Vec<serde_json::Value>>(&value) {
        return parsed
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
    }
    vec![value]
}

fn parse_session_date(timestamp: &str) -> Option<NaiveDate> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(timestamp) {
        return Some(dt.date_naive());
    }
    if let Ok(date) = NaiveDate::parse_from_str(timestamp, "%Y-%m-%d") {
        return Some(date);
    }
    timestamp
        .get(0..10)
        .and_then(|prefix| NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok())
}

fn read_handoff_markdown(handoff: &HandoffRecord) -> Option<String> {
    let path = expand_home(handoff.content_path.as_deref()?);
    let text = fs::read_to_string(path).ok()?;
    // The database and file system cannot share one atomic commit. Never
    // pair an older summary with a newer generation after an interrupted write.
    if let Some(frontmatter) = text
        .strip_prefix("---\n")
        .and_then(|body| body.split_once("\n---\n"))
    {
        if let Some(stamp) = frontmatter
            .0
            .lines()
            .find_map(|line| line.strip_prefix("generated_at: "))
        {
            if Some(stamp) != handoff.generated_at.as_deref() {
                return None;
            }
        }
    }
    Some(text)
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    Path::new(path).to_path_buf()
}

fn comma_list(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_string()
    } else {
        values.join(", ")
    }
}

fn print_recall_help() {
    eprintln!("gaal recall — Ranked session retrieval for continuity and context");
    eprintln!();
    eprintln!("Usage: gaal recall <query> [flags]");
    eprintln!("       gaal recall --id <session-reference> [flags]");
    eprintln!();
    eprintln!("Flags:");
    eprintln!("  --id <reference>   Direct handoff lookup by session reference (bypasses search)");
    eprintln!("  --strict           Return exit 1 instead of recent fallback on a query miss");
    eprintln!("  --days-back <n>    Recency window in days (default: 14)");
    eprintln!("  --limit <n>        Max number of sessions to return (default: 3)");
    eprintln!("  --format <fmt>     Output format: summary, brief, handoff, full (default: brief)");
    eprintln!("  --substance <n>    Minimum substance score (default: 1)");
    eprintln!("  -H                 Human-readable output");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  gaal recall \"gaussian moat\" -H");
    eprintln!("  gaal recall \"auth migration\" --days-back 30 --limit 5");
    eprintln!("  gaal recall \"deploy\" --format handoff");
    eprintln!("  gaal recall --id abc12345 --format brief -H");
    eprintln!("  gaal recall --id latest -H");
}

const STOPWORDS: &[&str] = &[
    "the", "a", "an", "is", "was", "are", "were", "it", "its", "in", "on", "at", "to", "for", "of",
    "with", "and", "or", "but", "not", "this", "that", "by", "from",
];
