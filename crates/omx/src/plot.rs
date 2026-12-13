//! Charts drawn with text, for `omx report` and `omx bench`: bars, a
//! stacked bar, sparklines, a line chart and a confusion matrix.
//!
//! Every function returns lines and prints nothing, so each is tested
//! without a terminal. A [`Palette`] says whether to use color and Unicode:
//! at a terminal both (no color with NO_COLOR); piped, plain ASCII so the
//! output stays readable anywhere.

use std::io::IsTerminal;

/// The colors charts use (256-color codes, readable on dark and light).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Blue,
    Orange,
    Green,
    Red,
    Purple,
}

impl Color {
    fn code(self) -> u8 {
        match self {
            Color::Blue => 33,
            Color::Orange => 208,
            Color::Green => 35,
            Color::Red => 167,
            Color::Purple => 135,
        }
    }

    /// The colors given to series and segments, in order.
    pub const SERIES: [Color; 5] = [
        Color::Blue,
        Color::Orange,
        Color::Green,
        Color::Purple,
        Color::Red,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub color: bool,
    pub unicode: bool,
}

impl Palette {
    /// For stdout: Unicode at a terminal, color too unless NO_COLOR.
    pub fn detect() -> Self {
        let tty = std::io::stdout().is_terminal();
        Palette {
            color: tty && std::env::var_os("NO_COLOR").is_none(),
            unicode: tty,
        }
    }

    #[cfg(test)]
    pub const PLAIN: Palette = Palette {
        color: false,
        unicode: false,
    };

    #[cfg(test)]
    pub const UNICODE: Palette = Palette {
        color: false,
        unicode: true,
    };

    pub fn paint(&self, c: Color, s: &str) -> String {
        if self.color && !s.is_empty() {
            format!("\x1b[38;5;{}m{s}\x1b[0m", c.code())
        } else {
            s.to_string()
        }
    }

