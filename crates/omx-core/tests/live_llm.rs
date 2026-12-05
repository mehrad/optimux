//! Live checks of the genai provider against real APIs (the step 2 spike).
//!
//! Skipped unless `OMX_LIVE_TESTS=1`. Each provider is skipped when its key
//! isn't set. Run with:
//!
//! ```sh
//! OMX_LIVE_TESTS=1 cargo test -p omx-core --test live_llm -- --nocapture --test-threads 1
//! ```
//!
//! Models can be changed with `OMX_LIVE_ANTHROPIC_MODEL`, `OMX_LIVE_GEMINI_MODEL`
//! and `OMX_LIVE_OPENAI_MODEL`. `OMX_LIVE_OPENAI_BASE` points the OpenAI test
//! at an OpenAI-compatible server (its key from `OMX_LIVE_OPENAI_KEY`, or none).

use std::time::Duration;

use omx_core::config::Thinking;
use omx_core::llm::genai_provider::{GenaiProvider, ModelEndpoint};
use omx_core::llm::{
    CallOptions, ChatRequest, Completion, Message, Provider, StreamEvent, ThinkingBlock, ToolSpec,
    prepare_messages,
};
use serde_json::json;

fn live() -> bool {
    std::env::var("OMX_LIVE_TESTS").as_deref() == Ok("1")
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn weather_tool() -> ToolSpec {
    ToolSpec {
        name: "get_weather".into(),
        description: "Current weather for a city.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"city": {"type": "string", "description": "City name"}},
            "required": ["city"]
        }),
    }
}

/// A system prompt long enough to be cached (Anthropic needs 1024-4096 tokens
/// depending on the model).
fn long_system() -> String {
    let mut s =
        String::from("You are a terse assistant. Use tools when asked.\n\nReference notes:\n");
    for i in 0..600 {
        s.push_str(&format!(
            "Note {i}: the quick brown fox jumps over the lazy dog near river {i}.\n"
        ));
    }
    s
}

struct Seen {
    text: usize,
    reasoning: usize,
    tool_starts: usize,
}

async fn run(p: &GenaiProvider, req: &ChatRequest) -> (Completion, Seen) {
    let mut seen = Seen {
        text: 0,
        reasoning: 0,
        tool_starts: 0,
    };
    let c = p
        .stream(req, &mut |e| match e {
            StreamEvent::Text(_) => seen.text += 1,
            StreamEvent::Reasoning(_) => seen.reasoning += 1,
            StreamEvent::ToolCall { .. } => seen.tool_starts += 1,
        })
        .await
        .unwrap_or_else(|e| panic!("{} failed: {e}", req.model));
    (c, seen)
}

