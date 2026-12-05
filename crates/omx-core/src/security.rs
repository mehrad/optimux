//! Keeping saved keys away from models, chats and commands (ports parts of
//! `core/security.py`).
//!
//! A key saved in secrets.env (or a key-like variable of omx's own
//! environment) must never reach a model, even inside a file a command
//! prints. Exact values only: patterns would hide every git hash and still
//! miss custom keys.

use crate::config::Secrets;
use crate::llm::Message;

/// Shorter values would match by chance.
pub const MIN_SECRET: usize = 8;
/// A key cut by the output cap: the smallest piece at the cut that is hidden.
pub const MIN_SECRET_PIECE: usize = 6;
/// Saved next to keys but not secret (server addresses).
const NOT_SECRET_SUFFIXES: &[&str] = &["_API_BASE"];
const SECRET_NAME_SUFFIXES: &[&str] = &["_API_KEY", "_KEY", "_TOKEN", "_SECRET", "_PASSWORD"];

pub fn is_secret_name(name: &str) -> bool {
    SECRET_NAME_SUFFIXES.iter().any(|s| name.ends_with(s))
}

pub fn secret_mark(name: &str) -> String {
    format!("••••({name})")
}

/// The saved keys to hide, longest first (a key that contains another is
/// hidden whole).
#[derive(Debug, Clone, Default)]
pub struct SecretMask {
    values: Vec<(String, String)>,
}

impl SecretMask {
    /// From secrets.env and the key-like variables of `env`.
    pub fn new<I>(secrets: &Secrets, env: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut found: Vec<(String, String)> = Vec::new();
        let mut add = |name: &str, value: &str| {
            let value = value.trim();
            if value.chars().count() >= MIN_SECRET
                && !NOT_SECRET_SUFFIXES.iter().any(|s| name.ends_with(s))
                && !found.iter().any(|(_, v)| v == value)
            {
                found.push((name.to_string(), value.to_string()));
            }
        };
        for key in secrets.keys() {
            if let Some(v) = secrets.get(key) {
                add(key, v);
            }
        }
        let mut env: Vec<(String, String)> =
            env.into_iter().filter(|(k, _)| is_secret_name(k)).collect();
        env.sort();
        for (k, v) in &env {
            add(k, v);
        }
        found.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
        SecretMask { values: found }
    }

