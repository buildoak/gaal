CREATE TABLE IF NOT EXISTS sessions (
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

CREATE TABLE IF NOT EXISTS facts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    ts TEXT NOT NULL,
    turn_number INTEGER,
    fact_type TEXT NOT NULL CHECK(fact_type IN (
        'file_read', 'file_write', 'command', 'error',
        'git_op', 'user_prompt', 'assistant_reply', 'task_spawn'
    )),
    subject TEXT,
    detail TEXT,
    exit_code INTEGER,
    success INTEGER
);

-- A turn can exist without a visible user prompt or shell command.
CREATE TABLE IF NOT EXISTS codex_turns (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    turn_id TEXT NOT NULL,
    ts TEXT,
    model TEXT,
    effort TEXT,
    PRIMARY KEY (session_id, turn_id)
);

-- Optional Codex-native evidence. Keep the existing facts table layout compatible
-- with older indexes. A command and its derived git/error facts share one owner.
CREATE TABLE IF NOT EXISTS command_executions (
    fact_id INTEGER PRIMARY KEY REFERENCES facts(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    thread_id TEXT NOT NULL,
    execution_id TEXT NOT NULL,
    turn_id TEXT,
    model TEXT,
    effort TEXT,
    cwd TEXT,
    status TEXT NOT NULL,
    duration_ms INTEGER,
    UNIQUE(session_id, thread_id, execution_id)
);

CREATE TABLE IF NOT EXISTS handoffs (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    headline TEXT,
    projects TEXT,
    keywords TEXT,
    substance INTEGER DEFAULT 0,
    duration_minutes INTEGER DEFAULT 0,
    generated_at TEXT,
    generated_by TEXT,
    content_path TEXT
);

CREATE TABLE IF NOT EXISTS handoff_coverage (
    session_id TEXT PRIMARY KEY REFERENCES handoffs(session_id) ON DELETE CASCADE,
    generated_at TEXT NOT NULL,
    snapshot TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session_tags (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    tag TEXT NOT NULL,
    PRIMARY KEY (session_id, tag)
);

CREATE TABLE IF NOT EXISTS session_aliases (
    alias TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    engine TEXT NOT NULL CHECK(engine IN ('claude', 'codex', 'gemini', 'agy', 'hermes', 'grok')),
    scheme TEXT NOT NULL,
    counter INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    UNIQUE(session_id, engine, scheme)
);

CREATE TABLE IF NOT EXISTS source_artifacts (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    visibility TEXT NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    mtime_unix INTEGER,
    fingerprint INTEGER NOT NULL DEFAULT 0,
    parse_status TEXT NOT NULL,
    visible_count INTEGER NOT NULL DEFAULT 0,
    private_count INTEGER NOT NULL DEFAULT 0,
    redacted_count INTEGER NOT NULL DEFAULT 0,
    unknown_count INTEGER NOT NULL DEFAULT 0,
    malformed_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (session_id, role, rel_path)
);

CREATE TABLE IF NOT EXISTS grok_session_meta (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    agent_name TEXT,
    chat_format_version INTEGER,
    current_model_id TEXT,
    reasoning_effort TEXT,
    sandbox_profile TEXT,
    source_schema_version TEXT,
    visibility_policy_version TEXT
);

CREATE TABLE IF NOT EXISTS parser_observations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    parser TEXT NOT NULL,
    severity TEXT NOT NULL,
    kind TEXT NOT NULL,
    message TEXT NOT NULL,
    source_role TEXT,
    source_ref TEXT,
    count INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_facts_session_ts ON facts(session_id, ts);
CREATE INDEX IF NOT EXISTS idx_facts_type_ts ON facts(fact_type, ts);
-- A transcript can ask for the first prompt of hundreds of children.
-- Keep both equality columns so even a new database without statistics
-- favors this lookup over scanning every prompt for each child.
CREATE INDEX IF NOT EXISTS idx_facts_session_prompt
    ON facts(session_id, fact_type, turn_number, ts)
    WHERE fact_type = 'user_prompt';
CREATE INDEX IF NOT EXISTS idx_facts_subject ON facts(subject);
CREATE INDEX IF NOT EXISTS idx_sessions_jsonl_path ON sessions(jsonl_path);
CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_id);
CREATE INDEX IF NOT EXISTS idx_sessions_started ON sessions(started_at);
CREATE INDEX IF NOT EXISTS idx_sessions_cwd ON sessions(cwd);
CREATE INDEX IF NOT EXISTS idx_sessions_engine ON sessions(engine);
CREATE INDEX IF NOT EXISTS idx_sessions_type ON sessions(session_type);
CREATE INDEX IF NOT EXISTS idx_sessions_subagent_type ON sessions(subagent_type);
CREATE INDEX IF NOT EXISTS idx_handoffs_substance ON handoffs(substance);
CREATE INDEX IF NOT EXISTS idx_tags_tag ON session_tags(tag);
CREATE INDEX IF NOT EXISTS idx_session_aliases_session ON session_aliases(session_id);
CREATE INDEX IF NOT EXISTS idx_session_aliases_engine ON session_aliases(engine);
CREATE INDEX IF NOT EXISTS idx_source_artifacts_session ON source_artifacts(session_id);
CREATE INDEX IF NOT EXISTS idx_parser_observations_session ON parser_observations(session_id);
