//! A request from start to end: pick the tier, run it, escalate or fall
//! back, record the task (ports `main.handle_prompt`, `resolve_tier`,
//! `fallback_for` and `_run_with_fallback`).
//!
//! Rules:
//! - `/simple` and `/complex` pin the tier; `/model <id>` overrides the model.
//! - The Conductor may move a chat up to Complex at any time; it moves it
//!   back down only after the last turn finished normally.
//! - Simple escalates to Complex when it is stuck (step limit, the same
//!   tool call twice); a provider failure falls back in either direction.
//! - Moving to the costlier model asks first (stuck: when
//!   `confirm_auto_escalate` is on; provider failure: always).
//! - An escalation for being stuck keeps the chat on Complex.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusqlite::params;

use crate::agent::{self, Ctx, Outcome, Tally};
use crate::config::Routing;
use crate::llm::Message;
use crate::providers::Cooldowns;
use crate::router::{self, TeamCall, Tier};
use crate::store::{self, Store};
use crate::team::{self, Part, Team};
use crate::tools::{Event, LimitChoice, Ui};
use crate::usage;

/// One chat's state.
#[derive(Debug, Clone, Default)]
pub struct Session {
    pub id: String,
    pub history: Vec<Message>,
    /// None until the first request is routed.
    pub tier: Option<Tier>,
    pub pinned: bool,
    /// `/model <id>`: every request goes to this model, no routing.
    pub model_override: Option<String>,
    /// The last turn finished normally (the Conductor may move the chat down).
    pub last_turn_ok: bool,
}

impl Session {
    pub fn new(id: impl Into<String>) -> Self {
        Session {
            id: id.into(),
            ..Default::default()
        }
    }

    /// `/new`: a fresh chat with the same id prefix rules (caller picks the id).
    pub fn reset(&mut self, id: impl Into<String>) {
        *self = Session::new(id);
    }
}

/// `/simple text` → (Some(Simple), "text"); anything else → (None, unchanged).
pub fn parse_tier_command(message: &str) -> (Option<Tier>, &str) {
    let trimmed = message.trim_start();
    for (cmd, tier) in [("/simple", Tier::Simple), ("/complex", Tier::Complex)] {
        if let Some(rest) = trimmed.strip_prefix(cmd)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return (Some(tier), rest.trim());
        }
    }
    (None, message)
}

/// "ultrathink" as a word anywhere in a message: this request goes to the
/// complex tier without asking the Conductor, thinking as hard as the model
/// allows.
pub fn wants_ultrathink(message: &str) -> bool {
    message
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.eq_ignore_ascii_case("ultrathink"))
}

/// `config` with `model` set to think at the highest level, when the model
/// takes a level and isn't there already.
fn thinking_hard(config: &crate::config::Config, model: &str) -> Option<crate::config::Config> {
    if !router::can_think_harder(model)
        || config.thinking_for(model) == crate::config::Thinking::High
    {
        return None;
    }
    let mut c = config.clone();
    c.models.get_mut(model)?.thinking = crate::config::Thinking::High;
    Some(c)
}

/// A new id (time-based, unique within the process).
pub fn new_id(prefix: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{prefix}{:x}{:04x}",
        nanos,
        N.fetch_add(1, Ordering::Relaxed) & 0xffff
    )
}

/// The model of a tier in a routing ("" = not set).
pub fn model_of(routing: &Routing, tier: Tier) -> &str {
    match tier {
        Tier::Simple => &routing.simple,
        Tier::Complex => &routing.complex,
    }
}

/// Simple escalates to Complex, Complex falls back to Simple. None when there
/// is no other model, it is the same model, or it is in cooldown.
pub fn fallback_for(
    tier: Tier,
    model: &str,
    routing: &Routing,
    cooldowns: &Cooldowns,
) -> Option<(Tier, String)> {
    let other = tier.other();
    let m = model_of(routing, other);
    if m.is_empty() || m == model || !cooldowns.is_available(m) {
        return None;
    }
    Some((other, m.to_string()))
}

/// How the model of `role` works: its tier's agent setup, then `work`.
fn work_section(config: &crate::config::Config, role: &str, work: &str) -> String {
    let setup = config.agent_instructions(role);
    let mut s = String::new();
    if !setup.is_empty() {
        s.push_str(&format!("How you work ({role} agent): {setup}\n"));
    }
    s.push_str(work);
    s
}

// ------------------------------------------------------------------ tasks

/// How a request ended, as stored in `tasks.outcome`.
fn outcome_name(o: Outcome) -> &'static str {
    match o {
        Outcome::Ok => "ok",
        Outcome::LoopLimit => "step_limit",
        Outcome::Aborted => "stuck",
    }
}

