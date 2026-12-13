//! `omx`: the chat in the current project. A plain streaming line UI for
//! now (ratatui comes later).
//!
//! In-chat commands: see [`COMMANDS`]. At a terminal the input is
//! [`crate::editor`]: a / menu and a status bar with the mode and router.

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use omx_core::agent::Ctx;
use omx_core::background::AgentEnv;
use omx_core::llm::{Message, Provider};
use omx_core::providers::{Cooldowns, RETRY_DELAY};
use omx_core::router::Tier;
use omx_core::security::SecretMask;
use omx_core::team::{self, Team};
use omx_core::tiers::{self, Session};
use omx_core::tools::{Answer, Ask, Event, LimitChoice, StepLimit, ToolEnv, Ui, bash};
use omx_core::{memory, quality, usage};

use crate::agents::Hub;
use crate::app::App;
use crate::editor::{self, Command, Live, Prompt, Status, Tint};
use crate::hint::{HintEnv, Hints};

/// The / commands, for the menu and /help.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "/help",
        args: "",
        what: "show the commands",
    },
    Command {
        name: "/router",
        args: "",
        what: "show the Conductor, Simple and Complex models",
    },
    Command {
        name: "/router conductor",
        args: "[model|off]",
        what: "change the Conductor: a menu, or the model given",
    },
    Command {
        name: "/router simple",
        args: "[model]",
        what: "change the Simple model",
    },
    Command {
        name: "/router complex",
        args: "[model]",
        what: "change the Complex model",
    },
    Command {
        name: "/init models",
        args: "",
        what: "choose API-key providers or local Ollama models",
    },
    Command {
        name: "/router setup",
        args: "",
        what: "configure model groups for all three roles",
    },
    Command {
        name: "/route",
        args: "[role]",
        what: "show or edit routing (alias for /router)",
    },
    Command {
        name: "/conductor",
        args: "[model|off]",
        what: "the same as /router conductor",
    },
    Command {
        name: "/simple",
        args: "[message]",
        what: "pin this chat to the Simple model",
    },
    Command {
        name: "/complex",
        args: "[message]",
        what: "pin this chat to the Complex model",
    },
    Command {
        name: "/model",
        args: "<model>",
        what: "send every message to one model",
    },
    Command {
        name: "/model auto",
        args: "",
        what: "route each message again",
    },
    Command {
        name: "/mode",
        args: "[supervised|checkpointed|auto]",
        what: "how much runs without asking (saved)",
    },
    Command {
        name: "/mode reads",
        args: "on|off",
        what: "read-only commands (ls, cat, grep…) go ahead without asking",
    },
    Command {
        name: "/mode teams",
        args: "on|off",
        what: "the Conductor may split a task across agents or start a pair",
    },
    Command {
        name: "/agents",
        args: "",
        what: "the background agents of this chat",
    },
    Command {
        name: "/agent",
        args: "<n> [output]",
        what: "show the agent log or open its latest command output",
    },
    Command {
        name: "/stop",
        args: "<n|all>",
        what: "stop a background agent",
    },
    Command {
        name: "/pair",
        args: "[agent agent…] <task>",
        what: "run a task on two named agents at once: one changes, one reviews",
    },
    Command {
        name: "/split",
        args: "[task]",
        what: "split a task (or the latest plan in the chat) across agents at once",
    },
    Command {
        name: "/compare",
        args: "<n> <n>",
        what: "the reports of two agents, one after the other",
    },
    Command {
        name: "/cost",
        args: "",
        what: "what this chat and this project cost",
    },
    Command {
        name: "/usage",
        args: "[project]",
        what: "calls, tokens, cost and savings across all projects",
    },
    Command {
        name: "/spec",
        args: "new|plan|apply|verify|archive [change]",
        what: "run an OpenSpec workflow",
    },
    Command {
        name: "/rate",
        args: "[#agent] up|down|skip|clear",
        what: "record optional local feedback about an answer",
    },
    Command {
        name: "/report",
        args: "[project|bench|quality|browse] [N]",
        what: "spending, the N most expensive requests, routing and benchmarks (30 days)",
    },
    Command {
        name: "/bench",
        args: "[model…]",
        what: "measure the Conductor on the bundled prompts (costs a few cents)",
    },
    Command {
        name: "/memory",
        args: "",
        what: "show the memory sent to the model",
    },
    Command {
        name: "/new",
        args: "",
        what: "start a new chat",
    },
    Command {
        name: "/exit",
        args: "",
        what: "leave omx (Ctrl-D works too)",
    },
];

/// `/pair [names…] <task>`: the named agents (leading words that are
/// named agents, else `settings.pair`) and the task.
fn parse_pair(
    arg: &str,
    config: &omx_core::config::Config,
) -> std::result::Result<(Vec<(String, String)>, String), String> {
    let named = config.named_agents();
    let mut names = Vec::new();
    let mut rest = arg.trim();
    while let Some((word, tail)) = rest
        .split_once(char::is_whitespace)
        .or(Some((rest, "")))
        .filter(|(w, _)| named.contains(w))
    {
        names.push(word.to_string());
        rest = tail.trim_start();
    }
    if names.is_empty() {
        names = config.team("complex").to_vec();
    }
    if names.is_empty() {
        return Err(if named.is_empty() {
            "No named agents yet. Open /router complex, add two models and choose Work together."
                .to_string()
        } else {
            format!(
                "Name the agents: /pair {} <task> (named agents: {}), or choose a default team in /router complex.",
                named.iter().take(2).copied().collect::<Vec<_>>().join(" "),
                named.join(", ")
            )
        });
    }
    let profiles = config.pair_profiles(&names).map_err(|e| e.to_string())?;
    if rest.is_empty() {
        return Err("Say what the pair should do: /pair [agents…] <task>.".into());
    }
    Ok((profiles, rest.to_string()))
}

/// What each agent of a pair is told about the others.
fn pair_note(me: usize, agents: &[(u32, String)]) -> String {
    let others: Vec<String> = agents
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != me)
        .map(|(_, (id, name))| format!("#{id} ({name})"))
        .collect();
    let others = others.join(", ");
    if me == 0 {
        format!(
            "You work as a pair on this task: {others} takes on the same task at the same time, only reading and \
             reviewing. You are the one who makes the changes.\n"
        )
    } else {
        let (id, name) = &agents[0];
        format!(
            "You work as a pair on this task: #{id} ({name}) makes the changes at the same time. You are a \
             reviewer and can only read (commands that read; no file changes). Look at the code the task touches \
             and report how you would do it, what is easy to miss, and the risks. Don't wait for the other agent.\n"
        )
    }
}

fn help() -> String {
    let mut s = String::new();
    for c in COMMANDS {
        let name = if c.args.is_empty() {
            c.name.to_string()
        } else {
            format!("{} {}", c.name, c.args)
        };
        s.push_str(&format!("{name:<30}{}\n", c.what));
    }
    s.push_str(&format!(
        "{:<30}{}",
        "ultrathink (in a message)", "send that message to the Complex model, thinking hard"
    ));
    s
}

/// Styles, off when stdout isn't a terminal or NO_COLOR is set.
struct Style {
    on: bool,
}

