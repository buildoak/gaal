use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use chrono::{DateTime, NaiveDate, Utc};
use clap::{Args, ValueEnum};
use rusqlite::{named_params, Connection};
use serde::Serialize;
use tantivy::query::{
    BooleanQuery, ConstScoreQuery, EnableScoring, Occur, Query, QueryParser, TermSetQuery,
};
use tantivy::schema::{
    Field, Schema, SchemaBuilder, TantivyDocument, Value, FAST, INDEXED, STORED, STRING, TEXT,
};
use tantivy::snippet::SnippetGenerator;
use tantivy::{doc, DocAddress, Index, ReloadPolicy, Searcher, Term, TERMINATED};

use crate::config::gaal_home;
use crate::db::open_db_readonly;
use crate::error::GaalError;
use crate::output::human::{format_timestamp, print_table};
use crate::output::json::print_json;

/// Arguments for `gaal search`.
#[derive(Debug, Clone, Args)]
pub struct SearchArgs {
    /// Free-text query.
    pub query: String,
    /// Match any plain term instead of requiring all terms.
    #[arg(long)]
    pub any: bool,
    /// Time window lower bound (for example: 30d, 12h, 2026-03-01, RFC3339).
    #[arg(long, default_value = "30d")]
    pub since: String,
    /// Restrict to sessions whose CWD contains this substring.
    #[arg(long)]
    pub cwd: Option<String>,
    /// Restrict to one engine.
    #[arg(long)]
    pub engine: Option<String>,
    /// Restrict to a fact field group.
    #[arg(long, value_enum, default_value_t = SearchField::All)]
    pub field: SearchField,
    /// Context amount used to size search snippets.
    #[arg(long, default_value_t = 2)]
    pub context: usize,
    /// Maximum number of matching facts returned (positive).
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
    /// Human-readable output (otherwise JSON).
    #[arg(short = 'H', long = "human")]
    pub human: bool,
}

/// Search field groups for fact type filtering.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SearchField {
    Prompts,
    Replies,
    Commands,
    Errors,
    Files,
    All,
}

impl SearchField {
    fn fact_types(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Prompts => Some(&["user_prompt"]),
            Self::Replies => Some(&["assistant_reply"]),
            Self::Commands => Some(&["command"]),
            Self::Errors => Some(&["error"]),
            Self::Files => Some(&["file_read", "file_write"]),
            Self::All => None,
        }
    }
}

/// One matched fact row returned by search.
#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub session_id: String,
    pub engine: String,
    pub turn: u64,
    pub fact_type: String,
    pub subject: String,
    pub snippet: String,
    pub ts: String,
    pub score: f32,
    pub session_headline: String,
    pub session_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct QueryWindow {
    from: String,
    to: String,
}

#[derive(Debug, Clone, Serialize)]
struct SearchOutput {
    query_window: QueryWindow,
    shown: usize,
    total: usize,
    skipped_invalid_timestamps: usize,
    results: Vec<SearchResult>,
}

#[derive(Debug, Clone, Copy)]
struct SearchIndexFields {
    session_id: Field,
    engine: Field,
    turn: Field,
    fact_type: Field,
    subject: Field,
    detail: Field,
    ts: Field,
    session_headline: Field,
}

