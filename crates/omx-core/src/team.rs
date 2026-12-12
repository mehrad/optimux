//! Teams of agents for one request: the Conductor may say a task is better
//! split into parts that agents do at the same time (`split`), or done by a
//! pair, one agent changing and one reviewing (`pair`). `/split` asks for a
//! split by hand.
//!
//! The Conductor only flags it (in the routing call that happens anyway).
//! A split then costs one planner call: the strong model breaks the task
//! into parts, each with its own files, using the recent conversation and
//! the agents' reports as context (so "split the plan from #3" works).

use serde::Deserialize;

use crate::llm::{Message, Role};
use crate::router::Tier;

/// How many agents a split may start at most.
pub const MAX_PARTS: usize = 4;

/// Characters of each recent message the planner sees.
const CONTEXT_CHARS: usize = 1500;
/// Recent messages of the conversation the planner sees.
const CONTEXT_MESSAGES: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Team {
    /// One agent (the usual).
    #[default]
    Solo,
    /// Independent parts, one agent each, at the same time.
    Split,
    /// One agent changes, another reviews read-only, at the same time.
    Pair,
}

impl Team {
    pub fn as_str(self) -> &'static str {
        match self {
            Team::Solo => "solo",
            Team::Split => "split",
            Team::Pair => "pair",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "solo" => Some(Team::Solo),
            "split" => Some(Team::Split),
            "pair" => Some(Team::Pair),
            _ => None,
        }
    }
}

/// One part of a split: what one agent does.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    /// A few words, shown in the announcement and the panel.
    pub title: String,
    /// The full instruction the agent gets.
    pub task: String,
    pub tier: Tier,
    /// The files this part changes (no other part changes them).
    pub files: Vec<String>,
}

pub const PLANNER_PROMPT: &str = concat!(
    "You split a coding task into parts that separate agents do at the same time, each on its own. ",
    "The agents share one project folder and can't talk to each other, so every part must stand alone: ",
    "it must not wait for another part, and no file may be changed by two parts.\n\n",
    "The task may point at the conversation (e.g. 'split the plan from #3' or 'do that in parallel'); ",
    "then take the work from the conversation and agent reports you are given.\n\n",
    "Rules:\n",
    "- 2 to 4 parts. Fewer, larger parts are better than many small ones.\n",
    "- task: a complete instruction for the agent, with the files and the goal; it doesn't see the ",
    "other parts or the conversation.\n",
    "- tier: \"simple\" for a small, focused change; \"complex\" for multi-step work, design or debugging.\n",
    "- files: the files the part changes (paths from the project root); empty if it only reads.\n",
    "- If the work can't be split into independent parts, reply {\"parts\": []}.\n\n",
    r#"Reply with only JSON: {"parts": [{"title": "a few words", "task": "...", "tier": "simple", "files": ["path"]}]}"#,
);

/// What the planner sees from the chat: the last few messages, then the
/// agents and their reports ("" when there is nothing).
pub fn context(history: &[Message], roster: &str) -> String {
    let mut s = String::new();
    let start = history.len().saturating_sub(CONTEXT_MESSAGES);
    for m in &history[start..] {
        let who = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            _ => continue,
        };
        let text = m.content.trim();
        if text.is_empty() {
            continue;
        }
        s.push_str(&format!("{who}: {}\n", clip(text, CONTEXT_CHARS)));
    }
    if !roster.is_empty() {
        s.push('\n');
        s.push_str(roster);
    }
    s
}

fn clip(s: &str, chars: usize) -> String {
    if s.chars().count() <= chars {
        return s.to_string();
    }
    let mut t: String = s.chars().take(chars).collect();
    t.push('…');
    t
}

/// The planner's messages for `request` (the user's words; may be empty
/// for "take it from the conversation").
pub fn planner_messages(request: &str, context: &str) -> Vec<Message> {
    let request = if request.trim().is_empty() {
        "Split the latest plan or task from the conversation."
    } else {
        request.trim()
    };
    let mut user = String::new();
    if !context.trim().is_empty() {
        user.push_str("The conversation so far, for context:\n");
        user.push_str(context.trim());
        user.push_str("\n\n");
    }
    user.push_str("The task to split:\n");
    user.push_str(request);
    vec![Message::system(PLANNER_PROMPT), Message::user(user)]
}

#[derive(Deserialize)]
struct RawPlan {
    #[serde(default)]
    parts: Vec<RawPart>,
}

#[derive(Deserialize)]
struct RawPart {
    #[serde(default)]
    title: String,
    #[serde(default)]
    task: String,
    #[serde(default)]
    tier: String,
    #[serde(default)]
    files: Vec<String>,
}

