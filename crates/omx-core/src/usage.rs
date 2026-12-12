//! Token usage, cost and savings (ports `core/usage.py` and
//! `analytics.savings_of`).
//!
//! Every model call is one row in `usage`: role (conductor / simple /
//! complex / curator ...), model, tokens, cost, duration, and `ref_cost`:
//! what the same tokens would have cost on the reference model (the Complex
//! model of the routing that applied). Savings = reference − spent.
//! The Conductor's reference is 0 (with the strong model for everything
//! there is no routing call), so routing shows up as overhead.

use std::collections::BTreeMap;

use chrono::{Datelike, Local, TimeZone};
use rusqlite::params;

use crate::Result;
use crate::config::Config;
use crate::llm::{Message, Usage};
use crate::pricing;
use crate::store::{self, Store};

pub const NO_PROJECT: &str = "(no project)";
/// Roles whose reference cost is 0: overhead of routing itself, and of the
/// next-prompt suggestion.
pub const REF_ZERO_ROLES: &[&str] = &["conductor", crate::suggest::ROLE];
/// Roles that aren't work (model tests, routing benchmarks): no reference,
/// left out of savings.
pub const REF_SKIP_ROLES: &[&str] = &["test", crate::bench::ROLE];

/// One call to record.
#[derive(Debug, Clone, Default)]
pub struct Call<'a> {
    pub session: &'a str,
    pub project: &'a str,
    pub task_id: Option<&'a str>,
    pub role: &'a str,
    pub model: &'a str,
    pub usage: Usage,
    pub duration_ms: Option<u64>,
    /// Usage was estimated (the provider reported none, or the call was stopped).
    pub estimated: bool,
}

/// A stored usage row.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub ts: f64,
    pub session: String,
    pub project: String,
    pub task_id: Option<String>,
    pub role: String,
    pub model: String,
    pub usage: Usage,
    pub cost: Option<f64>,
    pub duration_ms: Option<u64>,
    pub estimated: bool,
    pub ref_model: Option<String>,
    pub ref_cost: Option<f64>,
}

/// What `usage` would have cost on `ref_model` for this role; None when it
/// can't be known.
pub fn reference_cost(config: &Config, role: &str, usage: &Usage, ref_model: &str) -> Option<f64> {
    if REF_SKIP_ROLES.contains(&role) || ref_model.is_empty() || pricing::is_subscription(ref_model)
    {
        return None;
    }
    if REF_ZERO_ROLES.contains(&role) {
        // routing overhead counts only when the reference has a price too,
        // or savings would compare it with nothing
        return pricing::prices_for(config, ref_model).1.map(|_| 0.0);
    }
    pricing::cost_for(config, ref_model, usage)
}

/// Build the row for a call. `config` is the one that applied to the call
/// (with the project's overrides), so its Complex model is the reference.
pub fn entry_for(config: &Config, call: &Call<'_>) -> Entry {
    let reference = &config.routing.complex;
    let (ref_model, ref_cost) = if REF_SKIP_ROLES.contains(&call.role) || reference.is_empty() {
        (None, None)
    } else {
        (
            Some(reference.clone()),
            reference_cost(config, call.role, &call.usage, reference),
        )
    };
    Entry {
        ts: store::now(),
        session: call.session.to_string(),
        project: if call.project.is_empty() {
            NO_PROJECT.into()
        } else {
            call.project.to_string()
        },
        task_id: call.task_id.map(str::to_string),
        role: call.role.to_string(),
        model: call.model.to_string(),
        usage: call.usage,
        cost: pricing::cost_for(config, call.model, &call.usage),
        duration_ms: call.duration_ms,
        estimated: call.estimated,
        ref_model,
        ref_cost,
    }
}

/// Record a call and return its row.
pub fn record(store: &Store, config: &Config, call: &Call<'_>) -> Result<Entry> {
    let e = entry_for(config, call);
    insert(store, &e)?;
    Ok(e)
}

