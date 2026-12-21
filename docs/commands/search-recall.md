# `gaal search`

Purpose: full-text search over indexed facts using Tantivy.

## Usage

```bash
gaal search [OPTIONS] [QUERY]
```

## Matching

```bash
gaal search "release approval"
gaal search --any "release approval"
gaal search '"release approval"'
gaal search 'detail:release AND (approval OR approved)'
```

The first command requires **all terms in one fact**, in any order across its
subject and detail. Shell quotes keep the query together. The second restores
the previous any-term default. The third passes quotes through to Tantivy for
adjacent tokens in order within one field. Matching uses indexed tokens, so
case and punctuation can normalize. Quote code or paths inside the query if
punctuation collides with operators.

Explicit Boolean operators, grouping, field selectors and required or excluded
terms use Tantivy syntax. For example, `+release approval` requires release
and boosts approval. Results retain BM25 ranking. Invalid expressions return
exit 11. A valid query with no eligible hits returns exit 1.

## Flags

- `--any` matches any plain term

- `--since <duration|date>`: default `30d`
- `--cwd <substring>`
- `--engine <claude|codex|gemini|agy|hermes|grok>`
- `--field <prompts|replies|commands|errors|files|all>`: default `all`
- `--context <n>`: default `2`
- `--limit <n>`: default `20`
- `-H`, `--human`

## JSON Output

Default output is an envelope with:

- `query_window`
- `shown`
- `total`
- `results`

Each result includes `session_id`, `engine`, `turn`, `fact_type`, `subject`, `snippet`, `ts`, `score`, `session_headline`, `session_type`, and optional `parent_id`.

Filters apply before the page limit. `total` counts all eligible facts, even
when only one is shown. Ties are ordered by timestamp and fact identity for a
fixed index. `skipped_invalid_timestamps` counts otherwise matching facts with
unusable times. `--context` budgets snippet characters (120 plus 80 per unit).
A pending refresh returns exit 10 without results. Only for the explicit
pending message, wait 2 seconds and retry once. Report continued staleness
or any other error. See the [agent retry rule](../../skill/references/troubleshooting.md#pending-search-refresh).

For exact command words include the quotes inside the query.

```bash
gaal search '"cargo test"' --field commands --since 30d --limit 3
```

## Real Example

```bash
$ gaal search subagent --limit 2
{
  "query_window": {
    "from": "2026-02-27",
    "to": "2026-03-29"
  },
  "shown": 2,
  "total": 13,
  "results": [
    {
      "session_id": "aea2ddc4",
      "engine": "claude",
      "turn": 29,
      "fact_type": "command",
      "subject": "rg -n \"subagent.*limit|table.*cap|MAX.*SUBAGENT\" src",
      "snippet": "rg -n \"subagent.*limit|table.*cap|MAX.*SUBAGENT\" src",
      "ts": "2026-03-29T05:29:59.567Z",
      "score": 15.346081,
      "session_headline": "",
      "session_type": "subagent",
      "parent_id": "2b0db33c"
    }
  ]
}
```

# `gaal recall`

Purpose: ranked continuity retrieval over generated handoffs.

## Usage

```bash
gaal recall [OPTIONS] [QUERY]
```

## Flags

- `--id <session-reference>`: direct handoff lookup (bypasses query scoring).
  Supports full IDs, unique prefixes, registered Hermes/Grok aliases, and
  `latest`. Mutually exclusive with positional QUERY.
- `--strict` returns exit 1 on a topic miss and suppresses unrelated recent suggestions.
- `--days-back <n>`: default `14`
- `--limit <n>`: default `3`
- `--format <summary|handoff|brief|full>`: default `brief`
- `--substance <n>`: default `1`
- `-H`, `--human`

## Output Formats

- `brief`: compact session summary blocks.
- `summary`: structured fields only.
- `handoff`: structured summary plus raw handoff content.
- `full`: summary plus handoff, files, and errors.

If no query and no `--id` is passed, `recall` prints usage help and exits successfully.

## Real Examples

### Ranked handoff lookup

Ranking uses handoff metadata. Inspect `match_kind` for a scored `query`,
a `direct_id` lookup or a `recent_fallback`. A recent fallback is no evidence
for the topic. `coverage` and `coverage_reason` describe the handoff's
relationship to its source. A current summary can omit individual details.
Look up the original prompt with `gaal search` if precision matters.

```bash
gaal recall "release approval" --strict --format summary
gaal search "release approval" --field prompts --since 7d
```


```bash
$ gaal recall subagent --limit 2 -H
━━━ Session 2b0db33c (2026-03-29) ━━━
Headline: Refined gaal’s subagent architecture, shipped the first working subagent engine, and closed the main AX gaps around who, ls, inspect, and transcript rendering.
Projects: gaal, coordinator
Keywords: gaal, subagent, transcript, who, BACKLOG.md
Substance: 3 | Duration: 327m | Score: 44.9
```

### Direct lookup by session reference

```bash
$ gaal recall --id 66ce8874 --format brief -H
━━━ Session 66ce8874 (2026-03-29) ━━━
Headline: Coordinated agent-mux and gaal workstreams, shipped the gaal AX harness...
Projects: coordinator, gaal, tg-bot-ts-v2
Keywords: agent-mux, gaal, AX testing, LaunchAgent, Telegram bot
Substance: 3 | Duration: 532m | Score: 0.0
```

Direct lookup bypasses query scoring entirely. It resolves the supplied session reference first, then queries the handoffs table by canonical session ID. No scoring, no recency weighting, no query tokenization. Supports prefix matching, registered Hermes aliases, Grok last-8 aliases, and `latest`.

## Related Commands

- [`gaal who`](./attribution.md)
- [`gaal create-handoff`](./handoff.md)