fn insert_task(
    store: &Store,
    id: &str,
    session: &str,
    project: &str,
    message: &str,
) -> crate::Result<()> {
    store.conn().execute(
        "INSERT INTO tasks (id, ts, session, project, kind, use_case, request)
         VALUES (?1, ?2, ?3, ?4, 'chat', ?5, ?6)",
        params![
            id,
            store::now(),
            session,
            project,
            crate::quality::use_case(message),
            request_text(message)
        ],
    )?;
    Ok(())
}

/// The longest request text kept on a task (characters).
pub const REQUEST_CHARS: usize = 240;

/// A request as `tasks.request` keeps it: on one line, at most
/// [`REQUEST_CHARS`] characters.
pub fn request_text(message: &str) -> String {
    let one_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= REQUEST_CHARS {
        return one_line;
    }
    let mut s: String = one_line.chars().take(REQUEST_CHARS - 1).collect();
    s.push('…');
    s
}

/// The finished task: where it ran and how it went.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskRow {
    pub tier: String,
    pub model: String,
    pub conductor_model: Option<String>,
    pub conductor_tier: Option<String>,
    pub conductor_error: Option<String>,
    pub escalation_reason: Option<String>,
    pub outcome: String,
    pub adaptive_rule: Option<String>,
}

fn finish_task(
    store: &Store,
    id: &str,
    row: &TaskRow,
    tally: &Tally,
    ms: u64,
) -> crate::Result<()> {
    store.conn().execute(
        "UPDATE tasks SET tier = ?2, model = ?3, conductor_model = ?4, conductor_tier = ?5, conductor_error = ?6,
            escalated = ?7, escalation_reason = ?8, outcome = ?9, steps = ?10, calls = ?11, cost = ?12,
            calls_without_cost = ?13, duration_ms = ?14, adaptive_rule = ?15 WHERE id = ?1",
        params![
            id,
            row.tier,
            row.model,
            row.conductor_model,
            row.conductor_tier,
            row.conductor_error,
            row.escalation_reason.is_some() as i64,
            row.escalation_reason,
            row.outcome,
            tally.steps,
            tally.calls,
            tally.cost,
            tally.calls_without_cost,
            ms as i64,
            row.adaptive_rule,
        ],
    )?;
    Ok(())
}

// ----------------------------------------------------------------- routing

/// The tier for a new request (routing happens between requests, never
/// within one). Meters the Conductor call.
async fn resolve_tier(
    ctx: &Ctx<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    session: &mut Session,
    prompt: &str,
    tally: &mut Tally,
    row: &mut TaskRow,
) -> crate::Result<(Tier, bool, TeamCall)> {
    if wants_ultrathink(prompt) {
        // asked for: no Conductor call. A pinned chat stays pinned.
        if !session.pinned {
            session.tier = Some(Tier::Complex);
        }
        return Ok((Tier::Complex, false, TeamCall::solo()));
    }
    if session.pinned
        && let Some(t) = session.tier
    {
        return Ok((t, false, TeamCall::solo()));
    }
    let routing = &ctx.config.routing;
    let started = Instant::now();
    let mut decision: Option<router::RouteDecision> = None;
    for model in std::iter::once(&routing.conductor).chain(ctx.config.backups("conductor")) {
        if let Some(last) = &decision {
            if !ctx.cooldowns.is_available(model) {
                continue;
            }
            if uses_api(model) && !ui.allow_costlier(&last.model, &last.note, model).await {
                break;
            }
            ui.event(Event::Note(format!(
                "Conductor: {}. Trying {model}.",
                last.note
            )));
        }
        let d = classify_with_progress(ctx, ui, model, prompt, started).await?;
        if let Some(u) = d.usage {
            tally.calls += 1;
            agent::meter(ctx, store, tally, "conductor", &d.model, u, d.ms, false);
        }
        let done = d.note.is_empty();
        decision = Some(d);
        if done {
            break;
        }
    }
    let d = decision.expect("routing always considers the primary");
    let off = routing.conductor_off();
    row.conductor_model = Some(d.model.clone());
    if !d.note.is_empty() {
        row.conductor_error = Some(d.note.clone());
        ui.event(Event::Note(format!(
            "The Conductor ({}) couldn't decide: {}. This request starts on the simple tier.",
            d.model, d.note
        )));
    } else if !off {
        row.conductor_tier = Some(d.tier.as_str().into());
    }
    let chat = d.chat && d.note.is_empty() && !off;
    let team = if d.note.is_empty() && !off && !chat {
        d.team.clone()
    } else {
        TeamCall::solo()
    };
    if off && let Some(t) = session.tier {
        return Ok((t, false, TeamCall::solo())); // Conductor off: only escalation changes the tier
    }
    let mut tier = match (d.tier, session.tier) {
        (Tier::Complex, prev) => {
            if prev == Some(Tier::Simple) {
                ui.event(Event::Note(
                    "Conductor: this request looks complex; moving the chat to the complex tier."
                        .into(),
                ));
            }
            Tier::Complex
        }
        (Tier::Simple, Some(Tier::Complex)) if !session.last_turn_ok => Tier::Complex,
        (Tier::Simple, Some(Tier::Complex)) => {
            ui.event(Event::Note(
                "Conductor: this looks like a new, simpler request; moving the chat back to the simple tier.".into(),
            ));
            Tier::Simple
        }
        (Tier::Simple, _) => Tier::Simple,
    };
    if ctx.config.settings.adaptive_routing
        && !chat
        && !off
        && d.note.is_empty()
        && team.team == Team::Solo
        && tier == d.tier
        && ctx.config.team("simple").is_empty()
        && ctx.config.team("complex").is_empty()
        && ctx.config.groups.is_empty()
        && !ctx.tools.read_only
        && ctx.cooldowns.is_available(model_of(routing, tier.other()))
        && let Ok(advice) =
            crate::quality::recommendations(store, ctx.config, ctx.project_key, store::now())
        && let Some(pick) = advice
            .iter()
            .find(|item| item.tier == tier && item.use_case == crate::quality::use_case(prompt))
    {
        ui.event(Event::Announcement(format!(
            "Routing · {} for {} ({} helpful of {} sampled ratings, compared with {} of {} for {}).",
            pick.candidate, pick.use_case, pick.candidate_positive, pick.candidate_total,
            pick.original_positive, pick.original_total, pick.original,
        )));
        row.adaptive_rule = Some(crate::quality::ADAPTIVE_RULE.into());
        tier = tier.other();
    }
    session.tier = Some(tier);
    Ok((tier, chat, team))
}

