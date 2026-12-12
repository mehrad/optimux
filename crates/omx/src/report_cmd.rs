//! `omx report` (and `/report` in the chat): how requests were routed, what
//! the days cost against putting everything on the Complex model, and how
//! routing benchmarks scored, drawn as charts in the terminal.

use anyhow::Result;
use omx_core::bench::{self, Score};
use omx_core::report::{self, Report};

use crate::app::App;
use crate::plot::{self, Bar, Color, Palette, Series};
use crate::usage_cmd::money;

#[derive(Debug, Clone)]
pub struct Opts {
    pub project: bool,
    pub days: u32,
    /// Only the benchmark section.
    pub bench: bool,
    pub quality: bool,
    pub json: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            project: false,
            days: 30,
            bench: false,
            quality: false,
            json: false,
        }
    }
}

pub fn run(app: &App, o: &Opts) -> Result<()> {
    let (config, _) = app.effective_config()?;
    let project = o.project.then_some(app.project.key.as_str());
    let now = omx_core::store::now();
    let r = report::build(&app.store, &config, project, o.days, now)?;
    if o.json {
        let json = if o.quality {
            serde_json::json!({ "days": r.days, "quality": r.quality, "recommendations": r.recommendations })
        } else {
            serde_json::to_value(&r)?
        };
        println!("{}", serde_json::to_string_pretty(&json)?);
        return Ok(());
    }
    let pal = Palette::detect();
    let width = plot::term_width();
    let scope = match project {
        Some(_) => format!("{} ({})", app.project.name, app.project.root.display()),
        None => "all projects".into(),
    };
    let mut out = vec![format!(
        "{} {}",
        pal.bold(&format!("omx report: the last {} days,", r.days)),
        pal.bold(&scope)
    )];
    if !o.bench && !o.quality {
        out.extend(routing_section(&r, width, &pal));
        out.extend(cost_section(&r, width, &pal));
    }
    if !o.quality {
        out.extend(bench_section(app, &r, width, &pal)?);
    }
    out.extend(quality_lines(&r.quality));
    for recommendation in &r.recommendations {
        out.push(format!(
            "  {} · {} may help more than {} ({}/{} vs {}/{} sampled in the last 90 days in this project).",
            recommendation.use_case, recommendation.candidate, recommendation.original,
            recommendation.candidate_positive, recommendation.candidate_total,
            recommendation.original_positive, recommendation.original_total,
        ));
    }
    for l in out {
        println!("{}", l.trim_end());
    }
    Ok(())
}

fn heading(pal: &Palette, s: &str) -> Vec<String> {
    vec![String::new(), pal.bold(s)]
}

fn pct(a: u64, b: u64) -> String {
    if b == 0 {
        "-".into()
    } else {
        format!("{:.0}%", a as f64 / b as f64 * 100.0)
    }
}

fn routing_section(r: &Report, width: usize, pal: &Palette) -> Vec<String> {
    let mut out = heading(pal, "Routing");
    let t = &r.routing;
    if t.tasks == 0 {
        out.push(pal.dim("  No requests in this period."));
        return out;
    }
    // simple before complex, then the rest by count
    let mut parts: Vec<(String, f64)> = Vec::new();
    for tier in ["simple", "complex"] {
        if let Some(n) = t.by_tier.get(tier) {
            parts.push((tier.into(), *n as f64));
        }
    }
    let mut rest: Vec<_> = t
        .by_tier
        .iter()
        .filter(|(k, _)| k.as_str() != "simple" && k.as_str() != "complex")
        .collect();
    rest.sort_by(|a, b| b.1.cmp(a.1));
    parts.extend(rest.into_iter().map(|(k, n)| (k.clone(), *n as f64)));
    for l in plot::stacked(&parts, width.saturating_sub(4).min(76), pal) {
        out.push(format!("  {l}"));
    }
    out.push(format!(
        "  {} requests ({} as background agents)  ·  escalated {} ({})  ·  didn't finish well {} ({})",
        t.tasks,
        t.agents,
        t.escalated,
        pct(t.escalated, t.tasks),
        t.failed(),
        pct(t.failed(), t.tasks)
    ));
    if t.conductor_decided + t.conductor_errors > 0 {
        out.push(format!(
            "  Conductor: its pick held for {} of {} ({})  ·  couldn't decide {}",
            t.conductor_kept,
            t.conductor_decided,
            pct(t.conductor_kept, t.conductor_decided),
            t.conductor_errors
        ));
    }
    if !t.reasons.is_empty() {
        out.push(pal.dim("  why requests escalated"));
        let bars: Vec<Bar> = t
            .reasons
            .iter()
            .take(5)
            .map(|(why, n)| Bar {
                label: clip(
                    if why.is_empty() {
                        "(no reason given)"
                    } else {
                        why
                    },
                    40,
                ),
                value: *n as f64,
                text: n.to_string(),
                color: Color::Orange,
            })
            .collect();
        for l in plot::bars(&bars, None, width.min(90).saturating_sub(4), pal) {
            out.push(format!("    {l}"));
        }
    }
    out
}