/// Executes `gaal search`.
pub fn run(args: SearchArgs) -> Result<(), GaalError> {
    if args.query.trim().is_empty() {
        return Err(GaalError::ParseError(
            "search query cannot be empty".to_string(),
        ));
    }

    validate_limit(args.limit)?;
    let since_bound = parse_since_bound(&args.since)?;
    let conn = open_db_readonly()?;
    // SQLite commits facts before publishing the matching search snapshot.
    // An interrupted build must never look like a trustworthy empty result.
    let check_snapshot = || -> Result<(), GaalError> {
        if crate::db::queries::table_exists(&conn, "meta")?
            && crate::db::queries::get_meta(&conn, super::index::SEARCH_PENDING)?.is_some()
        {
            return Err(GaalError::SearchPending);
        }
        Ok(())
    };
    check_snapshot()?;
    let sessions = args
        .cwd
        .as_deref()
        .map(|cwd| session_ids_for_cwd(&conn, cwd))
        .transpose()?;
    let SearchMatches {
        mut results,
        total,
        skipped_invalid_timestamps,
    } = search_facts_with_context(
        &args.query,
        args.any,
        args.field,
        args.limit,
        args.context,
        SearchScope {
            since: Some(&since_bound),
            engine: args.engine.as_deref(),
            sessions,
        },
    )?;
    check_snapshot()?;
    if args.human && skipped_invalid_timestamps > 0 {
        eprintln!("Skipped {skipped_invalid_timestamps} matching facts with invalid timestamps.");
    }
    if results.is_empty() {
        return Err(GaalError::NoResults);
    }

    // Enrich results with session_type and parent_id from DB
    enrich_session_metadata(&conn, &mut results);

    if args.human {
        print_search_human(&conn, &results);
        if results.len() < total {
            eprintln!(
                "Showing {} of {total} facts. Use --limit N for more.",
                results.len()
            );
        }
        return Ok(());
    }

    let payload = SearchOutput {
        query_window: QueryWindow {
            from: since_bound.format("%Y-%m-%d").to_string(),
            to: Utc::now().format("%Y-%m-%d").to_string(),
        },
        shown: results.len(),
        total,
        skipped_invalid_timestamps,
        results,
    };
    print_json(&payload).map_err(GaalError::from)
}

/// Rebuild the Tantivy search index from all indexed facts.
pub fn build_search_index(conn: &Connection) -> Result<(), GaalError> {
    let token = crate::db::queries::get_meta(conn, super::index::SEARCH_PENDING)?;
    publish_search_index(conn, token.as_deref(), None)
}

pub(super) fn publish_search_index(
    conn: &Connection,
    expected: Option<&str>,
    sessions: Option<&std::collections::BTreeSet<String>>,
) -> Result<(), GaalError> {
    let index = open_or_create_index()?;
    let schema = index.schema();
    let fields = resolve_fields(&schema)?;
    let seconds = schema.get_field("utc_seconds").map_err(map_tantivy_err)?;
    let nanos = schema.get_field("utc_nanos").map_err(map_tantivy_err)?;
    let fact_id = schema.get_field("fact_id").map_err(map_tantivy_err)?;
    let mut writer = index.writer(50_000_000).map_err(map_tantivy_err)?;
    // Recheck under the Tantivy writer lock. An intervening publisher may
    // have cleared the marker or added work while we opened the index.
    if crate::db::queries::get_meta(conn, super::index::SEARCH_PENDING)?.as_deref() != expected {
        return Err(GaalError::SearchPending);
    }
    let meta = index.load_metas().map_err(map_tantivy_err)?;
    let sessions = sessions.filter(|_| meta.payload.as_deref() == Some(SEARCH_GENERATION));
    let (filter, parameters) = if let Some(ids) = sessions {
        // session_id is a STRING field. Deletion and replacement share one
        // commit, so replay after a crash cannot produce duplicates.
        for id in ids {
            writer.delete_term(Term::from_field_text(fields.session_id, id));
        }
        (
            "WHERE f.session_id IN (SELECT value FROM json_each(?1))",
            Some(serde_json::to_string(ids).map_err(anyhow::Error::from)?),
        )
    } else {
        writer.delete_all_documents().map_err(map_tantivy_err)?;
        ("", None)
    };

    let mut stmt = conn.prepare(&format!(
        r#"
            SELECT
                f.session_id,
                s.engine,
                f.turn_number,
                f.fact_type,
                COALESCE(f.subject, ''),
                COALESCE(f.detail, ''),
                f.ts,
                COALESCE(h.headline, ''),
                f.id
            FROM facts f
            INNER JOIN sessions s ON s.id = f.session_id
            LEFT JOIN handoffs h ON h.session_id = f.session_id
            {filter}
            ORDER BY f.id ASC
            "#
    ))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(parameters))?;
    while let Some(row) = rows.next().map_err(GaalError::from)? {
        let session_id: String = row.get(0).map_err(GaalError::from)?;
        let engine: String = row.get(1).map_err(GaalError::from)?;
        let turn: Option<i64> = row.get(2).map_err(GaalError::from)?;
        let fact_type: String = row.get(3).map_err(GaalError::from)?;
        let subject: String = row.get(4).map_err(GaalError::from)?;
        let detail: String = row.get(5).map_err(GaalError::from)?;
        let ts: String = row.get(6).map_err(GaalError::from)?;
        let session_headline: String = row.get(7).map_err(GaalError::from)?;
        let id: i64 = row.get(8).map_err(GaalError::from)?;
        let (utc_seconds, utc_nanos) = timestamp_key(&ts);

        writer
            .add_document(doc!(
                fields.session_id => session_id,
                fields.engine => engine,
                fields.turn => turn_to_u64(turn),
                fields.fact_type => fact_type,
                fields.subject => subject,
                fields.detail => detail,
                fields.ts => ts,
                fields.session_headline => session_headline,
                seconds => utc_seconds,
                nanos => utc_nanos,
                fact_id => id
            ))
            .map_err(map_tantivy_err)?;
    }

    // Publish the new schema and all of its documents together. Before this
    // commit, the sibling has a meta.json but must not shadow legacy results.
    let mut commit = writer.prepare_commit().map_err(map_tantivy_err)?;
    commit.set_payload(SEARCH_GENERATION);
    commit.commit().map_err(map_tantivy_err)?;
    writer.wait_merging_threads().map_err(map_tantivy_err)?;
    Ok(())
}

