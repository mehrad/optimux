//! End to end with the mock provider: routing, tools, escalation, usage and
//! the tasks table.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use omx_core::agent::Ctx;
use omx_core::config::{Config, Routing, Thinking};
use omx_core::llm::LlmError;
use omx_core::llm::mock::MockProvider;
use omx_core::project::Project;
use omx_core::providers::Cooldowns;
use omx_core::router::Tier;
use omx_core::security::SecretMask;
use omx_core::store::Store;
use omx_core::tiers::{self, Session};
use omx_core::tools::{Answer, Ask, Event, LimitChoice, ToolEnv, Ui, bash};
use omx_core::usage;
use serde_json::json;

const CONDUCTOR: &str = "openai/gpt-4o-mini";
const SIMPLE: &str = "anthropic/claude-haiku-4-5";
const COMPLEX: &str = "anthropic/claude-sonnet-4-5";

/// Approves everything (or nothing) and records what it was shown and asked.
#[derive(Default)]
struct TestUi {
    approve: bool,
    allow_costlier: bool,
    limit_choice: Option<LimitChoice>,
    events: Vec<Event>,
    asks: Vec<String>,
    costlier_asks: Vec<String>,
}

#[async_trait]
impl Ui for TestUi {
    fn event(&mut self, e: Event) {
        self.events.push(e);
    }
    async fn approve(&mut self, ask: Ask<'_>) -> Answer {
        self.asks.push(match ask {
            Ask::Command { command, .. } => command.to_string(),
            Ask::File { change, .. } => change.describe(),
        });
        if self.approve {
            Answer::Approve
        } else {
            Answer::Reject(String::new())
        }
    }
    async fn step_limit(&mut self, _model: &str, _steps: u32, _alt: &str) -> LimitChoice {
        self.limit_choice.unwrap_or(LimitChoice::Stop)
    }
    async fn allow_costlier(&mut self, model: &str, why: &str, alt: &str) -> bool {
        self.costlier_asks.push(format!("{model} -> {alt}: {why}"));
        self.allow_costlier
    }
}

impl TestUi {
    fn notes(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Note(n) => Some(n.clone()),
                _ => None,
            })
            .collect()
    }
}

fn config(conductor: &str) -> Config {
    Config {
        routing: Routing {
            conductor: conductor.into(),
            simple: SIMPLE.into(),
            complex: COMPLEX.into(),
        },
        ..Default::default()
    }
}

struct World {
    _dir: tempfile::TempDir,
    project: Project,
    home: std::path::PathBuf,
    env: Vec<(String, String)>,
    mask: SecretMask,
    cooldowns: Cooldowns,
}

fn world() -> (World, Store) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let home = dir.path().join(".omx");
    let config = Config::default();
    let w = World {
        project: Project::at(root.canonicalize().unwrap(), false),
        home,
        env: bash::command_env(&config.settings, &[], std::env::vars()),
        mask: SecretMask::default(),
        cooldowns: Cooldowns::new(),
        _dir: dir,
    };
    (w, Store::open_in_memory().unwrap())
}

fn ctx<'a>(w: &'a World, provider: &'a MockProvider, config: &'a Config) -> Ctx<'a> {
    Ctx {
        provider,
        cooldowns: &w.cooldowns,
        config,
        tools: ToolEnv {
            project: &w.project,
            omx_home: &w.home,
            autonomy: config.settings.autonomy,
            auto_read: config.settings.auto_read,
            read_only: false,
            command_env: &w.env,
            command_timeout: 10,
            mask: &w.mask,
            session_id: "s1",
        },
        project_key: &w.project.key,
        task_id: None,
        retry_delay: Duration::from_millis(1),
    }
}

