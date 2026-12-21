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
- `--inventory` for indexed Codex candidates
- `--events` for exact Codex messages, optionally with `--view all|dialogue|finals`
- `--include-tasks` for readable delegation messages with events except finals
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

## Indexed Codex candidate inventory

```bash
gaal activity --inventory \
  --since 2026-05-25T00:00:00+04:00 \
  --before 2026-05-26T00:00:00+04:00
```

Pass both RFC3339 bounds with a timezone. Inventory is a JSON-only Codex mode
and takes only these bounds. Gaal lists every indexed candidate whose indexed
interval overlaps `[since,before)`, including subagents and sessions that
started earlier (`carried_in`). Results are sorted by Gaal session ID. An
empty inventory returns `"sessions": []`.

Inventory reads the index and resolves source paths without opening rollouts
or generating artifacts. If a rollout is missing, `source_path` retains the
indexed path. A legacy import whose indexed identity lacks a full native UUID
returns `"thread_id": null`. For candidates with a thread UUID, pass it to
`--session` with `--events` and the same bounds to verify and read the in-window
conversation.

```json
{
  "schema": "gaal.activity.inventory.v1",
  "engine": "codex",
  "query_window": {
    "since": "2026-05-25T00:00:00+04:00",
    "before": "2026-05-26T00:00:00+04:00",
    "semantics": "[since,before)"
  },
  "sessions": [
    {
      "id": "9ad81c91",
      "thread_id": "019f0000-0000-7000-8000-00009ad81c91",
      "session_type": "standalone",
      "dispatch_ids": [],
      "carried_in": true,
      "source_path": "/path/to/codex/rollout.jsonl.zst"
    }
  ]
}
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
session by native UUID, Gaal ID, unique prefix, or alias.

Add `--include-tasks` to include readable text from a delegation that started a
Codex agent turn. Each such event keeps its source position and has
`"role": "task"`. If Codex encrypted the assignment, the visible text can be
just a task header ending in `Payload:`. Treat it as context. The header alone
does not describe the requested work or establish a result. Gaal skips encrypted
blocks, status updates and copied parent history. The flag requires `--events`.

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

## Final answers and approvals

```bash
gaal activity --session 9ad81c91 --events --view dialogue \
  --since 2026-05-25T00:00:00Z --before 2026-05-26T00:00:00Z
```

Plain `--events` keeps its v1 contract. A `--view` selects
`gaal.activity.events.v2` and adds the selected `view` to the envelope.
Each event adds `phase`, `status` and `turn_id`. Missing evidence is null.

| View | Returned messages |
| --- | --- |
| `all` | All visible conversation messages including commentary and unknown phases |
| `finals` | Assistant messages explicitly marked `final_answer` with completed or absent status |
| `dialogue` | Users and those finals, including steering, follow-ups and unanswered requests |

For `all` or `dialogue`, `--include-tasks` also includes readable delegation
messages. The source is checked in full, including records outside the
window. Gaal retains the selected messages and validates the snapshot before
printing. A completion copy, compaction summary, last message or unlabelled
legacy reply cannot establish a final. Check `--view all` for missing context.

```json
{"ts":"2026-05-25T03:08:05Z","role":"assistant","text":"Ready for review.","phase":"final_answer","status":"completed","turn_id":"turn-a"}
```

Use the envelope's `thread_id` and each message's native `turn_id` to look
up model and effort with `gaal inspect <id> --turns`. Gaal uses message
metadata or the enclosing recorded task or turn context. The prompt counter
`turn_number` in `inspect --trace` can advance several times during a single
execution. Keep messages in source order. An offer and its approval can be
in different turns. The window includes each message independently and can
cut through a turn. Widen it when context is missing.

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