impl Style {
    fn new() -> Self {
        Style {
            on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }
    fn paint(&self, code: &str, s: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    fn warn(&self, s: &str) -> String {
        self.paint("33", s)
    }
    fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    /// A team starting: bold magenta, so it can't be missed.
    fn team(&self, s: &str) -> String {
        self.paint("1;35", s)
    }
    /// An agent's row in a team announcement, in its tier's color.
    fn tier(&self, role: &str, s: &str) -> String {
        if role == "simple" {
            self.paint("36", s)
        } else {
            self.paint("33", s)
        }
    }
}

/// How the agents of one request work together.
enum Kind {
    Solo,
    /// The first changes, the others review read-only.
    Pair,
    /// One agent per part.
    Split(Vec<omx_core::team::Part>),
}

/// The headline of a team announcement: who started it, and why.
fn team_headline(kind: &Kind, why: Why, n: usize) -> String {
    match kind {
        Kind::Split(_) if why == Why::Conductor => format!(
            "◆ Team: the Conductor split this task into {n} independent parts, so {n} agents work on it at once."
        ),
        Kind::Split(_) => {
            format!("◆ Team: split into {n} parts, so {n} agents work on it at once.")
        }
        Kind::Pair => match why {
            Why::Conductor => {
                "◆ Team: the Conductor sees a risky change, so a pair takes it: one changes, one reviews."
                    .to_string()
            }
            Why::Setting => {
                "◆ Team: your configured models take this task. One writes and the others review."
                    .to_string()
            }
            Why::Asked => {
                "◆ Team: a pair takes this task: one changes, the others review.".to_string()
            }
        },
        Kind::Solo => String::new(),
    }
}

/// The last line of a team announcement: how to follow and stop them.
fn team_footer(ids: &[u32], why: Why) -> String {
    let list: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    let mut s = format!(
        "   They work at the same time and report here. /agents lists them, /compare {} shows their reports \
         together, /stop all stops them.",
        list.join(" ")
    );
    if why == Why::Conductor {
        s.push_str(" /mode teams off: one agent per task.");
    }
    s
}

/// Who asked for a team.
#[derive(Clone, Copy, PartialEq)]
enum Why {
    /// The Conductor, on its own (settings.auto_team).
    Conductor,
    /// The user: /split or /pair.
    Asked,
    /// settings.pair.
    Setting,
}

/// Reads answers from stdin; prints events to stdout.
pub struct TerminalUi {
    style: Style,
    /// Answer text with its ```chart blocks drawn.
    charts: crate::render::ChartStream,
    palette: crate::plot::Palette,
    /// Text printed on the current line (so a note starts on a new one).
    mid_line: bool,
    in_reasoning: bool,
    has_answer: bool,
    routing_frame: Option<usize>,
}

impl TerminalUi {
    pub fn new() -> Self {
        TerminalUi {
            style: Style::new(),
            charts: crate::render::ChartStream::new(),
            palette: crate::plot::Palette::detect(),
            mid_line: false,
            in_reasoning: false,
            has_answer: false,
            routing_frame: None,
        }
    }

    fn show_routing(&mut self, model: &str, elapsed_ms: u64) {
        if !std::io::stdout().is_terminal() {
            return;
        }
        self.newline();
        let frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        let frame = self.routing_frame.map_or(0, |n| (n + 1) % frames.len());
        self.routing_frame = Some(frame);
        let time = format!("{}.{:01}s", elapsed_ms / 1000, elapsed_ms % 1000 / 100);
        let width = crate::plot::term_width().saturating_sub(1);
        let label = format!("{} Conductor · Routing request · {time}", frames[frame]);
        let remaining = width.saturating_sub(label.chars().count() + 3);
        let line = if remaining > 4 {
            format!(
                "{label} · {}",
                crate::render::short(short_model(model), remaining)
            )
        } else {
            crate::render::short(&label, width)
        };
        print!("\r\x1b[2K{line}");
        let _ = std::io::stdout().flush();
    }

    fn clear_routing(&mut self) {
        if self.routing_frame.take().is_some() {
            print!("\r\x1b[2K");
            let _ = std::io::stdout().flush();
        }
    }

    /// Print what the chart stream still holds (the answer paused or ended).
    fn flush_charts(&mut self) {
        let rest = self.charts.finish(crate::plot::term_width(), &self.palette);
        self.print_answer(&rest);
    }

    fn print_answer(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        print!("{s}");
        self.mid_line = !s.ends_with('\n');
        let _ = std::io::stdout().flush();
    }

    fn newline(&mut self) {
        self.flush_charts();
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
    }

    fn line(&mut self, s: &str) {
        self.newline();
        println!("{s}");
    }

    /// A line from stdin; None at end of input.
    fn ask(&mut self, prompt: &str) -> Option<String> {
        self.newline();
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        match std::io::stdin().lock().read_line(&mut s) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(s.trim().to_string()),
        }
    }

    fn yes_no(&mut self, prompt: &str) -> bool {
        matches!(
            self.ask(prompt)
                .as_deref()
                .map(str::to_lowercase)
                .as_deref(),
            Some("y" | "yes")
        )
    }
}

impl Drop for TerminalUi {
    fn drop(&mut self) {
        self.clear_routing();
    }
}

#[async_trait]
impl Ui for TerminalUi {
    fn event(&mut self, e: Event) {
        match e {
            Event::Text(t) => {
                if self.in_reasoning {
                    self.in_reasoning = false;
                    self.newline();
                }
                let shown = self
                    .charts
                    .feed(&t, crate::plot::term_width(), &self.palette);
                self.print_answer(&shown);
            }
            Event::Reasoning(t) => {
                if !self.in_reasoning {
                    self.newline();
                    self.in_reasoning = true;
                }
                print!("{}", self.style.dim(&t));
                self.mid_line = !t.ends_with('\n');
                let _ = std::io::stdout().flush();
            }
            Event::RoutingProgress { model, elapsed_ms } => self.show_routing(&model, elapsed_ms),
            Event::RoutingFinished => self.clear_routing(),
            Event::ToolStarted(_) | Event::ModelStep { .. } => {}
            Event::Command(c) => {
                let s = self.style.bold(&format!("$ {c}"));
                self.line(&s);
            }
            Event::CommandDone(r) => {
                let mut out = r.stdout.trim_end().to_string();
                if !r.stderr.trim().is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(r.stderr.trim_end());
                }
                let shown: Vec<&str> = out.lines().collect();
                let n = shown.len();
                let body = if n > 20 {
                    format!("{}\n… {} more lines", shown[..20].join("\n"), n - 20)
                } else {
                    shown.join("\n")
                };
                if !body.is_empty() {
                    let s = self.style.dim(&body);
                    self.line(&s);
                }
                if r.exit_code != 0 {
                    let s = self.style.red(&format!("exit {}", r.exit_code));
                    self.line(&s);
                }
            }
            Event::FileChanged { label, .. } => {
                let s = self.style.green(&label);
                self.line(&s);
            }
            Event::ToolError(t) => {
                let s = self.style.warn(&t);
                self.line(&s);
            }
            Event::MemorySaved(scope) => {
                let s = self
                    .style
                    .dim(&format!("Memory saved ({}).", scope.as_str()));
                self.line(&s);
            }
            Event::Announcement(n) => self.line(&self.style.bold(&n)),
            Event::Note(n) => {
                let s = self.style.dim(&format!("· {n}"));
                self.line(&s);
            }
            Event::Done => {
                self.has_answer = true;
                self.newline();
            }
        }
    }

