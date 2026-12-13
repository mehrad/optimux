//! Teams of agents for one request: the Conductor may say a task is better
//! split into parts that agents do at the same time (`split`), or done by a
//! pair, one agent changing and one reviewing (`pair`). `/split` asks for a
//! split by hand.
//!
//! The Conductor only flags it (in the routing call that happens anyway).
//! A split then costs one planner call: the strong model breaks the task
//! into parts, each with its own files, using the recent conversation and
//! the agents' reports as context (so "split the plan from #3" works).
//!
//! A chain (`chain`) runs its agents one after another: each stage starts
//! when the one before it reports, with that report (and, for a review,
//! the changes) in its instructions. `/chain` starts one by hand.

use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;

use crate::config::{ChainConfig, Config};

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
    /// Agents one after another, each from the last one's report.
    Chain,
}

impl Team {
    pub fn as_str(self) -> &'static str {
        match self {
            Team::Solo => "solo",
            Team::Split => "split",
            Team::Pair => "pair",
            Team::Chain => "chain",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "solo" => Some(Team::Solo),
            "split" => Some(Team::Split),
            "pair" => Some(Team::Pair),
            "chain" => Some(Team::Chain),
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

/// The most stages a chain may have.
pub const MAX_STAGES: usize = 4;

/// Where a stage runs.
#[derive(Debug, Clone, PartialEq)]
pub enum StageModel {
    /// Where the Conductor put the request.
    Routed,
    Tier(Tier),
    /// A named agent (`[agents.<name>]` with a model).
    Agent(String),
}

/// What a stage may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageTools {
    /// The tier's own tools.
    Own,
    /// Only reading.
    ReadOnly,
    /// Only reading, and it gets the changes of the stage before it.
    Review,
}

/// One stage of a chain.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    pub title: String,
    pub model: StageModel,
    pub tools: StageTools,
}

impl Stage {
    fn new(title: &str, model: StageModel, tools: StageTools) -> Self {
        Stage {
            title: title.into(),
            model,
            tools,
        }
    }

    /// A stage by its word in `/chain search,answer`.
    pub fn named(word: &str) -> Option<Stage> {
        use StageModel::*;
        use StageTools::*;
        Some(match word {
            "search" => Stage::new("search", Tier(crate::router::Tier::Simple), ReadOnly),
            "plan" => Stage::new("plan", Routed, ReadOnly),
            "answer" => Stage::new("answer", Routed, Own),
            "code" => Stage::new("code", Routed, Own),
            "review" => Stage::new("review", Tier(crate::router::Tier::Simple), Review),
            _ => return None,
        })
    }

    /// The words `/chain` knows, for its help.
    pub const WORDS: &'static str = "search, plan, answer, code, review";
}

/// A chain: its name and stages.
#[derive(Debug, Clone, PartialEq)]
pub struct Chain {
    pub name: String,
    pub stages: Vec<Stage>,
}

impl Chain {
    /// "search → answer".
    pub fn label(&self) -> String {
        self.stages
            .iter()
            .map(|s| s.title.as_str())
            .collect::<Vec<_>>()
            .join(" → ")
    }
}

/// The chains omx knows without any config.
pub fn builtin_chains() -> Vec<Chain> {
    ["search,answer", "code,review"]
        .iter()
        .map(|spec| {
            let stages: Vec<Stage> = spec.split(',').filter_map(Stage::named).collect();
            Chain {
                name: stages[0].title.clone(),
                stages,
            }
        })
        .map(|mut c| {
            // "search" and "review" name the chains
            if c.name == "code" {
                c.name = "review".into();
            }
            c
        })
        .collect()
}

fn from_config(name: &str, c: &ChainConfig) -> Chain {
    let stages = c
        .stages
        .iter()
        .map(|st| Stage {
            title: st.title.trim().to_string(),
            model: if !st.agent.is_empty() {
                StageModel::Agent(st.agent.clone())
            } else {
                match st.tier.as_str() {
                    "simple" => StageModel::Tier(Tier::Simple),
                    "complex" => StageModel::Tier(Tier::Complex),
                    _ => StageModel::Routed,
                }
            },
            tools: match st.tools.as_str() {
                "read_only" => StageTools::ReadOnly,
                "review" => StageTools::Review,
                _ => StageTools::Own,
            },
        })
        .collect();
    Chain {
        name: name.to_string(),
        stages,
    }
}