fn uses_api(model: &str) -> bool {
    !crate::pricing::is_local(model)
}

async fn classify_with_progress(
    ctx: &Ctx<'_>,
    ui: &mut dyn Ui,
    model: &str,
    prompt: &str,
    started: Instant,
) -> crate::Result<router::RouteDecision> {
    let route = router::route_model(ctx.provider, ctx.cooldowns, model, ctx.tools.mask, prompt);
    if model.is_empty()
        || model == crate::config::CONDUCTOR_OFF
        || !ctx.cooldowns.is_available(model)
    {
        return route.await;
    }
    tokio::pin!(route);
    let mut ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(150),
        Duration::from_millis(120),
    );
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            result = &mut route => {
                ui.event(Event::RoutingFinished);
                return result;
            }
            _ = ticks.tick() => ui.event(Event::RoutingProgress {
                model: model.to_string(),
                elapsed_ms: started.elapsed().as_millis() as u64,
            }),
        }
    }
}

/// Where a request runs: a tier of the routing, or an override.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Seat {
    Tier(Tier),
    Override,
}

impl Seat {
    fn role(&self) -> &'static str {
        match self {
            Seat::Tier(t) => t.as_str(),
            Seat::Override => "override",
        }
    }
}

/// A request with its task made and its tier picked, ready to run in the
/// chat or in a background agent (see [`begin`] and [`finish`]).
#[derive(Debug)]
pub struct Begun {
    task_id: String,
    seat: Seat,
    model: String,
    message: String,
    started: Instant,
    tally: Tally,
    row: TaskRow,
    /// The Conductor called it conversation: answer in the chat.
    pub chat: bool,
    /// More for the model's instructions: which agent it is, and what the
    /// other agents are doing ("" = nothing).
    pub work: String,
    /// It runs as a background agent (stored as `tasks.kind = 'agent'`).
    pub agent: bool,
    /// A named agent of a pair (`[agents.<name>]`): its name, and the label
    /// shown and stored as the tier ("complex·claude").
    named: Option<(String, String, Tier)>,
    /// A reviewer of a pair: it may only read (see `ToolEnv::read_only`).
    pub review: bool,
    /// The Conductor thinks a team would do it better (see [`team`]).
    pub team: Team,
    /// The chain the Conductor named, for [`Team::Chain`].
    pub chain: Option<String>,
    /// The Conductor says the request only reads: it runs solo.
    pub read_only_request: bool,
    /// A stage of a chain that may only read (search, plan, review).
    pub read_only: bool,
}

