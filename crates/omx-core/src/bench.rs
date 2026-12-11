//! The routing benchmark: labelled prompts sent to a Conductor, its picks
//! scored against the labels. Only the Conductor runs; no agent does.
//!
//! Each case goes through [`router::route`], the call the chat makes, so a
//! run measures what users get. Runs are stored in `bench_runs` and
//! `bench_results`, and each call's tokens in `usage` (role `bench`, left
//! out of savings).

use std::collections::BTreeSet;
use std::path::Path;

use futures::StreamExt;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::config::{Config, Routing};
use crate::llm::{Provider, Usage};
use crate::providers::Cooldowns;
use crate::router::{self, Tier};
use crate::security::SecretMask;
use crate::store::{self, Store};
use crate::usage;
use crate::{Error, Result};

/// The role benchmark calls are recorded under in `usage`.
pub const ROLE: &str = "bench";

const BUNDLED: &str = include_str!("../data/routing-bench.toml");

// ------------------------------------------------------------------ labels

/// What the Conductor can pick: the chat, or one of the two tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Label {
    Chat,
    Simple,
    Complex,
}

impl Label {
    pub const ALL: [Label; 3] = [Label::Chat, Label::Simple, Label::Complex];

    pub fn as_str(self) -> &'static str {
        match self {
            Label::Chat => "chat",
            Label::Simple => "simple",
            Label::Complex => "complex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chat" => Some(Label::Chat),
            "simple" => Some(Label::Simple),
            "complex" => Some(Label::Complex),
            _ => None,
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }

    /// The label of a Conductor's decision; None when it didn't decide
    /// (its call failed, or its answer wasn't the JSON asked for).
    pub fn of(d: &router::RouteDecision) -> Option<Self> {
        if !d.note.is_empty() {
            return None;
        }
        Some(match (d.tier, d.chat) {
            (Tier::Complex, _) => Label::Complex,
            (Tier::Simple, true) => Label::Chat,
            (Tier::Simple, false) => Label::Simple,
        })
    }
}

// ------------------------------------------------------------------- suite

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub expect: Label,
    pub prompt: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    pub name: String,
    #[serde(rename = "case", default)]
    pub cases: Vec<Case>,
}

impl Suite {
    /// The suite that ships with omx (`data/routing-bench.toml`).
    pub fn bundled() -> Self {
        Self::parse(BUNDLED).expect("the bundled routing suite parses")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text).map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))
    }

    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let suite: Suite = toml::from_str(text).map_err(|e| e.to_string())?;
        if suite.cases.is_empty() {
            return Err("the suite has no [[case]]".into());
        }
        let mut seen = BTreeSet::new();
        for c in &suite.cases {
            if c.id.trim().is_empty() {
                return Err("a case has an empty id".into());
            }
            if !seen.insert(c.id.as_str()) {
                return Err(format!("case id {:?} is used twice", c.id));
            }
            if c.prompt.trim().is_empty() {
                return Err(format!("case {:?} has an empty prompt", c.id));
            }
        }
        Ok(suite)
    }

    /// A short fingerprint of the cases, so runs on different suites are
    /// told apart even when the name is the same (FNV-1a, 64 bits).
    pub fn hash(&self) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for c in &self.cases {
            for part in [c.id.as_str(), c.expect.as_str(), c.prompt.as_str(), "\0"] {
                for b in part.bytes() {
                    h ^= b as u64;
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
            }
        }
        format!("{h:016x}")
    }

    pub fn count(&self, label: Label) -> usize {
        self.cases.iter().filter(|c| c.expect == label).count()
    }
}

// --------------------------------------------------------------------- run

/// One case's answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CaseResult {
    pub case_id: String,
    pub expected: Label,
    /// None: the Conductor didn't decide (see `error`).
    pub got: Option<Label>,
    pub ms: u64,
    pub usage: Option<Usage>,
    pub cost: Option<f64>,
    pub error: Option<String>,
}

impl CaseResult {
    pub fn correct(&self) -> bool {
        self.got == Some(self.expected)
    }
}

/// A finished run of one Conductor over a suite.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Run {
    pub ts: f64,
    pub conductor: String,
    pub suite: String,
    pub suite_hash: String,
    pub repeat: usize,
    pub results: Vec<CaseResult>,
}

/// What a run needs besides the suite.
pub struct Setup<'a> {
    pub provider: &'a dyn Provider,
    pub config: &'a Config,
    pub mask: &'a SecretMask,
    /// The Conductor model to measure.
    pub conductor: &'a str,
    pub repeat: usize,
    pub concurrency: usize,
}