/// The chain called `name`: one from `[chains.<name>]` first, then the
/// built-in ones. None when there is no such chain.
pub fn find_chain(name: &str, config: &Config) -> Option<Chain> {
    let name = name.trim().to_lowercase();
    if let Some(c) = config.chains.get(&name) {
        return Some(from_config(&name, c));
    }
    builtin_chains().into_iter().find(|c| c.name == name)
}

/// What `/chain` was given: a chain's name, or stage words joined by
/// commas ("search,answer"). Err says what is wrong.
pub fn parse_chain(spec: &str, config: &Config) -> Result<Chain, String> {
    let spec = spec.trim().to_lowercase();
    if spec.is_empty() {
        return Err("say which stages: /chain search,answer <task>".into());
    }
    if !spec.contains(',') {
        return find_chain(&spec, config).ok_or_else(|| {
            format!(
                "there is no chain called '{spec}'. Use a chain's name, or stages joined by commas ({})",
                Stage::WORDS
            )
        });
    }
    let mut stages = Vec::new();
    for w in spec.split(',').map(str::trim) {
        match Stage::named(w) {
            Some(st) => stages.push(st),
            None => {
                return Err(format!("'{w}' isn't a stage. Stages: {}", Stage::WORDS));
            }
        }
    }
    if !(2..=MAX_STAGES).contains(&stages.len()) {
        return Err(format!("a chain has 2 to {MAX_STAGES} stages"));
    }
    Ok(Chain { name: spec, stages })
}

/// The chain a configured team runs as: the first agent writes, then each
/// of the others reviews.
pub fn team_chain(names: &[String]) -> Chain {
    let stages = names
        .iter()
        .enumerate()
        .map(|(i, n)| Stage {
            title: if i == 0 {
                "code".into()
            } else {
                "review".into()
            },
            model: StageModel::Agent(n.clone()),
            tools: if i == 0 {
                StageTools::Own
            } else {
                StageTools::Review
            },
        })
        .collect();
    Chain {
        name: "review".into(),
        stages,
    }
}

/// What the agent of stage `me` is told when it is made: its place in the
/// chain. `ids[i]` is the agent number of stage `i`.
pub fn stage_note(request: &str, me: usize, chain: &Chain, ids: &[u32]) -> String {
    let st = &chain.stages[me];
    let list: Vec<String> = chain
        .stages
        .iter()
        .zip(ids)
        .map(|(s, id)| format!("#{id} {}", s.title))
        .collect();
    let mut s = format!(
        "You are stage {} of {} of a chain of agents ({}), working one after another on: \"{}\". Your stage: {}.\n",
        me + 1,
        chain.stages.len(),
        list.join(" → "),
        clip(request.trim(), 300),
        st.title
    );
    s.push_str(match (st.title.as_str(), st.tools) {
        ("search", _) => {
            "Find what the next stage needs: the files, functions and facts that matter, with paths. Only \
             read. Your report is all the next stage gets, so make it complete: paths, names and short quotes.\n"
        }
        ("plan", _) => {
            "Only read, and write a short numbered plan the next stage can follow: the files and the steps.\n"
        }
        (_, StageTools::Review) => {
            "Review the change the stage before you made (it is below). Only read. Report what is wrong or \
             missing, with file and line, and say plainly if it is fine.\n"
        }
        (_, StageTools::ReadOnly) => "Only read; report what you found.\n",
        _ => "",
    });
    if me + 1 < chain.stages.len() {
        s.push_str(&format!(
            "The next stage ({}) starts from your report.\n",
            chain.stages[me + 1].title
        ));
    }
    s
}

/// What a stage gets from the one before it, when it starts.
pub fn handoff_note(from: u32, title: &str, report: &str, changes: &str) -> String {
    let mut s = format!(
        "The report of #{from} ({title}), the stage before you:\n{}\n",
        clip(report.trim(), REPORT_CHARS)
    );
    if !changes.trim().is_empty() {
        s.push_str(&format!(
            "The changes #{from} made:\n{}\n",
            clip(changes.trim(), CHANGES_CHARS)
        ));
    }
    s
}

/// Characters of a stage's report the next stage gets.
const REPORT_CHARS: usize = 6000;
/// Characters of a stage's changes a review gets.
const CHANGES_CHARS: usize = 12000;

