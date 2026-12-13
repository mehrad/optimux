//! What `omx report` shows, worked out from the store: how requests were
//! routed and how they went (`tasks`), what each day cost against the
//! all-Complex reference (`usage`), and how routing benchmarks scored
//! (`bench_runs`). No printing here: the CLI draws it.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use chrono::{Duration, Local, NaiveDate, TimeZone};
use regex::Regex;
use rusqlite::params;
use serde::Serialize;

use crate::Result;
use crate::bench::{self, RunRow};
use crate::config::Config;
use crate::store::Store;
use crate::usage::{self, Entry};

/// How the requests since a time were routed, and how they went.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Routing {
    pub tasks: u64,
    /// By the tier (or named agent) each request finished on.
    pub by_tier: BTreeMap<String, u64>,
    pub by_outcome: BTreeMap<String, u64>,
    /// Ran as background agents.
    pub agents: u64,
    pub escalated: u64,
    /// Why requests escalated, most common first (numbers folded to "N").
    pub reasons: Vec<(String, u64)>,
    /// The Conductor gave a tier.
    pub conductor_decided: u64,
    /// ... and the request finished on that tier (no escalation, no pin).
    pub conductor_kept: u64,
    /// The Conductor couldn't decide (failed, or not JSON).
    pub conductor_errors: u64,
}

impl Routing {
    pub fn escalation_rate(&self) -> f64 {
        ratio(self.escalated, self.tasks)
    }

    /// Requests that didn't finish well (anything but "ok", unfinished ones aside).
    pub fn failed(&self) -> u64 {
        self.by_outcome
            .iter()
            .filter(|(o, _)| o.as_str() != "ok" && o.as_str() != "running")
            .map(|(_, n)| n)
            .sum()
    }
}

fn ratio(a: u64, b: u64) -> f64 {
    if b == 0 { 0.0 } else { a as f64 / b as f64 }
}

/// "step limit (30) reached" and "step limit (40) reached" are one reason.
fn fold_reason(r: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\d+").unwrap())
        .replace_all(r.trim(), "N")
        .into_owned()
}

pub fn routing(store: &Store, project: Option<&str>, since: f64) -> Result<Routing> {
    let mut stmt = store.conn().prepare(
        "SELECT kind, tier, conductor_tier, conductor_error, escalated, escalation_reason, outcome
         FROM tasks WHERE ts >= ?1 AND (?2 IS NULL OR project = ?2)",
    )?;
    let mut r = Routing::default();
    let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
    let rows = stmt.query_map(params![since, project], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, i64>(4)? != 0,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
        ))
    })?;
    for row in rows {
        let (kind, tier, conductor_tier, conductor_error, escalated, reason, outcome) = row?;
        r.tasks += 1;
        let tier = tier.unwrap_or_else(|| "unrouted".into());
        *r.by_tier.entry(tier.clone()).or_default() += 1;
        *r.by_outcome
            .entry(outcome.unwrap_or_else(|| "running".into()))
            .or_default() += 1;
        r.agents += (kind.as_deref() == Some("agent")) as u64;
        if escalated {
            r.escalated += 1;
            *reasons
                .entry(fold_reason(reason.as_deref().unwrap_or("")))
                .or_default() += 1;
        }
        if let Some(ct) = conductor_tier {
            r.conductor_decided += 1;
            r.conductor_kept += (ct == tier.split('·').next().unwrap_or(&tier)) as u64;
        }
        r.conductor_errors += conductor_error.is_some() as u64;
    }
    let mut reasons: Vec<_> = reasons.into_iter().collect();
    reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    r.reasons = reasons;
    Ok(r)
}

/// One local day of model calls.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Day {
    /// YYYY-MM-DD, local time.
    pub date: String,
    pub calls: u64,
    /// Calls with a known price.
    pub cost: f64,
    /// Calls with no known API price (plan allowance aside): `cost` leaves them out.
    pub unpriced: u64,
    /// Of the calls savings can measure: what they cost, and what they
    /// would have cost on the reference (Complex) model.
    pub spent: f64,
    pub reference: f64,
    /// Calls by role (conductor, simple, complex, bench ...).
    pub by_role: BTreeMap<String, u64>,
    /// Cost of the calls with a known price, by model.
    pub cost_by_model: BTreeMap<String, f64>,
}

