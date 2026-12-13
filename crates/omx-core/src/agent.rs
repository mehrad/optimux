//! One model working on a request: call, run its tool calls, repeat (ports
//! `main.run_turn` and the history helpers).

use std::time::{Duration, Instant};

use crate::config::Config;
use crate::llm::{ChatRequest, Completion, Message, Provider, Role, StreamEvent, prepare_messages};
use crate::providers::{CallFailure, Cooldowns, RETRY_DELAY, call_with_retry};
use crate::store::Store;
use crate::tools::{self, Event, ToolEnv, Ui};
use crate::usage;

/// Messages kept between turns.
pub const HISTORY_CAP: usize = 40;
/// Tool output kept in history (the full output is used within the turn).
pub const TOOL_OUTPUT_HISTORY_CHARS: usize = 4000;
const TRUNCATED: &str = "\n...[output truncated in history]";
const EMPTY_NUDGE: &str = "Please provide a direct conversational response.";

/// How a turn ended (without a provider failure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The model answered in text.
    Ok,
    /// It used all its steps.
    LoopLimit,
    /// It repeated the same tool calls: stuck.
    Aborted,
}

/// What a turn runs with. The store and the UI are passed on their own,
/// since both change.
pub struct Ctx<'a> {
    pub provider: &'a dyn Provider,
    pub cooldowns: &'a Cooldowns,
    /// The config that applies to the project.
    pub config: &'a Config,
    pub tools: ToolEnv<'a>,
    pub project_key: &'a str,
    pub task_id: Option<&'a str>,
    /// Wait before the one retry of a transient error.
    pub retry_delay: Duration,
}

impl Ctx<'_> {
    pub fn default_retry_delay() -> Duration {
        RETRY_DELAY
    }
}

/// Model calls and steps of a request, across models.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tally {
    pub calls: u32,
    pub steps: u32,
    /// Sum of the known costs.
    pub cost: f64,
    pub calls_without_cost: u32,
}

/// History between turns: no system messages, no reasoning blocks, and
/// long tool output cut.
pub fn compact_history(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .filter(|m| m.role != Role::System)
        .map(|m| {
            let mut m = m.clone();
            m.thinking.clear();
            m.thinking_model = None;
            m.cache = false;
            if m.role == Role::Tool && m.content.chars().count() > TOOL_OUTPUT_HISTORY_CHARS {
                let cut: String = m.content.chars().take(TOOL_OUTPUT_HISTORY_CHARS).collect();
                m.content = format!("{cut}{TRUNCATED}");
            }
            m
        })
        .collect()
}

/// The last `cap` messages, starting at a user message (a tool result
/// without its call would be refused).
pub fn trim_history(mut history: Vec<Message>, cap: usize) -> Vec<Message> {
    if history.len() > cap {
        history.drain(..history.len() - cap);
    }
    match history.iter().position(|m| m.role == Role::User) {
        Some(i) => history.split_off(i),
        None => Vec::new(),
    }
}

/// [system (cached), history..., user].
pub fn build_messages(system_prompt: &str, history: &[Message], user: &str) -> Vec<Message> {
    let mut out = Vec::with_capacity(history.len() + 2);
    out.push(Message::system(system_prompt).with_cache());
    out.extend(history.iter().cloned());
    out.push(Message::user(user));
    out
}

/// The tool calls of a step without their ids, to notice a repeat.
fn calls_key(c: &Completion) -> String {
    c.tool_calls
        .iter()
        .map(|t| format!("{}\u{1}{}\u{2}", t.name, t.arguments))
        .collect()
}

