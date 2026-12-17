# `gaal create-handoff`

A handoff is an optional model-generated summary of one session. Indexing,
search, transcripts and activity work without a model. Real generation sends
session context to the configured worker through `agent-mux` and can spend
tokens or local compute.

## Pause handoff generation

Set `enabled = false` under the `[handoff]` section of
`$GAAL_HOME/config.toml` (normally `~/.gaal/config.toml`) to block generation
and previews, including batch mode. Set it back to `true` or remove the setting
to resume. The default is `true`. While paused, use `gaal activity` for dated
transcript slices and `gaal recall` for existing handoffs.

## Preview a session

```bash
gaal create-handoff latest --dry-run -H
gaal create-handoff aabbccdd --dry-run
gaal create-handoff --jsonl /path/to/rollout.jsonl.zst --dry-run
```

Use an indexed ID, unique prefix, registered Hermes or Grok alias, `latest`
or `today`. An explicit ID is preferable when several workers are active.
`--jsonl` accepts a trace path, including a compressed Codex rollout or a
Grok session directory. Gaal follows a Codex move to an archive or compressed
sibling by full rollout name. For an import with an arbitrary filename, Gaal
checks the full thread ID recorded when indexing the source. If a file was
replaced by another thread with the same eight-character suffix, the preview
and generation both stop. Check `gaal resolve <id>` and the original source.

A preview reads the existing index without migrating it and uses an empty
in-memory index if necessary. An unindexed trace reports `indexed=false`.
Previews never invoke a provider, spend model tokens, index a trace or write a
handoff. Real generation can index an explicitly selected new trace.

## Restrict a handoff to a time window

When a workflow may send only records from a specific interval, set both
`GAAL_HANDOFF_WINDOW_START` and `GAAL_HANDOFF_WINDOW_END` for its preview and
generation commands. Supply RFC 3339 timestamps with time zone offsets. The
start is inclusive and the end is exclusive.

```bash
GAAL_HANDOFF_WINDOW_START=2025-04-01T00:00:00Z \
GAAL_HANDOFF_WINDOW_END=2025-04-02T00:00:00Z \
gaal create-handoff aabbccdd --dry-run
```

Gaal checks the entire Codex source, including metadata and inherited history.
Every nonempty record must have a timestamp within the interval. Missing
bounds, invalid timestamps, records outside the interval and unsupported
source engines stop the operation before a worker starts. Gaal repeats this
check on generation and verifies that the source stayed unchanged during
rendering and validation. It never clips a thread to fit the requested window.
With no window or review variables set, ordinary whole-session generation
applies. Use individual plans for bounded extraction. Batch previews only
enumerate candidates, so batch mode rejects all window and review settings.

### Reviewing a conversation across days

If your workflow permits a local metadata review, supply the same bounds
and set `GAAL_HANDOFF_REVIEW_ONLY=1` **only** for an individual `--dry-run`.
This reports `source_extent` (first and last timestamps and record counts
inside and outside the interval) and `source_stamp` (physical file identity).
For indexed Codex sessions `source_index_current` reports whether the
checkpoint covers that source. A metadata review can show a stale checkpoint.
A bounded plan or generation for an indexed session requires it to be current.
Preview the Codex backfill and refresh the index before trying again.
The estimates describe the entire rendered input. A review can show an
out-of-window source. It grants no permission to send it to a provider.

A caller that has separate authorization for a specific whole source can
pass `GAAL_HANDOFF_REVIEWED_SOURCES` to its normal plan and generation.
Its JSON object has `start` and `end` equal to the exact bound strings and
a `sources` map from each approved Gaal session ID to its unmodified
`source_stamp`. Use a lossless JSON reader for nanosecond integers. Scope
this setting to the child process. Require a fresh review for a different
workday or a changed source. Unlisted sources still need every record
within bounds. Each approved source needs a record inside the interval,
valid timestamps throughout and an exact Unix file identity match.

Gaal checks the supplied scope. The caller owns consent, review of the
worker route, and any stronger content digest checks. These process settings
are unsuitable as a general access control mechanism. Never set them
globally or convert review output into unattended approval.

## Check the worker

The preview separates `source_engine` and `session_model` from `worker_engine`,
`worker_profile`, `model` and `effort`. The compatibility field `engine` means
the source engine. The model that produced the original session can differ
from the one summarizing it.

Gaal reads `$GAAL_HOME/config.toml`, normally `~/.gaal/config.toml`. Review
`[llm] default_engine` and `default_model` plus the `[agent-mux]` settings
`path`, `profile`, `cwd`, `effort` and `timeout_secs`. Invalid TOML or invalid
setting types stop generation. CLI overrides take precedence over Gaal's
config. Gaal passes the resulting engine, model and effort explicitly to
`agent-mux` alongside the configured profile.

Codex extraction also passes `--sandbox read-only --codex-leaf`. Use an
agent-mux build that supports both flags. Verify that its preview reports
`sandbox: read-only`, `full_access: false` and `codex_leaf: true` under
`dispatch_spec`. These limit workspace writes and native agent delegation.
They do not anonymize data or prevent the selected model from seeing the
rendered context. Review the provider and any custom profile before use.

For a Codex worker, `model_check` compares the request with the local
`$CODEX_HOME/models_cache.json`, normally under `~/.codex`. A cache can be
stale. No live account check runs during preview.

| `model_check` | Interpretation |
| --- | --- |
| `listed_in_cache` | The model and effort appear together in the local cache. |
| `model_not_visible`, `effort_not_listed` | Verify the account, model and effort before running. |
| `unverified`, `effort_unverified` | The cache or its effort list is unavailable. |
| `not_applicable` | The extraction worker uses another engine. |

