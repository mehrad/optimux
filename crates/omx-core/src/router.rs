//! The Conductor: picks Simple or Complex for each request (ports
//! `llm_client.route_model_with_usage` and `agents.get_router_prompt`).
//!
//! One short call at temperature 0 with a 10 s limit, JSON mode where the
//! provider supports it, and the lowest thinking level for models that think
//! by default (Gemini 3, the first gpt-5 models). Anything other than
//! `"complex"` means simple: bad output, errors and timeouts all start on
//! Simple, and escalation recovers if that was wrong. `note` says why, so
//! the chat can tell the user instead of hiding it.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::{CONDUCTOR_OFF, Routing, Thinking};
use crate::llm::{CallOptions, ChatRequest, LlmError, Message, Provider, Usage, provider_of};
use crate::providers::{Cooldowns, classify};
use crate::security::SecretMask;
pub use crate::team::Team;
use crate::{Error, Result};

pub const CONDUCTOR_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Simple,
    Complex,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Simple => "simple",
            Tier::Complex => "complex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "simple" => Some(Tier::Simple),
            "complex" => Some(Tier::Complex),
            _ => None,
        }
    }

    pub fn other(self) -> Self {
        match self {
            Tier::Simple => Tier::Complex,
            Tier::Complex => Tier::Simple,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouteDecision {
    pub tier: Tier,
    /// The Conductor model, or "off".
    pub model: String,
    /// None when no call was made or it failed before returning usage.
    pub usage: Option<Usage>,
    pub ms: u64,
    /// Why the request starts on Simple without the Conductor's word ("" when it answered).
    pub note: String,
    /// The Conductor called it conversation: answer in the chat, no agent.
    /// (Its tier is Simple.)
    pub chat: bool,
    /// The Conductor thinks a team would do this task better (split into
    /// parts, a pair or a chain). Solo when it didn't answer or it is
    /// conversation.
    pub team: TeamCall,
}

/// The team part of the Conductor's answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TeamCall {
    pub team: Team,
    /// The chain it named, for [`Team::Chain`] ("search", "review", or one
    /// from `[chains.<name>]`).
    pub chain: Option<String>,
    /// The request only reads (a question, a status check): no team.
    pub read_only: bool,
}

impl TeamCall {
    pub fn solo() -> Self {
        Self::default()
    }
}

/// The Conductor's system prompt, verbatim from Optimux (no skills, no plan mode).
pub const ROUTER_PROMPT: &str = concat!(
    "You are the router for Optimux, a coding assistant. Classify the user's request by difficulty.\n",
    "Both tiers can run terminal commands and edit files, so classify by how hard the task is, ",
    "not by whether it needs tools.\n\n",
    "chat: greetings and small talk; questions about this conversation, about the agents working in the ",
    "background (e.g. 'how is it going?') or about omx itself; general questions that need nothing from the ",
    "project's files.\n",
    "simple: questions and explanations about the project; a single command or file lookup ",
    "(e.g. 'list the files', 'what does executor.py do?'); a small edit to one file; saving a preference.\n",
    "complex: multi-step tasks; changes across several files; refactoring; architecture or design work; ",
    "debugging that needs investigation; writing a feature with tests; and any request where the user asks ",
    "for the complex or strong model, or for deeper or harder thinking.\n\n",
    "For a simple or complex task you may add \"team\" when several agents at once would do it better:\n",
    "split: it has two or more independent parts that change different files and can be done at the same time ",
    "(e.g. 'add tests for pricing.rs, router.rs and usage.rs', 'do the steps of that plan in parallel'), or the ",
    "user asks for parallel or several agents.\n",
    "pair: one complex change that is risky (security, data, concurrency, the core of the app) where a second ",
    "agent reviewing it at the same time would catch mistakes, or the user asks for a pair or a reviewer.\n",
    "chain: agents one after another, each starting from the last one's report. Add \"chain\": \"search\" when the ",
    "answer first needs a search of the project (files, facts), or \"chain\": \"review\" when a change should be ",
    "reviewed after it is made.\n",
    "Leave \"team\" out for everything else; most tasks need one agent.\n",
    "Add \"read_only\": true when the request only reads or asks (a question, a status check, show me): it never ",
    "gets a team.\n\n",
    r#"Reply with only JSON: {"complexity": "chat"}, {"complexity": "simple"} or {"complexity": "complex"}, "#,
    r#"with "team": "split", "pair" or "chain" added when it helps (e.g. {"complexity": "complex", "team": "split"}, "#,
    r#"{"complexity": "simple", "team": "chain", "chain": "search"})."#,
);

pub fn conductor_messages(prompt: &str) -> Vec<Message> {
    vec![Message::system(ROUTER_PROMPT), Message::user(prompt)]
}

fn strip_markdown(content: &str) -> &str {
    let c = content.trim();
    if let Some(rest) = c.strip_prefix("```json") {
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else if let Some(rest) = c.strip_prefix("```") {
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else {
        c
    }
}

/// `complex` or `simple` from the Conductor's answer; None when it isn't JSON.
/// Anything other than "complex" (including the retired "tool" class) is simple.
pub fn parse_complexity(content: &str) -> Option<Tier> {
    parse_route(content).map(|(t, _)| t)
}

/// The tier, and whether it is conversation ("chat", on the simple tier).
pub fn parse_route(content: &str) -> Option<(Tier, bool)> {
    parse_decision(content).map(|(t, chat, _)| (t, chat))
}

/// The tier, whether it is conversation, and the team it asked for
/// (Solo for conversation, a missing or unknown "team", or a chain with
/// no name).
pub fn parse_decision(content: &str) -> Option<(Tier, bool, TeamCall)> {
    let mut clean = strip_markdown(content);
    if let (Some(start), Some(end)) = (clean.find('{'), clean.rfind('}'))
        && start < end
    {
        clean = &clean[start..=end];
    }
    let data: serde_json::Value = serde_json::from_str(clean).ok()?;
    let (tier, chat) = match data.get("complexity").and_then(|v| v.as_str()) {
        Some("complex") => (Tier::Complex, false),
        Some("chat") => (Tier::Simple, true),
        _ => (Tier::Simple, false),
    };
    let mut team = match data.get("team").and_then(|v| v.as_str()) {
        Some(t) if !chat => Team::parse(&t.trim().to_lowercase()).unwrap_or_default(),
        _ => Team::Solo,
    };
    let chain = data
        .get("chain")
        .and_then(|v| v.as_str())
        .map(|c| c.trim().to_lowercase())
        .filter(|c| !c.is_empty());
    let read_only = !chat && data.get("read_only").and_then(|v| v.as_bool()) == Some(true);
    if team == Team::Chain && chain.is_none() {
        team = Team::Solo;
    }
    let chain = if team == Team::Chain { chain } else { None };
    Some((
        tier,
        chat,
        TeamCall {
            team,
            chain,
            read_only,
        },
    ))
}

fn bare_name(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).to_lowercase()
}

/// The first gpt-5 models, whose lowest thinking level is "minimal" and who
/// think at "medium" unless told.
fn is_first_gpt5(model: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^gpt-5(-mini|-nano)?(-\d{4}-\d{2}-\d{2})?$").unwrap())
        .is_match(&bare_name(model))
}

/// The Conductor only classifies, so keep thinking as low as the model
/// allows. Gemini 3 thinks by default (hidden, billed), except Gemma models
/// served under gemini/, which refuse the setting. Others don't think unless
/// asked, so nothing is sent.
pub fn conductor_thinking(model: &str) -> Option<Thinking> {
    if model.starts_with("gemini/") && !model.to_lowercase().contains("gemma") {
        return Some(Thinking::Minimal);
    }
    is_first_gpt5(model).then_some(Thinking::Minimal)
}

/// OpenAI reasoning models refuse a temperature (LiteLLM's drop_params left it out).
pub fn refuses_temperature(model: &str) -> bool {
    let name = bare_name(model);
    let openai = matches!(provider_of(model), "openai" | "");
    openai
        && (name.starts_with("gpt-5")
            || name.starts_with("o1")
            || name.starts_with("o3")
            || name.starts_with("o4"))
}

/// Models known to take a thinking level, so "ultrathink" can raise it:
/// OpenAI's reasoning models, Claude 3.7 and 4 onwards, Gemini 2.5 and 3.
/// Others get the complex tier only (an unknown level could be refused).
pub fn can_think_harder(model: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    let name = bare_name(model);
    match provider_of(model) {
        "openai" => refuses_temperature(model),
        "anthropic" => R
            .get_or_init(|| Regex::new(r"^claude-(3-7-|(opus|sonnet|haiku)-[4-9]|[4-9])").unwrap())
            .is_match(&name),
        "gemini" => {
            !name.contains("gemma")
                && (name.starts_with("gemini-2.5") || name.starts_with("gemini-3"))
        }
        _ => false,
    }
}

/// Providers whose JSON mode genai passes on.
pub fn supports_json_mode(model: &str) -> bool {
    match provider_of(model) {
        "openai" | "gemini" | "groq" | "deepseek" | "xai" | "ollama" | "ollama_chat"
        | "mistral" => true,
        "" => {
            let n = model.to_lowercase();
            n.starts_with("gpt-") || n.starts_with("gemini-")
        }
        _ => false,
    }
}

fn conductor_options(model: &str) -> CallOptions {
    CallOptions {
        temperature: (!refuses_temperature(model)).then_some(0.0),
        thinking: conductor_thinking(model),
        json_mode: supports_json_mode(model),
        timeout: Some(CONDUCTOR_TIMEOUT),
        max_tokens: None,
    }
}

/// Ask the Conductor for a tier. `routing` is the one that applies to the
/// project. Errors only when no Conductor is configured at all.
pub async fn route(
    provider: &dyn Provider,
    cooldowns: &Cooldowns,
    routing: &Routing,
    mask: &SecretMask,
    prompt: &str,
) -> Result<RouteDecision> {
    route_model(provider, cooldowns, &routing.conductor, mask, prompt).await
}

pub(crate) async fn route_model(
    provider: &dyn Provider,
    cooldowns: &Cooldowns,
    model: &str,
    mask: &SecretMask,
    prompt: &str,
) -> Result<RouteDecision> {
    if model.is_empty() {
        return Err(Error::Invalid(
            "Routing isn't configured: set routing.conductor (or \"off\") in ~/.omx/config.toml, or run `omx init`.".into(),
        ));
    }
    let skip = |note: String| RouteDecision {
        tier: Tier::Simple,
        model: model.to_string(),
        usage: None,
        ms: 0,
        note,
        chat: false,
        team: TeamCall::solo(),
    };
    if model == CONDUCTOR_OFF {
        return Ok(skip(String::new()));
    }
    if let Some(info) = cooldowns.cooldown(model) {
        // known to be down: don't spend a request
        return Ok(skip(format!("it is paused after errors: {}", info.summary)));
    }
    let started = Instant::now();
    let mut req = ChatRequest {
        model: model.to_string(),
        messages: mask.mask_messages(&conductor_messages(prompt)),
        tools: Vec::new(),
        options: conductor_options(model),
    };
    let mut result = complete_route(provider, &req).await;
    // A refused request is tried once more without the extras (thinking level,
    // JSON mode, temperature), which not every model accepts.
    if let Err(e) = &result {
        let o = &req.options;
        let extras = o.thinking.is_some() || o.json_mode || o.temperature.is_some();
        if e.status == Some(400) && extras {
            req.options = CallOptions {
                timeout: Some(CONDUCTOR_TIMEOUT),
                ..Default::default()
            };
            result = complete_route(provider, &req).await;
        }
    }
    let ms = started.elapsed().as_millis() as u64;
    Ok(match result {
        Ok(c) => {
            let ((tier, chat, team), note) = match parse_decision(&c.text) {
                Some(r) => (r, String::new()),
                None => (
                    (Tier::Simple, false, TeamCall::solo()),
                    "its answer wasn't the JSON it was asked for".to_string(),
                ),
            };
            RouteDecision {
                tier,
                model: model.to_string(),
                usage: c.usage,
                ms,
                note,
                chat,
                team,
            }
        }
        Err(e) => RouteDecision {
            tier: Tier::Simple,
            model: model.to_string(),
            usage: None,
            ms,
            note: failure_note(cooldowns, model, &e),
            chat: false,
            team: TeamCall::solo(),
        },
    })
}

async fn complete_route(
    provider: &dyn Provider,
    req: &ChatRequest,
) -> std::result::Result<crate::llm::Completion, LlmError> {
    tokio::time::timeout(CONDUCTOR_TIMEOUT, provider.complete(req))
        .await
        .unwrap_or_else(|_| Err(LlmError::timed_out("Conductor request timed out")))
}

fn failure_note(cooldowns: &Cooldowns, model: &str, e: &LlmError) -> String {
    let info = cooldowns.record_failure(model, e);
    debug_assert_eq!(info.kind, classify(e).kind);
    if info.summary.is_empty() {
        "the call failed".into()
    } else {
        format!("the call failed: {}", info.summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock::MockProvider;

    fn routing(conductor: &str) -> Routing {
        Routing {
            conductor: conductor.into(),
            simple: "s".into(),
            complex: "c".into(),
        }
    }

    async fn decide(p: &MockProvider, conductor: &str) -> RouteDecision {
        route(
            p,
            &Cooldowns::new(),
            &routing(conductor),
            &SecretMask::default(),
            "anything",
        )
        .await
        .unwrap()
    }

    #[test]
    fn parsing() {
        for (content, expected) in [
            (r#"{"complexity": "complex"}"#, Some(Tier::Complex)),
            (r#"{"complexity": "simple"}"#, Some(Tier::Simple)),
            (
                "```json\n{\"complexity\": \"complex\"}\n```",
                Some(Tier::Complex),
            ),
            (
                "```\n{\"complexity\": \"complex\"}\n```",
                Some(Tier::Complex),
            ),
            (
                r#"Sure! {"complexity": "complex"} hope that helps"#,
                Some(Tier::Complex),
            ),
            (r#"{"complexity": "tool"}"#, Some(Tier::Simple)),
            ("I think it should be complex.", None),
            ("", None),
        ] {
            assert_eq!(parse_complexity(content), expected, "{content:?}");
        }
        assert_eq!(
            parse_route(r#"{"complexity": "chat"}"#),
            Some((Tier::Simple, true))
        );
        assert_eq!(
            parse_route(r#"{"complexity": "complex"}"#),
            Some((Tier::Complex, false))
        );
        assert_eq!(
            parse_route(r#"{"complexity": "tool"}"#),
            Some((Tier::Simple, false))
        );
    }

    #[test]
    fn the_conductor_may_ask_for_a_team() {
        for (content, team) in [
            (r#"{"complexity": "complex", "team": "split"}"#, Team::Split),
            (r#"{"complexity": "complex", "team": "Pair"}"#, Team::Pair),
            (r#"{"complexity": "simple", "team": "split"}"#, Team::Split),
            (r#"{"complexity": "complex"}"#, Team::Solo),
            (r#"{"complexity": "complex", "team": "crowd"}"#, Team::Solo),
            (r#"{"complexity": "complex", "team": 3}"#, Team::Solo),
            // conversation never starts a team
            (r#"{"complexity": "chat", "team": "split"}"#, Team::Solo),
        ] {
            assert_eq!(parse_decision(content).unwrap().2.team, team, "{content}");
        }
        assert_eq!(
            parse_decision(r#"{"complexity": "complex", "team": "pair"}"#)
                .map(|(t, c, call)| (t, c, call.team)),
            Some((Tier::Complex, false, Team::Pair))
        );
    }

    #[test]
    fn the_conductor_may_name_a_chain_and_mark_read_only() {
        let (_, _, call) =
            parse_decision(r#"{"complexity": "simple", "team": "chain", "chain": "Search"}"#)
                .unwrap();
        assert_eq!(
            call,
            TeamCall {
                team: Team::Chain,
                chain: Some("search".into()),
                read_only: false
            }
        );
        // a chain with no name is no chain
        let (_, _, call) = parse_decision(r#"{"complexity": "simple", "team": "chain"}"#).unwrap();
        assert_eq!(call.team, Team::Solo);
        // a name without the chain team is ignored
        let (_, _, call) =
            parse_decision(r#"{"complexity": "simple", "team": "split", "chain": "x"}"#).unwrap();
        assert_eq!((call.team, call.chain), (Team::Split, None));
        let (_, _, call) =
            parse_decision(r#"{"complexity": "simple", "read_only": true}"#).unwrap();
        assert!(call.read_only);
        // conversation is never marked
        let (_, _, call) = parse_decision(r#"{"complexity": "chat", "read_only": true}"#).unwrap();
        assert!(!call.read_only);
    }

    #[tokio::test]
    async fn answers_route_and_bad_answers_are_named() {
        let p = MockProvider::new();
        p.text("t", r#"{"complexity": "complex"}"#);
        let d = decide(&p, "t").await;
        assert_eq!(
            (d.tier, d.note.as_str(), d.model.as_str()),
            (Tier::Complex, "", "t")
        );
        assert!(d.usage.is_some());
        p.text("t", "It is complex, I think.");
        let d = decide(&p, "t").await;
        assert_eq!(d.tier, Tier::Simple);
        assert!(d.note.contains("wasn't the JSON"));
    }

    #[tokio::test]
    async fn call_settings() {
        let p = MockProvider::new();
        p.text("gemini/gemini-3.6-flash", r#"{"complexity": "simple"}"#);
        decide(&p, "gemini/gemini-3.6-flash").await;
        let req = &p.calls()[0];
        assert_eq!(req.options.temperature, Some(0.0));
        assert_eq!(req.options.thinking, Some(Thinking::Minimal));
        assert!(req.options.json_mode);
        assert_eq!(req.options.timeout, Some(CONDUCTOR_TIMEOUT));
        assert_eq!(req.messages[0].content, ROUTER_PROMPT);
        assert_eq!(req.messages[1].content, "anything");
        assert!(req.tools.is_empty());
    }

    #[test]
    fn thinking_and_temperature_per_model() {
        assert_eq!(conductor_thinking("gemini/gemma-4-26b-it"), None);
        assert_eq!(
            conductor_thinking("gemini/gemini-2.5-flash"),
            Some(Thinking::Minimal)
        );
        assert_eq!(conductor_thinking("anthropic/claude-haiku-4-5"), None);
        for m in [
            "openai/gpt-5-nano",
            "gpt-5-mini",
            "openai/gpt-5",
            "openai/gpt-5-nano-2025-08-07",
        ] {
            assert_eq!(conductor_thinking(m), Some(Thinking::Minimal), "{m}");
        }
        for m in ["openai/gpt-5.1", "openai/gpt-5-codex", "openai/gpt-4o-mini"] {
            assert_eq!(conductor_thinking(m), None, "{m}");
        }
        assert!(refuses_temperature("openai/gpt-5-nano") && refuses_temperature("o3-mini"));
        assert!(
            !refuses_temperature("openai/gpt-4o-mini")
                && !refuses_temperature("anthropic/claude-haiku-4-5")
        );
        assert!(
            !supports_json_mode("anthropic/claude-haiku-4-5")
                && supports_json_mode("openai/gpt-4o-mini")
        );
    }

    #[tokio::test]
    async fn errors_and_timeouts_fall_back_to_simple_and_cool_down() {
        let p = MockProvider::new();
        p.error("t", LlmError::timed_out("no answer within 10s"));
        let c = Cooldowns::new();
        let d = route(&p, &c, &routing("t"), &SecretMask::default(), "x")
            .await
            .unwrap();
        assert_eq!(d.tier, Tier::Simple);
        assert_eq!(d.note, "the call failed: timed out");
        assert!(d.usage.is_none());
        // paused now: skipped without a request
        let d = route(&p, &c, &routing("t"), &SecretMask::default(), "x")
            .await
            .unwrap();
        assert!(d.note.starts_with("it is paused after errors: timed out"));
        assert_eq!(p.calls_to("t"), 1);
    }

    #[tokio::test]
    async fn conductor_off_and_not_configured() {
        let p = MockProvider::new();
        let d = decide(&p, "off").await;
        assert_eq!(
            (d.tier, d.model.as_str(), d.usage, d.note.as_str()),
            (Tier::Simple, "off", None, "")
        );
        assert!(p.calls().is_empty());
        let err = route(
            &p,
            &Cooldowns::new(),
            &routing(""),
            &SecretMask::default(),
            "x",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Routing isn't configured"));
    }

    #[tokio::test]
    async fn a_refused_request_is_tried_again_without_the_extras() {
        let p = MockProvider::new();
        let refused = LlmError::new(r#"{"error": {"code": 400, "message": "Thinking budget is not supported for this model."}}"#).with_status(400);
        p.error("gemini/gemini-2.5-flash", refused.clone());
        p.text("gemini/gemini-2.5-flash", r#"{"complexity": "complex"}"#);
        let d = decide(&p, "gemini/gemini-2.5-flash").await;
        assert_eq!((d.tier, d.note.as_str()), (Tier::Complex, ""));
        let calls = p.calls();
        assert_eq!(calls[0].options.thinking, Some(Thinking::Minimal));
        assert!(calls[0].options.json_mode);
        assert_eq!(calls[1].options.thinking, None);
        assert!(!calls[1].options.json_mode && calls[1].options.temperature.is_none());
        assert_eq!(calls[1].messages, calls[0].messages);

        // gpt-5-nano: no temperature, no JSON mode extras to drop beyond thinking
        let p = MockProvider::new();
        p.error("openai/gpt-5-nano", refused.clone())
            .error("openai/gpt-5-nano", refused);
        let d = decide(&p, "openai/gpt-5-nano").await;
        assert_eq!(p.calls()[0].options.temperature, None);
        assert_eq!(d.tier, Tier::Simple);
        assert_eq!(
            d.note,
            "the call failed: refused (400): Thinking budget is not supported for this model."
        );
    }

    #[tokio::test]
    async fn a_refusal_without_extras_is_not_retried() {
        // only a 400 (refused request) is worth trying again without the extras
        let p = MockProvider::new();
        p.error("x/plain", LlmError::new("nope").with_status(401));
        let d = decide(&p, "x/plain").await;
        assert_eq!(d.tier, Tier::Simple);
        assert_eq!(p.calls_to("x/plain"), 1);
    }

    #[tokio::test]
    async fn the_conductor_gets_no_key() {
        let p = MockProvider::new();
        p.text("t", r#"{"complexity": "simple"}"#);
        let secrets = crate::config::Secrets::parse("ANTHROPIC_API_KEY=sk-ant-0123456789abcdef\n");
        let mask = SecretMask::new(&secrets, Vec::new());
        route(
            &p,
            &Cooldowns::new(),
            &routing("t"),
            &mask,
            "use sk-ant-0123456789abcdef",
        )
        .await
        .unwrap();
        assert_eq!(
            p.calls()[0].messages[1].content,
            "use ••••(ANTHROPIC_API_KEY)"
        );
    }
}
