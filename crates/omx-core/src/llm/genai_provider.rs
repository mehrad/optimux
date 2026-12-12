//! [`Provider`] on top of the `genai` crate.
//!
//! omx model ids keep LiteLLM's `provider/model` form; [`genai_model_name`]
//! turns them into genai's `namespace::model`. Each call is sent with a full
//! `ServiceTarget`, so a model's own key and server (`api_base`) are used
//! for that call only, and a key is never sent to a server it doesn't
//! belong to.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use genai::chat::{
    CacheControl, ChatMessage, ChatOptions, ChatResponseFormat, ChatStreamEvent, ContentPart,
    CustomPart, MessageContent, MessageOptions, ReasoningEffort, Tool, ToolCall as GToolCall,
    ToolResponse,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{Client, ModelIden, ModelSpec};

use super::{
    ChatRequest, Completion, LlmError, Message, Provider, Role, Sink, StreamEvent, ThinkingBlock,
    ToolCall, Usage,
};
use crate::config::{Loaded, Thinking};

/// How long a stream may stay silent before the call fails (Python: timeout=120).
pub const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// A model's own key and server.
#[derive(Debug, Clone, Default)]
pub struct ModelEndpoint {
    pub api_key: Option<String>,
    pub api_base: Option<String>,
}

pub struct GenaiProvider {
    client: Client,
    endpoints: HashMap<String, ModelEndpoint>,
}

impl Default for GenaiProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl GenaiProvider {
    pub fn new() -> Self {
        GenaiProvider {
            client: Client::builder().build().expect("genai client"),
            endpoints: HashMap::new(),
        }
    }

    /// One endpoint per configured model, with its key from secrets.env or the shell.
    pub fn from_loaded(loaded: &Loaded) -> Self {
        let mut p = Self::new();
        for (id, m) in &loaded.config.models {
            p.endpoints.insert(
                id.clone(),
                ModelEndpoint {
                    api_key: loaded.api_key_for(id),
                    api_base: (!m.api_base.is_empty()).then(|| m.api_base.clone()),
                },
            );
        }
        p
    }

    pub fn with_model(mut self, id: &str, endpoint: ModelEndpoint) -> Self {
        self.endpoints.insert(id.to_string(), endpoint);
        self
    }

    async fn target(&self, model: &str) -> Result<genai::ServiceTarget, LlmError> {
        let ep = self.endpoints.get(model).cloned().unwrap_or_default();
        let name = genai_model_name(model, ep.api_base.is_some()).map_err(LlmError::new)?;
        let mut target = self
            .client
            .resolve_service_target(ModelSpec::from_name(name))
            .await
            .map_err(|e| LlmError::new(format!("can't resolve {model}: {e}")))?;
        if let Some(base) = &ep.api_base {
            let base = if base.ends_with('/') {
                base.clone()
            } else {
                format!("{base}/")
            };
            target.endpoint = Endpoint::from_owned(base);
            // A model behind its own server never falls back to the provider's
            // default variable: that would send, say, the Anthropic key elsewhere.
            target.auth =
                AuthData::from_single(ep.api_key.clone().unwrap_or_else(|| "none".into()));
        } else if let Some(key) = &ep.api_key {
            target.auth = AuthData::from_single(key.clone());
        }
        Ok(target)
    }
}

/// Provider prefixes that differ between LiteLLM and genai.
const NAMESPACE_ALIASES: &[(&str, &str)] = &[
    ("ollama_chat", "ollama"),
    ("together_ai", "together"),
    ("fireworks_ai", "fireworks"),
    ("openrouter", "open_router"),
];