/// Run `model` on `messages` (appending its answers and tool results) for up
/// to `max_steps` model calls. A provider failure ends the turn with the
/// messages so far kept, so a fallback model can continue from them.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn(
    ctx: &Ctx<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    model: &str,
    role: &str,
    messages: &mut Vec<Message>,
    max_steps: u32,
    tally: &mut Tally,
) -> Result<Outcome, CallFailure> {
    let mut last_calls = String::new();
    let allowed = ctx.config.tools_for(role);
    let specs: Vec<_> = tools::specs()
        .into_iter()
        .filter(|s| allowed.is_none_or(|a| a.contains(&s.name)))
        .filter(|s| s.name != tools::OPEN_SPEC || crate::spec::initialized(&ctx.tools.project.root))
        // a reviewer only gets the shell (and it only reads there)
        .filter(|s| !ctx.tools.read_only || s.name == tools::EXECUTE_BASH)
        .collect();
    for step in 1..=max_steps.max(1) {
        deliver(ui, messages);
        tally.steps += 1;
        ui.event(Event::ModelStep {
            number: tally.steps,
            model: model.into(),
            cost: tally.cost,
            unpriced: tally.calls_without_cost > 0,
        });
        let req = ChatRequest {
            model: model.to_string(),
            messages: ctx
                .tools
                .mask
                .mask_messages(&prepare_messages(messages, model)),
            tools: specs.clone(),
            options: crate::llm::CallOptions {
                thinking: Some(ctx.config.thinking_for(model)),
                ..Default::default()
            },
        };
        let started = Instant::now();
        let result = {
            let mut sink = |e: StreamEvent| match e {
                StreamEvent::Text(t) => ui.event(Event::Text(t)),
                StreamEvent::Reasoning(t) => ui.event(Event::Reasoning(t)),
                StreamEvent::ToolCall { name } => ui.event(Event::ToolStarted(name)),
            };
            call_with_retry(
                ctx.provider,
                ctx.cooldowns,
                &req,
                &mut sink,
                ctx.retry_delay,
            )
            .await
        };
        let ms = started.elapsed().as_millis() as u64;
        let completion = match result {
            Ok(c) => c,
            Err(f) => {
                if let CallFailure::Failed { .. } = &f {
                    // a failed call may still have been billed: count what was sent
                    meter(
                        ctx,
                        store,
                        tally,
                        role,
                        model,
                        usage::estimate(&req.messages, ""),
                        ms,
                        true,
                    );
                }
                return Err(f);
            }
        };
        tally.calls += 1;
        match completion.usage {
            Some(u) => meter(ctx, store, tally, role, model, u, ms, false),
            None => {
                let u = usage::estimate(&req.messages, &completion.text);
                meter(ctx, store, tally, role, model, u, ms, true)
            }
        }

        let mut completion = completion;
        if completion.tool_calls.is_empty() {
            // A tool call printed as text: run it if the tool exists
            if let Some(call) = tools::parse_text_tool_call(&completion.text) {
                if tools::KNOWN_TOOLS.contains(&call.name.as_str()) {
                    completion.tool_calls.push(call);
                    completion.text.clear();
                } else {
                    let name = call.name.clone();
                    messages.push(Message::assistant(completion.text.clone()));
                    messages.push(Message::user(format!(
                        "There is no tool named '{name}'. Do not output JSON. Answer my previous message directly \
                         in plain language, using the CURRENT MEMORY & CONTEXT in your instructions."
                    )));
                    continue;
                }
            }
        }
        if completion.tool_calls.is_empty() {
            if completion.text.trim().is_empty() && step == 1 {
                messages.push(Message::user(EMPTY_NUDGE));
                continue;
            }
            messages.push(Message::from_completion(model, &completion));
            ui.event(Event::Done);
            // a message came while it answered: it isn't done yet
            if step < max_steps && deliver(ui, messages) {
                continue;
            }
            return Ok(Outcome::Ok);
        }

        let key = calls_key(&completion);
        if key == last_calls {
            ui.event(Event::Note(
                "Stopped: the model repeated the same tool call.".into(),
            ));
            return Ok(Outcome::Aborted);
        }
        last_calls = key;
        messages.push(Message::from_completion(model, &completion));
        for call in &completion.tool_calls {
            if !specs.iter().any(|s| s.name == call.name)
                && tools::KNOWN_TOOLS.contains(&call.name.as_str())
            {
                let out = if ctx.tools.read_only {
                    tools::READ_ONLY_NOTE.to_string()
                } else {
                    format!(
                        "Error: the tool '{}' isn't available to you here. Work with the tools you have, or say \
                         what you would need.",
                        call.name
                    )
                };
                ui.event(Event::ToolError(out.clone()));
                messages.push(Message::tool(call.id.clone(), out));
                continue;
            }
            let out = tools::dispatch(&ctx.tools, store, ui, call).await;
            messages.push(Message::tool(call.id.clone(), out));
        }
    }
    Ok(Outcome::LoopLimit)
}

