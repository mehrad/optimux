//! Model calls behind one trait (ports the LiteLLM calls in `main.py:_stream_once`
//! and `core/llm_client.py`).
//!
//! The rest of omx only sees [`Provider`] and the types here, never a provider
//! SDK. The default implementation is [`genai_provider::GenaiProvider`];
//! [`mock::MockProvider`] plays back scripted answers in tests. If a provider
//! needs behaviour genai lacks, a hand-written adapter implements the same
//! trait (see `docs/rust-core/llm-spike.md`).

pub mod genai_provider;
pub mod mock;

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Thinking;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One block of a model's reasoning that must be sent back, unchanged, on the
/// next call of the same tool loop (Anthropic's signed thinking, Gemini's
/// thought signatures).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingBlock {
    /// A signature, with the reasoning text it signs when there is one.
    Signed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        signature: String,
    },
    /// An encrypted block (Anthropic `redacted_thinking`), replayed as is.
    Redacted { data: Value },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// The arguments as JSON text, exactly as the model wrote them.
    pub arguments: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thought_signatures: Vec<String>,
}

impl ToolCall {
    pub fn args(&self) -> Option<Value> {
        serde_json::from_str(&self.arguments).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    /// Assistant: the tools it called.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Tool: which call this answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Assistant: reasoning to replay, and the model it came from. Only that
    /// model is sent the blocks; any other model never sees them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking: Vec<ThinkingBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_model: Option<String>,
    /// Mark the end of this message as a prompt-cache breakpoint (providers
    /// with explicit caching, i.e. Anthropic; others cache on their own).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache: bool,
}

impl Message {
    fn new(role: Role, content: impl Into<String>) -> Self {
        Message {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            thinking: Vec::new(),
            thinking_model: None,
            cache: false,
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut m = Self::new(Role::Tool, content);
        m.tool_call_id = Some(call_id.into());
        m
    }

    /// The assistant message that records a completion in the history.
    pub fn from_completion(model: &str, c: &Completion) -> Self {
        let mut m = Self::assistant(c.text.clone());
        m.tool_calls = c.tool_calls.clone();
        if !c.thinking.is_empty() {
            m.thinking = c.thinking.clone();
            m.thinking_model = Some(model.to_string());
        }
        m
    }

    pub fn with_cache(mut self) -> Self {
        self.cache = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: Value,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallOptions {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    /// `None` (or [`Thinking::Default`]) sends nothing: the provider decides.
    pub thinking: Option<Thinking>,
    /// Ask for a JSON object (only where the provider supports it).
    pub json_mode: bool,
    /// Limit for the whole call (the Conductor uses 10 s).
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    /// omx model id, `provider/model` (`anthropic/claude-sonnet-5-5`).
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub options: CallOptions,
}

/// Token counts of one call. `prompt_tokens` includes cached and cache-write
/// tokens (normalized across providers); `completion_tokens` includes
/// reasoning tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Read from the prompt cache.
    pub cached_tokens: u64,
    /// Written to the prompt cache (Anthropic bills these above the input price).
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
}

impl Usage {
    pub fn is_empty(&self) -> bool {
        *self == Usage::default()
    }
}

/// What streams out while a call runs.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Text(String),
    Reasoning(String),
    /// A tool call started (its arguments are still streaming).
    ToolCall {
        name: String,
    },
}

/// The finished answer of one call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Completion {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub thinking: Vec<ThinkingBlock>,
    /// None when the provider didn't report usage.
    pub usage: Option<Usage>,
    pub stop_reason: Option<String>,
}

/// A failed call, with what the provider said. `providers::classify` turns
/// it into quota / transient / fatal.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmError {
    pub status: Option<u16>,
    pub message: String,
    /// From a `Retry-After` header.
    pub retry_after: Option<Duration>,
    pub timeout: bool,
    /// Text or tool calls had already streamed before the failure.
    pub streamed: bool,
}

impl LlmError {
    pub fn new(message: impl Into<String>) -> Self {
        LlmError {
            status: None,
            message: message.into(),
            retry_after: None,
            timeout: false,
            streamed: false,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn timed_out(message: impl Into<String>) -> Self {
        LlmError {
            timeout: true,
            ..Self::new(message)
        }
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "HTTP {s}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for LlmError {}

pub type Sink<'a> = &'a mut (dyn FnMut(StreamEvent) + Send);

#[async_trait]
pub trait Provider: Send + Sync {
    /// Stream one completion, passing text and reasoning to `sink` as they
    /// arrive, and return the finished answer.
    async fn stream(&self, req: &ChatRequest, sink: Sink<'_>) -> Result<Completion, LlmError>;

    /// One completion without streaming to a UI (the Conductor).
    async fn complete(&self, req: &ChatRequest) -> Result<Completion, LlmError> {
        self.stream(req, &mut |_| {}).await
    }
}

/// The provider part of an omx model id (`anthropic` in `anthropic/claude-x`).
pub fn provider_of(model: &str) -> &str {
    model.split_once('/').map(|(p, _)| p).unwrap_or("")
}

pub fn is_anthropic(model: &str) -> bool {
    provider_of(model) == "anthropic" || model.starts_with("claude")
}

/// Messages as a given model should see them: reasoning blocks only for the
/// model that wrote them, cache breakpoints only for Anthropic (where the
/// system prompt and the newest user/tool message are marked, so each call
/// of a tool loop reads almost the whole prompt from cache).
pub fn prepare_messages(messages: &[Message], model: &str) -> Vec<Message> {
    let anthropic = is_anthropic(model);
    let mut out: Vec<Message> = messages
        .iter()
        .map(|m| {
            let mut m = m.clone();
            if m.thinking_model.as_deref() != Some(model) {
                m.thinking.clear();
                m.thinking_model = None;
            }
            if !anthropic {
                m.cache = false;
            }
            m
        })
        .collect();
    if anthropic
        && let Some(i) = (1..out.len())
            .rev()
            .find(|&i| matches!(out[i].role, Role::User | Role::Tool) && !out[i].content.is_empty())
    {
        out[i].cache = true;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> Vec<Message> {
        let mut a = Message::assistant("");
        a.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "execute_bash".into(),
            arguments: "{\"command\":\"ls\"}".into(),
            thought_signatures: vec![],
        }];
        a.thinking = vec![ThinkingBlock::Signed {
            text: Some("hmm".into()),
            signature: "sig".into(),
        }];
        a.thinking_model = Some("anthropic/claude-sonnet-5-5".into());
        vec![
            Message::system("sys").with_cache(),
            Message::user("hi"),
            a,
            Message::tool("c1", "file.txt"),
        ]
    }

    #[test]
    fn thinking_goes_only_to_its_model_and_cache_only_to_anthropic() {
        let same = prepare_messages(&history(), "anthropic/claude-sonnet-5-5");
        assert_eq!(same[2].thinking.len(), 1);
        assert!(same[0].cache && same[3].cache && !same[1].cache);

        let other_claude = prepare_messages(&history(), "anthropic/claude-haiku-4-5");
        assert!(other_claude[2].thinking.is_empty());
        assert!(other_claude[3].cache);

        let gemini = prepare_messages(&history(), "gemini/gemini-3.6-flash");
        assert!(gemini[2].thinking.is_empty());
        assert!(gemini.iter().all(|m| !m.cache));
    }

    #[test]
    fn messages_roundtrip_as_json() {
        let h = history();
        let json = serde_json::to_string(&h).unwrap();
        let back: Vec<Message> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, h);
        // empty fields are left out of stored history
        assert!(
            !serde_json::to_string(&Message::user("x"))
                .unwrap()
                .contains("tool_calls")
        );
    }
}
