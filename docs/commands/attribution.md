# `gaal who`

Find sessions that recorded a particular action. The default view groups the newest ten matching facts by session.

```bash
gaal who VERB [TARGET] [OPTIONS]
gaal who ran cargo --since 30d --engine codex
gaal who ran cargo --failed --full --limit 5
gaal who wrote src/ --cwd my-project --tag pilot -H
```

## Choose the evidence

| Verb | What matches |
| --- | --- |
| `read` | File-read facts whose subject matches the path |
| `wrote` | File-write facts whose subject matches the path |
| `ran` | A recorded command with a matching program name or executable path |
| `touched` | File reads, file writes or commands matching the subject or detail |
| `changed` | File writes or Git operations matching the subject or detail |
| `installed` | Command text containing installation terms such as `install` or `cargo add` |
| `deleted` | Deletion-like command text or a file-write fact matching the target path |

Targets are optional. Matching uses ASCII case-insensitive substrings. A trailing `/` selects a path prefix for file subjects. For verbs that also check detail text, a substring in the detail can still match. Check the original evidence for `installed` and `deleted`, which are heuristics. Shell commands can read or write files without generating separate file facts.

### Program names and arguments

Use `gaal who ran cargo` to find commands such as `env MODE=test /usr/bin/cargo build`. Gaal checks program positions in common pipelines, wrapper chains and multiline scripts. The name `cargo` can also match `cargo-fmt`. An argument in `echo cargo` doesn't qualify.

For arguments or a command phrase, search indexed command text instead. The inner quotation marks request a phrase match.

```bash
gaal search --field commands '"cargo test"' --since 30d
```

A command record can represent an intent with no observed result. Shell parsing is approximate. A conditional branch may never run, and a recorded exit code applies to the whole command. Check `gaal inspect SESSION --commands` for context.

## Time and filters

- `--since` accepts a duration such as `7d` (default), `today`, a date, or a timestamp.
- `--before` accepts an upper bound. Both bounds are inclusive. Dates use UTC and `--before YYYY-MM-DD` includes the entire day. RFC3339 offsets are respected.
- `--cwd` checks the session's working directory using SQLite `LIKE` substring matching.
- `--engine` selects one engine. `--tag` selects one session tag.
- `--failed` requires a nonzero exit code or a recorded failure (`success = false`). Missing outcomes alone do not qualify.
- `--limit` is a positive fact count. Every filter, including the verb, is applied before limiting the results. Matching facts are ordered by UTC timestamp, then database fact ID, both newest first.
- `-F` or `--full` shows individual facts. `-H` or `--human` prints a table with parent and subagent attribution.

## Reading JSON

`total` counts all eligible facts. `shown` counts those retained by `--limit`. Grouping happens last, so two shown facts can produce a single entry in `sessions`. Its `fact_count` covers the shown facts for that session. `subjects` lists up to five examples.

```json
{
  "query_window": {
    "from": "2026-03-22",
    "to": "2026-03-29"
  },
  "shown": 2,
  "total": 4,
  "sessions": [
    {
      "session_id": "bbbbbbbb",
      "engine": "codex",
      "latest_ts": "2026-03-28T18:25:28.470Z",
      "fact_count": 2,
      "subjects": ["AGENTS.md"],
      "headline": null,
      "session_type": "subagent",
      "parent_id": "aaaaaaaa"
    }
  ]
}
```

With `--full`, each entry in `sessions` represents one fact. It includes `ts`, `fact_type`, `subject`, `detail` and any recorded `exit_code` or `success`. A query with no eligible facts exits with code 1 and writes an error to stderr. Try a longer time window or a command-text search when investigating an unexpected absence.

## Related Commands

- [`gaal inspect`](./drill-down.md)
- [`gaal search`](./search-recall.md)
