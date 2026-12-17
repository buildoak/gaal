# `gaal activity`

Purpose: render source-backed historical activity slices across sessions for a time window.

`activity` is not live process monitoring. It reads indexed session candidates, parses their raw source traces, and renders transcript-shaped markdown for events proven to overlap the requested window.

Codex activity reads plain or compressed sources and checks the recorded
thread identity. A time-bounded activity slice does not bound the input to
`create-handoff`, which summarizes the whole source. See the
[handoff input guard](handoff.md) for workflows limited to a date range.

## Usage

```bash
gaal activity [OPTIONS]
```

Common flags:

- `--since <duration|date|timestamp>`: lower bound; default `1d`
- `--before <date|timestamp>`: upper bound; default now
- `--engine <claude|codex|gemini|agy|hermes|grok>`
- `--cwd <substring>`
- `--session <reference>`: render one resolved session only
- `--skip-subagents`
- `--limit <n>`: max DB candidates
- `--stdout`: print markdown instead of path metadata
- `--force`: accepted for cache parity; activity output is regenerated
- `-H`, `--human`

Windows are half-open: `[since,before)`.

## Examples

```bash
gaal activity --since 1d -H
gaal activity --since 2026-05-25 --before 2026-05-26 --stdout
gaal activity --session 9ad81c91 --since 2026-05-25 --before 2026-05-26
gaal activity --engine codex --since 7d
```

## Exact Codex conversation events

```bash
gaal activity --session 9ad81c91 \
  --since 2026-05-25T00:00:00+04:00 \
  --before 2026-05-26T00:00:00+04:00 --events
```

Both bounds are required RFC3339 timestamps with a timezone. Gaal compares the
instant of each message with the half-open window `[since,before)` and emits
full user and assistant text in source order. Select a specific indexed Codex
session by native UUID, Gaal ID, unique prefix, or alias. Pass only the session
selector and bounds with `--events`.

The command prints one JSON object to stdout. A verified window without
conversation text returns `"events": []`. A source identity mismatch, a
corrupt or changing source, or missing or conflicting message timestamps
produces an error before Gaal emits events. Both plain and compressed Codex
rollouts are supported. The source must contain a session header matching its
indexed native UUID.

```json
{
  "schema": "gaal.activity.events.v1",
  "session_id": "9ad81c91",
  "thread_id": "019f0000-0000-7000-8000-00009ad81c91",
  "engine": "codex",
  "source_path": "/path/to/codex/rollout.jsonl",
  "query_window": {
    "since": "2026-05-25T00:00:00+04:00",
    "before": "2026-05-26T00:00:00+04:00",
    "semantics": "[since,before)"
  },
  "events": [
    {"ts": "2026-05-25T03:07:55.125Z", "role": "user", "text": "Review the draft."}
  ]
}
```

## Output

The default Markdown activity bundle includes overlapping turns. Its JSON
response describes the rendered file and the selected sessions.

- `path`, `size_bytes`, `estimated_tokens`, `warning`
- `query_window`
- `sessions_rendered`
- `skipped`
- `degraded`

`--stdout` prints the markdown bundle. Each included session slice keeps the normal transcript shape and adds activity frontmatter such as `render_kind`, `slice_since`, `slice_before`, `carried_in`, and `continues_after`.

Use `gaal ls` to find sessions and `gaal inspect <id>` for per-session structured detail.
