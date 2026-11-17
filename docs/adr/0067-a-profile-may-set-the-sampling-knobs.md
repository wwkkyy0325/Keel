# 0067 — A profile may set the sampling knobs

Status: accepted

## Context

A provider exposes two knobs beside the model id: `temperature` and `top_p`.
The kernel had nowhere to put them. A host that wanted a low temperature for
editing code and a high one for assembling a picture could only hard-code a
number and share it across every rig, which is the opposite of what a rig is
for: a file that says what this capability needs.

Two details made the change more than "add two fields".

- `temperature` is not an integer and not a boolean. `f32` looks sufficient and
  is not: `0.4f32` serialises to `0.4000000059604645`, so the value the profile
  wrote is not the value that reaches the wire.
- An unset knob and a zero knob are different requests. Sending
  `"temperature": 0.0` asks for a deterministic answer; omitting the key asks
  the provider for its own default. A `f64` with a default of `0.0` would
  silently do the first when the profile meant the second.

## Decision

- `[model]` accepts `temperature` and `top_p`, both optional, both `f64`.
- The range is checked when the profile loads: `0.0..=2.0` and `0.0..=1.0`.
  A value outside it is an error that names the file and the field, raised
  before a request is made — not a provider error after a turn has started.
- `ModelRoute` carries them as `Sampling { temperature: Option<f64>, top_p:
  Option<f64> }`, so a route built in code can say "leave it to the provider".
- Each wire writes only the knobs that are set. Nothing inserts a default.
- The mock model ignores both, which keeps a test's request body predictable.

## Consequences

- Sampling is a property of the rig, so two capabilities can share a model and
  ask for different answers.
- A profile that says nothing behaves exactly as before: no key in the body.
- A knob the provider does not implement stays a rig author's problem; the
  kernel does not pretend to know which providers honour `top_p`.
