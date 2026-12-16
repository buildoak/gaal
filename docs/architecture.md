# Architecture

## High-Level Design

`gaal` is intentionally not a process monitor. It reads artifacts, indexes them, and answers questions about completed or in-progress sessions based on what is on disk.

Key components:

- Parser: six-engine Claude/Codex/Gemini/Agy/Hermes/Grok session parsing
- SQLite: canonical structured store for sessions, facts, handoffs, and tags
- Tantivy: full-text search over indexed facts
- Markdown renderer: transcript generation
- Salt-based discovery: self-identification

## Module Structure

```text
src/
  main.rs              CLI entry point (clap derive)
  lib.rs               Crate root, re-exports
  config.rs            Config loading (~/.gaal/config.toml)
  error.rs             AX-compliant error types with format_human()
  util.rs              Shared utilities

  commands/            One file per command
    ls.rs              Fleet view over indexed sessions
    inspect.rs         Session detail view
    activity.rs        Source-backed activity slices across time windows
    who.rs             Inverted attribution queries
    search.rs          BM25 full-text search via Tantivy
    recall.rs          Ranked handoff retrieval for session continuity
    resolve.rs         Full ID, unique prefix, registered alias, and latest resolution
    transcript.rs      Markdown transcript rendering
    handoff.rs         LLM-powered handoff generation (create-handoff)
    salt.rs            Unique token generation for self-identification
    find.rs            source discovery by salt token (find-salt)
    index/             Index maintenance (module directory)
      mod.rs           backfill, reindex, prune, status
      recover_orphans.rs  Orphaned subagent recovery
    tag.rs             Tag management
    runtime.rs         Shared command runtime (DB handle, config, output mode)
    mod.rs             Module declarations

  parser/              Six-engine session parsing
    claude.rs          Claude session JSONL parser
    codex.rs           Codex session JSONL parser
    gemini.rs          Gemini CLI session JSON parser
    agy.rs             Antigravity CLI session JSONL parser
    hermes.rs          Hermes Agent SQLite session parser
    grok.rs            Grok Build multi-file session parser
    facts.rs           Unified fact extraction (tool counting, error dedup, peak context)
    common.rs          Shared parser types and utilities
    event.rs           Parsed event types
    types.rs           Parser type definitions
    mod.rs

  db/                  Persistence layer
    schema.rs          SQLite schema, autocommit guard, column migrations
    schema.sql         DDL statements
    queries.rs         All SQL queries
    mod.rs

  discovery/           Session source discovery on disk
    claude.rs          Claude project tree scanner (~/.claude/projects/)
    codex.rs           Codex session tree scanner (~/.codex/)
    gemini.rs          Gemini session scanner (~/.gemini/tmp/*/chats/)
    agy.rs             Antigravity session scanner (~/.gemini/antigravity-cli/brain/)
    hermes.rs          Hermes state DB scanner (~/.hermes/state.db)
    grok.rs            Grok session-directory scanner (${GROK_HOME:-~/.grok}/sessions/)
    discover.rs        Unified discovery orchestrator
    process.rs         Process-related utilities
    mod.rs

  model/               Domain types
    session.rs         SessionRow, SessionType
    fact.rs            FactRow, FactType
    handoff.rs         HandoffRow
    mod.rs

  output/              Formatting
    json.rs            JSON serialization for agent consumption
    human.rs           Human-readable tables and cards (-H mode)
    mod.rs

  render/              Markdown generation
    session_md.rs      JSONL events to markdown (frontmatter, turns, subagent summaries)
    mod.rs

  subagent/            Subagent support
    discovery.rs       Subagent JSONL file discovery (subagents/agent-*.jsonl)
    parent_parser.rs   Extract subagent metadata from parent toolUseResult blocks
    engine.rs          Subagent indexing engine
    mod.rs
```

## Data Flow

```text
engine source artifacts on disk
  -> discovery/
  -> parser/
  -> db/
  -> commands/
  -> output/ or render/
```

