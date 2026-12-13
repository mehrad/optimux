//! `omx report --browse` (and `/report browse` in the chat): every request
//! of a period, the costliest first, in a full-screen view. Pick one to see
//! what was asked, where its money went and each model call it made.

use std::io::IsTerminal;
use std::time::Duration;

use anyhow::{Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use omx_core::config::Config;
use omx_core::pricing::{self, CostParts};
use omx_core::report::{self, Browse, TaskSpend};
use omx_core::usage::Entry;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Cell, Paragraph, Row, Sparkline, Table, TableState, Wrap,
};

use crate::app::App;
use crate::report_cmd::{duration, project_name, when};
use crate::usage_cmd::{money, tokens};

const ORANGE: Color = Color::Rgb(0xe0, 0x8a, 0x4f);
const TEAL: Color = Color::Rgb(0x4f, 0xb8, 0xb0);
const BLUE: Color = Color::Rgb(0x6f, 0x9f, 0xe0);
const GOLD: Color = Color::Rgb(0xd8, 0xb4, 0x4a);
const PURPLE: Color = Color::Rgb(0xa8, 0x8a, 0xe0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sort {
    Cost,
    Newest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Requests,
    Calls,
}

pub struct Browser {
    data: Browse,
    config: Config,
    scope: String,
    /// Index into `data.models`; None shows every model.
    model: Option<usize>,
    sort: Sort,
    focus: Focus,
    /// Indexes into `data.requests` that pass the filter, in display order.
    rows: Vec<usize>,
    list: TableState,
    calls: TableState,
}

pub fn run(app: &App, project: bool, days: u32) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!("--browse needs a terminal; use omx report --top N when piping");
    }
    let (config, _) = app.effective_config()?;
    let key = project.then_some(app.project.key.as_str());
    let data = report::browse(&app.store, &config, key, days, omx_core::store::now())?;
    let scope = match key {
        Some(_) => app.project.name.clone(),
        None => "all projects".into(),
    };
    let mut b = Browser::new(data, config, scope);
    let mut term = ratatui::init();
    let result = (|| -> Result<()> {
        loop {
            term.draw(|f| b.draw(f))?;
            if !event::poll(Duration::from_millis(500))? {
                continue;
            }
            if let Event::Key(k) = event::read()?
                && k.kind != KeyEventKind::Release
                && !b.key(k)
            {
                return Ok(());
            }
        }
    })();
    ratatui::restore();
    result
}

impl Browser {
    fn new(data: Browse, config: Config, scope: String) -> Self {
        // open on the model that cost the most: that is the question
        let model = (!data.models.is_empty()).then_some(0);
        let mut b = Browser {
            data,
            config,
            scope,
            model,
            sort: Sort::Cost,
            focus: Focus::Requests,
            rows: Vec::new(),
            list: TableState::default(),
            calls: TableState::default(),
        };
        b.refilter();
        b
    }

    fn model_name(&self) -> Option<&str> {
        self.model.map(|i| self.data.models[i].model.as_str())
    }

