# `gaal inspect`

Purpose: session detail view for one or more sessions. This is the replacement for the older `show` command.

## Usage

```bash
gaal inspect [OPTIONS] [ID]
```

## Flags

- `--files [read|write|all]`: include file operations; bare `--files` defaults to `all`
- `--errors`: include errors and non-zero exits only
- `--commands` includes command entries, with optional native `execution` metadata.
- `--turns` selects a distinct native Codex turn report. Add `--commands` for the corresponding execution list. Use other detail views separately.
- `--git`: include git operations
- `-F`, `--full`: include all arrays and fields
- `--tokens`: include token breakdown
- `--trace`: include full fact timeline
- `--source`: include source-artifact diagnostics and path (a Grok source is a session directory)
- `--include-empty`: keep low-signal subagents in coordinator views
- `--ids <ref1,ref2,...>`: batch mode by comma-delimited session references
- `--tag <tag>`: batch mode by tag
- `-H`, `--human`: human-readable output

## Output

JSON:

- Default output is a compact session card with counts, token summary, tags, `session_type`, `task` (3-level cascade: handoff headline -> parent description -> first user prompt), and `subagent_type` (when present).
- Focused flags swap in specific payloads such as `files`, `commands`, `errors`, `git_ops`, or `trace`.
- Batch mode returns an array.
- `--tokens` reports cache creation separately. For Codex, `estimated_cost_usd` is null. See [usage fields](../formats.md#codex-usage).

Human:

- Card view with engine, model, duration, cwd, files, ops, and token notes.
- Coordinators include a subagent table.

### Codex evidence

```bash
gaal inspect <session-id> --turns --commands
```

Use the full Codex thread UUID when available. The short Codex ID normally
uses its last eight characters. Turn reports show `thread_id`, indexed turns
and source coverage. Check for `current`, `stale`, `unknown`,
`source_unavailable` or `unsupported`. A pruned or incomplete snapshot
cannot establish full coverage. Older records may lack native IDs or effort.

For modern commands, join `execution.turn_id` to its turn. The execution
contains its own ID, thread, model, effort, working directory, status and
duration when available. A JavaScript wrapper can run many commands.
Tool counts and command counts measure different things. Missing `success`
means the outcome is unknown. Standard output is excluded from the new
command records. Treat command text as private even after best-effort masking.

## Real Example

```bash
$ gaal inspect latest
{
  "command_count": 11,
  "cwd": "/home/alex/src/gaal",
  "duration_secs": 42,
  "ended_at": "2026-03-29T10:46:56.904Z",
  "engine": "codex",
  "error_count": 0,
  "file_count": { "edited": 0, "read": 0, "written": 0 },
  "git_op_count": 0,
  "id": "ab3f2e83",
  "model": "gpt-5.4",
  "peak_context": 48353,
  "session_type": "standalone",
  "started_at": "2026-03-29T10:46:13.988Z",
  "tags": [],
  "tokens": { "input": 52262, "output": 1653 },
  "tools_used": 14,
  "turns": 1
}
```

# `gaal transcript`

Purpose: return or render the markdown transcript for a session.

## Usage

```bash
gaal transcript [OPTIONS] [ID]
```

## Flags

- `--force`: re-render even if cached markdown already exists
- `--stdout`: print markdown instead of JSON path metadata
- `-H`, `--human`

## Behavior

- Default mode resolves or renders the transcript file and returns path metadata.
- `--stdout` prints the markdown body.
- Plain and compressed Codex rollouts share one reader. A moved source is
  recovered by exact identity. Conflicting native IDs stop rendering.
- Gaal's private Markdown cache uses a `.md.source.json` companion to check
  source and renderer versions. External Markdown exports contain only the
  rendered document.
- The positional value accepts a full ID, unique prefix, registered alias, or
  `latest`.

## Output

JSON fields:

- `path`
- `size_bytes`
- `estimated_tokens`
- `warning`

Human:

- Three-line summary with path, size, estimated tokens, and warning.

## Real Example

```bash
$ gaal transcript latest
{
  "path": "/home/alex/.gaal/data/codex/sessions/2026/03/29/ab3f2e83.md",
  "size_bytes": 16034,
  "estimated_tokens": 4008,
  "warning": "~4K tokens. Recommend reading via subagent, not coordinator context."
}
```

## Related Commands

- [`gaal ls`](./fleet-view.md)
- [`gaal who`](./attribution.md)
- [`gaal create-handoff`](./handoff.md)