    pub fn dim(&self, s: &str) -> String {
        if self.color {
            format!("\x1b[2m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        if self.color {
            format!("\x1b[1m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    /// The fill of segment `i` of a stacked bar: distinct without color too.
    fn fill(&self, i: usize) -> char {
        if self.unicode {
            ['█', '▓', '▒', '░', '▚'][i % 5]
        } else {
            ['#', '=', '+', '-', '.'][i % 5]
        }
    }
}

/// The terminal's width in columns (80 when unknown), at most 120.
pub fn term_width() -> usize {
    crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(80)
        .clamp(40, 120)
}

/// Columns `s` takes on screen (color codes take none).
pub fn width_of(s: &str) -> usize {
    chars(s)
}

fn chars(s: &str) -> usize {
    if !s.contains('\x1b') {
        return unicode_width::UnicodeWidthStr::width(s);
    }
    let mut plain = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            // CSI: ESC [ ... final byte in @..~
            for d in it.by_ref() {
                if ('@'..='~').contains(&d) && d != '[' {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    unicode_width::UnicodeWidthStr::width(plain.as_str())
}

fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(chars(s))))
}

fn finite(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

// ------------------------------------------------------------------- table

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// Rows under a dim header, each column as wide as its widest cell, two
/// spaces apart. Cells may be colored. `align` gives each column's side
/// (missing ones are left).
pub fn table(header: &[&str], align: &[Align], rows: &[Vec<String>], pal: &Palette) -> Vec<String> {
    let cols = header
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    let mut w = vec![0; cols];
    for (i, h) in header.iter().enumerate() {
        w[i] = chars(h);
    }
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(chars(c));
        }
    }
    let line = |cells: Vec<String>| -> String {
        let mut out = Vec::with_capacity(cols);
        for (i, c) in cells.iter().enumerate() {
            let gap = " ".repeat(w[i].saturating_sub(chars(c)));
            out.push(match align.get(i).copied().unwrap_or(Align::Left) {
                Align::Left => format!("{c}{gap}"),
                Align::Right => format!("{gap}{c}"),
            });
        }
        out.join("  ").trim_end().to_string()
    };
    let mut out = Vec::with_capacity(rows.len() + 1);
    if !header.is_empty() {
        let h = line(header.iter().map(|h| h.to_string()).collect());
        out.push(pal.dim(&h));
    }
    for r in rows {
        let mut cells = r.clone();
        cells.resize(cols, String::new());
        out.push(line(cells));
    }
    out
}

// -------------------------------------------------------------------- bars

/// A bar `cells` long (fractional), with eighth-block precision in Unicode.
pub fn bar(cells: f64, pal: &Palette) -> String {
    let cells = finite(cells).max(0.0);
    if !pal.unicode {
        return "#".repeat(cells.round() as usize);
    }
    let eighths = (cells * 8.0).round() as usize;
    let mut s = "█".repeat(eighths / 8);
    if !eighths.is_multiple_of(8) {
        s.push([' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'][eighths % 8]);
    }
    s
}

/// One row of a bar chart.
#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub label: String,
    pub value: f64,
    /// Shown after the bar ("$1.20", "87%").
    pub text: String,
    pub color: Color,
}

/// Horizontal bars scaled to the largest value (or to `max` when given),
/// in `width` columns including the labels.
pub fn bars(rows: &[Bar], max: Option<f64>, width: usize, pal: &Palette) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let label_w = rows.iter().map(|r| chars(&r.label)).max().unwrap_or(0);
    let text_w = rows.iter().map(|r| chars(&r.text)).max().unwrap_or(0);
    let room = width.saturating_sub(label_w + text_w + 2).max(4);
    let top = max
        .unwrap_or_else(|| rows.iter().map(|r| finite(r.value)).fold(0.0, f64::max))
        .max(f64::MIN_POSITIVE);
    rows.iter()
        .map(|r| {
            let cells = (finite(r.value).max(0.0) / top * room as f64).min(room as f64);
            let b = bar(cells, pal);
            let gap = room.saturating_sub(chars(&b));
            format!(
                "{} {}{} {}",
                pad(&r.label, label_w),
                pal.paint(r.color, &b),
                " ".repeat(gap),
                r.text
            )
            .trim_end()
            .to_string()
        })
        .collect()
}

/// Split `width` cells between `values` in proportion, the rounding left
/// over going to the largest remainders, so the parts add up to `width`.
fn apportion(values: &[f64], width: usize) -> Vec<usize> {
    let total: f64 = values.iter().map(|v| finite(*v).max(0.0)).sum();
    if total <= 0.0 {
        return vec![0; values.len()];
    }
    let exact: Vec<f64> = values
        .iter()
        .map(|v| finite(*v).max(0.0) / total * width as f64)
        .collect();
    let mut cells: Vec<usize> = exact.iter().map(|x| x.floor() as usize).collect();
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|&a, &b| {
        (exact[b] - exact[b].floor())
            .partial_cmp(&(exact[a] - exact[a].floor()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let short = width - cells.iter().sum::<usize>();
    for &i in order.iter().take(short) {
        cells[i] += 1;
    }
    cells
}

/// One bar split into parts, and a legend with each part's share.
pub fn stacked(parts: &[(String, f64)], width: usize, pal: &Palette) -> Vec<String> {
    let total: f64 = parts.iter().map(|p| finite(p.1).max(0.0)).sum();
    if parts.is_empty() || total <= 0.0 {
        return Vec::new();
    }
    let values: Vec<f64> = parts.iter().map(|p| p.1).collect();
    let cells = apportion(&values, width.max(parts.len()));
    let mut line = String::new();
    let mut legend = Vec::new();
    for (i, ((name, v), n)) in parts.iter().zip(&cells).enumerate() {
        let color = Color::SERIES[i % Color::SERIES.len()];
        let fill = pal.fill(i);
        line.push_str(&pal.paint(color, &fill.to_string().repeat(*n)));
        legend.push(format!(
            "{} {name} {:.0}%",
            pal.paint(color, &fill.to_string()),
            finite(*v).max(0.0) / total * 100.0
        ));
    }
    vec![line, legend.join("  ")]
}

/// Horizontal bars, each split into the same parts (`legend` names them in
/// order), scaled to the largest row total, with a legend line first.
/// Rows are (label, a value per part, text after the bar).
pub fn stacked_bars(
    legend: &[String],
    rows: &[(String, Vec<f64>, String)],
    width: usize,
    pal: &Palette,
) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let label_w = rows.iter().map(|r| chars(&r.0)).max().unwrap_or(0);
    let text_w = rows.iter().map(|r| chars(&r.2)).max().unwrap_or(0);
    let room = width.saturating_sub(label_w + text_w + 2).max(4);
    let total =
        |r: &(String, Vec<f64>, String)| -> f64 { r.1.iter().map(|v| finite(*v).max(0.0)).sum() };
    let top = rows
        .iter()
        .map(total)
        .fold(0.0, f64::max)
        .max(f64::MIN_POSITIVE);
    let mut out = vec![
        legend
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let c = Color::SERIES[i % Color::SERIES.len()];
                format!("{} {name}", pal.paint(c, &pal.fill(i).to_string()))
            })
            .collect::<Vec<_>>()
            .join("  "),
    ];
    for r in rows {
        let t = total(r);
        let mut cells = ((t / top) * room as f64).round() as usize;
        if t > 0.0 {
            cells = cells.max(1);
        }
        let parts = apportion(&r.1, cells);
        let mut b = String::new();
        for (i, n) in parts.iter().enumerate() {
            let c = Color::SERIES[i % Color::SERIES.len()];
            b.push_str(&pal.paint(c, &pal.fill(i).to_string().repeat(*n)));
        }
        let gap = room.saturating_sub(cells);
        out.push(
            format!("{} {b}{} {}", pad(&r.0, label_w), " ".repeat(gap), r.2)
                .trim_end()
                .to_string(),
        );
    }
    out
}

// --------------------------------------------------------------- sparkline

/// One character per value, from the lowest to the highest (0 at the bottom).
pub fn sparkline(values: &[f64], pal: &Palette) -> String {
    let ticks: &[char] = if pal.unicode {
        &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']
    } else {
        &['_', '.', '-', '~', '=', '+', '*', '#']
    };
    let hi = values.iter().copied().map(finite).fold(0.0, f64::max);
    let lo = values.iter().copied().map(finite).fold(0.0, f64::min);
    values
        .iter()
        .map(|v| {
            if !v.is_finite() {
                return ' ';
            }
            if hi <= lo {
                return ticks[0];
            }
            let i = ((v - lo) / (hi - lo) * (ticks.len() - 1) as f64).round() as usize;
            ticks[i.min(ticks.len() - 1)]
        })
        .collect()
}

// -------------------------------------------------------------- line chart

#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    pub name: String,
    pub values: Vec<f64>,
    pub color: Color,
}

