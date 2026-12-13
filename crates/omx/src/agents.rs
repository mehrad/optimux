//! The chat's background agents: what each is doing, the questions they
//! wait on, and their reports. Plain data fed by the agents' channel, so it
//! is tested without a terminal; the editor draws [`Hub::panel`] and
//! [`Hub::prompt`], and prints what [`Hub::take_output`] gives.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use omx_core::background::{
    self, AgentEnv, AgentId, AgentMsg, AgentTx, InboxTx, OwnedAsk, Question, Reply, Report,
};
use omx_core::team;
use omx_core::tiers::{Begun, Session};
use omx_core::tools::{Answer, Event, LimitChoice};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::editor::{Prompt, Tint};

/// Lines of a diff shown in an approval; the rest is in /agent <n>.
const DIFF_LINES: usize = 12;
/// Rows of the panel; more agents are summed up in one row.
const PANEL_ROWS: usize = 5;
/// Characters of a report kept in the models' instructions.
const REPORT_CHARS: usize = 1500;
/// Lines of a command's output kept in the log.
const OUTPUT_LINES: usize = 20;
const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// A stage of a chain, waiting for the stage before it.
    Queued,
    Running,
    Waiting,
    Done,
    Failed,
    Stopped,
}

impl Status {
    fn active(self) -> bool {
        matches!(self, Status::Running | Status::Waiting | Status::Queued)
    }
    fn word(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Waiting => "waiting for you",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Stopped => "stopped",
        }
    }
}

pub struct Agent {
    pub id: AgentId,
    pub tier: String,
    pub model: String,
    /// The task, as the user wrote it.
    pub task: String,
    pub task_id: String,
    pub status: Status,
    started: Instant,
    ended: Option<Duration>,
    /// What it did last ("$ cargo test", "✎ edit src/a.rs").
    doing: String,
    steps: u32,
    cost: f64,
    unpriced: bool,
    last_output: Option<(String, String)>,
    /// Everything it showed, for /agent <n>.
    log: Vec<String>,
    /// Answer text not yet in the log.
    text: String,
    pub report: Option<Report>,
    handle: Option<JoinHandle<()>>,
    /// The command that runs now, shown as a step when it is done.
    running: Option<String>,
    /// The user answered "a": its ordinary approvals go ahead.
    auto: bool,
    /// Its stage in a chain ("search", "review"); "" for an agent alone.
    pub stage: String,
    /// The chain it belongs to: the number of the chain's first stage.
    pub chain: Option<AgentId>,
    /// The way to send it a message (`@n …`) while it runs.
    inbox: Option<InboxTx>,
    /// Messages sent and not read yet.
    unread: u32,
    /// The changes it made (labels and diffs), for a review after it.
    changes: String,
}

impl Agent {
    fn elapsed(&self) -> Duration {
        self.ended.unwrap_or_else(|| self.started.elapsed())
    }

    /// Move the answer text so far to the log; returns it.
    fn flush_text(&mut self) -> String {
        let t = std::mem::take(&mut self.text);
        if t.trim().is_empty() {
            return String::new();
        }
        let t = t.trim().to_string();
        self.log.push(t.clone());
        t
    }
}

/// A stage of a chain that waits for the one before it.
struct Queued {
    id: AgentId,
    env: AgentEnv,
    session: Session,
    begun: Begun,
    /// It reviews: it gets the changes of the stage before it.
    review: bool,
}

/// What became of a message to an agent (`@n …`).
#[derive(Debug, PartialEq)]
pub enum Sent {
    /// It reads it before its next model call.
    Delivered,
    /// It had finished: start it again on this, with what it did before.
    Continue(Again),
    /// It can't take it; the text says why.
    Refused(String),
}

/// What a finished agent needs to start again (see [`Hub::restart`]).
#[derive(Debug, PartialEq)]
pub struct Again {
    pub id: AgentId,
    /// Its tier, or "complex·claude" for a named agent.
    pub role: String,
    pub model: String,
    /// What the new task is told: its earlier task and report.
    pub before: String,
}

struct Pending {
    id: AgentId,
    question: Question,
    reply: oneshot::Sender<Reply>,
    /// Counts questions, so a hidden one is told apart from the next.
    key: u64,
}

pub struct Hub {
    tx: AgentTx,
    rx: mpsc::UnboundedReceiver<AgentMsg>,
    pub agents: Vec<Agent>,
    questions: VecDeque<Pending>,
    out: Vec<(String, Tint)>,
    asked: u64,
    /// The project folder: paths in it are shown relative.
    root: String,
    /// An agent reported since [`Hub::take_finished`] was last called.
    finished: Vec<AgentId>,
    pub ordinary_approvals: u8,
    pub suggested_auto: bool,
    /// Stages of chains that haven't started.
    queued: Vec<Queued>,
    /// Tasks of stages that will never run (their chain stopped), to mark.
    dropped: Vec<String>,
    /// The agent picked in the status bar's strip.
    pub selected: Option<AgentId>,
}

/// Lines of an agent's thinking-out-loud (its plan) shown as it works.
const NOTE_LINES: usize = 8;

/// What a command's output came to: "12 lines", "no output", "exit 1".
fn outcome(r: &omx_core::tools::ExecResult) -> (String, bool) {
    if let Some(s) = &r.stopped {
        return (format!("stopped ({s})"), false);
    }
    if r.exit_code != 0 {
        return (format!("exit {}", r.exit_code), false);
    }
    let n = r.stdout.trim_end().lines().count();
    let s = match n {
        0 => "no output".to_string(),
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    };
    (s, true)
}

