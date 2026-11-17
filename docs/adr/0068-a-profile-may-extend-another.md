# 0068 — A profile may extend another

Status: accepted

## Context

Every profile in the host that consumes this kernel repeated the same eleven
lines: the provider, the model id, the endpoint, the credential variable, the
context ladder and the tool budget. Only the persona and a couple of numbers
differed. Five copies of a constant drift, and the copy that drifts is the one
nobody exercises: a wrong endpoint fails at use, not at load.

The schema already had an `extends` field, and parsing refused every use of it
with `profile inheritance is not supported in M1`. A field that exists and is
refused is worse than a missing one: it reads as a feature.

## Decision

- `[profile] extends = "<path>"` is resolved before the profile is parsed. The
  path is relative to the file that names it, and the parent is read the same
  way, so a chain of any shape works.
- Tables merge key by key. Arrays and scalars replace as a whole: a child that
  lists three stages gets its three stages, not its parent's plus three.
- The key is removed from the document before the struct is parsed. It is
  inheritance syntax, not a field, and the schema rejects unknown fields.
- A chain deeper than eight files, or a file that reaches itself by
  `canonicalize`d path, is refused with an error naming the file.
- A parent is an ordinary profile file. It may be loaded on its own, and it
  needs a `name` like any other.

Considered and rejected: environment interpolation (`${VAR}`) would make a
value invisible to a host that prints or checks a resolved profile;
a base compiled into the kernel would stop a rig from being self-describing;
implementing inheritance in the host would mean two parsers for one schema.

## Consequences

- A shared file holds the endpoint once. A rig file holds what makes the rig a
  rig, and `doctor` prints the merged result, so the effective value is still
  visible in one place.
- A merge is a shallow one per table. A child cannot say "add one item to my
  parent's array" and does not need to: those lists are short and they are
  choices, not accumulations.
- Inheritance does not survive the parse: what a host sees is a complete
  profile, indistinguishable from one written out in full.
