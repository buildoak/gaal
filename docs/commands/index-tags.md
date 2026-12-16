# `gaal index`

Purpose: index maintenance and corpus mutation commands.

## Usage

```bash
gaal index <SUBCOMMAND> [OPTIONS]
```

## `index backfill`

Usage:

```bash
gaal index backfill [OPTIONS]
```

Flags:

- `--engine <claude|codex|gemini|agy|hermes|grok>`
- `--since <date|timestamp>`
- `--force`
- `--dry-run` previews candidates and reports `would_index` without publishing changes
- `--with-markdown`
- `--output-dir <path>`: implies `--with-markdown`
- `-H`, `--human`

Output:

- JSON summary: `indexed`, `skipped`, `errors`, optional `markdown_written`, optional `markdown_skipped`
- Progress lines go to stderr during the run

### Incremental behavior

An ordinary backfill reads each engine's last successful cursor with a
ten-second overlap. An explicit `--engine` scopes the scan. A successful
complete pass advances that engine's cursor. `--since` and `--force` bypass
the old cursor. A date-limited scan cannot advance the general cursor.

For Codex, set `CODEX_HOME` to the desired profile or use the default
`~/.codex`. Gaal looks under both `sessions` and `archived_sessions` for
plain and Zstandard rollouts. Checkpoints identify the physical source
and the last complete record. Large append-only sources can reuse a
verified prefix at a task boundary. Ambiguous changes need a full parse.
A corrupt replacement cannot silently replace previous evidence with an
empty snapshot. Inspect errors and retry after the writer or archive settles.

Up to 128 changed Codex sessions can be published together by replacing just
their search documents. A missing search snapshot, broader repair, pruning or
unknown pending marker triggers a full rebuild. If publication stops, search
returns exit 10 until a successful refresh. A concurrent writer can also leave
new work pending. Retry the ordinary backfill and check `index status`.
Keep one scheduled writer per Gaal home.

With `--with-markdown`, search becomes available before the private
transcript cache finishes rendering. A changing rollout can leave the prior
Markdown in place. Check stderr for cache warnings. A later refresh or
`gaal transcript` can retry after the source settles. Explicit directory
exports retain their own overwrite rules.

The first writable open adds a small SQLite index of user prompts. It
lets session lists and transcripts find each child's first prompt without
scanning other sessions' prompts. Existing read-only stores remain readable.
An ordinary backfill adds the index without reparsing old rollouts. No
forced rebuild is needed for this change.

`--engine codex` returns a failure status on incomplete work. Always check
the JSON error count on mixed-engine scans. Dry-run previews discovery and
checkpoint eligibility. It cannot certify every compressed record.

### Agy discovery behavior

Agy discovery scans Antigravity brain directories, prefers non-empty
`transcript_full.jsonl`, and falls back to `transcript.jsonl`. Native agy IDs
are the first 8 characters of the brain UUID. JSONL parsing also detects copied
agy transcripts by record shape. Outside the native brain path, copied agy files
preserve engine identity; session identity comes from explicit content IDs when
present, otherwise Gaal falls back to the copied filename.

Optional agent-mux sidecars can fill model or missing cwd for matching agy
sessions. Indexing does not require agent-mux.

### Grok discovery behavior

Grok discovery scans `${GROK_HOME:-~/.grok}/sessions/<encoded-cwd>/<uuid>/`.
Each directory is one canonical full-UUID session; `updates.jsonl` is the
primary visible event source and `chat_history.jsonl` is fallback. Grok is part
of the default unfiltered pass. Use `--engine grok` only for a Grok-scoped
diagnostic, repair, or test run.

### Recover a historical gap

```bash
gaal index status
gaal index backfill --engine codex --force --dry-run
```

Follow the [upgrade guide](../codex-upgrade.md) before removing `--dry-run`.
The full Codex repair scans old timestamps, safely consolidates equivalent
unowned legacy duplicates and preserves unresolvable rows for review.
Interrupted Codex repairs retain retry state. Resume a paused writer with the
same profile. Changing cursors directly in SQLite bypasses these checks.

## `index status`

The Codex section reports cursor time and age, source checkpoints, pending
retries, unresolved parents and rescan state. `search_refresh_pending` means
the search snapshot may be behind committed facts. `orphaned_tag_assignments`
and `orphaned_tag_session_ids` count inherited broken links without changing
them. `handoff_coverage` reports current, stale, unknown and absent summaries
for all sessions and recent leads. A completed backfill does not generate
handoffs.

Usage:

```bash
gaal index status
```

Flags:

- `-H`, `--human`

Real example:

