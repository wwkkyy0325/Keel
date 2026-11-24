# ADR 0074 — a transport error names the reason behind it

## Status

Accepted and implemented in `keel-core`, `keel-model-openai` and
`keel-model-anthropic`.

## Context

A turn stopped with this, which is everything the user was given:

```
model failure: model_provider: error sending request for url
(https://api.deepseek.com/chat/completions) (model_provider)
```

Nothing in that sentence can be acted on. It does not say whether the address
was refused, whether a connection was established and then reset, whether DNS
failed or whether a proxy swallowed the request.

The reason exists. `reqwest` 0.12 puts it in the error's source chain and keeps
the top-level `Display` generic: a `Kind::Request` failure reads
`error sending request for url (…)` and nothing else. Both adapters wrote
`ModelError::provider(error.to_string())`, so the chain was dropped at the
boundary — the only place a host can still see it.

The same failure, with its chain walked, reads:

```
error sending request for url (http://127.0.0.1:60933/v1/chat/completions):
client error (SendRequest): connection closed before message completed
```

That second line says the request went out and the response head never came
back, which is a reset link rather than a wrong address or a bad key. It is the
assertion of `a_connection_closed_before_an_answer_names_the_reason`.

Two things make the loss worse than a cosmetic one:

- A turn's error is the message and nothing else. `KernelError::Model` renders
  `ModelError`'s `message`; the `source` chain is not carried into the turn
  record, the journal row or the transcript, so a chain left unwalked at the
  adapter is gone for good.
- The host's own web tools already walk it. `Keelson`'s `src/engine/web.rs` has
  had an `error_chain` helper since 2026-11-10 for exactly this reason; the
  model path was the one that never got it.

Observed on this account in three turns of one conversation
(`~/.keelson/sessions/a35d3b460591c098/s-18eaddbe9d7aabd8.turns/`), each
written with `state: Error` and carrying nothing but this message. The first had
spent 101,406 input tokens and 4,178 output tokens over its model calls before
the wire failed; the retry the user typed by hand spent none — it died on the
first send. The third is this session's 81st turn.

## Decision

1. `keel_core::error_chain(&dyn Error) -> String` joins an error with every
   source behind it, separated by `": "`. A source whose text is empty, or whose
   text already appears in what has been built, is skipped: some wrappers repeat
   their cause verbatim, and a message that says the same thing twice reads as a
   bug.
2. `ModelError::request(&error, retryable)` builds a `ModelProvider` failure
   whose message is the chain. The caller keeps the classification —
   `is_timeout() || is_connect() || is_request()` for a send, `5xx || 429` for a
   status — because only the transport knows which of those fired.
3. `ModelError::stream_io(&error)` does the same for a chunk read that failed,
   keeping the `StreamCut` code and `retryable: true`.
4. Both adapters use the two constructors for a failed send and for a failed
   read. A status rejection keeps its own body as the message: a provider that
   already wrote the reason there is not wrapped again.
5. The code is unchanged. `model_provider` still groups these records in the
   journal and in the transcript badge; only the message grew.

## Consequences

- The error line under a failed turn becomes something a user can act on:
  refused means the endpoint is wrong or down, `connection closed` means the
  link, `operation timed out` means the network.
- Error lines are longer and wrap. The transcript already sets
  `white-space: pre-wrap` on `.error`.
- A provider whose message already contains the reason gains nothing and loses
  nothing; the dedup rule keeps its text from appearing twice.
- `error_chain` walks a bounded chain by construction — `source()` ends — but an
  adapter that wrapped the same error object twice would be caught by the dedup
  rule rather than looping.
- Nothing new crosses the wire: no code, no event, no field. A host that shows
  `error` shows more of it and needs no change.