/// genai's model name for an omx model id: `anthropic/claude-x` ->
/// `anthropic::claude-x`. For `openai/` and `gemini/` the bare name is used
/// when genai picks a variant of the same provider for it (gpt-5 goes to the
/// Responses API, gemini-4 to Interactions). A model behind its own
/// `api_base` with an unknown prefix is treated as OpenAI-compatible.
pub fn genai_model_name(id: &str, has_api_base: bool) -> Result<String, String> {
    let Some((prefix, name)) = id.split_once('/') else {
        // No prefix: let genai infer it from the name (claude-*, gpt-*, gemini-*).
        return Ok(id.to_string());
    };
    let ns = NAMESPACE_ALIASES
        .iter()
        .find(|(from, _)| *from == prefix)
        .map(|(_, to)| *to)
        .unwrap_or(prefix);
    let namespaced = format!("{ns}::{name}");
    let known = genai::adapter::AdapterKind::from_model(&namespaced)
        .ok()
        .filter(|_| name_has_namespace_adapter(&namespaced));
    match known {
        Some(kind) => {
            if !has_api_base
                && matches!(ns, "openai" | "gemini")
                && let Ok(bare) = genai::adapter::AdapterKind::from_model(name)
                && family(bare) == family(kind)
            {
                return Ok(name.to_string());
            }
            Ok(namespaced)
        }
        None if has_api_base => Ok(format!("openai::{name}")),
        None => Err(format!(
            "omx doesn't know the provider '{prefix}' in {id}. Use a prefix such as anthropic/, gemini/, \
             openai/, ollama/, groq/, deepseek/ or xai/, or give the model an api_base for an \
             OpenAI-compatible server."
        )),
    }
}

/// genai falls back to Ollama for anything it doesn't recognise, so a
/// namespace only counts when it names an adapter itself.
fn name_has_namespace_adapter(namespaced: &str) -> bool {
    let ns = namespaced.split("::").next().unwrap_or("");
    match genai::adapter::AdapterKind::from_model(namespaced) {
        Ok(genai::adapter::AdapterKind::Ollama) => ns == "ollama",
        Ok(_) => true,
        Err(_) => false,
    }
}

fn family(kind: genai::adapter::AdapterKind) -> String {
    let s = format!("{kind:?}").to_lowercase();
    s.trim_end_matches("resp")
        .trim_end_matches("ix")
        .to_string()
}

fn reasoning_effort(t: Thinking) -> Option<ReasoningEffort> {
    Some(match t {
        Thinking::Default => return None,
        Thinking::Minimal => ReasoningEffort::Minimal,
        Thinking::Low => ReasoningEffort::Low,
        Thinking::Medium => ReasoningEffort::Medium,
        Thinking::High => ReasoningEffort::High,
    })
}

fn with_cache(msg: ChatMessage, cache: bool) -> ChatMessage {
    if cache {
        msg.with_options(MessageOptions::from(CacheControl::Ephemeral))
    } else {
        msg
    }
}

/// Our messages as genai messages. Consecutive tool results go in one
/// message (Anthropic wants all results of a turn together).
pub(crate) fn to_genai_messages(messages: &[Message], model: &ModelIden) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        match m.role {
            Role::System => out.push(with_cache(ChatMessage::system(m.content.clone()), m.cache)),
            Role::User => out.push(with_cache(ChatMessage::user(m.content.clone()), m.cache)),
            Role::Assistant => {
                let mut parts: Vec<ContentPart> = Vec::new();
                for block in &m.thinking {
                    match block {
                        ThinkingBlock::Signed { text, signature } => {
                            parts.push(ContentPart::ThoughtSignature(signature.clone()));
                            if let Some(t) = text {
                                parts.push(ContentPart::ReasoningContent(t.clone()));
                            }
                        }
                        ThinkingBlock::Redacted { data } => {
                            parts.push(ContentPart::Custom(CustomPart {
                                model_iden: Some(model.clone()),
                                data: data.clone(),
                            }))
                        }
                    }
                }
                if !m.content.is_empty() {
                    parts.push(ContentPart::Text(m.content.clone()));
                }
                for tc in &m.tool_calls {
                    parts.push(ContentPart::ToolCall(GToolCall {
                        call_id: tc.id.clone(),
                        fn_name: tc.name.clone(),
                        fn_arguments: tc.args().unwrap_or_else(|| serde_json::json!({})),
                        thought_signatures: (!tc.thought_signatures.is_empty())
                            .then(|| tc.thought_signatures.clone()),
                    }));
                }
                if parts.is_empty() {
                    parts.push(ContentPart::Text(String::new()));
                }
                out.push(with_cache(
                    ChatMessage::assistant(MessageContent::from_parts(parts)),
                    m.cache,
                ));
            }
            Role::Tool => {
                let mut responses = Vec::new();
                let mut cache = false;
                while i < messages.len() && messages[i].role == Role::Tool {
                    let t = &messages[i];
                    responses.push(ToolResponse::new(
                        t.tool_call_id.clone().unwrap_or_default(),
                        t.content.clone(),
                    ));
                    cache |= t.cache;
                    i += 1;
                }
                out.push(with_cache(ChatMessage::from(responses), cache));
                continue;
            }
        }
        i += 1;
    }
    out
}