    async fn approve(&mut self, ask: Ask<'_>) -> Answer {
        match ask {
            Ask::Command {
                command,
                why,
                outside,
            } => {
                let head = self.style.bold(&format!("Run: {command}"));
                self.line(&head);
                if !outside.is_empty() {
                    let s = self
                        .style
                        .warn(&format!("Outside the project: {}", outside.join(", ")));
                    self.line(&s);
                }
                let s = self.style.dim(why);
                self.line(&s);
            }
            Ask::File { change, why } => {
                let head = self.style.bold(&change.describe());
                self.line(&head);
                let diff: String = change
                    .diff
                    .lines()
                    .map(|l| {
                        if l.starts_with('+') {
                            self.style.green(l)
                        } else if l.starts_with('-') {
                            self.style.red(l)
                        } else {
                            self.style.dim(l)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.line(&diff);
                let s = self.style.dim(why);
                self.line(&s);
            }
        }
        match self.ask("Allow? [y/N, or type why not] ") {
            Some(a) if matches!(a.to_lowercase().as_str(), "y" | "yes") => Answer::Approve,
            Some(a) if matches!(a.to_lowercase().as_str(), "" | "n" | "no") => {
                Answer::Reject(String::new())
            }
            Some(reason) => Answer::Reject(reason),
            None => Answer::Reject(String::new()),
        }
    }

    async fn step_limit(&mut self, limit: StepLimit) -> LimitChoice {
        for line in step_limit_lines(&limit) {
            self.line(&line);
        }
        loop {
            let a = self.ask("Choose an action > ");
            match a.as_deref().map(str::to_lowercase).as_deref() {
                Some("m" | "more") => return LimitChoice::More(limit.allocation),
                Some("e" | "escalate") if limit.alternative.is_some() => {
                    return LimitChoice::Escalate;
                }
                Some("e" | "escalate") => self.line("No alternative model is available."),
                Some("" | "s" | "stop") | None => return LimitChoice::Stop,
                _ => self.line("Enter one of the listed choices."),
            }
        }
    }

    async fn allow_costlier(&mut self, model: &str, why: &str, alt: &str) -> bool {
        let s = self.style.warn(&format!("{model}: {why}."));
        self.line(&s);
        self.yes_no(&format!(
            "Continue this request on {alt}? Additional charges may apply. [y/N] "
        ))
    }
}

/// Savings against the reference model, said plainly; None before any call.
fn savings_line(
    app: &App,
    config: &omx_core::config::Config,
    entries: &[usage::Entry],
) -> Option<String> {
    let s = usage::savings(config, entries);
    let refs: Vec<&str> = s.reference_models.keys().map(String::as_str).collect();
    let left_out = if s.not_measured_calls > 0 {
        format!(" ({} calls left out: no known price)", s.not_measured_calls)
    } else {
        String::new()
    };
    if s.total.calls > 0 {
        let saved = s.total.saved();
        let vs = refs.join(", ");
        Some(if saved >= 0.0 {
            format!(
                "Saved {} compared with sending everything to {vs}{left_out}",
                crate::usage_cmd::money(saved)
            )
        } else {
            format!(
                "Spent {} more than sending everything to {vs} would have{left_out}",
                crate::usage_cmd::money(-saved)
            )
        })
    } else if s.not_measured_calls > 0 {
        Some(format!(
            "Savings aren't measured: {} has no known price. Set input_cost_per_mtok and \
             output_cost_per_mtok for it in {}.",
            config.routing.complex,
            app.loaded.paths.config().display()
        ))
    } else {
        None
    }
}

fn short_model(id: &str) -> &str {
    id.split_once('/').map(|(_, m)| m).unwrap_or(id)
}

pub(crate) fn step_limit_lines(limit: &StepLimit) -> Vec<String> {
    let mut lines = vec![
        format!(
            "{} paused after {} of {} model calls ({} total). Cost so far ${:.4}{}.",
            limit.model,
            limit.allocation,
            limit.allocation,
            limit.total_steps,
            limit.cost,
            if limit.unpriced {
                " plus unpriced usage"
            } else {
                ""
            },
        ),
        format!(
            "m  Keep this model for up to {} more calls.",
            limit.allocation
        ),
    ];
    if let Some(alt) = &limit.alternative {
        lines.push(format!("e  Switch to {alt}. Additional charges may apply."));
    }
    lines.push("s  Stop this task and keep existing edits (default).".into());
    lines
}

fn mode_what(a: omx_core::config::Autonomy) -> &'static str {
    use omx_core::config::Autonomy::*;
    match a {
        Supervised => "commands and file changes generally ask first",
        Checkpointed => "ordinary commands and edits go ahead; git history and rewrites ask",
        Autonomous => "only the hard limits ask",
    }
}

/// The status bar under the input: mode, router (the chat's tier lit),
/// what this chat cost, and the / hint.
fn status_bar(
    config: &omx_core::config::Config,
    session: &Session,
    cost: f64,
    unpriced: bool,
) -> Status {
    use omx_core::config::Autonomy;
    use omx_core::router::Tier;
    let autonomy = config.settings.autonomy;
    let mode_tint = match autonomy {
        Autonomy::Supervised => Tint::Teal,
        Autonomy::Checkpointed => Tint::Yellow,
        Autonomy::Autonomous => Tint::Red,
    };
    // the last number: which goes first when the terminal is narrow
    let r = &config.routing;
    let routing = if session.model_override.is_some() || session.pinned {
        "PINNED"
    } else if r.conductor_off() {
        "CONDUCTOR OFF"
    } else {
        "AUTO"
    };
    let mut s: Status = vec![
        (
            format!(
                "Actions {}",
                if autonomy == Autonomy::Autonomous {
                    "AUTO".into()
                } else {
                    autonomy.as_str().to_uppercase()
                }
            ),
            mode_tint,
            0,
        ),
        (format!("Routing {routing}"), Tint::Plain, 0),
        (
            format!(
                "Escalation {}",
                if config.settings.confirm_auto_escalate {
                    "ASK"
                } else {
                    "AUTO ON LIMIT"
                }
            ),
            Tint::Plain,
            0,
        ),
    ];
    let model_label = |role: &str| {
        let team = config.team(role);
        let extras = if team.is_empty() {
            config.backups(role).len()
        } else {
            team.len().saturating_sub(1)
        };
        let primary = team
            .first()
            .and_then(|name| config.agents.get(name))
            .map(|profile| profile.model.as_str())
            .or_else(|| r.primary(role))
            .unwrap_or_default();
        if extras == 0 {
            short_model(primary).to_string()
        } else {
            format!("{} +{extras}", short_model(primary))
        }
    };
    if let Some(m) = &session.model_override {
        s.push((format!("every message → {}", short_model(m)), Tint::Rust, 0));
    } else if session.pinned {
        let t = session.tier.unwrap_or(Tier::Simple);
        s.push((
            format!("pinned to {} {}", t.as_str(), model_label(t.as_str())),
            Tint::Rust,
            0,
        ));
    } else {
        s.push((
            if r.conductor_off() {
                "conductor off".to_string()
            } else {
                format!("conductor {}", model_label("conductor"))
            },
            Tint::Dim,
            3,
        ));
        for t in [Tier::Simple, Tier::Complex] {
            let lit = match (session.tier == Some(t), t) {
                (false, _) => Tint::Plain,
                (true, Tier::Simple) => Tint::Teal,
                (true, Tier::Complex) => Tint::Rust,
            };
            s.push((
                format!("{} {}", t.as_str(), model_label(t.as_str())),
                lit,
                0,
            ));
        }
    }
    s.push((
        format!("chat ${cost:.4}{}", if unpriced { "+" } else { "" }),
        Tint::Dim,
        2,
    ));
    s.push(("/ for commands".into(), Tint::Dim, 4));
    s
}

/// What this chat has cost so far, and whether a call had no known price.
fn chat_cost(app: &App, project: &str, session: &str, since: f64) -> (f64, bool) {
    let entries = usage::read_entries(&app.store, Some(project), since).unwrap_or_default();
    let mine = entries.iter().filter(|e| e.session == session);
    let mut cost = 0.0;
    let mut unpriced = false;
    for e in mine {
        match e.cost {
            Some(c) => cost += c,
            None => unpriced = true,
        }
    }
    (cost, unpriced)
}

/// What a chat needs from the config and keys; rebuilt when /router
/// changes them.
fn runtime(
    app: &App,
    config: &omx_core::config::Config,
) -> (Arc<dyn Provider>, SecretMask, Vec<(String, String)>) {
    let secret_keys = app.loaded.config.secret_env_keys();
    (
        Arc::new(omx_core::llm::genai_provider::GenaiProvider::from_loaded(
            &app.loaded,
        )),
        SecretMask::from_env(&app.loaded.secrets),
        bash::command_env(&config.settings, &secret_keys, std::env::vars()),
    )
}

fn cost_line(label: &str, entries: &[usage::Entry]) -> String {
    use crate::usage_cmd::{money, tokens};
    let cost: f64 = entries.iter().filter_map(|e| e.cost).sum();
    let unknown = entries.iter().filter(|e| e.cost.is_none()).count();
    let used: u64 = entries
        .iter()
        .map(|e| e.usage.prompt_tokens + e.usage.completion_tokens)
        .sum();
    let n = entries.len();
    let mut s = format!(
        "{label}: {}{} over {n} call{}, {} tokens",
        money(cost),
        if unknown > 0 { "+" } else { "" },
        if n == 1 { "" } else { "s" },
        tokens(used)
    );
    if unknown > 0 {
        s.push_str(&format!(" ({unknown} without a known price)"));
    }
    s
}

/// Each model's share of `entries`' cost as bars, the most first.
fn cost_bars(entries: &[usage::Entry]) -> Vec<String> {
    use crate::plot::{self, Bar, Color, Palette};
    let mut by: std::collections::BTreeMap<&str, (u64, f64)> = Default::default();
    for e in entries {
        let m = by.entry(e.model.as_str()).or_default();
        m.0 += 1;
        m.1 += e.cost.unwrap_or(0.0);
    }
    let total: f64 = by.values().map(|v| v.1).sum();
    if total < 0.005 {
        return Vec::new();
    }
    let mut rows: Vec<(&str, (u64, f64))> = by.into_iter().collect();
    rows.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    let bars: Vec<Bar> = rows
        .into_iter()
        .filter(|(_, (_, c))| *c >= 0.005)
        .map(|(m, (n, c))| Bar {
            label: m.rsplit('/').next().unwrap_or(m).to_string(),
            value: c,
            text: format!(
                "{:>7} {:>4.0}%  {n} calls",
                crate::usage_cmd::money(c),
                c / total * 100.0
            ),
            color: Color::Orange,
        })
        .collect();
    plot::bars(
        &bars,
        None,
        plot::term_width().saturating_sub(4).min(80),
        &Palette::detect(),
    )
    .into_iter()
    .map(|l| format!("  {l}"))
    .collect()
}

/// The input's view of the chat: the agents and the status bar.
struct LiveChat<'a> {
    hub: &'a mut Hub,
    app: &'a App,
    config: &'a omx_core::config::Config,
    session: &'a Session,
    started: f64,
    status: Option<Status>,
    hints: &'a mut Hints,
    hint_env: &'a HintEnv,
    feedback_lines: Vec<(String, Tint)>,
}

impl Live for LiveChat<'_> {
    fn tick(&mut self) -> bool {
        let changed = self.hub.drain();
        if changed {
            self.status = None; // the cost may have moved
        }
        let finished = self.hub.take_finished();
        if self.config.settings.feedback {
            for id in &finished {
                let Some(report) = self
                    .hub
                    .agents
                    .iter()
                    .find(|a| a.id == *id)
                    .and_then(|a| a.report.as_ref())
                    .filter(|report| !report.text.trim().is_empty())
                else {
                    continue;
                };
                match quality::offer(&self.app.store, &report.task_id) {
                    Ok(true) => self
                        .feedback_lines
                        .push((rating_hint(Some(*id)), Tint::Dim)),
                    Ok(false) => {}
                    Err(e) => self
                        .feedback_lines
                        .push((format!("Feedback prompt unavailable. {e}"), Tint::Yellow)),
                }
            }
        }
        if !finished.is_empty() {
            // a report is in: what to do about it?
            self.hints
                .ask(self.hint_env, &self.session.history, self.hub.roster(None));
        }
        self.hints.poll() || changed
    }
    fn suggestion(&self) -> Option<String> {
        if self.config.settings.autonomy == omx_core::config::Autonomy::Autonomous
            && self.hints.current() == Some("/mode auto")
        {
            return None;
        }
        self.hints.current().map(str::to_string)
    }
    fn take_output(&mut self) -> Vec<(String, Tint)> {
        let mut output = self.hub.take_output();
        output.append(&mut self.feedback_lines);
        output
    }
    fn panel(&self, frame: u64) -> Vec<(String, Tint)> {
        self.hub.panel(frame)
    }
    fn prompt(&self) -> Option<Prompt> {
        self.hub.prompt()
    }
    fn is_answer(&self, text: &str) -> bool {
        self.hub.is_answer(text)
    }
    fn answer(&mut self, text: &str) {
        self.hub.answer(text);
        if self.config.settings.suggest
            && self.config.settings.autonomy != omx_core::config::Autonomy::Autonomous
            && self.hub.ordinary_approvals >= 2
            && !self.hub.suggested_auto
        {
            self.hub.suggested_auto = true;
            self.hints.offer_mode_auto();
        }
        if self.hub.ordinary_approvals == 0 {
            self.hints.dismiss_mode_auto();
        }
    }
    fn status(&mut self) -> Status {
        if self.status.is_none() {
            let (cost, unpriced) = chat_cost(
                self.app,
                &self.app.project.key,
                &self.session.id,
                self.started,
            );
            let mut s = status_bar(self.config, self.session, cost, unpriced);
            let n = self.hub.running();
            if n > 0 {
                let word = if n == 1 { "agent" } else { "agents" };
                s.insert(1, (format!("{n} {word} working"), Tint::Yellow, 1));
            }
            self.status = Some(s);
        }
        self.status.clone().unwrap_or_default()
    }
}

