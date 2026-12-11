//! How agent work looks in the chat: a short label for each command
//! ("Read README.md", "Find *.gd in scripts") and a light Markdown
//! renderer for reports (headings, lists, tables, code blocks).
//! Plain functions over text, so they are tested without a terminal.

use unicode_width::UnicodeWidthStr;

use crate::editor::Tint;

/// The widest a table cell is drawn; longer cells are cut with "…".
const CELL_CHARS: usize = 60;
/// Characters of a step's target shown.
const TARGET_CHARS: usize = 70;

/// A command as one step: a verb ("Read", "List", "Find", "Search", "Git",
/// "Run") and what it works on. `root` is the project folder: paths in it
/// are shown relative.
pub fn step(command: &str, root: &str) -> (&'static str, String) {
    let cmd = relative(command, root);
    let parts: Vec<&str> = split_top(&cmd, &["&&", "||", ";", "\n"])
        .into_iter()
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.starts_with("cd "))
        .collect();
    let described: Vec<(&'static str, String)> = parts.iter().map(|p| one(p)).collect();
    let Some((verb, _)) = described.first() else {
        return ("Run", short(cmd.trim(), TARGET_CHARS));
    };
    let verb = if described.iter().all(|(v, _)| v == verb) {
        *verb
    } else {
        "Run"
    };
    let target = if verb == "Run" && described.len() > 1 {
        cmd.trim().to_string()
    } else {
        described
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    (verb, short(&target, TARGET_CHARS))
}

/// One simple command (pipes allowed) as a step.
fn one(part: &str) -> (&'static str, String) {
    let pipeline = split_top(part, &["|"]);
    let first = pipeline.first().copied().unwrap_or(part).trim();
    let words = words(first);
    let Some(name) = words.first().map(|w| w.rsplit('/').next().unwrap_or(w)) else {
        return ("Run", part.to_string());
    };
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let plain: Vec<&str> = args
        .iter()
        .copied()
        .filter(|a| !a.starts_with('-') && !a.chars().all(|c| c.is_ascii_digit()))
        .collect();
    let or_dot = |v: Vec<&str>| {
        if v.is_empty() {
            ".".to_string()
        } else {
            v.join(" ")
        }
    };
    match name {
        "cat" | "head" | "tail" | "nl" | "less" | "bat" => ("Read", or_dot(plain)),
        "sed" if args.contains(&"-n") => {
            let mut files = plain.clone();
            let range = if files.is_empty() {
                String::new()
            } else {
                files.remove(0).trim_end_matches('p').to_string()
            };
            let mut t = or_dot(files);
            if !range.is_empty() {
                t.push_str(&format!(" (lines {range})"));
            }
            ("Read", t)
        }
        "ls" | "tree" => ("List", or_dot(plain)),
        "find" => {
            let dir = args
                .first()
                .filter(|a| !a.starts_with('-'))
                .copied()
                .unwrap_or(".");
            let names: Vec<&str> = args
                .windows(2)
                .filter(|w| matches!(w[0], "-name" | "-iname" | "-path"))
                .map(|w| w[1])
                .collect();
            if names.is_empty() {
                ("Find", format!("files in {dir}"))
            } else {
                ("Find", format!("{} in {dir}", names.join(" ")))
            }
        }
        "grep" | "egrep" | "rg" | "ag" => {
            let mut it = plain.into_iter();
            let pat = it.next().unwrap_or("");
            let rest: Vec<&str> = it.collect();
            if rest.is_empty() {
                ("Search", format!("\"{pat}\""))
            } else {
                ("Search", format!("\"{pat}\" in {}", rest.join(" ")))
            }
        }
        "wc" => ("Count", short(first, TARGET_CHARS)),
        "git" => ("Git", args.join(" ")),
        _ => ("Run", part.trim().to_string()),
    }
}

/// Shell-like words: quotes group and are dropped.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut w = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => w.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut w));
                    in_word = false;
                }
            }
            None => {
                w.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(w);
    }
    out
}

