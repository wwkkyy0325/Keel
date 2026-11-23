# 0070 — An identical repeatable call is answered once per turn

Status: accepted

## Context

A turn asks for the same thing more than once. On this project's own session
data — 346 turns, 29,694 recorded tool calls — 961 calls (3.2%) repeated an
earlier call of the same tool with the same arguments inside the same turn, and
those repeats account for 9.3% of all tool wall-clock time. The distribution is
not even:

- `shell` alone is 392 of the repeats and 99.9% of that time (4,356 of 4,359
  seconds). Typical: `ls /tmp/vscode-arm64.zip` twelve times in one turn, the
  same `cargo check` in the same workspace six times.
- `read_file` repeats 22 times for a total of 0.0 s, so caching file reads would
  buy nothing measurable. The cost is in re-running commands.

The user-visible effect is not only latency: a repeated build or test run spams
the transcript, and every repeat is another chance for the model to read the
output slightly differently.

## Decision

- `Tool::repeatable(&self, args) -> bool` is a new trait method; the default is
  `false`. A tool opts in per call, because a tool that answers without side
  effects can still read state another tool has moved.
- The dispatcher keeps a memo whose unit is the turn. A new turn starts empty:
  a turn is one request and its follow-ups, and the workspace may have changed
  between turns by something the kernel never saw.
- The key is the tool name plus the arguments rendered with their lengths, so
  two different argument lists cannot collide. `ToolArgs` keeps its values in a
  sorted map, so equal arguments always render the same way.
- Any call that is not repeatable and whose risk is not `ReadOnly` clears the
  whole memo and bumps a write epoch. The memo cannot know which earlier answer
  a write invalidated, and a stale answer is worse than a repeated call.
- A read runs beside the rest of its batch. It remembers its answer only when
  the epoch has not moved since it was prepared, so a write that lands while a
  parallel read is in flight cannot leave an answer the write already
  invalidated.
- A cancelled call is not remembered: it was stopped from outside and would
  answer differently next time. A failed command *is* remembered for the turn —
  it answered what it will answer again.
- A reused call reports `reused: true` on `ToolFinished`. The field is not
  `serde::skip`ped: reuse is a fact about the turn and belongs in the record a
  host persists.

`ShellTool` is the only tool that opts in, and only through a command
classifier (`command::read_only`): a bare program on a small list (`ls`, `cat`,
`grep`, `rg`, `git`/`cargo` subcommands that only report, …). A path-qualified
program, an unknown program, `--fix`, `--output…`, `git commit`, `cargo run`,
`cargo test` (it executes the project's own code), a call the model marked
`mutates: true`, and a background call all answer "not repeatable".

## Consequences

- A repeated `ls`, `git status` or `cargo check` in one turn runs once. The
  second call reports the first run's duration, because that is what the answer
  cost; the transcript shows a `reused` badge instead of a per-call duration,
  since the second call did not spend one.
- The memo is per dispatcher, not per process: a host that builds one
  dispatcher per session gets one memo. Two conversations running at once do
  not see each other's answers, because the turn id keys the memo.
- A tool that opts in and is wrong about it can now return an answer a write
  invalidated. That is why the default is `false` and why the opt-in lives on
  the tool rather than in the dispatcher: the tool knows what its answer depends
  on, the dispatcher does not.
- Nothing is remembered across turns, so the win does not grow with conversation
  length. Extending the unit past a turn needs a source of invalidation the
  kernel does not have, and is not part of this decision.