fn task(store: &Store, id: &str) -> (String, String, i64, Option<String>, String, i64) {
    store
        .conn()
        .query_row(
            "SELECT tier, model, escalated, escalation_reason, outcome, calls FROM tasks WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap()
}

fn exists(p: &Path) -> bool {
    p.exists()
}

#[tokio::test]
async fn a_stuck_simple_model_escalates_to_complex_and_finishes() {
    let (w, mut store) = world();
    let cfg = config(CONDUCTOR);
    let p = MockProvider::new();
    p.text(CONDUCTOR, r#"{"complexity": "simple"}"#);
    p.tool_call(
        SIMPLE,
        "c1",
        "execute_bash",
        json!({"command": "echo hello > out.txt"}),
    );
    p.tool_call(
        SIMPLE,
        "c2",
        "execute_bash",
        json!({"command": "echo hello > out.txt"}),
    );
    p.text(COMPLEX, "Done: out.txt says hello.");
    let mut ui = TestUi {
        approve: true,
        allow_costlier: true,
        ..Default::default()
    };
    let mut session = Session::new("s1");

    let c = ctx(&w, &p, &cfg);
    let id = tiers::handle(
        &c,
        &mut store,
        &mut ui,
        &mut session,
        "write hello to out.txt",
    )
    .await
    .unwrap()
    .unwrap();

    assert!(exists(&w.project.root.join("out.txt")));
    assert_eq!(
        ui.asks,
        ["echo hello > out.txt"],
        "supervised: the command was asked once"
    );
    assert_eq!(
        ui.costlier_asks.len(),
        1,
        "confirm_auto_escalate asks before Complex"
    );
    assert!(ui.costlier_asks[0].contains("model repeated the same tool call"));
    let notes = ui.notes();
    assert!(
        notes
            .iter()
            .any(|n| n == &format!("Routed to: {SIMPLE} (simple)")),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.starts_with(&format!("Escalated to {COMPLEX}"))),
        "{notes:?}"
    );
    assert_eq!((p.remaining(SIMPLE), p.remaining(COMPLEX)), (0, 0));
    // the Complex model continued from the Simple model's work
    let last = p.calls().last().unwrap().clone();
    assert_eq!(last.model, COMPLEX);
    assert!(
        last.messages
            .iter()
            .any(|m| m.content.contains("\"exit_code\":0"))
    );

    // the chat stays on Complex; history kept, without the system prompt
    assert_eq!(session.tier, Some(Tier::Complex));
    assert!(session.last_turn_ok);
    assert_eq!(
        session.history.first().unwrap().content,
        "write hello to out.txt"
    );
    assert_eq!(
        session.history.last().unwrap().content,
        "Done: out.txt says hello."
    );

    // usage: conductor, simple x2, complex; the stuck calls are pure overhead
    let rows = usage::read_entries(&store, None, 0.0).unwrap();
    let roles: Vec<&str> = rows.iter().map(|e| e.role.as_str()).collect();
    assert_eq!(roles, ["conductor", "simple", "simple", "complex"]);
    assert!(
        rows.iter()
            .all(|e| e.task_id.as_deref() == Some(id.as_str()))
    );
    assert_eq!(rows[0].ref_cost, Some(0.0));
    assert_eq!(rows[1].ref_cost, Some(0.0));
    assert_eq!(rows[2].ref_cost, Some(0.0));
    assert!(rows[3].cost.unwrap() > 0.0 && rows[3].ref_cost == rows[3].cost);

    let (tier, model, escalated, reason, outcome, calls) = task(&store, &id);
    assert_eq!(
        (
            tier.as_str(),
            model.as_str(),
            escalated,
            outcome.as_str(),
            calls
        ),
        ("complex", COMPLEX, 1, "ok", 4)
    );
    assert_eq!(reason.as_deref(), Some("model repeated the same tool call"));
}

#[tokio::test]
async fn declining_the_escalation_keeps_the_chat_on_simple() {
    let (w, mut store) = world();
    let cfg = config("off");
    let p = MockProvider::new();
    p.tool_call(SIMPLE, "c1", "execute_bash", json!({"command": "ls"}));
    p.tool_call(SIMPLE, "c2", "execute_bash", json!({"command": "ls"}));
    let mut ui = TestUi {
        approve: true,
        allow_costlier: false,
        ..Default::default()
    };
    let mut session = Session::new("s1");
    let c = ctx(&w, &p, &cfg);
    let id = tiers::handle(&c, &mut store, &mut ui, &mut session, "list")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.calls_to(COMPLEX), 0);
    assert_eq!(session.tier, Some(Tier::Simple));
    assert!(!session.last_turn_ok);
    let (_, _, escalated, _, outcome, _) = task(&store, &id);
    assert_eq!((escalated, outcome.as_str()), (0, "stuck"));
}