/// `root/x` → `x`, `root` → `.`.
fn relative(command: &str, root: &str) -> String {
    if root.is_empty() || root == "/" {
        return command.to_string();
    }
    let root = root.trim_end_matches('/');
    command.replace(&format!("{root}/"), "").replace(root, ".")
}

/// Split at separators outside quotes.
fn split_top<'a>(s: &'a str, seps: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut quote: Option<char> = None;
    let mut start = 0;
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < s.len() {
        let c = bytes[i] as char;
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None => {
                if let Some(sep) = seps.iter().find(|sep| s[i..].starts_with(**sep)) {
                    // "||" is not a pipe
                    let pipe_of_or =
                        *sep == "|" && (s[i..].starts_with("||") || s[..i].ends_with('|'));
                    if !pipe_of_or {
                        out.push(&s[start..i]);
                        i += sep.len();
                        start = i;
                        continue;
                    }
                }
            }
        }
        i += c.len_utf8().max(1);
        while i < s.len() && !s.is_char_boundary(i) {
            i += 1;
        }
    }
    out.push(&s[start..]);
    out
}

/// One line, cut to `chars` with "…".
pub fn short(s: &str, chars: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= chars {
        one_line
    } else {
        let cut: String = one_line.chars().take(chars.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

// --------------------------------------------------------------- markdown

/// `**a**` and `` `b` `` without their marks.
fn inline(s: &str) -> String {
    s.replace("**", "").replace("__", "").replace('`', "")
}

fn table_row(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !(t.starts_with('|') && t.ends_with('|') && t.len() >= 2) {
        return None;
    }
    Some(
        t[1..t.len() - 1]
            .split('|')
            .map(|c| short(&inline(c.trim()), CELL_CHARS))
            .collect(),
    )
}

fn is_rule_row(cells: &[String]) -> bool {
    cells
        .iter()
        .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

fn pad(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(w)))
}

/// A Markdown table drawn with box lines.
fn table(rows: &[Vec<String>]) -> Vec<(String, Tint)> {
    let header = rows.first().cloned().unwrap_or_default();
    let body: Vec<&Vec<String>> = rows.iter().skip(1).filter(|r| !is_rule_row(r)).collect();
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0; cols];
    for r in rows.iter().filter(|r| !is_rule_row(r)) {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(UnicodeWidthStr::width(c.as_str()));
        }
    }
    let rule = |l: &str, m: &str, r: &str| {
        let segs: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        format!("{l}{}{r}", segs.join(m))
    };
    let row = |cells: &[String]| {
        let segs: Vec<String> = (0..cols)
            .map(|i| {
                format!(
                    " {} ",
                    pad(cells.get(i).map(String::as_str).unwrap_or(""), widths[i])
                )
            })
            .collect();
        format!("│{}│", segs.join("│"))
    };
    let mut out = vec![(rule("┌", "┬", "┐"), Tint::Dim), (row(&header), Tint::Bold)];
    if !body.is_empty() {
        out.push((rule("├", "┼", "┤"), Tint::Dim));
        out.extend(body.iter().map(|r| (row(r), Tint::Plain)));
    }
    out.push((rule("└", "┴", "┘"), Tint::Dim));
    out
}

