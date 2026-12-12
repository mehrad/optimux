//! `omx usage [--project]`: calls, tokens, cost and savings.

use anyhow::Result;
use omx_core::usage::{self, Period, Totals};

use crate::app::App;

pub fn money(x: f64) -> String {
    if x.abs() < 0.01 && x != 0.0 {
        format!("${x:.4}")
    } else {
        format!("${x:.2}")
    }
}

fn cost(t: &Totals) -> String {
    let mut s = money(t.cost);
    if t.calls_without_cost > 0 {
        s.push('*');
    }
    s
}

fn row(label: &str, t: &Totals) -> String {
    format!(
        "{label:<14} {:>7} {:>12} {:>12} {:>10}",
        t.calls,
        t.prompt_tokens,
        t.completion_tokens,
        cost(t)
    )
}

fn breakdown(title: &str, period: &Period) {
    if period.by_model.is_empty() {
        return;
    }
    println!("\n{title}");
    for (role, t) in &period.by_role {
        println!("  {}", row(role, t));
    }
    for (model, t) in &period.by_model {
        let billing = if omx_core::pricing::is_subscription(model) {
            " (historical ChatGPT subscription)"
        } else {
            ""
        };
        println!("  {model}{billing}\n  {}", row("", t));
    }
}

pub fn run(app: &App, this_project: bool) -> Result<()> {
    let (config, _) = app.effective_config()?;
    let project = this_project.then_some(app.project.key.as_str());
    let entries = usage::read_entries(&app.store, project, 0.0)?;
    match project {
        Some(_) => println!(
            "Usage of {} ({})\n",
            app.project.name,
            app.project.root.display()
        ),
        None => println!("Usage of all projects\n"),
    }
    if entries.is_empty() {
        println!("No model calls yet.");
        return Ok(());
    }
    let s = usage::summary(&entries, omx_core::store::now());
    println!(
        "{:<14} {:>7} {:>12} {:>12} {:>10}",
        "", "calls", "tokens in", "tokens out", "cost"
    );
    for (label, p) in [
        ("Today", &s.today),
        ("Last 7 days", &s.last_7_days),
        ("This month", &s.this_month),
        ("All time", &s.all_time),
    ] {
        println!("{}", row(label, &p.total));
    }
    breakdown("This month, by role and model", &s.this_month);
    if project.is_none() && s.all_time.by_project.len() > 1 {
        println!("\nBy project (all time)");
        for (p, t) in &s.all_time.by_project {
            println!("  {}", row(&short(p), t));
        }
    }
    let sv = usage::savings(&config, &entries);
    if sv.total.calls > 0 {
        let share = sv
            .total
            .saved_share()
            .map(|x| format!(" ({:.0}%)", x * 100.0))
            .unwrap_or_default();
        println!(
            "\nSavings: spent {}, {} would have cost {} → saved {}{share}",
            money(sv.total.spent),
            config.routing.complex,
            money(sv.total.reference),
            money(sv.total.saved())
        );
    }
    if s.all_time.total.calls_without_cost > 0 || sv.not_measured_calls > 0 {
        let subscription = entries
            .iter()
            .filter(|entry| omx_core::pricing::is_subscription(&entry.model))
            .count() as u64;
        if subscription > 0 {
            println!(
                "\n* {subscription} historical calls used the retired ChatGPT subscription integration."
            );
        }
        let unknown = s
            .all_time
            .total
            .calls_without_cost
            .saturating_sub(subscription);
        if unknown > 0 {
            println!(
                "\n* {unknown} calls have an unknown API price. Model prices can be set in {}.",
                app.loaded.paths.config().display()
            );
        }
    }
    Ok(())
}

/// A project key (its path) shortened for a table.
fn short(key: &str) -> String {
    let home = dirs_home();
    match key.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => key.to_string(),
    }
}

fn dirs_home() -> String {
    std::env::var("HOME").unwrap_or_default()
}