/// Whether `report` says its agent started or handed work to another
/// agent, which models can't do. A heuristic: it only marks the report.
pub fn claims_handoff(report: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?ix)
            \b(i|i'll|i’ll|i've|i’ve|i\s+have|i\s+will|i'm|i’m|i\s+am|we'll|we\s+will)\s+
            (now\s+|also\s+|then\s+)?(going\s+to\s+)?
            (dispatch(ed|ing)?|launch(ed|ing)?|spawn(ed|ing)?|start(ed|ing)?|kick(ed|ing)?\s+off|
             delegat(e|ed|ing)|hand(ed|ing)?\s+(it|this|the\s+\w+)\s+(off\s+)?to|assign(ed|ing)?)
            \b[^.\n]{0,60}\bagents?\b",
        )
        .expect("a valid pattern")
    })
    .is_match(report)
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
        for t in [Team::Solo, Team::Split, Team::Pair, Team::Chain] {
            assert_eq!(Team::parse(t.as_str()), Some(t));
        }
        assert_eq!(Team::parse("crowd"), None);
    }

    #[test]
    fn chains_by_name_and_by_stages() {
        let c = Config::default();
        assert_eq!(find_chain("search", &c).unwrap().label(), "search → answer");
        assert_eq!(find_chain("Review", &c).unwrap().label(), "code → review");
        assert!(find_chain("nope", &c).is_none());
        let ch = parse_chain("search,answer", &c).unwrap();
        assert_eq!(ch.stages[0].tools, StageTools::ReadOnly);
        assert_eq!(ch.stages[0].model, StageModel::Tier(Tier::Simple));
        assert_eq!(ch.stages[1].model, StageModel::Routed);
        assert!(
            parse_chain("search,dance", &c)
                .unwrap_err()
                .contains("'dance'")
        );
        assert!(parse_chain("search", &c).is_ok());
        assert!(parse_chain("answer", &c).is_err());
        assert!(parse_chain("search,plan,code,review,answer", &c).is_err());
    }

    #[test]
    fn unknown_chain_falls_back_to_solo() {
        // the Conductor's chain name is looked up; an unknown one is no chain
        let c = Config::default();
        assert_eq!(find_chain("nope", &c), None);
        assert!(find_chain("search", &c).is_some());
    }

    #[test]
    fn configured_team_runs_as_review_chain() {
        let ch = team_chain(&["claude".into(), "qwen".into()]);
        assert_eq!(ch.label(), "code → review");
        assert_eq!(ch.stages[0].model, StageModel::Agent("claude".into()));
        assert_eq!(ch.stages[0].tools, StageTools::Own);
        assert_eq!(ch.stages[1].model, StageModel::Agent("qwen".into()));
        assert_eq!(ch.stages[1].tools, StageTools::Review);
    }

    #[test]
    fn each_stage_knows_its_place() {
        let ch = find_chain("search", &Config::default()).unwrap();
        let first = stage_note("how is X priced?", 0, &ch, &[6, 7]);
        assert!(first.contains("stage 1 of 2"), "{first}");
        assert!(first.contains("#6 search → #7 answer"), "{first}");
        assert!(first.contains("next stage (answer)"), "{first}");
        let last = stage_note("how is X priced?", 1, &ch, &[6, 7]);
        assert!(!last.contains("next stage"), "{last}");
        let review = find_chain("review", &Config::default()).unwrap();
        assert!(stage_note("t", 1, &review, &[1, 2]).contains("Review the change"));
        let h = handoff_note(6, "search", "Found src/a.rs", "--- a\n+++ b");
        assert!(h.contains("#6 (search)") && h.contains("Found src/a.rs") && h.contains("+++ b"));
        assert!(!handoff_note(6, "search", "r", "").contains("changes"));
    }

    #[test]
    fn pretend_hand_offs_are_caught() {
        for yes in [
            "I'll dispatch a background agent to implement the steps.",
            "Now I'll start a background agent to begin implementing the cross-section feature.",
            "I've loaded the doc. Now I'll dispatch a background agent (Simple Claude) to start.",
            "I have delegated the rest to another agent.",
            "I'm launching a sub-agent for the tests.",
        ] {
            assert!(claims_handoff(yes), "{yes}");
        }
        for no in [
            "agent #5 wrote the guide; I didn't change any code",
            "I started the tests and they pass.",
            "The agent config is in agents.rs; I changed it to start at 1.",
            "Agent #6 was dispatched earlier by you.",
        ] {
            assert!(!claims_handoff(no), "{no}");
        }
    }
}
