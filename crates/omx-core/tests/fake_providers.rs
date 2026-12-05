//! The genai provider against local fake servers that speak each provider's
//! streaming format. Checks, without network or keys, what the step 2 spike
//! needs: streamed tool calls, reasoning chunks, signed thinking replayed on
//! the next call, Gemini thought signatures, cache_control, usage with cached
//! tokens, and errors with status and Retry-After.

use std::sync::{Arc, Mutex};

use omx_core::config::Thinking;
use omx_core::llm::genai_provider::{GenaiProvider, ModelEndpoint};
use omx_core::llm::{
    CallOptions, ChatRequest, Message, Provider, StreamEvent, ThinkingBlock, ToolSpec, Usage,
    prepare_messages,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: String,
    body: Value,
}

/// Serve one canned response per connection, in order; record each request.
async fn fake_server(
    responses: Vec<(u16, &'static str, String)>,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (status, extra_headers, body) in responses {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let header_end = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            while buf.len() < header_end + len {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            let body_json =
                serde_json::from_slice(&buf[header_end..header_end + len]).unwrap_or(Value::Null);
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            log.lock().unwrap().push(Seen {
                path,
                headers: head.to_lowercase(),
                body: body_json,
            });
            let ctype = if status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            };
            let resp = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.shutdown().await.ok();
        }
    });
    (format!("http://{addr}/v1"), seen)
}

fn sse(events: &[(&str, Value)]) -> String {
    events
        .iter()
        .map(|(name, data)| {
            if name.is_empty() {
                format!("data: {data}\n\n")
            } else {
                format!("event: {name}\ndata: {data}\n\n")
            }
        })
        .collect()
}

fn weather_tool() -> ToolSpec {
    ToolSpec {
        name: "get_weather".into(),
        description: "Weather for a city".into(),
        parameters: json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}),
    }
}

fn provider(model: &str, base: &str) -> GenaiProvider {
    GenaiProvider::new().with_model(
        model,
        ModelEndpoint {
            api_key: Some("test-key-123".into()),
            api_base: Some(base.into()),
        },
    )
}

async fn stream(
    p: &GenaiProvider,
    req: &ChatRequest,
) -> (omx_core::llm::Completion, Vec<StreamEvent>) {
    let mut events = Vec::new();
    let c = p
        .stream(req, &mut |e| events.push(e))
        .await
        .expect("call failed");
    (c, events)
}