/// The parts from the planner's answer, checked: 2 to [`MAX_PARTS`] parts,
/// each with a task, no file in two parts. Err says why it can't be used
/// (the request then runs as one agent).
pub fn parse_plan(content: &str) -> Result<Vec<Part>, String> {
    let c = content.trim();
    let c = match (c.find('{'), c.rfind('}')) {
        (Some(a), Some(b)) if a < b => &c[a..=b],
        _ => return Err("its answer wasn't the JSON it was asked for".into()),
    };
    let raw: RawPlan = serde_json::from_str(c)
        .map_err(|_| "its answer wasn't the JSON it was asked for".to_string())?;
    let mut parts = Vec::new();
    for p in raw.parts {
        let task = p.task.trim().to_string();
        if task.is_empty() {
            continue;
        }
        let title = match p.title.trim() {
            "" => clip(&task, 40),
            t => clip(t, 60),
        };
        let mut files: Vec<String> = Vec::new();
        for f in p.files {
            let f = f.trim().trim_start_matches("./").to_string();
            if !f.is_empty() && !files.contains(&f) {
                files.push(f);
            }
        }
        parts.push(Part {
            title,
            task,
            // anything but "simple" gets the strong model: safer for a part
            // the planner wasn't sure about
            tier: if p.tier.trim().eq_ignore_ascii_case("simple") {
                Tier::Simple
            } else {
                Tier::Complex
            },
            files,
        });
    }
    if parts.len() < 2 {
        return Err("it found no independent parts".into());
    }
    if parts.len() > MAX_PARTS {
        return Err(format!(
            "it made {} parts (at most {MAX_PARTS})",
            parts.len()
        ));
    }
    for (i, p) in parts.iter().enumerate() {
        for f in &p.files {
            if let Some(q) = parts[i + 1..].iter().find(|q| q.files.contains(f)) {
                return Err(format!(
                    "two parts (\"{}\" and \"{}\") would change {f}",
                    p.title, q.title
                ));
            }
        }
    }
    Ok(parts)
}

/// What the agent of part `me` is told: its part, its files, and who does
/// the rest. `ids[i]` is the agent number of part `i`.
pub fn part_note(request: &str, me: usize, parts: &[Part], ids: &[u32]) -> String {
    let p = &parts[me];
    let mut s = format!(
        "You do part {} of {} of a split task. The whole task: \"{}\". Your part: {}.\n",
        me + 1,
        parts.len(),
        clip(request.trim(), 300),
        p.title
    );
    if p.files.is_empty() {
        s.push_str("Your part shouldn't need to change files.\n");
    } else {
        s.push_str(&format!("Your files: {}.\n", p.files.join(", ")));
    }
    s.push_str("The other parts run at the same time:\n");
    for (i, q) in parts.iter().enumerate().filter(|(i, _)| *i != me) {
        let files = if q.files.is_empty() {
            String::new()
        } else {
            format!(" (files: {})", q.files.join(", "))
        };
        let id = ids.get(i).map(|n| format!("#{n} ")).unwrap_or_default();
        s.push_str(&format!("- {id}{}{files}\n", q.title));
    }
    s.push_str(
        "Don't change the other parts' files. If your part needs a change there, leave it and say so in your \
         report. Don't wait for the other agents.\n",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_parses_and_is_checked() {
        let parts = parse_plan(
            r#"```json
            {"parts": [
              {"title": "pricing tests", "task": "Add tests for pricing.rs", "tier": "simple", "files": ["./crates/a.rs"]},
              {"title": "", "task": "Refactor the router", "tier": "complex", "files": ["crates/b.rs", "crates/b.rs"]}
            ]}
            ```"#,
        )
        .unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].tier, Tier::Simple);
        assert_eq!(parts[0].files, vec!["crates/a.rs"]);
        assert_eq!(parts[1].title, "Refactor the router");
        assert_eq!(parts[1].tier, Tier::Complex);
        assert_eq!(parts[1].files, vec!["crates/b.rs"]);
    }

    #[test]
    fn plans_that_cant_be_used_say_why() {
        assert!(parse_plan("no json").is_err());
        assert!(
            parse_plan(r#"{"parts": []}"#)
                .unwrap_err()
                .contains("no independent")
        );
        // one real part is no split
        assert!(parse_plan(r#"{"parts": [{"task": "a"}, {"task": " "}]}"#).is_err());
        let five = (0..5)
            .map(|i| format!(r#"{{"task": "t{i}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            parse_plan(&format!(r#"{{"parts": [{five}]}}"#))
                .unwrap_err()
                .contains("at most")
        );
        let clash = r#"{"parts": [{"title": "a", "task": "x", "files": ["f.rs"]},
                                  {"title": "b", "task": "y", "files": ["./f.rs"]}]}"#;
        assert!(parse_plan(clash).unwrap_err().contains("f.rs"));
    }

    #[test]
    fn the_planner_gets_the_conversation_and_reports() {
        let history = vec![
            Message::user("plan the /split command"),
            Message::assistant("Agent #3 took this on."),
        ];
        let ctx = context(
            &history,
            "Background agents in this chat:\n- #3 complex: Report: 1. a 2. b\n",
        );
        assert!(ctx.contains("user: plan the /split command"));
        assert!(ctx.contains("#3 complex"));
        let m = planner_messages("", &ctx);
        assert_eq!(m[0].content, PLANNER_PROMPT);
        assert!(m[1].content.contains("plan the /split command"));
        assert!(m[1].content.contains("latest plan or task"));
        assert!(
            !planner_messages("do x", "")[1]
                .content
                .contains("conversation so far")
        );
    }

    #[test]
    fn each_part_knows_its_files_and_the_others() {
        let parts = vec![
            Part {
                title: "tests".into(),
                task: "t".into(),
                tier: Tier::Simple,
                files: vec!["a.rs".into()],
            },
            Part {
                title: "docs".into(),
                task: "d".into(),
                tier: Tier::Simple,
                files: vec!["README.md".into()],
            },
        ];
        let n = part_note("tests and docs", 0, &parts, &[6, 7]);
        assert!(n.contains("part 1 of 2"));
        assert!(n.contains("Your files: a.rs"));
        assert!(n.contains("#7 docs (files: README.md)"));
        assert!(!n.contains("#6"));
    }

    #[test]
    fn team_names_round_trip() {
        for t in [Team::Solo, Team::Split, Team::Pair] {
            assert_eq!(Team::parse(t.as_str()), Some(t));
        }
        assert_eq!(Team::parse("crowd"), None);
    }
}
