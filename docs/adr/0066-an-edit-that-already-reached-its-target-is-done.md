# ADR 0066 — an edit that already reached its target is done, not an error

## Status

Accepted and implemented in `keel-runtime::tools`.

## Context

`edit_file` had two ways to fail at a request whose target state was already
reached:

- `old` occurs more than once and `replace_all` is not set — an `Ambiguous`
  failure. A model that retried the same edit after a partially applied change
  saw this, even though the change was already in place.
- `old` and `new` are the same text — the replacement is a no-op, but the tool
  still backed the file up into the trash and reported "1 replacement".

Both turn a reached target into work for the model: it reads the file again,
works out that its edit landed, and tries something else. In the second case the
host also pays a trash entry for identical bytes.

A live turn showed the shape: the file already contained the string, the model
resubmitted the same snippet, and the failure looked like a problem with the
file rather than a completed step.

## Decision

1. `apply_edit` reports `Unchanged` when the snippet is present **and** the
   replacement text equals it, whatever the match count. It is checked before
   ambiguity for that reason: the target state is reached either way.
2. `edit_file` returns success with "… already contains the target text;
   nothing was written". No backup, no write, no ledger update.
3. `multi_edit` and `apply_edits` skip that entry and apply the rest. When every
   entry is skipped, `multi_edit` reports "… already contains every target
   text; nothing was written" and `apply_edits` reports zero changed files.
4. `Missing` (the snippet is not in the file) stays a `NotFound` failure, and a
   genuine ambiguity — `old` occurs twice with different replacements requested
   by `replace_all = false` — keeps failing. Only "the answer is already here"
   changed sides.

## Consequences

- An idempotent retry costs one call and no disk write. A model that lost track
  of its own edit is no longer turned into a repair loop.
- A caller can no longer detect a no-op by looking for an error; the message
  says so, and the file's bytes are unchanged either way.
- `apply_edits` with nothing to do reports "edited 0 file(s)", which reads
  correctly but is worth watching: a rig that expects a write will not fail on
  it.
