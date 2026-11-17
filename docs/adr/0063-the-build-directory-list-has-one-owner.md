# ADR 0063 — the build-directory list has one owner

## Status

Accepted and implemented in `keel_runtime::is_skipped_directory`.

## Context

Two lists of directory names decided where a workspace walk stops: the search
tools' `is_skipped_directory` (20 names) and the host's test discovery (9 names
plus every dot directory). They had already drifted in both directions.
`vendor/` was skipped by search and walked by test discovery, so a vendored Go
module's `go.mod` could be offered as a project of its own and become a
verification command. `site-packages` and `__pypackages__` were the other way
round: skipped when looking for tests, walked by `code_search`.

A third list exists in the host's checkpoint file count, and it is deliberately
different: a checkpoint has to capture what `git add` would, so a checked-in
`vendor/` tree still counts.

Every such list is a guess at other people's directory names and can never be
complete. The real owner already exists and the walk already honours it:
`.gitignore`, `.ignore` and the global git excludes (`git_ignore`, `ignore`,
`git_global`, `git_exclude`). The list is the fallback for a workspace that has
none.

## Decision

1. `is_skipped_directory` is public and is the single owner of the names that
   mean "build output, a cache, or somebody else's dependency".
2. The list is the union of the two former lists: `site-packages`,
   `__pypackages__` and `.cache` join it, and nothing is removed.
3. Test discovery in the host delegates to it and adds only the rule it needs
   for itself: no project keeps its own tests in a hidden directory, so hidden
   directories are skipped there even though search reads them
   (`.github/workflows` is searchable).
4. The checkpoint count keeps its own list. It answers a different question —
   what a restore must reproduce — and skipping `vendor/` there would let a
   large dependency tree pass the size guard that exists to stop a multi-minute
   `git add`.

## Consequences

- A vendored module is no longer discovered as a project, so its manifest
  cannot become a verification command.
- `code_search` and `glob` no longer descend into `site-packages`,
  `__pypackages__` or `.cache`.
- A new ecosystem adds its directory name once, in the kernel, and both the
  search tools and the host's walk follow.
- If a repository's `.gitignore` is wrong, the walk still skips the absolute
  names. That is the price of not making search depend on a file the project
  may not have.