/// Search facts with BM25 over subject/detail text.
pub fn search_facts(
    query: &str,
    field_filter: SearchField,
    limit: usize,
) -> Result<Vec<SearchResult>, GaalError> {
    Ok(
        search_facts_with_context(query, false, field_filter, limit, 2, SearchScope::default())?
            .results,
    )
}

#[derive(Default)]
struct SearchMatches {
    results: Vec<SearchResult>,
    total: usize,
    skipped_invalid_timestamps: usize,
}

fn validate_limit(limit: usize) -> Result<(), GaalError> {
    if limit == 0 {
        return Err(GaalError::ParseError(
            "--limit must be at least 1".to_string(),
        ));
    }
    Ok(())
}

fn literal_colon(word: &str) -> bool {
    word.split_once(':').is_some_and(|(prefix, rest)| {
        !prefix.is_empty() && (prefix.bytes().all(|c| c.is_ascii_digit()) || rest.starts_with("//"))
    })
}

// Change only implicit, unfielded term lists. In particular "+one two"
// still makes the second term optional, and a quoted phrase stays intact.
fn parse_search_query(
    mut parser: QueryParser,
    query: &str,
    any: bool,
) -> Result<Box<dyn Query>, GaalError> {
    use tantivy::query_grammar::{parse_query, UserInputAst, UserInputLeaf};
    // Times, numeric identifiers and URLs are text, even though the colon
    // also introduces a field selector. Leave explicit quotes untouched.
    let normalized;
    let mut query = query;
    if !query.contains(['"', '\'', '\\']) && query.split_whitespace().any(literal_colon) {
        normalized = query
            .split_whitespace()
            .map(|word| {
                if literal_colon(word) {
                    format!("\"{word}\"")
                } else {
                    word.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        query = &normalized;
    }
    let ast = parse_query(query)
        .or_else(|err| {
            // Code like sqrt(36) can collide with grouping syntax. Preserve
            // every word instead of accepting a partially parsed query.
            if query.contains(['"', '\'', '\\', ':'])
                || query.split_whitespace().any(|word| {
                    matches!(word, "AND" | "OR" | "NOT") || word.starts_with(['+', '-', '('])
                })
                || !query.contains(['(', '['])
            {
                return Err(err);
            }
            let quoted = query
                .split_whitespace()
                .map(|w| format!("\"{w}\""))
                .collect::<Vec<_>>()
                .join(" ");
            parse_query(&quoted)
        })
        .map_err(|_| GaalError::ParseError("Invalid search syntax".into()))?;
    if let UserInputAst::Clause(terms) = &ast {
        let plain = terms.iter().all(|(op, node)| {
            let UserInputAst::Leaf(leaf) = node else {
                return false;
            };
            op.is_none()
                && matches!(leaf.as_ref(), UserInputLeaf::Literal(lit) if lit.field_name.is_none())
        });
        if plain && !any {
            parser.set_conjunction_by_default();
        }
    }
    parser
        .build_query_from_user_input_ast(ast)
        .map_err(|err| GaalError::ParseError(format!("Invalid search expression: {err}")))
}

#[derive(Default)]
struct SearchScope<'a> {
    since: Option<&'a DateTime<Utc>>,
    engine: Option<&'a str>,
    sessions: Option<HashSet<String>>,
}

fn search_facts_with_context(
    query: &str,
    any: bool,
    field_filter: SearchField,
    limit: usize,
    context: usize,
    scope: SearchScope<'_>,
) -> Result<SearchMatches, GaalError> {
    let SearchScope {
        since,
        engine,
        sessions,
    } = scope;
    validate_limit(limit)?;
    if query.trim().is_empty() {
        return Err(GaalError::ParseError("query cannot be empty".to_string()));
    }

    let (index, fast) = open_existing_index()?;
    let fields = resolve_fields(&index.schema())?;
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map_err(map_tantivy_err)?;
    let searcher = reader.searcher();

    let parsed_query = parse_search_query(
        QueryParser::for_index(&index, vec![fields.subject, fields.detail]),
        query,
        any,
    )?;

    if sessions.as_ref().is_some_and(HashSet::is_empty) {
        return Ok(SearchMatches::default());
    }
    let mut snippet_generator =
        SnippetGenerator::create(&searcher, parsed_query.as_ref(), fields.detail)
            .map_err(map_tantivy_err)?;
    let max_chars = snippet_chars(context);
    snippet_generator.set_max_num_chars(max_chars);

    // Eligibility must not change a text match's BM25 score.
    let mut clauses = vec![(Occur::Must, parsed_query)];
    if let Some(types) = field_filter.fact_types() {
        clauses.push(filter_terms(
            types
                .iter()
                .map(|t| Term::from_field_text(fields.fact_type, t)),
        ));
    }
    if let Some(engine) = engine {
        clauses.push(filter_terms([Term::from_field_text(fields.engine, engine)]));
    }
    if let Some(ids) = sessions {
        clauses.push(filter_terms(
            ids.iter()
                .map(|id| Term::from_field_text(fields.session_id, id)),
        ));
    }
    let query = BooleanQuery::new(clauses);
    let lower = since.map(|ts| (ts.timestamp(), u64::from(ts.timestamp_subsec_nanos())));
    let ranked = rank_matches(&searcher, &query, fields.ts, lower, limit, fast)?;
    let mut out = Vec::with_capacity(ranked.hits.len());
    for Reverse(RankedHit { score, address, .. }) in ranked.hits.into_sorted_vec() {
        let retrieved: TantivyDocument = searcher.doc(address).map_err(map_tantivy_err)?;
        let subject = doc_text(&retrieved, fields.subject);
        let detail = doc_text(&retrieved, fields.detail).filter(|text| !text.trim().is_empty());
        let snippet = detail
            .as_deref()
            .map(|value| strip_html(&snippet_generator.snippet(value).to_html()))
            .filter(|value| !value.is_empty())
            .or_else(|| {
                detail
                    .as_deref()
                    .or(subject.as_deref())
                    .map(|value| truncate_chars(value, max_chars))
            })
            .unwrap_or_default();

        out.push(SearchResult {
            session_id: doc_text(&retrieved, fields.session_id).unwrap_or_default(),
            engine: doc_text(&retrieved, fields.engine).unwrap_or_default(),
            turn: doc_u64(&retrieved, fields.turn).unwrap_or(0),
            fact_type: doc_text(&retrieved, fields.fact_type).unwrap_or_default(),
            subject: subject.unwrap_or_default(),
            snippet,
            ts: doc_text(&retrieved, fields.ts).unwrap_or_default(),
            score,
            session_headline: doc_text(&retrieved, fields.session_headline).unwrap_or_default(),
            session_type: "standalone".to_string(),
            parent_id: None,
        });
    }

    Ok(SearchMatches {
        results: out,
        total: ranked.total,
        skipped_invalid_timestamps: ranked.skipped_invalid_timestamps,
    })
}

fn filter_terms(terms: impl IntoIterator<Item = Term>) -> (Occur, Box<dyn Query>) {
    let filter = TermSetQuery::new(terms);
    (
        Occur::Must,
        Box::new(ConstScoreQuery::new(Box::new(filter), 0.0)),
    )
}

type TimeKey = (i64, u64);
const INVALID_TIME: TimeKey = (i64::MIN, 0);

fn timestamp_key(ts: &str) -> TimeKey {
    DateTime::parse_from_rfc3339(ts)
        .map(|t| (t.timestamp(), u64::from(t.timestamp_subsec_nanos())))
        .unwrap_or(INVALID_TIME)
}

struct RankedHit {
    score: f32,
    time: TimeKey,
    fact_id: i64,
    address: DocAddress,
}

impl Ord for RankedHit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| self.time.cmp(&other.time))
            .then_with(|| self.fact_id.cmp(&other.fact_id))
            .then_with(|| self.address.cmp(&other.address))
    }
}
impl PartialOrd for RankedHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for RankedHit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for RankedHit {}