#[tokio::test]
async fn a_provider_error_falls_back_from_complex_to_simple_and_is_not_sticky() {
    let (w, mut store) = world();
    let cfg = config("off");
    let p = MockProvider::new();
    p.error(
        COMPLEX,
        LlmError::new("credit balance is too low").with_status(400),
    );
    p.text(SIMPLE, "Here you go.");
    let mut ui = TestUi {
        approve: true,
        ..Default::default()
    };
    let mut session = Session::new("s1");
    let c = ctx(&w, &p, &cfg);
    let id = tiers::handle(
        &c,
        &mut store,
        &mut ui,
        &mut session,
        "/complex explain this",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        ui.costlier_asks.is_empty(),
        "falling back to the cheaper model doesn't ask"
    );
    assert!(
        ui.notes()
            .iter()
            .any(|n| n.starts_with(&format!("Fell back to {SIMPLE}"))),
        "{:?}",
        ui.notes()
    );
    assert_eq!(
        session.tier,
        Some(Tier::Complex),
        "pinned, and a provider fallback isn't sticky"
    );
    let (tier, _, escalated, _, outcome, _) = task(&store, &id);
    assert_eq!(
        (tier.as_str(), escalated, outcome.as_str()),
        ("simple", 0, "ok")
    );
}

#[tokio::test]
async fn the_conductor_moves_down_only_after_a_finished_turn() {
    let (w, mut store) = world();
    let cfg = config(CONDUCTOR);
    let p = MockProvider::new();
    let mut session = Session::new("s1");
    let mut ui = TestUi {
        approve: true,
        limit_choice: Some(LimitChoice::Stop),
        ..Default::default()
    };
    // 1: complex, but it runs out of steps
    p.text(CONDUCTOR, r#"{"complexity": "complex"}"#);
    for i in 0..25 {
        p.tool_call(
            COMPLEX,
            &format!("c{i}"),
            "execute_bash",
            json!({"command": format!("echo {i}")}),
        );
    }
    let c = ctx(&w, &p, &cfg);
    tiers::handle(&c, &mut store, &mut ui, &mut session, "big refactor")
        .await
        .unwrap();
    assert_eq!(session.tier, Some(Tier::Complex));
    assert!(!session.last_turn_ok);
    // 2: the Conductor says simple, but the last turn didn't finish: stays on Complex
    p.text(CONDUCTOR, r#"{"complexity": "simple"}"#);
    p.text(COMPLEX, "Finished the refactor.");
    tiers::handle(&c, &mut store, &mut ui, &mut session, "go on")
        .await
        .unwrap();
    assert_eq!(p.remaining(COMPLEX), 0);
    assert!(session.last_turn_ok);
    // 3: now it may move down
    p.text(CONDUCTOR, r#"{"complexity": "simple"}"#);
    p.text(SIMPLE, "Hi!");
    tiers::handle(&c, &mut store, &mut ui, &mut session, "thanks")
        .await
        .unwrap();
    assert_eq!(session.tier, Some(Tier::Simple));
}

#[tokio::test]
async fn a_text_printed_tool_call_is_run_and_a_declined_command_is_not() {
    let (w, mut store) = world();
    let cfg = config("off");
    let p = MockProvider::new();
    p.text(
        SIMPLE,
        r#"{"name": "execute_bash", "arguments": {"command": "touch made.txt"}}"#,
    );
    p.text(SIMPLE, "I couldn't run it.");
    let mut ui = TestUi {
        approve: false,
        ..Default::default()
    };
    let mut session = Session::new("s1");
    let c = ctx(&w, &p, &cfg);
    tiers::handle(&c, &mut store, &mut ui, &mut session, "make a file")
        .await
        .unwrap();
    assert_eq!(ui.asks, ["touch made.txt"]);
    assert!(!exists(&w.project.root.join("made.txt")));
    let second = &p.calls()[1];
    assert!(
        second
            .messages
            .iter()
            .any(|m| m.content.contains("The user declined to run this command"))
    );
}

#[tokio::test]
async fn files_and_memory_tools() {
    let (w, mut store) = world();
    let cfg = config("off");
    let p = MockProvider::new();
    p.tool_call(
        SIMPLE,
        "c1",
        "write_file",
        json!({"path": "src/a.txt", "content": "one\n"}),
    );
    p.tool_call(
        SIMPLE,
        "c2",
        "update_memory",
        json!({"scope": "project", "content": "- Uses tabs."}),
    );
    p.text(SIMPLE, "Saved.");
    let mut ui = TestUi {
        approve: true,
        ..Default::default()
    };
    let mut session = Session::new("s1");
    let c = ctx(&w, &p, &cfg);
    tiers::handle(&c, &mut store, &mut ui, &mut session, "do it")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(w.project.root.join("src/a.txt")).unwrap(),
        "one\n"
    );
    assert_eq!(ui.asks, ["✎ create src/a.txt (1 lines)"]);
    let mem =
        omx_core::memory::read(&store, &omx_core::memory::Target::project(&w.project.key)).unwrap();
    assert!(mem.ends_with("- Uses tabs.\n"));
}

#[tokio::test]
async fn ultrathink_goes_to_complex_without_the_conductor_and_thinks_hard() {
    let (w, mut store) = world();
    let mut cfg = config(CONDUCTOR);
    cfg.models.entry(COMPLEX.into()).or_default();
    let p = MockProvider::new();
    let mut session = Session::new("s1");
    let mut ui = TestUi::default();
    p.text(COMPLEX, "Thought hard.");
    let c = ctx(&w, &p, &cfg);
    tiers::handle(
        &c,
        &mut store,
        &mut ui,
        &mut session,
        "Ultrathink: is this right?",
    )
    .await
    .unwrap();
    assert_eq!(p.calls_to(CONDUCTOR), 0);
    let calls = p.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].options.thinking, Some(Thinking::High));
    assert_eq!(session.tier, Some(Tier::Complex));
    assert!(
        ui.notes().iter().any(|n| n.contains(
            "ultrathink: anthropic/claude-sonnet-4-5 (complex), thinking at the highest level"
        )),
        "{:?}",
        ui.notes()
    );

    // a chat pinned to Simple stays pinned; only this message goes to Complex
    let mut pinned = Session::new("s2");
    tiers::handle(&c, &mut store, &mut ui, &mut pinned, "/simple")
        .await
        .unwrap();
    p.text(COMPLEX, "Hard answer.");
    tiers::handle(&c, &mut store, &mut ui, &mut pinned, "please ultrathink")
        .await
        .unwrap();
    assert_eq!(p.remaining(COMPLEX), 0);
    assert_eq!(pinned.tier, Some(Tier::Simple));
    assert!(pinned.pinned);
    // the configured level is left alone for other messages
    assert_eq!(cfg.thinking_for(COMPLEX), Thinking::Default);
}

