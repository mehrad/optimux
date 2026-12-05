//! `omx`: the chat in the current project. A plain streaming line UI for
//! now (ratatui comes later).
//!
//! In-chat commands: see [`COMMANDS`]. At a terminal the input is
//! [`crate::editor`]: a / menu and a status bar with the mode and router.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::Result;
use async_trait::async_trait;
use omx_core::agent::Ctx;
use omx_core::llm::Provider;
use omx_core::llm::genai_provider::GenaiProvider;
use omx_core::providers::{Cooldowns, RETRY_DELAY};
use omx_core::security::SecretMask;
use omx_core::tiers::{self, Session};
use omx_core::tools::{Answer, Ask, Event, LimitChoice, ToolEnv, Ui, bash};
use omx_core::{memory, usage};

use crate::app::App;
use crate::editor::{self, Command, Status, Tint};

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
        name: "/router setup",
        args: "",
        what: "pick all three models again",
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
}

/// Reads answers from stdin; prints events to stdout.
pub struct TerminalUi {
    style: Style,
    /// Text printed on the current line (so a note starts on a new one).
    mid_line: bool,
    in_reasoning: bool,
}

impl TerminalUi {
    pub fn new() -> Self {
        TerminalUi {
            style: Style::new(),
            mid_line: false,
            in_reasoning: false,
        }
    }