fn to_genai_options(req: &ChatRequest) -> ChatOptions {
    let o = &req.options;
    let mut opts = ChatOptions::default()
        .with_capture_usage(true)
        .with_capture_content(true)
        .with_capture_tool_calls(true)
        .with_capture_reasoning_content(true)
        .with_normalize_reasoning_content(true)
        .with_stream_read_timeout(STREAM_READ_TIMEOUT);
    if let Some(t) = o.temperature {
        opts = opts.with_temperature(t);
    }
    if let Some(n) = o.max_tokens {
        opts = opts.with_max_tokens(n);
    }
    if let Some(effort) = o.thinking.and_then(reasoning_effort) {
        opts = opts.with_reasoning_effort(effort);
    }
    if o.json_mode {
        opts = opts.with_response_format(ChatResponseFormat::JsonMode);
    }
    opts
}

pub(crate) fn usage_from(u: &genai::chat::Usage) -> Usage {
    let n = |v: Option<i32>| v.unwrap_or(0).max(0) as u64;
    let prompt = u.prompt_tokens_details.as_ref();
    let completion = u.completion_tokens_details.as_ref();
    Usage {
        prompt_tokens: n(u.prompt_tokens),
        completion_tokens: n(u.completion_tokens),
        cached_tokens: n(prompt.and_then(|d| d.cached_tokens)),
        cache_write_tokens: n(prompt.and_then(|d| d.cache_creation_tokens)),
        reasoning_tokens: n(completion.and_then(|d| d.reasoning_tokens)),
    }
}

pub(crate) fn error_from(e: &genai::Error, streamed: bool) -> LlmError {
    let message = e.to_string();
    // genai 0.7: a failed *streaming* call arrives as `WebStream` with the
    // `HttpError` (status, headers) boxed inside, and `status()` doesn't look
    // there. Unwrap it so quota/transient classification sees the status.
    let inner = match e {
        genai::Error::WebStream { error, .. } => error.downcast_ref::<genai::Error>(),
        _ => None,
    };
    let e = inner.unwrap_or(e);
    let retry_after = e
        .headers()
        .and_then(|h| h.get("retry-after"))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64);
    let lower = message.to_lowercase();
    LlmError {
        status: e.status().map(|s| s.as_u16()),
        timeout: lower.contains("timed out") || lower.contains("timeout"),
        message,
        retry_after,
        streamed,
    }
}

/// The finished answer from genai's captured stream end.
pub(crate) fn completion_from_parts(
    parts: Vec<ContentPart>,
    streamed_text: String,
    reasoning: String,
) -> Completion {
    let mut c = Completion {
        reasoning,
        ..Default::default()
    };
    let mut captured_text = String::new();
    let mut after_signature = false;
    for part in parts {
        let mut is_signature = false;
        match part {
            ContentPart::ThoughtSignature(signature) => {
                c.thinking.push(ThinkingBlock::Signed {
                    text: None,
                    signature,
                });
                is_signature = true;
            }
            ContentPart::ReasoningContent(r) if after_signature => {
                if let Some(ThinkingBlock::Signed { text, .. }) = c.thinking.last_mut() {
                    *text = Some(r);
                }
            }
            ContentPart::Custom(custom) => c
                .thinking
                .push(ThinkingBlock::Redacted { data: custom.data }),
            ContentPart::Text(t) => captured_text.push_str(&t),
            ContentPart::ToolCall(tc) => c.tool_calls.push(ToolCall {
                id: tc.call_id,
                name: tc.fn_name,
                arguments: match tc.fn_arguments {
                    serde_json::Value::String(s) => s,
                    v => v.to_string(),
                },
                thought_signatures: tc.thought_signatures.unwrap_or_default(),
            }),
            _ => {}
        }
        after_signature = is_signature;
    }
    c.text = if captured_text.is_empty() {
        streamed_text
    } else {
        captured_text
    };
    c
}