The indexing and query path is: engine source artifacts on disk -> discovery/
-> parser/ -> db/ -> commands/ -> output/ or render/. Today that means Claude
Code and Codex CLI JSONL, Gemini CLI JSON, Agy/Antigravity transcript JSONL,
Hermes SQLite, and Grok multi-file session directories.

Backfill indexes raw traces from supported local agent CLIs into SQLite session
rows plus normalized facts, then rebuilds Tantivy FTS from those facts when new
sessions are indexed. Optional markdown generation renders derived session
views under Gaal's data directory; the source traces remain the authority.

Supported source roots and formats:

| Engine | Discovery source | Indexed shape |
|--------|------------------|---------------|
| Claude Code | `~/.claude/projects/<project>/*.jsonl` | Parent JSONL sessions plus linked `subagents/agent-*.jsonl` where parent traces expose Agent metadata. |
| Codex CLI | `$CODEX_HOME/{sessions,archived_sessions}/**/rollout-*.jsonl[.zst]` (defaults to `~/.codex`) | Rollout JSONL sessions; child sessions link to parents only when `forked_from_id` or subagent source metadata is present. |
| Gemini CLI | `~/.gemini/tmp/*/chats/session-*.json` | Single JSON session files. |
| Agy / Antigravity CLI | `~/.gemini/antigravity-cli/brain/<uuid>/.system_generated/logs/transcript_full.jsonl`, falling back to `transcript.jsonl` | Transcript JSONL; SQLite/blob sidecars are not parsed. |
| Hermes Agent | `HERMES_STATE_DB`, `HERMES_HOME/state.db`, or `~/.hermes/state.db` | Logical sessions from the Hermes SQLite state DB. |
| Grok Build | `${GROK_HOME:-~/.grok}/sessions/<encoded-cwd>/<full-uuid>/` | One full-UUID session per directory; `updates.jsonl` is primary and `chat_history.jsonl` is fallback. |

Codex and Claude desktop/web UI histories are not supported unless they write
one of the local CLI trace shapes above. Subagent and lineage support is
evidence-bound: Gaal records relationships only when the source schema exposes
parent IDs, child files, or lifecycle events; it does not reconstruct complete
lineage from absence.

## Data Model

### Sessions Table

The `sessions` table is the canonical row per indexed session. Core fields:

- `id`
- `engine`
- `model`
- `cwd`
- `started_at`
- `ended_at`
- `last_event_at`
- `parent_id`
- `session_type`
- `jsonl_path`
- token totals
- `total_tools`
- `total_turns`
- `peak_context`
- `last_indexed_offset`

### Session Types

- `standalone`: normal session with no subagents
- `coordinator`: parent session that spawned subagents via the Agent or Task tool flow
- `subagent`: child session linked to a coordinator

### Facts Table

The `facts` table stores normalized activity used by inspect, attribution, and search. Fact types:

- `file_read`
- `file_write`
- `command`
- `error`
- `git_op`
- `user_prompt`
- `assistant_reply`
- `task_spawn`

### Handoffs Table

The `handoffs` table stores generated continuity artifacts. Core fields:

- `headline`
- `projects`
- `keywords`
- `substance`
- `duration_minutes`
- `generated_at`
- `generated_by`
- `content_path`

### Tags

Session tags live in `session_tags` and are managed through the `tag` command.

### Session Aliases

`session_aliases` stores durable short aliases that are not canonical session
IDs. Hermes uses this table for deterministic 8-character lowercase aliases
because first-8 prefixes collide on date-like native IDs. `sessions.id` remains
the full Hermes session ID; alias rows exist for lookup and registered artifact
filenames. Grok also keeps its full UUID canonical and registers a unique
last-eight dash-stripped UUID alias for lookup; its artifact ID remains the full
UUID.

### FTS Index

Tantivy indexes facts with these main fields:

- `session_id`
- `engine`
- `turn`
- `fact_type`
- `subject`
- `detail`
- `ts`
- `session_headline`

