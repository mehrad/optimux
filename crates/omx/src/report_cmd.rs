//! `omx report` (and `/report` in the chat): how requests were routed, what
//! the days cost against putting everything on the Complex model, and how
//! routing benchmarks scored, drawn as charts in the terminal.

use anyhow::Result;
use omx_core::bench::{self, Score};
use omx_core::report::{self, Report};

use crate::app::App;
use crate::plot::{self, Align, Bar, Color, Palette};
use crate::usage_cmd::{money, tokens};

#[derive(Debug, Clone)]
pub struct Opts {
    pub project: bool,
    pub days: u32,
    /// Only the benchmark section.
    pub bench: bool,
    pub quality: bool,
    pub json: bool,
    /// How many of the most expensive requests to list.
    pub top: usize,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            project: false,
            days: 30,
            bench: false,
            quality: false,
            json: false,
            top: report::TOP_REQUESTS,
        }
    }
}

pub fn run(app: &App, o: &Opts) -> Result<()> {
    let (config, _) = app.effective_config()?;
    let project = o.project.then_some(app.project.key.as_str());
    let now = omx_core::store::now();
    let r = report::build_top(&app.store, &config, project, o.days, now, o.top)?;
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
    let mut out = vec![pal.bold(&format!("omx report · the last {} days · {scope}", r.days))];
    if !o.bench && !o.quality {
        out.extend(cost_section(&r, width, &pal));
        out.extend(where_section(&r, width, &pal));
        out.extend(requests_section(&r, width, &pal));
        out.extend(routing_section(&r, width, &pal));
    }
    if !o.quality {
        out.extend(bench_section(app, &r, width, &pal)?);
    }
    out.extend(quality_lines(&r.quality, &pal));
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
    let mut out = heading(pal, "Spending");
    let calls: u64 = r.daily.iter().map(|d| d.calls).sum();
    if calls == 0 {
        out.push(pal.dim("  No model calls in this period."));
        return out;
    }
    let total_cost: f64 = r.daily.iter().map(|d| d.cost).sum();
    let unpriced: u64 = r.unpriced.values().sum();
    let mut line = format!(
        "  {} over {calls} calls",
        pal.bold(&format!(
            "{}{}",
            money(total_cost),
            if unpriced > 0 { "+" } else { "" }
        )),
    );
    if r.reference > 0.0 {
        line.push_str(&format!(
            "  ·  {} if all ran on Complex  ·  routing saved {} ({:.0}%)",
            money(r.reference),
            pal.paint(Color::Green, &money(r.saved())),
            r.saved() / r.reference * 100.0
        ));
    }
    out.push(line);
    out.push(String::new());
    out.extend(
        days_chart(r, width.saturating_sub(4).min(100), pal)
            .into_iter()
            .map(|l| format!("  {l}")),
    );
    if unpriced > 0 {
        let models: Vec<String> = r
            .unpriced
            .iter()
            .map(|(m, n)| format!("{m} ({n})"))
            .collect();
        out.push(String::new());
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
    out.extend(models_table(r, pal));
    out.extend(parts_lines(r, width, pal));
    out
}

/// The days with calls (weeks, past two weeks of them), each a bar split
/// by model: the 3 that cost the most, then the rest together.
fn days_chart(r: &Report, width: usize, pal: &Palette) -> Vec<String> {
    let models: Vec<&str> = r
        .spending
        .models
        .iter()
        .filter(|m| m.cost > 0.0)
        .take(3)
        .map(|m| m.model.as_str())
        .collect();
    let mut legend: Vec<String> = models
        .iter()
        .map(|m| m.rsplit('/').next().unwrap_or(m).to_string())
        .collect();
    let more = r.spending.models.iter().filter(|m| m.cost > 0.0).count() > models.len();
    if more {
        legend.push("other models".into());
    }
    let split = |d: &omx_core::report::Day| -> Vec<f64> {
        let mut v: Vec<f64> = models
            .iter()
            .map(|m| d.cost_by_model.get(*m).copied().unwrap_or(0.0))
            .collect();
        if more {
            v.push(d.cost - v.iter().sum::<f64>());
        }
        v
    };
    let first = r.daily.iter().position(|d| d.calls > 0);
    let Some(first) = first else {
        return Vec::new();
    };
    let days = &r.daily[first..];
    let busy = days.iter().filter(|d| d.calls > 0).count();
    // (label, split, calls, saved)
    let mut rows: Vec<(String, Vec<f64>, u64, f64)> = Vec::new();
    if busy <= 14 {
        for d in days.iter().filter(|d| d.calls > 0) {
            rows.push((day_label(&d.date), split(d), d.calls, d.saved()));
        }
    } else {
        for d in days {
            let week = week_label(&d.date);
            match rows.last_mut() {
                Some(row) if row.0 == week => {
                    for (a, b) in row.1.iter_mut().zip(split(d)) {
                        *a += b;
                    }
                    row.2 += d.calls;
                    row.3 += d.saved();
                }
                _ => rows.push((week, split(d), d.calls, d.saved())),
            }
        }
        rows.retain(|r| r.2 > 0);
    }
    let rows: Vec<(String, Vec<f64>, String)> = rows
        .into_iter()
        .map(|(label, v, calls, saved)| {
            let cost: f64 = v.iter().sum();
            let mut text = format!("{:>7}  {calls:>4} calls", money(cost));
            if saved.abs() >= 0.005 {
                text.push_str(&format!("  saved {}", money(saved)));
            }
            (label, v, text)
        })
        .collect();
    plot::stacked_bars(&legend, &rows, width, pal)
}

/// "Fri Dec 12" from "2026-12-12".
fn day_label(date: &str) -> String {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|d| d.format("%a %b %d").to_string())
        .unwrap_or_else(|_| date.to_string())
}