#[tokio::test]
async fn anthropic_thinking_tools_cache() {
    let model = "anthropic/claude-sonnet-5-5";
    let call1 = sse(&[
        (
            "message_start",
            json!({"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5", "content": [], "usage": {"input_tokens": 12, "cache_creation_input_tokens": 2000, "cache_read_input_tokens": 0, "output_tokens": 1}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Need the weather."}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG-abc"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "ENCRYPTED"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 1}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"city\": "}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "\"Paris\"}"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 2}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 40}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]);
    let call2 = sse(&[
        (
            "message_start",
            json!({"type": "message_start", "message": {"id": "m2", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5", "content": [], "usage": {"input_tokens": 30, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 2000, "output_tokens": 1}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "It's 18°C "}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "in Paris."}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]);
    let (base, seen) = fake_server(vec![(200, "", call1), (200, "", call2)]).await;
    let p = provider(model, &base);

    let mut history = vec![
        Message::system("You are terse.").with_cache(),
        Message::user("Weather in Paris?"),
    ];
    let req = ChatRequest {
        model: model.into(),
        messages: prepare_messages(&history, model),
        tools: vec![weather_tool()],
        options: CallOptions {
            thinking: Some(Thinking::Low),
            ..Default::default()
        },
    };
    let (c1, events) = stream(&p, &req).await;

    assert!(events.contains(&StreamEvent::Reasoning("Need the weather.".into())));
    assert!(events.contains(&StreamEvent::ToolCall {
        name: "get_weather".into()
    }));
    assert_eq!(c1.tool_calls.len(), 1);
    assert_eq!(c1.tool_calls[0].args().unwrap(), json!({"city": "Paris"}));
    assert_eq!(
        c1.thinking[0],
        ThinkingBlock::Signed {
            text: Some("Need the weather.".into()),
            signature: "SIG-abc".into()
        }
    );
    assert!(
        matches!(&c1.thinking[1], ThinkingBlock::Redacted { data } if data["data"] == "ENCRYPTED")
    );
    assert_eq!(c1.reasoning, "Need the weather.");
    assert_eq!(
        c1.usage.unwrap(),
        Usage {
            prompt_tokens: 2012,
            completion_tokens: 40,
            cached_tokens: 0,
            cache_write_tokens: 2000,
            reasoning_tokens: 0
        }
    );

    history.push(Message::from_completion(model, &c1));
    history.push(Message::tool("toolu_1", "18°C"));
    let req = ChatRequest {
        messages: prepare_messages(&history, model),
        ..req
    };
    let (c2, events) = stream(&p, &req).await;
    assert_eq!(c2.text, "It's 18°C in Paris.");
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Text(_)))
            .count(),
        2
    );
    assert_eq!(c2.usage.unwrap().cached_tokens, 2000);

    let seen = seen.lock().unwrap();
    let r1 = &seen[0];
    assert!(r1.path.ends_with("/v1/messages"), "{}", r1.path);
    assert!(r1.headers.contains("x-api-key: test-key-123"));
    assert_eq!(r1.body["stream"], true);
    assert!(
        r1.body.get("thinking").is_some() || r1.body.get("output_config").is_some(),
        "no thinking setting: {}",
        r1.body
    );
    // system prompt marked for caching
    assert!(
        r1.body["system"].to_string().contains("cache_control"),
        "{}",
        r1.body["system"]
    );

    let r2 = &seen[1].body;
    let msgs = r2["messages"].as_array().unwrap();
    let assistant = &msgs[1]["content"];
    assert_eq!(
        assistant[0],
        json!({"type": "thinking", "thinking": "Need the weather.", "signature": "SIG-abc"}),
        "{assistant}"
    );
    assert_eq!(assistant[1]["type"], "redacted_thinking");
    assert_eq!(assistant[1]["data"], "ENCRYPTED");
    let tool_use = assistant
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "tool_use")
        .unwrap();
    assert_eq!(tool_use["input"], json!({"city": "Paris"}));
    let result = &msgs[2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_1");
    // newest tool result is the cache breakpoint
    assert!(msgs[2].to_string().contains("cache_control"), "{}", msgs[2]);
}

#[tokio::test]
async fn gemini_thought_signatures_round_trip() {
    let model = "gemini/gemini-3.6-flash";
    let call1 = sse(&[
        (
            "",
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "Checking the weather", "thought": true}]}}]}),
        ),
        (
            "",
            json!({"candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}, "thoughtSignature": "GSIG-1"}]}, "finishReason": "STOP"}],
                    "usageMetadata": {"promptTokenCount": 50, "candidatesTokenCount": 10, "thoughtsTokenCount": 30, "cachedContentTokenCount": 20, "totalTokenCount": 90}}),
        ),
    ]);
    let call2 = sse(&[(
        "",
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "18°C in Paris."}]}, "finishReason": "STOP"}],
               "usageMetadata": {"promptTokenCount": 70, "candidatesTokenCount": 6, "totalTokenCount": 76}}),
    )]);
    let (base, seen) = fake_server(vec![(200, "", call1), (200, "", call2)]).await;
    let p = provider(model, &base);

    let mut history = vec![
        Message::system("Be terse."),
        Message::user("Weather in Paris?"),
    ];
    let req = ChatRequest {
        model: model.into(),
        messages: prepare_messages(&history, model),
        tools: vec![weather_tool()],
        options: CallOptions {
            thinking: Some(Thinking::Low),
            ..Default::default()
        },
    };
    let (c1, events) = stream(&p, &req).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, StreamEvent::Reasoning(_))),
        "{events:?}"
    );
    assert_eq!(c1.tool_calls.len(), 1);
    assert_eq!(c1.tool_calls[0].args().unwrap(), json!({"city": "Paris"}));
    let u = c1.usage.unwrap();
    assert_eq!(
        (
            u.prompt_tokens,
            u.completion_tokens,
            u.reasoning_tokens,
            u.cached_tokens
        ),
        (50, 40, 30, 20)
    );

    history.push(Message::from_completion(model, &c1));
    history.push(Message::tool(c1.tool_calls[0].id.clone(), "18°C"));
    let req = ChatRequest {
        messages: prepare_messages(&history, model),
        ..req
    };
    let (c2, _) = stream(&p, &req).await;
    assert_eq!(c2.text, "18°C in Paris.");

    let seen = seen.lock().unwrap();
    assert!(
        seen[0]
            .path
            .contains("gemini-3.6-flash:streamGenerateContent"),
        "{}",
        seen[0].path
    );
    assert!(seen[0].headers.contains("x-goog-api-key: test-key-123"));
    assert!(
        seen[0].body["generationConfig"]["thinkingConfig"].is_object(),
        "{}",
        seen[0].body
    );
    // the signature goes back on the function call part
    let contents = seen[1].body["contents"].to_string();
    assert!(
        contents.contains("GSIG-1"),
        "thought signature not replayed: {contents}"
    );
    assert!(contents.contains("functionResponse"), "{contents}");
}