#[derive(Default)]
struct RankedMatches {
    hits: BinaryHeap<Reverse<RankedHit>>,
    total: usize,
    skipped_invalid_timestamps: usize,
}

/// Evaluate the exact time predicate before ranking. One pass on one searcher
/// counts every eligible document and keeps only the best 'limit' addresses.
/// TopDocs alone has no stable tie break and cannot count filtered-out dates.
fn rank_matches(
    searcher: &Searcher,
    query: &dyn Query,
    ts_field: Field,
    since: Option<TimeKey>,
    limit: usize,
    fast: bool,
) -> Result<RankedMatches, GaalError> {
    let weight = query
        .weight(EnableScoring::enabled_from_searcher(searcher))
        .map_err(map_tantivy_err)?;
    let mut ranked = RankedMatches::default();
    for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
        let mut scorer = weight.scorer(reader, 1.0).map_err(map_tantivy_err)?;
        let columns = if fast {
            let ff = reader.fast_fields();
            Some((
                ff.i64("utc_seconds").map_err(map_tantivy_err)?,
                ff.u64("utc_nanos").map_err(map_tantivy_err)?,
                ff.i64("fact_id").map_err(map_tantivy_err)?,
            ))
        } else {
            None
        };
        while scorer.doc() != TERMINATED {
            let doc = scorer.doc();
            let address = DocAddress::new(ordinal as u32, doc);
            let score = scorer.score();
            scorer.advance();
            if reader.is_deleted(doc) {
                continue;
            }
            let (time, fact_id) = if let Some((seconds, nanos, ids)) = &columns {
                let (Some(sec), Some(ns), Some(id)) =
                    (seconds.first(doc), nanos.first(doc), ids.first(doc))
                else {
                    return Err(GaalError::Internal(
                        "missing search data, run gaal index backfill".to_string(),
                    ));
                };
                ((sec, ns), id)
            } else {
                // Pre-upgrade indexes have only stored timestamps. Retain
                // backwards compatibility without rewriting the index on read.
                let row: TantivyDocument = searcher.doc(address).map_err(map_tantivy_err)?;
                (
                    timestamp_key(&doc_text(&row, ts_field).unwrap_or_default()),
                    0,
                )
            };
            if time == INVALID_TIME {
                ranked.skipped_invalid_timestamps += 1;
                continue;
            }
            if since.is_some_and(|lower| time < lower) {
                continue;
            }
            ranked.total += 1;
            let hit = RankedHit {
                score,
                time,
                fact_id,
                address,
            };
            if ranked.hits.len() < limit {
                ranked.hits.push(Reverse(hit));
            } else if let Some(mut worst) = ranked.hits.peek_mut() {
                if hit > worst.0 {
                    *worst = Reverse(hit);
                }
            }
        }
    }
    Ok(ranked)
}

