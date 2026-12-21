# Exit Codes — gaal

| Code | Name | When it fires | Agent response |
|------|------|--------------|----------------|
| 0 | Success | Command completed, output produced | Parse JSON from stdout |
| 1 | NoResults | Query matched nothing (empty result set) | Valid state. Broaden filters (`--since`, `--limit`) or check if index has data (`gaal index status`) |
| 2 | Ambiguous | ID prefix matches 2+ sessions | Provide more characters of the session ID, or use `gaal ls` to find the exact ID |
| 3 | NotFound | Session reference does not exist in index | Verify the full ID, unique prefix, or registered alias. May need `gaal index backfill` if the session is recent |
| 10 | NoIndex or SearchPending | Missing search index or pending publication | Check the exact error. Apply the [bounded retry](troubleshooting.md#pending-search-refresh) only to SearchPending |
| 11 | ParseError | Invalid input (bad verb, malformed flag, unparseable date) | Fix the command. Check verb spelling (`who` verbs: read, wrote, ran, touched, changed, deleted) |

## Stderr Format

After CLI argument parsing succeeds, non-zero exits emit a JSON error envelope:
```json
{"ok": false, "error": "descriptive message", "hint": "what to try next", "example": "gaal <correct invocation>", "exit_code": N}
```

All five fields are always present: `ok` (always `false`), `error`, `hint`, `example`, and `exit_code`.

Argument parser failures, such as unknown flags or missing required clap
subcommands, may be plain-text clap errors with exit code `2`. Do not assume
those parser errors are JSON.

## Reading failures

Keep stdout and stderr separate. Use stdout only after success. For human
output read the diagnostic on stderr. Exit 1 describes the selected query
and index snapshot only. A missing index or a pending refresh cannot
establish a miss.