impl Begun {
    /// Run a different message on `tier` (a part of a split takes over the
    /// routed request, with the Conductor's and planner's costs). Keeps
    /// the current model when the tier has none.
    pub fn reassign(&mut self, message: &str, tier: Tier, routing: &Routing) {
        self.message = message.to_string();
        let model = model_of(routing, tier);
        if !model.is_empty() {
            self.seat = Seat::Tier(tier);
            self.model = model.to_string();
        }
        self.chat = false;
        self.team = Team::Solo;
    }
    pub fn task_id(&self) -> &str {
        &self.task_id
    }
    /// Count its time from now (a chain's stage waited for the one before).
    pub fn restart_clock(&mut self) {
        self.started = Instant::now();
    }
    /// "simple", "complex", "override", or a named agent's label
    /// ("complex·claude").
    pub fn role(&self) -> &str {
        match &self.named {
            Some((_, label, _)) => label,
            None => self.seat.role(),
        }
    }
    /// The named agent it runs as, if any.
    pub fn agent_name(&self) -> Option<&str> {
        self.named.as_ref().map(|(n, _, _)| n.as_str())
    }

    /// Run this request as the named agent `name` on `model` instead of
    /// where the Conductor put it (no escalation or fallback then).
    pub fn assign(&mut self, name: &str, model: &str, tier: Tier) {
        self.seat = Seat::Override;
        self.model = model.to_string();
        self.chat = false;
        self.named = Some((name.to_string(), format!("{}·{name}", tier.as_str()), tier));
    }

    pub fn tier(&self) -> Option<Tier> {
        match self.seat {
            Seat::Tier(tier) => Some(tier),
            Seat::Override => None,
        }
    }
    pub fn model(&self) -> &str {
        &self.model
    }
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Start `message` as the named agent `name` on `model`: its own task, no
/// Conductor call (`/pair`).
pub fn begin_named(
    ctx: &Ctx<'_>,
    store: &mut Store,
    session: &Session,
    message: &str,
    name: &str,
    model: &str,
) -> crate::Result<Begun> {
    begin_named_on(ctx, store, session, message, name, model, Tier::Complex)
}

pub fn begin_named_on(
    ctx: &Ctx<'_>,
    store: &mut Store,
    session: &Session,
    message: &str,
    name: &str,
    model: &str,
    tier: Tier,
) -> crate::Result<Begun> {
    let task_id = new_id("t");
    insert_task(store, &task_id, &session.id, ctx.project_key, message)?;
    let mut b = Begun {
        task_id,
        seat: Seat::Override,
        model: String::new(),
        message: message.to_string(),
        started: Instant::now(),
        tally: Tally::default(),
        row: TaskRow::default(),
        chat: false,
        work: String::new(),
        agent: false,
        named: None,
        review: false,
        team: Team::Solo,
        chain: None,
        read_only_request: false,
        read_only: false,
    };
    b.assign(name, model, tier);
    Ok(b)
}

/// Start `message` on `tier` without asking the Conductor: a part of a
/// split, or the reviewer of a pair. It escalates and falls back like any
/// request on that tier.
pub fn begin_tier(
    ctx: &Ctx<'_>,
    store: &mut Store,
    session: &Session,
    message: &str,
    tier: Tier,
) -> crate::Result<Begun> {
    let model = model_of(&ctx.config.routing, tier);
    if model.is_empty() {
        return Err(crate::Error::Invalid(format!(
            "routing.{} isn't set: add it to ~/.omx/config.toml or run `omx init`.",
            tier.as_str()
        )));
    }
    let task_id = new_id("t");
    insert_task(store, &task_id, &session.id, ctx.project_key, message)?;
    Ok(Begun {
        task_id,
        seat: Seat::Tier(tier),
        model: model.to_string(),
        message: message.to_string(),
        started: Instant::now(),
        tally: Tally::default(),
        row: TaskRow::default(),
        chat: false,
        work: String::new(),
        agent: false,
        named: None,
        review: false,
        team: Team::Solo,
        chain: None,
        read_only_request: false,
        read_only: false,
    })
}

/// The model that plans a split: Complex, else Simple when Complex isn't
/// set or is paused after errors.
pub fn planner_model<'a>(routing: &'a Routing, cooldowns: &Cooldowns) -> &'a str {
    let complex = model_of(routing, Tier::Complex);
    if !complex.is_empty() && cooldowns.is_available(complex) {
        complex
    } else {
        model_of(routing, Tier::Simple)
    }
}