#[test]
fn ultrathink_is_a_word_and_only_known_models_think_harder() {
    assert!(tiers::wants_ultrathink("ULTRATHINK it's important"));
    assert!(tiers::wants_ultrathink("ok, ultrathink."));
    assert!(!tiers::wants_ultrathink("ultrathinking about it"));
    use omx_core::router::can_think_harder;
    for m in [
        "openai/gpt-5.6",
        "openai/o3",
        "anthropic/claude-opus-5-5",
        "anthropic/claude-haiku-4-5",
        "anthropic/claude-3-7-sonnet-latest",
        "gemini/gemini-3.1-pro-preview",
        "gemini/gemini-2.5-flash",
    ] {
        assert!(can_think_harder(m), "{m}");
    }
    for m in [
        "openai/gpt-4o",
        "anthropic/claude-3-5-haiku-latest",
        "gemini/gemma-3-27b-it",
        "gemini/gemini-2.0-flash",
        "deepseek/deepseek-chat",
        "ollama/qwen3",
    ] {
        assert!(!can_think_harder(m), "{m}");
    }
}

#[tokio::test]
async fn the_conductor_flags_a_split_and_the_planner_makes_the_parts() {
    use omx_core::team::{self, Team};
    let (w, mut store) = world();
    let config = config(CONDUCTOR);
    let p = MockProvider::new();
    p.text(CONDUCTOR, r#"{"complexity": "complex", "team": "split"}"#);
    p.text(
        COMPLEX,
        r#"{"parts": [
            {"title": "tests", "task": "Add tests for a.rs", "tier": "simple", "files": ["a.rs"]},
            {"title": "docs", "task": "Document b in README.md", "tier": "complex", "files": ["README.md"]}
        ]}"#,
    );
    let c = ctx(&w, &p, &config);
    let mut ui = TestUi::default();
    let mut session = Session::new("s1");
    session
        .history
        .push(omx_core::llm::Message::user("we talked about a.rs"));
    let ask = "add tests for a.rs and document b";
    let mut b = tiers::begin(&c, &mut store, &mut ui, &mut session, ask)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.team, Team::Split);
    let context = team::context(&session.history, "");
    let parts = tiers::plan_split(&c, &mut store, &mut b, ask, &context)
        .await
        .unwrap();
    assert_eq!(parts.len(), 2);
    // the planner is the complex model and sees the task and the chat
    let call = p.calls().last().unwrap().clone();
    assert_eq!(call.model, COMPLEX);
    assert!(call.messages[1].content.contains(ask));
    assert!(call.messages[1].content.contains("we talked about a.rs"));
    // the routed request becomes the first part; the others get new tasks
    b.reassign(&parts[0].task, parts[0].tier, &config.routing);
    assert_eq!(
        (b.role(), b.model(), b.message()),
        ("simple", SIMPLE, "Add tests for a.rs")
    );
    let second =
        tiers::begin_tier(&c, &mut store, &session, &parts[1].task, parts[1].tier).unwrap();
    assert_eq!((second.role(), second.model()), ("complex", COMPLEX));
    assert_ne!(second.task_id(), b.task_id());
    // the planner's call is metered under its own role
    let rows = usage::read_entries(&store, None, 0.0).unwrap();
    let roles: Vec<&str> = rows.iter().map(|e| e.role.as_str()).collect();
    assert_eq!(roles, ["conductor", "planner"]);
}

