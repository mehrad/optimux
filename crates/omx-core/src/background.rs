//! Background agents: a request that runs in its own task while the chat
//! stays open.
//!
//! The chat picks the tier first ([`tiers::begin`], which asks the
//! Conductor); [`spawn`] then runs the rest ([`tiers::finish`]) on its own
//! connection to the database. The agent talks to the chat only through a
//! channel: what happens goes out as [`AgentMsg::Event`], and each question
//! (an approval, the step limit, a costlier model) goes out as
//! [`AgentMsg::Ask`] and waits for the answer on a oneshot. A question
//! nobody answers (the chat closed the channel) counts as "no".

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::OptionalExtension;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::agent::Ctx;
use crate::config::Config;
use crate::llm::Provider;
use crate::project::Project;
use crate::providers::Cooldowns;
use crate::security::SecretMask;
use crate::store::Store;
use crate::tiers::{self, Begun, Session};
use crate::tools::{Answer, Ask, Event, LimitChoice, ToolEnv, Ui};

/// An agent's number in its chat (#1, #2, ...).
pub type AgentId = u32;

/// An [`Ask`] that owns its text, so it can wait in the chat.
#[derive(Debug, Clone, PartialEq)]
pub enum OwnedAsk {
    Command {
        command: String,
        why: String,
        outside: Vec<String>,
    },
    File {
        label: String,
        diff: String,
        why: String,
    },
}

impl From<Ask<'_>> for OwnedAsk {
    fn from(ask: Ask<'_>) -> Self {
        match ask {
            Ask::Command {
                command,
                why,
                outside,
            } => OwnedAsk::Command {
                command: command.into(),
                why: why.into(),
                outside: outside.to_vec(),
            },
            Ask::File { change, why } => OwnedAsk::File {
                label: change.describe(),
                diff: change.diff.clone(),
                why: why.into(),
            },
        }
    }
}

/// What an agent asks the user.
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    Approve(OwnedAsk),
    StepLimit(crate::tools::StepLimit),
    /// Move from `model` to the costlier `alt`?
    Costlier {
        model: String,
        why: String,
        alt: String,
    },
}

/// The user's answer to a [`Question`] (the variant that fits it).
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Answer(Answer),
    Limit(LimitChoice),
    Yes(bool),
}

/// How an agent's request ended.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub task_id: String,
    /// "ok", "step_limit", "stuck", "provider_error" or "error".
    pub outcome: String,
    /// The tier (or "override") it finished on, and its model.
    pub tier: String,
    pub model: String,
    pub steps: u32,
    pub cost: f64,
    /// A call had no known price, so `cost` is a floor.
    pub unpriced: bool,
    /// The agent's last answer: its report to the user ("" = none).
    pub text: String,
    /// Why it couldn't run, for "error".
    pub error: Option<String>,
}

/// From an agent to the chat.
#[derive(Debug)]
pub enum AgentMsg {
    Event(AgentId, Event),
    Ask(AgentId, Question, oneshot::Sender<Reply>),
    Done(AgentId, Report),
}

pub type AgentTx = mpsc::UnboundedSender<AgentMsg>;

/// What an agent runs with: owned copies of what the chat's [`Ctx`] borrows.
#[derive(Clone)]
pub struct AgentEnv {
    pub provider: Arc<dyn Provider>,
    pub cooldowns: Cooldowns,
    pub config: Config,
    pub project: Project,
    pub omx_home: PathBuf,
    pub command_env: Vec<(String, String)>,
    pub mask: SecretMask,
    /// The database; each agent opens its own connection.
    pub db: PathBuf,
    pub session_id: String,
    pub retry_delay: Duration,
}

impl AgentEnv {
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            provider: self.provider.as_ref(),
            cooldowns: &self.cooldowns,
            config: &self.config,
            tools: ToolEnv {
                project: &self.project,
                omx_home: &self.omx_home,
                autonomy: self.config.settings.autonomy,
                auto_read: self.config.settings.auto_read,
                read_only: false,
                command_env: &self.command_env,
                command_timeout: self.config.settings.command_timeout,
                mask: &self.mask,
                session_id: &self.session_id,
            },
            project_key: &self.project.key,
            task_id: None,
            retry_delay: self.retry_delay,
        }
    }
}