/// Ask the planner to split `request` into parts (one call, metered on
/// `b`'s task). `context` is what it sees of the chat ([`team::context`]).
/// Err says why there is no usable plan; `b` can still run alone then.
pub async fn plan_split(
    ctx: &Ctx<'_>,
    store: &mut Store,
    b: &mut Begun,
    request: &str,
    context: &str,
) -> std::result::Result<Vec<Part>, String> {
    let model = planner_model(&ctx.config.routing, ctx.cooldowns).to_string();
    if model.is_empty() {
        return Err("no model is set up to plan it".into());
    }
    let req = crate::llm::ChatRequest {
        model: model.clone(),
        messages: ctx
            .tools
            .mask
            .mask_messages(&team::planner_messages(request, context)),
        tools: Vec::new(),
        options: crate::llm::CallOptions {
            json_mode: router::supports_json_mode(&model),
            timeout: Some(PLANNER_TIMEOUT),
            ..Default::default()
        },
    };
    let ctx = Ctx {
        provider: ctx.provider,
        cooldowns: ctx.cooldowns,
        config: ctx.config,
        tools: crate::tools::ToolEnv { ..ctx.tools },
        project_key: ctx.project_key,
        task_id: Some(&b.task_id),
        retry_delay: ctx.retry_delay,
    };
    let started = Instant::now();
    let result = ctx.provider.complete(&req).await;
    let ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(c) => {
            let u = c
                .usage
                .unwrap_or_else(|| crate::usage::estimate(&req.messages, &c.text));
            b.tally.calls += 1;
            agent::meter(
                &ctx,
                store,
                &mut b.tally,
                "planner",
                &model,
                u,
                ms,
                c.usage.is_none(),
            );
            team::parse_plan(&c.text)
        }
        Err(e) => {
            ctx.cooldowns.record_failure(&model, &e);
            Err(format!("the call to {model} failed: {}", e.message))
        }
    }
}

/// How long the planner may take.
pub const PLANNER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// Start one message of the chat: make its task and pick where it runs
/// (asking the Conductor). None for a bare `/simple` or `/complex`.
pub async fn begin(
    ctx: &Ctx<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    session: &mut Session,
    message: &str,
) -> crate::Result<Option<Begun>> {
    let (pin, message) = parse_tier_command(message);
    if let Some(t) = pin {
        session.tier = Some(t);
        session.pinned = true;
        if message.is_empty() {
            ui.event(Event::Note(format!(
                "Using the {} tier for this chat.",
                t.as_str()
            )));
            return Ok(None);
        }
    }
    let task_id = new_id("t");
    insert_task(store, &task_id, &session.id, ctx.project_key, message)?;
    let mut b = Begun {
        task_id,
        seat: Seat::Override,
        model: String::new(),
        message: message.to_string(),
        started: Instant::now(),
        tally: Tally::default(),
        row: TaskRow::default(),
        chat: false,
        work: String::new(),
        agent: false,
        named: None,
        review: false,
        team: Team::Solo,
        chain: None,
        read_only_request: false,
        read_only: false,
    };
    let ctx = Ctx {
        provider: ctx.provider,
        cooldowns: ctx.cooldowns,
        config: ctx.config,
        tools: crate::tools::ToolEnv { ..ctx.tools },
        project_key: ctx.project_key,
        task_id: Some(&b.task_id),
        retry_delay: ctx.retry_delay,
    };
    let picked = match &session.model_override {
        Some(m) => Ok((Seat::Override, m.clone(), false, TeamCall::solo())),
        None => {
            match resolve_tier(&ctx, store, ui, session, message, &mut b.tally, &mut b.row).await {
                Ok((tier, chat, team)) => {
                    let model = model_of(&ctx.config.routing, tier).to_string();
                    if model.is_empty() {
                        Err(crate::Error::Invalid(format!(
                            "routing.{} isn't set: add it to ~/.omx/config.toml or run `omx init`.",
                            tier.as_str()
                        )))
                    } else {
                        Ok((Seat::Tier(tier), model, chat, team))
                    }
                }
                Err(e) => Err(e),
            }
        }
    };
    match picked {
        Ok((seat, model, chat, team)) => {
            b.seat = seat;
            b.model = model;
            b.chat = chat;
            b.team = team.team;
            b.chain = team.chain;
            b.read_only_request = team.read_only;
            Ok(Some(b))
        }
        Err(e) => {
            b.row.outcome = "error".into();
            ui.event(Event::Note(format!("Error: {e}")));
            finish_task(
                store,
                &b.task_id,
                &b.row,
                &b.tally,
                b.started.elapsed().as_millis() as u64,
            )?;
            Err(e)
        }
    }
}

/// Run a request [`begin`] started, and record how it went. Returns its
/// task id.
pub async fn finish(
    ctx: &Ctx<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    session: &mut Session,
    mut b: Begun,
) -> crate::Result<String> {
    let task_id = b.task_id.clone();
    let ctx = Ctx {
        provider: ctx.provider,
        cooldowns: ctx.cooldowns,
        config: ctx.config,
        tools: crate::tools::ToolEnv {
            read_only: ctx.tools.read_only || b.review || b.read_only,
            ..ctx.tools
        },
        project_key: ctx.project_key,
        task_id: Some(&task_id),
        retry_delay: ctx.retry_delay,
    };
    let result = run_request(&ctx, store, ui, session, &mut b).await;
    if let Err(e) = &result {
        b.row.outcome = "error".into();
        ui.event(Event::Note(format!("Error: {e}")));
    }
    finish_task(
        store,
        &task_id,
        &b.row,
        &b.tally,
        b.started.elapsed().as_millis() as u64,
    )?;
    store.conn().execute(
        "UPDATE tasks SET kind = ?2, agent_role = ?3 WHERE id = ?1",
        params![
            task_id,
            if b.agent { "agent" } else { "chat" },
            if b.review {
                "reviewer"
            } else if b.agent {
                "executor"
            } else {
                "chat"
            }
        ],
    )?;
    result.map(|_| task_id)
}

