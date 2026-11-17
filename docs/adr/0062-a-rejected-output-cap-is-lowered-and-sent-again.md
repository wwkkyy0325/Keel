# ADR 0062 — a rejected output cap is lowered and the call is sent again

## Status

Accepted and implemented in `keel-model-openai`.

## Context

The profile owns `max_output_tokens`, and `build_request` passes it as
`max_tokens`. That value describes the model the client named. A gateway is not
obliged to serve that model: 火山方舟 routes a Chat API call between models and,
when a model is retired, replaces the endpoint with its successor. Only
`thinking` crosses such a switch; every other parameter keeps the caller's
value.

The result is a hard 400 that names the serving model's ceiling instead of the
requested one:

```
The parameter `max_tokens` specified in the request are not valid:
integer above maximum value, expected a value <= 4096, but got 32768 instead.
```

Measured against `deepseek-v4-1-flash-261017` on this account: 32768 is legal
(200) for a plain call, a streamed call with tools, and a 41k-token prompt, and
the provider's documentation gives the model a 384k output limit. The same
account still received the 4096 rejection twice in ordinary agent turns. The
ceiling therefore belongs to whatever answered that request, not to the id in
the profile, and no static value in a profile can be right for both.

`retryable` is false for this error, correctly: repeating the identical request
cannot work. Repeating it with a smaller cap can.

## Decision

1. `wire::max_tokens_ceiling` reads a ceiling out of a rejection body: the first
   `<=` after the word `max_tokens`, then the digits. The HTTP body is raw text,
   so `\u003c` is normalised to `<` before the scan — the escaping is part of
   the response, not of the message.
2. `wire::clamp_max_tokens` lowers `max_tokens` to that ceiling and reports
   whether it changed anything. A body already at or below the ceiling is left
   alone, so a rejection that repeats itself cannot be answered twice.
3. `OpenAiProvider::stream` sends the same request again, at most
   `MAX_CLAMP_ATTEMPTS` (2) times, without consuming a retry. The attempt
   counter moves only for the transient failures it always covered, so a
   provider built with `max_retries: 0` still recovers from this rejection.
4. The ceiling is not remembered between calls. A route may answer with the
   requested model next time, and permanently capping a session at 4096 tokens
   of output would cost more than one extra round trip.
5. Every other rejection keeps its current path: same message, same
   `retryable` classification, same error.

## Consequences

- A turn keeps running when a gateway serves a smaller model than the profile
  named, instead of stopping with a 400.
- One extra HTTP round trip per affected call while the route keeps choosing a
  smaller model. It is not repeated per retry, and it disappears when the
  route serves the requested model again.
- Output is shorter than the profile asked for in exactly those calls. That is
  the serving model's limit, which the user cannot raise from here.
- The ceiling is learnt from error text. A provider that words the rejection
  without `max_tokens` and `<=` is unaffected — it simply fails as it did
  before, because no ceiling is found.
- `keel-model-anthropic` does not have this path yet. 火山方舟 exposes the same
  routing behind its Messages API, so an Anthropic-compatible host can meet the
  same rejection; that is a follow-up, not part of this change.