/// Markdown as tinted lines: headings bold, lists with bullets, tables
/// with box lines, code blocks dim, emphasis marks dropped.
pub fn markdown(text: &str) -> Vec<(String, Tint)> {
    let mut out: Vec<(String, Tint)> = Vec::new();
    let mut code = false;
    // inside a ```chart block: its body so far
    let mut chart_body: Option<String> = None;
    let mut rows: Vec<Vec<String>> = Vec::new();
    let flush = |rows: &mut Vec<Vec<String>>, out: &mut Vec<(String, Tint)>| {
        if !rows.is_empty() {
            out.extend(table(rows));
            rows.clear();
        }
    };
    for line in text.lines() {
        let t = line.trim_start();
        if let Some(body) = &mut chart_body {
            if t.trim_end() == "```" {
                let pal = chart_palette();
                let width = crate::plot::term_width().saturating_sub(4);
                out.extend(
                    chart(body, width, &pal)
                        .into_iter()
                        .map(|l| (l, Tint::Plain)),
                );
                chart_body = None;
            } else {
                body.push_str(line);
                body.push('\n');
            }
            continue;
        }
        if !code && is_chart_fence(t) {
            flush(&mut rows, &mut out);
            chart_body = Some(String::new());
            continue;
        }
        if t.starts_with("```") {
            flush(&mut rows, &mut out);
            code = !code;
            continue;
        }
        if code {
            out.push((format!("  {line}"), Tint::Dim));
            continue;
        }
        if let Some(cells) = table_row(line) {
            rows.push(cells);
            continue;
        }
        flush(&mut rows, &mut out);
        let indent = &line[..line.len() - t.len()];
        if let Some(h) = t.strip_prefix("### ").or_else(|| t.strip_prefix("#### ")) {
            out.push((inline(h), Tint::Bold));
        } else if let Some(h) = t.strip_prefix("## ").or_else(|| t.strip_prefix("# ")) {
            if out.last().is_some_and(|(l, _)| !l.is_empty()) {
                out.push((String::new(), Tint::Plain));
            }
            out.push((format!("▌ {}", inline(h)), Tint::Teal));
        } else if matches!(t, "---" | "***" | "___") {
            out.push(("─".repeat(40), Tint::Dim));
        } else if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            out.push((format!("{indent}• {}", inline(item)), Tint::Plain));
        } else if let Some(q) = t.strip_prefix("> ") {
            out.push((format!("{indent}▏ {}", inline(q)), Tint::Dim));
        } else {
            out.push((inline(line), Tint::Plain));
        }
    }
    flush(&mut rows, &mut out);
    if let Some(body) = chart_body {
        // never closed: draw it if it is whole
        let pal = chart_palette();
        out.extend(
            chart(&body, crate::plot::term_width().saturating_sub(4), &pal)
                .into_iter()
                .map(|l| (l, Tint::Plain)),
        );
    }
    out
}