/// Ask the Conductor about every case (`repeat` times each), at most
/// `concurrency` at once. `on_case` sees each result as it comes, with the
/// number done and the total.
pub async fn run(
    s: &Setup<'_>,
    suite: &Suite,
    mut on_case: impl FnMut(&CaseResult, usize, usize),
) -> Result<Run> {
    if s.conductor.is_empty() || s.conductor == crate::config::CONDUCTOR_OFF {
        return Err(Error::Invalid(
            "there is no Conductor to measure: give a model with --model, or set routing.conductor"
                .into(),
        ));
    }
    let routing = Routing {
        conductor: s.conductor.to_string(),
        simple: s.config.routing.simple.clone(),
        complex: s.config.routing.complex.clone(),
    };
    let repeat = s.repeat.max(1);
    let jobs: Vec<&Case> = (0..repeat).flat_map(|_| suite.cases.iter()).collect();
    let total = jobs.len();
    let routing = &routing;
    let mut stream = futures::stream::iter(jobs)
        .map(|case| async move {
            // Cooldowns of its own for each call: one failed case must not
            // pause the Conductor for the rest of the run (as it would in
            // the chat), and one paused in the chat is still measured.
            let cooldowns = Cooldowns::new();
            let d = router::route(s.provider, &cooldowns, routing, s.mask, &case.prompt).await?;
            let got = Label::of(&d);
            Ok::<_, Error>(CaseResult {
                case_id: case.id.clone(),
                expected: case.expect,
                got,
                ms: d.ms,
                usage: d.usage,
                cost: d
                    .usage
                    .and_then(|u| crate::pricing::cost_for(s.config, &d.model, &u)),
                error: got.is_none().then(|| d.note.clone()),
            })
        })
        .buffer_unordered(s.concurrency.max(1));
    let mut results = Vec::with_capacity(total);
    while let Some(r) = stream.next().await {
        let r = r?;
        on_case(&r, results.len() + 1, total);
        results.push(r);
    }
    // the suite's order, whatever order the answers came in
    let order = |id: &str| suite.cases.iter().position(|c| c.id == id);
    results.sort_by_key(|r| order(&r.case_id));
    Ok(Run {
        ts: store::now(),
        conductor: s.conductor.to_string(),
        suite: suite.name.clone(),
        suite_hash: suite.hash(),
        repeat,
        results,
    })
}

/// About what a run would cost: the Conductor's prompt and a short JSON
/// answer for each case, at the model's price. None when it has no price.
pub fn estimate_cost(
    config: &Config,
    conductor: &str,
    suite: &Suite,
    repeat: usize,
) -> Option<f64> {
    let mut total = 0.0;
    for c in &suite.cases {
        let u = usage::estimate(
            &router::conductor_messages(&c.prompt),
            r#"{"complexity": "simple"}"#,
        );
        total += crate::pricing::cost_for(config, conductor, &u)?;
    }
    Some(total * repeat.max(1) as f64)
}

// ------------------------------------------------------------------- score

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Score {
    pub cases: usize,
    pub correct: usize,
    /// No decision: the call failed or the answer wasn't JSON.
    pub errors: usize,
    /// `matrix[expected][got]`, decided answers only.
    pub matrix: [[usize; 3]; 3],
    /// Expected complex, got chat or simple: a quality risk.
    pub under: usize,
    /// Expected chat or simple, got complex: money spent for nothing.
    pub over: usize,
    pub cost: f64,
    pub calls_without_cost: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
}

impl Score {
    pub fn of(run: &Run) -> Self {
        let mut s = Score {
            cases: run.results.len(),
            ..Default::default()
        };
        let mut ms = Vec::new();
        for r in &run.results {
            match r.got {
                Some(got) => {
                    s.matrix[r.expected.index()][got.index()] += 1;
                    s.correct += r.correct() as usize;
                    if r.expected == Label::Complex && got != Label::Complex {
                        s.under += 1;
                    }
                    if r.expected != Label::Complex && got == Label::Complex {
                        s.over += 1;
                    }
                }
                None => s.errors += 1,
            }
            match r.cost {
                Some(c) => s.cost += c,
                None if r.usage.is_some() => s.calls_without_cost += 1,
                None => {}
            }
            if r.ms > 0 {
                ms.push(r.ms);
            }
        }
        ms.sort_unstable();
        s.p50_ms = percentile(&ms, 0.50);
        s.p95_ms = percentile(&ms, 0.95);
        s
    }

