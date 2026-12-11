# ADR 0092 — a write being approved shows what it would change

## Status

Accepted and implemented in `keel-core` (`Tool::change_preview`), in
`keel-runtime` (the dispatcher and the four write tools).

## Context

A confirmation card said where, not what. `PermissionRequest` has carried a
`detail` field since the gate was written, and only `shell` and `launch_app`
filled it — with the command line and the program. The four tools that rewrite
a file — `edit_file`, `multi_edit`, `apply_edits`, `write_file` — all returned
`detail: None`, so the card read:

```
Allow `edit_file` to write `D:\work\src\app.ts`? the path is outside the workspace
```

The reason is about the *location* of the write. The question a person is
actually answering is about its *content*: which lines move, and to what. The
user asking for this said it plainly — "这个我也大部分情况不知道具体那几行要改动"
— they do not know which lines will change either, so the card has to say.
Approving a write with no view of the change is a decision made blind, and the
one case where it matters most is the case ADR 0090 was written for: a snippet
that still matches something, just not where the model meant it to.

## Decision

`Tool` gains one method with a default:

```rust
fn change_preview(&self, args: &ToolArgs, path: &Path) -> Option<String> { None }
```

The dispatcher calls it in exactly one place: the `Confirm` branch of
`check_permissions`, after the path has been resolved and confined, and only
when a question is going to be asked. The result goes into
`PermissionRequest.detail`, which `permission_prompt` already appends below the
question. A tool that returns `None` is shown as before.

What each tool says:

- `edit_file`, `multi_edit`: every line the snippet covers with its number in
  the file as it is on disk now, prefixed `-`, then the replacement's lines,
  prefixed `+`. A snippet that matches in more than one place says so and
  whether one or all of them are replaced.
- `apply_edits`: one request per file already, so each card shows only the
  hunks that land in the file it names.
- `write_file`: a whole-file write has no hunk, so the card gives the shape —
  `rewrites 230 line(s) as 245; first change at line 12` and that line both
  ways, or `creates a new file with 40 line(s)`.

A snippet that no longer matches prints `the snippet is not in the file as it
is now; this edit would fail`. That is the cheapest place to learn it: the
model's `old` text drifting away from the file is the failure ADR 0090 named,
and knowing it before the write is better than reading it in the tool result.

Both sides are capped (12 lines each, 3 edits per card) so a whole-file snippet
cannot fill the card.

## What this deliberately is not

- **Not an authorization input.** The preview is display text. Nothing in the
  gate reads it, and a preview that fails to read the file (`None`) changes no
  decision.
- **Not a read.** `read_for_preview` calls `std::fs` directly and records
  nothing in the `ReadLedger`, so a write the user denies leaves the ledger
  exactly as it was (ADR 0020). Recording the read would be a silent way to
  make a later write legal.
- **Not on the hot path.** An allowed write never builds a preview: in
  `WorkspaceAuto` the confirm branch is only reached outside the workspace or
  on a secret-shaped path, and `FullAuto` never reaches it at all.

## Alternatives rejected

- Put the hunk in the prompt string from inside `permission_requests`: that
  function has no workspace root (the dispatcher resolves the path afterwards),
  and it runs for every write, including the ones nobody is asked about.
- Emit the preview as its own interaction field: the host already renders
  `prompt` as pre-wrapped text, and a second field would have to be plumbed
  through every host for one card.
- Diff the whole file: `write_file` on a 5 000-line file would put the file in
  the card. The first difference and the line counts answer the question.

## Consequences

- The card for a write is taller. A confirmation is rare enough that this is
  the right trade; `Approve` was previously offered with less information than
  the tool result would carry a second later.
- A host that shows `detail` verbatim (the reference desktop does, through
  `interaction.prompt`) needs no change.
- Two reads of the same file can now happen when an edit is confirmed and then
  runs. The second is the one the ledger checks.