fn rating_hint(agent: Option<u32>) -> String {
    let target = agent.map(|id| format!(" #{id}")).unwrap_or_default();
    format!(
        "Did this solve your problem?  ↑ /rate{target} up   ↓ /rate{target} down   /rate{target} skip"
    )
}

fn offer_rating(app: &App, config: &omx_core::config::Config, style: &Style, id: &str) {
    if config.settings.feedback {
        match quality::offer(&app.store, id) {
            Ok(true) => println!("{}", style.dim(&rating_hint(None))),
            Ok(false) => {}
            Err(e) => println!(
                "{}",
                style.warn(&format!("Feedback prompt unavailable. {e}"))
            ),
        }
    }
}

fn record_rating(app: &App, hub: &Hub, last_answer: Option<&str>, arg: &str) -> Result<()> {
    let mut words = arg.split_whitespace().peekable();
    let task = if let Some(agent) = words.peek().and_then(|s| s.strip_prefix('#')) {
        let id = agent.parse::<u32>()?;
        words.next();
        hub.agents
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.report.as_ref())
            .filter(|report| !report.text.trim().is_empty())
            .map(|report| report.task_id.as_str())
    } else {
        last_answer
    };
    let Some(id) = task else {
        anyhow::bail!(
            "Choose a completed chat answer or specify /rate #<agent> up|down|skip|clear."
        );
    };
    let rating = match words.next() {
        Some("up") => quality::Rating::Up,
        Some("down") => quality::Rating::Down,
        Some("skip") => quality::Rating::Skip,
        Some("clear") => quality::Rating::Clear,
        _ => anyhow::bail!("Use /rate [#agent] up|down|skip|clear."),
    };
    let reason = words.next();
    if reason.is_some_and(|r| {
        !matches!(
            r,
            "incorrect" | "incomplete" | "misunderstood" | "expensive"
        )
    }) || words.next().is_some()
    {
        anyhow::bail!("Choose a reason: incorrect, incomplete, misunderstood or expensive.");
    }
    quality::rate(&app.store, id, rating, reason)?;
    Ok(())
}

/// Print lines the hub made, in the chat's style.
fn print_tinted(style: &Style, lines: &[(String, Tint)]) {
    for (l, t) in lines {
        let s = match t {
            Tint::Dim => style.dim(l),
            Tint::Bold => style.bold(l),
            Tint::Yellow => style.warn(l),
            Tint::Red => style.red(l),
            Tint::Green => style.green(l),
            _ => l.clone(),
        };
        println!("{s}");
    }
}

/// Stop agents and mark their tasks.
fn stop_agents(app: &App, task_ids: &[String]) {
    for t in task_ids {
        let _ = tiers::mark_stopped(&app.store, t);
    }
}