fn cost_section(r: &Report, width: usize, pal: &Palette) -> Vec<String> {
    let mut out = heading(pal, "Cost");
    let calls: u64 = r.daily.iter().map(|d| d.calls).sum();
    if calls == 0 {
        out.push(pal.dim("  No model calls in this period."));
        return out;
    }
    let labels: Vec<String> = r.daily.iter().map(|d| short_date(&d.date)).collect();
    let measured = r.daily.iter().any(|d| d.reference > 0.0);
    let spent_name = if r.daily.iter().any(|d| d.unpriced > 0) {
        "spent (calls with a known price)"
    } else {
        "spent"
    };
    let series = if measured {
        vec![
            Series {
                name: spent_name.into(),
                values: r.daily.iter().map(|d| d.spent).collect(),
                color: Color::Blue,
            },
            Series {
                name: "all on the Complex model".into(),
                values: r.daily.iter().map(|d| d.reference).collect(),
                color: Color::Orange,
            },
        ]
    } else {
        vec![Series {
            name: "spent".into(),
            values: r.daily.iter().map(|d| d.cost).collect(),
            color: Color::Blue,
        }]
    };
    for l in plot::line_chart(
        &series,
        &labels,
        width.saturating_sub(4).min(100),
        8,
        &|v| money(v),
        pal,
    ) {
        out.push(format!("  {l}"));
    }
    out.push(String::new());
    let total_cost: f64 = r.daily.iter().map(|d| d.cost).sum();
    let unpriced: u64 = r.unpriced.values().sum();
    let mut line = format!(
        "  Spent {}{} over {} calls",
        money(total_cost),
        if unpriced > 0 { "+" } else { "" },
        calls
    );
    if r.reference > 0.0 {
        line.push_str(&format!(
            "  ·  all on Complex: {}  ·  saved {} ({:.0}%)",
            money(r.reference),
            money(r.saved()),
            r.saved() / r.reference * 100.0
        ));
    }
    out.push(line);
    if unpriced > 0 {
        let models: Vec<String> = r
            .unpriced
            .iter()
            .map(|(m, n)| format!("{m} ({n})"))
            .collect();
        out.push(pal.paint(
            Color::Orange,
            &format!(
                "  ! {unpriced} {} no known price, so the chart and totals leave {} out: {}",
                if unpriced == 1 {
                    "call has"
                } else {
                    "calls have"
                },
                if unpriced == 1 { "it" } else { "them" },
                models.join(", ")
            ),
        ));
        out.push(pal.dim(
            "    Set input_cost_per_mtok and output_cost_per_mtok for the model in config.toml; past calls get priced too.",
        ));
    }
    let subscription: u64 = r
        .by_model
        .iter()
        .filter(|(model, _)| omx_core::pricing::is_subscription(model))
        .map(|(_, (calls, _))| calls)
        .sum();
    if subscription > 0 {
        out.push(format!(
            "  {subscription} historical calls used the retired ChatGPT subscription integration."
        ));
    }
    let spark = |values: Vec<f64>| plot::sparkline(&values, pal);
    out.push(format!(
        "  {:<8} {}",
        "calls",
        pal.paint(
            Color::Blue,
            &spark(r.daily.iter().map(|d| d.calls as f64).collect())
        )
    ));
    if measured {
        out.push(format!(
            "  {:<8} {}",
            "saved",
            pal.paint(
                Color::Green,
                &spark(r.daily.iter().map(|d| d.saved()).collect())
            )
        ));
    }
    let mut models: Vec<_> = r.by_model.iter().collect();
    models.sort_by(|a, b| b.1.1.total_cmp(&a.1.1).then(b.1.0.cmp(&a.1.0)));
    if !models.is_empty() {
        out.push(pal.dim("  by model"));
        let bars: Vec<Bar> = models
            .iter()
            .take(8)
            .enumerate()
            .map(|(i, (m, (n, cost)))| Bar {
                label: clip(m, 36),
                value: *cost,
                text: {
                    let calls = format!("{n} call{}", if *n == 1 { "" } else { "s" });
                    match r.unpriced.get(*m) {
                        _ if omx_core::pricing::is_subscription(m) => {
                            format!("plan allowance · {calls}")
                        }
                        Some(u) if *u == *n => format!("price unknown · {calls}"),
                        Some(u) => format!("{}+ · {calls} ({u} without a price)", money(*cost)),
                        None => format!("{} · {calls}", money(*cost)),
                    }
                },
                color: Color::SERIES[i % Color::SERIES.len()],
            })
            .collect();
        for l in plot::bars(&bars, None, width.min(100).saturating_sub(4), pal) {
            out.push(format!("    {l}"));
        }
    }
    out
}