/// "week of Dec 08" (its Monday) from "2026-12-12".
fn week_label(date: &str) -> String {
    use chrono::Datelike;
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|d| {
            let monday = d - chrono::Duration::days(d.weekday().num_days_from_monday() as i64);
            monday.format("week of %b %d").to_string()
        })
        .unwrap_or_else(|_| date.to_string())
}

/// By project, then the chats that cost the most: one sitting, with every
/// request in it, and what made it expensive.
fn where_section(r: &Report, width: usize, pal: &Palette) -> Vec<String> {
    let sp = &r.spending;
    let total: f64 = sp.projects.iter().map(|p| p.cost).sum();
    if total <= 0.0 {
        return Vec::new();
    }
    let mut out = heading(pal, "Where the money went");
    out.push(pal.dim("  By project"));
    let rows: Vec<Bar> = sp
        .projects
        .iter()
        .filter(|p| p.cost >= 0.005)
        .map(|p| {
            let mut text = format!("{:>7} {:>4.0}%", money(p.cost), p.cost / total * 100.0);
            if p.requests > 0 {
                text.push_str(&format!(
                    "  {} request{}",
                    p.requests,
                    if p.requests == 1 { "" } else { "s" }
                ));
            }
            Bar {
                label: project_name(&p.project),
                value: p.cost,
                text,
                color: Color::Blue,
            }
        })
        .collect();
    for l in plot::bars(&rows, None, width.saturating_sub(6).min(96), pal) {
        out.push(format!("    {l}"));
    }
    let chats: Vec<_> = sp.chats.iter().filter(|c| c.cost >= 0.01).collect();
    if chats.is_empty() {
        return out;
    }
    out.push(String::new());
    out.push(
        pal.dim("  The chats that cost the most (one chat is one sitting, its agents included)"),
    );
    for (i, c) in chats.iter().enumerate() {
        let mut head = vec![
            project_name(&c.project),
            span(c.first, c.last),
            format!(
                "{} request{}",
                c.requests,
                if c.requests == 1 { "" } else { "s" }
            ),
        ];
        if c.parallel > 1 {
            head.push(pal.paint(Color::Orange, &format!("up to {} at once", c.parallel)));
        }
        head.push(format!("{} calls", c.calls));
        out.push(format!(
            "  {:>2}  {}  {}",
            i + 1,
            pal.paint(Color::Orange, &format!("{:>6}", money(c.cost))),
            head.join(" · ")
        ));
        let models: Vec<String> = c
            .models
            .iter()
            .filter(|(_, v)| *v >= 0.005)
            .map(|(m, v)| format!("{} {}", m.rsplit('/').next().unwrap_or(m), money(*v)))
            .collect();
        let mut why = vec![models.join(", ")];
        if c.biggest_context >= 20_000 {
            why.push(format!("context up to {}", tokens(c.biggest_context)));
        }
        if c.longest_ms >= 60_000 {
            why.push(format!("longest request {}", duration(c.longest_ms)));
        }
        out.push(format!("            {}", pal.dim(&why.join(" · "))));
        if c.failed > 0 && c.failed_cost >= 0.005 {
            out.push(format!(
                "            {}",
                pal.paint(
                    Color::Red,
                    &format!(
                        "{} of it on {} request{} that didn't finish well",
                        money(c.failed_cost),
                        c.failed,
                        if c.failed == 1 { "" } else { "s" }
                    )
                )
            ));
        }
    }
    out
}