    fn calls_of(&self, t: &TaskSpend) -> &[Entry] {
        self.data.calls.get(&t.id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// What a request cost on the chosen model (all of it with no filter).
    fn cost_of(&self, t: &TaskSpend) -> f64 {
        match self.model_name() {
            None => t.cost,
            Some(m) => self
                .calls_of(t)
                .iter()
                .filter(|e| e.model == m)
                .filter_map(|e| e.cost)
                .sum(),
        }
    }

    fn refilter(&mut self) {
        let keep = |t: &TaskSpend| match self.model_name() {
            None => true,
            Some(m) => self.calls_of(t).iter().any(|e| e.model == m),
        };
        let mut rows: Vec<usize> = (0..self.data.requests.len())
            .filter(|&i| keep(&self.data.requests[i]))
            .collect();
        match self.sort {
            Sort::Cost => rows.sort_by(|&a, &b| {
                let (a, b) = (&self.data.requests[a], &self.data.requests[b]);
                self.cost_of(b).total_cmp(&self.cost_of(a))
            }),
            Sort::Newest => rows.sort_by(|&a, &b| {
                let (a, b) = (&self.data.requests[a], &self.data.requests[b]);
                b.ts.total_cmp(&a.ts)
            }),
        }
        self.rows = rows;
        self.list.select((!self.rows.is_empty()).then_some(0));
        self.calls.select(None);
        *self.calls.offset_mut() = 0;
    }

    fn selected(&self) -> Option<&TaskSpend> {
        let i = *self.rows.get(self.list.selected()?)?;
        self.data.requests.get(i)
    }

    /// Handles a key; false means quit.
    fn key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => return false,
            KeyCode::Char('c') if ctrl => return false,
            KeyCode::Char('m') => {
                let n = self.data.models.len();
                self.model = match self.model {
                    None if n > 0 => Some(0),
                    Some(i) if i + 1 < n => Some(i + 1),
                    _ => None,
                };
                self.refilter();
            }
            KeyCode::Char('a') => {
                self.model = None;
                self.refilter();
            }
            KeyCode::Char('s') => {
                self.sort = match self.sort {
                    Sort::Cost => Sort::Newest,
                    Sort::Newest => Sort::Cost,
                };
                self.refilter();
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Left | KeyCode::Enter => {
                self.focus = match self.focus {
                    Focus::Requests if k.code != KeyCode::Left => {
                        if self.calls.selected().is_none() {
                            self.calls.select(Some(0));
                        }
                        Focus::Calls
                    }
                    _ => Focus::Requests,
                };
            }
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(10),
            KeyCode::PageUp => self.step(-10),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX / 2),
            _ => {}
        }
        true
    }