/// Put the user's messages from [`Ui::inbox`] in front of the model. After
/// tool results they join the last result (a user turn between a tool
/// result and the next call isn't accepted everywhere). True when any came.
fn deliver(ui: &mut dyn Ui, messages: &mut Vec<Message>) -> bool {
    let inbox = ui.inbox();
    if inbox.is_empty() {
        return false;
    }
    for text in inbox {
        let note = format!(
            "[A message from the user while you work: \"{}\". Take it into account from now on.]",
            text.trim()
        );
        match messages.last_mut() {
            Some(m) if m.role == crate::llm::Role::Tool => {
                m.content.push_str("\n\n");
                m.content.push_str(&note);
            }
            _ => messages.push(Message::user(note)),
        }
        ui.event(Event::MessageRead(text));
    }
    true
}

/// Record one call's usage (role, model, task) and add its cost to the tally.
#[allow(clippy::too_many_arguments)]
pub fn meter(
    ctx: &Ctx<'_>,
    store: &Store,
    tally: &mut Tally,
    role: &str,
    model: &str,
    u: crate::llm::Usage,
    ms: u64,
    estimated: bool,
) {
    let call = usage::Call {
        session: ctx.tools.session_id,
        project: ctx.project_key,
        task_id: ctx.task_id,
        role,
        model,
        usage: u,
        duration_ms: Some(ms),
        estimated,
    };
    match usage::record(store, ctx.config, &call) {
        Ok(e) => match e.cost {
            Some(c) => tally.cost += c,
            None => tally.calls_without_cost += 1,
        },
        Err(_) => tally.calls_without_cost += 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_drops_system_thinking_and_cuts_tool_output() {
        let mut a = Message::assistant("ok");
        a.thinking = vec![crate::llm::ThinkingBlock::Redacted { data: "x".into() }];
        a.thinking_model = Some("m".into());
        let long = "x".repeat(5000);
        let h = compact_history(&[
            Message::system("s").with_cache(),
            Message::user("u"),
            a,
            Message::tool("1", long),
        ]);
        assert_eq!(h.len(), 3);
        assert!(h[1].thinking.is_empty() && h[1].thinking_model.is_none());
        assert!(h[2].content.ends_with(TRUNCATED));
        assert_eq!(
            h[2].content.len(),
            TOOL_OUTPUT_HISTORY_CHARS + TRUNCATED.len()
        );
    }

    #[test]
    fn trim_starts_at_a_user_message() {
        let mut h = Vec::new();
        for i in 0..30 {
            h.push(Message::user(format!("u{i}")));
            h.push(Message::assistant(format!("a{i}")));
            h.push(Message::tool("1", "t"));
        }
        let t = trim_history(h, HISTORY_CAP);
        assert!(t.len() <= HISTORY_CAP);
        assert_eq!(t[0].role, Role::User);
        assert_eq!(t.last().unwrap().content, "t");
        assert!(trim_history(vec![Message::assistant("a")], 40).is_empty());
    }

    #[test]
    fn build_marks_the_system_prompt_for_caching() {
        let m = build_messages("sys", &[Message::user("old")], "new");
        assert_eq!(m.len(), 3);
        assert!(m[0].cache && m[0].role == Role::System);
        assert_eq!(m[2].content, "new");
    }
}
