//! The tools models may call, and running one call (ports the tool part of
//! `main.run_turn`, `core/files.py`, `core/executor.py`, `core/autonomy.py`).
//!
//! Every command and file change passes [`autonomy::decide`] for the
//! project's level; what must be asked goes to the [`Ui`].

pub mod autonomy;
pub mod bash;
pub mod files;

use std::path::Path;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::config::Autonomy;
use crate::llm::{ToolCall, ToolSpec};
use crate::memory::{self, Scope, Source, Target, WriteInfo};
use crate::project::Project;
use crate::security::SecretMask;
use crate::store::Store;

pub use bash::ExecResult;
pub use files::Change;

pub const EXECUTE_BASH: &str = "execute_bash";
pub const WRITE_FILE: &str = "write_file";
pub const EDIT_FILE: &str = "edit_file";
pub const UPDATE_MEMORY: &str = "update_memory";
pub const OMX_STATS: &str = "omx_stats";
pub const OPEN_SPEC: &str = "openspec_workflow";
pub const KNOWN_TOOLS: [&str; 6] = [
    EXECUTE_BASH,
    WRITE_FILE,
    EDIT_FILE,
    UPDATE_MEMORY,
    OMX_STATS,
    OPEN_SPEC,
];

/// The tool definitions sent to the executor models.
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: EXECUTE_BASH.into(),
            description: "Run a bash command in the project folder and get its stdout, stderr and exit code. The \
                          user approves commands. Use it to read files, search, and run programs or tests; never to \
                          write files (use write_file or edit_file)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"command": {"type": "string", "description": "The bash command to run."}},
                "required": ["command"],
            }),
        },
        ToolSpec {
            name: WRITE_FILE.into(),
            description: "Create a file, or replace a whole file, in the project. Use it for new files and for \
                          small files you rewrite completely. To change part of an existing file, use edit_file \
                          instead: write_file can't cut a file to half its lines or less. Write special characters \
                          (—, ©, emoji) as themselves. The user approves each change. Never write files with shell \
                          here-docs or echo."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the project folder."},
                    "content": {"type": "string", "description": "The complete new content of the file."},
                },
                "required": ["path", "content"],
            }),
        },
        ToolSpec {
            name: EDIT_FILE.into(),
            description: "Change part of an existing file in the project: replace old_text with new_text. old_text \
                          must appear exactly once in the file, copied exactly (spaces, quotes, special characters); \
                          include a few surrounding lines to make it unique. To make several changes, call it once \
                          per change. Write special characters (—, ©, emoji) as themselves. The user approves each \
                          change."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the project folder."},
                    "old_text": {"type": "string", "description": "The exact text to replace (must appear once)."},
                    "new_text": {"type": "string", "description": "The text to put in its place."},
                },
                "required": ["path", "old_text", "new_text"],
            }),
        },
        ToolSpec {
            name: UPDATE_MEMORY.into(),
            description: "Save a new or changed preference, rule or fact to memory, so later chats know it. \
                          personal: about the user; professional: how they work in general; project: about this \
                          project. Write one short note. Memory is already in your instructions: don't call this \
                          to read it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "enum": ["personal", "professional", "project"]},
                    "content": {"type": "string", "description": "The note to add."},
                },
                "required": ["scope", "content"],
            }),
        },
        ToolSpec {
            name: OMX_STATS.into(),
            description: "Read omx's own numbers: model calls and cost per day, cost by model, what the same work \
                          would have cost all on the Complex model (savings), how requests were routed and \
                          escalated, and routing benchmark runs. Only reads; never asks the user. Use it when the \
                          user asks about their usage, cost, savings, routing or benchmarks, then answer (with a \
                          chart block when it helps)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "days": {"type": "integer", "description": "How many days back, 1 to 365 (default 30)."},
                    "project": {"type": "boolean", "description": "Only this project (default: all projects)."},
                },
            }),
        },
        ToolSpec {
            name: OPEN_SPEC.into(),
            description: "Announce an OpenSpec action and read live project workflow instructions. Always use it before proposing, planning, applying, verifying or archiving an OpenSpec change.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["new", "plan", "apply", "verify", "archive"]},
                    "change": {"type": "string", "description": "OpenSpec change ID, omit if uniquely implied."},
                    "artifact": {"type": "string", "description": "Optional artifact ID for plan instructions."}
                },
                "required": ["action"]
            }),
        },
    ]
}