/// Braille dots: bit for (column 0..2, row 0..4) of a cell.
const DOTS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];

/// Lines over the same x values (one per day, say), `width` × `height`
/// cells of plot plus a y axis labelled with `fmt`, x labels under it
/// (first, middle and last of `x_labels`) and a legend.
pub fn line_chart(
    series: &[Series],
    x_labels: &[String],
    width: usize,
    height: usize,
    fmt: &dyn Fn(f64) -> String,
    pal: &Palette,
) -> Vec<String> {
    let n = series.iter().map(|s| s.values.len()).max().unwrap_or(0);
    if n == 0 {
        return Vec::new();
    }
    let all = series
        .iter()
        .flat_map(|s| s.values.iter().copied().map(finite));
    let hi = all.clone().fold(0.0, f64::max);
    let lo = all.fold(0.0, f64::min);
    let span = if hi > lo { hi - lo } else { 1.0 };
    let (hi_s, lo_s) = (fmt(hi), fmt(lo));
    let axis_w = chars(&hi_s).max(chars(&lo_s));
    let plot_w = width.saturating_sub(axis_w + 2).max(8);
    let height = height.max(2);
    // dot resolution
    let (dw, dh) = if pal.unicode {
        (plot_w * 2, height * 4)
    } else {
        (plot_w, height)
    };
    let x_of = |i: usize| -> usize {
        if n == 1 {
            0
        } else {
            (i * (dw - 1) + (n - 1) / 2) / (n - 1)
        }
    };
    let y_of = |v: f64| -> usize {
        let f = (finite(v) - lo) / span;
        // 0 at the top
        (dh - 1) - ((f * (dh - 1) as f64).round() as usize).min(dh - 1)
    };
    // per cell: dots and the series that drew last
    let mut cells = vec![vec![(0u8, None::<usize>); plot_w]; height];
    let ascii = ['*', 'o', '+', 'x', '%'];
    let mut put = |x: usize, y: usize, s: usize| {
        if pal.unicode {
            let c = &mut cells[y / 4][x / 2];
            c.0 |= DOTS[x % 2][y % 4];
            c.1 = Some(s);
        } else {
            cells[y][x] = (1, Some(s));
        }
    };
    for (si, s) in series.iter().enumerate() {
        let mut prev: Option<(usize, usize)> = None;
        for (i, v) in s.values.iter().enumerate() {
            if !v.is_finite() {
                prev = None;
                continue;
            }
            let (x, y) = (x_of(i), y_of(*v));
            match prev {
                // join the points so a steep line stays a line
                Some((px, py)) if pal.unicode => {
                    let steps = (x - px).max(py.abs_diff(y)).max(1);
                    for k in 0..=steps {
                        let xx = px + (x - px) * k / steps;
                        let yy =
                            (py as i64 + (y as i64 - py as i64) * k as i64 / steps as i64) as usize;
                        put(xx, yy, si);
                    }
                }
                _ => put(x, y, si),
            }
            prev = Some((x, y));
        }
    }
    let mut out = Vec::with_capacity(height + 3);
    for (row, line) in cells.iter().enumerate() {
        let label = if row == 0 {
            hi_s.clone()
        } else if row == height - 1 {
            lo_s.clone()
        } else {
            String::new()
        };
        let mut s = format!(
            "{} {}",
            pal.dim(&format!("{label:>axis_w$}")),
            pal.dim(if pal.unicode { "┤" } else { "|" })
        );
        for (bits, who) in line {
            let ch = match who {
                None => ' ',
                Some(si) if pal.unicode => char::from_u32(0x2800 + *bits as u32).unwrap_or(' '),
                Some(si) => ascii[si % ascii.len()],
            };
            match who {
                Some(si) => s.push_str(&pal.paint(series[*si].color, &ch.to_string())),
                None => s.push(ch),
            }
        }
        out.push(s.trim_end().to_string());
    }
    let corner = if pal.unicode { "└" } else { "+" };
    let rule = if pal.unicode { "─" } else { "-" };
    out.push(pal.dim(&format!(
        "{} {corner}{}",
        " ".repeat(axis_w),
        rule.repeat(plot_w)
    )));
    if !x_labels.is_empty() {
        // one slot per plot column, starting under the first one
        let mut ticks = vec![' '; plot_w];
        let len = |t: &str| t.chars().count();
        let mut place = |at: usize, text: &str| {
            let start = at.min(plot_w.saturating_sub(len(text)));
            for (k, c) in text.chars().enumerate() {
                if let Some(slot) = ticks.get_mut(start + k) {
                    *slot = c;
                }
            }
        };
        let last = x_labels.len() - 1;
        place(0, &x_labels[0]);
        if last >= 2 {
            let mid = &x_labels[last / 2];
            let col = x_of(last / 2) / if pal.unicode { 2 } else { 1 };
            let at = col.saturating_sub(len(mid) / 2);
            // only when it clears the first and last labels
            if at > len(&x_labels[0]) && at + len(mid) < plot_w.saturating_sub(len(&x_labels[last]))
            {
                place(at, mid);
            }
        }
        if last > 0 {
            let l = &x_labels[last];
            place(plot_w.saturating_sub(len(l)), l);
        }
        let ticks: String = ticks.into_iter().collect();
        out.push(pal.dim(&format!("{}  {}", " ".repeat(axis_w), ticks.trim_end())));
    }
    if series.len() > 1 || !series[0].name.is_empty() {
        let legend: Vec<String> = series
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let mark = if pal.unicode {
                    "──".to_string()
                } else {
                    ascii[i % ascii.len()].to_string()
                };
                format!("{} {}", pal.paint(s.color, &mark), s.name)
            })
            .collect();
        out.push(format!("{} {}", " ".repeat(axis_w), legend.join("   ")));
    }
    out
}