#[async_trait]
impl Provider for GenaiProvider {
    async fn stream(&self, req: &ChatRequest, sink: Sink<'_>) -> Result<Completion, LlmError> {
        if crate::config::is_retired_chatgpt_model(&req.model) {
            return Err(LlmError::new(crate::config::CHATGPT_LOGIN_REMOVED));
        }
        let call = async {
            let target = self.target(&req.model).await?;
            let model_iden = target.model.clone();
            let mut greq =
                genai::chat::ChatRequest::new(to_genai_messages(&req.messages, &model_iden));
            if !req.tools.is_empty() {
                greq = greq.with_tools(req.tools.iter().map(|t| {
                    Tool::new(t.name.clone())
                        .with_description(t.description.clone())
                        .with_schema(t.parameters.clone())
                }));
            }
            let opts = to_genai_options(req);
            let resp = self
                .client
                .exec_chat_stream(ModelSpec::Target(target), greq, Some(&opts))
                .await
                .map_err(|e| error_from(&e, false))?;
            let mut stream = resp.stream;
            let (mut text, mut reasoning) = (String::new(), String::new());
            let mut streamed = false;
            let mut seen_calls: Vec<String> = Vec::new();
            let mut end = None;
            while let Some(event) = stream.next().await {
                match event.map_err(|e| error_from(&e, streamed))? {
                    ChatStreamEvent::Chunk(c) => {
                        if !c.content.is_empty() {
                            streamed = true;
                            text.push_str(&c.content);
                            sink(StreamEvent::Text(c.content));
                        }
                    }
                    ChatStreamEvent::ReasoningChunk(c) => {
                        reasoning.push_str(&c.content);
                        sink(StreamEvent::Reasoning(c.content));
                    }
                    ChatStreamEvent::ToolCallChunk(t) => {
                        streamed = true;
                        if !seen_calls.contains(&t.tool_call.call_id) {
                            seen_calls.push(t.tool_call.call_id.clone());
                            sink(StreamEvent::ToolCall {
                                name: t.tool_call.fn_name.clone(),
                            });
                        }
                    }
                    ChatStreamEvent::End(e) => end = Some(e),
                    ChatStreamEvent::Start
                    | ChatStreamEvent::ThoughtSignatureChunk(_)
                    | ChatStreamEvent::Heartbeat => {}
                }
            }
            let end = end.unwrap_or_default();
            let usage = end.captured_usage.as_ref().map(usage_from);
            let stop_reason = end.captured_stop_reason.as_ref().map(|r| format!("{r:?}"));
            let parts = end
                .captured_content
                .map(|c| c.into_parts())
                .unwrap_or_default();
            let mut c = completion_from_parts(parts, text, reasoning);
            c.usage = usage;
            c.stop_reason = stop_reason;
            Ok(c)
        };
        match req.options.timeout {
            Some(limit) => tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
                Err(LlmError::timed_out(format!(
                    "no answer within {}s",
                    limit.as_secs()
                )))
            }),
            None => call.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::adapter::AdapterKind;

    #[test]
    fn model_names() {
        let ok = |id, base| genai_model_name(id, base).unwrap();
        assert_eq!(
            ok("anthropic/claude-sonnet-5-5", false),
            "anthropic::claude-sonnet-5-5"
        );
        assert_eq!(ok("gemini/gemini-3.6-flash", false), "gemini-3.6-flash");
        assert_eq!(ok("openai/gpt-5-mini", false), "gpt-5-mini");
        assert_eq!(ok("openai/gpt-5-mini", true), "openai::gpt-5-mini");
        assert_eq!(ok("ollama/llama3", false), "ollama::llama3");
        assert_eq!(ok("ollama_chat/llama3", false), "ollama::llama3");
        assert_eq!(ok("groq/llama-4", false), "groq::llama-4");
        assert_eq!(ok("claude-haiku-4-5", false), "claude-haiku-4-5");
        assert_eq!(ok("apmix/some-model", true), "openai::some-model");
        assert!(genai_model_name("apmix/some-model", false).is_err());
        // the chosen names resolve to the adapter we expect
        let kind = |n: &str| AdapterKind::from_model(n).unwrap();
        assert_eq!(
            kind(&ok("anthropic/claude-sonnet-5-5", false)),
            AdapterKind::Anthropic
        );
        assert_eq!(
            kind(&ok("gemini/gemini-3.6-flash", false)),
            AdapterKind::Gemini
        );
        assert_eq!(
            kind(&ok("openai/gpt-5-mini", false)),
            AdapterKind::OpenAIResp
        );
        assert_eq!(kind(&ok("apmix/some-model", true)), AdapterKind::OpenAI);
    }