#[tokio::test]
async fn no_team_without_the_conductors_word_or_a_usable_plan() {
    use omx_core::team::Team;
    let (w, mut store) = world();
    let config = config(CONDUCTOR);
    let p = MockProvider::new();
    let c = ctx(&w, &p, &config);
    let mut ui = TestUi::default();
    // the Conductor asks for a pair
    p.text(CONDUCTOR, r#"{"complexity": "complex", "team": "pair"}"#);
    let mut session = Session::new("s1");
    let b = tiers::begin(&c, &mut store, &mut ui, &mut session, "rework auth")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.team, Team::Pair);
    // an answer that isn't JSON: one agent
    p.text(CONDUCTOR, "split it, I'd say");
    let mut session = Session::new("s2");
    let b = tiers::begin(&c, &mut store, &mut ui, &mut session, "x")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.team, Team::Solo);
    // ultrathink skips the Conductor: one agent
    let mut session = Session::new("s3");
    let mut b = tiers::begin(&c, &mut store, &mut ui, &mut session, "ultrathink x")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.team, Team::Solo);
    // a plan with nothing to split says why
    p.text(COMPLEX, r#"{"parts": []}"#);
    let why = tiers::plan_split(&c, &mut store, &mut b, "x", "")
        .await
        .unwrap_err();
    assert!(why.contains("no independent parts"), "{why}");
}