The search reader uses the last published snapshot. Upgrades build a sibling
`tantivy-v2` and publish after commit. A durable `search:pending` marker blocks
queries during incomplete refreshes. A normal backfill can finish that work.
Eligible timestamps and other predicates are applied before top-k retention.
`total` counts eligible facts across all matching documents.

## Two-Source Subagent Model

Subagent support is intentionally split across two sources:

1. DB-backed session metadata and indexed facts. This is the fast query surface for fleet views, inspect, who, recall, tags, and most session metadata.
2. Filesystem discovery of parent JSONL plus `subagents/agent-*.jsonl`. This is the detail store used to recover raw trace detail, render transcripts, and inspect subagent turn-by-turn behavior.

For Claude coordinator sessions:

- Parent JSONL `toolUseResult` blocks provide `agentId`, duration, total tokens, status, and prompt or description.
- Subagent JSONL files provide the full turn-by-turn trace and tool activity.

The path is deterministic:

`Parent JSONL -> toolUseResult.agentId -> {session_dir}/subagents/agent-{agentId}.jsonl`

This split exists because the database is optimized for fast structured queries, while the raw files remain the authoritative detail source for transcript rendering, salt discovery, and subagent trace recovery.

## Codex Conversation Records

The Codex parser accepts both legacy `event_msg/user_message` and
`event_msg/agent_message` records and modern `response_item/message` records.
Only user and assistant roles become conversation events. Readable text blocks
are joined in source order; assistant commentary and final answers are retained,
while analysis/reasoning channels, encrypted content, and unknown blocks are
excluded. Image-only user messages become `[Image]`; image payloads are never
serialized into prompts. Text accompanying an image remains the prompt.

Modern `internal_chat_message_metadata_passthrough.content_item_kinds` labels
separate actual user input from setup, per content block. Explicit `user.text`
wins even when the text quotes a setup wrapper. Without aligned labels, the
parser excludes whole known AGENTS, environment, and plugin setup wrappers;
misaligned payloads labelled entirely as setup are excluded as a whole. Arbitrary
XML and ordinary instructions remain user text.

A `response_item/agent_message` is a task prompt only when the associated
`inter_agent_communication_metadata.trigger_turn` is true. Reports without that
trigger do not invent user turns. Conversation mirrors in `item_completed` do not emit extra prompts.
Legacy/response mirrors are paired locally by role, text, and compatible IDs,
preserving the first record's timestamp. Same-source repeats and messages in
distinct turns remain distinct. `task_complete` suppresses only a repeat of the
latest assistant reply in the current turn and always emits its stop signal.
Incremental parsing scans the prefix to recover this state before emitting only
new records; inherited fork context is excluded before updating the state.

Modern `event_msg.item_completed` records also carry native command
executions, file changes and image views. Distinct execution IDs represent
distinct runs, even for identical command text. Reconcile mirrored command
events, keep native statuses and attribute each command to its own turn.
`codex_turns` holds per-turn context. `command_executions` augments facts
with available native provenance. Tool-call totals can differ from shell
execution counts. A wrapper can invoke multiple programs.

Each accepted source has a physical checkpoint. An unchanged source can be
skipped. Growing plain sources can replay from a verified task boundary.
Compressed or ambiguous history uses the full reader. Generation records
store separate evidence in `handoff_coverage`. Rebuilding indexed facts
does not regenerate a summary. Follow the [historical repair guide](codex-upgrade.md)
to bring older rows up to date.

## Codex Subagent Model

Codex subagents do not use Claude's `toolUseResult.agentId -> subagents/agent-*.jsonl`
layout. The child is its own top-level rollout JSONL under `~/.codex/sessions/...`, and the
parent-child relationship is reconstructed from metadata embedded in both the child and parent
session streams.

The child rollout is identified from its own `session_meta` record. Real Codex child sessions
carry both a canonical `forked_from_id` field and a richer `source.subagent` block:

