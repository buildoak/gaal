#![allow(clippy::items_after_test_module)]

use std::path::PathBuf;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::config::gaal_home;
use crate::error::GaalError;

/// Embedded SQLite schema DDL.
pub const DB_SCHEMA: &str = include_str!("schema.sql");

/// Initialize the SQLite database schema and runtime pragmas.
pub fn init_db(conn: &Connection) -> Result<(), GaalError> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;
        PRAGMA busy_timeout = 30000;
        "#,
    )
    .map_err(map_db_err)?;

    conn.busy_timeout(Duration::from_millis(30_000))
        .map_err(map_db_err)?;

    migrate_sessions_engine_check(conn)?;
    migrate_session_aliases_engine_check(conn)?;

    // Gate the migration behind a column-existence check so we don't attempt
    // ALTER TABLE (which requires a write lock) on every startup.
    let has_session_type: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name='session_type'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);

    if !has_session_type {
        conn.execute_batch(
            "ALTER TABLE sessions ADD COLUMN session_type TEXT DEFAULT 'standalone';",
        )
        .ok();
    }

    let has_peak_context: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name='peak_context'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);

    if !has_peak_context {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN peak_context INTEGER DEFAULT 0;")
            .ok();
    }

    // Token accounting columns: cache_read_tokens, cache_creation_tokens, reasoning_tokens.
    for col in [
        "cache_read_tokens",
        "cache_creation_tokens",
        "reasoning_tokens",
    ] {
        let has_col: bool = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name='{col}'"),
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false);
        if !has_col {
            conn.execute_batch(&format!(
                "ALTER TABLE sessions ADD COLUMN {col} INTEGER DEFAULT 0;"
            ))
            .ok();
        }
    }

    // subagent_type column for tracking Agent tool_use subagent_type field.
    let has_subagent_type: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name='subagent_type'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);
    if !has_subagent_type {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN subagent_type TEXT;")
            .ok();
    }

    let has_gemini_summary: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name='gemini_summary'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);
    if !has_gemini_summary {
        conn.execute_batch("ALTER TABLE sessions ADD COLUMN gemini_summary TEXT;")
            .ok();
    }

    conn.execute_batch(DB_SCHEMA).map_err(map_db_err)?;
    crate::db::queries::backfill_hermes_aliases(conn)?;
    crate::db::queries::backfill_grok_aliases(conn)?;
    Ok(())
}

fn migrate_sessions_engine_check(conn: &Connection) -> Result<(), GaalError> {
    if !table_exists(conn, "sessions")? {
        return Ok(());
    }

    if sessions_accept_all_known_engines(conn)? {
        return Ok(());
    }

    let existing_columns = session_columns(conn)?;
    let copy_columns: Vec<&str> = SESSION_COLUMNS
        .iter()
        .copied()
        .filter(|column| existing_columns.iter().any(|existing| existing == column))
        .collect();
    let column_list = copy_columns.join(", ");

    conn.execute_batch("PRAGMA foreign_keys = OFF;")
        .map_err(map_db_err)?;

    let migration_result = (|| {
        conn.execute_batch(SESSIONS_TABLE_WITH_ALL_ENGINES)
            .map_err(map_db_err)?;

        if !column_list.is_empty() {
            conn.execute(
                &format!(
                    "INSERT INTO sessions_new ({column_list}) SELECT {column_list} FROM sessions"
                ),
                [],
            )
            .map_err(map_db_err)?;
        }

        conn.execute_batch(
            r#"
            DROP TABLE sessions;
            ALTER TABLE sessions_new RENAME TO sessions;
            "#,
        )
        .map_err(map_db_err)?;
        Ok(())
    })();

    let reenable_fk_result = conn.execute_batch("PRAGMA foreign_keys = ON;");
    if let Err(err) = reenable_fk_result {
        return Err(map_db_err(err));
    }

    migration_result
}

