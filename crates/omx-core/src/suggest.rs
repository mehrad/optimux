//! The next-prompt suggestion: after a turn, the Simple model reads the end
//! of the chat and what the agents reported, and offers the user one short
//! message to send next. The chat shows it in the empty input; Tab takes it.
//!
//! One quick call, no tools, no streaming. Anything odd in the answer, a
//! failed call or a paused model means no suggestion, never an error.

use std::time::{Duration, Instant};

use crate::llm::{CallOptions, ChatRequest, Message, Provider, Role, Usage};
use crate::providers::Cooldowns;
use crate::router::{conductor_thinking, refuses_temperature};
use crate::security::SecretMask;

/// The usage role of these calls: overhead, like routing.
pub const ROLE: &str = "suggest";
/// The longest suggestion, in words.
pub const MAX_WORDS: usize = 20;
/// A suggestion that takes longer isn't worth waiting for.
const TIMEOUT: Duration = Duration::from_secs(8);
/// Messages from the end of the chat that are sent, and the characters kept
/// of each.
const RECENT: usize = 8;
const MESSAGE_CHARS: usize = 800;
const AGENTS_CHARS: usize = 3000;

const SYSTEM: &str = "You suggest the next message a user could send to their coding assistant. \
You read the end of the chat and what the background agents reported. Suggest the one most useful \
next step: a follow-up, a fix for something that failed, a check of what was done, or the obvious \
next task. Write it as the user would type it, in their language, at most 20 words, plain text on \
one line: no quotes, no labels, no explanation. If no next step is clear, answer NONE.";

/// What one suggestion call came to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Suggestion {
    /// None: nothing worth suggesting, or the call failed.
    pub text: Option<String>,
    /// The model that was asked, and what it used (for the usage table).
    pub model: String,
    pub usage: Option<Usage>,
    pub ms: u64,
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

/// The request's messages: the instructions, then the chat and the agents'
/// reports as one user message (so any model reads them as material).
pub fn messages(history: &[Message], agents: &str) -> Vec<Message> {
    let mut chat = String::new();
    // tool calls and results are too long to help: only what was said
    let said: Vec<&Message> = history
        .iter()
        .filter(|m| matches!(m.role, Role::User | Role::Assistant) && !m.content.trim().is_empty())
        .collect();
    for m in &said[said.len().saturating_sub(RECENT)..] {
        let who = if m.role == Role::User {
            "User"
        } else {
            "Assistant"
        };
        chat.push_str(&format!("{who}: {}\n\n", clip(&m.content, MESSAGE_CHARS)));
    }
    let mut user = String::new();
    if !chat.is_empty() {
        user.push_str(&format!("The chat so far (latest last):\n\n{chat}"));
    }
    if !agents.trim().is_empty() {
        user.push_str(&format!("{}\n\n", clip(agents, AGENTS_CHARS)));
    }
    user.push_str("The user's next message:");
    vec![Message::system(SYSTEM), Message::user(user)]
}

/// The suggestion in a model's answer: one line of at most [`MAX_WORDS`]
/// words, without quotes or a label. None for NONE or nothing.
pub fn clean(answer: &str) -> Option<String> {
    let line = answer.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut s = line;
    for label in ["next message:", "suggestion:", "next:", "user:"] {
        if s.len() >= label.len() && s[..label.len()].eq_ignore_ascii_case(label) {
            s = s[label.len()..].trim();
        }
    }
    let s = s.trim_matches(['"', '\'', '`', '“', '”', '*']).trim();
    let bare = s.trim_end_matches('.');
    if bare.is_empty() || bare.eq_ignore_ascii_case("none") {
        return None;
    }
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.len() <= MAX_WORDS {
        return Some(words.join(" "));
    }
    let mut cut = words[..MAX_WORDS].join(" ");
    cut = cut.trim_end_matches([',', ';', ':']).to_string();
    cut.push('…');
    Some(cut)
}

/// Ask `model` for a next message. `history` is the chat, `agents` what the
/// background agents did ("" when there are none).
pub async fn suggest(
    provider: &dyn Provider,
    cooldowns: &Cooldowns,
    model: &str,
    mask: &SecretMask,
    history: &[Message],
    agents: &str,
) -> Suggestion {
    let mut out = Suggestion {
        model: model.to_string(),
        ..Default::default()
    };
    if model.is_empty() || cooldowns.cooldown(model).is_some() {
        return out;
    }
    let req = ChatRequest {
        model: model.to_string(),
        messages: mask.mask_messages(&messages(history, agents)),
        tools: Vec::new(),
        options: CallOptions {
            temperature: (!refuses_temperature(model)).then_some(0.3),
            // the Conductor's: as little thinking as the model allows
            thinking: conductor_thinking(model),
            timeout: Some(TIMEOUT),
            ..Default::default()
        },
    };
    let started = Instant::now();
    let result = provider.complete(&req).await;
    out.ms = started.elapsed().as_millis() as u64;
    if let Ok(c) = result {
        out.usage = c.usage;
        out.text = clean(&c.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock::MockProvider;

    #[test]
    fn answers_are_cut_to_one_short_line() {
        assert_eq!(
            clean("\n  \"Run the tests again.\"\nBecause…").as_deref(),
            Some("Run the tests again.")
        );
        assert_eq!(
            clean("Next message: add a test for it").as_deref(),
            Some("add a test for it")
        );
        assert_eq!(clean("NONE"), None);
        assert_eq!(clean("None."), None);
        assert_eq!(clean("   "), None);
        let long = (1..=30).map(|i| format!("w{i}")).collect::<Vec<_>>();
        let got = clean(&long.join(" ")).unwrap();
        assert_eq!(got.split_whitespace().count(), MAX_WORDS);
        assert!(got.ends_with("w20…"));
    }

    #[test]
    fn the_request_holds_the_end_of_the_chat_and_the_reports() {
        let mut history = Vec::new();
        for i in 0..12 {
            history.push(Message::user(format!("question {i}")));
            history.push(Message::assistant(format!("answer {i}")));
        }
        history.push(Message::tool("call", "a long tool result"));
        let m = messages(
            &history,
            "Background agents in this chat:\n- #1 done. Report: fixed it",
        );
        assert_eq!(m.len(), 2);
        let u = &m[1].content;
        assert!(u.contains("answer 11") && u.contains("question 8"));
        assert!(!u.contains("question 7"), "only the last messages");
        assert!(!u.contains("tool result"));
        assert!(u.contains("Report: fixed it"));
        assert!(u.ends_with("The user's next message:"));
    }

    #[tokio::test]
    async fn a_call_gives_a_suggestion_and_a_failure_gives_none() {
        let p = MockProvider::new();
        p.text("s", "Commit the fix and open a PR");
        let history = vec![Message::user("fix it"), Message::assistant("Fixed.")];
        let c = Cooldowns::new();
        let mask = SecretMask::default();
        let got = suggest(&p, &c, "s", &mask, &history, "").await;
        assert_eq!(got.text.as_deref(), Some("Commit the fix and open a PR"));
        assert_eq!(got.model, "s");
        let req = &p.calls()[0];
        assert!(req.tools.is_empty());
        assert_eq!(req.options.timeout, Some(TIMEOUT));

        // nothing scripted: the mock fails the call
        let none = suggest(&p, &c, "s", &mask, &history, "").await;
        assert_eq!(none.text, None);
        // no model, no call
        let before = p.calls().len();
        assert_eq!(suggest(&p, &c, "", &mask, &history, "").await.text, None);
        assert_eq!(p.calls().len(), before);
    }
}