/// "1m12s", "40s".
pub fn took(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

use crate::render::short;

fn tier_tint(tier: &str) -> Tint {
    if tier == "simple" {
        Tint::Teal
    } else {
        Tint::Rust
    }
}

impl Hub {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Hub {
            tx,
            rx,
            agents: Vec::new(),
            questions: VecDeque::new(),
            out: Vec::new(),
            asked: 0,
            root: String::new(),
            finished: Vec::new(),
            ordinary_approvals: 0,
            suggested_auto: false,
            queued: Vec::new(),
            dropped: Vec::new(),
            selected: None,
        }
    }

    /// The project folder, so steps show paths relative to it.
    pub fn set_root(&mut self, root: &str) {
        self.root = root.to_string();
    }

    /// The number the next agent gets.
    pub fn next_id(&self) -> AgentId {
        self.agents.len() as AgentId + 1
    }

    /// Run `begun` as the next agent; returns its number.
    pub fn start(&mut self, env: AgentEnv, session: Session, begun: Begun) -> AgentId {
        let id = self.next_id();
        let mut agent = self.add(id, &begun);
        self.launch(&mut agent, env, session, begun);
        self.agents.push(agent);
        id
    }

    fn launch(&self, agent: &mut Agent, env: AgentEnv, session: Session, begun: Begun) {
        let (inbox, rx) = mpsc::unbounded_channel();
        agent.inbox = Some(inbox);
        agent.handle = Some(background::spawn(
            env,
            agent.id,
            session,
            begun,
            self.tx.clone(),
            rx,
        ));
    }

    /// Add stage `stage` of the chain that starts at agent `chain` (its
    /// first stage runs now, the others wait for the stage before them);
    /// returns its number. `review`: it gets the changes of the stage
    /// before it.
    pub fn start_stage(
        &mut self,
        env: AgentEnv,
        session: Session,
        begun: Begun,
        chain: AgentId,
        stage: &str,
        review: bool,
    ) -> AgentId {
        let id = self.next_id();
        let mut agent = self.add(id, &begun);
        agent.stage = stage.to_string();
        agent.chain = Some(chain);
        if id == chain {
            self.launch(&mut agent, env, session, begun);
        } else {
            agent.status = Status::Queued;
            self.queued.push(Queued {
                id,
                env,
                session,
                begun,
                review,
            });
        }
        self.agents.push(agent);
        id
    }

    /// Start the finished agent `again.id` on a new task, keeping its
    /// number (`@n …` after it reported).
    pub fn restart(&mut self, id: AgentId, env: AgentEnv, session: Session, begun: Begun) {
        let Some(i) = self.agents.iter().position(|a| a.id == id) else {
            return;
        };
        let placeholder = self.add(id, &begun);
        let mut a = std::mem::replace(&mut self.agents[i], placeholder);
        a.log.push(format!("· new task: {}", begun.message()));
        a.task = begun.message().to_string();
        a.task_id = begun.task_id().to_string();
        a.status = Status::Running;
        a.started = Instant::now();
        a.ended = None;
        a.report = None;
        a.doing.clear();
        a.steps = 0;
        a.cost = 0.0;
        a.unpriced = false;
        a.unread = 0;
        a.model = begun.model().to_string();
        self.launch(&mut a, env, session, begun);
        self.agents[i] = a;
    }

    /// Send `text` to agent `id`.
    pub fn send(&mut self, id: AgentId, text: &str) -> Sent {
        let Some(a) = self.agents.iter_mut().find(|a| a.id == id) else {
            return Sent::Refused(format!("There is no agent #{id}; /agents lists them."));
        };
        match a.status {
            Status::Running | Status::Waiting => {
                let ok = a
                    .inbox
                    .as_ref()
                    .is_some_and(|tx| tx.send(text.into()).is_ok());
                if !ok {
                    return Sent::Refused(format!("#{id} can't take messages now."));
                }
                a.unread += 1;
                a.log.push(format!("· you: {text}"));
                Sent::Delivered
            }
            Status::Queued => {
                if let Some(q) = self.queued.iter_mut().find(|q| q.id == id) {
                    q.begun
                        .work
                        .push_str(&format!("The user added, before you started: \"{text}\"\n"));
                }
                a.log.push(format!("· you: {text}"));
                Sent::Delivered
            }
            Status::Done => {
                let report = a.report.as_ref().map(|r| r.text.as_str()).unwrap_or("");
                Sent::Continue(Again {
                    id,
                    role: a.tier.clone(),
                    model: a.model.clone(),
                    before: format!(
                        "You are background agent #{id}, given a new task by the user. Before, you worked on: \
                         \"{}\". Your report then:\n{}\n",
                        short(&a.task, 300),
                        short(report, REPORT_CHARS)
                    ),
                })
            }
            Status::Failed => Sent::Refused(format!(
                "#{id} failed, so it can't go on. Send your words as a new request instead."
            )),
            Status::Stopped => Sent::Refused(format!(
                "#{id} was stopped. Send your words as a new request instead."
            )),
        }
    }

    /// Tasks of stages that will never run, to mark as stopped.
    pub fn take_dropped(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dropped)
    }

    /// The agents for the status bar, in start order: the full strip, a
    /// shorter one and the shortest (`#6◐ #7·`), so it shrinks before it
    /// goes. Empty when there are no agents. `ascii`: no symbols (colors
    /// are off).
    pub fn strip(&self, ascii: bool) -> Vec<String> {
        if self.agents.is_empty() {
            return Vec::new();
        }
        let start = self.agents.len().saturating_sub(STRIP_AGENTS);
        // keep the selected agent in view
        let start = match self
            .selected
            .and_then(|id| self.agents.iter().position(|a| a.id == id))
        {
            Some(i) if i < start => i,
            _ => start,
        };
        let shown = &self.agents[start..(start + STRIP_AGENTS).min(self.agents.len())];
        (0..3)
            .map(|level| {
                let mut s = String::new();
                if start > 0 {
                    s.push_str(&format!("+{start} earlier "));
                }
                for (k, a) in shown.iter().enumerate() {
                    if k > 0 {
                        let same_chain = a.chain.is_some() && a.chain == shown[k - 1].chain;
                        s.push_str(match (same_chain, ascii, level) {
                            (true, true, _) => " -> ",
                            (true, false, _) => " → ",
                            (false, _, 2) => " ",
                            (false, true, _) => " | ",
                            (false, false, _) => " · ",
                        });
                    }
                    let chip = chip(a, level, ascii);
                    if self.selected == Some(a.id) {
                        s.push_str(&format!("[{chip}]"));
                    } else {
                        s.push_str(&chip);
                    }
                }
                s
            })
            .collect()
    }

    /// A tint for the strip: yellow when an agent waits for the user.
    pub fn strip_tint(&self) -> Tint {
        if self.agents.iter().any(|a| a.status == Status::Waiting) {
            Tint::Yellow
        } else if self.running() > 0 {
            Tint::Plain
        } else {
            Tint::Dim
        }
    }

    /// One line about agent `id`, for the strip's key hint.
    pub fn summary(&self, id: AgentId) -> Option<String> {
        let a = self.agents.iter().find(|a| a.id == id)?;
        let who = if a.stage.is_empty() {
            a.tier.clone()
        } else {
            format!("{} {}", a.stage, a.tier)
        };
        Some(format!(
            "#{} {who} · {} · {}",
            a.id,
            a.status.word(),
            short(&a.task, 40)
        ))
    }

    /// The numbers of all agents, in order (for the strip's keys).
    pub fn ids(&self) -> Vec<AgentId> {
        self.agents.iter().map(|a| a.id).collect()
    }

    /// The chain of agent `id` stopped (`why`): its stages that haven't
    /// started never will.
    fn end_chain(&mut self, id: AgentId, why: &str) {
        let Some(chain) = self
            .agents
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.chain)
        else {
            return;
        };
        let later: Vec<AgentId> = self
            .queued
            .iter()
            .filter(|q| {
                self.agents
                    .iter()
                    .any(|a| a.id == q.id && a.chain == Some(chain))
            })
            .map(|q| q.id)
            .collect();
        if later.is_empty() {
            return;
        }
        self.queued.retain(|q| !later.contains(&q.id));
        for a in self.agents.iter_mut().filter(|a| later.contains(&a.id)) {
            a.status = Status::Stopped;
            a.ended = Some(Duration::ZERO);
            a.log
                .push(format!("· not started: the chain stopped at #{id}"));
            self.dropped.push(a.task_id.clone());
        }
        let stage = self
            .agents
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.stage.clone())
            .unwrap_or_default();
        self.out.push((
            format!("· Chain stopped at #{id} {stage}: {why}"),
            Tint::Yellow,
        ));
    }

    /// Agent `id`, a stage of a chain, reported well: start the next stage
    /// with its report.
    fn next_stage(&mut self, id: AgentId) {
        let Some(a) = self.agents.iter().find(|a| a.id == id) else {
            return;
        };
        let Some(chain) = a.chain else { return };
        let report = a
            .report
            .as_ref()
            .map(|r| r.text.clone())
            .unwrap_or_default();
        let (stage, changes) = (a.stage.clone(), a.changes.clone());
        let Some(pos) = self
            .queued
            .iter()
            .filter(|q| {
                self.agents
                    .iter()
                    .any(|b| b.id == q.id && b.chain == Some(chain))
            })
            .map(|q| q.id)
            .min()
            .and_then(|next| self.queued.iter().position(|q| q.id == next))
        else {
            return;
        };
        let mut q = self.queued.remove(pos);
        let changes = if q.review { changes.as_str() } else { "" };
        q.begun
            .work
            .push_str(&team::handoff_note(id, &stage, &report, changes));
        q.begun.restart_clock();
        let Some(i) = self.agents.iter().position(|b| b.id == q.id) else {
            return;
        };
        let placeholder = self.add(q.id, &q.begun);
        let mut next = std::mem::replace(&mut self.agents[i], placeholder);
        next.status = Status::Running;
        next.started = Instant::now();
        self.launch(&mut next, q.env, q.session, q.begun);
        self.out.push((
            format!("· #{} {} starts from #{id}'s report.", next.id, next.stage),
            Tint::Dim,
        ));
        self.agents[i] = next;
    }

    fn add(&self, id: AgentId, begun: &Begun) -> Agent {
        Agent {
            id,
            tier: begun.role().to_string(),
            model: begun.model().to_string(),
            task: begun.message().to_string(),
            task_id: begun.task_id().to_string(),
            status: Status::Running,
            started: Instant::now(),
            ended: None,
            doing: String::new(),
            steps: 0,
            cost: 0.0,
            unpriced: false,
            last_output: None,
            log: Vec::new(),
            text: String::new(),
            report: None,
            handle: None,
            running: None,
            auto: false,
            stage: String::new(),
            chain: None,
            inbox: None,
            unread: 0,
            changes: String::new(),
        }
    }

    /// Agents still at work.
    pub fn running(&self) -> usize {
        self.agents.iter().filter(|a| a.status.active()).count()
    }

    fn agent(&mut self, id: AgentId) -> Option<&mut Agent> {
        self.agents.iter_mut().find(|a| a.id == id)
    }

    /// Take in what the agents sent; true when anything changed.
    pub fn drain(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            changed = true;
            self.apply(msg);
        }
        changed
    }

    fn apply(&mut self, msg: AgentMsg) {
        match msg {
            AgentMsg::Event(id, e) => {
                let root = self.root.clone();
                let Some(a) = self.agent(id) else { return };
                if a.status == Status::Stopped {
                    return;
                }
                // what the chat shows of this step, as it happens
                let mut shown: Vec<(String, Tint)> = Vec::new();
                match e {
                    Event::Text(t) => a.text.push_str(&t),
                    Event::Reasoning(_)
                    | Event::RoutingProgress { .. }
                    | Event::RoutingFinished => {}
                    Event::ModelStep {
                        number,
                        model,
                        cost,
                        unpriced,
                    } => {
                        a.steps = number;
                        a.model = model;
                        a.cost = cost;
                        a.unpriced = unpriced;
                    }
                    Event::ToolStarted(_) => {
                        let said = a.flush_text();
                        let lines: Vec<&str> =
                            said.lines().filter(|l| !l.trim().is_empty()).collect();
                        for l in lines.iter().take(NOTE_LINES) {
                            let l = l.replace("**", "").replace('`', "");
                            shown.push((format!("#{id} ┊ {}", short(&l, 110)), Tint::Dim));
                        }
                        if lines.len() > NOTE_LINES {
                            shown.push((
                                format!("#{id} ┊ … {} more lines", lines.len() - NOTE_LINES),
                                Tint::Dim,
                            ));
                        }
                    }
                    Event::Command(c) => {
                        a.flush_text();
                        let (verb, target) = crate::render::step(&c, &root);
                        a.doing = format!("{verb} {target}");
                        a.running = Some(c.clone());
                        a.log.push(format!("$ {c}"));
                    }
                    Event::CommandDone(r) => {
                        let command = a.running.take();
                        if let Some(c) = &command {
                            let (verb, target) = crate::render::step(c, &root);
                            let (what, ok) = outcome(&r);
                            shown.push((
                                format!(
                                    "#{id} {} {verb:<6} {target} · {what}",
                                    if ok { "●" } else { "✗" }
                                ),
                                if ok { Tint::Dim } else { Tint::Yellow },
                            ));
                        }
                        let mut out = r.stdout.trim_end().to_string();
                        if !r.stderr.trim().is_empty() {
                            out.push('\n');
                            out.push_str(r.stderr.trim_end());
                        }
                        let lines: Vec<&str> = out.lines().collect();
                        for l in lines.iter().take(OUTPUT_LINES) {
                            a.log.push(format!("  {l}"));
                        }
                        if lines.len() > OUTPUT_LINES {
                            a.log
                                .push(format!("  … {} more lines", lines.len() - OUTPUT_LINES));
                        }
                        if let Some(command) = command {
                            a.last_output = Some((command, out));
                        }
                        if r.exit_code != 0 {
                            a.log.push(format!("  exit {}", r.exit_code));
                        }
                    }
                    Event::FileChanged { label, diff } => {
                        a.flush_text();
                        a.changes.push_str(&format!("{label}\n{diff}\n"));
                        a.doing = label.clone();
                        shown.push((format!("#{id} {label}"), Tint::Green));
                        a.log.push(label);
                        a.log.extend(diff.lines().map(|l| format!("  {l}")));
                    }
                    Event::ToolError(t) => {
                        a.flush_text();
                        a.running = None;
                        shown.push((format!("#{id} ! {}", short(&t, 110)), Tint::Yellow));
                        a.log.push(format!("! {t}"));
                    }
                    Event::MemorySaved(s) => {
                        shown.push((format!("#{id} ● memory saved ({})", s.as_str()), Tint::Dim));
                        a.log.push(format!("Memory saved ({}).", s.as_str()))
                    }
                    Event::Announcement(n) => {
                        a.log.push(n.clone());
                        shown.push((format!("#{id} {n}"), Tint::Bold));
                    }
                    Event::Note(n) => {
                        a.flush_text();
                        a.log.push(format!("· {n}"));
                    }
                    Event::Done => {
                        a.flush_text();
                    }
                    Event::MessageRead(_) => {
                        a.unread = a.unread.saturating_sub(1);
                        a.log.push("· read your message".into());
                    }
                }
                self.out.extend(shown);
            }
            AgentMsg::Ask(id, question, reply) => {
                let Some(a) = self.agent(id) else { return };
                if a.status == Status::Stopped {
                    return; // dropping `reply` answers no
                }
                if a.auto && ordinary(&question) {
                    // the user said "a": allowed without asking again
                    a.log.push("· allowed (you said a)".into());
                    let _ = reply.send(Reply::Answer(Answer::Approve));
                    return;
                }
                a.status = Status::Waiting;
                self.asked += 1;
                self.questions.push_back(Pending {
                    id,
                    question,
                    reply,
                    key: self.asked,
                });
            }
            AgentMsg::Done(id, report) => {
                let Some(a) = self.agent(id) else { return };
                if a.status == Status::Stopped {
                    return;
                }
                a.flush_text();
                a.ended = Some(a.started.elapsed());
                a.status = if report.outcome == "error" {
                    Status::Failed
                } else {
                    Status::Done
                };
                if !report.tier.is_empty() {
                    a.tier = report.tier.clone();
                    a.model = report.model.clone();
                }
                let ok = report.outcome == "ok";
                let why = match &report.error {
                    Some(e) => e.clone(),
                    None => outcome_word(&report.outcome).to_string(),
                };
                let pretend = team::claims_handoff(&report.text);
                a.report = Some(report);
                a.handle = None;
                a.inbox = None;
                a.unread = 0;
                let lines = report_lines(a);
                self.out.extend(lines);
                if pretend {
                    self.out.push((
                        format!(
                            "#{id} says it started an agent, but none was started: only omx starts agents \
                             (/chain, /split, /pair)."
                        ),
                        Tint::Yellow,
                    ));
                }
                self.questions.retain(|q| q.id != id);
                self.finished.push(id);
                if ok {
                    self.next_stage(id);
                } else {
                    self.end_chain(id, &why);
                }
            }
        }
    }

    /// Whether an agent reported since the last call.
    pub fn take_finished(&mut self) -> Vec<AgentId> {
        std::mem::take(&mut self.finished)
    }

    /// Lines to print above the input, once.
    pub fn take_output(&mut self) -> Vec<(String, Tint)> {
        std::mem::take(&mut self.out)
    }

    /// One row per agent at work, under `frame` (it turns the spinner).
    pub fn panel(&self, frame: u64) -> Vec<(String, Tint)> {
        let active: Vec<&Agent> = self.agents.iter().filter(|a| a.status.active()).collect();
        let mut rows = Vec::new();
        for a in active.iter().take(PANEL_ROWS) {
            if a.status == Status::Queued {
                rows.push((
                    format!("  #{} {} · queued · {}", a.id, a.stage, short(&a.task, 40)),
                    Tint::Dim,
                ));
                continue;
            }
            let who = if a.stage.is_empty() {
                a.tier.clone()
            } else {
                format!("{} {}", a.stage, a.tier)
            };
            let mut row = format!("#{} {} · {}", a.id, who, short(&a.task, 40));
            if a.status == Status::Waiting {
                rows.push((
                    format!(
                        "? #{id} {tier} · waiting for you · {task}",
                        id = a.id,
                        tier = a.tier,
                        task = short(&a.task, 40)
                    ),
                    Tint::Yellow,
                ));
                continue;
            }
            if !a.doing.is_empty() {
                row.push_str(&format!(" · {}", short(&a.doing, 40)));
            }
            row.push_str(&format!(
                " · {} calls · {} · {}",
                a.steps,
                format_args!("${:.4}{}", a.cost, if a.unpriced { "+" } else { "" }),
                took(a.elapsed()),
            ));
            let spin = SPINNER[(frame as usize + a.id as usize) % SPINNER.len()];
            rows.push((format!("{spin} {row}"), tier_tint(&a.tier)));
        }
        if active.len() > PANEL_ROWS {
            rows.push((
                format!("  and {} more · /agents", active.len() - PANEL_ROWS),
                Tint::Dim,
            ));
        }
        rows
    }

    /// The first question waiting, as the editor shows it.
    pub fn prompt(&self) -> Option<Prompt> {
        let p = self.questions.front()?;
        let a = self.agents.iter().find(|a| a.id == p.id)?;
        let who = format!("#{} {}", a.id, a.tier);
        let mut lines = Vec::new();
        let approve_hint = if ordinary(&p.question) {
            "y to allow · a to allow the rest of this task · n to refuse · n <why> to say why"
        } else {
            "y to allow · n to refuse · n <why> to say why"
        }
        .to_string();
        let placeholder = match &p.question {
            Question::Approve(OwnedAsk::Command {
                command,
                why,
                outside,
            }) => {
                lines.push((format!("{who} wants to run: {command}"), Tint::Bold));
                if !outside.is_empty() {
                    lines.push((
                        format!("Outside the project: {}", outside.join(", ")),
                        Tint::Yellow,
                    ));
                }
                lines.push((why.clone(), Tint::Dim));
                approve_hint
            }
            Question::Approve(OwnedAsk::File { label, diff, why }) => {
                lines.push((
                    format!("{who} wants to {}", label.trim_start_matches("✎ ")),
                    Tint::Bold,
                ));
                let diff: Vec<&str> = diff.lines().collect();
                for l in diff.iter().take(DIFF_LINES) {
                    let tint = if l.starts_with('+') {
                        Tint::Green
                    } else if l.starts_with('-') {
                        Tint::Red
                    } else {
                        Tint::Dim
                    };
                    lines.push((l.to_string(), tint));
                }
                if diff.len() > DIFF_LINES {
                    lines.push((
                        format!(
                            "… {} more lines (/agent {} shows them)",
                            diff.len() - DIFF_LINES,
                            a.id
                        ),
                        Tint::Dim,
                    ));
                }
                lines.push((why.clone(), Tint::Dim));
                approve_hint
            }
            Question::StepLimit(limit) => {
                lines.push((format!("{who} paused · {}", short(&a.task, 70)), Tint::Bold));
                if !a.doing.is_empty() {
                    lines.push((format!("Last action · {}", short(&a.doing, 70)), Tint::Dim));
                }
                lines.extend(
                    crate::chat::step_limit_lines(limit)
                        .into_iter()
                        .map(|line| (line, Tint::Plain)),
                );
                "Choose an action".to_string()
            }
            Question::Costlier { model, why, alt } => {
                lines.push((format!("{who}: {model}: {why}."), Tint::Yellow));
                lines.push((
                    format!("Continue on {alt}? Additional charges may apply."),
                    Tint::Bold,
                ));
                "y to continue · n to stop".to_string()
            }
        };
        Some(Prompt {
            key: p.key,
            lines,
            placeholder,
        })
    }

    /// Whether `text` answers the first question. Only the short answers
    /// do (and "n <why>"), so a message typed just as a question came is
    /// never taken for one.
    pub fn is_answer(&self, text: &str) -> bool {
        let Some(p) = self.questions.front() else {
            return false;
        };
        let lower = text.trim().to_lowercase();
        match &p.question {
            Question::Approve(_) => {
                matches!(lower.as_str(), "" | "y" | "yes" | "n" | "no")
                    || (matches!(lower.as_str(), "a" | "all") && ordinary(&p.question))
                    || refusal(&lower).is_some()
            }
            Question::StepLimit(_) => {
                matches!(
                    lower.as_str(),
                    "" | "m" | "more" | "e" | "escalate" | "s" | "stop"
                )
            }
            Question::Costlier { .. } => matches!(lower.as_str(), "" | "y" | "yes" | "n" | "no"),
        }
    }

    /// Answer the first question with what the user typed.
    pub fn answer(&mut self, text: &str) {
        let t = text.trim();
        let lower = t.to_lowercase();
        if matches!(lower.as_str(), "e" | "escalate")
            && self.questions.front().is_some_and(|p| matches!(&p.question, Question::StepLimit(limit) if limit.alternative.is_none()))
        {
            self.out.push(("No alternative model is available. Choose m to continue or s to stop.".into(), Tint::Yellow));
            return;
        }
        let Some(p) = self.questions.pop_front() else {
            return;
        };
        let mut auto = false;
        let (reply, said) = match &p.question {
            Question::Approve(ask) => {
                let what = match ask {
                    OwnedAsk::Command { command, .. } => command.clone(),
                    OwnedAsk::File { label, .. } => label.clone(),
                };
                match lower.as_str() {
                    "y" | "yes" => (Reply::Answer(Answer::Approve), format!("allowed: {what}")),
                    "a" | "all" if ordinary(&p.question) => {
                        auto = true;
                        (
                            Reply::Answer(Answer::Approve),
                            "allowed, and the rest of this task goes ahead (the hard limits still ask)"
                                .to_string(),
                        )
                    }
                    _ => match refusal(t) {
                        Some(why) if !why.is_empty() => (
                            Reply::Answer(Answer::Reject(why.to_string())),
                            format!("refused: {what} (\"{why}\")"),
                        ),
                        _ => (
                            Reply::Answer(Answer::Reject(String::new())),
                            format!("refused: {what}"),
                        ),
                    },
                }
            }
            Question::StepLimit(limit) => match lower.as_str() {
                "m" | "more" => (
                    Reply::Limit(LimitChoice::More(limit.allocation)),
                    format!("can make up to {} more model calls", limit.allocation),
                ),
                "e" | "escalate" => (
                    Reply::Limit(LimitChoice::Escalate),
                    format!(
                        "switching to {}",
                        limit.alternative.as_deref().unwrap_or_default()
                    ),
                ),
                _ => (
                    Reply::Limit(LimitChoice::Stop),
                    "stopped at the step limit".into(),
                ),
            },
            Question::Costlier { alt, .. } => match lower.as_str() {
                "y" | "yes" => (Reply::Yes(true), format!("continues on {alt}")),
                _ => (Reply::Yes(false), format!("not moved to {alt}")),
            },
        };
        if matches!(reply, Reply::Answer(Answer::Reject(_))) {
            self.ordinary_approvals = 0;
        } else if ordinary(&p.question) {
            self.ordinary_approvals = if auto {
                2
            } else {
                self.ordinary_approvals.saturating_add(1)
            };
        }
        let _ = p.reply.send(reply);
        let id = p.id;
        // a plain "y" shows as the step itself; the rest is said here
        if !said.starts_with("allowed: ") {
            self.out.push((format!("· #{id} {said}"), Tint::Dim));
        }
        if auto {
            // its other ordinary questions waiting are allowed too
            let (mine, rest): (VecDeque<Pending>, VecDeque<Pending>) =
                std::mem::take(&mut self.questions)
                    .into_iter()
                    .partition(|q| q.id == id && ordinary(&q.question));
            self.questions = rest;
            for q in mine {
                let _ = q.reply.send(Reply::Answer(Answer::Approve));
            }
            if let Some(a) = self.agent(id) {
                a.auto = true;
            }
        }
        let still_asking = self.questions.iter().any(|q| q.id == id);
        if let Some(a) = self.agent(id) {
            a.log.push(format!("· you: {said}"));
            if a.status == Status::Waiting && !still_asking {
                a.status = Status::Running;
            }
        }
    }

    /// Stop an agent at work; returns its task id, to mark in the store.
    pub fn stop(&mut self, id: AgentId) -> Option<String> {
        let a = self.agent(id)?;
        if !a.status.active() {
            return None;
        }
        let queued = a.status == Status::Queued;
        if let Some(h) = a.handle.take() {
            h.abort();
        }
        a.flush_text();
        a.status = Status::Stopped;
        a.inbox = None;
        a.ended = Some(if queued {
            Duration::ZERO
        } else {
            a.started.elapsed()
        });
        let task = a.task_id.clone();
        self.questions.retain(|q| q.id != id);
        self.queued.retain(|q| q.id != id);
        self.end_chain(id, "you stopped it");
        Some(task)
    }

    /// Stop every agent at work (queued stages too); returns their task ids.
    pub fn stop_all(&mut self) -> Vec<String> {
        let ids: Vec<AgentId> = self
            .agents
            .iter()
            .filter(|a| a.status.active())
            .map(|a| a.id)
            .collect();
        let mut tasks: Vec<String> = ids.into_iter().filter_map(|id| self.stop(id)).collect();
        // stages a stop above ended before their turn
        tasks.append(&mut self.dropped);
        tasks
    }

    /// One line per agent, for /agents.
    pub fn list(&self) -> Vec<(String, Tint)> {
        // "complex·claude" is wider than a tier
        let w = self
            .agents
            .iter()
            .map(|a| a.tier.chars().count())
            .max()
            .unwrap_or(0)
            .max(8);
        self.agents
            .iter()
            .map(|a| {
                let mut s = format!(
                    "#{} {:<w$} {:<16} {:>7}  {}",
                    a.id,
                    a.tier,
                    a.status.word(),
                    took(a.elapsed()),
                    short(&a.task, 60)
                );
                if let Some(r) = &a.report {
                    s.push_str(&format!(
                        "  ({} steps, ${:.4}{})",
                        r.steps,
                        r.cost,
                        if r.unpriced { "+" } else { "" }
                    ));
                }
                let tint = match a.status {
                    Status::Queued => Tint::Dim,
                    Status::Running => tier_tint(&a.tier),
                    Status::Waiting => Tint::Yellow,
                    Status::Done => Tint::Plain,
                    Status::Failed => Tint::Red,
                    Status::Stopped => Tint::Dim,
                };
                (s, tint)
            })
            .collect()
    }

    /// An agent's whole log and report, for /agent <n>.
    pub fn detail(&self, id: AgentId) -> Option<Vec<(String, Tint)>> {
        let a = self.agents.iter().find(|a| a.id == id)?;
        let mut lines = vec![(
            format!(
                "#{} {} · {} · {} · {}",
                a.id,
                a.tier,
                a.model,
                a.status.word(),
                took(a.elapsed())
            ),
            Tint::Bold,
        )];
        lines.push((format!("Task: {}", a.task), Tint::Plain));
        if a.last_output.is_some() {
            lines.push((
                format!("/agent {id} output shows the latest command output"),
                Tint::Dim,
            ));
        }
        for l in &a.log {
            let tint = if l.starts_with("$ ") || l.starts_with('✎') {
                Tint::Bold
            } else if l.starts_with("! ") {
                Tint::Yellow
            } else {
                Tint::Dim
            };
            lines.push((l.clone(), tint));
        }
        if !a.text.trim().is_empty() {
            lines.push((a.text.trim_end().to_string(), Tint::Plain));
        }
        Some(lines)
    }

    pub fn output(&self, id: AgentId) -> Option<Vec<(String, Tint)>> {
        let (command, text) = self
            .agents
            .iter()
            .find(|a| a.id == id)?
            .last_output
            .as_ref()?;
        let mut out = vec![(format!("#{id} $ {command}"), Tint::Bold)];
        if text.trim().is_empty() {
            out.push(("The command produced no output.".into(), Tint::Dim));
        } else {
            out.extend(text.lines().map(|line| (line.to_string(), Tint::Plain)));
        }
        Some(out)
    }

    /// The reports of agents `ids`, one after another, for /compare (an
    /// agent at work shows how far it is). Err names a number that isn't
    /// an agent.
    pub fn compare(&self, ids: &[AgentId]) -> Result<Vec<(String, Tint)>, AgentId> {
        let mut lines = Vec::new();
        for &id in ids {
            let a = self.agents.iter().find(|a| a.id == id).ok_or(id)?;
            if !lines.is_empty() {
                lines.push((String::new(), Tint::Plain));
            }
            if a.report.is_some() {
                lines.extend(report_lines(a));
            } else {
                lines.push((
                    format!(
                        "╭─ #{} {} · {} · {} steps so far · {}",
                        a.id,
                        a.tier,
                        a.status.word(),
                        a.steps,
                        took(a.elapsed())
                    ),
                    Tint::Dim,
                ));
                let last = if a.doing.is_empty() {
                    "no report yet".to_string()
                } else {
                    format!("last: {}", a.doing)
                };
                lines.push((format!("╰─ {last}"), Tint::Dim));
            }
        }
        Ok(lines)
    }

    /// The agents, for the chat model's instructions: so "how is #2 going?"
    /// has an answer. "" when there are none.
    pub fn roster(&self, except: Option<AgentId>) -> String {
        let mut s = String::new();
        for a in self.agents.iter().filter(|a| Some(a.id) != except) {
            s.push_str(&format!(
                "- #{} {} ({}), {} after {}: \"{}\"",
                a.id,
                a.tier,
                a.model,
                a.status.word(),
                took(a.elapsed()),
                short(&a.task, 200)
            ));
            if a.status.active() && !a.doing.is_empty() {
                s.push_str(&format!("; last: {}", a.doing));
            }
            if let Some(r) = &a.report
                && !r.text.is_empty()
            {
                s.push_str(&format!(". Report: {}", short(&r.text, REPORT_CHARS)));
            }
            s.push('\n');
        }
        if s.is_empty() {
            return s;
        }
        format!("Background agents in this chat:\n{s}")
    }

    /// The instructions for agent `id` about its place in the chat.
    pub fn agent_work(&self, id: AgentId) -> String {
        let mut s = format!(
            "You are background agent #{id}: you work while the user goes on chatting, and they see your last \
             message as your report, so make it complete and short. Other agents may be working in this \
             project at the same time: don't change files another agent is working on. You can't start other \
             agents or leave work running in the background: do the work yourself, or say in your report what \
             is left. The user may send you messages while you work; they reach you between steps.\n"
        );
        s.push_str(&self.roster(Some(id)));
        s
    }
}