## Options and output

Use `gaal create-handoff [OPTIONS] [ID]`. The default output is a JSON array.

| Option | Effect |
| --- | --- |
| `--engine`, `--model` | Override the extraction worker. |
| `--effort` | Select `low`, `medium`, `high`, `xhigh`, `max` or `ultra`. Check model support. A persistent source session can use any supported bounded extraction effort. |
| `--provider` | Only `agent-mux` supports generation. `openrouter` can be previewed. |
| `--prompt <path>`, `--format <string>` | Override the extraction prompt or requested format. The default format is `markdown`. |
| `--dry-run` | Preview the plan. Add `-H` or `--human` for compact text. |
| `--this` | Compatibility flag for current-session detection. |
| `--batch` | Select sessions with no indexed handoff. |
| `--since`, `--min-turns`, `--parallel` | Batch start date or duration, minimum turns and worker count. Defaults are `7d`, `3` and `1`. |

The single-session preview includes `strategy`, `estimated_transcript_chars`,
`estimated_transcript_tokens`, `chunk_count`, `compaction_lines`,
`estimated_llm_calls`, `worst_case_llm_calls`, `provider_supported`,
`handoff_path`, `warnings` and `side_effects`. The legacy `jsonl_lines` count
uses the unit in `line_basis`. With `rendered_transcript` it counts rendered
lines. `provider_timeout_secs`, `provider_grace_secs` and
`wrapper_timeout_secs` are per call. The worker timeout respects the effort
minimum. The per-call base budgets for `max` and `ultra` are at least 3,610
and 5,410 seconds respectively. Gaal passes a five-second shorter soft
deadline to the provider and waits through the half-time grace period plus ten seconds.

The legacy `estimated_transcript_chars` field measures UTF-8 bytes of
rendered text. `estimated_transcript_tokens` uses roughly four bytes per
token. It excludes prompt overhead, mapped answers and generated text.
The estimate can differ substantially from provider usage. The 80,000-byte
single-pass threshold triggers splitting. It does not guarantee that each
chunk fits under that size, particularly for very large sessions.

A `single` plan uses one extraction call. A `chunked_compaction` or
`chunked_turn_split` plan maps each chunk, then reduces the results. Validation
can retry within a nine-call ceiling. Eight mapper calls leave room for one
reducer attempt. The final Markdown includes a coverage manifest for chunked
runs. Its `planned_input_lines` and compatibility field `source_jsonl_lines`
both report the planned input count. `line_basis` specifies whether these
are rendered transcript lines or source artifact lines. Compare the count
with `jsonl_lines` from the matching preview. Intermediate results stay in memory.

After reviewing a preview, explicitly run `gaal create-handoff aabbccdd` to
generate or replace that session's handoff. A successful row contains
`session_id`, `handoff_path`, `headline`, `projects`, `keywords`, `substance`
and coverage fields. Explicit failure, timeout and partial-result flags take
precedence over a success status, including in older worker envelopes.
An empty response or exhausted validation retries also stop publication. If another writer publishes a
newer handoff while generation runs, Gaal preserves that result.

## Verify coverage

`generated_at` records completion. For Codex, Gaal captures the native identity,
physical source size, file identity and modification time before rendering
the live trace. The Markdown frontmatter and the `handoff_coverage` table
carry the same versioned snapshot. `covered_through` is the indexed event
time when a complete index checkpoint matches that input. `latest_activity_at`
is the latest indexed event or end time. Coverage describes the source used
for generation. It cannot verify every inference the model made.

Re-linking a Markdown file or recreating an index row alone cannot establish
coverage. Gaal only associates a stored snapshot with the matching session and
generation. A re-linked handoff remains `unknown` without that evidence unless
newer indexed activity already proves it stale.

`gaal index status` reports source coverage across the index. `gaal recall`
additionally checks the selected Markdown against the saved session ID,
generation time, exact snapshot and a CRC32 checksum of the remaining
frontmatter and body. This detects accidental edits and file replacement.
The checksum provides no cryptographic authentication. If the document is
missing or inconsistent, recall reports `artifact_unavailable_or_mismatched`,
withholds the body and cannot label the handoff current. Legacy summaries
without a stored snapshot remain readable with unverified coverage.

| `coverage` | Meaning |
| --- | --- |
| `current` | The verified Codex snapshot still matches and no later indexed activity is known. |
| `stale` | The source changed, grew during generation or has later indexed activity. Check `coverage_reason`. |
| `unknown` | Evidence is incomplete. This includes older rows, unverified source types and unavailable input. |
| `absent` | `gaal index status` found no handoff for that session. |

If a Codex source disappears, changes identity or is truncated during
generation, publication stops. A source that grows during generation leaves
an explicitly stale handoff. For a resumed session, review
`gaal activity --since 7d -H` or `gaal transcript <id> -H`, refresh the index
if needed and preview a new handoff by ID. The preview warns when the
checkpoint no longer matches the source. `gaal recall` never generates one.

## Batch selection

```bash
gaal create-handoff --batch --dry-run --since 1d --min-turns 3
```

A batch preview lists pending candidates only. `--since` filters session
**start time**. An older thread resumed today or a session with an existing
stale handoff needs explicit selection by ID. Preview individual candidates to
inspect their worker and call budgets. A real batch returns a per-session
`status`, `handoff_path`, `error` and `duration_secs`. Check each row. Successful
rows also include generation time and coverage. Scheduled indexing does not
create handoffs.

See [first-run setup](../../skill/references/first-run.md),
[self-identification](./self-id.md), [transcripts](./drill-down.md)
and [recall](./search-recall.md).
