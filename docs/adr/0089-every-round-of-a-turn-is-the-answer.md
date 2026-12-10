# ADR 0089 — every round of a turn is the answer

## Status

Accepted and implemented in `keel-core` (the `Answer` type) and in
`keel-runtime` (the driver). Supersedes ADR 0007 items 2 and 9.

## Context

ADR 0007 separated the answer from the transcript and defined `body` as the
latest assistant round that carried no tool call, replaced and never
concatenated: "text sent together with a tool call is narration and never enters
the body".

That rule is right about the *shape* of an answer and wrong about its
*content*. A turn that looks something up spends its findings in rounds that go
on to call a tool. The model writes down what it found, calls `web_search` or
`read_file` or `code_search` again, writes down the next finding, and only then
summarises. Every one of those rounds carried a tool call, so every one of them
was excluded, and the driver's single `stats.answer.set_body(&round_text)` at
the end of the turn kept whichever round happened to be last. The loop is at
`crates/keel-runtime/src/driver.rs`, in the round that reaches `DoneSignal`.

Measured on the 169 turns the reference host has stored
(`%USERPROFILE%\.keelson\sessions\*\*.turns\*.json`):

- 130 turns stored an answer shorter than a tenth of what their tools returned.
  The widest is session `c129015febcb5825` turn 9: 122 tool calls, 279 810
  characters of tool output, a 2 738-character answer.
- 7 turns ran between 6 and 92 tool calls and stored an empty answer. All seven
  are `Cancelled` or `Error`, i.e. they ended before any text-only round, and
  the existing cancelled/error fallback had no accumulated text to fall back on.

Nothing downstream could recover the lost rounds. `TurnOutcome.text` is the
transcript and is never persisted per turn; the host writes only
`TurnOutcome.answer.body` into the session (`Keelson/src/engine/mod.rs`), and
what the desktop shows while a turn runs is `running.process`, an in-memory
field that the `turn-finished` swap discards. So the findings were not merely
hidden from the result — they were gone, and a later `search_history` could not
find a turn by what it had discovered, because it matches on `turn.answer`.

## Decision

`Answer` grows `append_body(&str)`: trimmed text, appended after a blank line
when the body is not empty, one revision per non-empty round. The driver calls
it once per model round, before the round does anything with its text — a round
that calls a tool, a round that raises an interaction, the round that ends the
turn, and the round a continuation restarts. `body` is therefore every round of
the turn in the order the model wrote it.

`set_body` keeps its replace semantics for the two cases where a whole body is
written at once: the wrap-up report when the turn is cancelled or failed and
nothing is in the body, and the report when the body never arrived at all.

`revision` now counts rounds in the body rather than replacements of it.

## Consequences

- An answer keeps the narration that led somewhere ("I checked the two sources,
  they disagree on the date"), the excerpts the model quoted, the numbers it
  verified and the closing summary.
- A turn that ends on a tool call — budget spent, error, cancellation — has an
  answer: everything it had found up to that point.
- The body is longer than it was. It is still not the transcript: tool outputs
  stay in the host's `tools` rows, and `text` still holds the raw deltas.
- Everything that reads the answer downstream reads the findings now: the
  session history index, the segment record seed, a host that prints the turn.
- The wrap-up report is a round like any other, so it appears in the body once
  and also in `notes`, which ADR 0007 item 6 keeps unparsed.
- A model that narrates every step inflates the body. The driver does not
  bound it yet; a session file already keeps the transcript, so this is the
  smaller of the two.

## Alternatives rejected

- Keep the last round in `body` and add the other rounds in a second field: two
  fields every reader has to join, and the host is not the only reader.
- Drop rounds that only announce the next call, by matching text such as
  "let me": brittle across models and languages, and the announcement is often
  the finding.
- Keep the final round when it is non-empty and concatenate only when it is
  empty: the asymmetry is the bug. A summary written after a lookup depends on
  the lookup, and the two are only useful together.