fn print_search_human(conn: &Connection, results: &[SearchResult]) {
    if results.is_empty() {
        println!("No results.");
        return;
    }

    let headers = [
        "Score", "Session", "Engine", "Turn", "Type", "Time", "Snippet",
    ];
    let rows: Vec<Vec<String>> = results
        .iter()
        .map(|row| {
            vec![
                format!("{:.2}", row.score),
                crate::db::queries::display_id_for_session(conn, &row.engine, &row.session_id)
                    .unwrap_or_else(|_| row.session_id.chars().take(8).collect::<String>()),
                row.engine.clone(),
                row.turn.to_string(),
                row.fact_type.clone(),
                format_timestamp(&row.ts),
                truncate_chars(&row.snippet, 120),
            ]
        })
        .collect();
    print_table(&headers, &rows);
}

/// Enrich search results with session_type and parent_id from the sessions table.
fn enrich_session_metadata(conn: &Connection, results: &mut [SearchResult]) {
    // Collect unique session IDs to batch-query
    let session_ids: HashSet<String> = results.iter().map(|r| r.session_id.clone()).collect();
    let mut metadata = std::collections::HashMap::new();

    for sid in &session_ids {
        if let Ok(Some(row)) = crate::db::queries::get_session(conn, sid) {
            // A handoff may have changed independently of this session's
            // indexed facts. Always prefer its current SQLite headline.
            let headline = conn
                .query_row(
                    "SELECT COALESCE((SELECT headline FROM handoffs WHERE session_id=?1),'')",
                    [sid],
                    |row| row.get::<_, String>(0),
                )
                .ok();
            metadata.insert(sid.clone(), (row.session_type, row.parent_id, headline));
        }
    }

    for result in results.iter_mut() {
        if let Some((session_type, parent_id, headline)) = metadata.get(&result.session_id) {
            if let Some(headline) = headline {
                result.session_headline.clone_from(headline);
            }
            result.session_type = session_type.clone();
            result.parent_id = parent_id.clone();
        }
    }
}