    #[test]
    fn messages_map_with_thinking_tool_results_and_cache() {
        let iden = ModelIden::new(AdapterKind::Anthropic, "claude-sonnet-5-5");
        let mut a = Message::assistant("let me look");
        a.thinking = vec![
            ThinkingBlock::Signed {
                text: Some("think".into()),
                signature: "sig".into(),
            },
            ThinkingBlock::Redacted {
                data: serde_json::json!({"type": "redacted_thinking", "data": "x"}),
            },
        ];
        a.tool_calls = vec![
            ToolCall {
                id: "a".into(),
                name: "t".into(),
                arguments: "{\"x\":1}".into(),
                thought_signatures: vec![],
            },
            ToolCall {
                id: "b".into(),
                name: "t".into(),
                arguments: "not json".into(),
                thought_signatures: vec![],
            },
        ];
        let msgs = vec![
            Message::system("sys").with_cache(),
            Message::user("hi"),
            a,
            Message::tool("a", "one"),
            Message::tool("b", "two").with_cache(),
        ];
        let out = to_genai_messages(&msgs, &iden);
        assert_eq!(out.len(), 4, "two tool results become one message");
        assert!(
            out[0]
                .options
                .as_ref()
                .and_then(|o| o.cache_control.clone())
                .is_some()
        );
        let parts = out[2].content.parts();
        assert!(matches!(&parts[0], ContentPart::ThoughtSignature(s) if s == "sig"));
        assert!(matches!(&parts[1], ContentPart::ReasoningContent(s) if s == "think"));
        assert!(matches!(&parts[2], ContentPart::Custom(_)));
        assert!(matches!(&parts[3], ContentPart::Text(s) if s == "let me look"));
        let calls = out[2].content.tool_calls();
        assert_eq!(calls[0].fn_arguments, serde_json::json!({"x": 1}));
        assert_eq!(calls[1].fn_arguments, serde_json::json!({}));
        assert_eq!(out[3].content.tool_responses().len(), 2);
        assert!(
            out[3]
                .options
                .as_ref()
                .and_then(|o| o.cache_control.clone())
                .is_some()
        );
    }

    #[test]
    fn completion_pairs_signatures_with_their_reasoning() {
        let parts = vec![
            ContentPart::ThoughtSignature("s1".into()),
            ContentPart::ReasoningContent("r1".into()),
            ContentPart::ThoughtSignature("s2".into()),
            ContentPart::Text("answer".into()),
            ContentPart::ToolCall(GToolCall {
                call_id: "c".into(),
                fn_name: "f".into(),
                fn_arguments: serde_json::json!({"a": "b"}),
                thought_signatures: Some(vec!["s1".into()]),
            }),
        ];
        let c = completion_from_parts(parts, "streamed".into(), "r1".into());
        assert_eq!(
            c.thinking,
            vec![
                ThinkingBlock::Signed {
                    text: Some("r1".into()),
                    signature: "s1".into()
                },
                ThinkingBlock::Signed {
                    text: None,
                    signature: "s2".into()
                },
            ]
        );
        assert_eq!(c.text, "answer");
        assert_eq!(c.tool_calls[0].arguments, "{\"a\":\"b\"}");
        assert_eq!(c.tool_calls[0].thought_signatures, vec!["s1".to_string()]);
        // nothing captured: the streamed text is kept
        assert_eq!(
            completion_from_parts(vec![], "streamed".into(), String::new()).text,
            "streamed"
        );
    }

    #[test]
    fn usage_is_normalized() {
        let u: genai::chat::Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1200,
            "prompt_tokens_details": {"cached_tokens": 1000, "cache_creation_tokens": 100},
            "completion_tokens": 50,
            "completion_tokens_details": {"reasoning_tokens": 20}
        }))
        .unwrap();
        assert_eq!(
            usage_from(&u),
            Usage {
                prompt_tokens: 1200,
                completion_tokens: 50,
                cached_tokens: 1000,
                cache_write_tokens: 100,
                reasoning_tokens: 20
            }
        );
    }

    #[test]
    fn effort_mapping() {
        assert!(reasoning_effort(Thinking::Default).is_none());
        assert!(matches!(
            reasoning_effort(Thinking::Minimal),
            Some(ReasoningEffort::Minimal)
        ));
        assert!(matches!(
            reasoning_effort(Thinking::High),
            Some(ReasoningEffort::High)
        ));
    }
}
