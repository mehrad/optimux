//! `omx bench` (and `/bench` in the chat): the routing benchmark. Sends the
//! labelled prompts of a suite to one or more Conductors, then shows how
//! each scored, with a confusion matrix and the prompts it got wrong.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use anyhow::{Result, bail};
use omx_core::bench::{self, Label, Run, Score, Suite};
use omx_core::llm::genai_provider::GenaiProvider;
use omx_core::security::SecretMask;

use crate::app::App;
use crate::plot::{self, Bar, Color, Palette};
use crate::usage_cmd::money;

#[derive(Debug, Clone)]
pub struct Opts {
    /// Conductors to measure; empty: the one in the routing.
    pub models: Vec<String>,
    pub suite: Option<PathBuf>,
    pub repeat: usize,
    pub concurrency: usize,
    pub json: bool,
    /// Run without asking first.
    pub yes: bool,
    pub save: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            models: Vec::new(),
            suite: None,
            repeat: 1,
            concurrency: 4,
            json: false,
            yes: false,
            save: true,
        }
    }
}

pub async fn run(app: &mut App, o: Opts) -> Result<()> {
    let (config, _) = app.effective_config()?;
    let suite = match &o.suite {
        Some(p) => Suite::load(p)?,
        None => Suite::bundled(),
    };
    let models = if o.models.is_empty() {
        vec![config.routing.conductor.clone()]
    } else {
        o.models.clone()
    };
    if models.iter().any(|m| m.is_empty() || m == "off") {
        bail!(
            "there is no Conductor to measure (routing.conductor is off or unset): give one with --model, e.g. `omx bench --model openai/gpt-5-nano`"
        );
    }
    if models
        .iter()
        .any(|model| omx_core::pricing::is_subscription(model))
    {
        bail!("The routing benchmark requires a Conductor API or local model.");
    }
    let pal = Palette::detect();
    let repeat = o.repeat.max(1);
    let calls = suite.cases.len() * repeat * models.len();
    let mut estimate = Some(0.0);
    for m in &models {
        estimate = estimate
            .zip(bench::estimate_cost(&config, m, &suite, repeat))
            .map(|(a, b)| a + b);
    }
    if !o.json {
        println!(
            "{} {}: {} cases ({} chat, {} simple, {} complex){}",
            pal.bold("Routing benchmark"),
            suite.name,
            suite.cases.len(),
            suite.count(Label::Chat),
            suite.count(Label::Simple),
            suite.count(Label::Complex),
            if repeat > 1 {
                format!(" × {repeat}")
            } else {
                String::new()
            },
        );
        println!(
            "{} call{} to {}, about {}",
            calls,
            if calls == 1 { "" } else { "s" },
            models.join(", "),
            estimate
                .map(money)
                .unwrap_or_else(|| "an unknown cost (no price for the model)".into())
        );
    }
    if !o.yes {
        if !std::io::stdin().is_terminal() {
            bail!("a run calls the model and costs money: add --yes to run it without asking");
        }
        print!("Run it? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Not run.");
            return Ok(());
        }
    }

    let provider = GenaiProvider::from_loaded(&app.loaded);
    let mask = SecretMask::from_env(&app.loaded.secrets);
    let progress = !o.json && std::io::stderr().is_terminal();
    let mut done: Vec<(Run, Score)> = Vec::new();
    for model in &models {
        let setup = bench::Setup {
            provider: &provider,
            config: &config,
            mask: &mask,
            conductor: model,
            repeat,
            concurrency: o.concurrency,
        };
        let mut wrong = 0;
        let run = bench::run(&setup, &suite, |r, n, total| {
            wrong += !r.correct() as usize;
            if progress {
                eprint!("\r\x1b[2K  {model}  {n}/{total}  {wrong} wrong");
            }
        })
        .await?;
        if progress {
            eprint!("\r\x1b[2K");
        }
        bench::record_usage(&app.store, &config, &run)?;
        if o.save {
            bench::save(&mut app.store, &run)?;
        }
        let score = Score::of(&run);
        done.push((run, score));
    }

    if o.json {
        let out: Vec<_> = done
            .iter()
            .map(|(run, score)| {
                serde_json::json!({
                    "run": run,
                    "score": score,
                    "accuracy": score.accuracy(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    let day = 86_400.0;
    let quality =
        omx_core::quality::summarize(&app.store, None, omx_core::store::now() - 30.0 * day)?;
    let width = plot::term_width();
    for (run, score) in &done {
        println!();
        for l in show_run(run, score, Some(&suite), width, &pal) {
            println!("{l}");
        }
    }
    if done.len() > 1 {
        println!("\n{}", pal.bold("Compared"));
        let acc: Vec<Bar> = done
            .iter()
            .map(|(r, s)| Bar {
                label: r.conductor.clone(),
                value: s.accuracy(),
                text: format!("{:.0}%", s.accuracy() * 100.0),
                color: Color::Green,
            })
            .collect();
        println!("{}", pal.dim("accuracy"));
        for l in plot::bars(&acc, Some(1.0), width.min(80), &pal) {
            println!("  {l}");
        }
        let cost: Vec<Bar> = done
            .iter()
            .map(|(r, s)| Bar {
                label: r.conductor.clone(),
                value: s.cost,
                text: money(s.cost),
                color: Color::Orange,
            })
            .collect();
        println!("{}", pal.dim("cost of the run"));
        for l in plot::bars(&cost, None, width.min(80), &pal) {
            println!("  {l}");
        }
    }
    if o.save {
        println!(
            "\n{}",
            pal.dim("Saved. `omx report --bench` shows the runs over time.")
        );
    }
    for line in crate::report_cmd::quality_lines(&quality) {
        println!("{line}");
    }

    Ok(())
}

/// One run: the score, the matrix, recall by class and what it got wrong.
/// `suite` gives the prompts of the misses (a stored run has only ids).
pub fn show_run(
    run: &Run,
    s: &Score,
    suite: Option<&Suite>,
    width: usize,
    pal: &Palette,
) -> Vec<String> {
    let mut out = Vec::new();
    out.push(format!(
        "{}  {}",
        pal.bold(&run.conductor),
        pal.dim(&format!("{} · {}", run.suite, crate::app::when(run.ts)))
    ));
    let acc = s.accuracy() * 100.0;
    let acc_text = format!("{acc:.0}% right");
    let acc_color = if acc >= 85.0 {
        Color::Green
    } else if acc >= 65.0 {
        Color::Orange
    } else {
        Color::Red
    };
    out.push(format!(
        "  {} ({}/{})  ·  under-routed {}  ·  over-routed {}  ·  errors {}  ·  {}  ·  p50 {} ms, p95 {} ms",
        pal.paint(acc_color, &acc_text),
        s.correct,
        s.cases,
        s.under,
        s.over,
        s.errors,
        money(s.cost),
        s.p50_ms,
        s.p95_ms
    ));
    out.push(pal.dim(
        "  under-routed: complex work sent to the cheap model · over-routed: easy work sent to the strong one",
    ));
    out.push(String::new());
    let labels = Label::ALL.map(Label::as_str);
    for l in plot::matrix(&s.matrix, &labels, pal) {
        out.push(format!("  {l}"));
    }
    out.push(String::new());
    out.push(pal.dim("  right, by class"));
    let recall: Vec<Bar> = Label::ALL
        .iter()
        .map(|&l| {
            let n = s.expected(run, l);
            let ok = s.matrix[l.index()][l.index()];
            Bar {
                label: l.as_str().into(),
                value: s.recall(run, l),
                text: format!("{:.0}% ({ok}/{n})", s.recall(run, l) * 100.0),
                color: Color::Blue,
            }
        })
        .collect();
    for l in plot::bars(&recall, Some(1.0), width.min(80), pal) {
        out.push(format!("  {l}"));
    }
    let misses: Vec<_> = run.results.iter().filter(|r| !r.correct()).collect();
    if !misses.is_empty() {
        out.push(String::new());
        out.push(pal.dim(&format!("  wrong ({})", misses.len())));
        const MAX: usize = 15;
        let pick_w = misses
            .iter()
            .take(MAX)
            .map(|r| pick(r).chars().count())
            .max()
            .unwrap_or(0);
        let id_w = misses
            .iter()
            .take(MAX)
            .map(|r| r.case_id.chars().count().min(26))
            .max()
            .unwrap_or(0);
        let prompt_w = width.saturating_sub(id_w + pick_w + 8).max(20);
        for r in misses.iter().take(MAX) {
            let prompt = suite
                .and_then(|s| s.cases.iter().find(|c| c.id == r.case_id))
                .map(|c| clip(&c.prompt, prompt_w))
                .unwrap_or_default();
            let p = pick(r);
            let gap = pick_w - p.chars().count();
            out.push(
                format!(
                    "  {:<id_w$}  {}{}  {}",
                    clip(&r.case_id, 26),
                    pal.paint(Color::Red, &p),
                    " ".repeat(gap),
                    pal.dim(&prompt)
                )
                .trim_end()
                .to_string(),
            );
        }
        if misses.len() > MAX {
            out.push(pal.dim(&format!(
                "  … and {} more (--json lists them all)",
                misses.len() - MAX
            )));
        }
    }
    out
}

/// "complex → simple", or the error when it didn't decide.
fn pick(r: &omx_core::bench::CaseResult) -> String {
    let got = match (r.got, &r.error) {
        (Some(g), _) => g.as_str().to_string(),
        (None, Some(e)) => format!("error: {}", clip(e, 40)),
        (None, None) => "error".into(),
    };
    format!("{} → {got}", r.expected.as_str())
}

/// At most `n` characters, on one line.
fn clip(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= n {
        one
    } else {
        let mut t: String = one.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omx_core::bench::CaseResult;

    fn result(id: &str, expected: Label, got: Option<Label>) -> CaseResult {
        CaseResult {
            case_id: id.into(),
            expected,
            got,
            ms: 100,
            usage: None,
            cost: None,
            error: got.is_none().then(|| "the call failed".to_string()),
        }
    }

    #[test]
    fn shows_a_run_with_its_misses() {
        let run = Run {
            ts: 0.0,
            conductor: "acme/router".into(),
            suite: "t".into(),
            suite_hash: "h".into(),
            repeat: 1,
            results: vec![
                result("a", Label::Chat, Some(Label::Chat)),
                result("b", Label::Complex, Some(Label::Simple)),
                result("c", Label::Simple, None),
            ],
        };
        let s = Score::of(&run);
        let lines = show_run(&run, &s, None, 80, &Palette::PLAIN).join("\n");
        assert!(lines.contains("33% right (1/3)"), "{lines}");
        assert!(lines.contains("under-routed 1"), "{lines}");
        assert!(lines.contains("  b  complex → simple"), "{lines}");
        assert!(lines.contains("simple → error: the call failed"), "{lines}");
        assert!(lines.contains("[1]"), "{lines}");
    }

    #[test]
    fn clips_to_one_line() {
        assert_eq!(clip("a\n  b", 10), "a b");
        assert_eq!(clip("abcdef", 4), "abc…");
    }
}
