# Grok Build trace experiment

Codex remains the supported engine. This branch checks native Grok Build 1.0.112 headless sessions using a local test server. It makes no claim about account access, hosted models, billing, or other releases.

## Trace contract

Gaal reads one directory per UUID under `$GROK_HOME/sessions` or `~/.grok/sessions`. A supplied home takes precedence even when it contains no sessions. `summary.info.cwd` identifies the working directory. Older summaries fall back to `git_root_dir`, then discovery can decode the directory name.

The [native session guide](https://github.com/xai-org/grok-build/blob/main/crates/codegen/xai-grok-pager/docs/user-guide/17-sessions.md) describes `updates.jsonl` as the conversation log. Gaal reads visible updates first and falls back to `chat_history.jsonl` when visible updates are absent. The two histories never merge. Terminal errors and usage stay attached to the session even if a failure left no conversation. Gaal can index such a session with zero user turns.

- Count `turn_completed.usage` once per `prompt_id` when present. Its `inputTokens` includes cache reads and writes. Gaal separates both buckets. Reasoning is a subset of output. Per-model rows and `usage.json` add no tokens.
- A Grok prompt can contain several model calls. The displayed peak measures the largest prompt ledger across those calls. It cannot establish the maximum context of an individual call.
- Record a fixed error fact on an explicit `error` or `refusal` outcome. Keep retry diagnostics, task bodies, resource state, tool definitions, and private sidecar contents out of the index.

## Reproduce

Run `cargo test grok` from the repository root. The tests cover the old sanitized bundles and a new two-prompt session under `tests/fixtures/grok-1.0.112/`. The latter came from the signed macOS Grok CLI, build `87734434fd21`, with synthetic prompts and a loopback [custom model endpoint](https://github.com/xai-org/grok-build/blob/main/crates/codegen/xai-grok-pager/docs/user-guide/11-custom-models.md). Paths and IDs were replaced and unnecessary metadata removed.

The first prompt executed `printf GROK_TOOL_REPLY` and took two model calls. The resumed prompt took one. Each call reported 12 input tokens, including 5 cached, and 4 output tokens. Expect one command, two prompts, 21 uncached input tokens, 15 cache reads, 12 output tokens, and `/fixture/repo/app` as the working directory.

The companion agent-mux branch includes `tests/axeval/grok_loopback.py`. Pass `--gaal` with this branch’s binary to verify an actual local dispatch, resume, refusal and isolated indexing. Use a fresh index or intentionally reindex selected sessions when evaluating older rows. Existing rows retain their prior parser results until refreshed.
