# 0069 — A turn buys a bounded number of terms

Status: accepted

## Context

A segment keeps a set of terms. It is written once per turn, from the turn's
input, and it is what every later question is compared against: the topic
overlap that decides whether a new input opens a segment, and the lexical recall
that pulls an absorbed segment back.

Nothing bounded it. On a real 495 KB conversation, one segment held 15,578 terms
in 155 KB — 53% of the whole snapshot and 31% of the file — because two turns
had pasted a log. Ten thousand of those were two-character CJK bigrams, the rest
line numbers, hashes and identifiers such as
`021794878531744295492bf4fae3051b4480808ec74710fee1034`. The rest of the
session's sixteen segments held between 1 and 155 terms each.

Size is the visible half. The other half is quality: recall scores an overlap
between the input and a segment's terms, so a segment saturated with `000`,
`009` and `03s` matches on accident and outranks the segment that actually holds
the answer.

## Decision

- A turn adds at most `TERMS_PER_TURN_CAP` (128) distinct terms to its segment.
  The budget is spent in reading order, so the start of a pasted dump — the part
  that names what the turn is about — is kept and its tail is dropped.
- A token longer than `TERM_MAX_CHARS` (40) is not a term. A hash, a base64
  blob or a minified line is an identifier, not a word, and no useful question
  shares one.
- These limits apply to segment terms only. `terms` is still uncapped when it
  builds a recall query, so a long question is matched in full against what the
  segments kept.

## Consequences

- A pasted build log costs 2 KB in the snapshot instead of 155 KB.
- The 12-turn segment cap times the 128-term turn cap bounds one segment at
  1,536 terms, so a segment's contribution to the snapshot no longer depends on
  what was pasted into it.
- A term past the 128th of a turn is not recallable. Recall is a hint that pulls
  a memo and an excerpt back into context, not a completeness guarantee, and the
  verbatim turns stay in the host's storage.
- Existing snapshots keep the terms they already carry: the cap applies to the
  turns recorded after the upgrade. A conversation that was already saturated
  shrinks as its segments are rewritten.
