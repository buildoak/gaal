# Gaal agent experience tests

These tests check how agents learn Gaal from public documentation and CLI feedback. Run the commands below from `tests/ax`. The optional harness uses Bash and Python 3.11+ with the standard library, including `tomllib`. Set `AX_PYTHON` to an interpreter path to override `python3`. Gaal itself has no new runtime dependency.

## Offline checks

```bash
./run-ax.sh --dry-run
./run-ax.sh --dry-run --layer 2 --task command-attribution --agents 1
"${AX_PYTHON:-python3}" -I -B test_runner.py -v
```

A dry run reads the scenarios and previews the dispatch settings. It calls neither Gaal nor Agent Mux and leaves outputs untouched, even in a fresh checkout. The regression tests use temporary homes and synthetic executables.

## Local Gaal check

Put the Gaal build under test on `PATH`. Use a disposable fixture profile with its own `HOME`, `CODEX_HOME` and `GAAL_HOME`. The error manifest includes tag and reindex attempts for deliberately missing IDs. Keep the profile separate from personal history and credentials.

```bash
./run-ax.sh --layer 1 --skip-judge
./layer1-errors/generate-errors.sh --pretty
```

Layer 1 collects 42 local cases. Its exit-code checks assume recent visible sessions, two IDs beginning with `a`, a substantive handoff for recent fallback and no sessions in the January 2020 test window. A session with no tools or commands must last at least 30 seconds to appear in default `ls`. Exit mismatches are shown on stderr and counted in `meta.fail` so the judge can inspect them. Check this count before interpreting a run. `--skip-dispatch` skips all model calls.

## Codex evaluations

**Model calls can incur cost and send fixture data to the configured provider.** Use a sanitized dataset. The complete run requests 47 dispatches. Check the available model and effort with `agent-mux config engines --json`. Use a current Agent Mux supporting `--codex-leaf`, and Codex CLI 0.177.3 or newer.

```bash
# One live task, one worker
./run-ax.sh --layer 2 --task command-attribution --agents 1

# All three layers, including both judges
./run-ax.sh
```

| Setting | Default |
| --- | --- |
| `AX_MODEL` | `gpt-6-luna` |
| `AX_EFFORT` | `high` for tasks |
| `AX_JUDGE_MODEL` | Value of `AX_MODEL` |
| `AX_JUDGE_EFFORT` | `xhigh` for both judges |

Each synchronous Codex worker runs in read-only mode with native agent tools disabled. One temporary context file bundles the public references and any input reports. The harness checks the process exit, terminal status, dispatch ID and response. Typed failures, timeouts, partial or truncated results and malformed report payloads stop the run. Existing output files for the failed stage may belong to an earlier run.

1. **Error quality** uses one judge to score each recorded case as `TEACHES`, `HINTS` or `CRYPTIC`. The rubric lives in `layer1-errors/judge-prompt.md`.
2. **First attempts** use three workers for each of 15 tasks. `--agents` and `--task` narrow the run. The worker sees the public skill and docs overview. Requests that would modify state use a preview or a proposed command. `first_command_matches` compares the first observed direct Gaal command to the scenario pattern. It is a heuristic and stays null when command evidence is unavailable. A completed dispatch alone does not prove success.
3. **Trace analysis** uses one judge to compare convergence, variance, recovery, missing commands and cost. It returns structured analysis and Markdown together. The local harness writes both reports. `--skip-judge` only skips the Layer 1 judge.

The task runner takes the worker ID from `metadata.session_id` or the persisted top-level `session_id`. It calls `gaal inspect ID --tokens` when available. Check `session_lookup` if the worker has yet to reach the index. The harness never backfills the index to find a worker.

## Adding New Tests

### New error path

Add an entry to `layer1-errors/error-manifest.toml`:

```toml
[[errors]]
name = "my-new-error"
command = "gaal newcmd --bad-flag"
expected_exit = 11
description = "What this tests"
```

Run `./run-ax.sh --layer 1 --skip-judge` and check `meta.fail` in `errors.json`. Commands use argument parsing without shell evaluation.

### New agent task

Add an entry to `layer2-tasks/tasks.toml`:

```toml
[[tasks]]
name = "my-new-task"
prompt = "The natural-language task description"
expected_command_pattern = "gaal.*expected.*regex"
agents_per_task = 3
category = "category-name"
```

## Output Artifacts

These files are generated run artifacts and are intentionally ignored by Git.
They can contain local paths, private session metadata, prompts, and handoff
paths from the machine that ran the harness. Keep reusable scenarios in
`*.toml` manifests or sanitized fixtures instead.

| File | Layer | What |
|------|-------|------|
| `layer1-errors/errors.json` | 1 | Raw error outputs with exit code validation |
| `layer1-errors/judgments.json` | 1 | AX quality ratings per error (TEACHES/HINTS/CRYPTIC) |
| `layer2-tasks/results.json` | 2 | Per-agent, per-task dispatch results and session metadata |
| `layer3-analysis/analysis.json` | 3 | Structured analysis (convergence, variance, recovery, cost) |
| `layer3-analysis/analysis.md` | 3 | Human-readable AX quality report |

## Exit codes

The manifest covers success (0), empty results (1), ambiguous IDs (2), missing IDs (3) and parse errors (11). For missing-index checks (10), use a separate empty fixture home.