    fn step(&mut self, by: isize) {
        let (state, len) = match self.focus {
            Focus::Requests => (&mut self.list, self.rows.len()),
            Focus::Calls => {
                let len = self.selected().map(|t| self.calls_of(t).len()).unwrap_or(0);
                (&mut self.calls, len)
            }
        };
        if len == 0 {
            return;
        }
        let at = state.selected().unwrap_or(0) as isize;
        let to = at.saturating_add(by).clamp(0, len as isize - 1) as usize;
        state.select(Some(to));
        if self.focus == Focus::Requests && to as isize != at {
            self.calls.select(None);
            *self.calls.offset_mut() = 0;
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .areas(f.area());
        self.draw_head(f, head);
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(46), Constraint::Percentage(54)])
                .areas(body);
        self.draw_list(f, left);
        self.draw_detail(f, right);
        let keys = Line::from(vec![
            key("↑↓"),
            " move  ".dim(),
            key("tab"),
            " requests ⇄ calls  ".dim(),
            key("m"),
            " model  ".dim(),
            key("a"),
            " all models  ".dim(),
            key("s"),
            " sort  ".dim(),
            key("q"),
            " quit".dim(),
        ]);
        f.render_widget(Paragraph::new(keys), foot);
    }

    fn draw_head(&self, f: &mut Frame, area: Rect) {
        let total: f64 = self
            .rows
            .iter()
            .map(|&i| self.cost_of(&self.data.requests[i]))
            .sum();
        let model = match self.model_name() {
            Some(m) => Span::styled(m.to_string(), Style::new().fg(ORANGE).bold()),
            None => Span::styled("every model", Style::new().bold()),
        };
        let sort = match self.sort {
            Sort::Cost => "costliest first",
            Sort::Newest => "newest first",
        };
        let title = Line::from(vec![
            Span::styled("omx requests", Style::new().bold()),
            format!(" · the last {} days · {} · ", self.data.days, self.scope).dim(),
            model,
            format!(" · {sort}").dim(),
        ]);
        let mut facts = vec![Span::raw(format!(
            "  {} request{} · {}",
            self.rows.len(),
            if self.rows.len() == 1 { "" } else { "s" },
            money(total)
        ))];
        if self.rows.len() >= 5 && total > 0.0 {
            let mut costs: Vec<f64> = self
                .rows
                .iter()
                .map(|&i| self.cost_of(&self.data.requests[i]))
                .collect();
            costs.sort_by(|a, b| b.total_cmp(a));
            let top5: f64 = costs.iter().take(5).sum();
            facts.push(format!(" · the top 5 are {:.0}% of it", top5 / total * 100.0).dim());
        }
        if let Some(m) = self.model.map(|i| &self.data.models[i]) {
            facts.push(
                format!(
                    " · {} in all on {}, over {} call{}",
                    money(m.cost),
                    short(&m.model),
                    m.calls,
                    if m.calls == 1 { "" } else { "s" }
                )
                .dim(),
            );
        }
        f.render_widget(Paragraph::new(vec![title, Line::from(facts)]), area);
    }

    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        let max = self
            .rows
            .first()
            .map(|&i| self.cost_of(&self.data.requests[i]))
            .unwrap_or(0.0)
            .max(
                self.rows
                    .iter()
                    .map(|&i| self.cost_of(&self.data.requests[i]))
                    .fold(0.0, f64::max),
            );
        let rows: Vec<Row> = self
            .rows
            .iter()
            .enumerate()
            .map(|(n, &i)| {
                let t = &self.data.requests[i];
                let cost = self.cost_of(t);
                let what = match &t.request {
                    Some(r) => Span::raw(r.clone()),
                    None => format!("({})", looked_like(t)).dim(),
                };
                Row::new(vec![
                    Cell::from(format!("{:>3}", n + 1)).dim(),
                    Cell::from(format!("{:>7}", money(cost))).fg(ORANGE),
                    Cell::from(bar(cost, max, 5)).fg(ORANGE),
                    Cell::from(when(t.ts)),
                    Cell::from(project_name(&t.project)).fg(TEAL),
                    Cell::from(what),
                ])
            })
            .collect();
        let border = if self.focus == Focus::Requests {
            Style::new().fg(ORANGE)
        } else {
            Style::new().dark_gray()
        };
        let table = Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Length(7),
                Constraint::Length(5),
                Constraint::Length(12),
                Constraint::Length(10),
                Constraint::Min(10),
            ],
        )
        .header(
            Row::new(vec![
                "#",
                "  cost",
                "",
                "started",
                "project",
                "what was asked",
            ])
            .style(Style::new().dim()),
        )
        .column_spacing(1)
        .row_highlight_style(Style::new().bg(Color::Rgb(0x33, 0x33, 0x40)).bold())
        .highlight_symbol("▶")
        .block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(border)
                .title(" Requests "),
        );
        if self.rows.is_empty() {
            let msg = Paragraph::new("No requests in this period.".dim()).block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .title(" Requests "),
            );
            f.render_widget(msg, area);
        } else {
            f.render_stateful_widget(table, area, &mut self.list);
        }
    }

    fn draw_detail(&mut self, f: &mut Frame, area: Rect) {
        let border = if self.focus == Focus::Calls {
            Style::new().fg(ORANGE)
        } else {
            Style::new().dark_gray()
        };
        let Some(t) = self.selected().cloned() else {
            f.render_widget(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .title(" Request "),
                area,
            );
            return;
        };
        let n = self.list.selected().unwrap_or(0) + 1;
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border)
            .title(format!(" Request {n} of {} ", self.rows.len()))
            .title_bottom(Line::from(format!(" {} ", t.id)).dim().right_aligned());
        let inner = block.inner(area);
        f.render_widget(block, area);

        let calls: Vec<Entry> = self.calls_of(&t).to_vec();
        let about = self.about(&t, &calls, inner.width);
        let about_h = (about.lines.len() as u16).min(inner.height / 2).max(4);
        let [top, spark_h, spark, table] = Layout::vertical([
            Constraint::Length(about_h),
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Min(3),
        ])
        .areas(inner);
        f.render_widget(Paragraph::new(about).wrap(Wrap { trim: false }), top);

        // the cost of each call in order: a rising line is a growing context
        let cents: Vec<u64> = calls
            .iter()
            .map(|e| (e.cost.unwrap_or(0.0) * 10_000.0).round() as u64)
            .collect();
        let dearest = calls.iter().filter_map(|e| e.cost).fold(0.0, f64::max);
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Cost of each call, in order", Style::new().bold()),
                format!("  (dearest {})", money(dearest)).dim(),
            ])),
            spark_h,
        );
        f.render_widget(
            Sparkline::default()
                .data(&cents)
                .style(Style::new().fg(ORANGE)),
            spark,
        );

        let model = self.model_name().map(str::to_string);
        let start = calls.first().map(|e| e.ts).unwrap_or(t.ts);
        let rows: Vec<Row> = calls
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let dim = model.as_deref().is_some_and(|m| m != e.model);
                let row = Row::new(vec![
                    Cell::from(format!("{:>3}", i + 1)),
                    Cell::from(format!(
                        "+{}",
                        duration(((e.ts - start).max(0.0) * 1000.0) as u64)
                    )),
                    Cell::from(format!(
                        "{:>7}",
                        e.cost.map(money).unwrap_or_else(|| "-".into())
                    ))
                    .fg(ORANGE),
                    Cell::from(format!("{:>6}", tokens(e.usage.prompt_tokens))),
                    Cell::from(format!(
                        "{:>5}",
                        pct(e.usage.cached_tokens, e.usage.prompt_tokens)
                    )),
                    Cell::from(format!("{:>6}", tokens(e.usage.completion_tokens))),
                    Cell::from(format!("{:>6}", tokens(e.usage.reasoning_tokens))),
                    Cell::from(e.duration_ms.map(duration).unwrap_or_default()),
                    Cell::from(if e.role == "complex" || e.role == "simple" {
                        short(&e.model)
                    } else {
                        format!("{} · {}", short(&e.model), e.role)
                    }),
                ]);
                if dim { row.dim() } else { row }
            })
            .collect();
        let calls_table = Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Length(8),
                Constraint::Length(7),
                Constraint::Length(6),
                Constraint::Length(5),
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Length(7),
                Constraint::Min(8),
            ],
        )
        .header(
            Row::new(vec![
                "#", "at", "   cost", "    in", "cache", "   out", " think", "took", "model",
            ])
            .style(Style::new().bold()),
        )
        .column_spacing(1)
        .row_highlight_style(Style::new().bg(Color::Rgb(0x33, 0x33, 0x40)))
        .block(Block::new().title(Line::from(vec![
            Span::styled("Calls", Style::new().bold()),
            format!(" ({})", calls.len()).dim(),
        ])));
        f.render_stateful_widget(calls_table, table, &mut self.calls);
    }

    /// The top of the detail pane: what was asked, how it ran, and where
    /// its money went.
    fn about(&self, t: &TaskSpend, calls: &[Entry], width: u16) -> Text<'static> {
        let label = |s: &str| Span::styled(format!("{s:<9}"), Style::new().dim());
        let mut lines = Vec::new();
        match &t.request {
            Some(r) => lines.push(Line::from(vec![
                label("Asked"),
                Span::styled(format!("“{r}”"), Style::new().add_modifier(Modifier::BOLD)),
            ])),
            None => lines.push(Line::from(vec![
                label("Asked"),
                "not saved: omx before 0.23 didn't keep request text".dim(),
            ])),
        }
        let mut ran = match (t.kind.as_str(), t.tier.as_str()) {
            (_, "") => "chat".to_string(),
            ("agent", tier) => format!("{tier} agent"),
            (_, tier) => tier.to_string(),
        };
        if !t.model.is_empty() {
            ran.push_str(&format!(" · finished on {}", short(&t.model)));
        }
        if t.use_case != "unknown" && !t.use_case.is_empty() {
            ran.push_str(&format!(" · looked like {}", t.use_case));
        }
        lines.push(Line::from(vec![label("Ran as"), Span::raw(ran)]));
        let mut work = format!("{} · {}", when(t.ts), project_name(&t.project));
        if let Some(ms) = t.duration_ms {
            work.push_str(&format!(" · took {}", duration(ms)));
        }
        let outcome = if t.outcome == "ok" || t.outcome.is_empty() {
            Span::styled(" · finished", Style::new().fg(Color::Green))
        } else {
            Span::styled(
                format!(" · {}", t.outcome.replace('_', " ")),
                Style::new().fg(Color::Red),
            )
        };
        lines.push(Line::from(vec![label("When"), Span::raw(work), outcome]));

        // same chat, other requests: a team run splits one ask into several
        let session = calls.first().map(|e| e.session.clone()).unwrap_or_default();
        if !session.is_empty() {
            let mut n = 0;
            let mut cost = 0.0;
            for r in &self.data.requests {
                if self
                    .data
                    .calls
                    .get(&r.id)
                    .and_then(|c| c.first())
                    .is_some_and(|e| e.session == session)
                {
                    n += 1;
                    cost += r.cost;
                }
            }
            if n > 1 {
                lines.push(Line::from(vec![
                    label("Chat"),
                    Span::raw(format!(
                        "one of {n} requests in this chat, {} together",
                        money(cost)
                    )),
                ]));
            }
        }

        let mut used = format!("{} in", tokens(t.prompt_tokens));
        if t.prompt_tokens > 0 {
            used.push_str(&format!(
                " ({} read from the cache)",
                pct(t.cached_tokens, t.prompt_tokens)
            ));
        }
        used.push_str(&format!(" · {} out", tokens(t.completion_tokens)));
        let biggest = calls
            .iter()
            .map(|e| e.usage.prompt_tokens)
            .max()
            .unwrap_or(0);
        if calls.len() > 1 {
            used.push_str(&format!(" · the context grew to {}", tokens(biggest)));
        }
        lines.push(Line::from(vec![label("Tokens"), Span::raw(used)]));

        // the cost by kind of token, scaled to what was charged
        let mut parts = CostParts::default();
        let mut charged = 0.0;
        for e in calls {
            if let (Some(c), (_, Some(p))) = (e.cost, pricing::prices_for(&self.config, &e.model)) {
                let raw = pricing::cost_parts(&p, &e.usage);
                let k = if raw.total() > 0.0 {
                    c / raw.total()
                } else {
                    0.0
                };
                parts.input += raw.input * k;
                parts.cache_read += raw.cache_read * k;
                parts.cache_write += raw.cache_write * k;
                parts.output += raw.output * k;
                charged += c;
            }
        }
        let mut cost = vec![
            label("Cost"),
            Span::styled(money(t.cost), Style::new().fg(ORANGE).bold()),
            format!(
                " over {} call{}",
                t.calls,
                if t.calls == 1 { "" } else { "s" }
            )
            .dim(),
        ];
        if let Some(m) = self.model_name() {
            let on = self.cost_of(t);
            if (on - t.cost).abs() >= 0.005 {
                cost.push(format!(" · {} of it on {}", money(on), short(m)).dim());
            }
        }
        lines.push(Line::from(cost));
        if charged > 0.0 {
            let w = width.saturating_sub(10).clamp(10, 60) as f64;
            let split = [
                ("output", parts.output, ORANGE),
                ("fresh input", parts.input, BLUE),
                ("cache reads", parts.cache_read, TEAL),
                ("cache writes", parts.cache_write, PURPLE),
            ];
            let mut stack = vec![label("")];
            let mut legend = vec![label("")];
            for (name, v, c) in split {
                let cells = (v / charged * w).round() as usize;
                stack.push(Span::styled("█".repeat(cells), Style::new().fg(c)));
                if v / charged >= 0.005 {
                    legend.push(Span::styled("■ ", Style::new().fg(c)));
                    legend
                        .push(format!("{name} {} ({:.0}%)  ", money(v), v / charged * 100.0).dim());
                }
            }
            lines.push(Line::from(stack));
            lines.push(Line::from(legend));
        }
        if t.outcome != "ok" && t.outcome != "running" && !t.outcome.is_empty() {
            lines.push(Line::from(vec![
                label(""),
                Span::styled(
                    "It didn't finish well, so this money bought no answer.",
                    Style::new().fg(GOLD),
                ),
            ]));
        }
        lines.push(Line::raw(""));
        Text::from(lines)
    }
}