/// Charts in Markdown: Unicode always (the lines are tinted, so they go to
/// a terminal), color when stdout allows it.
fn chart_palette() -> crate::plot::Palette {
    crate::plot::Palette {
        unicode: true,
        ..crate::plot::Palette::detect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/Users/u/Projects/game";

    #[test]
    fn commands_become_steps() {
        let cases = [
            (
                "head -100 /Users/u/Projects/game/README.md",
                ("Read", "README.md"),
            ),
            ("ls -la /Users/u/Projects/game/ | head -30", ("List", ".")),
            (
                "find /Users/u/Projects/game/scripts -name \"*.gd\" | head -20",
                ("Find", "*.gd in scripts"),
            ),
            (
                "find tests -name '*.gd' | wc -l && find levels -name '*.tres' | wc -l",
                ("Find", "*.gd in tests · *.tres in levels"),
            ),
            ("sed -n '1,80p' src/a.rs", ("Read", "src/a.rs (lines 1,80)")),
            ("grep -rn \"fn main\" src", ("Search", "\"fn main\" in src")),
            ("git status --short", ("Git", "status --short")),
            ("cd sub && cargo test -q", ("Run", "cargo test -q")),
            (
                "cargo fmt && cargo test",
                ("Run", "cargo fmt && cargo test"),
            ),
        ];
        for (cmd, (verb, target)) in cases {
            assert_eq!(step(cmd, ROOT), (verb, target.to_string()), "{cmd}");
        }
    }

    #[test]
    fn markdown_tables_lists_and_headings() {
        let md = "## Project Analysis: **Subject**\n\nA game.\n\n| System | Location |\n|--------|----------|\n| **State** | `scripts/` |\n| UI | hud.gd |\n\n- one\n  - two\n```\nlet x = 1;\n```";
        let lines: Vec<String> = markdown(md).into_iter().map(|l| l.0).collect();
        assert_eq!(
            lines,
            [
                "▌ Project Analysis: Subject",
                "",
                "A game.",
                "",
                "┌────────┬──────────┐",
                "│ System │ Location │",
                "├────────┼──────────┤",
                "│ State  │ scripts/ │",
                "│ UI     │ hud.gd   │",
                "└────────┴──────────┘",
                "",
                "• one",
                "  • two",
                "  let x = 1;",
            ]
        );
    }
}

// ------------------------------------------------------------------ charts

/// A chart a model asked for: a ```chart block holding one JSON object
/// (the format is in the system prompt, `omx_core::prompt`).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
struct ChartSpec {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    values: Vec<f64>,
    #[serde(default)]
    series: Vec<SeriesSpec>,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
struct SeriesSpec {
    #[serde(default)]
    name: String,
    #[serde(default)]
    values: Vec<f64>,
}

/// A value with the chart's unit: "$1.20", "87%", "12 calls".
fn with_unit(v: f64, unit: &str) -> String {
    let whole = v.fract() == 0.0 && v.abs() < 1e15;
    let n = if whole || v.abs() >= 100.0 {
        format!("{v:.0}")
    } else if v.abs() >= 1.0 {
        format!("{v:.2}")
    } else {
        format!("{v:.4}")
    };
    match unit {
        "$" => crate::usage_cmd::money(v),
        "%" => format!("{n}%"),
        "" => n,
        u => format!("{n} {u}"),
    }
}

/// The lines of a chart block's body, drawn `width` columns wide. A body
/// that isn't a chart comes back as itself with a note, so nothing the
/// model wrote is lost.
pub fn chart(body: &str, width: usize, pal: &crate::plot::Palette) -> Vec<String> {
    use crate::plot::{self, Bar, Color, Series};
    let spec: ChartSpec = match serde_json::from_str(body.trim()) {
        Ok(s) => s,
        Err(e) => {
            let mut out: Vec<String> = body.lines().map(|l| pal.dim(&format!("  {l}"))).collect();
            out.push(pal.dim(&format!("  (this chart couldn't be drawn: {e})")));
            return out;
        }
    };
    // one list of values either way
    let first: Vec<f64> = if !spec.values.is_empty() {
        spec.values.clone()
    } else {
        spec.series
            .first()
            .map(|s| s.values.clone())
            .unwrap_or_default()
    };
    let label = |i: usize| {
        spec.labels
            .get(i)
            .cloned()
            .unwrap_or_else(|| (i + 1).to_string())
    };
    let unit = spec.unit.as_str();
    let mut out = Vec::new();
    if !spec.title.is_empty() {
        out.push(pal.bold(&spec.title));
    }
    let body: Vec<String> = match spec.kind.as_str() {
        "line" => {
            let series: Vec<Series> = if spec.series.is_empty() {
                vec![Series {
                    name: String::new(),
                    values: first.clone(),
                    color: Color::Blue,
                }]
            } else {
                spec.series
                    .iter()
                    .enumerate()
                    .map(|(i, s)| Series {
                        name: s.name.clone(),
                        values: s.values.clone(),
                        color: Color::SERIES[i % Color::SERIES.len()],
                    })
                    .collect()
            };
            let height = (width / 8).clamp(6, 12);
            plot::line_chart(
                &series,
                &spec.labels,
                width,
                height,
                &|v| with_unit(v, unit),
                pal,
            )
        }
        "stacked" => {
            let parts: Vec<(String, f64)> = first
                .iter()
                .enumerate()
                .map(|(i, v)| (label(i), *v))
                .collect();
            plot::stacked(&parts, width, pal)
        }
        "sparkline" | "spark" => {
            let lo = first
                .iter()
                .copied()
                .filter(|v| v.is_finite())
                .fold(f64::INFINITY, f64::min);
            let hi = first
                .iter()
                .copied()
                .filter(|v| v.is_finite())
                .fold(f64::NEG_INFINITY, f64::max);
            let range = if first.is_empty() || !lo.is_finite() {
                String::new()
            } else {
                format!("  {} … {}", with_unit(lo, unit), with_unit(hi, unit))
            };
            vec![format!(
                "{}{}",
                pal.paint(Color::Blue, &plot::sparkline(&first, pal)),
                pal.dim(&range)
            )]
        }
        // "bar" and anything unknown: bars read well for most lists
        _ => {
            let bars: Vec<Bar> = first
                .iter()
                .enumerate()
                .map(|(i, v)| Bar {
                    label: short(&label(i), 32),
                    value: *v,
                    text: with_unit(*v, unit),
                    color: Color::SERIES[i % Color::SERIES.len()],
                })
                .collect();
            let max = (unit == "%").then_some(100.0);
            plot::bars(&bars, max, width, pal)
        }
    };
    if body.is_empty() {
        out.push(pal.dim("(no numbers to draw)"));
    }
    out.extend(body);
    out
}

fn is_chart_fence(line: &str) -> bool {
    line.trim() == "```chart"
}

/// Streamed answer text with its ```chart blocks drawn. Text passes
/// through as it comes, except a line that may open a chart block (held
/// until it can't) and the block itself (drawn when it closes).
#[derive(Debug, Default)]
pub struct ChartStream {
    /// The start of the current line, while it could still be "```chart".
    held: String,
    /// Not at the start of a line: text passes straight through.
    mid_line: bool,
    /// Inside a chart block: its body so far.
    block: Option<String>,
}

impl ChartStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// What to print now for this piece of text.
    pub fn feed(&mut self, text: &str, width: usize, pal: &crate::plot::Palette) -> String {
        let mut out = String::new();
        for ch in text.chars() {
            if let Some(body) = &mut self.block {
                body.push(ch);
                if ch == '\n' {
                    let trimmed = body.trim_end_matches('\n');
                    let last = trimmed.rsplit('\n').next().unwrap_or(trimmed);
                    if last.trim() == "```" {
                        let json = trimmed[..trimmed.len() - last.len()].to_string();
                        for l in chart(&json, width, pal) {
                            out.push_str(&l);
                            out.push('\n');
                        }
                        self.block = None;
                    }
                }
                continue;
            }
            if self.mid_line {
                out.push(ch);
                if ch == '\n' {
                    self.mid_line = false;
                }
                continue;
            }
            self.held.push(ch);
            if ch == '\n' {
                if is_chart_fence(&self.held) {
                    self.block = Some(String::new());
                } else {
                    out.push_str(&self.held);
                }
                self.held.clear();
                continue;
            }
            let t = self.held.trim_start();
            if !"```chart".starts_with(t.trim_end()) || (t.len() > 8 && !t[8..].trim().is_empty()) {
                out.push_str(&self.held);
                self.held.clear();
                self.mid_line = true;
            }
        }
        out
    }

    /// The end of the answer: what is still held, as it was written
    /// (an unclosed chart block stays text).
    pub fn finish(&mut self, width: usize, pal: &crate::plot::Palette) -> String {
        let mut out = std::mem::take(&mut self.held);
        if let Some(body) = self.block.take() {
            if is_chart_fence(&out) {
                out.clear();
            }
            // a block whose closing fence never came: draw it if it is a
            // whole chart, else give the text back
            if serde_json::from_str::<serde_json::Value>(body.trim()).is_ok() {
                for l in chart(&body, width, pal) {
                    out.push_str(&l);
                    out.push('\n');
                }
            } else {
                out = format!("```chart\n{body}{out}");
            }
        }
        self.mid_line = false;
        out
    }
}

#[cfg(test)]
mod chart_tests {
    use super::*;
    use crate::plot::Palette;

    const PLAIN: Palette = Palette {
        color: false,
        unicode: false,
    };

    #[test]
    fn bar_line_stacked_and_sparkline_charts() {
        let bar = chart(
            r#"{"type":"bar","title":"Cost by model","unit":"$","labels":["haiku","opus"],"values":[0.31,0.0]}"#,
            40,
            &PLAIN,
        );
        assert_eq!(bar[0], "Cost by model");
        assert!(
            bar[1].starts_with("haiku #") && bar[1].ends_with("$0.31"),
            "{bar:?}"
        );
        assert!(
            bar[2].starts_with("opus ") && bar[2].ends_with("$0.00"),
            "{bar:?}"
        );

        let line = chart(
            r#"{"type":"line","unit":"$","labels":["a","b","c"],"series":[{"name":"spent","values":[0,1,2]},{"name":"ref","values":[1,2,4]}]}"#,
            40,
            &PLAIN,
        );
        assert!(line[0].starts_with("$4.00 |"), "{line:?}");
        assert!(
            line.last().unwrap().contains("* spent") && line.last().unwrap().contains("o ref"),
            "{line:?}"
        );

        let st = chart(
            r#"{"type":"stacked","labels":["simple","complex"],"values":[3,1]}"#,
            8,
            &PLAIN,
        );
        assert_eq!(st[1], "# simple 75%  = complex 25%");

        let sp = chart(
            r#"{"type":"sparkline","unit":"calls","values":[1,5,9]}"#,
            40,
            &PLAIN,
        );
        assert_eq!(
            sp,
            vec![
                "._#  1 calls … 9 calls"
                    .replace("._#", &crate::plot::sparkline(&[1.0, 5.0, 9.0], &PLAIN))
            ]
        );

        let pct = chart(
            r#"{"type":"bar","unit":"%","labels":["a"],"values":[50]}"#,
            20,
            &PLAIN,
        );
        assert!(pct[0].ends_with("50%"), "{pct:?}");
    }

    #[test]
    fn a_broken_chart_stays_readable() {
        let out = chart("{not json", 40, &PLAIN);
        assert!(out[0].contains("{not json"));
        assert!(out[1].contains("couldn't be drawn"));
        assert_eq!(
            chart(r#"{"type":"bar"}"#, 40, &PLAIN),
            vec!["(no numbers to draw)"]
        );
    }

    #[test]
    fn units() {
        assert_eq!(with_unit(3.0, "calls"), "3 calls");
        assert_eq!(with_unit(87.5, "%"), "87.50%");
        assert_eq!(with_unit(0.0042, ""), "0.0042");
        assert_eq!(with_unit(1.5, "$"), "$1.50");
    }

    /// Feed `text` in pieces of `n` characters, then finish.
    fn stream(text: &str, n: usize) -> String {
        let mut s = ChartStream::new();
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::new();
        for piece in chars.chunks(n) {
            out.push_str(&s.feed(&piece.iter().collect::<String>(), 40, &PLAIN));
        }
        out + &s.finish(40, &PLAIN)
    }

    #[test]
    fn the_stream_draws_chart_blocks_whatever_the_pieces() {
        let text = "Here is your cost:\n```chart\n{\"type\":\"bar\",\"labels\":[\"a\",\"b\"],\"values\":[2,1]}\n```\nMostly a.\n";
        let drawn = chart(
            r#"{"type":"bar","labels":["a","b"],"values":[2,1]}"#,
            40,
            &PLAIN,
        );
        let want = format!("Here is your cost:\n{}\nMostly a.\n", drawn.join("\n"));
        for n in [1, 2, 3, 7, 1000] {
            assert_eq!(stream(text, n), want, "pieces of {n}");
        }
    }

    #[test]
    fn the_stream_leaves_other_text_alone() {
        for text in [
            "plain text\nno charts\n",
            "```rust\nfn main() {}\n```\n",
            "```chartjs\nx\n```\n",
            "a ```chart in the middle\n",
            "ends without newline ```",
            "```cha",
        ] {
            for n in [1, 4, 100] {
                assert_eq!(stream(text, n), text, "{text:?} in pieces of {n}");
            }
        }
    }

    #[test]
    fn an_unclosed_block_is_drawn_or_given_back() {
        let whole = "```chart\n{\"type\":\"bar\",\"values\":[1]}\n";
        assert!(stream(whole, 3).contains('#'), "{}", stream(whole, 3));
        let cut = "```chart\n{\"type\":\"ba";
        assert_eq!(stream(cut, 2), cut);
    }

    #[test]
    fn markdown_draws_chart_blocks() {
        let md =
            "Costs:\n```chart\n{\"type\":\"bar\",\"labels\":[\"a\"],\"values\":[1]}\n```\nDone.";
        let lines: Vec<String> = markdown(md).into_iter().map(|l| l.0).collect();
        assert_eq!(lines[0], "Costs:");
        assert!(
            lines[1].starts_with("a ") && lines[1].contains('█'),
            "{lines:?}"
        );
        assert_eq!(lines.last().unwrap(), "Done.");
    }
}