/// Something the user is asked to approve.
#[derive(Debug, Clone, Copy)]
pub enum Ask<'a> {
    Command {
        command: &'a str,
        why: &'a str,
        outside: &'a [String],
    },
    File {
        change: &'a Change,
        why: &'a str,
    },
}

/// The user's answer to an [`Ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Approve,
    /// Declined, with the user's reason ("" = none).
    Reject(String),
}

/// What happened while a turn runs, for the UI to show.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Answer text, as it streams.
    Text(String),
    /// Reasoning text, as it streams.
    Reasoning(String),
    /// The model started a tool call (name only; arguments are still streaming).
    ToolStarted(String),
    /// Executor model-call iteration, cumulative across the task.
    ModelStep {
        number: u32,
        model: String,
        cost: f64,
        unpriced: bool,
    },
    /// A command is about to run (after approval, or allowed by the level).
    Command(String),
    CommandDone(ExecResult),
    /// A file change was written: its label and diff.
    FileChanged {
        label: String,
        diff: String,
    },
    /// A tool call failed or was declined: the text the model gets.
    ToolError(String),
    MemorySaved(Scope),
    /// A line from omx itself (routing, escalation, warnings).
    Note(String),
    Announcement(String),
    /// Transient routing status. Elapsed time is measured across classifier attempts.
    RoutingProgress {
        model: String,
        elapsed_ms: u64,
    },
    RoutingFinished,
    /// The turn's answer is complete (one per model call that ended in text).
    Done,
    /// A message the user sent this agent while it worked, now read.
    MessageRead(String),
}

/// What a stuck or failing request should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitChoice {
    /// Run this many more steps on the same model.
    More(u32),
    Escalate,
    Stop,
}

/// One paused executor with its current allocation and recorded usage.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepLimit {
    pub model: String,
    pub allocation: u32,
    pub total_steps: u32,
    pub cost: f64,
    pub unpriced: bool,
    pub alternative: Option<String>,
}

/// The chat UI behind a turn: shows events, answers approvals and the
/// escalation questions.
#[async_trait]
pub trait Ui: Send {
    fn event(&mut self, e: Event);
    async fn approve(&mut self, ask: Ask<'_>) -> Answer;
    async fn step_limit(&mut self, limit: StepLimit) -> LimitChoice;
    /// Move the request from `model` to the costlier `alt`? `why` says what went wrong.
    async fn allow_costlier(&mut self, model: &str, why: &str, alt: &str) -> bool;
    /// Messages the user sent while the request runs (a background agent
    /// told `@n …`), taken once each. They go to the model before its next
    /// call.
    fn inbox(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// What a tool call runs with.
pub struct ToolEnv<'a> {
    pub project: &'a Project,
    pub omx_home: &'a Path,
    pub autonomy: Autonomy,
    /// Commands that only read go ahead without asking (settings.auto_read).
    pub auto_read: bool,
    /// A reviewing agent of a pair: it may only run commands that read
    /// (see [`autonomy::is_read_only`]); every other tool is refused.
    pub read_only: bool,
    /// Environment for commands (see [`bash::command_env`]).
    pub command_env: &'a [(String, String)],
    pub command_timeout: u32,
    pub mask: &'a SecretMask,
    pub session_id: &'a str,
}

/// What the model is told after a Reject: with the user's reason it is to
/// follow it; without one, not to try the same again unless asked.
pub fn declined_note(what: &str, reason: &str) -> String {
    if reason.is_empty() {
        format!(
            "The user declined {what}. Don't run it again unless the user asks you to; briefly say what you intended \
             and ask how they'd like to proceed."
        )
    } else {
        format!(
            "The user declined {what} and said: \"{reason}\". Follow that: don't repeat the same thing; if it says what \
             to do instead, do it (it will be shown for approval again)."
        )
    }
}

fn arg<'v>(args: &'v Value, key: &str) -> Option<&'v str> {
    args.get(key).and_then(Value::as_str)
}

