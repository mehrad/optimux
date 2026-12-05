//! A scripted [`Provider`] for tests: each call takes the next answer queued
//! for that model and records the request it was given.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use async_trait::async_trait;

use super::{ChatRequest, Completion, LlmError, Provider, Sink, StreamEvent, ToolCall, Usage};

#[derive(Default)]
pub struct MockProvider {
    scripts: Mutex<HashMap<String, VecDeque<Result<Completion, LlmError>>>>,
    calls: Mutex<Vec<ChatRequest>>,
}

impl MockProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue an answer for `model`.
    pub fn push(&self, model: &str, answer: Result<Completion, LlmError>) -> &Self {
        self.scripts
            .lock()
            .unwrap()
            .entry(model.to_string())
            .or_default()
            .push_back(answer);
        self
    }

    pub fn text(&self, model: &str, text: &str) -> &Self {
        self.push(model, Ok(text_answer(text)))
    }

    pub fn tool_call(&self, model: &str, id: &str, name: &str, args: serde_json::Value) -> &Self {
        self.push(model, Ok(tool_answer(id, name, args)))
    }

    pub fn error(&self, model: &str, err: LlmError) -> &Self {
        self.push(model, Err(err))
    }

    /// Every request made so far, in order.
    pub fn calls(&self) -> Vec<ChatRequest> {
        self.calls.lock().unwrap().clone()
    }

    pub fn calls_to(&self, model: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.model == model)
            .count()
    }

    pub fn remaining(&self, model: &str) -> usize {
        self.scripts
            .lock()
            .unwrap()
            .get(model)
            .map(|q| q.len())
            .unwrap_or(0)
    }
}

/// A plain text answer with some usage.
pub fn text_answer(text: &str) -> Completion {
    Completion {
        text: text.to_string(),
        usage: Some(Usage {
            prompt_tokens: 100,
            completion_tokens: 10,
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn tool_answer(id: &str, name: &str, args: serde_json::Value) -> Completion {
    Completion {
        tool_calls: vec![ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args.to_string(),
            thought_signatures: vec![],
        }],
        usage: Some(Usage {
            prompt_tokens: 100,
            completion_tokens: 10,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[async_trait]
impl Provider for MockProvider {
    async fn stream(&self, req: &ChatRequest, sink: Sink<'_>) -> Result<Completion, LlmError> {
        self.calls.lock().unwrap().push(req.clone());
        let next = self
            .scripts
            .lock()
            .unwrap()
            .get_mut(&req.model)
            .and_then(|q| q.pop_front());
        let answer = next.unwrap_or_else(|| {
            Err(LlmError::new(format!(
                "mock: no answer queued for {}",
                req.model
            )))
        });
        if let Ok(c) = &answer {
            if !c.reasoning.is_empty() {
                sink(StreamEvent::Reasoning(c.reasoning.clone()));
            }
            if !c.text.is_empty() {
                sink(StreamEvent::Text(c.text.clone()));
            }
            for t in &c.tool_calls {
                sink(StreamEvent::ToolCall {
                    name: t.name.clone(),
                });
            }
        }
        answer
    }
}