/// Agents shown in the strip; earlier ones are counted.
const STRIP_AGENTS: usize = 6;

/// An agent in the strip: `#6 search ◐ 3 calls` (level 0), `#6 search ◐`
/// (1), `#6◐` (2).
fn chip(a: &Agent, level: usize, ascii: bool) -> String {
    let mark = match (a.status, ascii) {
        (Status::Queued, false) => "·",
        (Status::Running, false) => "◐",
        (Status::Waiting, _) => "?",
        (Status::Done, false) => "✓",
        (Status::Failed, false) => "✗",
        (Status::Stopped, false) => "■",
        (Status::Queued, true) => ".",
        (Status::Running, true) => "*",
        (Status::Done, true) => "v",
        (Status::Failed, true) => "x",
        (Status::Stopped, true) => "-",
    };
    if level == 2 {
        return format!("#{}{mark}", a.id);
    }
    let name = if a.stage.is_empty() {
        // "complex·claude": the agent's name says more than the tier
        a.tier.rsplit('·').next().unwrap_or(&a.tier).to_string()
    } else {
        a.stage.clone()
    };
    let mut s = format!("#{} {name} {mark}", a.id);
    if level == 0 {
        match a.status {
            Status::Running => s.push_str(&format!(" {} calls", a.steps)),
            Status::Waiting => s.push_str(" waiting"),
            Status::Queued => s.push_str(" queued"),
            _ => {}
        }
    }
    if a.unread > 0 {
        s.push_str(&format!(" {}{}", if ascii { "msg" } else { "✉" }, a.unread));
    }
    s
}

