# Experimental Claude Code traces

Current support is limited to Codex. The fixtures in
`tests/fixtures/claude-2.1.349/` are reduced JSONL from
[Claude Code 2.1.349](https://github.com/anthropics/claude-code/releases/tag/v2.1.349)
on macOS arm64. The signed CLI ran in a temporary home with synthetic prompts
and a scripted [local Messages endpoint](https://code.claude.com/docs/en/llm-gateway).
The fixtures retain the fields used for parsing. Identifiers, paths and
timestamps are normalized. Internal request bodies and unrelated metadata
are omitted.

## Verified behavior

- Discovery defaults to `~/.claude/projects/<project>/*.jsonl`. Setting
  [`CLAUDE_CONFIG_DIR`](https://code.claude.com/docs/en/env-vars)
  selects a different profile. Use an absolute directory and a distinct
  `GAAL_HOME` for each profile. An empty override or a missing directory
  never falls back to the default tree. A session may start
  with an ID alone. Later rows supply the working directory, client version
  and model. A placeholder such as `<synthetic>` is excluded from the model.
- A tool completion in a user envelope belongs to the current turn. The
  successful fixture includes an initial question, four tool calls and a
  resumed question. Gaal counts two prompts, attributes the tools to the
  first and preserves both answers. Usage counts come from the local fixture.
- An assistant record explicitly marked `isApiErrorMessage` produces an
  error fact without a tool invocation or process exit code. Its original
  message appears once in the transcript. Ordinary reply text alone cannot
  create this error. An older 2.1.199 fixture retains an API error even
  when the CLI saved no user message. It has zero user turns. A history
  snapshot by itself still produces no session.
- A tool result contributes only strings or explicitly labeled text blocks
  to rendered content. Image data and unknown objects are omitted.
- Changed Claude files replay from the beginning so tool results, repeated
  usage IDs and resumed turns reconcile with earlier records. Unchanged
  files keep the fast skip. For a same-size rewrite, use a forced refresh.
  `cargo test --test claude_replay` compares normal and forced imports.

## Reproduce

```sh
cargo test --test claude_code
```

This exercises native parsing, transcript rendering, two forced index passes,
command attribution, file attribution and the API failure in a disposable
home. The matching agent-mux experiment also has a real-client test. From
that checkout, select the locally built executables.

```sh
python3 tests/axeval/claude_loopback.py --agent-mux ./agent-mux --claude /path/to/claude --gaal /path/to/gaal
```

Only the transcript can supply Gaal facts. A CLI turn-limit result confined
to standard output may only be available to the dispatcher. The probe covers
[headless sessions](https://code.claude.com/docs/en/headless) with saved
transcripts. Provider access, interactive UI, subagent trees and other CLI
versions remain outside this verification. An existing index needs a fresh
Claude backfill with `--force` to apply the changed prompt counts to old rows.

## Historical child sessions

A modern child normally lives under `<session>/subagents/agent-<id>.jsonl`.
Some older clients placed it beside the parent JSONL. For the flat layout,
Gaal requires a matching native agent ID, a positive sidechain marker, a
valid parent UUID and its regular JSONL in the same project. Header inspection
stops after 30 lines or 1 MiB. A nested file takes priority over a flat copy.
A shortened ID must identify a single file and a single parent result.

Keep a separate test index. After indexing the parents, run
`gaal index recover-orphans --dry-run`. The preview can read an empty
index without creating it. Actual recovery is a separate write that may
create placeholder rows for missing parents. Check the JSON error count,
then preview again. A zero count on the second preview confirms that no
eligible child file is still awaiting recovery. A placeholder contains no
recovered parent transcript.

Repeated helper prefixes cannot safely identify siblings. Gaal preserves the
existing identifier for the same source path, respects legacy 12-character
IDs when naming transcripts and checks each new ID against stored sessions
and aliases. Ordinary hexadecimal agent IDs retain a short prefix when free.
Named helpers and collisions use a deterministic eight-character identifier
derived from the parent and complete agent ID. A conflicting parent is held
for review. These rules cannot restore bytes already deleted from disk.

When a standalone handoff and a linked child share a file, only the uniquely
linked child is refreshed. An imported handoff can stand in for a parent
when the stored ID and legacy marker agree, an actual handoff exists, the
row carries no indexed turns, tools or offset, and the parent prefix is
unambiguous. A verified flat child already occupying its parent's short ID
keeps its tags and history. In that case the exact parent file gets a
distinct key, which survives the parent's first real prompt.

Use separate tests for recovery and current client behavior. The historical
layout tests use synthetic files. They do not certify that the current
client emits the same layout.

```sh
cargo test --locked --test claude_recovery --test claude_flat_children
```