fn key(k: &str) -> Span<'static> {
    Span::styled(k.to_string(), Style::new().fg(ORANGE).bold())
}

/// "claude-opus-5-5" from "anthropic/claude-opus-5-5".
fn short(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).to_string()
}

fn pct(part: u64, of: u64) -> String {
    if of == 0 {
        "-".into()
    } else {
        format!("{:.0}%", part as f64 / of as f64 * 100.0)
    }
}

fn looked_like(t: &TaskSpend) -> String {
    let kind = if t.kind == "agent" {
        "agent run"
    } else {
        "chat"
    };
    if t.use_case.is_empty() || t.use_case == "unknown" {
        format!("{kind}, text not saved")
    } else {
        format!("{kind}, looked like {}", t.use_case)
    }
}

/// A bar `width` cells wide at most, in eighths.
fn bar(v: f64, max: f64, width: usize) -> String {
    if max <= 0.0 || v <= 0.0 {
        return String::new();
    }
    let eighths = ((v / max) * (width * 8) as f64).round().max(1.0) as usize;
    let mut s = "█".repeat(eighths / 8);
    const PART: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    s.push_str(PART[eighths % 8]);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use omx_core::llm::Usage;
    use omx_core::report::ModelSpend;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn call(task: &str, ts: f64, model: &str, cost: f64, prompt: u64) -> Entry {
        Entry {
            ts,
            session: "s1".into(),
            project: "/p/game".into(),
            task_id: Some(task.into()),
            role: "complex".into(),
            model: model.into(),
            usage: Usage {
                prompt_tokens: prompt,
                completion_tokens: 100,
                ..Default::default()
            },
            cost: Some(cost),
            duration_ms: Some(2000),
            estimated: false,
            ref_model: None,
            ref_cost: None,
        }
    }

    fn task(id: &str, ts: f64, cost: f64, request: Option<&str>) -> TaskSpend {
        TaskSpend {
            id: id.into(),
            ts,
            project: "/p/game".into(),
            kind: "agent".into(),
            tier: "complex".into(),
            model: "anthropic/opus".into(),
            use_case: "debugging".into(),
            outcome: "ok".into(),
            request: request.map(str::to_string),
            calls: 2,
            cost,
            ..Default::default()
        }
    }

    fn browser() -> Browser {
        let mut data = Browse {
            days: 30,
            ..Default::default()
        };
        data.requests = vec![
            task("big", 100.0, 3.0, Some("make the boss fight harder")),
            task("cheap", 300.0, 0.02, None),
        ];
        data.calls.insert(
            "big".into(),
            vec![
                call("big", 100.0, "anthropic/opus", 1.0, 10_000),
                call("big", 160.0, "anthropic/opus", 2.0, 90_000),
            ],
        );
        data.calls.insert(
            "cheap".into(),
            vec![call("cheap", 300.0, "anthropic/haiku", 0.02, 500)],
        );
        data.models = vec![
            ModelSpend {
                model: "anthropic/opus".into(),
                calls: 2,
                cost: 3.0,
                ..Default::default()
            },
            ModelSpend {
                model: "anthropic/haiku".into(),
                calls: 1,
                cost: 0.02,
                ..Default::default()
            },
        ];
        Browser::new(data, Config::default(), "all projects".into())
    }

    fn screen(b: &mut Browser) -> String {
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| b.draw(f)).unwrap();
        let buf = t.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn press(b: &mut Browser, c: char) {
        b.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    #[test]
    fn opens_on_the_costliest_model_and_its_requests() {
        let mut b = browser();
        assert_eq!(b.model_name(), Some("anthropic/opus"));
        assert_eq!(b.rows, [0]);
        let s = screen(&mut b);
        assert!(s.contains("make the boss fight harder"), "{s}");
        assert!(s.contains("Request 1 of 1"), "{s}");
        // each call of the request, with its own cost
        assert!(s.contains("$1.00") && s.contains("$2.00"), "{s}");
        assert!(s.contains("the context grew to 90k"), "{s}");
    }

    #[test]
    fn m_cycles_models_and_a_shows_them_all() {
        let mut b = browser();
        press(&mut b, 'm');
        assert_eq!(b.model_name(), Some("anthropic/haiku"));
        assert_eq!(b.rows, [1]);
        let s = screen(&mut b);
        assert!(s.contains("not saved: omx before 0.23"), "{s}");
        assert!(s.contains("(agent run"), "{s}");
        press(&mut b, 'm');
        assert_eq!(b.model_name(), None);
        assert_eq!(b.rows, [0, 1]);
        press(&mut b, 'm');
        assert_eq!(b.model_name(), Some("anthropic/opus"));
        press(&mut b, 'a');
        assert_eq!(b.rows.len(), 2);
    }

    #[test]
    fn s_sorts_by_newest_and_moving_stays_in_range() {
        let mut b = browser();
        press(&mut b, 'a');
        press(&mut b, 's');
        assert_eq!(b.rows, [1, 0]);
        press(&mut b, 'j');
        press(&mut b, 'j');
        assert_eq!(b.list.selected(), Some(1));
        press(&mut b, 'k');
        assert_eq!(b.list.selected(), Some(0));
        // tab moves into the calls of the chosen request
        b.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(b.focus, Focus::Calls);
        assert_eq!(b.calls.selected(), Some(0));
        press(&mut b, 'q');
    }

    #[test]
    fn bars_scale_in_eighths() {
        assert_eq!(bar(1.0, 1.0, 2), "██");
        assert_eq!(bar(0.5, 1.0, 2), "█");
        assert_eq!(bar(0.0, 1.0, 2), "");
        assert_eq!(bar(0.001, 1.0, 2), "▏");
    }
}