pub async fn run(app: &mut App) -> Result<()> {
    let fresh = crate::setup::ensure_setup(app)?;
    let tty = crate::wizard::available();
    let (mut config, ignored) = app.effective_config()?;
    let style = Style::new();
    for i in &ignored {
        println!(
            "{}",
            style.warn(&format!("Ignored in .omx/config.toml: {i}"))
        );
    }
    if config.routing.simple.is_empty()
        || config.routing.complex.is_empty()
        || config.routing.conductor.is_empty()
    {
        anyhow::bail!(
            "routing isn't complete: review the project routing messages above or run `omx init` to choose models."
        );
    }
    if let Some(w) = crate::github_cmd::startup_warning(app).await {
        println!("{}", style.warn(&w));
    }
    let (mut provider, mut mask, mut env) = runtime(app, &config);
    let cooldowns = Cooldowns::new();
    let home = app.loaded.paths.home.clone();
    let project = app.project.clone();
    let mut ui = TerminalUi::new();
    let mut session = Session::new(tiers::new_id("s"));

    if tty {
        if !fresh {
            crate::banner::print(crate::banner::Colors::detect());
            for row in crate::wizard::router_rows(app, &config, "  ") {
                println!("{row}");
            }
        }
        let teal = console::Style::new().color256(37);
        let home = std::env::var("HOME").unwrap_or_default();
        let root = project.root.display().to_string();
        let root = match root.strip_prefix(&home) {
            Some(rest) if !home.is_empty() => format!("~{rest}"),
            _ => root,
        };
        println!(
            "  {} {}   {}",
            teal.apply_to(format!("{:<10}", "Project")),
            project.name,
            style.dim(&root)
        );
        println!(
            "  {} {}   {}",
            teal.apply_to(format!("{:<10}", "Mode")),
            config.settings.autonomy.as_str(),
            style.dim(&format!(
                "{}{}",
                mode_what(config.settings.autonomy),
                if config.settings.auto_read {
                    "; read-only commands go ahead"
                } else {
                    ""
                }
            ))
        );
        println!(
            "\n  {}",
            style.dim("/ for commands · ultrathink sends a message to Complex · Ctrl-D leaves")
        );
        println!(
            "  {}",
            style.dim("Each role supports multiple models · /init models · /router")
        );
    } else {
        println!(
            "{} {} {}",
            style.bold("omx"),
            style.dim(&format!("· {} ({})", project.name, project.root.display())),
            style.dim(&format!(
                "· {} / {} / {} · {}",
                config.routing.conductor,
                config.routing.simple,
                config.routing.complex,
                config.settings.autonomy.as_str()
            ))
        );
        println!("{}", style.dim("Type /help for commands, /exit to leave."));
    }
    let started = omx_core::store::now();
    let mut history: Vec<String> = Vec::new();
    // the editor, until it can't read this terminal; then the plain prompt
    let mut editor_on = tty;
    let mut hub = Hub::new();
    hub.set_root(&project.root.display().to_string());
    let db = app.loaded.paths.db();
    let mut hints = Hints::default();
    let mut last_answer = None;
    loop {
        // the setup of this turn (the models and session can change)
        let hint_env = HintEnv {
            provider: provider.clone(),
            cooldowns: cooldowns.clone(),
            config: config.clone(),
            mask: mask.clone(),
            db: db.clone(),
            session_id: session.id.clone(),
            project_key: project.key.clone(),
        };
        let mut read = None;
        if editor_on {
            ui.newline();
            println!();
            let mut state = editor::State::new(COMMANDS, &history);
            let mut live = LiveChat {
                hub: &mut hub,
                app,
                config: &config,
                session: &session,
                started,
                status: None,
                hints: &mut hints,
                hint_env: &hint_env,
                feedback_lines: Vec::new(),
            };
            let got = tokio::task::block_in_place(|| editor::read(&mut state, &mut live));
            match got {
                Ok(editor::Input::Line(l)) => read = Some(l),
                Ok(editor::Input::Exit) => {
                    if leave(&mut ui, &mut hub, app) {
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    editor_on = false;
                    println!(
                        "{}",
                        style.dim(&format!("· The / menu and status bar are off: {e}."))
                    );
                    let stopped = hub.stop_all();
                    if !stopped.is_empty() {
                        stop_agents(app, &stopped);
                        println!(
                            "{}",
                            style.warn(&format!(
                                "Stopped {} background agent(s): they can't ask you anything without it.",
                                stopped.len()
                            ))
                        );
                    }
                }
            }
        }
        let line = match read {
            Some(l) => l,
            None => {
                let Some(line) = ui.ask(&style.bold("> ")) else {
                    println!();
                    break;
                };
                line
            }
        };
        if tty && !line.trim().is_empty() && history.last() != Some(&line) {
            history.push(line.clone());
        }
        let mut line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        // `/pair`: the named agents and the task
        let mut pair: Option<(Vec<(String, String)>, String)> = None;
        // `/split [task]`: the task ("" = take it from the conversation)
        let mut split: Option<String> = None;
        let (cmd, arg) = line
            .split_once(char::is_whitespace)
            .map(|(c, a)| (c, a.trim()))
            .unwrap_or((&line, ""));
        match cmd {
            "/exit" | "/quit" => {
                if leave(&mut ui, &mut hub, app) {
                    break;
                }
                continue;
            }
            "/agents" => {
                hub.drain();
                if hub.agents.is_empty() {
                    println!(
                        "{}",
                        style.dim("· No agents yet. A task you send starts one in the background.")
                    );
                } else {
                    print_tinted(&style, &hub.list());
                }
                continue;
            }
            "/agent" => {
                hub.drain();
                let (id, action) = arg
                    .split_once(char::is_whitespace)
                    .map(|(id, action)| (id, action.trim()))
                    .unwrap_or((arg, ""));
                match id
                    .trim_start_matches('#')
                    .parse()
                    .ok()
                    .and_then(|n| match action {
                        "" => hub.detail(n),
                        "output" => hub.output(n),
                        _ => None,
                    }) {
                    Some(lines) => print_tinted(&style, &lines),
                    None => println!(
                        "{}",
                        style.warn("Use /agent <n> [output]. /agents lists IDs.")
                    ),
                }
                continue;
            }
            "/stop" => {
                hub.drain();
                let stopped = if arg == "all" {
                    hub.stop_all()
                } else {
                    arg.trim_start_matches('#')
                        .parse()
                        .ok()
                        .and_then(|n| hub.stop(n))
                        .into_iter()
                        .collect()
                };
                if stopped.is_empty() {
                    println!(
                        "{}",
                        style.warn("Nothing to stop: use /stop <n> or /stop all for agents at work (/agents lists them).")
                    );
                } else {
                    stop_agents(app, &stopped);
                    println!(
                        "{}",
                        style.dim(&format!("· Stopped {} agent(s).", stopped.len()))
                    );
                }
                continue;
            }
            "/help" => {
                println!("{}", help());
                continue;
            }
            "/mode" => {
                use omx_core::config::Autonomy;
                let s = &mut app.loaded.config.settings;
                let changed = match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
                    [] => false,
                    ["reads", v] if matches!(*v, "on" | "off") => {
                        s.auto_read = *v == "on";
                        true
                    }
                    ["teams", v] if matches!(*v, "on" | "off") => {
                        s.auto_team = *v == "on";
                        true
                    }
                    [level] => match Autonomy::parse(level) {
                        Some(a) => {
                            s.autonomy = a;
                            true
                        }
                        None => {
                            println!(
                                "{}",
                                style.warn("Use /mode supervised|checkpointed|auto, /mode reads on|off or /mode teams on|off.")
                            );
                            continue;
                        }
                    },
                    _ => {
                        println!(
                            "{}",
                            style.warn(
                                "Use /mode supervised|checkpointed|auto, /mode reads on|off or /mode teams on|off."
                            )
                        );
                        continue;
                    }
                };
                if changed {
                    if let Err(e) = crate::setup::save(app) {
                        println!("{}", style.warn(&format!("Not saved: {e}")));
                    }
                    let (c, _) = app.effective_config()?;
                    config = c;
                    (provider, mask, env) = runtime(app, &config);
                }
                let s = &config.settings;
                println!(
                    "{}",
                    style.dim(&format!(
                        "· Mode: {}: {}.",
                        s.autonomy.as_str(),
                        mode_what(s.autonomy)
                    ))
                );
                println!(
                    "{}",
                    style.dim(&format!(
                        "· Read-only commands: {}.",
                        if s.auto_read {
                            "go ahead without asking (/mode reads off to ask)"
                        } else {
                            "ask like the rest (/mode reads on to let them go ahead)"
                        }
                    ))
                );
                println!(
                    "{}",
                    style.dim(&format!(
                        "· Teams: {}.",
                        if s.auto_team {
                            "the Conductor may split a task across agents or start a pair, and says so (/mode teams off for one agent per task)"
                        } else {
                            "one agent per task; /split and /pair still work (/mode teams on lets the Conductor start them)"
                        }
                    ))
                );
                if !changed {
                    let levels: Vec<&str> = Autonomy::ALL.iter().map(|a| a.as_str()).collect();
                    println!(
                        "{}",
                        style.dim(&format!(
                            "· Change it with /mode {} (auto = autonomous). Hard limits (deleting, installing, network, pushing, paths outside the project) always ask.",
                            levels.join("|")
                        ))
                    );
                } else if hub.running() > 0 {
                    println!(
                        "{}",
                        style.dim("· Agents already at work keep their mode; answer a to let one go ahead.")
                    );
                }
                continue;
            }
            "/compare" => {
                hub.drain();
                let ids: Option<Vec<u32>> = arg
                    .split_whitespace()
                    .map(|n| n.trim_start_matches('#').parse().ok())
                    .collect();
                match ids.filter(|v| v.len() >= 2).map(|v| hub.compare(&v)) {
                    Some(Ok(lines)) => print_tinted(&style, &lines),
                    Some(Err(n)) => println!(
                        "{}",
                        style.warn(&format!("There is no agent #{n}; /agents lists them."))
                    ),
                    None => println!(
                        "{}",
                        style.warn("Use /compare <n> <n>; /agents lists them.")
                    ),
                }
                continue;
            }
            "/pair" => {
                if !(editor_on && config.settings.background_agents) {
                    println!(
                        "{}",
                        style.warn("/pair runs background agents: it needs a terminal and settings.background_agents on.")
                    );
                    continue;
                }
                match parse_pair(arg, &config) {
                    Ok(p) => pair = Some(p),
                    Err(e) => {
                        println!("{}", style.warn(&e));
                        continue;
                    }
                }
            }
            "/split" => {
                if !(editor_on && config.settings.background_agents) {
                    println!(
                        "{}",
                        style.warn("/split runs background agents: it needs a terminal and settings.background_agents on.")
                    );
                    continue;
                }
                split = Some(arg.to_string());
            }
            "/usage" => {
                crate::usage_cmd::run(app, arg == "project")?;
                continue;
            }
            "/spec" => {
                let (action, target) = arg
                    .split_once(char::is_whitespace)
                    .map(|(action, target)| (action, target.trim()))
                    .unwrap_or((arg, ""));
                let Some(request) = omx_core::spec::request(action, target) else {
                    println!("{}", style.warn("Use /spec new <description> or /spec plan|apply|verify|archive [change]."));
                    continue;
                };
                if !omx_core::spec::initialized(&project.root) {
                    println!("{}", style.warn("OpenSpec is not configured here. Run openspec init or ask for a draft in chat."));
                    continue;
                }
                line = request;
            }
            "/rate" => {
                hub.drain();
                match record_rating(app, &hub, last_answer.as_deref(), arg) {
                    Ok(()) => println!("{}", style.dim("Feedback saved locally.")),
                    Err(e) => println!("{}", style.warn(&e.to_string())),
                }
                continue;
            }
            "/report" if arg.split_whitespace().any(|word| word == "browse") => {
                let project = arg.split_whitespace().any(|word| word == "project");
                if let Err(e) = crate::browse::run(app, project, 30) {
                    println!("{}", style.warn(&format!("{e:#}")));
                }
                continue;
            }
            "/report" => {
                let opts = crate::report_cmd::Opts {
                    project: arg.split_whitespace().any(|word| word == "project"),
                    bench: arg == "bench",
                    quality: arg.split_whitespace().any(|word| word == "quality"),
                    // "/report 30": list the 30 most expensive requests
                    top: arg
                        .split_whitespace()
                        .find_map(|word| word.parse().ok())
                        .unwrap_or(omx_core::report::TOP_REQUESTS),
                    ..Default::default()
                };
                if let Err(e) = crate::report_cmd::run(app, &opts) {
                    println!("{}", style.warn(&format!("{e:#}")));
                }
                continue;
            }
            "/bench" => {
                // typing the command is the ask: no y/N
                let opts = crate::bench_cmd::Opts {
                    models: arg.split_whitespace().map(str::to_string).collect(),
                    yes: true,
                    ..Default::default()
                };
                if let Err(e) = crate::bench_cmd::run(app, opts).await {
                    println!("{}", style.warn(&format!("{e:#}")));
                }
                continue;
            }
            "/new" => {
                session.reset(tiers::new_id("s"));
                last_answer = None;
                hints.clear();
                println!("{}", style.dim("· New chat started."));
                continue;
            }
            "/model" => {
                match arg {
                    "" => println!(
                        "{}",
                        style.dim(&format!(
                            "· Model: {}",
                            session.model_override.as_deref().unwrap_or("auto (routed)")
                        ))
                    ),
                    "auto" => {
                        session.model_override = None;
                        session.pinned = false;
                        session.tier = None;
                        session.last_turn_ok = true;
                        let note = if config.routing.conductor_off() {
                            "· Model pin cleared. The Conductor is off."
                        } else {
                            "· Automatic model routing restored."
                        };
                        println!("{}", style.dim(note));
                    }
                    id if omx_core::config::is_retired_chatgpt_model(id) => {
                        println!("{}", style.warn(omx_core::config::CHATGPT_LOGIN_REMOVED));
                    }
                    id => {
                        session.model_override = Some(id.to_string());
                        println!(
                            "{}",
                            style.dim(&format!("· Every message goes to {id} until /model auto."))
                        );
                    }
                }
                continue;
            }
            "/init" | "/router" | "/route" | "/conductor" => {
                if cmd == "/init" && !matches!(arg, "" | "models") {
                    println!("{}", style.warn("Use /init models."));
                    continue;
                }
                let (role, model) = if cmd == "/init" {
                    ("setup", "")
                } else if cmd == "/conductor" {
                    ("conductor", arg)
                } else {
                    arg.split_once(char::is_whitespace)
                        .map(|(r, m)| (r, m.trim()))
                        .unwrap_or((arg, ""))
                };
                let changed = match role {
                    "" | "show" => {
                        crate::wizard::print_router(app, &config);
                        false
                    }
                    "setup" if crate::wizard::available() => {
                        crate::wizard::run(app).map(|_| true).unwrap_or_else(|e| {
                            println!("{}", style.warn(&format!("{e}")));
                            false
                        })
                    }
                    "setup" => {
                        println!(
                            "{}",
                            style.warn("Model setup needs a terminal. Run `omx init`.")
                        );
                        false
                    }
                    r => match crate::wizard::role_index(r) {
                        Some(i) => {
                            match crate::wizard::change_role(
                                app,
                                i,
                                (!model.is_empty()).then_some(model),
                            ) {
                                Ok(true) => true,
                                Ok(false) => {
                                    println!("{}", style.dim("· Nothing changed."));
                                    false
                                }
                                Err(e) => {
                                    println!("{}", style.warn(&format!("{e}")));
                                    false
                                }
                            }
                        }
                        None => {
                            println!(
                                "{}",
                                style.warn("Use /router conductor|simple|complex [model], /router setup, or /router.")
                            );
                            false
                        }
                    },
                };
                if changed {
                    hints.clear();
                    let (c, ignored) = app.effective_config()?;
                    config = c;
                    (provider, mask, env) = runtime(app, &config);
                    crate::wizard::print_router(app, &config);
                    for i in &ignored {
                        println!(
                            "{}",
                            style.warn(&format!("Ignored in .omx/config.toml: {i}"))
                        );
                    }
                    let r = &app.loaded.config.routing;
                    let mine = [&r.conductor, &r.simple, &r.complex];
                    let used = [
                        &config.routing.conductor,
                        &config.routing.simple,
                        &config.routing.complex,
                    ];
                    if mine != used {
                        println!(
                            "{}",
                            style.warn("This project's .omx/config.toml picks its own models, so it still uses those.")
                        );
                    }
                }
                continue;
            }
            "/cost" => {
                let all = usage::read_entries(&app.store, Some(&project.key), 0.0)?;
                let chat: Vec<usage::Entry> = all
                    .iter()
                    .filter(|e| e.session == session.id)
                    .cloned()
                    .collect();
                println!("{}", cost_line("This chat", &chat));
                println!("{}", cost_line(&format!("Project {}", project.name), &all));
                for l in cost_bars(&all) {
                    println!("{l}");
                }
                if let Some(line) = savings_line(app, &config, &all) {
                    println!("{line}");
                }
                continue;
            }
            "/memory" => {
                println!(
                    "{}",
                    memory::context(&app.store, Some((&project.key, &project.name)))?
                );
                continue;
            }
            c if c.starts_with('/') && !matches!(c, "/simple" | "/complex") => {
                println!(
                    "{}",
                    style.warn(&format!("Unknown command {c}. Type /help."))
                );
                continue;
            }
            _ => {}
        }
        // a message: the suggestion was taken or passed over
        hints.clear();
        let sid = session.id.clone();
        let ctx = Ctx {
            provider: provider.as_ref(),
            cooldowns: &cooldowns,
            config: &config,
            tools: ToolEnv {
                project: &project,
                omx_home: &home,
                autonomy: config.settings.autonomy,
                auto_read: config.settings.auto_read,
                read_only: false,
                command_env: &env,
                command_timeout: config.settings.command_timeout,
                mask: &mask,
                session_id: &sid,
            },
            project_key: &project.key,
            task_id: None,
            retry_delay: RETRY_DELAY,
        };
        if !(editor_on && config.settings.background_agents) {
            ui.has_answer = false;
            let result = async {
                let Some(begun) = tiers::begin(&ctx, &mut app.store, &mut ui, &mut session, &line).await? else {
                    return Ok(None);
                };
                if !begun.chat && let Some(tier) = begun.tier()
                    && !config.team(tier.as_str()).is_empty()
                {
                    ui.event(Event::Note(format!(
                        "The {} team needs a terminal with background agents enabled. Running the writer alone.",
                        tier.as_str()
                    )));
                }
                tiers::finish(&ctx, &mut app.store, &mut ui, &mut session, begun).await.map(Some)
            }.await;
            match result {
                Ok(Some(id)) if ui.has_answer => {
                    if editor_on {
                        offer_rating(app, &config, &style, &id);
                        hints.ask(&hint_env, &session.history, hub.roster(None));
                    }
                    last_answer = Some(id);
                }
                Ok(_) => {}
                Err(e) => println!("{}", style.red(&format!("Error: {e}"))),
            }
            continue;
        }
        // With agents each task stands alone: no tier carried over from the
        // last one (a pinned chat stays pinned).
        if !session.pinned {
            session.tier = None;
        }
        hub.drain();
        let (task, begs, kind, why) = if let Some((profiles, task)) = pair {
            // a pair skips the Conductor: the user picked the models
            let mut begs = Vec::new();
            for (name, model) in &profiles {
                match tiers::begin_named(&ctx, &mut app.store, &session, &task, name, model) {
                    Ok(b) => begs.push(b),
                    Err(e) => {
                        println!("{}", style.red(&format!("Error: {e}")));
                        begs.clear();
                        break;
                    }
                }
            }
            (task, begs, Kind::Pair, Why::Asked)
        } else {
            let begun = if let Some(task) = &split {
                // /split skips the Conductor: the user asked for it. The
                // planner's cost goes on the first part's task.
                match tiers::begin_tier(&ctx, &mut app.store, &session, task, Tier::Complex) {
                    Ok(b) => b,
                    Err(e) => {
                        println!("{}", style.red(&format!("Error: {e}")));
                        continue;
                    }
                }
            } else {
                match tiers::begin(&ctx, &mut app.store, &mut ui, &mut session, &line).await {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(e) => {
                        println!("{}", style.red(&format!("Error: {e}")));
                        continue;
                    }
                }
            };
            if begun.chat {
                // conversation: answered here, knowing what the agents do
                let mut b = begun;
                b.work = hub.roster(None);
                ui.has_answer = false;
                match tiers::finish(&ctx, &mut app.store, &mut ui, &mut session, b).await {
                    Ok(id) if ui.has_answer => {
                        offer_rating(app, &config, &style, &id);
                        last_answer = Some(id);
                        hints.ask(&hint_env, &session.history, hub.roster(None));
                    }
                    Ok(_) => {}
                    Err(e) => println!("{}", style.red(&format!("Error: {e}"))),
                }
                continue;
            }
            let task = split.clone().unwrap_or_else(|| line.clone());
            // the team: asked for with /split, else the Conductor's call
            // when automatic teams are on
            let (team, mut why) = if split.is_some() {
                (Team::Split, Why::Asked)
            } else if config.settings.auto_team {
                (begun.team, Why::Conductor)
            } else {
                (Team::Solo, Why::Conductor)
            };
            let mut begs = vec![begun];
            let mut kind = Kind::Solo;
            if team == Team::Split {
                let planner = tiers::planner_model(&config.routing, &cooldowns);
                println!(
                    "{}",
                    style.team(&format!(
                        "◆ {} planning the parts with {}…",
                        if why == Why::Conductor {
                            "The Conductor sees independent parts in this task:"
                        } else {
                            "Split:"
                        },
                        short_model(planner)
                    ))
                );
                let context = team::context(&session.history, &hub.roster(None));
                match tiers::plan_split(&ctx, &mut app.store, &mut begs[0], &task, &context).await {
                    Ok(parts) => {
                        let (first, rest) = parts.split_first().expect("a plan has two parts");
                        begs[0].reassign(&first.task, first.tier, &config.routing);
                        let mut kept = vec![first.clone()];
                        for p in rest {
                            match tiers::begin_tier(&ctx, &mut app.store, &session, &p.task, p.tier)
                            {
                                Ok(b) => {
                                    begs.push(b);
                                    kept.push(p.clone());
                                }
                                Err(e) => println!("{}", style.red(&format!("Error: {e}"))),
                            }
                        }
                        if kept.len() > 1 {
                            kind = Kind::Split(kept);
                        }
                    }
                    Err(no) if task.trim().is_empty() => {
                        // nothing to run alone
                        println!(
                            "{}",
                            style.warn(&format!(
                                "· No split: the planner says {no}. Say what to split: /split <task>."
                            ))
                        );
                        if let Err(e) = tiers::mark_stopped(&app.store, begs[0].task_id()) {
                            println!("{}", style.red(&format!("Error: {e}")));
                        }
                        continue;
                    }
                    Err(no) => println!(
                        "{}",
                        style.warn(&format!(
                            "· No split: the planner says {no}. One agent does the whole task."
                        ))
                    ),
                }
            }
            if matches!(kind, Kind::Solo)
                && team != Team::Split
                && let Some(tier) = begs[0].tier()
            {
                let profiles = config
                    .pair_profiles(config.team(tier.as_str()))
                    .unwrap_or_default();
                if let Some((first, rest)) = profiles.split_first() {
                    begs[0].assign(&first.0, &first.1, tier);
                    for (name, model) in rest {
                        match tiers::begin_named_on(
                            &ctx,
                            &mut app.store,
                            &session,
                            &task,
                            name,
                            model,
                            tier,
                        ) {
                            Ok(b) => begs.push(b),
                            Err(e) => println!("{}", style.red(&format!("Error: {e}"))),
                        }
                    }
                    kind = Kind::Pair;
                    why = Why::Setting;
                } else if team == Team::Pair && tier == Tier::Complex {
                    match tiers::begin_tier(&ctx, &mut app.store, &session, &task, Tier::Simple) {
                        Ok(mut b) => {
                            b.review = true;
                            begs.push(b);
                            kind = Kind::Pair;
                        }
                        Err(e) => println!("{}", style.red(&format!("Error: {e}"))),
                    }
                }
            }
            if begs.len() < 2 {
                kind = Kind::Solo;
            }
            (task, begs, kind, why)
        };
        if begs.is_empty() {
            continue;
        }
        let first = hub.next_id();
        let ids: Vec<u32> = (0..begs.len()).map(|i| first + i as u32).collect();
        let names: Vec<(u32, String)> = begs
            .iter()
            .zip(&ids)
            .map(|(b, id)| (*id, b.agent_name().unwrap_or(b.role()).to_string()))
            .collect();
        let teamed = !matches!(kind, Kind::Solo);
        if teamed {
            println!("{}", style.team(&team_headline(&kind, why, begs.len())));
        }
        let mut started = Vec::new();
        for (i, mut b) in begs.into_iter().enumerate() {
            let id = hub.next_id();
            b.work = hub.agent_work(id);
            let mut what = String::from("works on it");
            let mut files = String::new();
            match &kind {
                Kind::Solo => {}
                Kind::Pair => {
                    b.review = i > 0;
                    b.work.push_str(&pair_note(i, &names));
                    what = if i == 0 {
                        "makes the changes"
                    } else {
                        "reviews (read-only)"
                    }
                    .into();
                }
                Kind::Split(parts) => {
                    b.work.push_str(&team::part_note(&task, i, parts, &ids));
                    what.clone_from(&parts[i].title);
                    if !parts[i].files.is_empty() {
                        files = format!("  [{}]", parts[i].files.join(", "));
                    }
                }
            }
            let (role, model) = (b.role().to_string(), b.model().to_string());
            let agent_env = AgentEnv {
                provider: provider.clone(),
                cooldowns: cooldowns.clone(),
                config: config.clone(),
                project: project.clone(),
                omx_home: home.clone(),
                command_env: env.clone(),
                mask: mask.clone(),
                db: db.clone(),
                session_id: session.id.clone(),
                retry_delay: RETRY_DELAY,
            };
            hub.start(agent_env, session.clone(), b);
            if teamed {
                println!(
                    "{}",
                    style.tier(
                        &role,
                        &format!("   #{id} {role} · {} · {what}{files}", short_model(&model))
                    )
                );
            } else {
                println!(
                    "{}",
                    style.dim(&format!(
                        "· Agent #{id} ({role}, {}) works on it in the background. Keep chatting; it reports here.",
                        short_model(&model)
                    ))
                );
            }
            started.push(if teamed {
                format!("#{id} on {model} ({role}): {what}")
            } else {
                format!("#{id} on {model} ({role})")
            });
        }
        if teamed {
            println!("{}", style.dim(&team_footer(&ids, why)));
        }
        // the conversation says what happened, so a follow-up has context
        session
            .history
            .push(Message::user(if task.trim().is_empty() {
                line.clone()
            } else {
                task
            }));
        session.history.push(Message::assistant(match &kind {
            Kind::Solo => format!(
                "(Agent {} took this on in the background. Reports will be in my instructions when they are \
                 done.)",
                started.join(" and agent ")
            ),
            Kind::Pair => format!(
                "(A pair took this on in the background: agent {}. Reports will be in my instructions when they \
                 are done.)",
                started.join("; agent ")
            ),
            Kind::Split(_) => format!(
                "(The task was split into {} parts, one background agent each: agent {}. Reports will be in my \
                 instructions when they are done.)",
                started.len(),
                started.join("; agent ")
            ),
        }));
    }
    let stopped = hub.stop_all();
    stop_agents(app, &stopped);
    Ok(())
}

