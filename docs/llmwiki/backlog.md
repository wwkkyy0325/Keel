# Backlog

Items raised during design that are intentionally deferred. Each item states
the trigger that makes it worth doing. "Later" means "not on the M2 critical
path", not "never".

## Context

The stages ADR 0006 describes are built and running in a live host:
`BuildCtx.history` carries the unsealed segment verbatim at the detail share the
governor picks (`governor.rs`), sealed segments become records that recall may
pull back under a cap of a quarter of the remaining budget (`context.rs`), the
memo is rewritten every third seal inside 256..4096 tokens, and the budget
doubles up to `max_budget_tokens` when a call does not fit.

- **The memory stage fills oldest-first and drops the newest in silence.** The
  block stops at a quarter of the stage allowance (`MemoryStage::build`,
  `context.rs`), so facts cannot crowd out history — but it walks
  global → workspace → session in insertion order and `break`s, so the facts that
  fall out first are the most recent session ones. The largest conversation in
  the Keelson state directory carries 197 facts, 39 KB, about 9.8 k tokens
  against a quarter of what the stages ahead of it leave — at most 16 k of a
  64 k working set (2026-11-23). That is one
  conversation's growth away from hiding a fact the user just stated, with
  nothing saying so. The next step is to keep the newest first — and any fact
  that is confirmed or user-explicit ahead of the rest — and to report how many
  were left out, rather than lowering a cap.
- **`L2`/`L3` compression stays model-free.** The ladder rewrites the memo with
  the model only above that level. Whether the model should also write the
  record is the question in `tasks/m3-summarization-research.md`; it is
  research, not a scheduled step.

## Profiles and prompts

- **Base profile / `default.toml`.** Decided: `[profile] extends` is
  implemented (`resolve_extends`, ADR 0068) and a host keeps what its profiles
  share in one fragment — Keelson does it in `profiles/live-base.toml`. What is
  not decided is whether the kernel ships a default profile of its own.
  Trigger: a third host, or the same setting changing in every profile of every
  host.
- **Prompt systemization.** Prompts are minimal placeholders. Trigger: a real
  eval failure caused by missing instructions. Do not write a large persona
  before the first end-to-end run.

## Prompt conventions (decided)

- Prohibitions come first; recommended behavior comes after.
- Instructions are written in English.
- Entity names, identifiers, file paths and user-provided text keep the
  entity's own language and spelling. Do not translate or transliterate them.

## Pipelines and registries

- **Unified pipeline registry.** Context stages are assembled in the host with
  `ContextBuilder::new`; tools use `ToolRegistry`; compaction and verification
  are not registry-driven. Trigger: a second host, plugin packs, or more than
  about four stages. A read-only listing command can be added earlier if
  discoverability becomes the actual pain.

## Verification

- **Human verification and deferred acceptance items.** Trigger: M5, or the
  first plan that needs user sign-off.

## Execution safety

- **OS-level command sandbox.** `shell` runs allowlisted programs with fixed
  arguments and a visible confirmation prompt, but it is not a filesystem or
  network sandbox: an approved program can still read paths outside the
  workspace. The hard deny list does not parse command arguments. Trigger: M5,
  or the first external/untrusted workspace. Until then, `workspace_auto`
  requires confirmation and `full_auto` is an explicit trust decision.
