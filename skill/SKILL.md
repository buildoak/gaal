---
name: gaal
description: Find, search and inspect local AI coding sessions, attribute changes, read transcripts or time windows, identify the current session, recall handoffs and maintain Gaal indexes for Codex, Claude Code, Grok Build, Antigravity, Hermes and Gemini.
---

# Gaal

Use the smallest faithful view. JSON is the default. Add `-H` for people.
Check `gaal <command> --help` against the installed binary before relying on new flags.
Without `ls --started` or `search --any`, expect older UTC-start or any-term defaults.

| Need | Start here |
|---|---|
| Work active today | `gaal ls --since today` matches indexed activity from local midnight. For UTC starts use `--started --tz utc`. Add `--all` for noise, `--skip-subagents` for top-level work. |
| Find text | `gaal search "release approval"` requires both terms in one fact. Use `--any` for either or `gaal search '"release approval"'` for the phrase. |
| Attribute work | `gaal who wrote --since 7d src/main.rs` or `gaal who ran cargo`. Use search with `--field commands` for command arguments. |
| Inspect evidence | `gaal inspect <id> --trace`, `--turns --commands` for Codex execution, or `--ids a1b2,c3d4` for a batch. `gaal resolve <id>` locates sources. |
| Read history | `gaal transcript <id>` or `gaal activity --since 1d` returns Markdown path metadata. Add `--stdout` to read it. |
| Codex approvals | `gaal activity --session <id> --events --view dialogue --since <RFC3339> --before <RFC3339>` returns users and explicit finals. Use `finals` for answers alone or `all` for commentary too. Join `turn_id` to `inspect --turns`. Several prompts can share one turn. |
| Recover context | `gaal recall "topic" --strict --format brief` searches generated handoffs. Check coverage and verify against source evidence. |
| Identify self | Run `gaal salt`, then `gaal find-salt <literal-token>` in a separate tool call. |

**Search retry** applies only to exit 10 with `A search refresh is pending. Results could be stale.`
Wait 2 seconds and repeat the identical command once. If still pending, report stale search.
Surface other errors immediately. Never infer missing history, use partial output or reindex automatically.

Prefer read-only queries. Index writes and tags need explicit scope. Preview
`gaal create-handoff <id> --dry-run` first. Actual generation can send content
externally and spend quota. Run it only with explicit approval.

For first use or upgrades, verify shell and scheduler binary paths and versions,
then run `gaal onboard --dry-run`. Follow [first run](references/first-run.md).
See [commands](references/verb-reference.md), [exit codes](references/exit-codes.md),
[troubleshooting](references/troubleshooting.md) and [Grok](references/grok-playbook.md).
For Gaal development read `AGENTS.md` and check real source shapes before changing parsers.
