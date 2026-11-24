# ADR 0075 — a stream that never spoke is asked again

## Status

Accepted and implemented in `keel-runtime`, with the adapters' backoff widened in
`keel-model-openai` and `keel-model-anthropic`.

## Context

`StreamCut` carries `retryable: true`, and nothing honoured it. The driver's
resend condition inside a stream was `failure.code == ErrorCode::InvalidResponse`
— a malformed tool call, which ADR 0055 retries with a correction note. A cut
stream fell straight through to `TurnEvent::StreamFailure` and ended the turn.
The flag was a claim no one kept.

The adapter cannot keep it either. Its retries cover the request: by the time a
chunk read fails, the response body is open and part of it may already have been
handed to the driver. Resending there is a decision about the turn, not about the
socket, so it belongs to the driver.

The other half is how long the host waits. Both adapters backed off
`200 ms × 2^n`, so a host's `max_retries: 2` spent three attempts inside
600 ms. That is a good shape for a proxy that blinks and a poor one for a
connection reset on a public network, which needs seconds, not milliseconds, to
clear. The measured failures behind ADR 0074 are of the second kind: the request
went out and the response head never came back.

What the driver knows and the adapter does not: whether the round had already
put words on the user's screen.

## Decision

1. `resend_worthwhile(failure, round_text, round_reasoning, attempt)` decides
   both in-stream branches, replacing the two `code == InvalidResponse` tests:

   ```
   attempt < MAX_MODEL_RETRIES
       && failure.retryable
       && (failure.code == ErrorCode::InvalidResponse
           || (round_text.is_empty() && round_reasoning.is_empty()))
   ```

2. An answer that came back incomplete keeps the old behaviour exactly: one
   resend, with the correction note from ADR 0055 when the cause was invalid tool
   arguments.
3. A stream that died on the wire is resent only while the round has shown the
   user nothing — no text and no reasoning. Text already streamed stays on the
   screen while the second request streams its own, and a reader would then see
   one sentence twice. A round that had reached only its tool calls loses
   nothing: calls are dispatched after the round finishes, so none had run.
4. `MAX_MODEL_RETRIES` stays 1. One resend per call, whether the cause was a cut
   or an incomplete answer; the counter is shared, so a call cannot spend one
   resend on each.
5. The resend path records `ModelFailed` like the failure path does, so the step
   journal shows that a call was cut and asked again. A turn that survives on its
   second attempt still leaves the first attempt in the log.
6. `BACKOFF_STEP` is 500 ms in both adapters, doubled per attempt and capped at
   16×: 0.5, 1, 2, 4, 8 s. The driver grants a model call 300 s of silence
   (`MODEL_CALL_TIMEOUT`), so eight seconds of waiting is inside a budget the
   driver already gives.
7. A host decides how many attempts that buys. Keelson raised its
   `max_retries` from 2 to 4 (five attempts, 7.5 s of waiting in the worst case).

## Consequences

- A connection that drops before the first token costs one extra request and up
  to 7.5 s, and the turn usually finishes instead of ending in an error line.
- A connection that drops mid-answer still ends the turn. The partial answer
  stays visible and the host offers the question again (Keelson ADR 0085); the
  kernel does not decide to spend a second answer on text the user has already
  read.
- A cut that arrives after reasoning but before text is not resent: reasoning
  streamed too, and repeating it would show it twice.
- Every retryable failure now waits longer. A 429 that would have cleared in
  200 ms clears at 500 ms instead — one call's worth of difference.
- `retryable` on `StreamCut` is now true of something: a driver acts on it. A
  host reading the flag sees the same values as before.
