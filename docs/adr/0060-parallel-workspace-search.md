# ADR 0060 — `code_search` walks the workspace on every core

## Status

Accepted and implemented in `code_search`.

## Context

ADR 0029 gave `code_search` and `glob` an ignore-aware walk on a blocking
thread. The walk itself was still serial: one thread visited every file and
ran the per-line match over the whole tree. A search that finds few matches —
the common case when the model is looking for something that is not there —
scans the entire workspace, so the scan pinned a single core for its whole
duration while the turn waited on it.

Measured on a 10-core machine over 12 000 files of 200 lines (2.4 M lines,
needle absent, so every file is scanned), reading each file from the OS cache:
207 ms serial against 87 ms parallel, 2.4x. The remainder is file I/O; a tree
whose text is already hot scales further with the core count.

## Decision

1. `code_search` visits files with `ignore`'s parallel walker
   (`WalkBuilder::build_parallel`), one visitor thread per available core.
2. Visitors share one match buffer behind a mutex and one scanned-line counter
   behind an atomic; each file's matches are collected locally and appended
   once, so the lock is taken per file, not per line.
3. Order stays independent of visit order: the result is sorted by path and
   line after the walk and then cut to `max_results`. A thread that sees the
   cap returns `WalkState::Quit`, other threads stop on their next file, and
   any overshoot is trimmed after the sort, so the cap is exact and the
   `stopped after N matches` note stays truthful.
4. Cancellation still stops the walk: a visitor that sees a cancelled token
   quits, and the result reports the cancellation.
5. `glob` keeps the serial walk. It collects file metadata only and sorts by
   modification time, so parallelism would buy little and complicate the
   newest-first order.
6. The walk configuration lives in one function, `workspace_walk`, used by the
   serial and the parallel walker, so the two cannot drift apart.

## Consequences

- A fruitless or sparse search uses every core instead of one, and its wall
  time drops roughly with the core count until file I/O dominates.
- Result order no longer depends on which thread visited a file first, which
  also makes output stable across runs.
- A cancelled search may finish the files already in flight before it stops.
