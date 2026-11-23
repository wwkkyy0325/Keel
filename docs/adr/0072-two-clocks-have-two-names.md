# 0072 — Two clocks have two names

Status: accepted

## Context

A tool call is bounded by two different clocks, and until now both were called
"timeout":

| what was measured | old name | where |
|---|---|---|
| wall clock for one call | `tool_timeout` | `TurnLimits`, 300 s default |
| wall clock a tool may claim | `Tool::timeout()` | per call |
| silence before a command is stopped | `CommandSpec::timeout` | per command |
| silence before a check is stopped | `[verification] command_timeout_ms` | profile |
| silence before a check is stopped | `RuntimeConfig::verification_timeout` | config |

The two are not variants of one thing. The first is a stopwatch the dispatcher
starts when the call is dispatched and does not reset: a `cargo build` that
prints for ten minutes dies at 300 s. The second is an inactivity window that
resets on every byte: the same build survives as long as it prints.

The reason this mattered outside the code: when a call was stopped, both paths
built a `ToolError` whose message read `tool call exceeded N ms`. A reader — a
user or the model — could not tell which clock had fired, so the obvious repair
(add a timeout) was as likely to be wrong as right. `ToolError::timeout` was the
constructor for both.

## Decision

Rename so the name says which clock it is:

| new | replaces |
|---|---|
| `TurnLimits::call_deadline` | `TurnLimits::tool_timeout` |
| `Tool::call_deadline()` | `Tool::timeout()` |
| `ToolDispatcher::effective_deadline` | `effective_timeout` |
| `CommandSpec::idle_window` | `CommandSpec::timeout` |
| `[verification] idle_window_ms` | `command_timeout_ms` |
| `RuntimeConfig::verification_idle_window` | `verification_timeout` |

- `call_deadline` is wall clock per call and is a ceiling: a tool that declares
  a longer one gets `max(declared, session)`, which is what the dispatcher
  already did under the old name.
- `idle_window` is silence. It is a separate number on a separate path, and it
  never extends the call deadline above it.
- The two constructors are separate: `ToolError::deadline()` says
  `tool call did not finish within N ms`; `ToolError::idle_window()` says
  `no output for N ms; the command was stopped`.
- `command_timeout_ms` stays as a serde alias on the profile section. It never
  was a wall clock, and a rig file written for the old name must keep resolving:
  a profile that stops loading makes the rig vanish from `doctor` without an
  error the user sees.
- `keel doctor` prints both numbers per rig (`call 300 s  check idle 120 s`), so
  the values that decide a stop are visible without reading a profile.

## Consequences

- A stopped call now names the clock that stopped it, and the repair is a
  different one for each: a longer `call_deadline`, or a command that prints.
- Hosts must rename the method on every tool they implement; this is a breaking
  change to the tool trait, taken under the same major version as the rest of
  the interface because the shape did not change, only the meaning made legible.
- The alias is the only compatibility left. A host that reads the profile struct
  directly sees the new field name only.
- The defaults did not change: 300 s per call, 60 s of silence for a check.