/// A background agent was stopped before it finished.
pub fn mark_stopped(store: &Store, task_id: &str) -> crate::Result<()> {
    store.conn().execute(
        "UPDATE tasks SET kind = 'agent', outcome = 'stopped' WHERE id = ?1 AND outcome IS NULL",
        params![task_id],
    )?;
    Ok(())
}

/// Handle one message of the chat, start to end. `ctx.task_id` is ignored:
/// a task is made here. Returns the task id (None for a bare `/simple` or
/// `/complex`).
pub async fn handle(
    ctx: &Ctx<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    session: &mut Session,
    message: &str,
) -> crate::Result<Option<String>> {
    match begin(ctx, store, ui, session, message).await? {
        Some(b) => finish(ctx, store, ui, session, b).await.map(Some),
        None => Ok(None),
    }
}

async fn run_request(
    ctx: &Ctx<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    session: &mut Session,
    b: &mut Begun,
) -> crate::Result<()> {
    let routing = &ctx.config.routing;
    let message = b.message.as_str();
    let named = b.named.as_ref();
    let profile_config = named.map(|(name, _, tier)| {
        let mut config = ctx.config.clone();
        config.inherit_agent_profile(name, tier.as_str());
        config
    });
    let ctx = match &profile_config {
        Some(config) => &Ctx {
            config,
            tools: crate::tools::ToolEnv { ..ctx.tools },
            ..*ctx
        },
        None => ctx,
    };
    let tally = &mut b.tally;
    let row = &mut b.row;
    let (mut seat, mut model) = (b.seat, b.model.clone());
    // Don't spend a request on a model known to be down (this switch isn't sticky)
    if let Seat::Tier(tier) = seat
        && ctx.config.backups(tier.as_str()).is_empty()
        && let Some(info) = ctx.cooldowns.cooldown(&model)
    {
        match fallback_for(tier, &model, routing, ctx.cooldowns) {
            Some((alt_tier, alt)) => {
                if (alt_tier == Tier::Complex || (!uses_api(&model) && uses_api(&alt)))
                    && !ui.allow_costlier(&model, &info.summary, &alt).await
                {
                    row.tier = tier.as_str().into();
                    row.model = model.clone();
                    row.outcome = "provider_error".into();
                    ui.event(Event::Note(format!(
                        "Stopped: {model} isn't answering ({}).",
                        info.summary
                    )));
                    return Ok(());
                }
                ui.event(Event::Note(format!(
                    "Skipping {model} ({}); using {alt}.",
                    info.summary
                )));
                seat = Seat::Tier(alt_tier);
                model = alt;
            }
            None => {
                ui.event(Event::Note(format!(
                    "{model} is paused after errors: {}.",
                    info.summary
                )));
            }
        }
    }
    let ultra = wants_ultrathink(message);
    let hard = if ultra {
        thinking_hard(ctx.config, &model)
    } else {
        None
    };
    let hard_ctx;
    let ctx = match &hard {
        Some(config) => {
            hard_ctx = Ctx {
                provider: ctx.provider,
                cooldowns: ctx.cooldowns,
                config,
                tools: crate::tools::ToolEnv { ..ctx.tools },
                project_key: ctx.project_key,
                task_id: ctx.task_id,
                retry_delay: ctx.retry_delay,
            };
            &hard_ctx
        }
        None => ctx,
    };
    if ultra {
        ui.event(Event::Note(format!(
            "ultrathink: {model} ({}), {}",
            seat.role(),
            if hard.is_some() || ctx.config.thinking_for(&model) == crate::config::Thinking::High {
                "thinking at the highest level"
            } else {
                "with its usual thinking (omx can't raise it for this model)"
            }
        )));
    } else {
        let label = named.map_or(seat.role(), |n| n.1.as_str());
        ui.event(Event::Note(format!("Routed to: {model} ({label})")));
    }
    // a named agent's profile (tools, steps, instructions) goes by its name
    let label = named.map_or(seat.role(), |n| n.1.as_str()).to_string();
    let role = named.map_or(seat.role(), |n| n.0.as_str()).to_string();
    row.tier = label.clone();
    row.model = model.clone();

    let memory = crate::memory::context(store, Some((ctx.project_key, &ctx.tools.project.name)))?;
    let system = crate::prompt::executor_prompt(
        &ctx.tools.mask.mask_str(&memory),
        &ctx.tools.project.root.to_string_lossy(),
        &format!(
            "Conductor: {}. Simple: {}. Complex: {}. This reply: {model} ({label}).",
            ctx.config.routing.conductor, ctx.config.routing.simple, ctx.config.routing.complex,
        ),
        // conversation gets no agent setup: it isn't a task
        &work_section(ctx.config, if b.chat { "chat" } else { &role }, &b.work),
    );
    let mut messages = agent::build_messages(&system, &session.history, message);
    session.last_turn_ok = false;

    let steps_for = |seat: &Seat| {
        ctx.config.max_steps(match seat {
            Seat::Tier(t) => t.as_str(),
            Seat::Override => named.map_or("complex", |n| n.0.as_str()),
        })
    };
    'request: {
        let role = role.as_str();
        let mut steps = steps_for(&seat);
        let mut first_step = tally.steps + 1;
        let mut result =
            agent::run_turn(ctx, store, ui, &model, role, &mut messages, steps, tally).await;
        if let Seat::Tier(tier) = seat {
            for backup in ctx.config.backups(tier.as_str()) {
                // Each provider must fail before completing even one model step.
                // A completed step may have executed a tool.
                let Err(failure) = &result else { break };
                if tally.steps != first_step || failure.streamed() {
                    break;
                }
                if !ctx.cooldowns.is_available(backup) {
                    continue;
                }
                let reason = failure.info().summary.clone();
                if uses_api(backup) && !ui.allow_costlier(&model, &reason, backup).await {
                    row.outcome = "provider_error".into();
                    return Ok(());
                }
                ui.event(Event::Note(format!("Fell back to {backup}: {reason}")));
                model.clone_from(backup);
                row.model.clone_from(backup);
                first_step = tally.steps + 1;
                result = agent::run_turn(ctx, store, ui, &model, role, &mut messages, steps, tally)
                    .await;
            }
        }
        // Out of steps: ask what to do, and run on here when more are asked for
        let mut chose_escalate = false;
        while matches!(result, Ok(Outcome::LoopLimit)) && ctx.config.settings.confirm_auto_escalate
        {
            let alt = match &seat {
                Seat::Tier(Tier::Simple) => {
                    fallback_for(Tier::Simple, &model, routing, ctx.cooldowns)
                }
                _ => None,
            };
            let alt_model = alt.map(|a| a.1).unwrap_or_default();
            let limit = crate::tools::StepLimit {
                model: model.clone(),
                allocation: steps.max(1),
                total_steps: tally.steps,
                cost: tally.cost,
                unpriced: tally.calls_without_cost > 0,
                alternative: (!alt_model.is_empty()).then(|| alt_model.clone()),
            };
            match ui.step_limit(limit).await {
                LimitChoice::More(n) => {
                    steps = n.max(1);
                    ui.event(Event::Note(format!(
                        "{model} can make up to {steps} more model calls."
                    )));
                    result =
                        agent::run_turn(ctx, store, ui, &model, role, &mut messages, steps, tally)
                            .await;
                }
                LimitChoice::Escalate if !alt_model.is_empty() => {
                    chose_escalate = true;
                    break;
                }
                _ => {
                    row.outcome = outcome_name(Outcome::LoopLimit).into();
                    ui.event(Event::Note(format!(
                        "Stopped at the step limit. Send a message to go on with {model}."
                    )));
                    session.history = agent::trim_history(
                        agent::compact_history(&messages[1..]),
                        agent::HISTORY_CAP,
                    );
                    return Ok(());
                }
            }
        }

        let (reason, provider_problem) = match &result {
            Ok(Outcome::Ok) => (None, false),
            Ok(Outcome::LoopLimit) => (Some(format!("step limit ({steps}) reached")), false),
            Ok(Outcome::Aborted) => (Some("model repeated the same tool call".to_string()), false),
            Err(f) => (Some(format!("{} {}", f.model(), f.info().summary)), true),
        };
        row.outcome = match &result {
            Ok(o) => outcome_name(*o).into(),
            Err(_) => "provider_error".into(),
        };
        session.last_turn_ok = matches!(result, Ok(Outcome::Ok));
        let Some(reason) = reason else { break 'request };

        let tier = match &seat {
            Seat::Tier(t) => Some(*t),
            Seat::Override => None,
        };
        let unsafe_restart = provider_problem
            && tier.is_some_and(|tier| !ctx.config.backups(tier.as_str()).is_empty())
            && (tally.steps != first_step
                || result.as_ref().is_err_and(|failure| failure.streamed()));
        let fallback = match tier {
            Some(t) if !unsafe_restart && (t == Tier::Simple || provider_problem) => {
                fallback_for(t, &model, routing, ctx.cooldowns)
            }
            _ => None,
        };
        let Some((fb_tier, fb_model)) = fallback else {
            if provider_problem {
                let hint = match &seat {
                    Seat::Override => {
                        "Pick another model with /model, or /model auto to route again.".to_string()
                    }
                    Seat::Tier(t) => {
                        let other = model_of(routing, t.other());
                        if !other.is_empty() && other != model {
                            format!("Fallback {other} is unavailable too.")
                        } else {
                            "No fallback model is configured.".to_string()
                        }
                    }
                };
                let hint = if unsafe_restart {
                    "The model already started work. Review the task before trying another model."
                } else {
                    &hint
                };
                ui.event(Event::Note(format!("{reason}. {hint}")));
            } else if reason.starts_with("step limit") {
                ui.event(Event::Note(format!(
                    "{model} reached its limit of {steps} model calls for this request."
                )));
            }
            break 'request;
        };
        if !chose_escalate {
            let ask = (fb_tier == Tier::Complex
                && (provider_problem || ctx.config.settings.confirm_auto_escalate))
                || (!uses_api(&model) && uses_api(&fb_model));
            if ask && !ui.allow_costlier(&model, &reason, &fb_model).await {
                ui.event(Event::Note(format!(
                    "Not moved to {fb_model}. Send a new message to go on with {model}, or /complex to switch."
                )));
                break 'request;
            }
        }
        if fb_tier == Tier::Complex {
            ui.event(Event::Note(format!("Escalated to {fb_model}: {reason}")));
        } else {
            ui.event(Event::Note(format!("Fell back to {fb_model}: {reason}")));
        }
        if fb_tier == Tier::Complex && !provider_problem {
            session.tier = Some(Tier::Complex); // the task proved hard: stay on Complex for this chat
            row.escalation_reason = Some(reason.clone());
            // the stuck model's calls wouldn't have happened on the reference: pure overhead
            if let Some(id) = ctx.task_id {
                usage::zero_reference(store, id, seat.role())?;
            }
        }
        seat = Seat::Tier(fb_tier);
        model = fb_model;
        row.tier = seat.role().into();
        row.model = model.clone();
        // A fallback runs once: its own failure ends the request
        let role = seat.role();
        let steps = steps_for(&seat);
        let result =
            agent::run_turn(ctx, store, ui, &model, role, &mut messages, steps, tally).await;
        row.outcome = match &result {
            Ok(o) => outcome_name(*o).into(),
            Err(_) => "provider_error".into(),
        };
        session.last_turn_ok = matches!(result, Ok(Outcome::Ok));
        match result {
            Ok(Outcome::LoopLimit) => ui.event(Event::Note(format!(
                "{model} reached its limit of {steps} model calls for this request."
            ))),
            Err(f) => ui.event(Event::Note(format!(
                "{reason}. Fallback {model} also failed: {}",
                f.info().summary
            ))),
            _ => {}
        }
    }
    session.history =
        agent::trim_history(agent::compact_history(&messages[1..]), agent::HISTORY_CAP);
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn request_text_is_one_short_line() {
        assert_eq!(request_text("  fix\n\n the   router "), "fix the router");
        let long = "word ".repeat(200);
        let t = request_text(&long);
        assert_eq!(t.chars().count(), REQUEST_CHARS);
        assert!(t.ends_with('…'));
    }

    use super::*;

    #[test]
    fn tier_commands() {
        assert_eq!(
            parse_tier_command("/complex fix the build"),
            (Some(Tier::Complex), "fix the build")
        );
        assert_eq!(parse_tier_command("/simple"), (Some(Tier::Simple), ""));
        assert_eq!(parse_tier_command("/simpler x"), (None, "/simpler x"));
        assert_eq!(parse_tier_command("hello"), (None, "hello"));
    }

    #[test]
    fn fallbacks() {
        let r = Routing {
            conductor: "off".into(),
            simple: "a/s".into(),
            complex: "a/c".into(),
        };
        let cd = Cooldowns::new();
        assert_eq!(
            fallback_for(Tier::Simple, "a/s", &r, &cd),
            Some((Tier::Complex, "a/c".into()))
        );
        assert_eq!(
            fallback_for(Tier::Complex, "a/c", &r, &cd),
            Some((Tier::Simple, "a/s".into()))
        );
        let same = Routing {
            complex: "a/s".into(),
            ..r.clone()
        };
        assert_eq!(fallback_for(Tier::Simple, "a/s", &same, &cd), None);
        cd.mark_unavailable(
            "a/c",
            60.0,
            crate::providers::ProviderError {
                kind: crate::providers::ErrorKind::Quota,
                summary: "x".into(),
                retry_after: None,
                status: None,
            },
        );
        assert_eq!(fallback_for(Tier::Simple, "a/s", &r, &cd), None);
    }

    #[test]
    fn ids_are_unique() {
        assert_ne!(new_id("t"), new_id("t"));
    }
}
