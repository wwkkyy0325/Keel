# ADR 0091 — a round before a tool call is shown beside the tool, not in front of the answer

## Status

Accepted and implemented in `keel-core` (`Answer.rounds`), in `keel-runtime`
(the driver sets the flag), in Keelson (`StoredTurn.process`, `TurnView.process`)
and in the desktop transcript.

Amends ADR 0089. 0089's rule — every round of a turn is part of the body —
stands; what changes is that a host can now tell which rounds were written on
the way to more work.

## Context

ADR 0089 joined every round of a turn into `Answer.body`, because rounds that
went on to call a tool carried findings that were otherwise lost. It recorded
the cost in its own consequences: "A model that narrates every step inflates
the body. The driver does not bound it yet."

That cost has a live example. A turn that added a line number to an edit
receipt ran seven rounds. Six of them were one line each, each followed by a
tool call:

```
Now the change. First the core function:
Now the three call sites:
Now multi_edit:
Now apply_edits:
Now update the tool descriptions and build:
Now the tests — the Drydock shape reproduced:
```

The seventh was the answer. The stored `answer` was all seven joined by blank
lines, so the reader's first screen was six announcements and the answer began
below the fold. The user reported it as a defect: the coordination text had
landed in the final answer.

The desktop already knew better while the turn ran. `RunningTurn.process` holds
"commentary from calls that went on to call a tool", the transcript folds it
with the reasoning, and `session.ts` resets `text` when a tool call arrives —
"the answer area only ever holds the call that actually finished the turn". The
distinction existed for a live turn and was thrown away by `turn-finished`,
because the stored turn had no field for it.

## Decision

1. `Answer` keeps every round in `body`, unchanged, and also keeps the rounds
   themselves in `rounds: Vec<AnswerRound>`, each with `tools: bool` — whether
   that round went on to call a tool. `append_round(text, tools)` appends both;
   `append_body(text)` is `append_round(text, false)`.
2. `Answer::reply()` returns the rounds that did not call a tool, joined by a
   blank line. When every round called one — a turn cut short, or one whose
   whole text was an announcement — it returns the body, so a reader that takes
   only this never sees nothing.
3. `Answer::commentary()` returns the other rounds, oldest first.
4. The driver sets the flag from the round's own tool calls:
   `append_round(&round_text, !calls.is_empty())`. A round that raises an
   interaction counts as text, not as commentary: a question is an answer.
5. Keelson stores `StoredTurn.answer` from `reply()` and
   `StoredTurn.process` from `commentary()`. `TurnView` carries both to the
   desktop, which folds `process` into the group that already holds the
   reasoning and the tool rows.
6. `set_body` — the wrap-up report and the cancelled/error fallback — becomes a
   single round with `tools: false`, so `reply()` and `body` agree there.

## Consequences

- The answer the reader sees starts at the answer. What the model said on the
  way is one click away, beside the tool rows it interrupted, which is where
  the live turn already put it.
- `body` still holds everything, so the segment record seed, the CLI host and
  the cancelled fallback lose nothing (ADR 0089's evidence is untouched).
- A reader of `StoredTurn.answer` — `search_history`, the session title, the
  record — now reads the reply. A turn whose every round called a tool still
  answers with the whole body.
- Sessions written before the field have no `process` and keep their joined
  answer: an old turn looks the way it did when it was written, and nothing is
  migrated.
- The classification is mechanical — did this round call a tool — and not a
  reading of the text. ADR 0089 rejected "drop rounds that announce the next
  call" as brittle; this is the same idea with the one signal the kernel has,
  and it does not claim the text is an announcement, only that it interrupted a
  call.
- A conclusion written immediately before a tool call ("findings … " then
  `git commit`) is commentary by this rule and folds. It is still in the body,
  still visible when the fold is opened, and still in `body` for every reader
  that joins both. The alternative — deciding by how the text reads — was the
  brittle rule 0089 rejected.
