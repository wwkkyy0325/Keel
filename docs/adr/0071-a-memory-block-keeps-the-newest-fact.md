# 0071 — A memory block keeps the newest fact and says what it dropped

Status: accepted

## Context

`MemoryStage` turns a session's facts into one `[memory]` system block, capped
at a quarter of the context allowance (`(budget_tokens / 4).max(50)`). The cap
was never the problem. The fill was:

```rust
for fact in ctx.facts {
    let line = format!("- {} ({scope})\n", fact.statement);
    if used + tokens > budget {
        break;                      // one long line ends the block
    }
    text.push_str(&line);
}
```

Two defects, both invisible until the block overflows:

1. `ctx.facts` is `global ‖ workspace ‖ session`, and inside a scope it is the
   order facts were stored — oldest first (`StoredSession::all_facts`). Filling
   in that order keeps the **oldest** statement of a scope and cuts the newest,
   so the block remembered what the conversation had already superseded.
2. `break` dropped every line behind a line that did not fit, whatever their
   size. One long statement could hide a dozen short ones that would have fit.

Measured on this machine's session store — 16 snapshots, 13 of them carry
facts, 705 facts in total, all of them confirmed:

| conversation | facts | block tokens | longest line |
|---|---|---|---|
| `s-18e8be2c…` | 197 | 3 178 | 31 |
| `s-18e8b20ff…` | 125 | 1 943 | 31 |
| `s-18e86ba1…` | 147 | 1 879 | 31 |
| all others | ≤ 51 | ≤ 782 | ≤ 29 |

The largest block is 3 178 tokens against a quarter of 23 808 — a 32 000-token
allowance less the 8 192 output reservation the host subtracts — which is 5 952.
Nothing overflows today, with 1.9× headroom: the defect was one long-running
conversation away from firing, and the fix costs nothing while it does not.

Every stored fact is `confirmed`. The confirmed-first rule is therefore inert on
today's data; it is written for the case where an unconfirmed candidate is
stored beside a confirmed one, and a test pins it rather than the data.

## Decision

- **Sort before filling.** `global < workspace < session`, then `confirmed`
  first, then newest `segment_id` first, then `key` as a deterministic tiebreak.
  The scope order is the one the concatenation already had; the other three keys
  are new.
- **A line that does not fit is skipped, not terminal.** The budget and the
  quarter are unchanged: this decision is about who loses, not how much room
  there is.
- **A partial block says so.** When at least one line was skipped the block ends
  with `(N older entries were left out of this block)` and the stage emits
  `Event::FactsClipped { turn_id, kept, skipped }`. The model is the only reader
  that can act on a partial memory: told nothing, it answers "you never told me
  that" instead of checking the workspace; told the count, it can go and look.
- A block that keeps nothing at all is still no block (`None`), as before.

## Consequences

- A conversation whose facts outgrow the budget now keeps its recent state and
  loses its early history, which is the half that the turn's own transcripts and
  segments also carry.
- The ordering is stable across turns: two turns that see the same facts build
  the same block, so a provider's prefix cache is not invalidated by a sort that
  happens to land differently.
- A fact's `segment_id` is the sort key for recency, so a durable global fact is
  older than everything by construction and loses to a fresh session fact only
  when the scope rank says so — the two keys are not independent, and staying in
  a scope is what keeps a preference in the block.
- The count is reported, not enforced: a host that wants a smaller block lowers
  `budget_tokens`, and the stage drops accordingly.