    /// Correct over all cases, errors counting as wrong.
    pub fn accuracy(&self) -> f64 {
        ratio(self.correct, self.cases)
    }

    /// How many of the cases labelled `label` were expected (decided or not).
    pub fn expected(&self, run: &Run, label: Label) -> usize {
        run.results.iter().filter(|r| r.expected == label).count()
    }

    /// The share of the `label` cases picked right.
    pub fn recall(&self, run: &Run, label: Label) -> f64 {
        ratio(
            self.matrix[label.index()][label.index()],
            self.expected(run, label),
        )
    }
}

fn ratio(a: usize, b: usize) -> f64 {
    if b == 0 { 0.0 } else { a as f64 / b as f64 }
}

/// Nearest-rank percentile of sorted values (0 when empty).
fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (p * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

// ------------------------------------------------------------------- store

/// Record each call's tokens in `usage` (role `bench`), so `omx usage`
/// shows what the run spent.
pub fn record_usage(store: &Store, config: &Config, run: &Run) -> Result<()> {
    let session = format!("bench-{}", run.ts as i64);
    for r in &run.results {
        if let Some(u) = r.usage {
            usage::record(
                store,
                config,
                &usage::Call {
                    session: &session,
                    project: "",
                    task_id: None,
                    role: ROLE,
                    model: &run.conductor,
                    usage: u,
                    duration_ms: Some(r.ms),
                    estimated: false,
                },
            )?;
        }
    }
    Ok(())
}

/// Store a run and its answers; returns the run's id.
pub fn save(store: &mut Store, run: &Run) -> Result<i64> {
    let score = Score::of(run);
    let tx = store.conn_mut().transaction()?;
    tx.execute(
        "INSERT INTO bench_runs (ts, conductor_model, suite, suite_hash, repeat, cases, correct,
             errors, under, over, cost, calls_without_cost, p50_ms, p95_ms, omx_version)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            run.ts,
            run.conductor,
            run.suite,
            run.suite_hash,
            run.repeat as i64,
            score.cases as i64,
            score.correct as i64,
            score.errors as i64,
            score.under as i64,
            score.over as i64,
            score.cost,
            score.calls_without_cost as i64,
            score.p50_ms as i64,
            score.p95_ms as i64,
            env!("CARGO_PKG_VERSION"),
        ],
    )?;
    let id = tx.last_insert_rowid();
    for r in &run.results {
        tx.execute(
            "INSERT INTO bench_results (run_id, case_id, expected, got, ms, prompt_tokens,
                 completion_tokens, cost, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                r.case_id,
                r.expected.as_str(),
                r.got.map(Label::as_str),
                r.ms as i64,
                r.usage.map(|u| u.prompt_tokens as i64),
                r.usage.map(|u| u.completion_tokens as i64),
                r.cost,
                r.error,
            ],
        )?;
    }
    tx.commit()?;
    Ok(id)
}

/// A stored run's summary.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunRow {
    pub id: i64,
    pub ts: f64,
    pub conductor: String,
    pub suite: String,
    pub suite_hash: String,
    pub cases: usize,
    pub correct: usize,
    pub errors: usize,
    pub under: usize,
    pub over: usize,
    pub cost: f64,
    pub p50_ms: u64,
    pub p95_ms: u64,
}

impl RunRow {
    pub fn accuracy(&self) -> f64 {
        ratio(self.correct, self.cases)
    }
}