#[tokio::test]
async fn openai_compatible_streamed_tool_call_and_usage() {
    let model = "acme/qwen-coder";
    let delta = |d: Value| json!({"id": "c", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": d, "finish_reason": null}]});
    let call = format!(
        "{}data: [DONE]\n\n",
        sse(&[
            (
                "",
                delta(json!({"role": "assistant", "reasoning_content": "thinking..."}))
            ),
            (
                "",
                delta(
                    json!({"tool_calls": [{"index": 0, "id": "call_9", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]})
                )
            ),
            (
                "",
                delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"ci"}}]}))
            ),
            (
                "",
                delta(
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "ty\":\"Paris\"}"}}]})
                )
            ),
            (
                "",
                json!({"id": "c", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
            ),
            (
                "",
                json!({"id": "c", "object": "chat.completion.chunk", "choices": [],
                        "usage": {"prompt_tokens": 300, "completion_tokens": 25, "prompt_tokens_details": {"cached_tokens": 256},
                                  "completion_tokens_details": {"reasoning_tokens": 12}}})
            ),
        ])
    );
    let (base, seen) = fake_server(vec![(200, "", call)]).await;
    let p = provider(model, &base);
    let req = ChatRequest {
        model: model.into(),
        messages: vec![Message::user("Weather in Paris?")],
        tools: vec![weather_tool()],
        options: CallOptions {
            thinking: Some(Thinking::Low),
            ..Default::default()
        },
    };
    let (c, events) = stream(&p, &req).await;
    assert_eq!(c.tool_calls.len(), 1);
    assert_eq!(c.tool_calls[0].id, "call_9");
    assert_eq!(c.tool_calls[0].args().unwrap(), json!({"city": "Paris"}));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolCall { .. }))
            .count(),
        1
    );
    assert!(events.contains(&StreamEvent::Reasoning("thinking...".into())));
    let u = c.usage.unwrap();
    assert_eq!(
        (
            u.prompt_tokens,
            u.completion_tokens,
            u.cached_tokens,
            u.reasoning_tokens
        ),
        (300, 25, 256, 12)
    );

    let seen = seen.lock().unwrap();
    assert!(
        seen[0].path.ends_with("/v1/chat/completions"),
        "{}",
        seen[0].path
    );
    assert!(
        seen[0]
            .headers
            .contains("authorization: bearer test-key-123")
    );
    assert_eq!(seen[0].body["model"], "qwen-coder");
    assert_eq!(seen[0].body["reasoning_effort"], "low");
    assert_eq!(seen[0].body["stream_options"]["include_usage"], true);
}

#[tokio::test]
async fn errors_carry_status_and_retry_after() {
    let model = "anthropic/claude-haiku-4-5";
    let body = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Number of request tokens has exceeded your per-minute rate limit"}}).to_string();
    let (base, _) = fake_server(vec![(429, "retry-after: 17\r\n", body)]).await;
    let p = provider(model, &base);
    let req = ChatRequest {
        model: model.into(),
        messages: vec![Message::user("hi")],
        tools: vec![],
        options: CallOptions::default(),
    };
    let err = p.complete(&req).await.unwrap_err();
    assert_eq!(err.status, Some(429));
    assert_eq!(err.retry_after, Some(std::time::Duration::from_secs(17)));
    assert!(err.message.contains("rate limit"), "{}", err.message);
    assert!(!err.streamed);
}

#[tokio::test]
async fn call_timeout() {
    // a server that accepts and never answers
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (_sock, _) = listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });
    let model = "anthropic/claude-haiku-4-5";
    let p = provider(model, &format!("http://{addr}/v1"));
    let req = ChatRequest {
        model: model.into(),
        messages: vec![Message::user("hi")],
        tools: vec![],
        options: CallOptions {
            timeout: Some(std::time::Duration::from_millis(300)),
            ..Default::default()
        },
    };
    let err = p.complete(&req).await.unwrap_err();
    assert!(err.timeout, "{err:?}");
}