/// "Dec 12 22:02-23:07", or "Dec 10 22:20 - Dec 12 11:30" across days.
fn span(first: f64, last: f64) -> String {
    use chrono::TimeZone;
    let at = |ts: f64| chrono::Local.timestamp_opt(ts as i64, 0).single();
    match (at(first), at(last)) {
        (Some(a), Some(b)) if a.date_naive() == b.date_naive() => {
            format!("{}-{}", a.format("%b %d %H:%M"), b.format("%H:%M"))
        }
        (Some(a), Some(b)) => format!("{} - {}", a.format("%b %d %H:%M"), b.format("%b %d %H:%M")),
        _ => "?".into(),
    }
}

/// Calls, tokens and cost by model, with each model's share of the cost.
fn models_table(r: &Report, pal: &Palette) -> Vec<String> {
    let models = &r.spending.models;
    if models.is_empty() {
        return Vec::new();
    }
    let total: f64 = models.iter().map(|m| m.cost).sum();
    let mut rows = Vec::new();
    for (i, m) in models.iter().enumerate() {
        let cost = if omx_core::pricing::is_subscription(&m.model) {
            "plan".to_string()
        } else if m.unpriced == m.calls {
            "unknown".to_string()
        } else if m.unpriced > 0 {
            format!("{}+", money(m.cost))
        } else {
            money(m.cost)
        };
        let share = if total > 0.0 { m.cost / total } else { 0.0 };
        let color = Color::SERIES[i % Color::SERIES.len()];
        let bar = if share > 0.0 {
            let bar = Bar {
                label: String::new(),
                value: share,
                text: String::new(),
                color,
            };
            plot::bars(&[bar], Some(1.0), 22, pal)
                .concat()
                .trim_start()
                .to_string()
        } else {
            String::new()
        };
        rows.push(vec![
            m.model.clone(),
            m.calls.to_string(),
            tokens(m.prompt_tokens),
            if m.cached_tokens > 0 {
                tokens(m.cached_tokens)
            } else {
                "-".into()
            },
            tokens(m.completion_tokens),
            cost,
            if share > 0.0 {
                format!("{:.0}%", share * 100.0)
            } else {
                String::new()
            },
            bar,
        ]);
    }
    let mut out = vec![String::new(), pal.bold("  By model")];
    for l in plot::table(
        &[
            "model",
            "calls",
            "input",
            "of it cached",
            "output",
            "cost",
            "share",
            "",
        ],
        &[
            Align::Left,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Left,
        ],
        &rows,
        pal,
    ) {
        out.push(format!("    {l}"));
    }
    out
}

/// What the money paid for (fresh input, cache reads and writes, output),
/// for the models that cost the most.
fn parts_lines(r: &Report, width: usize, pal: &Palette) -> Vec<String> {
    let total: f64 = r.spending.models.iter().map(|m| m.cost).sum();
    let mut out = Vec::new();
    for m in r
        .spending
        .models
        .iter()
        .filter(|m| m.cost > 0.0 && m.cost >= total * 0.2)
        .take(2)
    {
        let Some(p) = m.parts else { continue };
        if p.total() <= 0.0 {
            continue;
        }
        out.push(String::new());
        out.push(pal.bold(&format!("  What {}'s {} paid for", m.model, money(m.cost))));
        let fresh = m
            .prompt_tokens
            .saturating_sub(m.cached_tokens + m.cache_write_tokens);
        let rows = [
            ("output (thinking included)", p.output, m.completion_tokens),
            ("input, not cached", p.input, fresh),
            ("input read from the cache", p.cache_read, m.cached_tokens),
            (
                "input written to the cache",
                p.cache_write,
                m.cache_write_tokens,
            ),
        ];
        let bars: Vec<Bar> = rows
            .iter()
            .filter(|(_, c, n)| *c > 0.0 || *n > 0)
            .enumerate()
            .map(|(i, (label, c, n))| Bar {
                label: label.to_string(),
                value: *c,
                text: format!(
                    "{:>7}  {:>3.0}%  {} tokens",
                    money(*c),
                    c / p.total() * 100.0,
                    tokens(*n)
                ),
                color: Color::SERIES[i % Color::SERIES.len()],
            })
            .collect();
        for l in plot::bars(&bars, None, width.min(96).saturating_sub(4), pal) {
            out.push(format!("    {l}"));
        }
    }
    out
}

