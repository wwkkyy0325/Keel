# ADR 0076 — a carried task list is context, not work

## Status

Accepted and implemented in `keel-runtime`, with the flag on `TodoList` in
`keel-core`.

## Context

The driver restarts a turn whose model stopped while the task list still had
unfinished items (ADR 0009). The list belongs to the session, not to the turn:
it survives the turn, the process and the session file, and `TaskStateStage`
pins it into every context so the model always sees it.

Those two facts combine badly. A turn can end with items still open — six
continuations spent, the call budget gone, the user cancelled, the process
quit — and the next question then arrives with a list that says "finish these".
The driver carries out that instruction instead of answering the user: it
appends "The task list still has unfinished items … Continue with the next item
now, in this same turn", and a model that has just written a correct answer
writes the previous task's completion report over it. Nothing in the kernel
separated an item this turn was working from an item a finished turn had
abandoned; `TodoList` recorded no ownership of any kind.

The host cannot repair this. Keelson opens an engine per session and the persona
is the only lever it has: a prompt asks, and the injected user message overrules
it on the next round. A prompt rule was added there first and it is worth
keeping, but it is the weaker of the two guarantees.

## Decision

`TodoList` grows `carried: bool`, `#[serde(default)]` so a stored session still
loads. The driver maintains it: `carry_leftovers()` is called when a turn ends
and marks the list when it finished with a pending or in-progress item, leaving
it unmarked when the list closed or every item is terminal. `reset()` clears the
flag with the items.

`unfinished_todos()` returns `None` for a carried list whose `revision` still
equals the revision the turn opened with. The revision is how the model's intent
arrives: every add, status change, removal and close bumps it, and `run` records
the opening value in `todo_revision_at_start`.

A carried list is therefore not deleted, not closed and not hidden. It stays
pinned, the model can read it, and a user who says "continue" sees the items
picked up — which moves the revision and re-arms the driver for the rest of that
turn. What the list loses is the coercion.

## Consequences

- A new question is answered as a new question, whatever the previous turn left
  open.
- The continuation loop still spends its six restarts inside the turn that
  created the items, and still drives any list the model is actively working.
- A host that seeds a plan immediately before a turn is unaffected: the items
  are not carried yet, so they drive the turn exactly as before.
- A cancelled or failed turn marks its leftovers carried, so an interrupted
  request does not hijack the next one, and the items are still there to resume.
- Users who relied on the old behaviour — send anything, and the agent keeps
  grinding the old list — must now say "continue". That is the point.
- The flag is per list, not per item: once a turn ends, the whole open list is
  carried. Per-item ownership would need a turn id on `TodoItem` and a session
  format change, which this decision does not pay for.