fn bench_section(app: &App, r: &Report, width: usize, pal: &Palette) -> Result<Vec<String>> {
    let mut out = heading(pal, "Routing benchmark");
    let Some(last) = r.bench_runs.last() else {
        out.push(pal.dim(
            "  No runs in this period. `omx bench` measures how well the Conductor picks a tier.",
        ));
        return Ok(out);
    };
    if let Some(run) = bench::load_run(&app.store, last.id)? {
        let score = Score::of(&run);
        let suite = (run.suite_hash == bench::Suite::bundled().hash()).then(bench::Suite::bundled);
        out.push(pal.dim("  latest run"));
        for l in crate::bench_cmd::show_run(&run, &score, suite.as_ref(), width, pal) {
            out.push(format!("  {l}"));
        }
    }
    if r.bench_runs.len() > 1 {
        out.push(String::new());
        out.push(pal.dim(&format!(
            "  accuracy by Conductor (latest run; then every run, oldest first) · {} runs",
            r.bench_runs.len()
        )));
        let mut models: Vec<&str> = Vec::new();
        for run in &r.bench_runs {
            if !models.contains(&run.conductor.as_str()) {
                models.push(&run.conductor);
            }
        }
        let bars: Vec<Bar> = models
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let runs: Vec<_> = r.bench_runs.iter().filter(|x| x.conductor == *m).collect();
                let latest = runs.last().map(|x| x.accuracy()).unwrap_or(0.0);
                let history: Vec<f64> = runs.iter().map(|x| x.accuracy()).collect();
                Bar {
                    label: clip(m, 32),
                    value: latest,
                    text: format!("{:.0}%  {}", latest * 100.0, plot::sparkline(&history, pal)),
                    color: Color::SERIES[i % Color::SERIES.len()],
                }
            })
            .collect();
        for l in plot::bars(&bars, Some(1.0), width.min(100).saturating_sub(4), pal) {
            out.push(format!("    {l}"));
        }
    }
    Ok(out)
}

/// "2026-12-05" → "12-05".
fn short_date(d: &str) -> String {
    d.get(5..).unwrap_or(d).to_string()
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

pub(crate) fn quality_lines(rows: &[omx_core::quality::Summary]) -> Vec<String> {
    let mut lines = vec![String::new(), "Observed task quality".into()];
    if !rows
        .iter()
        .any(|row| row.positive + row.negative + row.invited > 0)
    {
        lines.push("  No feedback collected in this period.".into());
        return lines;
    }
    for r in rows {
        let votes = r.positive + r.negative;
        let sampled = r.sample_positive + r.sample_negative;
        lines.push(format!(
            "  {} · {} · {} · {} helpful ({} ratings / {} tasks) · {} invited · {} skipped",
            r.model,
            r.use_case,
            r.role,
            pct(r.positive, votes),
            votes,
            r.tasks,
            r.invited,
            r.skipped,
        ));
        lines.push(format!(
            "    Sampled: {} helpful ({} ratings) · {} finished · {} escalated · {} per finish ({}/{} priced) · {}",
            pct(r.sample_positive, sampled), sampled, r.finished, r.escalated,
            r.cost_per_finished.map(money).unwrap_or_else(|| "cost unavailable".into()),
            r.fully_priced, r.tasks,
            r.avg_latency_ms.map(|ms| format!("{ms:.0} ms avg")).unwrap_or_else(|| "latency unavailable".into()),
        ));
    }
    lines
}