/// Ctrl-D or /exit: leave, unless agents are at work and the user says no.
fn leave(ui: &mut TerminalUi, hub: &mut Hub, app: &App) -> bool {
    hub.drain();
    let n = hub.running();
    if n == 0 {
        return true;
    }
    let what = if n == 1 {
        "1 agent is".to_string()
    } else {
        format!("{n} agents are")
    };
    if ui.yes_no(&format!("{what} still working. Stop and leave? [y/N] ")) {
        let stopped = hub.stop_all();
        stop_agents(app, &stopped);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"
[routing]
conductor = "off"
simple = "openai/gpt-5.5-mini"
complex = "openai/gpt-5.5"

[models."openai/gpt-5.5-mini"]
[models."openai/gpt-5.5"]
[models."anthropic/claude-opus-5-5"]

[agents.claude]
model = "anthropic/claude-opus-5-5"

[agents.gpt]
model = "openai/gpt-5.5"
"#;

    #[test]
    fn pair_takes_named_agents_then_the_task() {
        let c = omx_core::config::Config::parse(CONFIG).unwrap();
        let (p, task) = parse_pair("claude gpt fix the  login bug", &c).unwrap();
        assert_eq!(
            p,
            [
                (
                    "claude".to_string(),
                    "anthropic/claude-opus-5-5".to_string()
                ),
                ("gpt".to_string(), "openai/gpt-5.5".to_string()),
            ]
        );
        assert_eq!(task, "fix the  login bug");
        // the order picks who changes things
        let (p, _) = parse_pair("gpt claude x", &c).unwrap();
        assert_eq!(p[0].0, "gpt");

        // one name, no names, no task, the same twice
        assert!(
            parse_pair("claude fix it", &c)
                .unwrap_err()
                .contains("at least two")
        );
        assert!(
            parse_pair("fix it", &c)
                .unwrap_err()
                .contains("/pair claude gpt")
        );
        assert!(
            parse_pair("claude gpt", &c)
                .unwrap_err()
                .contains("Say what")
        );
        assert!(
            parse_pair("claude claude x", &c)
                .unwrap_err()
                .contains("twice")
        );

        // settings.pair is the default pair
        let c = omx_core::config::Config::parse(&format!(
            "[settings]\npair = [\"gpt\", \"claude\"]\n{CONFIG}"
        ))
        .unwrap();
        let (p, task) = parse_pair("fix it", &c).unwrap();
        assert_eq!((p[0].0.as_str(), task.as_str()), ("gpt", "fix it"));
    }

    #[test]
    fn a_team_is_announced_with_who_started_it() {
        let split = Kind::Split(Vec::new());
        assert!(
            team_headline(&split, Why::Conductor, 3)
                .contains("the Conductor split this task into 3")
        );
        assert!(!team_headline(&split, Why::Asked, 2).contains("Conductor"));
        assert!(team_headline(&Kind::Pair, Why::Conductor, 2).contains("risky change"));
        assert!(team_headline(&Kind::Pair, Why::Setting, 2).contains("configured models"));
        assert!(team_headline(&Kind::Solo, Why::Asked, 1).is_empty());
        // only a team the Conductor started says how to turn it off
        assert!(team_footer(&[6, 7], Why::Conductor).contains("/compare 6 7"));
        assert!(team_footer(&[6, 7], Why::Conductor).contains("/mode teams off"));
        assert!(!team_footer(&[6, 7], Why::Asked).contains("/mode teams"));
    }

    #[test]
    fn a_pair_note_says_who_changes_and_who_reviews() {
        let agents = [(5, "claude".to_string()), (6, "gpt".to_string())];
        let writer = pair_note(0, &agents);
        assert!(writer.contains("#6 (gpt)") && writer.contains("makes the changes"));
        let reviewer = pair_note(1, &agents);
        assert!(reviewer.contains("#5 (claude)") && reviewer.contains("only read"));
    }
}