```json
{
  "type": "session_meta",
  "payload": {
    "id": "019d261e-6e93-78d0-8f2c-29279b9e8252",
    "forked_from_id": "019d261d-dffa-7d21-b0df-5893b4ca9aaf",
    "source": {
      "subagent": {
        "thread_spawn": {
          "parent_thread_id": "019d261d-dffa-7d21-b0df-5893b4ca9aaf",
          "agent_role": "explorer",
          "agent_nickname": "Schrodinger"
        }
      }
    }
  }
}
```

The parent reference may come from `forked_from_id` or the nested spawn
metadata. Discovery handles the active and archived source roots. Child
history can include a copy of a parent's records. The shared ownership
filter considers thread identity, copied-prefix markers, child creation time,
nested metadata and task boundaries before emitting child events.

A short ID alone cannot establish parentage. The index checks the parent's
full native identity before linking it and promoting it to coordinator.
An unresolved link can be completed once the correct source appears,
regardless of discovery order.

This differs from Claude's Agent tool model. Claude coordinator sessions expose subagent metadata
through parent-side `toolUseResult` blocks, where `agentId` is the durable key and the subagent
trace lives at a deterministic child path:

`Parent JSONL -> toolUseResult.agentId -> {session_dir}/subagents/agent-{agentId}.jsonl`

Codex does not have that file layout or that identifier path. Instead:

- Child identity comes from the child's own `session_meta`, especially `forked_from_id`.
- Parent fleet metadata can come from native `SubAgentActivity` items or from
  `response_item` records containing `spawn_agent`, `wait_agent` and `close_agent`
  function calls and outputs.

In other words, Claude is parent-first for identity and summary metadata, while Codex is child-first
for identity and parent-assisted for summary metadata.

The Codex implementation therefore uses a two-source pattern specific to Codex:

1. Child `session_meta` in the child's own JSONL provides identity. This is where `id`,
   `forked_from_id`, `agent_role`, and `agent_nickname` originate.
2. Native parent items provide lifecycle state by child thread ID. When function-call history is present, it supplies additional evidence. `spawn_agent` yields the dispatched
   prompt and `agent_type`; `close_agent` yields terminal status; `wait_agent` records lifecycle
   progress even though it is not the primary identity source.

## Agy Engine Model

Agy is a native but experimental Gaal engine for Antigravity CLI traces. It
does not require agent-mux for discovery, indexing, search, transcript
rendering, or resolve.

Discovery scans:

`~/.gemini/antigravity-cli/brain/<uuid>/.system_generated/logs/transcript_full.jsonl`

If `transcript_full.jsonl` is absent, discovery falls back to `transcript.jsonl`
in the same logs directory. The indexed agy session ID is the first 8
characters of the brain UUID, matching Gemini-style short IDs. The full UUID is
not stored as the primary session ID; it remains recoverable from the source
path.

Copied agy transcripts are detected by JSONL record shape, not only by native
path. When a file is outside the brain directory, Gaal can still classify it as
agy and fall back to content ID fields for the 8-character session ID when those
fields exist.

Fact extraction separates planned calls from executed actions. Agy
`PLANNER_RESPONSE` tool calls help join intent to later results, but they are
not attribution facts by themselves. `who`, search, activity, and file/command
counts use executed agy records. Command success is tri-state: explicit
`success` or `exit_code` values win, and missing agy status is unknown rather
than success.

Runtime support for agy is advisory. It uses `created_at` timestamps and
executed action records to summarize recent activity; it is not a live process
truth source.

Optional agent-mux sidecar enrichment can fill model and missing cwd for agy
when matching dispatch metadata exists. Gaal does not depend on agent-mux for
native agy indexing or query workflows.

Current caveats:

- Gaal reads Antigravity transcript JSONL; it does not parse SQLite blobs for
  agy.
- Token/cost parity and SQLite/blob sidecars for agy are out of scope.
- Image generation is indexed and rendered through normalized tool facts and
  transcript evidence, not through image-file ingestion.

## Grok Engine Model

