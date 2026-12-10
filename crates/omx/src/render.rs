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
    let mut rows: Vec<Vec<String>> = Vec::new();
    let flush = |rows: &mut Vec<Vec<String>>, out: &mut Vec<(String, Tint)>| {
        if !rows.is_empty() {
            out.extend(table(rows));
            rows.clear();
        }
    };
    for line in text.lines() {
        let t = line.trim_start();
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
    out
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