fn parse_since_bound(value: &str) -> Result<DateTime<Utc>, GaalError> {
    if let Some(bound) = parse_relative_duration(value) {
        return Ok(bound);
    }

    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Ok(parsed.with_timezone(&Utc));
    }

    if let Ok(parsed) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let Some(naive) = parsed.and_hms_opt(0, 0, 0) else {
            return Err(GaalError::ParseError(format!(
                "invalid since value: {value}"
            )));
        };
        return Ok(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
    }

    Err(GaalError::ParseError(format!(
        "invalid since value `{value}`; expected 30d/12h, RFC3339, or YYYY-MM-DD"
    )))
}

fn parse_relative_duration(value: &str) -> Option<DateTime<Utc>> {
    let unit = value.chars().last()?;
    let number = value.get(..value.len().saturating_sub(1))?;
    let amount = number.parse::<i64>().ok()?;
    if amount < 0 {
        return None;
    }
    let now = Utc::now();
    let delta = match unit {
        's' => chrono::TimeDelta::try_seconds(amount)?,
        'h' => chrono::TimeDelta::try_hours(amount)?,
        'd' => chrono::TimeDelta::try_days(amount)?,
        'w' => chrono::TimeDelta::try_weeks(amount)?,
        _ => return None,
    };
    now.checked_sub_signed(delta)
}

fn session_ids_for_cwd(conn: &Connection, cwd: &str) -> Result<HashSet<String>, GaalError> {
    let pattern = format!("%{cwd}%");
    let mut stmt = conn
        .prepare(
            r#"
            SELECT id
            FROM sessions
            WHERE cwd LIKE :pattern
            "#,
        )
        .map_err(GaalError::from)?;
    let mut rows = stmt
        .query(named_params! { ":pattern": pattern.as_str() })
        .map_err(GaalError::from)?;

    let mut out = HashSet::new();
    while let Some(row) = rows.next().map_err(GaalError::from)? {
        let session_id: String = row.get(0).map_err(GaalError::from)?;
        out.insert(session_id);
    }
    Ok(out)
}

fn tantivy_path() -> PathBuf {
    gaal_home().join("tantivy")
}

const SEARCH_GENERATION: &str = "gaal-search-v2";

fn upgraded_path() -> PathBuf {
    gaal_home().join("tantivy-v2")
}

/// Backfill also repairs a missing, legacy or interrupted search generation
/// when the SQLite rows themselves have not changed.
pub fn needs_rebuild() -> bool {
    !matches!(open_existing_index(), Ok((_, true)))
}

fn incompatible_index(path: &Path) -> GaalError {
    GaalError::Internal(format!(
        "incompatible search data at {}. Index left untouched",
        path.display()
    ))
}