/// Run one tool call; returns the tool message content for the model.
pub async fn dispatch(
    env: &ToolEnv<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    call: &ToolCall,
) -> String {
    let args = call.args().unwrap_or(Value::Null);
    if env.read_only && call.name != EXECUTE_BASH {
        let note = READ_ONLY_NOTE.to_string();
        ui.event(Event::ToolError(note.clone()));
        return note;
    }
    match call.name.as_str() {
        EXECUTE_BASH => run_command(env, ui, arg(&args, "command").unwrap_or("")).await,
        WRITE_FILE | EDIT_FILE => {
            let path = arg(&args, "path").unwrap_or("");
            let prepared = if call.name == WRITE_FILE {
                match arg(&args, "content") {
                    Some(content) => files::prepare_write(
                        &env.project.root,
                        env.omx_home,
                        env.mask,
                        path,
                        content,
                    ),
                    None => Err(files::FileError("content must be a string.".into())),
                }
            } else {
                match (arg(&args, "old_text"), arg(&args, "new_text")) {
                    (Some(old), Some(new)) => files::prepare_edit(
                        &env.project.root,
                        env.omx_home,
                        env.mask,
                        path,
                        old,
                        new,
                    ),
                    _ => Err(files::FileError(
                        "old_text and new_text must be strings.".into(),
                    )),
                }
            };
            match prepared {
                Ok(change) => change_file(env, ui, change).await,
                Err(e) => {
                    let out = json!({"ok": false, "error": e.0}).to_string();
                    ui.event(Event::ToolError(e.0));
                    out
                }
            }
        }
        OMX_STATS => omx_stats(env, store, ui, &args),
        OPEN_SPEC => {
            crate::spec::inspect(
                env,
                ui,
                arg(&args, "action").unwrap_or(""),
                arg(&args, "change").unwrap_or(""),
                arg(&args, "artifact"),
            )
            .await
        }
        UPDATE_MEMORY => save_memory(
            env,
            store,
            ui,
            arg(&args, "scope").unwrap_or(""),
            arg(&args, "content").unwrap_or(""),
        ),
        other => format!(
            "Error: no tool named '{other}' exists. Answer directly using the CURRENT PROJECT CONTEXT."
        ),
    }
}

/// omx's usage, routing and benchmark numbers (see [`crate::report`]), as
/// compact JSON for the model. Reads only, so it never asks.
fn omx_stats(env: &ToolEnv<'_>, store: &Store, ui: &mut dyn Ui, args: &Value) -> String {
    let days = args
        .get("days")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 365) as u32;
    let project = args
        .get("project")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // the config gives the prices that savings need; without one there are
    // no prices, and the numbers say so (cost null)
    let config = crate::config::Loaded::load(crate::paths::Paths::new(env.omx_home))
        .ok()
        .and_then(|l| l.config.with_project(&env.project.root).ok())
        .map(|(c, _)| c)
        .unwrap_or_default();
    let key = project.then_some(env.project.key.as_str());
    ui.event(Event::Note(format!(
        "Reading omx's numbers: the last {days} days{}",
        if project { ", this project" } else { "" }
    )));
    match crate::report::build(store, &config, key, days, crate::store::now()) {
        Ok(mut r) => {
            // the latest runs are enough to talk about
            let keep = r.bench_runs.len().saturating_sub(20);
            r.bench_runs.drain(..keep);
            let mut v = serde_json::to_value(&r).unwrap_or(Value::Null);
            v["complex_model"] = json!(config.routing.complex);
            v["note"] = json!(
                "Money is in US dollars. spent/reference: the calls whose prices are known, and what they would \
                 have cost on complex_model. A model without a price adds calls but no cost."
            );
            v.to_string()
        }
        Err(e) => {
            let note = format!("omx's numbers couldn't be read: {e}");
            ui.event(Event::ToolError(note.clone()));
            note
        }
    }
}

