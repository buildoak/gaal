# Codex history upgrade

Use this procedure for missing commands, archived rollouts or histories
indexed before native turn metadata was available. Current parsing covers
Codex CLI 0.177.3 and 0.178.0, including compacted and resumed conversations
that still have a local rollout. Model labels are read from the trace.
Older line formats can lack a native turn ID, model, effort or outcome.

## Inspect before changing anything

Check which binary, Codex profile and Gaal database the writer uses. An
explicit `CODEX_HOME` selects that profile. Its `sessions` and
`archived_sessions` trees are read in place. Gaal state lives under
`GAAL_HOME` or `~/.gaal`. Keep a separate state directory per profile.

```bash
gaal --version
gaal index status
gaal index backfill --engine codex --force --dry-run
```

The preview reports discovery candidates, physical input bytes, compressed
sources, historical gaps, moves and unmatched IDs. It leaves the database,
search snapshot and cursors alone. It does not decode every record.
Check free space for the database, temporary WAL, compressed source reads
and a second search generation. Review previous prunes. A forced rebuild
can recover intentionally pruned facts from disk.

## Rehearse in a private copy

1. Keep an untouched, consistent backup of the current Gaal home, configuration,
   indexed handoffs and working executable. Stop writers before copying or use
   SQLite's online backup facility for the database. Copying an open database
   file alone can lose WAL transactions. Keep these files private.
2. Set `GAAL_HOME` to a disposable private copy. Keep the same `CODEX_HOME`.
   Use the candidate by absolute path. Confirm `index status` reports the
   intended copy. A database-only copy can still point at original Markdown
   files. Do not generate handoffs or export transcripts into shared paths.
3. Run the preview again and review unknown or colliding identities before
   committing a repair in the copy. Run exactly one writer at a time.

```bash
gaal index backfill --engine codex --force
gaal index status
gaal index backfill --engine codex
gaal index status
```

A force pass scans history even when the source modification time predates
the last scan. A complete Codex force pass may consolidate a provably
duplicate, unowned legacy row and retain its old ID as an alias. Review
unmatched rows separately. Ordinary passes preserve existing tags, handoffs,
unrelated engines and pruned cutoffs. An unfinished force pass retains its
repair intent. Rerun the same scoped command after resolving a failed source.
A pending search refresh blocks search with exit 10 until publication finishes.

Some older desktop imports counted injected instructions and environment
blocks as user prompts. A setup-only rollout can replace those legacy facts
when the full thread ID, decoded length, prompt order, timestamps and text
match exactly. Evidence of a task, tool, token usage or native turn keeps the
replacement guard in force. Retain the previous snapshot and investigate any
mismatch before trying another repair.

## Consumer compatibility

Check any downstream reader of `inspect --tokens` and `ls --aggregate`.
[Codex estimates](formats.md#codex-usage) use JSON null for unknown cost.
Cache writes now occupy their own input bucket.

## Acceptance

- Require successful exit, zero errors, no pending search refresh and no
  unexplained retries or unresolved parent links. Review old unmatched IDs
  and orphaned tags against the original snapshot. Never reassign tags based
  on a similar suffix. Review [exact Codex tag links](commands/index-tags.md#index-repair-codex-tags)
  separately after checking index coverage. A preview from the rehearsal
  database cannot authorize changes to the live database.
- Reconcile source UUIDs against the current and archived trees. A compressed
  copy of the same UUID represents one thread. A catalog entry without a
  rollout cannot provide a transcript. Additional historical rollouts can
  exist outside the current Codex catalog.
- Check a known command with a recorded exit code and a resumed session
  that changed effort. Compare the native turn, model and effort in the
  evidence. Check a child without attributing its copied parent history.
- With the same source snapshot and time boundary, the first result and
  true total of a filtered search must agree at small and large limits.
  Inspect `match_kind` and `coverage` on recall. Missing or stale handoffs
  require a separate, authorized generation decision.
- Repeat the ordinary pass. Unchanged sources should add no rows.
  A running thread can grow or end mid-record. Verify the complete prefix
  and run another catch-up pass after the writer settles.

```bash
gaal ls --engine codex --all --effort persistent --since 30d
gaal ls --engine codex --all --turn-model gpt-6.3-astra --effort ultra --since 30d
gaal inspect <thread-uuid> --turns --commands
gaal search <known-word> --field prompts --since 30d --limit 1
gaal search <known-word> --field prompts --since 30d --limit 100
gaal recall <known-word> --strict --format summary
```

## Validation on the Codex branch

Run `cargo test --locked`, `cargo clippy --locked --all-targets -- -D warnings`
and `./tests/run-all.sh` in a clean checkout. The suite exercises compressed
history, moves, collisions, inherited child history, abort and recovery,
search limits, and handoff races. The [AX guide](../tests/ax/README.md)
separates local checks from optional live evaluations. Review the cost
and use a private synthetic profile before authorizing any live run.

In a separate December 2026 usability exercise, five independent
`gpt-6-luna` readers used the CLI without a command recipe. A fictional
archive had 850 distracting sessions, a misleading recent handoff and a
model change. All five recovered the decision, failed command, exit code
and correct Persistent turn. Three were also asked to plan recovery and
all three selected a read-only force preview. This small trial measures
discoverability on that fixture. The read-only harness denied two attempts
to preview a handoff, so it provides no evidence about actual generation.
After the trial, `inspect --turns --commands` gained a combined view and a
regression test.

## Cutover and rollback

After rehearsal, pause the scheduled writer, let it drain, take a fresh
backup and repeat the verified repair against the intended home. Verify
all executable paths used by shells and scheduled jobs. Resume the writer
only after the checks pass. If they fail, preserve the failed copy for
diagnosis, restore the previous executable and matching home together,
verify a known lookup and reconcile any intervening user changes before
resuming. A binary-only rollback can read the wrong search generation.

The repair runs locally. It neither installs a scheduler nor calls a model.
Keep shell arguments, prompts, rendered transcripts and diagnostic logs
private. Masking is best effort.