impl Day {
    pub fn saved(&self) -> f64 {
        self.reference - self.spent
    }
}

fn local_date(ts: f64) -> Option<NaiveDate> {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|d| d.date_naive())
}

/// The `days` local days up to `now`, oldest first, empty days included.
pub fn daily(config: &Config, entries: &[Entry], days: u32, now: f64) -> Vec<Day> {
    let Some(today) = local_date(now) else {
        return Vec::new();
    };
    let days = days.max(1) as i64;
    let first = today - Duration::days(days - 1);
    let mut out: Vec<Day> = (0..days)
        .map(|i| Day {
            date: (first + Duration::days(i)).to_string(),
            ..Default::default()
        })
        .collect();
    let index = |ts: f64| -> Option<usize> {
        let d = local_date(ts)?;
        let i = (d - first).num_days();
        (0..days).contains(&i).then_some(i as usize)
    };
    for e in entries {
        if let Some(i) = index(e.ts) {
            let day = &mut out[i];
            day.calls += 1;
            match e.cost {
                Some(c) => {
                    day.cost += c;
                    *day.cost_by_model.entry(e.model.clone()).or_default() += c;
                }
                None if !crate::pricing::is_subscription(&e.model) => day.unpriced += 1,
                None => {}
            }
            *day.by_role.entry(e.role.clone()).or_default() += 1;
        }
    }
    let sv = usage::savings(config, entries);
    for day in &mut out {
        if let Some(s) = sv.by_day.get(&day.date) {
            day.spent = s.spent;
            day.reference = s.reference;
        }
    }
    out
}

/// What one model's calls in the period used and cost.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ModelSpend {
    pub model: String,
    pub calls: u64,
    pub prompt_tokens: u64,
    /// Of `prompt_tokens`: read from the provider's cache.
    pub cached_tokens: u64,
    /// Of `prompt_tokens`: written to the provider's cache.
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    /// Of the calls with a known price.
    pub cost: f64,
    /// `cost` split by kind of token (None when the model has no price
    /// now). Scaled to the stored costs, so it adds up to `cost`.
    pub parts: Option<crate::pricing::CostParts>,
    /// Calls with no known API price (plan allowance aside).
    pub unpriced: u64,
}

/// One request (a task) and what its model calls cost.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TaskSpend {
    pub id: String,
    pub ts: f64,
    pub project: String,
    /// "chat" or "agent".
    pub kind: String,
    /// The tier (or named agent) it finished on.
    pub tier: String,
    pub model: String,
    pub use_case: String,
    pub outcome: String,
    /// What was asked, shortened; None for tasks from before omx saved it.
    pub request: Option<String>,
    pub calls: u64,
    pub steps: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub cost: f64,
    pub duration_ms: Option<u64>,
}

/// Where the period's money went, request by request.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Spending {
    /// By model, most expensive first.
    pub models: Vec<ModelSpend>,
    /// The most expensive requests, most expensive first.
    pub top: Vec<TaskSpend>,
    /// Requests with a model call in the period, and what they cost together.
    pub requests: u64,
    pub requests_cost: f64,
    /// Calls not made for a request (Conductor overhead aside, the
    /// benchmark, suggestions ...), by role: (calls, cost).
    pub other: BTreeMap<String, (u64, f64)>,
    /// By project, the most expensive first.
    pub projects: Vec<ProjectSpend>,
    /// The most expensive chats, the most expensive first.
    pub chats: Vec<ChatSpend>,
}

/// One project's calls and cost.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ProjectSpend {
    pub project: String,
    pub calls: u64,
    pub requests: u64,
    pub cost: f64,
}

