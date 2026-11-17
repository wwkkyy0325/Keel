# ADR 0064 — a workspace walk has a budget, and says when it runs out

## Status

Accepted and implemented in `keel-runtime::tools`.

## Context

`MAX_GLOB_COLLECTED` and the search caps bound **hits**, not **work**. A
pattern with no match never fires them: `glob` with `path=/Users/deepspace` and
`pattern=.zshrc` walked the home directory to the end and took 64.8 s. The depth
cap (32) and the skip list do not help, because the root itself was the problem;
a root outside the project is walked to the end even at the "full access"
permission level.

`ignore`'s walker offers `max_depth`, `max_filesize` and filters, and no entry
budget, so nothing in the walk stopped it either.

## Decision

1. Both walkers — the serial one the glob tool uses and the parallel one
   `code_search` uses — share one `WalkBudget`: 200 000 entries or 5 s,
   whichever comes first.
2. An entry is counted before it is filtered, so directories count too. A tree
   of unreadable directories is as expensive as a tree of files.
3. A result that ran out of budget says so: `... stopped after N entries
   visited`. A truncated result that does not announce itself is a wrong
   answer, not a short one.
4. The budget is not a tool argument and not a profile field. A model cannot
   raise it; a root this large is a mistake, not a request. Raising the
   constant is a code change with a test.
5. The budget is checked on every entry, so a shared walk stops within one
   entry per thread rather than at the end of the tree.

## Consequences

- The worst case for one walk becomes seconds. A home directory returns a
  partial list and a notice instead of pinning a core for a minute.
- A legitimate monorepo above 200 000 entries now gets a partial answer. It is
  named in the output, and the constant is the one place to change.
- This bounds one call. A turn can still issue many calls; per-turn tool
  budgets are a separate question and stay where they are.