pub fn insert(store: &Store, e: &Entry) -> Result<()> {
    store.conn().execute(
        "INSERT INTO usage (ts, session, project, task_id, role, model, prompt_tokens, completion_tokens,
             cached_tokens, reasoning_tokens, cost, duration_ms, estimated, ref_model, ref_cost,
             write_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            e.ts,
            e.session,
            e.project,
            e.task_id,
            e.role,
            e.model,
            e.usage.prompt_tokens as i64,
            e.usage.completion_tokens as i64,
            e.usage.cached_tokens as i64,
            e.usage.reasoning_tokens as i64,
            e.cost,
            e.duration_ms.map(|d| d as i64),
            e.estimated as i64,
            e.ref_model,
            e.ref_cost,
            e.usage.cache_write_tokens as i64,
        ],
    )?;
    Ok(())
}

/// Rows since `since` (seconds), oldest first, for one project or all.
pub fn read_entries(store: &Store, project: Option<&str>, since: f64) -> Result<Vec<Entry>> {
    let mut stmt = store.conn().prepare(
        "SELECT ts, session, project, task_id, role, model, prompt_tokens, completion_tokens, cached_tokens,
                reasoning_tokens, cost, duration_ms, estimated, ref_model, ref_cost, write_tokens
         FROM usage WHERE ts >= ?1 AND (?2 IS NULL OR project = ?2) ORDER BY ts, id",
    )?;
    let rows = stmt.query_map(params![since, project], |r| {
        let n = |i: usize| -> rusqlite::Result<u64> {
            Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0).max(0) as u64)
        };
        Ok(Entry {
            ts: r.get(0)?,
            session: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            project: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            task_id: r.get(3)?,
            role: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            model: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            usage: Usage {
                prompt_tokens: n(6)?,
                completion_tokens: n(7)?,
                cached_tokens: n(8)?,
                reasoning_tokens: n(9)?,
                cache_write_tokens: n(15)?,
            },
            cost: r.get(10)?,
            duration_ms: r.get::<_, Option<i64>>(11)?.map(|d| d.max(0) as u64),
            estimated: r.get::<_, i64>(12)? != 0,
            ref_model: r.get(13)?,
            ref_cost: r.get(14)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Price the stored calls that have no cost (or no reference cost) yet,
/// with the prices `config` knows now: a model priced after its calls (a
/// price set in config.toml, or added to the bundled list) gets its past
/// calls priced too. Tasks with such calls get their cost summed again.
/// Calls stored before cache writes were saved count those as fresh input.
/// Returns the calls priced.
pub fn reprice(store: &Store, config: &Config) -> Result<usize> {
    let conn = store.conn();
    let mut stmt = conn.prepare(
        "SELECT id, task_id, role, model, prompt_tokens, completion_tokens, cached_tokens,
                reasoning_tokens, write_tokens, cost, ref_model, ref_cost
         FROM usage WHERE cost IS NULL OR (ref_cost IS NULL AND ref_model IS NOT NULL)",
    )?;
    type Row = (
        i64,
        Option<String>,
        String,
        String,
        Usage,
        Option<f64>,
        Option<String>,
        Option<f64>,
    );
    let rows: Vec<Row> = stmt
        .query_map([], |r| {
            let n = |i: usize| -> rusqlite::Result<u64> {
                Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0).max(0) as u64)
            };
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                Usage {
                    prompt_tokens: n(4)?,
                    completion_tokens: n(5)?,
                    cached_tokens: n(6)?,
                    reasoning_tokens: n(7)?,
                    cache_write_tokens: n(8)?,
                },
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    let mut priced = 0;
    let mut tasks = std::collections::BTreeSet::new();
    for (id, task_id, role, model, usage, cost, ref_model, ref_cost) in rows {
        let new_cost = cost.or_else(|| pricing::cost_for(config, &model, &usage));
        let new_ref = match (&ref_model, ref_cost) {
            (Some(m), None) => reference_cost(config, &role, &usage, m),
            _ => ref_cost,
        };
        if new_cost == cost && new_ref == ref_cost {
            continue;
        }
        conn.execute(
            "UPDATE usage SET cost = ?2, ref_cost = ?3 WHERE id = ?1",
            params![id, new_cost, new_ref],
        )?;
        if cost.is_none() && new_cost.is_some() {
            priced += 1;
            if let Some(t) = task_id {
                tasks.insert(t);
            }
        }
    }
    for t in tasks {
        conn.execute(
            "UPDATE tasks SET
                cost = (SELECT SUM(cost) FROM usage WHERE task_id = ?1),
                calls_without_cost = (SELECT COUNT(*) FROM usage WHERE task_id = ?1 AND cost IS NULL)
             WHERE id = ?1",
            params![t],
        )?;
    }
    Ok(priced)
}

/// A model that got stuck and handed over: its calls in this request would
/// not have happened with everything on the reference model, so their
/// reference becomes 0 (pure overhead in the savings). Returns rows changed.
pub fn zero_reference(store: &Store, task_id: &str, role: &str) -> Result<usize> {
    if task_id.is_empty() {
        return Ok(0);
    }
    Ok(store.conn().execute(
        "UPDATE usage SET ref_cost = 0 WHERE task_id = ?1 AND role = ?2 AND ref_model IS NOT NULL",
        params![task_id, role],
    )?)
}

/// Rough usage when a provider reports none (about 4 characters a token).
/// The row is marked estimated.
pub fn estimate(messages: &[Message], completion_text: &str) -> Usage {
    let chars: usize = messages
        .iter()
        .map(|m| {
            m.content.len()
                + m.tool_calls
                    .iter()
                    .map(|t| t.arguments.len() + t.name.len())
                    .sum::<usize>()
        })
        .sum();
    Usage {
        prompt_tokens: (chars / 4) as u64,
        completion_tokens: (completion_text.len() / 4) as u64,
        ..Default::default()
    }
}

// ------------------------------------------------------------------ totals

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    /// Sum of the calls with a known cost.
    pub cost: f64,
    pub calls_without_cost: u64,
    pub duration_ms: u64,
    pub timed_calls: u64,
}

impl Totals {
    fn add(&mut self, e: &Entry) {
        self.calls += 1;
        self.prompt_tokens += e.usage.prompt_tokens;
        self.completion_tokens += e.usage.completion_tokens;
        self.cached_tokens += e.usage.cached_tokens;
        self.reasoning_tokens += e.usage.reasoning_tokens;
        match e.cost {
            Some(c) => self.cost += c,
            None => self.calls_without_cost += 1,
        }
        if let Some(d) = e.duration_ms.filter(|d| *d > 0) {
            self.duration_ms += d;
            self.timed_calls += 1;
        }
    }

    pub fn avg_duration_ms(&self) -> Option<u64> {
        (self.timed_calls > 0).then(|| self.duration_ms / self.timed_calls)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Period {
    pub total: Totals,
    pub by_role: BTreeMap<String, Totals>,
    pub by_model: BTreeMap<String, Totals>,
    pub by_project: BTreeMap<String, Totals>,
}

impl Period {
    fn add(&mut self, e: &Entry) {
        self.total.add(e);
        self.by_role.entry(e.role.clone()).or_default().add(e);
        self.by_model.entry(e.model.clone()).or_default().add(e);
        self.by_project.entry(e.project.clone()).or_default().add(e);
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub today: Period,
    pub last_7_days: Period,
    pub this_month: Period,
    pub all_time: Period,
}

/// Start of the local day and month containing `now` (seconds).
pub fn day_and_month_start(now: f64) -> (f64, f64) {
    let t = Local
        .timestamp_opt(now as i64, 0)
        .single()
        .unwrap_or_else(Local::now);
    let midnight = |d: chrono::NaiveDate| {
        Local
            .from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .map(|x| x.timestamp() as f64)
            .unwrap_or(0.0)
    };
    let day = t.date_naive();
    (midnight(day), midnight(day.with_day(1).unwrap()))
}

/// Totals for today and this calendar month (local time), the last 7 days
/// and all time, each by role, model and project.
pub fn summary(entries: &[Entry], now: f64) -> Summary {
    let (today, month) = day_and_month_start(now);
    let week = now - 7.0 * 86400.0;
    let mut s = Summary::default();
    for e in entries {
        if e.ts >= today {
            s.today.add(e);
        }
        if e.ts >= week {
            s.last_7_days.add(e);
        }
        if e.ts >= month {
            s.this_month.add(e);
        }
        s.all_time.add(e);
    }
    s
}

// ----------------------------------------------------------------- savings

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Saving {
    pub spent: f64,
    pub reference: f64,
    pub calls: u64,
}

impl Saving {
    fn add(&mut self, spent: f64, reference: f64) {
        self.spent += spent;
        self.reference += reference;
        self.calls += 1;
    }

    pub fn saved(&self) -> f64 {
        self.reference - self.spent
    }

    /// The saved share of the reference (None when the reference is 0).
    pub fn saved_share(&self) -> Option<f64> {
        (self.reference > 0.0).then(|| self.saved() / self.reference)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Savings {
    pub total: Saving,
    /// Calls whose reference was estimated with today's reference model.
    pub estimated_calls: u64,
    /// Calls whose own price or reference price is unknown (left out of both sums).
    pub not_measured_calls: u64,
    pub by_role: BTreeMap<String, Saving>,
    pub by_project: BTreeMap<String, Saving>,
    pub by_day: BTreeMap<String, Saving>,
    pub reference_models: BTreeMap<String, u64>,
}

/// Spent against what the same calls would have cost on the reference
/// model. A row without a stored reference (imported from before) is
/// estimated with today's reference model (`config.routing.complex`).
pub fn savings(config: &Config, entries: &[Entry]) -> Savings {
    let today_ref = config.routing.complex.as_str();
    let mut s = Savings::default();
    for e in entries {
        if REF_SKIP_ROLES.contains(&e.role.as_str()) {
            continue;
        }
        let (ref_model, reference, estimated) = match &e.ref_model {
            Some(m) => (m.as_str(), e.ref_cost, false),
            None => (
                today_ref,
                reference_cost(config, &e.role, &e.usage, today_ref),
                true,
            ),
        };
        // rows stored before the reference needed a price
        let reference = reference.filter(|_| {
            !REF_ZERO_ROLES.contains(&e.role.as_str())
                || pricing::prices_for(config, ref_model).1.is_some()
        });
        let (Some(cost), Some(reference)) = (e.cost, reference) else {
            s.not_measured_calls += 1;
            continue;
        };
        s.total.add(cost, reference);
        s.estimated_calls += estimated as u64;
        *s.reference_models.entry(ref_model.to_string()).or_default() += 1;
        s.by_role
            .entry(e.role.clone())
            .or_default()
            .add(cost, reference);
        s.by_project
            .entry(e.project.clone())
            .or_default()
            .add(cost, reference);
        let day = Local
            .timestamp_opt(e.ts as i64, 0)
            .single()
            .map(|d| d.date_naive().to_string())
            .unwrap_or_default();
        s.by_day.entry(day).or_default().add(cost, reference);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelConfig;

    /// test_savings.py's prices: $ per million tokens (input, cached input, output).
    fn priced() -> Config {
        let mut c = Config::default();
        for (id, i, cached, o) in [("cheap", 0.1, 0.01, 0.4), ("strong", 3.0, 0.3, 15.0)] {
            c.models.insert(
                id.into(),
                ModelConfig {
                    input_cost_per_mtok: Some(i),
                    cached_input_cost_per_mtok: Some(cached),
                    output_cost_per_mtok: Some(o),
                    ..Default::default()
                },
            );
        }
        c.routing.simple = "cheap".into();
        c.routing.complex = "strong".into();
        c
    }

    const TOKENS: Usage = Usage {
        prompt_tokens: 10_000,
        completion_tokens: 1_000,
        cached_tokens: 4_000,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
    };

    fn call<'a>(role: &'a str, model: &'a str, project: &'a str) -> Call<'a> {
        Call {
            session: "s",
            project,
            role,
            model,
            usage: TOKENS,
            ..Default::default()
        }
    }

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn each_call_stores_its_reference() {
        let store = Store::open_in_memory().unwrap();
        let c = priced();
        let e = record(&store, &c, &call("simple", "cheap", "alpha")).unwrap();
        approx(e.cost.unwrap(), 0.00104);
        assert_eq!(e.ref_model.as_deref(), Some("strong"));
        approx(e.ref_cost.unwrap(), 0.0342);
        let cond = record(&store, &c, &call("conductor", "cheap", "")).unwrap();
        assert_eq!(cond.ref_cost, Some(0.0));
        assert_eq!(cond.project, NO_PROJECT);
        let t = record(&store, &c, &call("test", "cheap", "")).unwrap();
        assert!(t.ref_model.is_none() && t.ref_cost.is_none());
        let s = record(&store, &c, &call("complex", "strong", "")).unwrap();
        approx(s.ref_cost.unwrap(), s.cost.unwrap());
        let u = record(&store, &c, &call("simple", "unpriced-model", "")).unwrap();
        assert!(u.cost.is_none());
        approx(u.ref_cost.unwrap(), 0.0342);

        let stored = read_entries(&store, None, 0.0).unwrap();
        assert_eq!(stored.len(), 5);
        assert_eq!(stored[0], e);
        assert_eq!(read_entries(&store, Some("alpha"), 0.0).unwrap().len(), 1);
    }

    #[test]
    fn cache_writes_are_stored() {
        let store = Store::open_in_memory().unwrap();
        let mut c = call("simple", "cheap", "");
        c.usage.cache_write_tokens = 2_000;
        record(&store, &priced(), &c).unwrap();
        let stored = read_entries(&store, None, 0.0).unwrap();
        assert_eq!(stored[0].usage.cache_write_tokens, 2_000);
    }

    #[test]
    fn reprice_prices_past_calls_once_a_price_is_known() {
        let store = Store::open_in_memory().unwrap();
        let mut before = priced();
        before.models.remove("strong");
        store
            .conn()
            .execute(
                "INSERT INTO tasks (id, ts, cost, calls_without_cost) VALUES ('t1', 0, 0.00104, 1)",
                [],
            )
            .unwrap();
        let mut a = call("simple", "cheap", "");
        a.task_id = Some("t1");
        let mut b = call("complex", "strong", "");
        b.task_id = Some("t1");
        let a = record(&store, &before, &a).unwrap();
        let b = record(&store, &before, &b).unwrap();
        assert!(b.cost.is_none() && a.ref_cost.is_none());
        // still no price: nothing changes
        assert_eq!(reprice(&store, &before).unwrap(), 0);

        let after = priced();
        assert_eq!(reprice(&store, &after).unwrap(), 1);
        let stored = read_entries(&store, None, 0.0).unwrap();
        approx(stored[0].cost.unwrap(), 0.00104);
        approx(stored[0].ref_cost.unwrap(), 0.0342);
        approx(stored[1].cost.unwrap(), 0.0342);
        approx(stored[1].ref_cost.unwrap(), 0.0342);
        let (cost, unpriced): (f64, i64) = store
            .conn()
            .query_row(
                "SELECT cost, calls_without_cost FROM tasks WHERE id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        approx(cost, 0.00104 + 0.0342);
        assert_eq!(unpriced, 0);
        assert_eq!(reprice(&store, &after).unwrap(), 0);
    }

    #[test]
    fn savings_by_hand() {
        let store = Store::open_in_memory().unwrap();
        let c = priced();
        for (role, model, project) in [
            ("simple", "cheap", "alpha"),
            ("simple", "cheap", "beta"),
            ("conductor", "cheap", "alpha"),
            ("complex", "strong", "alpha"),
            ("simple", "unpriced-model", ""),
            ("test", "cheap", ""),
        ] {
            record(&store, &c, &call(role, model, project)).unwrap();
        }
        let s = savings(&c, &read_entries(&store, None, 0.0).unwrap());
        assert_eq!(
            (s.total.calls, s.not_measured_calls, s.estimated_calls),
            (4, 1, 0)
        );
        approx(s.total.spent, 0.00104 * 3.0 + 0.0342);
        approx(s.total.reference, 0.0342 * 3.0);
        approx(s.total.saved(), 0.0342 * 2.0 - 0.00104 * 3.0);
        approx(
            s.total.saved_share().unwrap(),
            (0.0342 * 2.0 - 0.00104 * 3.0) / (0.0342 * 3.0),
        );
        approx(s.by_role["conductor"].saved(), -0.00104);
        approx(s.by_project["beta"].saved(), 0.0342 - 0.00104);
        assert_eq!(s.reference_models["strong"], 4);
    }

    #[test]
    fn an_unpriced_reference_measures_nothing_not_the_conductor_alone() {
        let store = Store::open_in_memory().unwrap();
        let mut c = priced();
        c.routing.complex = "unpriced-strong".into();
        let cond = record(&store, &c, &call("conductor", "cheap", "")).unwrap();
        assert_eq!(cond.ref_cost, None);
        record(&store, &c, &call("simple", "cheap", "")).unwrap();
        // a row from before this fix: the conductor's reference stored as 0
        let mut old = entry_for(&c, &call("conductor", "cheap", ""));
        old.ref_cost = Some(0.0);
        insert(&store, &old).unwrap();
        let s = savings(&c, &read_entries(&store, None, 0.0).unwrap());
        assert_eq!((s.total.calls, s.not_measured_calls), (0, 3));
    }

    #[test]
    fn rows_without_a_reference_are_estimated_with_todays() {
        let c = priced();
        let mut e = entry_for(&c, &call("simple", "cheap", "x"));
        e.ref_model = None;
        e.ref_cost = None;
        let s = savings(&c, &[e]);
        assert_eq!(s.estimated_calls, 1);
        approx(s.total.reference, 0.0342);
    }

    #[test]
    fn a_stuck_model_has_no_reference() {
        let store = Store::open_in_memory().unwrap();
        let c = priced();
        let mut stuck = call("simple", "cheap", "p");
        stuck.task_id = Some("t1");
        record(&store, &c, &stuck).unwrap();
        record(&store, &c, &stuck).unwrap();
        let mut other = call("simple", "cheap", "p");
        other.task_id = Some("t2");
        record(&store, &c, &other).unwrap();
        assert_eq!(zero_reference(&store, "t1", "simple").unwrap(), 2);
        assert_eq!(zero_reference(&store, "", "simple").unwrap(), 0);
        let rows = read_entries(&store, None, 0.0).unwrap();
        assert_eq!(rows.iter().filter(|r| r.ref_cost == Some(0.0)).count(), 2);
    }

    #[test]
    fn summary_periods() {
        let c = priced();
        let now = store::now();
        let mut old = entry_for(&c, &call("simple", "cheap", "a"));
        old.ts = now - 40.0 * 86400.0;
        let mut fresh = entry_for(&c, &call("complex", "strong", "b"));
        fresh.ts = now;
        fresh.duration_ms = Some(1500);
        let mut unknown = entry_for(&c, &call("simple", "unpriced", "b"));
        unknown.ts = now;
        let s = summary(&[old, fresh, unknown], now);
        assert_eq!(s.all_time.total.calls, 3);
        assert_eq!(s.today.total.calls, 2);
        assert_eq!(s.last_7_days.total.calls, 2);
        assert_eq!(s.today.total.calls_without_cost, 1);
        assert_eq!(s.today.by_model["strong"].avg_duration_ms(), Some(1500));
        assert_eq!(s.all_time.by_project["a"].calls, 1);
        let (day, month) = day_and_month_start(now);
        assert!(month <= day && day <= now && now - day < 86400.0 + 3600.0);
    }

    #[test]
    fn estimate_counts_roughly() {
        let u = estimate(&[Message::user("x".repeat(400))], &"y".repeat(40));
        assert_eq!((u.prompt_tokens, u.completion_tokens), (100, 10));
    }
}