Grok is a native, experimental engine. Unfiltered discovery includes it by
default; `--engine grok` restricts a run but is not required to opt in.
Discovery treats each directory under
`${GROK_HOME:-~/.grok}/sessions/<encoded-cwd>/<full-uuid>/` as one source
artifact. The canonical session and artifact ID is the full UUID, with a unique
last-eight alias registered for compact lookup.

`updates.jsonl` is the primary visible-event source. Gaal uses
`chat_history.jsonl` only when updates contain no recoverable visible events;
the sources are not merged. `summary.json` contributes structural metadata,
not private summary/title text. Thought records, prompt context, system prompts,
rewind points, and unknown/private surfaces do not become visible facts.

Visible Grok text receives best-effort secret-pattern redaction before it is
copied into derived events, and projected tool outputs are size-bounded. These
are defense-in-depth controls, not a general sanitization guarantee. Raw Grok
files remain untouched and authoritative. Source-artifact diagnostics record
which source was selected plus private, redacted, and unknown record counts so
upstream schema drift remains observable.

## Session Lifecycle

The common operator workflow is:

1. `gaal index backfill`
2. `gaal inspect latest`
3. `gaal who <verb> <target>` or `gaal search <query>`
4. `gaal transcript <id>`
5. `gaal create-handoff <id> --dry-run`
6. `gaal recall <topic>`

The self-handoff flow is:

1. Run `gaal salt`
2. Run `gaal find-salt <token>`
3. Run `gaal create-handoff --jsonl <source-path> --dry-run`

This flow depends on salt-based self-identification so an in-progress session
can locate its own source artifact before generating a handoff. The `--jsonl`
flag and `jsonl_path` output field are compatibility names; a Grok source path
is its session directory.

## Token Accounting

Token accounting is parser-driven and model-aware:

- Cache tokens are fully tracked as `cache_read_tokens` and `cache_creation_tokens`.
- Peak context is the maximum of `input_tokens + cache_read_tokens + cache_creation_tokens` across all counted turns.
- Codex token counts remain available when no dollar estimate is supportable.
  A session can change model and the trace lacks account billing terms.
  Other engines retain their existing model-based estimates.
- Tool counting includes Claude, Codex, Gemini, Agy, Hermes, and Grok tool uses.
- Usage deduplication differs by engine: Claude uses `dedup_key`, while Codex uses cumulative `total_tokens`.
- Error deduplication uses `tool:{tool_use_id}` when available, otherwise `ts:{timestamp}|exit:{code}`.
- Agy token/cost parity is not implemented.

## Storage Layout

```text
~/.gaal/
  index.db
  tantivy/
  tantivy-v2/    # upgraded legacy installations
  config.toml
  data/
    claude/
      sessions/YYYY/MM/DD/<id>.md
      handoffs/YYYY/MM/DD/<id>.md
    codex/
      sessions/YYYY/MM/DD/<id>.md
      handoffs/YYYY/MM/DD/<id>.md
    gemini/
      sessions/YYYY/MM/DD/<id>.md
      handoffs/YYYY/MM/DD/<id>.md
    agy/
      sessions/YYYY/MM/DD/<id>.md
      handoffs/YYYY/MM/DD/<id>.md
    hermes/
      sessions/YYYY/MM/DD/<id>.md
      handoffs/YYYY/MM/DD/<id>.md
    grok/
      sessions/YYYY/MM/DD/<full-uuid>.md
      handoffs/YYYY/MM/DD/<full-uuid>.md
```

### Codex handoff inputs

A caller may restrict extraction to an explicit time interval. The
[handoff reference](commands/handoff.md) documents local scope review,
per-source exceptions and the distinction between a preview and approval.
Bounded extraction checks the source identity, checkpoint and raw event
times before dispatch. Mapper and reducer calls use the same captured
transcript. A read-only leaf Codex worker takes a private prompt file via
agent-mux. The resulting coverage describes the input snapshot. A newer
event can still make the artifact stale during generation.
