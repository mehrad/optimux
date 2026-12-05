# Step 2: the `llm` spike (genai 0.7.7)

Question: can the `genai` crate carry every model call omx makes, or do some
providers need a hand-written adapter behind the `Provider` trait?

## Result

**genai is enough for phase 1. No hand-written adapter is needed.** One small
gap is worked around in our code (below).

| Needed | genai 0.7.7 | How it was checked |
|---|---|---|
| Streamed tool calls | Yes. `ToolCallChunk` carries the *accumulated* call (not a delta); the final calls come in `StreamEnd.captured_content`, which omx treats as the source of truth. | Fake servers: Anthropic `input_json_delta`, OpenAI-compatible `tool_calls` deltas split mid-key. |
| Reasoning chunks | Yes. `ReasoningChunk` events (Anthropic `thinking_delta`, Gemini `thought: true` parts, OpenAI-compatible `reasoning_content`; `<think>` tags normalized). | Fake servers, all three. |
| `reasoning_effort` | Yes. `ReasoningEffort::{Minimal,Low,Medium,High}`: Anthropic `output_config.effort` / adaptive or legacy `thinking`, Gemini 3 `thinkingLevel` (`MINIMAL` exists), OpenAI `reasoning_effort`. | Fake servers check the request body. |
| Anthropic `cache_control` | Yes, per message (`MessageOptions.cache_control`) and per system part. | Fake server: system prompt and newest tool result carry `cache_control`. |
| Signed thinking blocks | Yes, with `capture_reasoning_content` on. Signature + text come back as `ThoughtSignature` + `ReasoningContent` parts and are re-sent as a `thinking` block; `redacted_thinking` comes back as a `Custom` part and is re-sent whole. | Fake server: call 2's assistant message holds `{"type":"thinking","thinking":…,"signature":…}` and the `redacted_thinking` block, in order, before `tool_use`. |
| Gemini thought signatures | Yes. Kept on `ToolCall.thought_signatures` and re-sent on the `functionCall` part. | Fake server: call 2's `contents` carry the signature. |
| Cached-token usage | Yes, normalized: `prompt_tokens` includes cache reads and writes; `prompt_tokens_details.{cached_tokens, cache_creation_tokens}`; `completion_tokens_details.reasoning_tokens` (Gemini thoughts added to completion). | Fake servers, all three. |
| Per-model key and server | Yes. Each call gets a full `ServiceTarget` (`ModelSpec::Target`), so a model's own key and `api_base` are used for that call only. | Fake servers check the auth header and path. |
| Errors with status / Retry-After | **Partly.** `Error::status()` / `headers()` work for non-streaming calls, but a failed *streaming* call is `Error::WebStream` with the `HttpError` boxed inside, which `status()` doesn't reach. | Fake server returning 429 + `Retry-After`. |

### The gap and the workaround

`llm/genai_provider.rs:error_from` downcasts `WebStream`'s boxed error to
`genai::Error` before reading status and headers. Without it, every streaming
failure would look like an unknown error and quota/transient classification
(step 4) couldn't work. Worth reporting upstream; small enough not to need
our own adapter.

### Other notes

* Model ids stay LiteLLM-style (`anthropic/claude-sonnet-5-5`); `genai_model_name`
  maps them to genai's `ns::name`. `openai/gpt-5*` goes to the Responses API
  and `gemini/gemini-4*` to Interactions, as genai chooses. An unknown prefix
  is refused unless the model has an `api_base` (then: OpenAI-compatible).
* Thinking blocks are stored on the assistant message with the model that
  wrote them, and only that model is sent them again (`prepare_messages`),
  so a Simple→Complex escalation never sends Gemini signatures to Claude.
* The 10 s Conductor limit is a `tokio::time::timeout` around the whole call;
  streams also fail after 120 s of silence (`with_stream_read_timeout`).

## Live tests (still to run)

The fake servers check our side and genai's wire format against the documented
formats, but not the real APIs. `tests/live_llm.rs` runs the same round trips
for real (tool call → tool result → answer, signed thinking replay, cache read
on the second call, a Conductor-style JSON call):

```sh
ANTHROPIC_API_KEY=… GEMINI_API_KEY=… OPENAI_API_KEY=… \
OMX_LIVE_TESTS=1 cargo test -p omx-core --test live_llm -- --nocapture --test-threads 1
```

Any provider whose key isn't set is skipped. Override models with
`OMX_LIVE_{ANTHROPIC,GEMINI,OPENAI}_MODEL`; point the OpenAI test at a local
OpenAI-compatible server with `OMX_LIVE_OPENAI_BASE` (+ `OMX_LIVE_OPENAI_KEY`).

If a live run fails where the fake one passes, the fallback in the plan
applies: a hand-written adapter for that provider (most likely Anthropic,
`reqwest` + SSE) behind the same `Provider` trait.
