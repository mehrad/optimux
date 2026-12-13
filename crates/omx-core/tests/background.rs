//! Background agents with the mock provider: the chat picks the tier, the
//! agent runs on its own connection, asks through the channel and reports.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use omx_core::agent::Ctx;
use omx_core::background::{self, AgentEnv, AgentMsg, OwnedAsk, Question, Reply, Report};
use omx_core::config::{AgentProfile, Config, Routing};
use omx_core::llm::mock::MockProvider;
use omx_core::project::Project;
use omx_core::providers::Cooldowns;
use omx_core::security::SecretMask;
use omx_core::store::Store;
use omx_core::tiers::{self, Session};
use omx_core::tools::{Answer, Ask, Event, LimitChoice, ToolEnv, Ui, bash};
use serde_json::json;
use tokio::sync::mpsc;

const CONDUCTOR: &str = "openai/gpt-4o-mini";
const SIMPLE: &str = "anthropic/claude-haiku-4-5";
const COMPLEX: &str = "anthropic/claude-sonnet-4-5";

/// The chat's own UI while it asks the Conductor: no questions expected.
#[derive(Default)]
struct Quiet(Vec<Event>);

#[async_trait]
impl Ui for Quiet {
    fn event(&mut self, e: Event) {
        self.0.push(e);
    }
    async fn approve(&mut self, _: Ask<'_>) -> Answer {
        panic!("the chat side asks nothing")
    }
    async fn step_limit(&mut self, _: omx_core::tools::StepLimit) -> LimitChoice {
        LimitChoice::Stop
    }
    async fn allow_costlier(&mut self, _: &str, _: &str, _: &str) -> bool {
        false
    }
}

struct World {
    _dir: tempfile::TempDir,
    env: AgentEnv,
    provider: Arc<MockProvider>,
}

fn world(edit: impl FnOnce(&mut Config)) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let mut config = Config {
        routing: Routing {
            conductor: CONDUCTOR.into(),
            simple: SIMPLE.into(),
            complex: COMPLEX.into(),
        },
        ..Default::default()
    };
    edit(&mut config);
    let provider = Arc::new(MockProvider::new());
    let env = AgentEnv {
        provider: provider.clone(),
        cooldowns: Cooldowns::new(),
        command_env: bash::command_env(&config.settings, &[], std::env::vars()),
        config,
        project: Project::at(root.canonicalize().unwrap(), false),
        omx_home: dir.path().join(".omx"),
        mask: SecretMask::default(),
        db: dir.path().join(".omx/omx.db"),
        session_id: "s1".into(),
        retry_delay: Duration::from_millis(1),
    };
    World {
        _dir: dir,
        env,
        provider,
    }
}

fn ctx(env: &AgentEnv) -> Ctx<'_> {
    Ctx {
        provider: env.provider.as_ref(),
        cooldowns: &env.cooldowns,
        config: &env.config,
        tools: ToolEnv {
            project: &env.project,
            omx_home: &env.omx_home,
            autonomy: env.config.settings.autonomy,
            auto_read: env.config.settings.auto_read,
            read_only: false,
            command_env: &env.command_env,
            command_timeout: 10,
            mask: &env.mask,
            session_id: &env.session_id,
        },
        project_key: &env.project.key,
        task_id: None,
        retry_delay: env.retry_delay,
    }
}