/// The requests that cost the most: when, where they ran, how long, and
/// what was asked.
fn requests_section(r: &Report, width: usize, pal: &Palette) -> Vec<String> {
    let sp = &r.spending;
    let total: f64 = r.daily.iter().map(|d| d.cost).sum();
    let mut out = heading(pal, "Most expensive requests");
    if sp.top.is_empty() {
        out.push(pal.dim("  No requests with model calls in this period."));
        return out;
    }
    let shown: f64 = sp.top.iter().map(|t| t.cost).sum();
    out.push(pal.dim(&format!(
        "  The top {} of {} requests cost {}, {:.0}% of everything spent.",
        sp.top.len(),
        sp.requests,
        money(shown),
        if total > 0.0 {
            shown / total * 100.0
        } else {
            0.0
        }
    )));
    let room = width.saturating_sub(12).max(30);
    let mut unsaved = 0;
    for (i, t) in sp.top.iter().enumerate() {
        out.push(String::new());
        let ran = match (t.kind.as_str(), t.tier.as_str()) {
            (_, "") => "chat".to_string(),
            ("agent", tier) => format!("{tier} agent"),
            (_, tier) => tier.to_string(),
        };
        let model = t.model.rsplit('/').next().unwrap_or(&t.model);
        let mut facts = vec![when(t.ts), project_name(&t.project)];
        facts.push(if model.is_empty() {
            ran
        } else {
            format!("{ran}, {model}")
        });
        let mut work = format!("{} call{}", t.calls, if t.calls == 1 { "" } else { "s" });
        if let Some(ms) = t.duration_ms {
            work.push_str(&format!(" in {}", duration(ms)));
        }
        facts.push(work);
        if t.outcome != "ok" && !t.outcome.is_empty() {
            facts.push(pal.paint(Color::Red, &t.outcome.replace('_', " ")));
        }
        let mut used = format!("{} in", tokens(t.prompt_tokens));
        if t.cached_tokens > 0 && t.prompt_tokens > 0 {
            used.push_str(&format!(
                " ({:.0}% cached)",
                t.cached_tokens as f64 / t.prompt_tokens as f64 * 100.0
            ));
        }
        used.push_str(&format!(", {} out", tokens(t.completion_tokens)));
        let head = format!(
            "  {:>2}  {}  {}",
            i + 1,
            pal.paint(Color::Orange, &format!("{:>6}", money(t.cost))),
            facts.join(" · ")
        );
        let tail = format!(" · {used}");
        if plot::width_of(&head) + plot::width_of(&tail) <= width {
            out.push(format!("{head}{}", pal.dim(&tail)));
        } else {
            out.push(head);
            out.push(format!("            {}", pal.dim(&used)));
        }
        let what = match &t.request {
            Some(req) => format!("“{}”", clip(req, room.saturating_sub(2))),
            None => {
                unsaved += 1;
                let kind = if t.use_case.is_empty() || t.use_case == "unknown" {
                    String::new()
                } else {
                    format!(" · looked like {}", t.use_case)
                };
                pal.dim(&format!("(request text not saved{kind})"))
            }
        };
        out.push(format!("            {what}"));
    }
    let other: Vec<String> = sp
        .other
        .iter()
        .filter(|(_, (_, c))| *c > 0.0)
        .map(|(role, (n, c))| format!("{role} {} ({n} calls)", money(*c)))
        .collect();
    if !other.is_empty() {
        out.push(String::new());
        out.push(pal.dim(&format!("  Not part of a request: {}", other.join(" · "))));
    }
    if unsaved > 0 {
        out.push(pal.dim(
            "  Older omx versions didn't save what was asked; requests from now on show their text.",
        ));
    }
    if !sp.top.is_empty() {
        out.push(pal.dim(
            "  Every request and each of its calls: omx report --browse (/report browse in the chat).",
        ));
    }
    out
}

/// "Dec 10 22:22", local time.
pub(crate) fn when(ts: f64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|d| d.format("%b %d %H:%M").to_string())
        .unwrap_or_else(|| "?".into())
}

