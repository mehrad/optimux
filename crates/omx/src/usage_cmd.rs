//! `omx usage [--project]`: calls, tokens, cost and savings.

use anyhow::Result;
use omx_core::usage::{self, Totals};

use crate::app::App;
use crate::plot::{self, Align, Palette};

pub fn money(x: f64) -> String {
    // an empty sum of f64 is -0.0, which would print as "$-0.00"
    let x = if x == 0.0 { 0.0 } else { x };
    if x.abs() < 0.01 && x != 0.0 {
        format!("${x:.4}")
    } else {
        format!("${x:.2}")
    }
}

/// A token count people can read at a glance: 912, 41k, 3.5M.
pub fn tokens(n: u64) -> String {
    let n = n as f64;
    if n < 1_000.0 {
        format!("{n:.0}")
    } else if n < 10_000.0 {
        format!("{:.1}k", n / 1e3)
    } else if n < 999_500.0 {
        format!("{:.0}k", n / 1e3)
    } else if n < 999_500_000.0 {
        format!("{:.1}M", n / 1e6)
    } else {
        format!("{:.1}B", n / 1e9)
    }
}

fn cost(t: &Totals) -> String {
    let mut s = money(t.cost);
    if t.calls_without_cost > 0 {
        s.push('*');
    }
    s
}

fn cells(label: String, t: &Totals) -> Vec<String> {
    vec![
        label,
        t.calls.to_string(),
        tokens(t.prompt_tokens),
        tokens(t.completion_tokens),
        cost(t),
    ]
}

const HEADER: [&str; 5] = ["", "calls", "input", "output", "cost"];
const ALIGN: [Align; 5] = [
    Align::Left,
    Align::Right,
    Align::Right,
    Align::Right,
    Align::Right,
];

fn print_table(title: &str, first: &str, rows: Vec<Vec<String>>, pal: &Palette) {
    if rows.is_empty() {
        return;
    }
    println!("\n{}", pal.bold(title));
    let mut header = HEADER.to_vec();
    header[0] = first;
    let mut align = ALIGN.to_vec();
    if rows[0].len() > HEADER.len() {
        header.push("share");
        align.push(Align::Left);
    }
    for l in plot::table(&header, &align, &rows, pal) {
        println!("  {l}");
    }
}

/// [`cells`] with each row's share of the cost: a percentage and a bar.
fn with_shares(rows: Vec<(String, &Totals)>, pal: &Palette) -> Vec<Vec<String>> {
    let total: f64 = rows.iter().map(|r| r.1.cost).sum();
    let top = rows.iter().map(|r| r.1.cost).fold(0.0, f64::max);
    rows.into_iter()
        .map(|(label, t)| {
            let mut c = cells(label, t);
            c.push(if total > 0.0 && t.cost >= 0.005 {
                format!(
                    "{:>3.0}% {}",
                    t.cost / total * 100.0,
                    pal.paint(plot::Color::Orange, &plot::bar(t.cost / top * 20.0, pal))
                )
            } else {
                String::new()
            });
            c
        })
        .collect()
}

/// Most expensive first, then most calls.
fn ranked(m: &std::collections::BTreeMap<String, Totals>) -> Vec<(&String, &Totals)> {
    let mut v: Vec<_> = m.iter().collect();
    v.sort_by(|a, b| {
        b.1.cost
            .total_cmp(&a.1.cost)
            .then(b.1.calls.cmp(&a.1.calls))
    });
    v
}

pub fn run(app: &App, this_project: bool) -> Result<()> {
    let (config, _) = app.effective_config()?;
    let pal = Palette::detect();
    let project = this_project.then_some(app.project.key.as_str());
    let entries = usage::read_entries(&app.store, project, 0.0)?;
    let scope = match project {
        Some(_) => format!("{} ({})", app.project.name, app.project.root.display()),
        None => "all projects".into(),
    };
    println!("{}", pal.bold(&format!("Usage · {scope}")));
    if entries.is_empty() {
        println!("\nNo model calls yet.");
        return Ok(());
    }
    let s = usage::summary(&entries, omx_core::store::now());
    let periods = [
        ("Today", &s.today),
        ("Last 7 days", &s.last_7_days),
        ("This month", &s.this_month),
        ("All time", &s.all_time),
    ];
    print_table(
        "Totals",
        "",
        periods
            .iter()
            .map(|(label, p)| cells(label.to_string(), &p.total))
            .collect(),
        &pal,
    );
    let month = &s.this_month;
    print_table(
        "This month by model",
        "model",
        with_shares(
            ranked(&month.by_model)
                .into_iter()
                .map(|(model, t)| {
                    let label = if omx_core::pricing::is_subscription(model) {
                        format!("{model} (ChatGPT plan, retired)")
                    } else {
                        model.clone()
                    };
                    (label, t)
                })
                .collect(),
            &pal,
        ),
        &pal,
    );
    print_table(
        "This month by role",
        "role",
        with_shares(
            ranked(&month.by_role)
                .into_iter()
                .map(|(role, t)| (role.clone(), t))
                .collect(),
            &pal,
        ),
        &pal,
    );
    if project.is_none() && s.all_time.by_project.len() > 1 {
        print_table(
            "By project (all time)",
            "project",
            with_shares(
                ranked(&s.all_time.by_project)
                    .into_iter()
                    .map(|(p, t)| {
                        (
                            if p.is_empty() || p == usage::NO_PROJECT {
                                "(no project: benchmark, setup)".into()
                            } else {
                                short(p)
                            },
                            t,
                        )
                    })
                    .collect(),
                &pal,
            ),
            &pal,
        );
    }
    let sv = usage::savings(&config, &entries);
    if sv.total.calls > 0 {
        let share = sv
            .total
            .saved_share()
            .map(|x| format!(" ({:.0}%)", x * 100.0))
            .unwrap_or_default();
        println!(
            "\n{} spent {}; all on {} would have cost {}, so routing saved {}{share}.",
            pal.bold("Savings:"),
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
        let unknown = s
            .all_time
            .total
            .calls_without_cost
            .saturating_sub(subscription);
        let mut notes = Vec::new();
        if subscription > 0 {
            notes.push(format!(
                "{subscription} calls ran on the retired ChatGPT plan sign-in, which had no per-call price."
            ));
        }
        if unknown > 0 {
            notes.push(format!(
                "{unknown} calls have an unknown API price. Model prices can be set in {}.",
                app.loaded.paths.config().display()
            ));
        }
        println!();
        for n in notes {
            println!("{}", pal.dim(&format!("* {n}")));
        }
    }
    println!(
        "{}",
        pal.dim("`omx report` shows where the money went, request by request.")
    );
    Ok(())
}

/// A project key (its path) shortened for a table.
pub fn short(key: &str) -> String {
    let home = dirs_home();
    match key.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => key.to_string(),
    }
}

fn dirs_home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_never_shows_minus_zero() {
        let empty: f64 = std::iter::empty::<f64>().sum();
        assert_eq!(money(empty), "$0.00");
        assert_eq!(money(0.004), "$0.0040");
        assert_eq!(money(-1.5), "$-1.50");
    }

    #[test]
    fn tokens_read_at_a_glance() {
        assert_eq!(tokens(0), "0");
        assert_eq!(tokens(915), "915");
        assert_eq!(tokens(8_401), "8.4k");
        assert_eq!(tokens(29_660), "30k");
        assert_eq!(tokens(305_493), "305k");
        assert_eq!(tokens(999_700), "1.0M");
        assert_eq!(tokens(13_031_515), "13.0M");
        assert_eq!(tokens(2_500_000_000), "2.5B");
    }
}