fn migrate_session_aliases_engine_check(conn: &Connection) -> Result<(), GaalError> {
    if !table_exists(conn, "session_aliases")? {
        return Ok(());
    }

    if session_aliases_accept_all_known_engines(conn)? {
        return Ok(());
    }

    conn.execute_batch("PRAGMA foreign_keys = OFF;")
        .map_err(map_db_err)?;

    let migration_result = (|| {
        conn.execute_batch(SESSION_ALIASES_TABLE_WITH_ALL_ENGINES)
            .map_err(map_db_err)?;
        conn.execute(
            r#"
            INSERT INTO session_aliases_new (alias, session_id, engine, scheme, counter, created_at)
            SELECT alias, session_id, engine, scheme, counter, created_at FROM session_aliases
            "#,
            [],
        )
        .map_err(map_db_err)?;
        conn.execute_batch(
            r#"
            DROP TABLE session_aliases;
            ALTER TABLE session_aliases_new RENAME TO session_aliases;
            "#,
        )
        .map_err(map_db_err)?;
        Ok(())
    })();

    let reenable_fk_result = conn.execute_batch("PRAGMA foreign_keys = ON;");
    if let Err(err) = reenable_fk_result {
        return Err(map_db_err(err));
    }

    migration_result
}

fn sessions_accept_all_known_engines(conn: &Connection) -> Result<bool, GaalError> {
    for engine in KNOWN_ENGINES {
        let probe_id = format!("__gaal_{engine}_probe__");
        let inserted = conn
            .execute(
                "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES (?1, ?2, '1970-01-01T00:00:00Z', '__probe__')",
                (&probe_id, engine),
            )
            .is_ok();
        if inserted {
            conn.execute("DELETE FROM sessions WHERE id = ?1", [&probe_id])
                .ok();
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

fn session_aliases_accept_all_known_engines(conn: &Connection) -> Result<bool, GaalError> {
    let probe_session_id = "__gaal_alias_engine_probe_session__";
    let inserted_session = conn
        .execute(
            "INSERT OR IGNORE INTO sessions (id, engine, started_at, jsonl_path) VALUES (?1, 'claude', '1970-01-01T00:00:00Z', '__probe__')",
            [probe_session_id],
        )
        .is_ok();
    if !inserted_session {
        return Ok(false);
    }

    for engine in KNOWN_ENGINES {
        let alias = format!("__gaal_{engine}_alias_probe__");
        let inserted = conn
            .execute(
                "INSERT INTO session_aliases (alias, session_id, engine, scheme, counter, created_at) VALUES (?1, ?2, ?3, '__probe__', 0, 0)",
                (&alias, probe_session_id, engine),
            )
            .is_ok();
        if inserted {
            conn.execute("DELETE FROM session_aliases WHERE alias = ?1", [&alias])
                .ok();
            continue;
        }
        conn.execute(
            "DELETE FROM sessions WHERE id = ?1 AND jsonl_path = '__probe__'",
            [probe_session_id],
        )
        .ok();
        return Ok(false);
    }

    conn.execute(
        "DELETE FROM sessions WHERE id = ?1 AND jsonl_path = '__probe__'",
        [probe_session_id],
    )
    .ok();
    Ok(true)
}

fn table_exists(conn: &Connection, table_name: &str) -> Result<bool, GaalError> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [table_name],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .map_err(map_db_err)
}

fn grok_read_schema_needs_migration(conn: &Connection) -> Result<bool, GaalError> {
    for table_name in [
        "source_artifacts",
        "grok_session_meta",
        "parser_observations",
    ] {
        if !table_exists(conn, table_name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn session_columns(conn: &Connection) -> Result<Vec<String>, GaalError> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info('sessions') ORDER BY cid")
        .map_err(map_db_err)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(map_db_err)?;

    let mut columns = Vec::new();
    for row in rows {
        columns.push(row.map_err(map_db_err)?);
    }
    Ok(columns)
}

const SESSION_COLUMNS: &[&str] = &[
    "id",
    "engine",
    "model",
    "cwd",
    "started_at",
    "ended_at",
    "exit_signal",
    "last_event_at",
    "parent_id",
    "session_type",
    "jsonl_path",
    "total_input_tokens",
    "total_output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "reasoning_tokens",
    "total_tools",
    "total_turns",
    "peak_context",
    "last_indexed_offset",
    "subagent_type",
    "gemini_summary",
];

const KNOWN_ENGINES: &[&str] = &["claude", "codex", "gemini", "agy", "hermes", "grok"];

const SESSIONS_TABLE_WITH_ALL_ENGINES: &str = r#"
CREATE TABLE sessions_new (
    id TEXT PRIMARY KEY,
    engine TEXT NOT NULL CHECK(engine IN ('claude', 'codex', 'gemini', 'agy', 'hermes', 'grok')),
    model TEXT,
    cwd TEXT,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    exit_signal TEXT,
    last_event_at TEXT,
    parent_id TEXT REFERENCES sessions(id),
    session_type TEXT DEFAULT 'standalone' CHECK(session_type IN ('standalone', 'coordinator', 'subagent')),
    jsonl_path TEXT NOT NULL,
    total_input_tokens INTEGER DEFAULT 0,
    total_output_tokens INTEGER DEFAULT 0,
    cache_read_tokens INTEGER DEFAULT 0,
    cache_creation_tokens INTEGER DEFAULT 0,
    reasoning_tokens INTEGER DEFAULT 0,
    total_tools INTEGER DEFAULT 0,
    total_turns INTEGER DEFAULT 0,
    peak_context INTEGER DEFAULT 0,
    last_indexed_offset INTEGER DEFAULT 0,
    subagent_type TEXT,
    gemini_summary TEXT
);
"#;

const SESSION_ALIASES_TABLE_WITH_ALL_ENGINES: &str = r#"
CREATE TABLE session_aliases_new (
    alias TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    engine TEXT NOT NULL CHECK(engine IN ('claude', 'codex', 'gemini', 'agy', 'hermes', 'grok')),
    scheme TEXT NOT NULL,
    counter INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    UNIQUE(session_id, engine, scheme)
);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_sessions_check_constraint_to_allow_gemini_hermes_agy_and_grok() {
        let conn = Connection::open_in_memory().expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                engine TEXT NOT NULL CHECK(engine IN ('claude', 'codex')),
                model TEXT,
                cwd TEXT,
                started_at TEXT NOT NULL,
                ended_at TEXT,
                exit_signal TEXT,
                last_event_at TEXT,
                parent_id TEXT REFERENCES sessions(id),
                jsonl_path TEXT NOT NULL
            );
            CREATE TABLE facts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                ts TEXT NOT NULL,
                turn_number INTEGER,
                fact_type TEXT NOT NULL,
                subject TEXT,
                detail TEXT,
                exit_code INTEGER,
                success INTEGER
            );
            INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('sess-1', 'claude', '2026-01-01T00:00:00Z', '/tmp/sess-1');
            INSERT INTO facts (session_id, ts, fact_type) VALUES ('sess-1', '2026-01-01T00:00:00Z', 'user_prompt');
            "#,
        )
        .expect("seed old schema");

        init_db(&conn).expect("migrate schema");

        conn.execute(
            "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('sess-2', 'gemini', '2026-01-02T00:00:00Z', '/tmp/sess-2')",
            [],
        )
        .expect("insert gemini session");
        conn.execute(
            "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('sess-3', 'hermes', '2026-01-03T00:00:00Z', '/tmp/state.db')",
            [],
        )
        .expect("insert hermes session");
        conn.execute(
            "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('sess-4', 'agy', '2026-01-04T00:00:00Z', '/tmp/agy.jsonl')",
            [],
        )
        .expect("insert agy session");
        conn.execute(
            "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('019f46d3-0000-7000-8000-000000000001', 'grok', '2026-01-05T00:00:00Z', '/tmp/grok-session')",
            [],
        )
        .expect("insert grok session");

        let fact_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM facts WHERE session_id = 'sess-1'",
                [],
                |row| row.get(0),
            )
            .expect("count facts");
        assert_eq!(fact_count, 1);
    }

    #[test]
    fn migrates_sessions_check_constraint_from_hermes_schema_to_allow_agy_and_grok() {
        let conn = Connection::open_in_memory().expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                engine TEXT NOT NULL CHECK(engine IN ('claude', 'codex', 'gemini', 'hermes')),
                model TEXT,
                cwd TEXT,
                started_at TEXT NOT NULL,
                ended_at TEXT,
                exit_signal TEXT,
                last_event_at TEXT,
                parent_id TEXT REFERENCES sessions(id),
                session_type TEXT DEFAULT 'standalone',
                jsonl_path TEXT NOT NULL,
                total_input_tokens INTEGER DEFAULT 0,
                total_output_tokens INTEGER DEFAULT 0,
                cache_read_tokens INTEGER DEFAULT 0,
                cache_creation_tokens INTEGER DEFAULT 0,
                reasoning_tokens INTEGER DEFAULT 0,
                total_tools INTEGER DEFAULT 0,
                total_turns INTEGER DEFAULT 0,
                peak_context INTEGER DEFAULT 0,
                last_indexed_offset INTEGER DEFAULT 0,
                subagent_type TEXT,
                gemini_summary TEXT
            );
            INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('sess-hermes', 'hermes', '2026-01-03T00:00:00Z', '/tmp/state.db');
            "#,
        )
        .expect("seed hermes schema");

        init_db(&conn).expect("migrate schema");

        conn.execute(
            "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('sess-agy', 'agy', '2026-01-04T00:00:00Z', '/tmp/agy.jsonl')",
            [],
        )
        .expect("insert agy session");
        conn.execute(
            "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('019f46d3-0000-7000-8000-000000000002', 'grok', '2026-01-05T00:00:00Z', '/tmp/grok-session')",
            [],
        )
        .expect("insert grok session");

        let hermes_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'sess-hermes' AND engine = 'hermes'",
                [],
                |row| row.get(0),
            )
            .expect("count hermes rows");
        assert_eq!(hermes_count, 1);

        let alias_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_aliases WHERE session_id = 'sess-hermes' AND engine = 'hermes'",
                [],
                |row| row.get(0),
            )
            .expect("count hermes aliases");
        assert_eq!(alias_count, 1);
    }

    #[test]
    fn migrates_session_aliases_check_constraint_to_allow_grok() {
        let conn = Connection::open_in_memory().expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                engine TEXT NOT NULL CHECK(engine IN ('claude', 'codex', 'gemini', 'agy', 'hermes')),
                started_at TEXT NOT NULL,
                jsonl_path TEXT NOT NULL
            );
            CREATE TABLE session_aliases (
                alias TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                engine TEXT NOT NULL CHECK(engine IN ('claude', 'codex', 'gemini', 'agy', 'hermes')),
                scheme TEXT NOT NULL,
                counter INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                UNIQUE(session_id, engine, scheme)
            );
            INSERT INTO sessions (id, engine, started_at, jsonl_path)
            VALUES ('sess-hermes', 'hermes', '2026-01-03T00:00:00Z', '/tmp/state.db');
            INSERT INTO session_aliases (alias, session_id, engine, scheme, counter, created_at)
            VALUES ('abcdefgh', 'sess-hermes', 'hermes', 'hermes-v1', 0, 0);
            "#,
        )
        .expect("seed old alias schema");

        init_db(&conn).expect("migrate schema");

        conn.execute(
            "INSERT INTO sessions (id, engine, started_at, jsonl_path) VALUES ('019f46d3-0000-7000-8000-000000000003', 'grok', '2026-01-05T00:00:00Z', '/tmp/grok-session')",
            [],
        )
        .expect("insert grok session");
        conn.execute(
            r#"
            INSERT INTO session_aliases (alias, session_id, engine, scheme, counter, created_at)
            VALUES ('019f46d3-0000-7000-8000-000000000003', '019f46d3-0000-7000-8000-000000000003', 'grok', 'grok-full-id', 0, 0)
            "#,
            [],
        )
        .expect("insert grok alias");

        let hermes_alias_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_aliases WHERE alias = 'abcdefgh' AND session_id = 'sess-hermes'",
                [],
                |row| row.get(0),
            )
            .expect("count hermes aliases");
        assert_eq!(hermes_alias_count, 1);
    }

    #[test]
    fn detects_and_migrates_pre_grok_read_schema_without_grok_rows() {
        let conn = Connection::open_in_memory().expect("open db");
        init_db(&conn).expect("initialize current schema");
        conn.execute_batch(
            r#"
            DROP TABLE parser_observations;
            DROP TABLE grok_session_meta;
            DROP TABLE source_artifacts;
            "#,
        )
        .expect("simulate pre-Grok production schema");

        assert!(grok_read_schema_needs_migration(&conn).expect("check old read schema"));

        init_db(&conn).expect("migrate missing Grok read schema");

        assert!(!grok_read_schema_needs_migration(&conn).expect("check migrated read schema"));
        let diagnostic = crate::db::queries::get_grok_diagnostic_summary(&conn)
            .expect("index status Grok diagnostic query");
        assert_eq!(diagnostic.sessions_with_artifacts, 0);
        assert_eq!(diagnostic.source_artifacts, 0);
        assert_eq!(diagnostic.parser_observations, 0);
    }
}