/// Drain messages until agent `id` is done, answering every question with
/// `answer`. Returns the events, the questions and the report.
async fn run_until_done(
    rx: &mut mpsc::UnboundedReceiver<AgentMsg>,
    answer: impl Fn(&Question) -> Reply,
) -> (Vec<Event>, Vec<Question>, Report) {
    let mut events = Vec::new();
    let mut asked = Vec::new();
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the agent answers in time")
            .expect("the channel stays open");
        match msg {
            AgentMsg::Event(_, e) => events.push(e),
            AgentMsg::Ask(_, q, tx) => {
                tx.send(answer(&q)).unwrap();
                asked.push(q);
            }
            AgentMsg::Done(_, r) => return (events, asked, r),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_runs_in_the_background_asks_through_the_chat_and_reports() {
    let w = world(|_| {});
    let mut store = Store::open(&w.env.db).unwrap();
    let p = &w.provider;
    p.text(CONDUCTOR, r#"{"complexity": "complex"}"#);
    p.tool_call(
        COMPLEX,
        "c1",
        "execute_bash",
        json!({"command": "echo hi > out.txt"}),
    );
    p.text(COMPLEX, "Done: out.txt says hi.");

    let mut session = Session::new("s1");
    let c = ctx(&w.env);
    let begun = tiers::begin(
        &c,
        &mut store,
        &mut Quiet::default(),
        &mut session,
        "make out.txt",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!begun.chat);
    assert_eq!((begun.role(), begun.model()), ("complex", COMPLEX));
    let task_id = begun.task_id().to_string();

    let (tx, mut rx) = mpsc::unbounded_channel();
    background::spawn(
        w.env.clone(),
        1,
        session.clone(),
        begun,
        tx,
        mpsc::unbounded_channel().1,
    );
    let (events, asked, report) = run_until_done(&mut rx, |_| Reply::Answer(Answer::Approve)).await;

    assert_eq!(
        asked,
        [Question::Approve(OwnedAsk::Command {
            command: "echo hi > out.txt".into(),
            why: match &asked[0] {
                Question::Approve(OwnedAsk::Command { why, .. }) => why.clone(),
                _ => unreachable!(),
            },
            outside: vec![],
        })]
    );
    assert!(events.contains(&Event::Command("echo hi > out.txt".into())));
    assert!(w.env.project.root.join("out.txt").exists());
    assert_eq!(report.text, "Done: out.txt says hi.");
    assert_eq!(
        (report.outcome.as_str(), report.tier.as_str(), report.steps),
        ("ok", "complex", 2)
    );
    assert_eq!(report.task_id, task_id);
    // the task and its calls are in the chat's database, marked as an agent's
    let (kind, outcome, calls): (String, String, i64) = store
        .conn()
        .query_row(
            "SELECT kind, outcome, (SELECT COUNT(*) FROM usage WHERE task_id = ?1) FROM tasks WHERE id = ?1",
            [&task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((kind.as_str(), outcome.as_str(), calls), ("agent", "ok", 3));
    // the agent got its tier's setup in its instructions
    let sys = &p.calls()[1].messages[0].content;
    assert!(sys.contains("How you work (complex agent)"), "{sys}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_reaches_the_model_and_a_closed_chat_means_no() {
    let w = world(|_| {});
    let mut store = Store::open(&w.env.db).unwrap();
    let p = &w.provider;
    p.text(CONDUCTOR, r#"{"complexity": "simple"}"#);
    p.tool_call(
        SIMPLE,
        "c1",
        "execute_bash",
        json!({"command": "rm -rf build"}),
    );
    p.text(SIMPLE, "Ok, I won't.");
    let mut session = Session::new("s1");
    let c = ctx(&w.env);
    let begun = tiers::begin(&c, &mut store, &mut Quiet::default(), &mut session, "clean")
        .await
        .unwrap()
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    background::spawn(
        w.env.clone(),
        2,
        session,
        begun,
        tx,
        mpsc::unbounded_channel().1,
    );
    let (_, _, report) = run_until_done(&mut rx, |_| {
        Reply::Answer(Answer::Reject("keep the build".into()))
    })
    .await;
    assert_eq!(report.text, "Ok, I won't.");
    let last = p.calls().last().unwrap().clone();
    assert!(
        last.messages
            .iter()
            .any(|m| m.content.contains("keep the build")),
        "the reason went to the model"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_is_marked_chat_and_profiles_limit_tools() {
    let w = world(|c| {
        c.agents.insert(
            "simple".into(),
            AgentProfile {
                tools: Some(vec!["execute_bash".into()]),
                ..Default::default()
            },
        );
    });
    let mut store = Store::open(&w.env.db).unwrap();
    let p = &w.provider;
    p.text(CONDUCTOR, r#"{"complexity": "chat"}"#);
    let mut session = Session::new("s1");
    let c = ctx(&w.env);
    let begun = tiers::begin(&c, &mut store, &mut Quiet::default(), &mut session, "hi")
        .await
        .unwrap()
        .unwrap();
    assert!(begun.chat);
    assert_eq!(begun.role(), "simple");
    // what was asked is kept with the task, for `omx report`
    let request: Option<String> = store
        .conn()
        .query_row(
            "SELECT request FROM tasks WHERE id = ?1",
            [begun.task_id()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(request.as_deref(), Some("hi"));

    // the simple agent only has execute_bash; a write_file call is refused
    p.text(CONDUCTOR, r#"{"complexity": "simple"}"#);
    p.tool_call(
        SIMPLE,
        "c1",
        "write_file",
        json!({"path": "a.txt", "content": "x"}),
    );
    p.text(SIMPLE, "I can't write files here.");
    let begun = tiers::begin(
        &c,
        &mut store,
        &mut Quiet::default(),
        &mut session,
        "write a.txt",
    )
    .await
    .unwrap()
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    background::spawn(
        w.env.clone(),
        3,
        session,
        begun,
        tx,
        mpsc::unbounded_channel().1,
    );
    let (events, asked, _) = run_until_done(&mut rx, |_| Reply::Answer(Answer::Approve)).await;
    assert!(asked.is_empty());
    assert!(!w.env.project.root.join("a.txt").exists());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ToolError(t) if t.contains("isn't available"))),
        "{events:?}"
    );
    let req = p.calls().last().unwrap().clone();
    let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["execute_bash"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_agents_run_at_once_and_a_stopped_one_is_marked() {
    let w = world(|_| {});
    let mut store = Store::open(&w.env.db).unwrap();
    let p = &w.provider;
    // agent 1 waits on an approval nobody gives; agent 2 finishes meanwhile
    p.text(CONDUCTOR, r#"{"complexity": "simple"}"#)
        .text(CONDUCTOR, r#"{"complexity": "complex"}"#);
    p.tool_call(SIMPLE, "c1", "execute_bash", json!({"command": "sleep 1"}));
    p.text(COMPLEX, "All done.");
    let mut session = Session::new("s1");
    let c = ctx(&w.env);
    let first = tiers::begin(&c, &mut store, &mut Quiet::default(), &mut session, "one")
        .await
        .unwrap()
        .unwrap();
    let first_id = first.task_id().to_string();
    let second = tiers::begin(&c, &mut store, &mut Quiet::default(), &mut session, "two")
        .await
        .unwrap()
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let h1 = background::spawn(
        w.env.clone(),
        1,
        session.clone(),
        first,
        tx.clone(),
        mpsc::unbounded_channel().1,
    );
    background::spawn(
        w.env.clone(),
        2,
        session,
        second,
        tx,
        mpsc::unbounded_channel().1,
    );

    let mut waiting = None;
    let report = loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            AgentMsg::Ask(1, _, answer) => waiting = Some(answer),
            AgentMsg::Done(id, r) => {
                assert_eq!(id, 2, "agent 1 is still waiting");
                break r;
            }
            _ => {}
        }
    };
    assert_eq!(report.text, "All done.");
    // agent 1 is stopped while it waits
    h1.abort();
    let _ = h1.await;
    drop(waiting);
    tiers::mark_stopped(&store, &first_id).unwrap();
    let (kind, outcome): (String, String) = store
        .conn()
        .query_row(
            "SELECT kind, outcome FROM tasks WHERE id = ?1",
            [&first_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((kind.as_str(), outcome.as_str()), ("agent", "stopped"));
}

const CLAUDE: &str = "anthropic/claude-opus-5-5";
const GPT: &str = "openai/gpt-5.5";

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_runs_two_named_agents_at_once_and_only_the_first_changes_things() {
    let w = world(|c| {
        for (name, model) in [("claude", CLAUDE), ("gpt", GPT)] {
            c.agents.insert(
                name.into(),
                AgentProfile {
                    model: model.into(),
                    ..Default::default()
                },
            );
        }
    });
    let mut store = Store::open(&w.env.db).unwrap();
    let p = &w.provider;
    // the writer changes a file; the reviewer tries to and is refused, then reads
    p.tool_call(
        CLAUDE,
        "a1",
        "execute_bash",
        json!({"command": "echo hi > out.txt"}),
    );
    p.text(CLAUDE, "Wrote out.txt.");
    p.tool_call(
        GPT,
        "b1",
        "write_file",
        json!({"path": "x.txt", "content": "no"}),
    );
    p.tool_call(GPT, "b2", "execute_bash", json!({"command": "touch y.txt"}));
    p.tool_call(GPT, "b3", "execute_bash", json!({"command": "ls -la"}));
    p.text(GPT, "Review: looks fine.");

    let session = Session::new("s1");
    let c = ctx(&w.env);
    let pair = w
        .env
        .config
        .pair_profiles(&["claude".into(), "gpt".into()])
        .unwrap();
    let mut begs = Vec::new();
    for (name, model) in &pair {
        begs.push(
            tiers::begin_named(&c, &mut store, &session, "add out.txt", name, model).unwrap(),
        );
    }
    assert_eq!(
        begs.iter()
            .map(|b| (b.role(), b.model()))
            .collect::<Vec<_>>(),
        [("complex·claude", CLAUDE), ("complex·gpt", GPT)]
    );
    begs[1].review = true;
    let mut begs = begs.into_iter();
    let (tx1, mut rx1) = mpsc::unbounded_channel();
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    background::spawn(
        w.env.clone(),
        1,
        session.clone(),
        begs.next().unwrap(),
        tx1,
        mpsc::unbounded_channel().1,
    );
    background::spawn(
        w.env.clone(),
        2,
        session.clone(),
        begs.next().unwrap(),
        tx2,
        mpsc::unbounded_channel().1,
    );
    let ((_, asked1, r1), (events2, asked2, r2)) = tokio::join!(
        run_until_done(&mut rx1, |_| Reply::Answer(Answer::Approve)),
        run_until_done(&mut rx2, |q| panic!("a reviewer asks nothing: {q:?}")),
    );

    assert_eq!(asked1.len(), 1);
    assert!(asked2.is_empty());
    assert_eq!(
        (r1.outcome.as_str(), r1.tier.as_str(), r1.model.as_str()),
        ("ok", "complex·claude", CLAUDE)
    );
    assert_eq!(
        (r2.outcome.as_str(), r2.tier.as_str(), r2.model.as_str()),
        ("ok", "complex·gpt", GPT)
    );
    assert_eq!(r2.text, "Review: looks fine.");
    let root = &w.env.project.root;
    assert!(root.join("out.txt").exists());
    assert!(!root.join("x.txt").exists() && !root.join("y.txt").exists());
    // the reviewer was refused twice without a question, and its read ran
    let refused = events2
        .iter()
        .filter(|e| matches!(e, Event::ToolError(t) if t.starts_with("You are reviewing")))
        .count();
    assert_eq!(refused, 2);
    assert!(events2.contains(&Event::Command("ls -la".into())));

    // each called its own model, with its own name; the reviewer only had the shell
    let calls = p.calls();
    assert!(calls.iter().all(|c| c.model == CLAUDE || c.model == GPT));
    let first = |m: &str| calls.iter().find(|c| c.model == m).unwrap();
    let sys = &first(CLAUDE).messages[0].content;
    assert!(
        sys.contains("How you work (claude agent)") && sys.contains("numbered plan"),
        "{sys}"
    );
    assert!(first(CLAUDE).tools.len() > 1);
    let tools: Vec<&str> = first(GPT).tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tools, ["execute_bash"]);
    // usage splits per model, under each agent's name
    let rows: Vec<(String, String)> = store
        .conn()
        .prepare("SELECT DISTINCT role, model FROM usage ORDER BY role")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [("claude".into(), CLAUDE.into()), ("gpt".into(), GPT.into())]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn inbox_is_read_before_the_next_call() {
    let w = world(|c| c.settings.autonomy = omx_core::config::Autonomy::Autonomous);
    let mut store = Store::open(&w.env.db).unwrap();
    let p = &w.provider;
    p.tool_call(SIMPLE, "c1", "execute_bash", json!({"command": "ls"}));
    p.text(SIMPLE, "Done, tests updated too.");
    let session = Session::new("s1");
    let c = ctx(&w.env);
    let begun = tiers::begin_tier(
        &c,
        &mut store,
        &session,
        "fix the bug",
        omx_core::router::Tier::Simple,
    )
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (inbox, inbox_rx) = mpsc::unbounded_channel();
    // sent while it works: it is read before the next model call
    inbox.send("also update the tests".to_string()).unwrap();
    background::spawn(w.env.clone(), 1, session, begun, tx, inbox_rx);
    let (events, _, report) = run_until_done(&mut rx, |_| Reply::Answer(Answer::Approve)).await;
    assert_eq!(report.outcome, "ok");
    assert!(
        events.contains(&Event::MessageRead("also update the tests".into())),
        "{events:?}"
    );
    let first = &p.calls()[0];
    let last = first.messages.last().unwrap();
    assert!(
        last.content
            .contains("A message from the user while you work: \"also update the tests\""),
        "{last:?}"
    );
    // read once: the next call has it only where it was put
    let second = &p.calls()[1];
    let count = second
        .messages
        .iter()
        .filter(|m| m.content.contains("also update the tests"))
        .count();
    assert_eq!(count, 1);
}
