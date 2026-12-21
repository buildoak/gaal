# Troubleshooting — gaal

## Pending search refresh

A scheduled writer may have updated SQLite while the matching search snapshot
is still being published. Capture the exit code and stderr separately.

1. Only for `gaal search` exit 10 with the exact JSON `error` (or human diagnostic)
   `A search refresh is pending. Results could be stale.`, discard stdout,
   wait 2 seconds and rerun the same arguments once.
2. On success use only the new stdout. Exit 1 means no match for that query.
   A second pending reply means search is still stale. Report it and stop.
3. Surface every other failure immediately, including a missing index on exit 10.
   Never combine output, claim history is absent or trigger indexing as a retry.

For a persistent problem `gaal index status` exposes `search_refresh_pending`.
Keep any authorized maintenance separate.

## Known Issues

| Issue | Symptom | Cause | Workaround |
|-------|---------|-------|------------|
| **`recall` returns no useful results** | `gaal recall "topic"` returns no matches even when sessions exist | Recall searches generated handoffs, not raw session facts | Use `gaal search` for raw indexed facts, or generate a handoff for a chosen session only when continuity generation is appropriate |
| **`contains_error` false positives** | Sessions flagged with errors that have none | Strings like `"error_count: 0"` or `"no errors found"` match error detection | Check `.errors` array in `gaal inspect <id> --errors` for actual errors. Ignore summary-level flags. |
| **Claude token counts near-zero** | Claude sessions show `tokens.input: 13, tokens.output: 11` despite hundreds of tool calls | Claude JSONL parser did not accumulate usage from some historical assistant message shapes | Use `tools_used` as a proxy for old sessions and reindex after parser fixes. Codex sessions unaffected. |
| **Backfill cursor stuck** | `gaal index backfill` keeps skipping new or modified sessions | Per-engine mtime cursor in `meta` table is ahead of truth (e.g., after a crash or manual file-mtime edit) | Force full rescan: `sqlite3 ~/.gaal/index.db "DELETE FROM meta WHERE key LIKE 'backfill:%'"` then re-run `gaal index backfill`. Safe — only clears cursors, not indexed rows. |

## Quick Diagnostics

### Codex conversations missing after an upstream format change

Current parsing supports legacy message events and modern
`response_item/message` conversations, including child tasks carried by
`response_item/agent_message` with `trigger_turn: true`. Setup records do not
count as user turns. Assistant commentary and final replies remain visible once,
including when a legacy event or `task_complete` mirrors them.

Older binaries ignored modern prompts, so those sessions could be skipped as
zero-turn noise or existing rows could lack replies. Updating the binary fixes
new parsing; it does not automatically repair the existing index. Reindex an
already indexed session explicitly with `gaal index reindex <id>`. Sessions
previously skipped entirely require a cursor-aware backfill rescan (see
**Backfill cursor stuck** above): `--force` alone does not bypass the discovery
mtime cursor. Regenerate cached transcripts with `gaal transcript <id> --force`
after a repair. Keep index repair separate from a parser build or test run.

### Basic checks

```bash
# Check if index exists and has data
gaal index status | jq '{sessions: .sessions_total, facts: .facts_total, handoffs: .handoffs_total}'

# Check if handoffs exist (required for recall)
gaal index status | jq '.handoffs_total'

# Verify binary version
gaal --version
```
