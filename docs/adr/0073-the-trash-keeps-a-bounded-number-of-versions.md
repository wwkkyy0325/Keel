# 0073 — The trash keeps a bounded number of versions

Status: accepted

## Context

`TrashStore` grew a version per edit and never lost one. Measured on this
machine:

- 11 projects, **4 446 versions**, **122.3 MB**, **937 distinct originals**.
- Versions per original: min 1, median 2, max **196** — one HTML file was backed
  up 196 times, one Rust source 91 times, one markdown file 86 times.
- The oldest version is 10 days old.

The trash is a second copy of the workspace. Unbounded, it becomes a third: it
doubles the disk a project occupies and it grows with edits rather than with
anything the user asked for.

There was no way to bound it. `TrashStore` had `backup`, `discard`, `list` and
`find`; nothing removed an old version, and a host that writes its own backend
had no contract to write against.

## Decision

- `TrashStore::prune(&Retention) -> Result<PruneReport>` is a trait method whose
  **default removes nothing**. A backend that never heard of retention is not
  asked to guess at it.
- `Retention { versions, max_age }`, built with `Retention::policy(versions,
  max_age)`:
  - `versions` is how many versions of one original path are kept, newest
    first. `0` keeps every version.
  - `max_age` drops a version whatever its rank. `Zero` keeps every version
    regardless of age.
  - `Retention::default()` is `{ 0, 0 }`, the do-nothing policy.
- A version means one backup of one path. Grouping is by the `original` recorded
  in the entry's meta sidecar, not by the stored name: the stored name carries a
  timestamp and would make every version its own group.
- The meta sidecar is removed with its data file. A sidecar left behind is an
  entry `list` would report with no bytes behind it.
- `PruneReport { removed, bytes }` is returned so a host can log what a prune
  cost.
- Ranking uses the id's `millis-counter` prefix rather than a string sort: a
  plain sort misorders the counter at two digits.

The kernel picks no number. Measured cost of a policy on the data above:

| kept per path | files | bytes |
|---|---|---|
| 3 | 41% | 26% (31.4 MB) |
| **5** | **51%** | **35% (42.6 MB)** |
| 10 | 64% | 48% (59.1 MB) |

The age bound does nothing on today's data — nothing is older than 30 days — so
it is a guard against the path that is written once and never touched again, not
a working part of the policy.

## Consequences

- A host decides the numbers. Keelson keeps five versions and thirty days
  (ADR 0073 there); the kernel only provides the mechanism and the report.
- Pruning is a full scan of the meta directory, which is one small file open per
  version. That is cheap once per process and not cheap per turn, so when to run
  it belongs to the host (see the Keelson ADR).
- A version dropped by rank is gone; there is no second level of archive behind
  it. The rank exists to make that acceptable: five versions of one file is
  enough to undo an edit made twice, which is the case the trash is for.
- `discard` and `backup` still never prune. A tool call cannot lose an undo
  point as a side effect of saving a new one.
