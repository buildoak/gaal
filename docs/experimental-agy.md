# Experimental Antigravity CLI traces

Current support remains limited to Codex. These checks cover the Antigravity
CLI 1.5.32 transcript format on macOS arm64. The fixture source was Google's
signed CLI with a disposable home, synthetic prompts and a loopback
[Gemini-compatible endpoint](https://antigravity.google/docs/install/).
No provider account or personal sessions were involved.

## Evidence and limits

The fixtures in `tests/fixtures/agy/v1.5.32` are short extracts of
`brain/<uuid>/.system_generated/logs/transcript_full.jsonl`. Paths are
synthetic. Setup text, settings and long diagnostics have been shortened.
The existing fixtures still exercise older named tool records and
`transcript.jsonl` fallback.

- A completed planner step carries its native model, uncached input,
  cache reads and output. Output already includes thinking. The index
  uses the first model observed. A resumed session contributes each
  planner step's usage once.
- A planner request alone proves intent. In 1.5.32 a tool result can be a
  `GENERIC` record without a tool name. Gaal pairs only one adjacent,
  consecutively numbered model request and result. A confirmed
  `read_file` or `write_file` supplies a path. A completed `run_command`
  requires an explicit exit code, including zero. A nonzero exit produces
  a command and an error even when the native step says `DONE`.
- A failed or denied tool request alone cannot prove a file action or a
  process launch. An explicit failure overrides a `DONE` label.
  Provider errors retain a fixed label and recognizable HTTP status codes.
  The full diagnostic stays in the original trace.
- Simultaneous tool plans and ambiguous matches stay unattributed.
  Directories containing only chunk files, encrypted session stores,
  authenticated remote agents and other CLI versions remain unverified.

## Replay

```sh
cargo test agy
```

The optional `tests/axeval/agy_loopback.py` in the matching agent-mux
experiment can also check a freshly built Gaal executable with `--gaal`.
It creates a disposable index. The test requires a compatible CLI for a
real executable check. A skip is not evidence of compatibility.

For an existing local index, inspect the scope first with
`gaal index backfill --engine agy --force --dry-run`. Reindexing with
`--force` replaces derived facts for this engine.
