# ADR 0061 — a background row names its command, and its clock stops

## Status

Accepted and implemented in `LocalBackgroundTasks`.

## Context

A host shows the commands that outlived their tool call as rows beside the
turn that started them. The snapshot it polls (`BackgroundSnapshot`) carried
`program` only, so every row read `sh` or `python` and the user could not tell
a dev server from a build. The arguments lived in `Running`, where no host can
read them.

The same snapshot reported `duration_ms` as `started.elapsed()`. That is the
runtime of a command that is still running; once the process exits, the value
keeps counting until the task is drained at the next safe point, so a finished
row displayed a clock that never stopped. `BackgroundResult` computed the same
value at drain time, which is the wait, not the run.

## Decision

1. `BackgroundSnapshot` carries `command`: the program and its arguments,
   joined by spaces, capped at 400 characters and passed through
   `redact_secrets`. It is display text for the row, not input for a shell —
   arguments are not quoted, and the field is never executed.
2. `Running` records `ended_ms` the first time an exit is observed
   (`finish()`). `runtime_ms()` reports that value once set and `started.
   elapsed()` before it, so both `snapshot` and `drain` report how long the
   command ran, not how long ago it started.
3. `BackgroundResult` uses the same frozen runtime; its shape is unchanged.
4. The start event keeps `program` only. The snapshot is the row's source, so
   an event-log change would have widened the persisted format for nothing.

## Consequences

- A host row can say `sh -c npm run build` instead of `sh`, and a finished row
  shows a final runtime that stops moving.
- A row that has already exited keeps its runtime across polls, so an idle
  host poll can compare its rows and skip re-rendering.
- Argument text reaches the host and the screen. Secrets in a command line are
  redacted by the same rule the event log uses; a value that is not recognised
  as a secret is still shown to the user who typed it.