/// One chat (a session) and its requests: what a single sitting cost.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ChatSpend {
    pub session: String,
    pub project: String,
    /// The first and the last call.
    pub first: f64,
    pub last: f64,
    pub requests: u64,
    pub calls: u64,
    pub cost: f64,
    /// The most requests that were running at once (agents in parallel).
    pub parallel: u64,
    /// Requests that didn't finish well, and what they cost.
    pub failed: u64,
    pub failed_cost: f64,
    /// Cost by model, the most first.
    pub models: Vec<(String, f64)>,
    /// The largest input of a single call: how big a context got.
    pub biggest_context: u64,
    /// The longest request, from its first call to its last.
    pub longest_ms: u64,
}

/// How many chats the report lists by cost.
pub const TOP_CHATS: usize = 5;

/// How many requests the report lists by cost.
pub const TOP_REQUESTS: usize = 10;

pub fn spending(store: &Store, config: &Config, entries: &[Entry], top: usize) -> Result<Spending> {
    let mut models: BTreeMap<String, ModelSpend> = BTreeMap::new();
    let mut raw_parts: BTreeMap<String, crate::pricing::CostParts> = BTreeMap::new();
    let mut tasks: BTreeMap<String, TaskSpend> = BTreeMap::new();
    let mut other: BTreeMap<String, (u64, f64)> = BTreeMap::new();
    for e in entries {
        let m = models.entry(e.model.clone()).or_insert_with(|| ModelSpend {
            model: e.model.clone(),
            ..Default::default()
        });
        m.calls += 1;
        m.prompt_tokens += e.usage.prompt_tokens;
        m.cached_tokens += e.usage.cached_tokens;
        m.cache_write_tokens += e.usage.cache_write_tokens;
        m.completion_tokens += e.usage.completion_tokens;
        match e.cost {
            Some(c) => {
                m.cost += c;
                if let (_, Some(p)) = crate::pricing::prices_for(config, &e.model) {
                    raw_parts
                        .entry(e.model.clone())
                        .or_default()
                        .add(&crate::pricing::cost_parts(&p, &e.usage));
                }
            }
            None if !crate::pricing::is_subscription(&e.model) => m.unpriced += 1,
            None => {}
        }
        let cost = e.cost.unwrap_or(0.0);
        match &e.task_id {
            Some(id) => {
                let t = tasks.entry(id.clone()).or_insert_with(|| TaskSpend {
                    id: id.clone(),
                    ..Default::default()
                });
                t.calls += 1;
                t.prompt_tokens += e.usage.prompt_tokens;
                t.cached_tokens += e.usage.cached_tokens;
                t.completion_tokens += e.usage.completion_tokens;
                t.cost += cost;
            }
            None => {
                let o = other.entry(e.role.clone()).or_default();
                o.0 += 1;
                o.1 += cost;
            }
        }
    }
    for (model, parts) in raw_parts {
        let m = models
            .get_mut(&model)
            .expect("a model with parts has calls");
        let total = parts.total();
        // the stored costs are what was charged; today's prices only split them
        let k = if total > 0.0 { m.cost / total } else { 0.0 };
        m.parts = Some(crate::pricing::CostParts {
            input: parts.input * k,
            cache_read: parts.cache_read * k,
            cache_write: parts.cache_write * k,
            output: parts.output * k,
        });
    }
    let mut models: Vec<ModelSpend> = models.into_values().collect();
    models.sort_by(|a, b| b.cost.total_cmp(&a.cost).then(b.calls.cmp(&a.calls)));
    let requests = tasks.len() as u64;
    let requests_cost = tasks.values().map(|t| t.cost).sum();
    let mut ranked: Vec<TaskSpend> = tasks.into_values().collect();
    ranked.sort_by(|a, b| {
        b.cost
            .total_cmp(&a.cost)
            .then(b.prompt_tokens.cmp(&a.prompt_tokens))
    });
    let mut stmt = store.conn().prepare(
        "SELECT ts, project, kind, tier, model, use_case, outcome, request, steps, duration_ms
         FROM tasks WHERE id = ?1",
    )?;
    for t in &mut ranked {
        let row = stmt.query_row(params![t.id], |r| {
            Ok((
                r.get::<_, f64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
            ))
        });
        match row {
            Ok((ts, project, kind, tier, model, use_case, outcome, request, steps, ms)) => {
                t.ts = ts;
                t.project = project.unwrap_or_default();
                t.kind = kind.unwrap_or_default();
                t.tier = tier.unwrap_or_default();
                t.model = model.unwrap_or_default();
                t.use_case = use_case.unwrap_or_default();
                t.outcome = outcome.unwrap_or_else(|| "running".into());
                t.request = request.filter(|r| !r.trim().is_empty());
                t.steps = steps.unwrap_or(0).max(0) as u64;
                t.duration_ms = ms.map(|d| d.max(0) as u64);
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let chats = chats(entries, &ranked);
    ranked.truncate(top);
    Ok(Spending {
        models,
        top: ranked,
        requests,
        requests_cost,
        other,
        projects: projects(entries),
        chats,
    })
}

/// Local midnight `days - 1` days before `now`: where a period of `days`
/// days starts.
fn period_start(days: u32, now: f64) -> f64 {
    local_date(now)
        .and_then(|d| d.checked_sub_signed(Duration::days(days as i64 - 1)))
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|d| Local.from_local_datetime(&d).earliest())
        .map(|d| d.timestamp() as f64)
        .unwrap_or(now - days as f64 * 86400.0)
}

/// Every request of a period with each of its model calls, for
/// `omx report --browse`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Browse {
    pub days: u32,
    /// All of them, most expensive first.
    pub requests: Vec<TaskSpend>,
    /// Each request's calls, oldest first, by task id.
    pub calls: BTreeMap<String, Vec<Entry>>,
    /// By model, most expensive first.
    pub models: Vec<ModelSpend>,
    /// Calls not made for a request, by role: (calls, cost).
    pub other: BTreeMap<String, (u64, f64)>,
}

/// [`Browse`] of the last `days` days, for one project or all.
pub fn browse(
    store: &Store,
    config: &Config,
    project: Option<&str>,
    days: u32,
    now: f64,
) -> Result<Browse> {
    let days = days.max(1);
    let entries = usage::read_entries(store, project, period_start(days, now))?;
    let s = spending(store, config, &entries, usize::MAX)?;
    let mut calls: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    for e in entries {
        if let Some(id) = e.task_id.clone() {
            calls.entry(id).or_default().push(e);
        }
    }
    Ok(Browse {
        days,
        requests: s.top,
        calls,
        models: s.models,
        other: s.other,
    })
}

fn projects(entries: &[Entry]) -> Vec<ProjectSpend> {
    let mut by: BTreeMap<&str, (ProjectSpend, std::collections::BTreeSet<&str>)> = BTreeMap::new();
    for e in entries {
        let (p, tasks) = by.entry(e.project.as_str()).or_insert_with(|| {
            (
                ProjectSpend {
                    project: e.project.clone(),
                    ..Default::default()
                },
                Default::default(),
            )
        });
        p.calls += 1;
        p.cost += e.cost.unwrap_or(0.0);
        if let Some(t) = &e.task_id {
            tasks.insert(t);
        }
    }
    let mut out: Vec<ProjectSpend> = by
        .into_values()
        .map(|(mut p, tasks)| {
            p.requests = tasks.len() as u64;
            p
        })
        .collect();
    out.sort_by(|a, b| b.cost.total_cmp(&a.cost).then(b.calls.cmp(&a.calls)));
    out
}

/// Requests grouped by the chat they ran in, the most expensive first.
/// `tasks` must carry each request's outcome.
fn chats(entries: &[Entry], tasks: &[TaskSpend]) -> Vec<ChatSpend> {
    let outcome: BTreeMap<&str, &str> = tasks
        .iter()
        .map(|t| (t.id.as_str(), t.outcome.as_str()))
        .collect();
    // each request's span and chat, from its calls
    let mut spans: BTreeMap<&str, (&str, f64, f64, f64)> = BTreeMap::new();
    let mut chats: BTreeMap<&str, ChatSpend> = BTreeMap::new();
    let mut models: BTreeMap<&str, BTreeMap<String, f64>> = BTreeMap::new();
    for e in entries {
        let Some(task) = e.task_id.as_deref() else {
            continue;
        };
        let end = e.ts + e.duration_ms.unwrap_or(0) as f64 / 1000.0;
        let span = spans
            .entry(task)
            .or_insert((e.session.as_str(), e.ts, end, 0.0));
        span.1 = span.1.min(e.ts);
        span.2 = span.2.max(end);
        span.3 += e.cost.unwrap_or(0.0);
        let c = chats
            .entry(e.session.as_str())
            .or_insert_with(|| ChatSpend {
                session: e.session.clone(),
                project: e.project.clone(),
                first: e.ts,
                last: e.ts,
                ..Default::default()
            });
        c.first = c.first.min(e.ts);
        c.last = c.last.max(end);
        c.calls += 1;
        c.cost += e.cost.unwrap_or(0.0);
        c.biggest_context = c.biggest_context.max(e.usage.prompt_tokens);
        if let Some(cost) = e.cost {
            *models
                .entry(e.session.as_str())
                .or_default()
                .entry(e.model.clone())
                .or_default() += cost;
        }
    }
    let mut by_chat: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
    for (task, (session, start, end, cost)) in &spans {
        let c = chats
            .get_mut(session)
            .expect("a request's chat was counted");
        c.requests += 1;
        c.longest_ms = c.longest_ms.max(((end - start) * 1000.0) as u64);
        let o = outcome.get(task).copied().unwrap_or("running");
        if o != "ok" && o != "running" && !o.is_empty() {
            c.failed += 1;
            c.failed_cost += cost;
        }
        by_chat.entry(session).or_default().push((*start, *end));
    }
    for (session, spans) in by_chat {
        // the most spans open at one moment
        let mut edges: Vec<(f64, i64)> =
            spans.iter().flat_map(|&(s, e)| [(s, 1), (e, -1)]).collect();
        edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let (mut open, mut most) = (0i64, 0i64);
        for (_, d) in edges {
            open += d;
            most = most.max(open);
        }
        if let Some(c) = chats.get_mut(session) {
            c.parallel = most.max(1) as u64;
        }
    }
    let mut out: Vec<ChatSpend> = chats
        .into_iter()
        .map(|(session, mut c)| {
            let mut m: Vec<(String, f64)> = models
                .remove(session)
                .unwrap_or_default()
                .into_iter()
                .collect();
            m.sort_by(|a, b| b.1.total_cmp(&a.1));
            c.models = m;
            c
        })
        .collect();
    out.sort_by(|a, b| b.cost.total_cmp(&a.cost));
    out.truncate(TOP_CHATS);
    out
}

/// Everything `omx report` shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    pub days: u32,
    pub routing: Routing,
    pub daily: Vec<Day>,
    /// Calls and cost over the period by model.
    pub by_model: BTreeMap<String, (u64, f64)>,
    /// Calls with no known API price, by model (plan allowance aside): the
    /// costs above leave them out.
    pub unpriced: BTreeMap<String, u64>,
    pub spent: f64,
    pub reference: f64,
    /// Benchmark runs in the period, oldest first.
    pub bench_runs: Vec<RunRow>,
    pub quality: Vec<crate::quality::Summary>,
    pub recommendations: Vec<crate::quality::Recommendation>,
    /// By model, and the most expensive requests.
    pub spending: Spending,
}