/// What a reviewing agent is told when it tries to change something.
pub const READ_ONLY_NOTE: &str = "You are reviewing: another agent makes the changes. Only commands that read \
     (ls, cat, grep, find, sed -n, git status/diff/log…) inside the project are allowed. Put what you would \
     change in your report instead.";

async fn run_command(env: &ToolEnv<'_>, ui: &mut dyn Ui, command: &str) -> String {
    let outside = autonomy::paths_outside_scope(command, &env.project.root);
    if env.read_only && !(outside.is_empty() && autonomy::is_read_only(command)) {
        let note = READ_ONLY_NOTE.to_string();
        ui.event(Event::ToolError(note.clone()));
        return note;
    }
    let (ask, why) = autonomy::decide(env.autonomy, autonomy::Action::Command, command, &outside);
    let reads = env.auto_read && outside.is_empty() && autonomy::is_read_only(command);
    if ask
        && !reads
        && let Answer::Reject(reason) = ui
            .approve(Ask::Command {
                command,
                why: &why,
                outside: &outside,
            })
            .await
    {
        let note = declined_note("to run this command", &reason);
        ui.event(Event::ToolError(note.clone()));
        return note;
    }
    ui.event(Event::Command(command.to_string()));
    let result = bash::run(
        command,
        &env.project.root,
        env.command_env,
        env.command_timeout,
        env.mask,
    )
    .await;
    let out = result.to_json();
    ui.event(Event::CommandDone(result));
    out
}

async fn change_file(env: &ToolEnv<'_>, ui: &mut dyn Ui, change: Change) -> String {
    let action = if change.op == files::Op::Replace {
        autonomy::Action::Rewrite
    } else {
        autonomy::Action::File
    };
    let (ask, why) = autonomy::decide(env.autonomy, action, "", &[]);
    if ask
        && let Answer::Reject(reason) = ui
            .approve(Ask::File {
                change: &change,
                why: &why,
            })
            .await
    {
        let note = declined_note(&format!("this change to {}", change.path), &reason);
        ui.event(Event::ToolError(note.clone()));
        return note;
    }
    match files::apply(&change) {
        Ok(summary) => {
            ui.event(Event::FileChanged {
                label: change.describe(),
                diff: change.diff.clone(),
            });
            json!({"ok": true, "result": summary}).to_string()
        }
        Err(e) => {
            ui.event(Event::ToolError(e.0.clone()));
            json!({"ok": false, "error": e.0}).to_string()
        }
    }
}

fn save_memory(
    env: &ToolEnv<'_>,
    store: &mut Store,
    ui: &mut dyn Ui,
    scope: &str,
    content: &str,
) -> String {
    let Some(scope) = Scope::parse(scope) else {
        return format!("Error: scope must be personal, professional or project, not '{scope}'.");
    };
    if content.trim().is_empty() {
        return "Error: content is empty; nothing was saved.".into();
    }
    let target = match scope {
        Scope::Project => Target::project(&env.project.key),
        s => match Target::of(s, None) {
            Ok(t) => t,
            Err(e) => return format!("Error: {e}"),
        },
    };
    // A key the model saw hidden is never written into memory
    let note = env.mask.mask_str(content);
    let info = WriteInfo {
        summary: "saved by the model",
        session_id: Some(env.session_id),
        cost: None,
    };
    match memory::append(store, &target, &note, Source::Model, &info) {
        Ok(_) => {
            ui.event(Event::MemorySaved(scope));
            format!("Saved to {} memory.", scope.as_str())
        }
        Err(e) => {
            ui.event(Event::ToolError(e.to_string()));
            format!("Error: {e}")
        }
    }
}