/// Ask for a tool call, answer it, and get the final text: the full shape of
/// one agent-loop turn, including replaying reasoning blocks.
async fn tool_round_trip(
    p: &GenaiProvider,
    model: &str,
    thinking: Thinking,
    system: String,
) -> (Completion, Completion) {
    let mut messages = vec![
        Message::system(system).with_cache(),
        Message::user(
            "What's the weather in Paris? Call get_weather, then answer in one sentence.",
        ),
    ];
    let options = CallOptions {
        thinking: Some(thinking),
        ..Default::default()
    };
    let req = ChatRequest {
        model: model.into(),
        messages: prepare_messages(&messages, model),
        tools: vec![weather_tool()],
        options: options.clone(),
    };
    let (first, seen) = run(p, &req).await;
    eprintln!(
        "[{model}] call 1: {} tool call(s), {} tool-start events, {} reasoning chunks, {} thinking blocks, usage {:?}, stop {:?}",
        first.tool_calls.len(),
        seen.tool_starts,
        seen.reasoning,
        first.thinking.len(),
        first.usage,
        first.stop_reason
    );
    assert_eq!(
        first.tool_calls.len(),
        1,
        "expected one tool call, got text {:?}",
        first.text
    );
    let call = &first.tool_calls[0];
    assert_eq!(call.name, "get_weather");
    let args = call.args().expect("arguments are JSON");
    assert!(
        args["city"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("paris"),
        "{args}"
    );
    assert!(seen.tool_starts >= 1, "tool call was not streamed");

    messages.push(Message::from_completion(model, &first));
    messages.push(Message::tool(call.id.clone(), "18°C, light rain"));
    let req = ChatRequest {
        messages: prepare_messages(&messages, model),
        ..req
    };
    let (second, seen) = run(p, &req).await;
    eprintln!(
        "[{model}] call 2: text {:?}, {} text chunks, usage {:?}",
        second.text.chars().take(80).collect::<String>(),
        seen.text,
        second.usage
    );
    assert!(!second.text.trim().is_empty());
    assert!(seen.text >= 1, "text was not streamed");
    (first, second)
}

async fn conductor_style(
    p: &GenaiProvider,
    model: &str,
    thinking: Option<Thinking>,
    json_mode: bool,
) {
    let req = ChatRequest {
        model: model.into(),
        messages: vec![
            Message::system(
                "Classify the request. Answer only with JSON: {\"complexity\": \"simple\"} or {\"complexity\": \"complex\"}.",
            ),
            Message::user("hi"),
        ],
        tools: vec![],
        options: CallOptions {
            temperature: Some(0.0),
            thinking,
            json_mode,
            timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
    };
    let c = p
        .complete(&req)
        .await
        .unwrap_or_else(|e| panic!("conductor call to {model} failed: {e}"));
    eprintln!("[{model}] conductor: {:?} usage {:?}", c.text, c.usage);
    assert!(c.text.contains("complexity"), "{:?}", c.text);
}

#[tokio::test]
async fn anthropic() {
    if !live() {
        return;
    }
    let Some(key) = env("ANTHROPIC_API_KEY") else {
        eprintln!("ANTHROPIC_API_KEY not set: skipped");
        return;
    };
    let model = env("OMX_LIVE_ANTHROPIC_MODEL").unwrap_or("anthropic/claude-sonnet-5-5".into());
    let p = GenaiProvider::new().with_model(
        &model,
        ModelEndpoint {
            api_key: Some(key),
            api_base: None,
        },
    );

    let (first, second) = tool_round_trip(&p, &model, Thinking::Low, long_system()).await;
    // Signed thinking came back and was accepted when replayed (call 2 succeeded).
    assert!(
        first
            .thinking
            .iter()
            .any(|b| matches!(b, ThinkingBlock::Signed { signature, .. } if !signature.is_empty())),
        "no signed thinking block: {:?}",
        first.thinking
    );
    assert!(!first.reasoning.is_empty(), "no reasoning text streamed");
    // The system prompt was written to the cache by call 1 and read by call 2.
    let (u1, u2) = (first.usage.unwrap(), second.usage.unwrap());
    assert!(u1.prompt_tokens > 0 && u1.completion_tokens > 0);
    assert!(
        u1.cache_write_tokens > 0 || u1.cached_tokens > 0,
        "call 1 neither wrote nor read the cache: {u1:?}"
    );
    assert!(
        u2.cached_tokens > 0,
        "call 2 read nothing from the cache: {u2:?}"
    );

    conductor_style(&p, &model, None, false).await;
}

#[tokio::test]
async fn gemini() {
    if !live() {
        return;
    }
    let Some(key) = env("GEMINI_API_KEY") else {
        eprintln!("GEMINI_API_KEY not set: skipped");
        return;
    };
    let model = env("OMX_LIVE_GEMINI_MODEL").unwrap_or("gemini/gemini-3.6-flash".into());
    let p = GenaiProvider::new().with_model(
        &model,
        ModelEndpoint {
            api_key: Some(key),
            api_base: None,
        },
    );

    // Gemini 3 rejects a tool result whose call lost its thought signature,
    // so a successful call 2 shows they round-trip.
    let (first, second) = tool_round_trip(
        &p,
        &model,
        Thinking::Low,
        "You are a terse assistant.".into(),
    )
    .await;
    eprintln!(
        "[{model}] thought signatures on the call: {}, blocks: {}",
        first.tool_calls[0].thought_signatures.len(),
        first.thinking.len()
    );
    let u = first.usage.unwrap();
    assert!(u.prompt_tokens > 0 && u.completion_tokens > 0);
    assert!(second.usage.is_some());

    conductor_style(&p, &model, Some(Thinking::Minimal), true).await;
}

#[tokio::test]
async fn openai_compatible() {
    if !live() {
        return;
    }
    let base = env("OMX_LIVE_OPENAI_BASE");
    let key = if base.is_some() {
        env("OMX_LIVE_OPENAI_KEY")
    } else {
        env("OPENAI_API_KEY")
    };
    if base.is_none() && key.is_none() {
        eprintln!("OPENAI_API_KEY (or OMX_LIVE_OPENAI_BASE) not set: skipped");
        return;
    }
    let model = env("OMX_LIVE_OPENAI_MODEL").unwrap_or("openai/gpt-5-mini".into());
    let p = GenaiProvider::new().with_model(
        &model,
        ModelEndpoint {
            api_key: key,
            api_base: base,
        },
    );

    let (first, _) = tool_round_trip(
        &p,
        &model,
        Thinking::Low,
        "You are a terse assistant.".into(),
    )
    .await;
    let u = first.usage.unwrap();
    eprintln!(
        "[{model}] reasoning tokens: {}, cached: {}",
        u.reasoning_tokens, u.cached_tokens
    );
    assert!(u.prompt_tokens > 0);

    conductor_style(&p, &model, Some(Thinking::Minimal), true).await;
}