/// "8s", "3m 27s", "21m", "1h 05m".
pub(crate) fn duration(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

/// The last part of a project's path ("omx").
pub(crate) fn project_name(key: &str) -> String {
    if key.is_empty() || key == omx_core::usage::NO_PROJECT {
        return "no project".into();
    }
    std::path::Path::new(key)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| key.to_string())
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

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

pub(crate) fn quality_lines(rows: &[omx_core::quality::Summary], pal: &Palette) -> Vec<String> {
    let mut lines = heading(pal, "Task quality");
    if rows.is_empty() {
        lines.push(pal.dim("  No finished requests in this period."));
        return lines;
    }
    let ratings: u64 = rows.iter().map(|r| r.positive + r.negative).sum();
    if ratings == 0 {
        lines.push(
            pal.dim("  No ratings yet: rate an answer with /rate to fill the helpful column."),
        );
    }
    let mut sorted: Vec<_> = rows.iter().collect();
    sorted.sort_by(|a, b| b.tasks.cmp(&a.tasks).then(a.model.cmp(&b.model)));
    let table: Vec<Vec<String>> = sorted
        .iter()
        .map(|r| {
            let votes = r.positive + r.negative;
            vec![
                r.model.rsplit('/').next().unwrap_or(&r.model).to_string(),
                r.use_case.clone(),
                r.role.clone(),
                r.tasks.to_string(),
                format!("{}/{}", r.finished, r.tasks),
                if r.escalated > 0 {
                    r.escalated.to_string()
                } else {
                    "-".into()
                },
                if r.fully_priced < r.tasks && r.fully_priced == 0 {
                    "?".into()
                } else {
                    r.cost_per_finished.map(money).unwrap_or_else(|| "?".into())
                },
                r.avg_latency_ms
                    .map(|ms| duration(ms as u64))
                    .unwrap_or_else(|| "?".into()),
                if votes > 0 {
                    format!("{} of {votes}", pct(r.positive, votes))
                } else {
                    "-".into()
                },
            ]
        })
        .collect();
    for l in plot::table(
        &[
            "model",
            "use",
            "role",
            "tasks",
            "finished",
            "escalated",
            "cost each",
            "avg time",
            "helpful",
        ],
        &[
            Align::Left,
            Align::Left,
            Align::Left,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
        ],
        &table,
        pal,
    ) {
        lines.push(format!("  {l}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use omx_core::report::{ChatSpend, Day, ModelSpend, ProjectSpend};

    fn report() -> Report {
        let mut r = Report {
            days: 30,
            ..Default::default()
        };
        r.spending.models = vec![
            ModelSpend {
                model: "a/opus".into(),
                cost: 9.0,
                ..Default::default()
            },
            ModelSpend {
                model: "a/haiku".into(),
                cost: 1.0,
                ..Default::default()
            },
        ];
        let day = |date: &str, calls: u64, opus: f64, haiku: f64| Day {
            date: date.into(),
            calls,
            cost: opus + haiku,
            cost_by_model: [("a/opus".to_string(), opus), ("a/haiku".to_string(), haiku)]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        r.daily = vec![
            day("2026-12-10", 0, 0.0, 0.0),
            day("2026-12-11", 5, 1.0, 1.0),
            day("2026-12-12", 0, 0.0, 0.0),
            day("2026-12-13", 9, 8.0, 0.0),
        ];
        r.spending.projects = vec![
            ProjectSpend {
                project: "/p/game".into(),
                calls: 10,
                requests: 3,
                cost: 8.0,
            },
            ProjectSpend {
                project: "/p/omx".into(),
                calls: 4,
                requests: 1,
                cost: 2.0,
            },
        ];
        r.spending.chats = vec![ChatSpend {
            session: "s".into(),
            project: "/p/game".into(),
            first: 1_000.0,
            last: 2_000.0,
            requests: 4,
            calls: 30,
            cost: 5.25,
            parallel: 4,
            failed: 1,
            failed_cost: 1.25,
            models: vec![("a/opus".into(), 5.2)],
            biggest_context: 114_000,
            longest_ms: 460_000,
        }];
        r
    }

    #[test]
    fn days_chart_shows_busy_days_split_by_model() {
        let out = days_chart(&report(), 60, &Palette::PLAIN);
        assert_eq!(out[0], "# opus  = haiku");
        // quiet days are left out
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(
            out[1].starts_with("Fri Dec 11 #") && out[1].contains("$2.00"),
            "{out:?}"
        );
        assert!(
            out[2].starts_with("Sun Dec 13 #") && out[2].contains("9 calls"),
            "{out:?}"
        );
    }

    #[test]
    fn where_section_names_projects_and_expensive_chats() {
        let out = where_section(&report(), 100, &Palette::PLAIN).join("\n");
        assert!(out.contains("Where the money went"), "{out}");
        assert!(out.contains("game") && out.contains("80%"), "{out}");
        assert!(
            out.contains("4 requests · up to 4 at once · 30 calls"),
            "{out}"
        );
        assert!(
            out.contains("opus $5.20 · context up to 114k · longest request 7m 40s"),
            "{out}"
        );
        assert!(
            out.contains("$1.25 of it on 1 request that didn't finish well"),
            "{out}"
        );
    }
}