/// Stored runs since `since` (seconds), oldest first.
pub fn load_runs(store: &Store, since: f64) -> Result<Vec<RunRow>> {
    let mut stmt = store.conn().prepare(
        "SELECT id, ts, conductor_model, suite, suite_hash, cases, correct, errors, under, over,
                cost, p50_ms, p95_ms
         FROM bench_runs WHERE ts >= ?1 ORDER BY ts, id",
    )?;
    let rows = stmt
        .query_map(params![since], |r| {
            Ok(RunRow {
                id: r.get(0)?,
                ts: r.get(1)?,
                conductor: r.get(2)?,
                suite: r.get(3)?,
                suite_hash: r.get(4)?,
                cases: r.get::<_, i64>(5)? as usize,
                correct: r.get::<_, i64>(6)? as usize,
                errors: r.get::<_, i64>(7)? as usize,
                under: r.get::<_, i64>(8)? as usize,
                over: r.get::<_, i64>(9)? as usize,
                cost: r.get(10)?,
                p50_ms: r.get::<_, i64>(11)? as u64,
                p95_ms: r.get::<_, i64>(12)? as u64,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// A stored run with its answers, to score or show again.
pub fn load_run(store: &Store, id: i64) -> Result<Option<Run>> {
    let head = store.conn().query_row(
        "SELECT ts, conductor_model, suite, suite_hash, repeat FROM bench_runs WHERE id = ?1",
        params![id],
        |r| {
            Ok((
                r.get::<_, f64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        },
    );
    let (ts, conductor, suite, suite_hash, repeat) = match head {
        Ok(h) => h,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut stmt = store.conn().prepare(
        "SELECT case_id, expected, got, ms, prompt_tokens, completion_tokens, cost, error
         FROM bench_results WHERE run_id = ?1 ORDER BY id",
    )?;
    let results = stmt
        .query_map(params![id], |r| {
            let pt: Option<i64> = r.get(4)?;
            let ct: Option<i64> = r.get(5)?;
            Ok(CaseResult {
                case_id: r.get(0)?,
                expected: Label::parse(&r.get::<_, String>(1)?).unwrap_or(Label::Simple),
                got: r
                    .get::<_, Option<String>>(2)?
                    .and_then(|g| Label::parse(&g)),
                ms: r.get::<_, i64>(3)? as u64,
                usage: pt.map(|p| Usage {
                    prompt_tokens: p as u64,
                    completion_tokens: ct.unwrap_or(0) as u64,
                    ..Default::default()
                }),
                cost: r.get(6)?,
                error: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(Run {
        ts,
        conductor,
        suite,
        suite_hash,
        repeat: repeat.max(1) as usize,
        results,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelConfig;
    use crate::llm::{ChatRequest, Completion, LlmError, Sink};
    use async_trait::async_trait;

    /// A Conductor that answers by keyword, whatever order calls come in:
    /// "hi" → chat, "refactor" → complex, "broken" → not JSON, "down" →
    /// an error, else simple.
    struct Keyword;

    #[async_trait]
    impl Provider for Keyword {
        async fn stream(
            &self,
            req: &ChatRequest,
            _: Sink<'_>,
        ) -> std::result::Result<Completion, LlmError> {
            let prompt = &req.messages.last().unwrap().content;
            let answer = if prompt.contains("down") {
                return Err(LlmError::new("server error").with_status(500));
            } else if prompt.contains("broken") {
                "I think it's simple"
            } else if prompt.contains("hi") {
                r#"{"complexity": "chat"}"#
            } else if prompt.contains("refactor") {
                r#"{"complexity": "complex"}"#
            } else {
                r#"{"complexity": "simple"}"#
            };
            Ok(crate::llm::mock::text_answer(answer))
        }
    }

    fn case(id: &str, expect: Label, prompt: &str) -> Case {
        Case {
            id: id.into(),
            expect,
            prompt: prompt.into(),
            tags: vec![],
        }
    }

    fn suite() -> Suite {
        Suite {
            name: "t".into(),
            cases: vec![
                case("a", Label::Chat, "hi"),
                case("b", Label::Simple, "list files"),
                case("c", Label::Complex, "refactor it all"),
                case("d", Label::Complex, "make it async"), // → simple: under
                case("e", Label::Simple, "refactor one name"), // → complex: over
                case("f", Label::Simple, "broken"),
                case("g", Label::Chat, "down"),
            ],
        }
    }

    fn priced() -> Config {
        let mut c = Config::default();
        c.models.insert(
            "cond".into(),
            ModelConfig {
                input_cost_per_mtok: Some(1.0),
                output_cost_per_mtok: Some(10.0),
                ..Default::default()
            },
        );
        c.routing.simple = "s".into();
        c.routing.complex = "c".into();
        c
    }

    async fn run_with(concurrency: usize, repeat: usize) -> Run {
        let config = priced();
        let mask = SecretMask::default();
        let s = Setup {
            provider: &Keyword,
            config: &config,
            mask: &mask,
            conductor: "cond",
            repeat,
            concurrency,
        };
        let mut seen = 0;
        let r = run(&s, &suite(), |_, done, total| {
            seen += 1;
            assert_eq!(done, seen);
            assert_eq!(total, 7 * repeat);
        })
        .await
        .unwrap();
        assert_eq!(seen, 7 * repeat);
        r
    }

    #[tokio::test]
    async fn scores_a_run() {
        let r = run_with(4, 1).await;
        let ids: Vec<_> = r.results.iter().map(|r| r.case_id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d", "e", "f", "g"], "suite order");
        let s = Score::of(&r);
        assert_eq!((s.cases, s.correct, s.errors), (7, 3, 2));
        assert_eq!((s.under, s.over), (1, 1));
        // rows: expected chat, simple, complex; columns: got
        assert_eq!(s.matrix, [[1, 0, 0], [0, 1, 1], [0, 1, 1]]);
        assert!((s.accuracy() - 3.0 / 7.0).abs() < 1e-9);
        assert_eq!(s.recall(&r, Label::Chat), 0.5);
        assert_eq!(s.recall(&r, Label::Complex), 0.5);
        // 6 answers with usage (100 in, 10 out) at $1 / $10 per Mtok
        assert_eq!(s.calls_without_cost, 0);
        assert!((s.cost - 6.0 * 0.0002).abs() < 1e-12, "{}", s.cost);
        let f = r.results.iter().find(|r| r.case_id == "f").unwrap();
        assert!(f.error.as_deref().unwrap().contains("JSON"), "{f:?}");
        let g = r.results.iter().find(|r| r.case_id == "g").unwrap();
        assert!(g.got.is_none() && g.usage.is_none(), "{g:?}");
    }

    #[tokio::test]
    async fn repeats_every_case() {
        let r = run_with(1, 3).await;
        assert_eq!(r.repeat, 3);
        assert_eq!(Score::of(&r).cases, 21);
        assert_eq!(Score::of(&r).correct, 9);
    }

    #[tokio::test]
    async fn refuses_no_conductor() {
        let config = priced();
        let mask = SecretMask::default();
        for conductor in ["", "off"] {
            let s = Setup {
                provider: &Keyword,
                config: &config,
                mask: &mask,
                conductor,
                repeat: 1,
                concurrency: 1,
            };
            assert!(run(&s, &suite(), |_, _, _| {}).await.is_err());
        }
    }

    #[tokio::test]
    async fn saves_loads_and_records_usage() {
        let r = run_with(2, 1).await;
        let mut store = Store::open_in_memory().unwrap();
        let id = save(&mut store, &r).unwrap();
        let back = load_run(&store, id).unwrap().unwrap();
        assert_eq!(Score::of(&back), Score::of(&r));
        assert_eq!(back.conductor, "cond");
        let rows = load_runs(&store, 0.0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].correct, rows[0].under, rows[0].over), (3, 1, 1));
        assert!(load_run(&store, id + 1).unwrap().is_none());

        let config = priced();
        record_usage(&store, &config, &r).unwrap();
        let entries = usage::read_entries(&store, None, 0.0).unwrap();
        assert_eq!(entries.len(), 6);
        assert!(entries.iter().all(|e| e.role == ROLE));
        // not work: no reference, left out of savings
        assert_eq!(usage::savings(&config, &entries).total.calls, 0);
    }

    #[test]
    fn percentiles() {
        assert_eq!(percentile(&[], 0.5), 0);
        assert_eq!(percentile(&[7], 0.95), 7);
        let v: Vec<u64> = (1..=20).collect();
        assert_eq!(percentile(&v, 0.5), 10);
        assert_eq!(percentile(&v, 0.95), 19);
    }

    #[test]
    fn the_bundled_suite_parses_and_covers_every_label() {
        let s = Suite::bundled();
        for l in Label::ALL {
            assert!(s.count(l) >= 10, "{l:?}: {}", s.count(l));
        }
        assert_eq!(s.hash(), Suite::bundled().hash());
        assert_eq!(s.hash().len(), 16);
    }

    #[test]
    fn suite_errors_are_clear() {
        let bad_label = "name = \"x\"\n[[case]]\nid = \"a\"\nexpect = \"medium\"\nprompt = \"p\"\n";
        assert!(Suite::parse(bad_label).unwrap_err().contains("medium"));
        let twice = "name = \"x\"\n[[case]]\nid = \"a\"\nexpect = \"chat\"\nprompt = \"p\"\n[[case]]\nid = \"a\"\nexpect = \"chat\"\nprompt = \"q\"\n";
        assert!(Suite::parse(twice).unwrap_err().contains("twice"));
        assert!(
            Suite::parse("name = \"x\"\n")
                .unwrap_err()
                .contains("no [[case]]")
        );
        let empty = "name = \"x\"\n[[case]]\nid = \"a\"\nexpect = \"chat\"\nprompt = \" \"\n";
        assert!(Suite::parse(empty).unwrap_err().contains("empty prompt"));
    }

    #[test]
    fn hash_changes_with_the_cases() {
        let a = suite();
        let mut b = suite();
        b.cases[0].expect = Label::Simple;
        assert_ne!(a.hash(), b.hash());
    }
}
