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
                Some(c) => day.cost += c,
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
    let days = days.max(1);
    let since = local_date(now)
        .and_then(|d| d.checked_sub_signed(Duration::days(days as i64 - 1)))
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|d| Local.from_local_datetime(&d).earliest())
        .map(|d| d.timestamp() as f64)
        .unwrap_or(now - days as f64 * 86400.0);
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
}
