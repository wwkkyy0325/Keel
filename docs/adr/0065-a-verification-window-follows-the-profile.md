# ADR 0065 — a verification window follows the profile, not a constant

## Status

Accepted and implemented in `keel-policy`, `keel-core` and `keel-runtime`.

## Context

`AcceptanceVerifier` ran every command check with
`COMMAND_TIMEOUT = Duration::from_secs(60)`, a constant in
`keel-runtime::verification`. The window is an inactivity window: any byte on
stdout or stderr resets it (`keel-runtime::command`), so a suite that keeps
printing is never cut off while a silent hang dies at sixty seconds.

Sixty seconds is the right default and the wrong ceiling. A repository whose own
check starts slowly — `cargo test` on a cold target directory, a
`docker compose` first boot, a TypeScript project building a cache — produces no
output for longer than that and was killed mid-start. The profile is the file
that already knows what the repository's checks are, and it had no way to say
"mine is slower". The only fix available to a host was to patch the host.

## Decision

1. The window is a policy question, so it lives on the `Policy` trait:
   `verification_timeout()`, whose default implementation returns sixty
   seconds. A host that does not care writes nothing.
2. A profile sets it in the section that already owns verification:
   `[verification] command_timeout_ms = 180000`. Absent means the kernel
   default.
3. `RuntimeConfig` carries the resolved `Duration`, and the driver passes it to
   `AcceptanceVerifier::with_command_timeout`. `AcceptanceVerifier::new` keeps
   the default, so a direct caller of the verifier gets the old behaviour.
4. The semantics do not change: it is still an inactivity window per command,
   not a wall-clock deadline for the check. `ToolLimits::tool_timeout` — a
   wall-clock deadline for the `shell` tool — stays a separate number, because
   the two measure different things.

## Consequences

- A rig can widen the window for its own repository; a rig that says nothing
  behaves exactly as before.
- `command_timeout_ms` joins `[verification]`, which is `deny_unknown_fields`,
  so a typo fails the profile instead of being ignored. That is deliberate: a
  silently ignored timeout is a check that dies exactly when it matters.
- A long window is a long wait for a genuinely hung check. It stays bounded by
  the turn timeout, and a user can cancel the turn.
- The two clocks still share the word "timeout" in prose; naming them
  `deadline` and `idle_window` is a separate change, tracked in the Keelson
  backlog.