/// Return the default SQLite index path (`~/.gaal/index.db`).
pub fn db_path() -> PathBuf {
    gaal_home().join("index.db")
}

/// Open the default SQLite database, creating directories and schema as needed.
///
/// This is for **write commands** (index, handoff, tag).  It runs DDL
/// migrations and uses a 30-second busy timeout.
pub fn open_db() -> Result<Connection, GaalError> {
    let home = gaal_home();
    std::fs::create_dir_all(&home).map_err(GaalError::Io)?;

    let path = db_path();
    let conn = Connection::open(&path).map_err(|e| {
        let mut msg = format!("Failed to open database at {}: {e}", path.display());
        if e.to_string().contains("unable to open database file") {
            msg.push_str(". Ensure ~/.gaal/index.db is accessible. In sandboxed environments, add --allow-read ~/.gaal/ to your sandbox flags.");
        }
        GaalError::Internal(msg)
    })?;
    init_db(&conn)?;
    // Guard: ensure no phantom transaction survives init_db (can happen when
    // schema is already migrated and ALTER TABLE is swallowed by .ok()).
    if !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK;").ok();
    }
    Ok(conn)
}

/// Unlike the general read-mostly connection, previews and recall must not
/// initialize an index or perform an opportunistic migration.
pub(crate) fn open_existing_db_strict() -> Result<Connection, GaalError> {
    let path = db_path();
    if !path.try_exists()? {
        return Err(GaalError::NoIndex);
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Like an ordinary empty index for planning and lookup, without creating it on disk.
pub fn open_preview_db() -> Result<Connection, GaalError> {
    match open_existing_db_strict() {
        Err(GaalError::NoIndex) => {
            let conn = Connection::open_in_memory()?;
            init_db(&conn)?;
            Ok(conn)
        }
        result => result,
    }
}

/// Open the default SQLite database in **read-mostly** mode.
///
/// No DDL is executed on the fast path. If the existing database predates a
/// required schema surface for read commands, this falls back to `open_db()` so
/// the one-time migration/backfill runs before returning a usable connection.
/// Uses a 5-second busy timeout which is sufficient for read queries
/// even under concurrent write load with WAL mode.
pub fn open_db_readonly() -> Result<Connection, GaalError> {
    let path = db_path();
    if !path.exists() {
        // DB hasn't been created yet; fall back to the write path which
        // will create the schema.
        return open_db();
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&path, flags).map_err(|e| {
        let mut msg = format!("Failed to open database at {}: {e}", path.display());
        if e.to_string().contains("unable to open database file") {
            msg.push_str(". Ensure ~/.gaal/index.db is accessible. In sandboxed environments, add --allow-read ~/.gaal/ to your sandbox flags.");
        }
        GaalError::Internal(msg)
    })?;

    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA busy_timeout = 5000;
        "#,
    )
    .map_err(map_db_err)?;

    conn.busy_timeout(Duration::from_millis(5_000))
        .map_err(map_db_err)?;

    if grok_read_schema_needs_migration(&conn)?
        || crate::db::queries::hermes_alias_registry_needs_migration(&conn)?
        || crate::db::queries::grok_alias_registry_needs_migration(&conn)?
    {
        drop(conn);
        return open_db();
    }

    Ok(conn)
}

fn map_db_err(err: rusqlite::Error) -> GaalError {
    GaalError::Db(err)
}