/// The agent's side of the channel.
struct ChannelUi {
    id: AgentId,
    tx: AgentTx,
    /// Answer text of the current model call, and of the last one that ended
    /// in an answer.
    current: String,
    last: String,
    /// What the user sent this agent (`@n …`).
    inbox: mpsc::UnboundedReceiver<String>,
}

impl ChannelUi {
    async fn ask(&mut self, q: Question) -> Option<Reply> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(AgentMsg::Ask(self.id, q, tx)).ok()?;
        rx.await.ok()
    }
}

#[async_trait]
impl Ui for ChannelUi {
    fn event(&mut self, e: Event) {
        match &e {
            Event::Text(t) => self.current.push_str(t),
            Event::ToolStarted(_) => self.current.clear(),
            Event::Done => self.last = std::mem::take(&mut self.current),
            _ => {}
        }
        let _ = self.tx.send(AgentMsg::Event(self.id, e));
    }

    async fn approve(&mut self, ask: Ask<'_>) -> Answer {
        match self.ask(Question::Approve(ask.into())).await {
            Some(Reply::Answer(a)) => a,
            _ => Answer::Reject(String::new()),
        }
    }

    async fn step_limit(&mut self, limit: crate::tools::StepLimit) -> LimitChoice {
        match self.ask(Question::StepLimit(limit)).await {
            Some(Reply::Limit(c)) => c,
            _ => LimitChoice::Stop,
        }
    }

    async fn allow_costlier(&mut self, model: &str, why: &str, alt: &str) -> bool {
        let q = Question::Costlier {
            model: model.into(),
            why: why.into(),
            alt: alt.into(),
        };
        matches!(self.ask(q).await, Some(Reply::Yes(true)))
    }

    fn inbox(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(m) = self.inbox.try_recv() {
            out.push(m);
        }
        out
    }
}

/// The chat's side of an agent's inbox, and the agent's.
pub type InboxTx = mpsc::UnboundedSender<String>;
pub type InboxRx = mpsc::UnboundedReceiver<String>;

/// Run `begun` as agent `id` in the background, on `session` (a copy of
/// the chat's, so it sees the conversation). It ends with one
/// [`AgentMsg::Done`]; aborting the handle stops it (then mark its task
/// with [`tiers::mark_stopped`]). Messages sent on `inbox`'s other side
/// reach the model before its next call.
pub fn spawn(
    env: AgentEnv,
    id: AgentId,
    mut session: Session,
    mut begun: Begun,
    tx: AgentTx,
    inbox: InboxRx,
) -> JoinHandle<()> {
    begun.agent = true;
    tokio::spawn(async move {
        let task_id = begun.task_id().to_string();
        let mut ui = ChannelUi {
            id,
            tx: tx.clone(),
            current: String::new(),
            last: String::new(),
            inbox,
        };
        let run = async {
            let mut store = Store::open(&env.db)?;
            tiers::finish(&env.ctx(), &mut store, &mut ui, &mut session, begun).await?;
            Ok::<_, crate::Error>(store)
        };
        let mut report = match run.await {
            Ok(store) => summary(&store, &task_id).unwrap_or_default(),
            Err(e) => Report {
                outcome: "error".into(),
                error: Some(e.to_string()),
                ..Default::default()
            },
        };
        report.task_id = task_id;
        report.text = ui.last.trim().to_string();
        let _ = tx.send(AgentMsg::Done(id, report));
    })
}

/// What the tasks table says about a finished task.
fn summary(store: &Store, task_id: &str) -> Option<Report> {
    store
        .conn()
        .query_row(
            "SELECT tier, model, outcome, steps, cost, calls_without_cost FROM tasks WHERE id = ?1",
            [task_id],
            |r| {
                Ok(Report {
                    tier: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    model: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    outcome: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    steps: r.get::<_, Option<u32>>(3)?.unwrap_or(0),
                    cost: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                    unpriced: r.get::<_, Option<u32>>(5)?.unwrap_or(0) > 0,
                    ..Default::default()
                })
            },
        )
        .optional()
        .ok()
        .flatten()
}