impl Report {
    pub fn saved(&self) -> f64 {
        self.reference - self.spent
    }
}

/// The report of the last `days` days, for one project or all. Benchmark
/// runs aren't tied to a project, so they are always all of them.
pub fn build(
    store: &Store,
    config: &Config,
    project: Option<&str>,
    days: u32,
    now: f64,
) -> Result<Report> {
    build_top(store, config, project, days, now, TOP_REQUESTS)
}

/// [`build`], listing the `top` most expensive requests.
pub fn build_top(
    store: &Store,
    config: &Config,
    project: Option<&str>,
    days: u32,
    now: f64,
    top: usize,
) -> Result<Report> {
    let days = days.max(1);
    let since = period_start(days, now);
    let entries = usage::read_entries(store, project, since)?;
    let mut by_model: BTreeMap<String, (u64, f64)> = BTreeMap::new();
    let mut unpriced: BTreeMap<String, u64> = BTreeMap::new();
    for e in &entries {
        let m = by_model.entry(e.model.clone()).or_default();
        m.0 += 1;
        m.1 += e.cost.unwrap_or(0.0);
        if e.cost.is_none() && !crate::pricing::is_subscription(&e.model) {
            *unpriced.entry(e.model.clone()).or_default() += 1;
        }
    }
    let sv = usage::savings(config, &entries);
    Ok(Report {
        days,
        routing: routing(store, project, since)?,
        daily: daily(config, &entries, days, now),
        by_model,
        unpriced,
        spent: sv.total.spent,
        reference: sv.total.reference,
        bench_runs: bench::load_runs(store, since)?,
        quality: crate::quality::summarize(store, project, since)?,
        recommendations: match project {
            Some(key) => crate::quality::recommendations(store, config, key, now)?,
            None => Vec::new(),
        },
        spending: spending(store, config, &entries, top)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelConfig;
    use crate::llm::Usage;
    use crate::store;

    fn task(
        s: &Store,
        id: &str,
        ts: f64,
        tier: &str,
        conductor: Option<&str>,
        reason: Option<&str>,
        outcome: &str,
    ) {
        s.conn()
            .execute(
                "INSERT INTO tasks (id, ts, project, kind, tier, conductor_tier, escalated, escalation_reason, outcome)
                 VALUES (?1, ?2, 'p', 'chat', ?3, ?4, ?5, ?6, ?7)",
                params![id, ts, tier, conductor, reason.is_some() as i64, reason, outcome],
            )
            .unwrap();
    }

    #[test]
    fn routing_counts_tiers_escalations_and_the_conductor() {
        let s = Store::open_in_memory().unwrap();
        let now = store::now();
        task(&s, "1", now, "simple", Some("simple"), None, "ok");
        task(
            &s,
            "2",
            now,
            "complex",
            Some("simple"),
            Some("step limit (30) reached"),
            "ok",
        );
        task(
            &s,
            "3",
            now,
            "complex",
            Some("simple"),
            Some("step limit (40) reached"),
            "step_limit",
        );
        task(
            &s,
            "4",
            now,
            "complex",
            Some("complex"),
            None,
            "provider_error",
        );
        task(&s, "5", now - 1e6, "simple", Some("simple"), None, "ok"); // too old
        s.conn()
            .execute(
                "UPDATE tasks SET conductor_error = 'x', conductor_tier = NULL WHERE id = '1'",
                [],
            )
            .unwrap();
        let r = routing(&s, None, now - 10.0).unwrap();
        assert_eq!(r.tasks, 4);
        assert_eq!(r.by_tier["complex"], 3);
        assert_eq!(r.escalated, 2);
        assert_eq!(r.reasons, vec![("step limit (N) reached".to_string(), 2)]);
        assert_eq!(
            (r.conductor_decided, r.conductor_kept, r.conductor_errors),
            (3, 1, 1)
        );
        assert_eq!(r.failed(), 2);
        assert_eq!(r.escalation_rate(), 0.5);
        assert_eq!(routing(&s, Some("other"), 0.0).unwrap().tasks, 0);
    }

    fn priced() -> Config {
        let mut c = Config::default();
        for (id, i, o) in [("cheap", 1.0, 1.0), ("strong", 10.0, 10.0)] {
            c.models.insert(
                id.into(),
                ModelConfig {
                    input_cost_per_mtok: Some(i),
                    output_cost_per_mtok: Some(o),
                    ..Default::default()
                },
            );
        }
        c.routing.simple = "cheap".into();
        c.routing.complex = "strong".into();
        c
    }

    fn entry(c: &Config, ts: f64, role: &str, model: &str) -> Entry {
        let mut e = usage::entry_for(
            c,
            &usage::Call {
                session: "s",
                project: "p",
                role,
                model,
                usage: Usage {
                    prompt_tokens: 1_000_000,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        e.ts = ts;
        e
    }

    #[test]
    fn daily_buckets_include_empty_days() {
        let c = priced();
        let now = store::now();
        let entries = vec![
            entry(&c, now - 2.0 * 86400.0, "simple", "cheap"),
            entry(&c, now, "simple", "cheap"),
            entry(&c, now, "complex", "strong"),
            entry(&c, now - 30.0 * 86400.0, "simple", "cheap"), // outside
        ];
        let d = daily(&c, &entries, 5, now);
        assert_eq!(d.len(), 5);
        assert_eq!(d[4].date, local_date(now).unwrap().to_string());
        let calls: Vec<u64> = d.iter().map(|d| d.calls).collect();
        assert_eq!(calls.iter().sum::<u64>(), 3);
        assert_eq!(d[4].calls, 2);
        assert!((d[4].cost - 11.0).abs() < 1e-9);
        assert!((d[4].reference - 20.0).abs() < 1e-9);
        assert!((d[4].saved() - 9.0).abs() < 1e-9);
        assert_eq!(d[4].by_role["complex"], 1);
        assert_eq!(d[1].calls + d[0].calls + d[3].calls, 0);
        assert_eq!(daily(&c, &[], 0, now).len(), 1);
    }

    #[test]
    fn build_puts_it_together() {
        let mut s = Store::open_in_memory().unwrap();
        let c = priced();
        let now = store::now();
        usage::insert(&s, &entry(&c, now, "simple", "cheap")).unwrap();
        usage::insert(&s, &entry(&c, now, "simple", "nobody/unpriced")).unwrap();
        usage::insert(&s, &entry(&c, now, "complex", "codex/gpt-6.3-astra")).unwrap();
        task(&s, "1", now, "simple", Some("simple"), None, "ok");
        let run = bench::Run {
            ts: now,
            conductor: "cheap".into(),
            suite: "t".into(),
            suite_hash: "h".into(),
            repeat: 1,
            results: vec![],
        };
        bench::save(&mut s, &run).unwrap();
        let r = build(&s, &c, None, 7, now).unwrap();
        assert_eq!(r.daily.len(), 7);
        assert_eq!(r.routing.tasks, 1);
        assert_eq!(r.by_model["cheap"].0, 1);
        // a missing price is counted, not taken as $0; plan allowance isn't a missing price
        assert_eq!(r.unpriced.len(), 1);
        assert_eq!(r.unpriced["nobody/unpriced"], 1);
        assert_eq!(r.daily.last().unwrap().unpriced, 1);
        assert!((r.saved() - 9.0).abs() < 1e-9);
        assert_eq!(r.bench_runs.len(), 1);
    }

    #[test]
    fn spending_ranks_requests_and_splits_cost() {
        let s = Store::open_in_memory().unwrap();
        let mut c = priced();
        c.models
            .get_mut("strong")
            .unwrap()
            .cached_input_cost_per_mtok = Some(1.0);
        let now = store::now();
        task(&s, "big", now, "complex", Some("complex"), None, "ok");
        task(&s, "small", now, "simple", Some("simple"), None, "ok");
        s.conn()
            .execute(
                "UPDATE tasks SET request = 'fix the router', steps = 3, duration_ms = 61000 WHERE id = 'big'",
                [],
            )
            .unwrap();
        let call = |task: Option<&str>, role: &str, model: &str, cached: u64| {
            let mut e = entry(&c, now, role, model);
            e.task_id = task.map(str::to_string);
            e.usage.cached_tokens = cached;
            e.usage.completion_tokens = 100_000;
            e.cost = crate::pricing::cost_for(&c, model, &e.usage);
            e
        };
        let entries = vec![
            call(Some("big"), "complex", "strong", 500_000),
            call(Some("big"), "complex", "strong", 0),
            call(Some("small"), "simple", "cheap", 0),
            call(None, "bench", "cheap", 0),
        ];
        let sp = spending(&s, &c, &entries, 1).unwrap();
        assert_eq!((sp.requests, sp.top.len()), (2, 1));
        let big = &sp.top[0];
        assert_eq!(big.id, "big");
        assert_eq!(big.calls, 2);
        assert_eq!(big.request.as_deref(), Some("fix the router"));
        assert_eq!((big.steps, big.duration_ms), (3, Some(61000)));
        assert_eq!(big.tier, "complex");
        // 1M fresh + 0.5M fresh + 0.5M cached at $10/$1, 0.2M out at $10
        assert!((big.cost - (15.0 + 0.5 + 2.0)).abs() < 1e-9);
        assert_eq!(sp.other["bench"].0, 1);
        let strong = &sp.models[0];
        assert_eq!(strong.model, "strong");
        let p = strong.parts.unwrap();
        assert!((p.total() - strong.cost).abs() < 1e-9);
        assert!((p.cache_read - 0.5).abs() < 1e-9);
        assert!((p.output - 2.0).abs() < 1e-9);
    }

    #[test]
    fn browse_lists_every_request_with_its_calls_in_order() {
        let s = Store::open_in_memory().unwrap();
        let c = priced();
        let now = store::now();
        task(&s, "a", now, "complex", Some("complex"), None, "ok");
        task(&s, "b", now, "simple", Some("simple"), None, "ok");
        let add = |task: Option<&str>, ts: f64, model: &str| {
            let mut e = entry(&c, ts, "complex", model);
            e.task_id = task.map(str::to_string);
            usage::insert(&s, &e).unwrap();
        };
        add(Some("a"), now - 2.0, "strong");
        add(Some("a"), now - 1.0, "cheap");
        add(Some("b"), now - 3.0, "cheap");
        add(None, now, "cheap");
        let b = browse(&s, &c, None, 30, now).unwrap();
        // every request, not just the top ten; the costliest first
        let ids: Vec<&str> = b.requests.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        let models: Vec<&str> = b.calls["a"].iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, ["strong", "cheap"]);
        assert_eq!(b.calls["b"].len(), 1);
        assert_eq!(b.other["complex"].0, 1);
        assert_eq!(b.models[0].model, "strong");
    }

    #[test]
    fn chats_group_requests_and_count_agents_at_once() {
        let s = Store::open_in_memory().unwrap();
        let c = priced();
        let now = store::now();
        for (id, outcome) in [
            ("a", "ok"),
            ("b", "provider_error"),
            ("c", "ok"),
            ("d", "ok"),
        ] {
            task(&s, id, now, "complex", Some("complex"), None, outcome);
        }
        let call = |task: &str, session: &str, ts: f64, secs: u64, prompt: u64| {
            let mut e = entry(&c, ts, "complex", "strong");
            e.task_id = Some(task.into());
            e.session = session.into();
            e.project = "/p/game".into();
            e.duration_ms = Some(secs * 1000);
            e.usage.prompt_tokens = prompt;
            e.cost = crate::pricing::cost_for(&c, "strong", &e.usage);
            e
        };
        let t0 = now - 1000.0;
        let entries = vec![
            // chat one: a, b and c overlap, so 3 ran at once
            call("a", "one", t0, 100, 1_000_000),
            call("b", "one", t0 + 10.0, 100, 1_000_000),
            call("c", "one", t0 + 20.0, 10, 500_000),
            call("a", "one", t0 + 200.0, 10, 2_000_000),
            // chat two: one small request
            call("d", "two", t0, 5, 1_000),
            call_none(&c, t0),
        ];
        fn call_none(c: &Config, ts: f64) -> Entry {
            let mut e = entry(c, ts, "bench", "cheap");
            e.session = "one".into();
            e
        }
        let sp = spending(&s, &c, &entries, 10).unwrap();
        let one = &sp.chats[0];
        assert_eq!(one.session, "one");
        assert_eq!((one.requests, one.calls, one.parallel), (3, 4, 3));
        assert_eq!(one.failed, 1);
        // b alone: 1M fresh at $10
        assert!((one.failed_cost - 10.0).abs() < 1e-9, "{}", one.failed_cost);
        assert_eq!(one.biggest_context, 2_000_000);
        assert_eq!(one.longest_ms, 210_000);
        assert_eq!(one.models[0].0, "strong");
        let two = &sp.chats[1];
        assert_eq!((two.requests, two.parallel, two.failed), (1, 1, 0));
        let game = sp.projects.iter().find(|p| p.project == "/p/game").unwrap();
        assert_eq!((game.calls, game.requests), (5, 4));
    }
}