```bash
$ gaal index status
{
  "db_path": "/home/alex/.gaal/index.db",
  "db_size_bytes": 387366912,
  "facts_total": 249747,
  "grok": {
    "malformed_records": 0,
    "parser_observations": 0,
    "private_records": 0,
    "redacted_records": 0,
    "sessions_with_artifacts": 0,
    "source_artifacts": 0,
    "unknown_records": 0
  },
  "handoffs_total": 871,
  "last_indexed_at": "2026-03-29T10:46:56.904Z",
  "newest_session": "2026-03-29T10:46:13.988Z",
  "oldest_session": "2026-01-08",
  "sessions_by_engine": { "claude": 4277, "codex": 2925, "agy": 12 },
  "sessions_total": 7214
}
```

The `grok` object is always present. Its counters expose source-artifact and
parser-drift diagnostics without surfacing private record bodies. Human output
shows the Grok diagnostics section when artifact or observation rows exist.

## `index reindex`

Usage:

```bash
gaal index reindex <ID>
```

Output:

- JSON summary with `session_id` and `facts`

## `index prune`

Pruning removes indexed facts, leaving original rollouts intact. Codex
remembers the cutoff across ordinary appends and reports partial coverage as
unknown. An explicit `index reindex` or forced repair can restore those facts
from source. Review past retention choices before either command.

Usage:

```bash
gaal index prune --before <DATE>
```

Flags:

- `--before <date>`
- `-H`, `--human`

Output:

- JSON object with `before` and `deleted`

## `index repair-codex-tags`

Legacy databases can have a tag keyed by a full Codex UUID with no matching
session row. Run this optional step after indexing and checking a backup.
Pause writers. The default preview and `--dry-run` do the same read-only work.

```bash
umask 077
gaal index repair-codex-tags --dry-run > tag-review.json
```

Review every assignment privately. The JSON contains tags, native IDs, source
file metadata and the database path. The human view (`-H`) shows counts only.
Keep the original JSON intact. If you approve the whole list for this home, run

```bash
gaal index repair-codex-tags --apply tag-review.json
gaal index repair-codex-tags
gaal index status
```

Both the rollout filename and its bounded metadata header must identify the
same full lowercase UUID. The current, completely indexed Codex source must
resolve uniquely to the destination. Aliases, missing or changed sources,
suffix collisions and duplicate destination tags stay untouched. A nonzero
`remaining` count can include rows from other engines. Investigate separately.

Apply rechecks the plan inside one write transaction. Any mismatch or failed
update cancels the operation. The result reports `orphaned` and `repairable`
before the operation, then `repaired` and `remaining`. Only tag links change.
An ordinary backfill never invokes this command.

## `index recover-orphans`

Explicit recovery scans the [selected Claude profile](../experimental-claude.md#historical-child-sessions)
for unlinked child transcripts. It recognizes nested files and verified flat
sidechains. A missing parent can receive a placeholder tagged `_recovered`.
This command never reconstructs a missing conversation from its children.

Usage:

```bash
gaal index recover-orphans [--dry-run]
```

Flags:

- `--dry-run`: preview orphan counts without writing to the database

Output:

- Dry-run: `{ "orphan_files": N, "parent_groups": N, "dry_run": true }`
- Live: `{ "ghosts_created": N, "subagents_indexed": N, "errors": N }`

Run with `--dry-run` first. Check the live error count and repeat the preview after recovery. The scheduled backfill does not invoke it.

## Operational Note

Commands that mutate facts refresh the Tantivy index. These include
`gaal index backfill`, `gaal index reindex`, `gaal index prune` and
`gaal index recover-orphans`. A backfill can also complete a pending search
refresh or replace an incompatible index with no new session rows. A tag
repair changes only relational links.

# `gaal tag`

Purpose: add, remove, or list session tags.

## Usage

```bash
gaal tag [OPTIONS] [ID] [TAGS]...
```

## Flags

- `--remove`: remove tags instead of adding them
- `-H`, `--human`

## Modes

- `gaal tag ls`: list all distinct tags
- `gaal tag <id> <tag1> <tag2>`: add tags
- `gaal tag <id> <tag1> --remove`: remove tags

## Output

- `tag ls` returns a JSON array of strings
- tag mutations return `{ "session_id": "...", "action": "added|removed", "tags": [...] }`

## Real Example

```bash
$ gaal tag ls
[
  "bot",
  "build-gaal",
  "coordinator",
  "legacy",
  "test-tag",
  "worker"
]
```

## Related Commands

- [`gaal ls`](./fleet-view.md)
- [`gaal inspect`](./drill-down.md)