    /// From secrets.env and this process's environment.
    pub fn from_env(secrets: &Secrets) -> Self {
        Self::new(secrets, std::env::vars())
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn values(&self) -> &[(String, String)] {
        &self.values
    }

    /// Replace every saved key in `text` with `••••(NAME)`; returns the text
    /// and how many were hidden. With `edges`, a piece of a key at the very
    /// start or end of the text is hidden too (an output cap can cut through
    /// a key).
    pub fn mask(&self, text: &str, edges: bool) -> (String, usize) {
        let mut text = text.to_string();
        let mut hidden = 0;
        for (name, value) in &self.values {
            let n = text.matches(value.as_str()).count();
            if n > 0 {
                text = text.replace(value.as_str(), &secret_mark(name));
                hidden += n;
            }
            if edges {
                let chars: Vec<char> = value.chars().collect();
                for size in (MIN_SECRET_PIECE..chars.len()).rev() {
                    let head: String = chars[..size].iter().collect();
                    if text.ends_with(&head) {
                        text.truncate(text.len() - head.len());
                        text.push_str(&secret_mark(&format!("{name}, cut")));
                        hidden += 1;
                        break;
                    }
                }
                for size in (MIN_SECRET_PIECE..chars.len()).rev() {
                    let tail: String = chars[chars.len() - size..].iter().collect();
                    if text.starts_with(&tail) {
                        text = format!(
                            "{}{}",
                            secret_mark(&format!("{name}, cut")),
                            &text[tail.len()..]
                        );
                        hidden += 1;
                        break;
                    }
                }
            }
        }
        (text, hidden)
    }

    pub fn mask_str(&self, text: &str) -> String {
        self.mask(text, false).0
    }

    /// Put the keys back where they were hidden (`••••(NAME)` → value), so a
    /// file the model rewrites keeps the key it held.
    pub fn unmask(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (name, value) in &self.values {
            text = text.replace(&secret_mark(name), value);
        }
        text
    }

    /// Messages with keys hidden in contents and tool-call arguments.
    /// Reasoning blocks are never touched (they are signed).
    pub fn mask_messages(&self, messages: &[Message]) -> Vec<Message> {
        if self.is_empty() {
            return messages.to_vec();
        }
        messages
            .iter()
            .map(|m| {
                let mut m = m.clone();
                m.content = self.mask_str(&m.content);
                for tc in &mut m.tool_calls {
                    tc.arguments = self.mask_str(&tc.arguments);
                }
                m
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-ant-api03-REALSECRETVALUE1234567890";
    const GH: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    const HASH: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    fn saved() -> SecretMask {
        let s = Secrets::parse(&format!(
            "# keys\nANTHROPIC_API_KEY={KEY}\nexport OMX_GITHUB_TOKEN='{GH}'\nSHORT_KEY=abc\nOPENAI_API_BASE=https://api.example.com/v1\n"
        ));
        SecretMask::new(&s, Vec::new())
    }

    #[test]
    fn what_counts_as_a_saved_key() {
        let m = saved();
        assert_eq!(
            m.values(),
            &[
                ("OMX_GITHUB_TOKEN".to_string(), GH.to_string()),
                ("ANTHROPIC_API_KEY".to_string(), KEY.to_string())
            ]
        );
        let env = vec![
            (
                "DEEPSEEK_API_KEY".to_string(),
                "ds-0123456789abcdef".to_string(),
            ),
            (
                "HOME_DIR".to_string(),
                "/home/someone/very/long".to_string(),
            ),
        ];
        let m = SecretMask::new(&Secrets::default(), env);
        assert_eq!(
            m.values(),
            &[(
                "DEEPSEEK_API_KEY".to_string(),
                "ds-0123456789abcdef".to_string()
            )]
        );
    }

    #[test]
    fn mask_exact_values_only() {
        let m = saved();
        let text = format!(
            "key={KEY}\ntoken: {GH} and again {KEY}\ncommit {HASH}\nhttps://api.example.com/v1 abc"
        );
        let (out, n) = m.mask(&text, false);
        assert_eq!(n, 3);
        assert!(!out.contains(KEY) && !out.contains(GH));
        assert!(
            out.contains("key=••••(ANTHROPIC_API_KEY)")
                && out.contains("token: ••••(OMX_GITHUB_TOKEN)")
        );
        assert!(out.contains(HASH) && out.contains("https://api.example.com/v1 abc"));
        assert_eq!(m.unmask(&out), text);
    }

    #[test]
    fn a_key_cut_at_an_edge() {
        let m = saved();
        let (out, n) = m.mask(&format!("start {}", &KEY[..15]), true);
        assert_eq!((out.as_str(), n), ("start ••••(ANTHROPIC_API_KEY, cut)", 1));
        let (out, n) = m.mask(&format!("{}\nmore", &KEY[KEY.len() - 12..]), true);
        assert_eq!((out.as_str(), n), ("••••(ANTHROPIC_API_KEY, cut)\nmore", 1));
        let short = format!("start {}", &KEY[..5]);
        assert_eq!(m.mask(&short, true).0, short);
    }

    #[test]
    fn messages_are_masked_but_thinking_is_not() {
        let m = saved();
        let mut a = Message::assistant(format!("found {KEY}"));
        a.tool_calls = vec![crate::llm::ToolCall {
            id: "1".into(),
            name: "execute_bash".into(),
            arguments: format!("{{\"command\":\"echo {GH}\"}}"),
            thought_signatures: vec![],
        }];
        a.thinking = vec![crate::llm::ThinkingBlock::Signed {
            text: Some(KEY.into()),
            signature: "s".into(),
        }];
        let out = m.mask_messages(&[Message::user(format!("my key is {KEY}")), a]);
        assert_eq!(out[0].content, "my key is ••••(ANTHROPIC_API_KEY)");
        assert!(out[1].content.ends_with("••••(ANTHROPIC_API_KEY)"));
        assert!(
            out[1].tool_calls[0]
                .arguments
                .contains("••••(OMX_GITHUB_TOKEN)")
        );
        assert!(
            matches!(&out[1].thinking[0], crate::llm::ThinkingBlock::Signed { text: Some(t), .. } if t == KEY)
        );
    }
}