// ------------------------------------------------------------------ matrix

/// A confusion matrix: rows are what was expected, columns what was
/// picked. Right picks are green, wrong ones red, darker for more of the
/// row; without color the right ones are in [brackets] and each cell is
/// followed by its share of the row.
pub fn matrix(m: &[[usize; 3]; 3], labels: &[&str; 3], pal: &Palette) -> Vec<String> {
    const ROWS: &str = "expected ↓";
    let label_w = labels
        .iter()
        .map(|l| chars(l))
        .max()
        .unwrap_or(0)
        .max(chars(ROWS));
    let cell_w = labels.iter().map(|l| chars(l)).max().unwrap_or(0) + 2;
    let head: Vec<String> = labels.iter().map(|l| format!("{l:^cell_w$}")).collect();
    let mut out = vec![
        pal.dim(&format!("{} {}", " ".repeat(label_w), "picked →")),
        format!(
            "{} {}",
            pal.dim(&pad(ROWS, label_w)),
            pal.bold(head.join(" ").trim_end())
        ),
    ];
    for (r, row) in m.iter().enumerate() {
        let total: usize = row.iter().sum();
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(c, &n)| {
                let share = if total == 0 {
                    0.0
                } else {
                    n as f64 / total as f64
                };
                let right = r == c;
                if pal.color {
                    let text = format!("{n:^cell_w$}");
                    if n == 0 {
                        return pal.dim(&text);
                    }
                    // 256-color backgrounds, light to dark
                    let greens = [22, 28, 34, 40];
                    let reds = [52, 88, 124, 160];
                    let k = ((share * 3.0).round() as usize).min(3);
                    let bg = if right { greens[k] } else { reds[k] };
                    format!("\x1b[48;5;{bg}m\x1b[38;5;15m{text}\x1b[0m")
                } else {
                    let mut text = if right {
                        format!("[{n}]")
                    } else {
                        n.to_string()
                    };
                    let k = ((share * 4.0).round() as usize).min(4);
                    if pal.unicode && k > 0 {
                        text.push(['░', '▒', '▓', '█'][k - 1]);
                    }
                    format!("{text:^cell_w$}")
                }
            })
            .collect();
        out.push(
            format!("{:>label_w$} {}", labels[r], cells.join(" "))
                .trim_end()
                .to_string(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLOR: Palette = Palette {
        color: true,
        unicode: true,
    };

    fn strip(s: &str) -> String {
        console::strip_ansi_codes(s).into_owned()
    }

    fn b(label: &str, value: f64, text: &str) -> Bar {
        Bar {
            label: label.into(),
            value,
            text: text.into(),
            color: Color::Blue,
        }
    }

    #[test]
    fn bars_scale_to_the_largest() {
        let rows = [
            b("gpt", 1.0, "$1"),
            b("claude-x", 0.5, "$0.5"),
            b("zero", 0.0, "$0"),
        ];
        let lines = bars(&rows, None, 30, &Palette::PLAIN);
        // label 8 + space + room 16 + space + text 4 = 30
        assert_eq!(lines[0], format!("gpt      {} $1", "#".repeat(16)));
        assert_eq!(
            lines[1],
            format!("claude-x {}{} $0.5", "#".repeat(8), " ".repeat(8))
        );
        assert_eq!(lines[2], format!("zero     {} $0", " ".repeat(16)));
        let u = bars(&rows, None, 30, &Palette::UNICODE);
        assert_eq!(
            u[1],
            format!("claude-x {}{} $0.5", "█".repeat(8), " ".repeat(8))
        );
        // color only adds escapes
        let c = bars(&rows, None, 30, &COLOR);
        assert_eq!(strip(&c[1]), u[1]);
        assert!(c[1].contains("\x1b[38;5;33m"));
    }

    #[test]
    fn bars_take_eighths_a_fixed_max_and_bad_numbers() {
        assert_eq!(bar(2.5, &Palette::UNICODE), "██▌");
        assert_eq!(bar(0.125, &Palette::UNICODE), "▏");
        assert_eq!(bar(f64::NAN, &Palette::UNICODE), "");
        assert_eq!(bar(-3.0, &Palette::PLAIN), "");
        let lines = bars(&[b("a", 0.5, "50%")], Some(1.0), 20, &Palette::PLAIN);
        assert_eq!(
            lines[0],
            format!("a {}{} 50%", "#".repeat(7), " ".repeat(7))
        );
        let over = bars(&[b("a", 9.0, "")], Some(1.0), 20, &Palette::PLAIN);
        assert_eq!(over[0].matches('#').count(), 17);
        assert!(bars(&[], None, 20, &Palette::PLAIN).is_empty());
        // all zero: no bars, no panic
        assert_eq!(
            bars(&[b("a", 0.0, "0")], None, 10, &Palette::PLAIN)[0],
            "a        0"
        );
    }

    #[test]
    fn apportion_fills_the_width_exactly() {
        assert_eq!(apportion(&[1.0, 1.0, 1.0], 10), vec![4, 3, 3]);
        assert_eq!(apportion(&[2.0, 1.0], 9), vec![6, 3]);
        assert_eq!(apportion(&[0.0, 0.0], 9), vec![0, 0]);
        assert_eq!(apportion(&[1.0, f64::NAN], 5), vec![5, 0]);
    }

    #[test]
    fn stacked_bar_and_legend() {
        let parts = [("simple".to_string(), 3.0), ("complex".to_string(), 1.0)];
        let l = stacked(&parts, 8, &Palette::PLAIN);
        assert_eq!(
            l,
            vec![
                "######==".to_string(),
                "# simple 75%  = complex 25%".to_string()
            ]
        );
        let u = stacked(&parts, 4, &Palette::UNICODE);
        assert_eq!(u[0], "███▓");
        assert!(stacked(&[("a".into(), 0.0)], 8, &Palette::PLAIN).is_empty());
    }

    #[test]
    fn sparklines() {
        assert_eq!(sparkline(&[0.0, 1.0, 2.0, 4.0], &Palette::UNICODE), "▁▃▅█");
        assert_eq!(sparkline(&[0.0, 0.0], &Palette::UNICODE), "▁▁");
        assert_eq!(sparkline(&[1.0, f64::NAN, 7.0], &Palette::PLAIN), ". #");
        assert_eq!(sparkline(&[], &Palette::PLAIN), "");
        // negative savings sit below zero
        assert_eq!(sparkline(&[-1.0, 0.0, 1.0], &Palette::UNICODE), "▁▅█");
    }

    fn money(v: f64) -> String {
        format!("${v:.2}")
    }

    #[test]
    fn line_chart_plain() {
        let s = [Series {
            name: String::new(),
            values: vec![0.0, 1.0, 2.0],
            color: Color::Blue,
        }];
        let x: Vec<String> = ["d1", "d2", "d3"].iter().map(|s| s.to_string()).collect();
        let l = line_chart(&s, &x, 16, 3, &money, &Palette::PLAIN);
        let want = [
            "$2.00 |        *",
            "      |    *",
            "$0.00 |*",
            "      +---------",
            "       d1 d2  d3",
        ];
        assert_eq!(l, want, "{l:#?}");
    }

    #[test]
    fn line_chart_braille_joins_points_and_has_a_legend() {
        let s = [
            Series {
                name: "spent".into(),
                values: vec![0.0, 4.0],
                color: Color::Blue,
            },
            Series {
                name: "all on Complex".into(),
                values: vec![1.0, 1.0],
                color: Color::Orange,
            },
        ];
        let l = line_chart(
            &s,
            &["a".into(), "b".into()],
            20,
            4,
            &money,
            &Palette::UNICODE,
        );
        assert_eq!(l.len(), 4 + 3);
        assert!(l[0].starts_with("$4.00 ┤"), "{l:?}");
        assert!(l[3].starts_with("$0.00 ┤"), "{l:?}");
        // a joined line touches every row
        for row in &l[..4] {
            assert!(
                row.chars().any(|c| ('\u{2801}'..='\u{28FF}').contains(&c)),
                "{l:?}"
            );
        }
        assert!(
            l[6].contains("── spent") && l[6].contains("── all on Complex"),
            "{l:?}"
        );
        let c = line_chart(&s, &["a".into(), "b".into()], 20, 4, &money, &COLOR);
        assert_eq!(c.iter().map(|x| strip(x)).collect::<Vec<_>>(), l);
    }

    #[test]
    fn line_chart_edge_cases() {
        let one = [Series {
            name: String::new(),
            values: vec![3.0],
            color: Color::Blue,
        }];
        let l = line_chart(&one, &["only".into()], 10, 2, &money, &Palette::PLAIN);
        assert!(l[0].ends_with("|*"), "{l:?}");
        let flat = [Series {
            name: String::new(),
            values: vec![0.0, 0.0, f64::NAN, 0.0],
            color: Color::Blue,
        }];
        let l = line_chart(&flat, &[], 4, 2, &money, &Palette::UNICODE);
        assert_eq!(l.len(), 3);
        assert!(line_chart(&[], &[], 40, 5, &money, &Palette::PLAIN).is_empty());
    }

    #[test]
    fn matrix_marks_right_and_wrong() {
        let m = [[2, 0, 0], [0, 3, 1], [0, 1, 3]];
        let labels = ["chat", "simple", "complex"];
        let p = matrix(&m, &labels, &Palette::PLAIN);
        assert_eq!(p.len(), 5);
        assert!(
            p[2].contains("[2]") && p[3].contains("[3]") && p[4].contains("[3]"),
            "{p:?}"
        );
        assert!(p[3].trim_start().starts_with("simple"), "{p:?}");
        let u = matrix(&m, &labels, &Palette::UNICODE);
        assert!(u[2].contains("[2]█"), "{u:?}");
        let c = matrix(&m, &labels, &COLOR);
        assert!(
            c[2].contains("48;5;40") && c[3].contains("48;5;88"),
            "{c:?}"
        );
        // an empty row doesn't divide by zero
        let z = matrix(&[[0; 3]; 3], &labels, &Palette::UNICODE);
        assert!(z[2].contains("[0]"), "{z:?}");
    }

    #[test]
    fn table_aligns_columns_and_ignores_color() {
        let pal = Palette::PLAIN;
        let colored = Palette {
            color: true,
            unicode: true,
        };
        let rows = vec![
            vec!["opus".into(), colored.paint(Color::Blue, "$11.30")],
            vec!["haiku-4-5".into(), "$0.68".into()],
        ];
        let t = table(
            &["model", "cost"],
            &[Align::Left, Align::Right],
            &rows,
            &pal,
        );
        assert_eq!(t[0], "model        cost");
        assert!(t[1].starts_with("opus       "));
        assert!(t[1].ends_with("$11.30\x1b[0m"));
        assert_eq!(chars(&t[1]), chars(&t[2]));
        assert_eq!(t[2], "haiku-4-5   $0.68");
    }

    #[test]
    fn stacked_bars_split_each_row_and_scale_to_the_largest() {
        let rows = vec![
            ("Mon".to_string(), vec![6.0, 2.0], "$8".to_string()),
            ("Tue".to_string(), vec![0.0, 2.0], "$2".to_string()),
            ("Wed".to_string(), vec![0.0, 0.0], "$0".to_string()),
        ];
        let legend = vec!["opus".to_string(), "haiku".to_string()];
        let out = stacked_bars(&legend, &rows, 16, &Palette::PLAIN);
        assert_eq!(out[0], "# opus  = haiku");
        // 16 - 3 label - 2 text - 2 spaces = 9 cells for $8
        assert_eq!(out[1], "Mon #######== $8");
        assert_eq!(out[2], "Tue ==        $2");
        assert_eq!(out[3], "Wed           $0");
    }
}