/// How a report's outcome reads.
fn outcome_word(outcome: &str) -> &'static str {
    match outcome {
        "ok" => "done",
        "step_limit" => "stopped at the step limit",
        "stuck" => "stuck",
        "provider_error" => "the model failed",
        _ => "failed",
    }
}

/// An approval that isn't one of the hard limits (those always ask).
fn ordinary(q: &Question) -> bool {
    let why = match q {
        Question::Approve(OwnedAsk::Command { why, .. }) => why,
        Question::Approve(OwnedAsk::File { why, .. }) => why,
        _ => return false,
    };
    !why.starts_with("Always asked")
}

/// The reason in "n <why>" or "no, <why>" (None: not a refusal with one).
fn refusal(text: &str) -> Option<&str> {
    let lower = text.to_lowercase();
    for p in ["no,", "no ", "n,", "n "] {
        if lower.starts_with(p) {
            return Some(text[p.len()..].trim());
        }
    }
    None
}

/// The report of a finished agent, as printed in the chat.
fn report_lines(a: &Agent) -> Vec<(String, Tint)> {
    let Some(r) = &a.report else {
        return Vec::new();
    };
    let word = outcome_word(&r.outcome);
    let head = format!(
        "╭─ #{} {} · {} · {} steps · ${:.4}{} · {}",
        a.id,
        a.tier,
        word,
        r.steps,
        r.cost,
        if r.unpriced { "+" } else { "" },
        took(a.elapsed())
    );
    let tint = if r.outcome == "ok" {
        tier_tint(&a.tier)
    } else {
        Tint::Red
    };
    let mut lines = vec![(head, tint)];
    let body = if !r.text.is_empty() {
        r.text.clone()
    } else if let Some(e) = &r.error {
        format!("Error: {e}")
    } else {
        // no answer: what it said last
        a.log
            .iter()
            .rev()
            .find(|l| l.starts_with("· "))
            .cloned()
            .unwrap_or_else(|| "(no report)".into())
    };
    let body = crate::render::markdown(body.trim());
    lines.extend(body.into_iter().map(|(l, t)| {
        if l.is_empty() {
            ("│".to_string(), Tint::Dim)
        } else {
            (format!("│ {l}"), t)
        }
    }));
    lines.push((
        format!("╰─ /agent {} shows everything it did", a.id),
        Tint::Dim,
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use omx_core::tools::ExecResult;

    fn hub_with(n: u32) -> Hub {
        let mut h = Hub::new();
        for id in 1..=n {
            h.agents.push(Agent {
                id,
                tier: if id % 2 == 1 { "simple" } else { "complex" }.into(),
                model: "x/m".into(),
                task: format!("task {id}"),
                task_id: format!("t{id}"),
                status: Status::Running,
                started: Instant::now(),
                ended: None,
                doing: String::new(),
                steps: 0,
                cost: 0.0,
                unpriced: false,
                last_output: None,
                log: Vec::new(),
                text: String::new(),
                report: None,
                handle: None,
                running: None,
                auto: false,
                stage: String::new(),
                chain: None,
                inbox: None,
                unread: 0,
                changes: String::new(),
            });
        }
        h
    }

    // A chat's world for agents that really run, on the mock provider.
    use omx_core::agent::Ctx;
    use omx_core::config::{Config, Routing};
    use omx_core::llm::mock::MockProvider;
    use omx_core::store::Store;
    use omx_core::tools::{ToolEnv, bash};
    use std::sync::Arc;

    const SIMPLE: &str = "anthropic/claude-haiku-4-5";

    struct Rig {
        _dir: tempfile::TempDir,
        env: AgentEnv,
        provider: Arc<MockProvider>,
        store: Store,
    }

    fn rig(edit: impl FnOnce(&mut Config)) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let mut config = Config {
            routing: Routing {
                conductor: "off".into(),
                simple: SIMPLE.into(),
                complex: String::new(),
            },
            ..Default::default()
        };
        edit(&mut config);
        let provider = Arc::new(MockProvider::new());
        let env = AgentEnv {
            provider: provider.clone(),
            cooldowns: omx_core::providers::Cooldowns::new(),
            command_env: bash::command_env(&config.settings, &[], std::env::vars()),
            config,
            project: omx_core::project::Project::at(root.canonicalize().unwrap(), false),
            omx_home: dir.path().join(".omx"),
            mask: omx_core::security::SecretMask::default(),
            db: dir.path().join(".omx/omx.db"),
            session_id: "s1".into(),
            retry_delay: Duration::from_millis(1),
        };
        let store = Store::open(&env.db).unwrap();
        Rig {
            _dir: dir,
            env,
            provider,
            store,
        }
    }

    impl Rig {
        fn begin(&mut self, task: &str) -> Begun {
            let env = &self.env;
            let ctx = Ctx {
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
            };
            omx_core::tiers::begin_tier(
                &ctx,
                &mut self.store,
                &Session::new("s1"),
                task,
                omx_core::router::Tier::Simple,
            )
            .unwrap()
        }

        /// A chain of `stages` (title, reviews?) on `task`, started in `h`.
        fn chain(&mut self, h: &mut Hub, task: &str, stages: &[(&str, bool)]) {
            let first = h.next_id();
            for (title, review) in stages {
                let mut b = self.begin(task);
                b.read_only = *title != "code" && *title != "answer";
                b.review = *review;
                h.start_stage(
                    self.env.clone(),
                    Session::new("s1"),
                    b,
                    first,
                    title,
                    *review,
                );
            }
        }
    }

    /// Take in what the agents send until `done` holds (or fail after 10s).
    async fn wait(h: &mut Hub, done: impl Fn(&Hub) -> bool) {
        for _ in 0..2000 {
            h.drain();
            if done(h) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out: {:?}", h.list());
    }

    fn status_of(h: &Hub, id: AgentId) -> Status {
        h.agents.iter().find(|a| a.id == id).unwrap().status
    }

    fn texts(lines: &[(String, Tint)]) -> String {
        lines
            .iter()
            .map(|(l, _)| l.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn chain_starts_the_next_stage_on_a_report() {
        let mut r = rig(|_| {});
        r.provider
            .text(SIMPLE, "Found it: prices are in src/pricing.rs.");
        r.provider.text(SIMPLE, "Opus is priced in src/pricing.rs.");
        let mut h = Hub::new();
        r.chain(
            &mut h,
            "how is Opus priced?",
            &[("search", false), ("answer", false)],
        );
        // the second stage waits for the first
        assert_eq!(status_of(&h, 2), Status::Queued);
        assert_eq!(
            h.strip(false)[0],
            "#1 search ◐ 0 calls → #2 answer · queued"
        );
        wait(&mut h, |h| status_of(h, 2) == Status::Done).await;
        let calls = r.provider.calls();
        assert_eq!(calls.len(), 2);
        // the search only read: the shell is its only tool
        assert!(calls[0].tools.iter().all(|t| t.name == "execute_bash"));
        // the answer starts from the search's report
        let sys = &calls[1].messages[0].content;
        assert!(sys.contains("The report of #1 (search)"), "{sys}");
        assert!(sys.contains("prices are in src/pricing.rs"), "{sys}");
        assert!(!calls[0].messages[0].content.contains("The report of"));
        let out = texts(&h.take_output());
        assert!(
            out.contains("· #2 answer starts from #1's report."),
            "{out}"
        );
        assert_eq!(h.strip(false)[0], "#1 search ✓ → #2 answer ✓");
    }

    #[tokio::test]
    async fn review_stage_gets_the_diff() {
        let mut r = rig(|c| c.settings.autonomy = omx_core::config::Autonomy::Autonomous);
        r.provider.tool_call(
            SIMPLE,
            "c1",
            "write_file",
            serde_json::json!({"path": "a.rs", "content": "fn a() {}\n"}),
        );
        r.provider.text(SIMPLE, "Wrote a.rs.");
        r.provider.text(SIMPLE, "Looks fine.");
        let mut h = Hub::new();
        r.chain(&mut h, "add fn a", &[("code", false), ("review", true)]);
        wait(&mut h, |h| status_of(h, 2) == Status::Done).await;
        let calls = r.provider.calls();
        let sys = &calls.last().unwrap().messages[0].content;
        assert!(sys.contains("The changes #1 made"), "{sys}");
        assert!(sys.contains("create a.rs"), "{sys}");
    }

    #[tokio::test]
    async fn failed_stage_stops_the_chain() {
        let mut r = rig(|_| {});
        r.provider.error(
            SIMPLE,
            omx_core::llm::LlmError::new("bad request").with_status(400),
        );
        let mut h = Hub::new();
        r.chain(
            &mut h,
            "how is Opus priced?",
            &[("search", false), ("answer", false)],
        );
        let queued = h.agents[1].task_id.clone();
        wait(&mut h, |h| status_of(h, 1) != Status::Running).await;
        assert_eq!(status_of(&h, 2), Status::Stopped);
        assert_eq!(h.take_dropped(), vec![queued]);
        let out = texts(&h.take_output());
        assert!(out.contains("Chain stopped at #1 search"), "{out}");
        // only the first stage called a model
        assert_eq!(r.provider.calls().len(), 1);
    }

    #[tokio::test]
    async fn stopping_a_stage_stops_the_stages_after_it() {
        let mut r = rig(|_| {});
        let mut h = Hub::new();
        r.chain(&mut h, "t", &[("search", false), ("answer", false)]);
        let queued = h.agents[1].task_id.clone();
        assert!(h.stop(1).is_some());
        assert_eq!(status_of(&h, 2), Status::Stopped);
        assert_eq!(h.take_dropped(), vec![queued]);
        assert!(texts(&h.take_output()).contains("Chain stopped at #1 search: you stopped it"));
    }

    #[tokio::test]
    async fn stopping_all_marks_every_stage() {
        let mut r = rig(|_| {});
        let mut h = Hub::new();
        r.chain(
            &mut h,
            "t",
            &[("search", false), ("answer", false), ("review", true)],
        );
        let tasks: Vec<String> = h.agents.iter().map(|a| a.task_id.clone()).collect();
        let mut stopped = h.stop_all();
        stopped.sort();
        let mut want = tasks.clone();
        want.sort();
        assert_eq!(stopped, want);
        assert!(h.take_dropped().is_empty());
        assert!(h.agents.iter().all(|a| a.status == Status::Stopped));
    }

    #[tokio::test]
    async fn message_continues_a_finished_agent() {
        let mut r = rig(|_| {});
        r.provider.text(SIMPLE, "Fixed the bug.");
        r.provider.text(SIMPLE, "Tests pass.");
        let mut h = Hub::new();
        let b = r.begin("fix the bug");
        h.start(r.env.clone(), Session::new("s1"), b);
        wait(&mut h, |h| status_of(h, 1) == Status::Done).await;
        let Sent::Continue(again) = h.send(1, "now run the tests") else {
            panic!("a finished agent goes on");
        };
        assert_eq!((again.id, again.role.as_str()), (1, "simple"));
        assert!(again.before.contains("fix the bug") && again.before.contains("Fixed the bug."));
        let mut b = r.begin("now run the tests");
        b.work.push_str(&again.before);
        h.restart(1, r.env.clone(), Session::new("s1"), b);
        assert_eq!(h.ids(), vec![1]);
        wait(&mut h, |h| status_of(h, 1) == Status::Done).await;
        let a = &h.agents[0];
        assert_eq!(a.task, "now run the tests");
        assert!(a.log.iter().any(|l| l == "· new task: now run the tests"));
        assert_eq!(a.report.as_ref().unwrap().text, "Tests pass.");
        let sys = &r.provider.calls()[1].messages[0].content;
        assert!(sys.contains("Fixed the bug."), "{sys}");
    }

    #[test]
    fn message_to_a_failed_agent_is_refused() {
        let mut h = hub_with(3);
        h.agents[0].status = Status::Failed;
        h.agents[1].status = Status::Stopped;
        let Sent::Refused(why) = h.send(1, "try again") else {
            panic!("refused");
        };
        assert!(
            why.contains("#1 failed") && why.contains("new request"),
            "{why}"
        );
        assert!(matches!(h.send(2, "x"), Sent::Refused(w) if w.contains("stopped")));
        assert!(matches!(h.send(9, "x"), Sent::Refused(w) if w.contains("no agent #9")));
        // running, but nothing to send it on
        assert!(matches!(h.send(3, "x"), Sent::Refused(_)));
    }

    #[test]
    fn a_message_shows_on_the_chip_until_it_is_read() {
        let mut h = hub_with(1);
        let (tx, _rx) = mpsc::unbounded_channel();
        h.agents[0].inbox = Some(tx);
        assert_eq!(h.send(1, "also the tests"), Sent::Delivered);
        assert!(h.strip(false)[0].ends_with("✉1"), "{:?}", h.strip(false));
        send(
            &mut h,
            AgentMsg::Event(1, Event::MessageRead("also the tests".into())),
        );
        assert!(!h.strip(false)[0].contains('✉'));
    }

    #[test]
    fn strip_shows_a_chain_in_order() {
        let mut h = hub_with(3);
        for a in h.agents.iter_mut().take(2) {
            a.chain = Some(1);
        }
        h.agents[0].stage = "search".into();
        h.agents[0].steps = 3;
        h.agents[1].stage = "answer".into();
        h.agents[1].status = Status::Queued;
        h.agents[2].status = Status::Waiting;
        let strip = h.strip(false);
        assert_eq!(
            strip,
            vec![
                "#1 search ◐ 3 calls → #2 answer · queued · #3 simple ? waiting",
                "#1 search ◐ → #2 answer · · #3 simple ?",
                "#1◐ → #2· #3?",
            ]
        );
        assert_eq!(h.strip_tint(), Tint::Yellow);
        h.selected = Some(2);
        assert!(h.strip(false)[0].contains("[#2 answer · queued]"));
        assert!(Hub::new().strip(false).is_empty());
    }

    #[test]
    fn strip_is_ascii_without_colors() {
        let mut h = hub_with(6);
        h.agents[0].chain = Some(1);
        h.agents[1].chain = Some(1);
        let marks = [
            Status::Done,
            Status::Queued,
            Status::Running,
            Status::Waiting,
            Status::Failed,
            Status::Stopped,
        ];
        for (a, s) in h.agents.iter_mut().zip(marks) {
            a.status = s;
        }
        let short = &h.strip(true)[2];
        assert_eq!(short, "#1v -> #2. #3* #4? #5x #6-");
        assert!(
            h.strip(true).iter().all(|s| s.is_ascii()),
            "{:?}",
            h.strip(true)
        );
    }

    #[test]
    fn the_strip_keeps_the_newest_agents() {
        let h = hub_with(8);
        let strip = &h.strip(false)[2];
        assert!(strip.starts_with("+2 earlier #3◐"), "{strip}");
    }

    #[test]
    fn pretend_hand_off_is_marked() {
        let mut h = hub_with(1);
        send(
            &mut h,
            AgentMsg::Done(
                1,
                Report {
                    outcome: "ok".into(),
                    text:
                        "I've loaded the doc. Now I'll dispatch a background agent to implement it."
                            .into(),
                    ..Default::default()
                },
            ),
        );
        let out = h.take_output();
        let line = out.last().unwrap();
        assert!(
            line.0
                .starts_with("#1 says it started an agent, but none was started"),
            "{line:?}"
        );
        assert_eq!(line.1, Tint::Yellow);
    }

    #[test]
    fn honest_report_is_not_marked() {
        let mut h = hub_with(1);
        send(
            &mut h,
            AgentMsg::Done(
                1,
                Report {
                    outcome: "ok".into(),
                    text: "agent #5 wrote the guide; I didn't change any code".into(),
                    ..Default::default()
                },
            ),
        );
        assert!(!texts(&h.take_output()).contains("says it started an agent"));
    }

    fn send(h: &mut Hub, m: AgentMsg) {
        h.tx.send(m).unwrap();
        assert!(h.drain());
    }

    #[test]
    fn events_fill_the_panel_and_the_log() {
        let mut h = hub_with(1);
        send(
            &mut h,
            AgentMsg::Event(1, Event::Text("Plan: 1. test".into())),
        );
        send(
            &mut h,
            AgentMsg::Event(1, Event::ToolStarted("execute_bash".into())),
        );
        send(
            &mut h,
            AgentMsg::Event(1, Event::Command("cargo test".into())),
        );
        send(
            &mut h,
            AgentMsg::Event(
                1,
                Event::CommandDone(ExecResult {
                    stdout: "ok".into(),
                    stderr: String::new(),
                    exit_code: 1,
                    ..Default::default()
                }),
            ),
        );
        let panel = h.panel(0);
        assert_eq!(panel.len(), 1);
        assert!(
            panel[0]
                .0
                .starts_with("◓ #1 simple · task 1 · Run cargo test · 0 calls · $0.0000 · 0s"),
            "{panel:?}"
        );
        assert_eq!(h.output(1).unwrap()[1].0, "ok");
        let log = h.detail(1).unwrap();
        let text: Vec<&str> = log.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            &text[3..],
            ["Plan: 1. test", "$ cargo test", "  ok", "  exit 1"]
        );
        // the chat sees the plan and one line per step as they happen
        let out: Vec<(String, Tint)> = h.take_output();
        assert_eq!(
            out,
            [
                ("#1 ┊ Plan: 1. test".to_string(), Tint::Dim),
                ("#1 ✗ Run    cargo test · exit 1".to_string(), Tint::Yellow),
            ]
        );
        assert!(!h.drain(), "nothing new");
    }

    #[test]
    fn questions_wait_in_order_and_answers_go_back() {
        let mut h = hub_with(2);
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        let cmd = |c: &str| {
            Question::Approve(OwnedAsk::Command {
                command: c.into(),
                why: "a command".into(),
                outside: vec![],
            })
        };
        send(&mut h, AgentMsg::Ask(2, cmd("make"), tx1));
        send(
            &mut h,
            AgentMsg::Ask(
                1,
                Question::Costlier {
                    model: "a".into(),
                    why: "stuck".into(),
                    alt: "b".into(),
                },
                tx2,
            ),
        );
        assert_eq!(h.agents[1].status, Status::Waiting);
        assert!(h.panel(0)[1].0.starts_with("? #2 complex"));
        let p = h.prompt().unwrap();
        assert_eq!(p.lines[0].0, "#2 complex wants to run: make");
        assert!(p.placeholder.starts_with("y to allow"));
        assert!(!h.is_answer("how is it going?"), "a message, not an answer");
        assert!(h.is_answer("y") && h.is_answer("") && h.is_answer("N, not now"));
        h.answer("n not now");
        assert_eq!(
            rx1.try_recv().unwrap(),
            Reply::Answer(Answer::Reject("not now".into()))
        );
        assert_eq!(h.agents[1].status, Status::Running);
        let p = h.prompt().unwrap();
        assert_eq!(p.lines[1].0, "Continue on b? Additional charges may apply.");
        h.answer("y");
        assert_eq!(rx2.try_recv().unwrap(), Reply::Yes(true));
        assert!(h.prompt().is_none());
        let out: Vec<String> = h.take_output().into_iter().map(|l| l.0).collect();
        assert_eq!(
            out,
            ["· #2 refused: make (\"not now\")", "· #1 continues on b"]
        );
    }

    #[test]
    fn compare_shows_reports_in_the_order_asked() {
        let mut h = hub_with(2);
        h.agents[0].tier = "complex·claude".into();
        h.agents[1].tier = "complex·gpt".into();
        send(
            &mut h,
            AgentMsg::Done(
                2,
                Report {
                    outcome: "ok".into(),
                    tier: "complex·gpt".into(),
                    model: "x/gpt".into(),
                    steps: 2,
                    text: "Review: fine.".into(),
                    ..Default::default()
                },
            ),
        );
        let lines = h.compare(&[2, 1]).unwrap();
        assert!(lines[0].0.starts_with("╭─ #2 complex·gpt · done · 2 steps"));
        assert!(lines.iter().any(|l| l.0 == "│ Review: fine."));
        let running = lines
            .iter()
            .position(|l| l.0.starts_with("╭─ #1 complex·claude · running"))
            .unwrap();
        assert_eq!(lines[running + 1].0, "╰─ no report yet");
        assert_eq!(h.compare(&[1, 9]), Err(9));
        // the wider label still lines up in /agents
        assert!(h.list()[0].0.starts_with("#1 complex·claude running"));
    }

    #[test]
    fn a_finished_agent_prints_its_report_and_joins_the_roster() {
        let mut h = hub_with(2);
        send(
            &mut h,
            AgentMsg::Done(
                2,
                Report {
                    outcome: "ok".into(),
                    tier: "complex".into(),
                    model: "x/strong".into(),
                    steps: 3,
                    cost: 0.0123,
                    text: "Fixed the tests.\nAll pass.".into(),
                    ..Default::default()
                },
            ),
        );
        assert_eq!(h.running(), 1);
        let out = h.take_output();
        assert!(
            out[0]
                .0
                .starts_with("╭─ #2 complex · done · 3 steps · $0.0123 · ")
        );
        assert_eq!(out[1].0, "│ Fixed the tests.");
        assert_eq!(out[2].0, "│ All pass.");
        assert_eq!(out[3].0, "╰─ /agent 2 shows everything it did");
        let roster = h.roster(None);
        assert!(roster.contains("#2 complex (x/strong), done"), "{roster}");
        assert!(roster.contains("Report: Fixed the tests. All pass."));
        assert!(h.agent_work(3).contains("#1 simple"));
        assert!(!h.agent_work(1).contains("- #1 "));
        // the chat asks for a next-prompt suggestion once per report
        assert_eq!(h.take_finished(), vec![2]);
        assert!(h.take_finished().is_empty());
    }

    #[test]
    fn answering_a_allows_the_rest_of_the_task_but_not_the_hard_limits() {
        let mut h = hub_with(2);
        let ask = |c: &str, why: &str| {
            Question::Approve(OwnedAsk::Command {
                command: c.into(),
                why: why.into(),
                outside: vec![],
            })
        };
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        let (tx3, mut rx3) = oneshot::channel();
        send(
            &mut h,
            AgentMsg::Ask(1, ask("cargo test", "Supervised: …"), tx1),
        );
        send(&mut h, AgentMsg::Ask(2, ask("make", "Supervised: …"), tx2));
        send(
            &mut h,
            AgentMsg::Ask(1, ask("cargo fmt", "Supervised: …"), tx3),
        );
        assert!(
            h.prompt()
                .unwrap()
                .placeholder
                .contains("a to allow the rest")
        );
        assert!(h.is_answer("a"));
        h.answer("a");
        assert_eq!(rx1.try_recv().unwrap(), Reply::Answer(Answer::Approve));
        assert_eq!(
            rx3.try_recv().unwrap(),
            Reply::Answer(Answer::Approve),
            "waiting one too"
        );
        assert!(rx2.try_recv().is_err(), "another agent still asks");
        assert_eq!(
            h.prompt().unwrap().lines[0].0,
            "#2 complex wants to run: make"
        );
        // later ordinary questions go ahead; hard limits still ask
        let (tx4, mut rx4) = oneshot::channel();
        send(
            &mut h,
            AgentMsg::Ask(1, ask("cargo build", "Supervised: …"), tx4),
        );
        assert_eq!(rx4.try_recv().unwrap(), Reply::Answer(Answer::Approve));
        let (tx5, _rx5) = oneshot::channel();
        send(
            &mut h,
            AgentMsg::Ask(1, ask("rm -rf x", "Always asked: it deletes."), tx5),
        );
        h.answer("y"); // #2's make
        let p = h.prompt().unwrap();
        assert_eq!(p.lines[0].0, "#1 simple wants to run: rm -rf x");
        assert!(!p.placeholder.contains("a to allow"));
        assert!(!h.is_answer("a"));
    }

    #[test]
    fn a_paused_agent_keeps_its_budget_question_open_if_no_alternative_exists() {
        let mut hub = hub_with(1);
        let (tx, mut rx) = oneshot::channel();
        send(
            &mut hub,
            AgentMsg::Ask(
                1,
                Question::StepLimit(omx_core::tools::StepLimit {
                    model: "test-model".into(),
                    allocation: 3,
                    total_steps: 6,
                    cost: 0.014,
                    ..Default::default()
                }),
                tx,
            ),
        );
        let prompt = hub.prompt().unwrap();
        assert!(
            prompt
                .lines
                .iter()
                .any(|(line, _)| line.contains("3 of 3 model calls (6 total)"))
        );
        assert!(
            prompt
                .lines
                .iter()
                .any(|(line, _)| line.contains("$0.0140"))
        );
        assert!(!prompt.lines.iter().any(|(line, _)| line.starts_with("e ")));
        hub.answer("e");
        assert_eq!(hub.prompt().unwrap().key, prompt.key);
        assert!(rx.try_recv().is_err());
        hub.answer("m");
        assert_eq!(rx.try_recv().unwrap(), Reply::Limit(LimitChoice::More(3)));
    }

    #[test]
    fn stopping_drops_its_questions_and_later_messages() {
        let mut h = hub_with(1);
        let (tx, mut rx) = oneshot::channel();
        send(
            &mut h,
            AgentMsg::Ask(
                1,
                Question::StepLimit(omx_core::tools::StepLimit {
                    model: "m".into(),
                    allocation: 8,
                    total_steps: 8,
                    ..Default::default()
                }),
                tx,
            ),
        );
        assert_eq!(h.stop(1), Some("t1".into()));
        assert!(h.prompt().is_none());
        assert!(rx.try_recv().is_err(), "no answer: the agent reads a no");
        assert_eq!(h.stop(1), None, "already stopped");
        send(&mut h, AgentMsg::Done(1, Report::default()));
        assert_eq!(h.agents[0].status, Status::Stopped);
        assert!(h.take_output().is_empty());
        assert!(h.panel(0).is_empty());
    }
}
