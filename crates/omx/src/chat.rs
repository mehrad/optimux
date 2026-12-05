//! `omx`: the chat in the current project. A plain streaming line UI for
//! now (ratatui comes later).
//!
//! In-chat commands: /simple, /complex (pin the tier, optionally with a
//! message), /model <id> | auto, /router (change the router's models),
//! /conductor, /new, /cost, /memory, /help, /exit.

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

const HELP: &str = "\
/simple [msg]   pin the cheap model for this chat      /complex [msg]  pin the strong model
/model <id>     send every message to one model        /model auto     route again
/new            start a new chat                       /cost           what this chat and project cost
/memory         show the memory sent to the model      /exit           leave (Ctrl-D works too)

Router (saved for every chat):
/router                       show the Conductor, Simple and Complex models
/router conductor [model]     change one role: a menu, or the model id given
/router simple [model]        (e.g. /router simple openai/gpt-5-mini)
/router complex [model]
/conductor [model|off]        the same as /router conductor
/router setup                 pick all three again";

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
    let mut s = format!(
        "{label}: ${cost:.4} over {} calls, {tokens} tokens",
        entries.len()
    );
    if unknown > 0 {
        s.push_str(&format!(" ({unknown} without a known price)"));
    }
    s
}

pub async fn run(app: &mut App) -> Result<()> {
    crate::setup::ensure_setup(app)?;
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
    loop {
        let Some(line) = ui.ask(&style.bold("> ")) else {
            println!();
            break;
        };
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
                println!("{HELP}");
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
                let s = usage::savings(&config, &all);
                if s.total.calls > 0 {
                    println!(
                        "Saved vs. {} for everything: ${:.4}",
                        config.routing.complex,
                        s.total.saved()
                    );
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