/// A sibling becomes authoritative only once its first commit is visible.
/// The boolean selects numeric fast fields versus stored legacy timestamps.
fn open_existing_index() -> Result<(Index, bool), GaalError> {
    let schema = build_schema();
    let sibling = upgraded_path();
    let primary = tantivy_path();
    for path in [&sibling, &primary] {
        if !path.join("meta.json").exists() {
            continue;
        }
        let index = Index::open_in_dir(path).map_err(map_tantivy_err)?;
        let meta = index.load_metas().map_err(map_tantivy_err)?;
        if meta.schema == schema {
            if meta.payload.as_deref() == Some(SEARCH_GENERATION) {
                return Ok((index, true));
            }
            // Creating an index also creates an empty, uncommitted meta.json.
            if meta.segments.is_empty() && meta.opstamp == 0 {
                continue;
            }
        }
        if path == &sibling {
            return Err(incompatible_index(path));
        }
        return Ok((index, false));
    }
    Err(GaalError::NoIndex)
}

fn open_or_create_index() -> Result<Index, GaalError> {
    let primary = tantivy_path();
    let sibling = upgraded_path();
    let schema = build_schema();
    // New homes can keep the original path. A legacy, damaged or unknown
    // primary is preserved in place, even if its metadata cannot be read.
    if !sibling.exists() && primary.join("meta.json").exists() {
        if let Ok(index) = Index::open_in_dir(&primary) {
            if index.schema() == schema {
                return Ok(index);
            }
        }
    }
    let path = if sibling.exists() || (primary.exists() && fs::read_dir(&primary)?.next().is_some())
    {
        sibling
    } else {
        primary
    };
    fs::create_dir_all(&path)?;
    if path.join("meta.json").exists() {
        let index = Index::open_in_dir(&path).map_err(map_tantivy_err)?;
        if index.schema() != schema {
            return Err(incompatible_index(&path));
        }
        return Ok(index);
    }
    if fs::read_dir(&path)?.next().is_some() {
        return Err(incompatible_index(&path));
    }
    Index::create_in_dir(&path, schema).map_err(map_tantivy_err)
}

fn build_schema() -> Schema {
    let mut builder = SchemaBuilder::new();
    builder.add_text_field("session_id", STRING | STORED);
    builder.add_text_field("engine", STRING | STORED);
    builder.add_u64_field("turn", INDEXED | STORED);
    builder.add_text_field("fact_type", STRING | STORED);
    builder.add_text_field("subject", TEXT | STORED);
    builder.add_text_field("detail", TEXT | STORED);
    builder.add_text_field("ts", STRING | STORED);
    builder.add_text_field("session_headline", TEXT | STORED);
    // Keep original text for display and date comparisons at full precision
    // in UTC. Fast fields avoid loading stored text for every candidate.
    builder.add_i64_field("utc_seconds", FAST);
    builder.add_u64_field("utc_nanos", FAST);
    builder.add_i64_field("fact_id", FAST);
    builder.build()
}

fn resolve_fields(schema: &Schema) -> Result<SearchIndexFields, GaalError> {
    let field = |name: &str| {
        schema.get_field(name).map_err(|_| {
            GaalError::Internal(format!(
                "missing search field {name}. Run gaal index backfill to rebuild from SQLite"
            ))
        })
    };
    Ok(SearchIndexFields {
        session_id: field("session_id")?,
        engine: field("engine")?,
        turn: field("turn")?,
        fact_type: field("fact_type")?,
        subject: field("subject")?,
        detail: field("detail")?,
        ts: field("ts")?,
        session_headline: field("session_headline")?,
    })
}

fn doc_text(doc: &TantivyDocument, field: Field) -> Option<String> {
    doc.get_first(field)
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
}

fn doc_u64(doc: &TantivyDocument, field: Field) -> Option<u64> {
    doc.get_first(field).and_then(|value| value.as_u64())
}

fn map_tantivy_err(err: tantivy::TantivyError) -> GaalError {
    GaalError::Other(anyhow!(err))
}

fn turn_to_u64(value: Option<i64>) -> u64 {
    value.and_then(|turn| u64::try_from(turn).ok()).unwrap_or(0)
}

fn snippet_chars(context: usize) -> usize {
    120usize.saturating_add(context.saturating_mul(80))
}

fn truncate_chars(input: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let mut out = input.chars().take(limit).collect::<String>();
    if input.chars().count() > limit {
        out.push_str("...");
    }
    out
}

/// Strip HTML tags and decode common HTML entities from a snippet.
fn strip_html(input: &str) -> String {
    // Remove HTML tags (e.g., <b>, </b>)
    let mut result = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => result.push(ch),
            _ => {}
        }
    }
    // Decode common HTML entities
    result
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
}