/// A tool call the model printed as text (`{"name": ..., "arguments": {...}}`),
/// possibly in a code fence.
pub fn parse_text_tool_call(text: &str) -> Option<ToolCall> {
    let raw = text.trim();
    let raw = if raw.starts_with("```") {
        raw.trim_matches('`').trim_start_matches("json").trim()
    } else {
        raw
    };
    let (start, end) = (raw.find('{')?, raw.rfind('}')?);
    if end < start {
        return None;
    }
    let data: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let name = data.get("name")?;
    let name = match name {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let args = data
        .get("arguments")
        .or_else(|| data.get("parameters"))
        .cloned()
        .unwrap_or(json!({}));
    let arguments = match args {
        Value::String(s) => s,
        other => other.to_string(),
    };
    Some(ToolCall {
        id: "call_text_0".into(),
        name,
        arguments,
        thought_signatures: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_tool_calls() {
        let c = parse_text_tool_call(r#"{"name": "execute_bash", "arguments": {"command": "ls"}}"#)
            .unwrap();
        assert_eq!(
            (c.name.as_str(), c.arguments.as_str()),
            ("execute_bash", r#"{"command":"ls"}"#)
        );
        let c = parse_text_tool_call("```json\n{\"name\": \"x\", \"parameters\": \"{}\"}\n```")
            .unwrap();
        assert_eq!((c.name.as_str(), c.arguments.as_str()), ("x", "{}"));
        assert!(parse_text_tool_call("Hello there").is_none());
        assert!(parse_text_tool_call(r#"{"complexity": "simple"}"#).is_none());
        assert!(parse_text_tool_call("} {").is_none());
    }

    #[test]
    fn declined_notes() {
        assert!(declined_note("to run this command", "").contains("Don't run it again"));
        assert!(declined_note("to run this command", "use pnpm").contains("said: \"use pnpm\""));
    }

    struct Quiet(Vec<Event>);

    #[async_trait]
    impl Ui for Quiet {
        fn event(&mut self, e: Event) {
            self.0.push(e);
        }
        async fn approve(&mut self, _: Ask<'_>) -> Answer {
            panic!("omx_stats must not ask");
        }
        async fn step_limit(&mut self, _: StepLimit) -> LimitChoice {
            LimitChoice::Stop
        }
        async fn allow_costlier(&mut self, _: &str, _: &str, _: &str) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn omx_stats_reads_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::detect(dir.path());
        let mask = SecretMask::default();
        let env = ToolEnv {
            project: &project,
            omx_home: dir.path(),
            autonomy: Autonomy::Supervised,
            auto_read: false,
            read_only: false,
            command_env: &[],
            command_timeout: 10,
            mask: &mask,
            session_id: "s",
        };
        let mut store = Store::open_in_memory().unwrap();
        let mut ui = Quiet(Vec::new());
        let call = ToolCall {
            id: "1".into(),
            name: OMX_STATS.into(),
            arguments: r#"{"days": 7, "project": true}"#.into(),
            thought_signatures: vec![],
        };
        let out = dispatch(&env, &mut store, &mut ui, &call).await;
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["days"], 7);
        assert_eq!(v["daily"].as_array().unwrap().len(), 7);
        assert!(v["note"].as_str().unwrap().contains("dollars"));
        assert!(matches!(&ui.0[0], Event::Note(n) if n.contains("7 days, this project")));
    }

    #[test]
    fn specs_cover_the_known_tools() {
        let names: Vec<String> = specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, KNOWN_TOOLS);
    }
}