    fn newline(&mut self) {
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

#[async_trait]
impl Ui for TerminalUi {
    fn event(&mut self, e: Event) {
        match e {
            Event::Text(t) => {
                if self.in_reasoning {
                    self.in_reasoning = false;
                    self.newline();
                }
                print!("{t}");
                self.mid_line = !t.ends_with('\n');
                let _ = std::io::stdout().flush();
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
            Event::ToolStarted(_) => {}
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
            Event::Note(n) => {
                let s = self.style.dim(&format!("· {n}"));
                self.line(&s);
            }
            Event::Done => self.newline(),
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

    async fn step_limit(&mut self, model: &str, steps: u32, alt: &str) -> LimitChoice {
        let options = if alt.is_empty() {
            "[m]ore / [s]top"
        } else {
            "[m]ore / [e]scalate / [s]top"
        };
        let a = self.ask(&format!(
            "{model} used all {steps} steps. {}{options}? ",
            if alt.is_empty() {
                String::new()
            } else {
                format!("Escalate to {alt}? ")
            }
        ));
        match a.as_deref().map(str::to_lowercase).as_deref() {
            Some("m" | "more") => LimitChoice::More(steps),
            Some("e" | "escalate") if !alt.is_empty() => LimitChoice::Escalate,
            _ => LimitChoice::Stop,
        }
    }

    async fn allow_costlier(&mut self, model: &str, why: &str, alt: &str) -> bool {
        let s = self.style.warn(&format!("{model}: {why}."));
        self.line(&s);
        self.yes_no(&format!(
            "Continue this request on {alt}? It costs more. [y/N] "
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
            format!("Saved ${saved:.4} compared with sending everything to {vs}{left_out}")
        } else {
            format!(
                "Spent ${:.4} more than sending everything to {vs} would have{left_out}",
                -saved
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

fn mode_what(a: omx_core::config::Autonomy) -> &'static str {
    use omx_core::config::Autonomy::*;
    match a {
        Supervised => "every command and file change asks first",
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
    let mut s: Status = vec![(format!("● {}", autonomy.as_str()), mode_tint, 0)];
    let r = &config.routing;
    let model_of = |t: Tier| match t {
        Tier::Simple => r.simple.as_str(),
        Tier::Complex => r.complex.as_str(),
    };
    if let Some(m) = &session.model_override {
        s.push((format!("every message → {}", short_model(m)), Tint::Rust, 0));
    } else if session.pinned {
        let t = session.tier.unwrap_or(Tier::Simple);
        s.push((
            format!("pinned to {} {}", t.as_str(), short_model(model_of(t))),
            Tint::Rust,
            0,
        ));
    } else {
        s.push((
            if r.conductor_off() {
                "conductor off".to_string()
            } else {
                format!("conductor {}", short_model(&r.conductor))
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
                format!("{} {}", t.as_str(), short_model(model_of(t))),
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
) -> (GenaiProvider, SecretMask, Vec<(String, String)>) {
    let secret_keys = app.loaded.config.secret_env_keys();
    (
        GenaiProvider::from_loaded(&app.loaded),
        SecretMask::from_env(&app.loaded.secrets),
        bash::command_env(&config.settings, &secret_keys, std::env::vars()),
    )
}

fn cost_line(label: &str, entries: &[usage::Entry]) -> String {
    let cost: f64 = entries.iter().filter_map(|e| e.cost).sum();
    let unknown = entries.iter().filter(|e| e.cost.is_none()).count();
    let tokens: u64 = entries
        .iter()
        .map(|e| e.usage.prompt_tokens + e.usage.completion_tokens)
        .sum();
    let n = entries.len();
    let mut s = format!(
        "{label}: ${cost:.4} over {n} call{}, {tokens} tokens",
        if n == 1 { "" } else { "s" }
    );
    if unknown > 0 {
        s.push_str(&format!(" ({unknown} without a known price)"));
    }
    s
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
            "routing isn't complete: run `omx init` to pick the Conductor, Simple and Complex models."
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
            for row in crate::wizard::router_rows(app, &config.routing, "  ") {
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
            style.dim(mode_what(config.settings.autonomy))
        );
        println!(
            "\n  {}",
            style.dim("/ for commands · ultrathink sends a message to Complex · Ctrl-D leaves")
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
    loop {
        let mut read = None;
        if editor_on {
            ui.newline();
            println!();
            let (cost, unpriced) = chat_cost(app, &project.key, &session.id, started);
            let status = status_bar(&config, &session, cost, unpriced);
            let mut state = editor::State::new(COMMANDS, &history);
            match editor::read(&mut state, &status) {
                Ok(editor::Input::Line(l)) => read = Some(l),
                Ok(editor::Input::Exit) => break,
                Err(e) => {
                    editor_on = false;
                    println!(
                        "{}",
                        style.dim(&format!("· The / menu and status bar are off: {e}."))
                    );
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
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let (cmd, arg) = line
            .split_once(char::is_whitespace)
            .map(|(c, a)| (c, a.trim()))
            .unwrap_or((&line, ""));
        match cmd {
            "/exit" | "/quit" => break,
            "/help" => {
                println!("{}", help());
                continue;
            }
            "/usage" => {
                crate::usage_cmd::run(app, arg == "project")?;
                continue;
            }
            "/new" => {
                session.reset(tiers::new_id("s"));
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
                        println!("{}", style.dim("· Routing each message again."));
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
            "/router" | "/conductor" => {
                let (role, model) = if cmd == "/conductor" {
                    ("conductor", arg)
                } else {
                    arg.split_once(char::is_whitespace)
                        .map(|(r, m)| (r, m.trim()))
                        .unwrap_or((arg, ""))
                };
                let changed = match role {
                    "" | "show" => {
                        crate::wizard::print_router(app);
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
                            style.warn("/router setup needs a terminal; run `omx init`.")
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
                                Ok(true) => {
                                    crate::wizard::print_router(app);
                                    true
                                }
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
                    let (c, ignored) = app.effective_config()?;
                    config = c;
                    (provider, mask, env) = runtime(app, &config);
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
        let sid = session.id.clone();
        let ctx = Ctx {
            provider: &provider as &dyn Provider,
            cooldowns: &cooldowns,
            config: &config,
            tools: ToolEnv {
                project: &project,
                omx_home: &home,
                autonomy: config.settings.autonomy,
                command_env: &env,
                command_timeout: config.settings.command_timeout,
                mask: &mask,
                session_id: &sid,
            },
            project_key: &project.key,
            task_id: None,
            retry_delay: RETRY_DELAY,
        };
        if let Err(e) = tiers::handle(&ctx, &mut app.store, &mut ui, &mut session, &line).await {
            println!("{}", style.red(&format!("Error: {e}")));
        }
    }
    Ok(())
}
