//! The chat's input at a terminal: the text between two rules, a status bar
//! under it, and a menu of / commands that opens on "/" and narrows as you
//! type (↑↓ to pick, Tab to complete, Enter to run, Esc to close).
//!
//! The editing itself ([`State`]) is plain data, tested without a terminal;
//! [`read`] draws it and feeds it keys in raw mode.
//!
//! While it waits for keys it keeps the chat alive through [`Live`]: the
//! background agents' panel above the input, their questions (the input
//! row becomes the answer row), and reports printed above the frame.

use std::io::Write;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::terminal::{self, ClearType};
use crossterm::{cursor, execute, queue};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::banner::{Colors, RUST};

/// A / command, for the menu and /help.
pub struct Command {
    pub name: &'static str,
    /// What goes after it ("[model]"), or "".
    pub args: &'static str,
    pub what: &'static str,
}

/// How a piece of the status bar is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tint {
    Plain,
    Dim,
    Bold,
    Teal,
    Rust,
    Yellow,
    Red,
    Green,
}

/// A question from a background agent: lines shown above the input, which
/// takes the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    /// Tells one question from the next (a hidden one stays hidden).
    pub key: u64,
    pub lines: Vec<(String, Tint)>,
    pub placeholder: String,
}

/// What goes on around the input while it waits for keys.
pub trait Live {
    /// Called a few times a second; true when anything changed.
    fn tick(&mut self) -> bool;
    /// Lines to print above the frame (once).
    fn take_output(&mut self) -> Vec<(String, Tint)>;
    /// Rows above the input; `frame` counts ticks, for spinners.
    fn panel(&self, frame: u64) -> Vec<(String, Tint)>;
    fn prompt(&self) -> Option<Prompt>;
    /// Whether `text` answers [`Live::prompt`] (else it is a message).
    fn is_answer(&self, text: &str) -> bool;
    /// The user's answer to [`Live::prompt`].
    fn answer(&mut self, text: &str);
    fn status(&mut self) -> Status;
    /// A next message to offer in the empty input (Tab takes it).
    fn suggestion(&self) -> Option<String> {
        None
    }
    /// The background agents' numbers, in order (↓ picks one).
    fn agents(&self) -> Vec<u32> {
        Vec::new()
    }
    /// The agent picked in the strip (None: back in the input).
    fn select(&mut self, _id: Option<u32>) {}
    /// One line about agent `id`, shown while it is picked.
    fn agent_summary(&self, _id: u32) -> Option<String> {
        None
    }
}

/// What is drawn around the input in one frame.
#[derive(Default)]
pub struct View {
    pub status: Status,
    pub panel: Vec<(String, Tint)>,
    /// The question the input answers now.
    pub prompt: Option<Prompt>,
}

/// The status bar: pieces drawn in order, separated by dots. When the
/// terminal is too narrow, hints ([`HINT`] and up) go first, then a piece
/// with shorter forms (joined by [`SHORTER`]) takes the next one, then
/// pieces with the highest number go (0 stays).
pub type Status = Vec<(String, Tint, u8)>;

/// Between the forms of a status piece, longest first.
pub const SHORTER: char = '\u{1f}';

/// Status pieces numbered this or more are hints: they go before any
/// piece takes a shorter form.
const HINT: u8 = 3;

#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    Line(String),
    Exit,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Nothing,
    Redraw,
    Submit(String),
    Exit,
    /// Esc on a question: put it aside for now.
    Hide,
}

pub const TEAL: (u8, u8, u8) = (32, 178, 160);
const MENU_ROWS: usize = 8;
const PLACEHOLDER: &str = "Ask anything · / for commands · ultrathink for the strong model";
const RAINBOW: [(u8, u8, u8); 7] = [
    (235, 95, 87),
    (245, 145, 80),
    (240, 200, 90),
    (130, 200, 120),
    (90, 175, 230),
    (150, 130, 225),
    (210, 120, 200),
];
/// A second Ctrl-C within this leaves.
const CTRL_C_AGAIN: Duration = Duration::from_secs(3);
/// How often the background is looked at while waiting for keys.
const TICK: Duration = Duration::from_millis(100);
/// A question waits this long after the last key before it takes the input.
const QUIET: Duration = Duration::from_millis(800);
/// Redraws for spinners and clocks, in ticks.
const SPIN_EVERY: u64 = 4;

pub struct State<'a> {
    commands: &'a [Command],
    history: &'a [String],
    buf: Vec<char>,
    cur: usize,
    /// The highlighted row of the menu.
    sel: usize,
    /// Esc closed the menu; it opens again when the text changes.
    menu_closed: bool,
    /// Where ↑↓ are in `history`, and the text from before.
    hist: Option<usize>,
    draft: Vec<char>,
    ctrl_c: Option<Instant>,
    /// The input answers a question; what was typed before waits here.
    answering: Option<(Vec<char>, usize)>,
    /// The suggested next message, shown while the input is empty.
    hint: Option<String>,
    /// The agents' numbers (from [`Live::agents`]).
    agents: Vec<u32>,
    /// The agent picked in the strip: an index in `agents`.
    strip: Option<usize>,
    /// `s` was pressed in the strip: y stops the agent.
    confirm_stop: bool,
    /// What the picked agent is doing (from [`Live::agent_summary`]).
    agent_note: String,
}

impl<'a> State<'a> {
    pub fn new(commands: &'a [Command], history: &'a [String]) -> Self {
        State {
            commands,
            history,
            buf: Vec::new(),
            cur: 0,
            sel: 0,
            menu_closed: false,
            hist: None,
            draft: Vec::new(),
            ctrl_c: None,
            answering: None,
            hint: None,
            agents: Vec::new(),
            strip: None,
            confirm_stop: false,
            agent_note: String::new(),
        }
    }

    /// The agent picked in the strip.
    fn picked(&self) -> Option<u32> {
        self.strip.and_then(|i| self.agents.get(i).copied())
    }

    fn leave_strip(&mut self) {
        self.strip = None;
        self.confirm_stop = false;
    }

    /// A key while an agent is picked in the strip. None: the key goes to
    /// the input as usual (typing leaves the strip).
    fn strip_key(&mut self, code: KeyCode, ctrl: bool) -> Option<Action> {
        let i = self.strip?;
        let Some(&id) = self.agents.get(i) else {
            self.leave_strip();
            return Some(Action::Redraw);
        };
        if self.confirm_stop {
            self.confirm_stop = false;
            if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) && !ctrl {
                self.leave_strip();
                return Some(Action::Submit(format!("/stop {id}")));
            }
            return Some(Action::Redraw);
        }
        let submit = |s: &mut Self, text: String| {
            s.leave_strip();
            Some(Action::Submit(text))
        };
        match code {
            KeyCode::Left => self.strip = Some(i.saturating_sub(1)),
            KeyCode::Right => self.strip = Some((i + 1).min(self.agents.len() - 1)),
            KeyCode::Esc | KeyCode::Up => self.leave_strip(),
            KeyCode::Char('c') if ctrl => self.leave_strip(),
            KeyCode::Enter => return submit(self, format!("/agent {id}")),
            KeyCode::Char('o') => return submit(self, format!("/agent {id} output")),
            KeyCode::Char('s') => self.confirm_stop = true,
            KeyCode::Char('c') => {
                let other = self
                    .agents
                    .get(i + 1)
                    .or_else(|| i.checked_sub(1).and_then(|j| self.agents.get(j)));
                return match other {
                    Some(&other) => submit(self, format!("/compare {id} {other}")),
                    None => Some(Action::Nothing),
                };
            }
            KeyCode::Char('@') => {
                self.leave_strip();
                self.set_text(format!("@{id} ").chars().collect());
            }
            KeyCode::Down | KeyCode::Tab => return Some(Action::Nothing),
            _ => {
                self.leave_strip();
                return None;
            }
        }
        Some(Action::Redraw)
    }

    fn text(&self) -> String {
        self.buf.iter().collect()
    }

    /// The input becomes an answer row; the message typed so far is kept.
    fn begin_answer(&mut self) {
        if self.answering.is_none() {
            let buf = std::mem::take(&mut self.buf);
            self.answering = Some((buf, self.cur));
            self.cur = 0;
            self.ctrl_c = None;
        }
    }

    /// Back to the message.
    fn end_answer(&mut self) {
        if let Some((buf, cur)) = self.answering.take() {
            self.buf = buf;
            self.cur = cur;
            self.sel = 0;
            self.menu_closed = false;
        }
    }

    /// The commands the text so far could be: names that start with it,
    /// then names and descriptions that contain it.
    fn matches(&self) -> Vec<&'a Command> {
        if self.menu_closed
            || self.answering.is_some()
            || self.buf.first() != Some(&'/')
            || self.buf.contains(&'\n')
        {
            return Vec::new();
        }
        let typed = self.text().to_lowercase();
        let rest = &typed[1..];
        let mut found: Vec<(u8, usize, &'a Command)> = self
            .commands
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let name = c.name.to_lowercase();
                let rank = if name.starts_with(&typed) {
                    0
                } else if !rest.is_empty() && name.contains(rest) {
                    1
                } else if rest.len() >= 3 && c.what.to_lowercase().contains(rest) {
                    2
                } else {
                    return None;
                };
                Some((rank, i, c))
            })
            .collect();
        found.sort_by_key(|&(rank, i, _)| (rank, i));
        found.into_iter().map(|(_, _, c)| c).collect()
    }

    fn edited(&mut self) {
        self.sel = 0;
        self.menu_closed = false;
        self.hist = None;
    }

    fn insert(&mut self, s: &str) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        for ch in s.chars() {
            if ch == '\n' || !ch.is_control() {
                self.buf.insert(self.cur, if ch == '\t' { ' ' } else { ch });
                self.cur += 1;
            }
        }
        self.edited();
    }

    fn delete(&mut self, from: usize, to: usize) {
        if from < to {
            self.buf.drain(from..to);
            self.cur = from;
            self.edited();
        }
    }

    fn word_start(&self) -> usize {
        let mut i = self.cur;
        while i > 0 && self.buf[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.buf[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    fn set_text(&mut self, chars: Vec<char>) {
        self.buf = chars;
        self.cur = self.buf.len();
        self.sel = 0;
        self.menu_closed = false;
    }

    fn history_back(&mut self) -> Action {
        let i = match self.hist {
            None if !self.history.is_empty() => {
                self.draft = self.buf.clone();
                self.history.len() - 1
            }
            Some(i) if i > 0 => i - 1,
            _ => return Action::Nothing,
        };
        self.set_text(self.history[i].chars().collect());
        self.hist = Some(i);
        Action::Redraw
    }

    fn history_forward(&mut self) -> Action {
        let Some(i) = self.hist else {
            return Action::Nothing;
        };
        if i + 1 < self.history.len() {
            self.set_text(self.history[i + 1].chars().collect());
            self.hist = Some(i + 1);
        } else {
            let draft = std::mem::take(&mut self.draft);
            self.set_text(draft);
            self.hist = None;
        }
        Action::Redraw
    }

    fn apply(&mut self, ev: Event) -> Action {
        let key = match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => k,
            Event::Paste(s) => {
                self.ctrl_c = None;
                self.insert(&s);
                return Action::Redraw;
            }
            Event::Resize(..) => return Action::Redraw,
            _ => return Action::Nothing,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let menu = self.matches();
        if !(ctrl && key.code == KeyCode::Char('c')) {
            self.ctrl_c = None;
        }
        if self.strip.is_some() && self.answering.is_none() {
            if let Some(a) = self.strip_key(key.code, ctrl) {
                return a;
            }
        } else if key.code == KeyCode::Down
            && key.modifiers.is_empty()
            && self.answering.is_none()
            && self.buf.is_empty()
            && self.hist.is_none()
            && menu.is_empty()
            && !self.agents.is_empty()
        {
            // ↓ from an empty input: the agents in the status bar
            self.strip = Some(self.agents.len() - 1);
            return Action::Redraw;
        }
        if self.answering.is_some() {
            match key.code {
                KeyCode::Enter if !(alt || shift) => return Action::Submit(self.text()),
                KeyCode::Esc => return Action::Hide,
                KeyCode::Char('d') if ctrl => return Action::Nothing,
                KeyCode::Char('j') if ctrl => return Action::Nothing,
                KeyCode::Enter | KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                    return Action::Nothing;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'c' => {
                    if !self.buf.is_empty() {
                        self.delete(0, self.buf.len());
                    } else if self.ctrl_c.is_some_and(|t| t.elapsed() < CTRL_C_AGAIN) {
                        return Action::Exit;
                    } else {
                        self.ctrl_c = Some(Instant::now());
                    }
                }
                'd' if self.buf.is_empty() => return Action::Exit,
                'd' => self.delete(self.cur, (self.cur + 1).min(self.buf.len())),
                'a' => self.cur = 0,
                'e' => self.cur = self.buf.len(),
                'b' => self.cur = self.cur.saturating_sub(1),
                'f' => self.cur = (self.cur + 1).min(self.buf.len()),
                'u' => self.delete(0, self.cur),
                'k' => self.delete(self.cur, self.buf.len()),
                'w' => self.delete(self.word_start(), self.cur),
                'j' => self.insert("\n"),
                'p' => return self.history_back(),
                'n' => return self.history_forward(),
                _ => return Action::Nothing,
            },
            KeyCode::Char(c) if !alt => self.insert(&c.to_string()),
            KeyCode::Enter if alt || shift => self.insert("\n"),
            KeyCode::Enter => {
                if self.cur > 0 && self.buf[self.cur - 1] == '\\' {
                    self.buf[self.cur - 1] = '\n';
                    return Action::Redraw;
                }
                if let Some(c) = menu.get(self.sel) {
                    return Action::Submit(c.name.to_string());
                }
                let text = self.text();
                if text.trim().is_empty() {
                    return Action::Nothing;
                }
                return Action::Submit(text);
            }
            KeyCode::Tab | KeyCode::Right if self.buf.is_empty() && menu.is_empty() => {
                let Some(h) = self.hint.clone() else {
                    return Action::Nothing;
                };
                self.set_text(h.chars().collect());
            }
            KeyCode::Tab => {
                let Some(c) = menu.get(self.sel) else {
                    return Action::Nothing;
                };
                let mut t = c.name.to_string();
                if !c.args.is_empty() {
                    t.push(' ');
                }
                self.set_text(t.chars().collect());
            }
            KeyCode::Esc if !menu.is_empty() => self.menu_closed = true,
            KeyCode::Up if !menu.is_empty() => self.sel = (self.sel + menu.len() - 1) % menu.len(),
            KeyCode::Down if !menu.is_empty() => self.sel = (self.sel + 1) % menu.len(),
            KeyCode::Up => return self.history_back(),
            KeyCode::Down => return self.history_forward(),
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(self.buf.len()),
            KeyCode::Home => self.cur = 0,
            KeyCode::End => self.cur = self.buf.len(),
            KeyCode::Backspace if alt => self.delete(self.word_start(), self.cur),
            KeyCode::Backspace => self.delete(self.cur.saturating_sub(1), self.cur),
            KeyCode::Delete => self.delete(self.cur, (self.cur + 1).min(self.buf.len())),
            _ => return Action::Nothing,
        }
        Action::Redraw
    }

    /// Colors for "ultrathink" wherever it is a word: a rainbow.
    fn tints(&self) -> Vec<Option<(u8, u8, u8)>> {
        let mut t = vec![None; self.buf.len()];
        let word: Vec<char> = "ultrathink".chars().collect();
        let n = word.len();
        let mut i = 0;
        while i + n <= self.buf.len() {
            let fits = self.buf[i..i + n]
                .iter()
                .zip(&word)
                .all(|(a, b)| a.to_ascii_lowercase() == *b);
            let before = i == 0 || !self.buf[i - 1].is_alphanumeric();
            let after = i + n == self.buf.len() || !self.buf[i + n].is_alphanumeric();
            if fits && before && after {
                for (k, slot) in t[i..i + n].iter_mut().enumerate() {
                    *slot = Some(RAINBOW[k % RAINBOW.len()]);
                }
                i += n;
            } else {
                i += 1;
            }
        }
        t
    }

    /// The text cut into rows that fit `width` (after the two-column
    /// prompt), and where the cursor is: (row, column).
    fn rows(&self, width: usize) -> (Vec<Vec<usize>>, (usize, usize)) {
        let max = width.saturating_sub(1).max(4);
        let mut rows: Vec<Vec<usize>> = vec![Vec::new()];
        let mut col = 2;
        let mut at = None;
        for (i, &ch) in self.buf.iter().enumerate() {
            if ch == '\n' {
                if i == self.cur {
                    at = Some((rows.len() - 1, col));
                }
                rows.push(Vec::new());
                col = 2;
                continue;
            }
            let w = ch.width().unwrap_or(0);
            if col + w > max {
                rows.push(Vec::new());
                col = 2;
            }
            if i == self.cur {
                at = Some((rows.len() - 1, col));
            }
            rows.last_mut().expect("a row").push(i);
            col += w;
        }
        let at = at.unwrap_or_else(|| {
            if col >= max {
                rows.push(Vec::new());
                (rows.len() - 1, 2)
            } else {
                (rows.len() - 1, col)
            }
        });
        (rows, at)
    }

    /// The lines to draw and where the cursor goes in them.
    fn frame(&self, width: usize, view: &View, colors: Colors) -> (Vec<String>, usize, usize) {
        let max = width.saturating_sub(1).max(4);
        let p = Painter(colors);
        let rule = p.tint(Tint::Dim, &"─".repeat(max));
        let mut lines = Vec::new();
        for (text, tint) in &view.panel {
            lines.push(p.tint(*tint, &fit(text, max)));
        }
        let asking = view.prompt.as_ref().filter(|_| self.answering.is_some());
        if let Some(q) = asking {
            if !view.panel.is_empty() {
                lines.push(String::new());
            }
            for (text, tint) in &q.lines {
                for l in text.lines() {
                    let mut start = 0;
                    let mut used = 0;
                    for (index, ch) in l.char_indices() {
                        let width = ch.width().unwrap_or(0);
                        if used + width > max {
                            lines.push(p.tint(*tint, &l[start..index]));
                            start = index;
                            used = 0;
                        }
                        used += width;
                    }
                    lines.push(p.tint(*tint, &l[start..]));
                }
            }
        }
        let top = lines.len();
        lines.push(rule.clone());
        let (rows, (crow, ccol)) = self.rows(width);
        let tints = self.tints();
        for (r, row) in rows.iter().enumerate() {
            let mut line = if r > 0 {
                "  ".to_string()
            } else if asking.is_some() {
                p.tint(Tint::Yellow, "? ")
            } else {
                p.rgb(TEAL, true, "> ")
            };
            for &i in row {
                let ch = self.buf[i].to_string();
                match tints[i] {
                    Some(rgb) => line.push_str(&p.rgb(rgb, true, &ch)),
                    None => line.push_str(&ch),
                }
            }
            if self.buf.is_empty() {
                let room = max - 2;
                match (asking, &self.hint) {
                    (Some(q), _) => line.push_str(&p.tint(Tint::Dim, &fit(&q.placeholder, room))),
                    (None, Some(h)) => {
                        let tab = " · Tab";
                        let text = fit(h, room.saturating_sub(tab.width()));
                        line.push_str(&p.tint(Tint::Dim, &format!("{text}{tab}")));
                    }
                    (None, None) if self.strip.is_some() => {
                        line.push_str(&p.tint(Tint::Dim, &fit("← → pick an agent", room)))
                    }
                    (None, None) if !self.agents.is_empty() => line.push_str(
                        &p.tint(Tint::Dim, &fit(&format!("{PLACEHOLDER} · ↓ agents"), room)),
                    ),
                    (None, None) => line.push_str(&p.tint(Tint::Dim, &fit(PLACEHOLDER, room))),
                }
            }
            lines.push(line);
        }
        lines.push(rule);
        let menu = self.matches();
        if !menu.is_empty() {
            let start = self.sel.saturating_sub(MENU_ROWS - 1);
            let shown = &menu[start..menu.len().min(start + MENU_ROWS)];
            let name_w = shown.iter().map(|c| label(c).width()).max().unwrap_or(0);
            for (k, c) in shown.iter().enumerate() {
                let picked = start + k == self.sel;
                let name = format!("{:<name_w$}", label(c));
                let what = fit(c.what, max.saturating_sub(name_w + 6));
                lines.push(if picked {
                    format!(
                        "{} {}  {}",
                        p.rgb(TEAL, true, "❯"),
                        p.rgb(TEAL, true, &name),
                        p.rgb(TEAL, false, &what)
                    )
                } else {
                    format!("  {}  {}", name, p.tint(Tint::Dim, &what))
                });
            }
        } else if let Some(id) = self.picked() {
            // the keys matter most: the agent's summary goes first, then
            // the long names
            let room = max.saturating_sub(2);
            let line = if self.confirm_stop {
                format!("Stop #{id}? y stops it · any other key keeps it")
            } else {
                let keys = "Enter log · o output · s stop · c compare · @ message · Esc back";
                let with_note = format!("{} · {keys}", self.agent_note);
                if !self.agent_note.is_empty() && with_note.width() <= room {
                    with_note
                } else if keys.width() <= room {
                    keys.to_string()
                } else {
                    format!("#{id}: Enter log · o out · s stop · c cmp · @ msg · Esc")
                }
            };
            let tint = if self.confirm_stop {
                Tint::Yellow
            } else {
                Tint::Dim
            };
            lines.push(p.tint(tint, &fit(&format!("  {line}"), max)));
        } else if self.ctrl_c.is_some() {
            lines.push(p.tint(Tint::Dim, "  Press Ctrl-C again to leave"));
        } else if asking.is_some() {
            lines.push(p.tint(Tint::Dim, "  Enter answers · Esc puts it aside"));
        } else if view.prompt.is_some() {
            lines.push(p.tint(
                Tint::Yellow,
                "  An agent is waiting for you · Enter on an empty line to answer",
            ));
        }
        lines.extend(status_lines(&view.status, max, &p));
        (lines, top + 1 + crow, ccol)
    }
}

fn label(c: &Command) -> String {
    if c.args.is_empty() {
        c.name.to_string()
    } else {
        format!("{} {}", c.name, c.args)
    }
}

/// `s` cut to `cols` columns, with an ellipsis when cut.
fn fit(s: &str, cols: usize) -> String {
    if s.width() <= cols {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw + 1 > cols {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

fn status_lines(status: &Status, max: usize, p: &Painter) -> Vec<String> {
    let sep = " · ";
    // each piece's forms, longest first, and the one in use
    let mut kept: Vec<(Vec<&str>, usize, Tint, u8)> = status
        .iter()
        .map(|(t, tint, n)| (t.split(SHORTER).collect(), 0, *tint, *n))
        .collect();
    let width = |k: &[(Vec<&str>, usize, Tint, u8)]| {
        2 + k.iter().map(|(f, at, ..)| f[*at].width()).sum::<usize>()
            + sep.width() * k.len().saturating_sub(1)
    };
    while width(&kept) > max {
        // hints (3 and up) go first, then a piece takes a shorter form,
        // then the rest go, highest number first
        if let Some(i) = (0..kept.len())
            .filter(|&i| kept[i].3 >= HINT)
            .max_by_key(|&i| (kept[i].3, i))
        {
            kept.remove(i);
            continue;
        }
        if let Some(i) = (0..kept.len())
            .filter(|&i| kept[i].1 + 1 < kept[i].0.len())
            .max_by_key(|&i| (kept[i].3, i))
        {
            kept[i].1 += 1;
            continue;
        }
        let Some(i) = (0..kept.len())
            .filter(|&i| kept[i].3 > 0)
            .max_by_key(|&i| (kept[i].3, i))
        else {
            break;
        };
        kept.remove(i);
    }
    let kept: Vec<(String, Tint)> = kept
        .into_iter()
        .map(|(f, at, tint, _)| (f[at].to_string(), tint))
        .collect();
    let mut lines = Vec::new();
    let mut line = String::from("  ");
    let mut used = 2;
    for (text, tint) in kept {
        if used > 2 && used + sep.width() + text.width() > max {
            lines.push(line);
            line = String::from("  ");
            used = 2;
        }
        let extra = if used == 2 { 0 } else { sep.width() };
        let text = fit(&text, max - used - extra);
        if extra > 0 {
            line.push_str(&p.tint(Tint::Dim, sep));
        }
        used += extra + text.width();
        line.push_str(&p.tint(tint, &text));
    }
    lines.push(line);
    lines
}

struct Painter(Colors);

impl Painter {
    fn rgb(&self, rgb: (u8, u8, u8), bold: bool, s: &str) -> String {
        if self.0 == Colors::None {
            return s.to_string();
        }
        let b = if bold { "\x1b[1m" } else { "" };
        format!("{b}{}{s}\x1b[0m", self.0.fg(rgb))
    }

    fn tint(&self, tint: Tint, s: &str) -> String {
        if self.0 == Colors::None {
            return s.to_string();
        }
        match tint {
            Tint::Plain => s.to_string(),
            Tint::Dim => format!("\x1b[2m{s}\x1b[0m"),
            Tint::Bold => format!("\x1b[1m{s}\x1b[0m"),
            Tint::Teal => self.rgb(TEAL, false, s),
            Tint::Rust => self.rgb(RUST, false, s),
            Tint::Yellow => format!("\x1b[33m{s}\x1b[0m"),
            Tint::Red => format!("\x1b[31m{s}\x1b[0m"),
            Tint::Green => format!("\x1b[32m{s}\x1b[0m"),
        }
    }
}

/// Raw mode and bracketed paste while the input is open.
struct Raw;

impl Raw {
    fn on() -> std::io::Result<Self> {
        terminal::enable_raw_mode()?;
        let _ = execute!(std::io::stdout(), EnableBracketedPaste);
        Ok(Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
        let _ = terminal::disable_raw_mode();
    }
}

/// Draws the frame; `drawn` is the cursor's row in the last frame, so the
/// next one starts at the same place.
fn draw(
    out: &mut impl Write,
    state: &State,
    view: &View,
    colors: Colors,
    drawn: &mut usize,
) -> std::io::Result<()> {
    let (w, h) = terminal::size()
        .map(|(w, h)| (w as usize, h as usize))
        .unwrap_or((80, 24));
    let (mut lines, mut row, col) = state.frame(w.max(20), view, colors);
    // taller than the terminal: drop rows from the top (the panel, the
    // start of a diff), or the next frame can't find its start
    let room = h.max(6) - 1;
    if lines.len() > room {
        let cut = (lines.len() - room).min(row);
        lines.drain(..cut);
        row -= cut;
    }
    erase(out, *drawn)?;
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.write_all(b"\r\n")?;
        }
        out.write_all(l.as_bytes())?;
    }
    let up = lines.len() - 1 - row;
    if up > 0 {
        queue!(out, cursor::MoveUp(up as u16))?;
    }
    queue!(out, cursor::MoveToColumn(col as u16))?;
    out.flush()?;
    *drawn = row;
    Ok(())
}

fn erase(out: &mut impl Write, drawn: usize) -> std::io::Result<()> {
    queue!(out, cursor::MoveToColumn(0))?;
    if drawn > 0 {
        queue!(out, cursor::MoveUp(drawn as u16))?;
    }
    queue!(out, terminal::Clear(ClearType::FromCursorDown))
}

/// Print `lines` where the frame was; the caller draws it again under them.
fn print_above(
    out: &mut impl Write,
    lines: &[(String, Tint)],
    colors: Colors,
    drawn: usize,
) -> std::io::Result<()> {
    erase(out, drawn)?;
    let p = Painter(colors);
    for (text, tint) in lines {
        for l in text.lines() {
            write!(out, "{}\r\n", p.tint(*tint, l))?;
        }
        if text.is_empty() {
            write!(out, "\r\n")?;
        }
    }
    Ok(())
}

/// Read one message (or /command). The input area is replaced by the
/// message once it is sent. Meanwhile `live` is looked at a few times a
/// second: its output is printed above the frame, and its questions are
/// answered in the input. Errors before drawing anything when the
/// terminal's input can't be read this way, so the caller can fall back.
pub fn read(state: &mut State, live: &mut dyn Live) -> std::io::Result<Input> {
    let colors = Colors::detect();
    let mut out = std::io::stdout();
    // starts the input reader: fails here, not halfway through a frame;
    // keys already waiting were typed ahead
    let typed_ahead = event::poll(Duration::ZERO)?;
    let _raw = Raw::on()?;
    let mut last_key = if typed_ahead {
        Some(Instant::now())
    } else {
        None
    };
    let mut drawn = 0;
    let mut ticks: u64 = 0;
    // the question put aside with Esc
    let mut hidden: Option<u64> = None;
    live.tick();
    let mut view = View::default();
    let refresh = |state: &mut State,
                   live: &mut dyn Live,
                   view: &mut View,
                   ticks: u64,
                   hidden: &Option<u64>,
                   last_key: Option<Instant>| {
        let prompt = live.prompt();
        let quiet = last_key.is_none_or(|t| t.elapsed() >= QUIET);
        match &prompt {
            // a question takes the input only when nothing is being typed,
            // so a message under way never turns into an answer
            Some(q)
                if Some(q.key) != *hidden
                    && (state.answering.is_some() || (state.buf.is_empty() && quiet)) =>
            {
                state.begin_answer()
            }
            Some(_) if state.answering.is_none() => {}
            _ => state.end_answer(),
        }
        state.hint = if prompt.is_none() {
            live.suggestion()
        } else {
            None
        };
        state.agents = live.agents();
        if state.strip.is_some_and(|i| i >= state.agents.len()) {
            state.leave_strip();
        }
        let picked = state.picked();
        live.select(picked);
        state.agent_note = picked
            .and_then(|id| live.agent_summary(id))
            .unwrap_or_default();
        *view = View {
            status: live.status(),
            panel: live.panel(ticks),
            prompt,
        };
    };
    let lines = live.take_output();
    if !lines.is_empty() {
        print_above(&mut out, &lines, colors, drawn)?;
    }
    refresh(state, live, &mut view, ticks, &hidden, last_key);
    draw(&mut out, state, &view, colors, &mut drawn)?;
    loop {
        if !event::poll(TICK)? {
            ticks += 1;
            let changed = live.tick();
            let lines = live.take_output();
            if !lines.is_empty() {
                print_above(&mut out, &lines, colors, drawn)?;
                drawn = 0;
            }
            let spin = !view.panel.is_empty() && ticks.is_multiple_of(SPIN_EVERY);
            // a question that waited for the typing to stop
            let waiting = state.answering.is_none()
                && state.buf.is_empty()
                && view.prompt.as_ref().is_some_and(|q| Some(q.key) != hidden)
                && last_key.is_some_and(|t| t.elapsed() < QUIET * 2);
            if changed || spin || waiting || !lines.is_empty() {
                refresh(state, live, &mut view, ticks, &hidden, last_key);
                draw(&mut out, state, &view, colors, &mut drawn)?;
            }
            continue;
        }
        let ev = event::read()?;
        if matches!(ev, Event::Key(_) | Event::Paste(_)) {
            last_key = Some(Instant::now());
        }
        // Enter on an empty line brings a hidden question back
        if let Event::Key(k) = &ev
            && k.code == KeyCode::Enter
            && k.modifiers.is_empty()
            && state.answering.is_none()
            && state.buf.is_empty()
            && hidden.is_some()
        {
            hidden = None;
            refresh(state, live, &mut view, ticks, &hidden, last_key);
            draw(&mut out, state, &view, colors, &mut drawn)?;
            continue;
        }
        let was = state.picked();
        let action = state.apply(ev);
        if state.picked() != was {
            // the strip's pick shows in the status bar
            refresh(state, live, &mut view, ticks, &hidden, last_key);
        }
        match action {
            Action::Nothing => {}
            Action::Redraw => {
                // the line was emptied: a waiting question may take it now
                if view.prompt.is_some() && state.answering.is_none() && state.buf.is_empty() {
                    last_key = None;
                    refresh(state, live, &mut view, ticks, &hidden, last_key);
                }
                draw(&mut out, state, &view, colors, &mut drawn)?
            }
            Action::Hide => {
                hidden = view.prompt.as_ref().map(|q| q.key);
                refresh(state, live, &mut view, ticks, &hidden, last_key);
                draw(&mut out, state, &view, colors, &mut drawn)?;
            }
            // anything that isn't an answer (a message typed just as the
            // question came, a /command) is sent as usual; the question waits
            Action::Submit(text) if state.answering.is_some() && !live.is_answer(&text) => {
                state.buf.clear();
                state.end_answer();
                erase(&mut out, drawn)?;
                write!(
                    out,
                    "{}\r\n",
                    Painter(colors).rgb(TEAL, true, &format!("> {text}"))
                )?;
                out.flush()?;
                return Ok(Input::Line(text));
            }
            Action::Submit(text) if state.answering.is_some() => {
                live.answer(&text);
                state.buf.clear();
                state.cur = 0;
                state.end_answer();
                let lines = live.take_output();
                print_above(&mut out, &lines, colors, drawn)?;
                drawn = 0;
                refresh(state, live, &mut view, ticks, &hidden, last_key);
                draw(&mut out, state, &view, colors, &mut drawn)?;
            }
            Action::Submit(text) => {
                erase(&mut out, drawn)?;
                let p = Painter(colors);
                let shown = text.replace('\n', "\r\n  ");
                write!(
                    out,
                    "{}{}\r\n",
                    p.rgb(TEAL, true, "> "),
                    p.tint(Tint::Bold, &shown)
                )?;
                out.flush()?;
                return Ok(Input::Line(text));
            }
            Action::Exit => {
                erase(&mut out, drawn)?;
                out.flush()?;
                return Ok(Input::Exit);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    const CMDS: &[Command] = &[
        Command {
            name: "/help",
            args: "",
            what: "show the commands",
        },
        Command {
            name: "/router",
            args: "",
            what: "show the models",
        },
        Command {
            name: "/router simple",
            args: "[model]",
            what: "change the Simple model",
        },
        Command {
            name: "/cost",
            args: "",
            what: "what this chat cost",
        },
        Command {
            name: "/usage",
            args: "",
            what: "calls, tokens and cost across omx",
        },
    ];

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn typed<'a>(s: &mut State<'a>, text: &str) {
        for c in text.chars() {
            s.apply(key(KeyCode::Char(c)));
        }
    }

    fn names(s: &State) -> Vec<&'static str> {
        s.matches().iter().map(|c| c.name).collect()
    }

    #[test]
    fn slash_opens_a_menu_that_narrows_as_you_type() {
        let mut s = State::new(CMDS, &[]);
        assert!(names(&s).is_empty());
        typed(&mut s, "/");
        assert_eq!(names(&s).len(), CMDS.len());
        typed(&mut s, "co");
        assert_eq!(names(&s), ["/cost"]);
        typed(&mut s, "st x");
        assert!(names(&s).is_empty(), "arguments close the menu");
        // a name that has it, then a description that has it
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "/tok");
        assert_eq!(names(&s), ["/usage"]);
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "/mod");
        assert_eq!(names(&s), ["/router", "/router simple"]);
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "/router s");
        assert_eq!(names(&s), ["/router simple"]);
        // plain messages never open it
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "hello /cost");
        assert!(names(&s).is_empty());
    }

    #[test]
    fn enter_runs_the_picked_command_and_tab_completes_it() {
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "/ro");
        s.apply(key(KeyCode::Down));
        assert_eq!(
            s.apply(key(KeyCode::Enter)),
            Action::Submit("/router simple".into())
        );
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "/rou");
        s.apply(key(KeyCode::Up)); // wraps to the last match
        s.apply(key(KeyCode::Tab));
        assert_eq!(s.text(), "/router simple ");
        typed(&mut s, "openai/gpt-5-mini");
        assert_eq!(
            s.apply(key(KeyCode::Enter)),
            Action::Submit("/router simple openai/gpt-5-mini".into())
        );
        // Esc closes the menu, so Enter sends the text as typed
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "/co");
        s.apply(key(KeyCode::Esc));
        assert!(names(&s).is_empty());
        assert_eq!(s.apply(key(KeyCode::Enter)), Action::Submit("/co".into()));
    }

    #[test]
    fn editing_keys() {
        let mut s = State::new(CMDS, &[]);
        assert_eq!(s.apply(key(KeyCode::Enter)), Action::Nothing);
        typed(&mut s, "fix the bug");
        s.apply(ctrl('w'));
        assert_eq!(s.text(), "fix the ");
        s.apply(key(KeyCode::Home));
        typed(&mut s, "please ");
        assert_eq!(s.text(), "please fix the ");
        s.apply(ctrl('e'));
        typed(&mut s, "now\\");
        s.apply(key(KeyCode::Enter)); // a backslash before Enter makes a new line
        typed(&mut s, "ok");
        assert_eq!(s.text(), "please fix the now\nok");
        s.apply(Event::Paste("a\r\nb".into()));
        assert_eq!(s.text(), "please fix the now\noka\nb");
        s.apply(ctrl('u'));
        assert_eq!(s.text(), "");
    }

    #[test]
    fn ctrl_c_clears_then_leaves_and_ctrl_d_leaves() {
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "abc");
        assert_eq!(s.apply(ctrl('c')), Action::Redraw);
        assert_eq!(s.text(), "");
        assert_eq!(s.apply(ctrl('c')), Action::Redraw);
        assert!(s.ctrl_c.is_some(), "the hint shows");
        assert_eq!(s.apply(ctrl('c')), Action::Exit);
        let mut s = State::new(CMDS, &[]);
        assert_eq!(s.apply(ctrl('d')), Action::Exit);
    }

    #[test]
    fn up_and_down_walk_the_history() {
        let h = vec!["first".to_string(), "second".to_string()];
        let mut s = State::new(CMDS, &h);
        typed(&mut s, "draft");
        s.apply(key(KeyCode::Up));
        assert_eq!(s.text(), "second");
        s.apply(key(KeyCode::Up));
        assert_eq!(s.text(), "first");
        s.apply(key(KeyCode::Up));
        assert_eq!(s.text(), "first");
        s.apply(key(KeyCode::Down));
        s.apply(key(KeyCode::Down));
        assert_eq!(s.text(), "draft");
    }

    #[test]
    fn long_and_wide_text_wraps_and_the_cursor_follows() {
        let mut s = State::new(CMDS, &[]);
        // width 12: 11 usable columns, 2 for the prompt, so 9 per row
        typed(&mut s, "abcdefghijk");
        let (rows, at) = s.rows(12);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 9);
        assert_eq!(at, (1, 4));
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "日本語日本語"); // two columns each
        let (rows, at) = s.rows(12);
        assert_eq!(rows[0].len(), 4);
        assert_eq!(at, (1, 6));
        s.apply(key(KeyCode::Home));
        assert_eq!(s.rows(12).1, (0, 2));
    }

    #[test]
    fn a_suggestion_shows_in_the_empty_input_and_tab_takes_it() {
        let mut s = State::new(CMDS, &[]);
        s.hint = Some("Run the tests to check the fix".into());
        let (lines, ..) = s.frame(80, &View::default(), Colors::None);
        assert_eq!(lines[1], "> Run the tests to check the fix · Tab");
        s.apply(key(KeyCode::Tab));
        assert_eq!(s.text(), "Run the tests to check the fix");
        assert_eq!(s.cur, s.buf.len());
        // typed text hides it; → moves the cursor as usual
        s.set_text(Vec::new());
        typed(&mut s, "x");
        s.apply(key(KeyCode::Right));
        assert_eq!(s.text(), "x");
        // → on the empty line takes it too; the / menu keeps Tab
        s.set_text(Vec::new());
        s.apply(key(KeyCode::Right));
        assert_eq!(s.text(), "Run the tests to check the fix");
        s.set_text(Vec::new());
        typed(&mut s, "/he");
        s.apply(key(KeyCode::Tab));
        assert_eq!(s.text(), "/help");
    }

    #[test]
    fn frames_have_rules_a_status_bar_and_a_rainbow_ultrathink() {
        let mut s = State::new(CMDS, &[]);
        let status = View {
            status: vec![
                ("supervised".into(), Tint::Teal, 0),
                ("a long piece that goes first".into(), Tint::Dim, 2),
                ("auto".into(), Tint::Plain, 0),
                ("$0.0030".into(), Tint::Dim, 1),
            ],
            ..Default::default()
        };
        let (lines, row, col) = s.frame(40, &status, Colors::None);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with('─'));
        assert!(lines[1].starts_with("> Ask anything"));
        assert_eq!(lines[3], "  supervised · auto · $0.0030");
        let (lines, ..) = s.frame(24, &status, Colors::None);
        assert_eq!(lines[3], "  supervised · auto");
        let (lines, ..) = s.frame(80, &status, Colors::None);
        assert_eq!(
            lines[3],
            "  supervised · a long piece that goes first · auto · $0.0030"
        );
        assert_eq!((row, col), (1, 2));
        typed(&mut s, "ultrathink now");
        assert_eq!(
            s.tints().iter().filter(|t| t.is_some()).count(),
            "ultrathink".len()
        );
        typed(&mut s, " ultrathinking");
        assert_eq!(s.tints().iter().filter(|t| t.is_some()).count(), 10);
        let (lines, ..) = s.frame(80, &status, Colors::TrueColor);
        assert!(
            lines[1].contains("\x1b[1m\x1b[38;2;235;95;87mu"),
            "{}",
            lines[1]
        );
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "/");
        let (lines, ..) = s.frame(60, &status, Colors::None);
        assert_eq!(lines.len(), 4 + CMDS.len());
        assert!(lines[3].starts_with("❯ /help "), "{}", lines[3]);
        assert!(lines[5].contains("/router simple [model]"), "{}", lines[5]);
    }

    #[test]
    fn narrow_layout_keeps_required_policy_fields_visible() {
        let state = State::new(CMDS, &[]);
        let view = View {
            status: vec![
                ("Actions SUPERVISED".into(), Tint::Teal, 0),
                ("Routing AUTO".into(), Tint::Plain, 0),
                ("Escalation ASK".into(), Tint::Plain, 0),
            ],
            ..Default::default()
        };
        for width in [24, 40, 80, 120] {
            let (lines, ..) = state.frame(width, &view, Colors::None);
            assert!(lines.iter().all(|line| line.width() < width), "{lines:?}");
            for caption in ["Actions SUPERVISED", "Routing AUTO", "Escalation ASK"] {
                assert!(lines.iter().any(|line| line.contains(caption)), "{lines:?}");
            }
        }
    }

    #[test]
    fn agents_show_above_the_input_and_a_question_takes_it() {
        let mut s = State::new(CMDS, &[]);
        typed(&mut s, "half a message");
        let q = Prompt {
            key: 1,
            lines: vec![
                ("#2 complex wants to run: cargo test".into(), Tint::Bold),
                ("why".into(), Tint::Dim),
            ],
            placeholder: "y to allow · n to refuse".into(),
        };
        let mut view = View {
            status: vec![("supervised".into(), Tint::Teal, 0)],
            panel: vec![("◐ #2 complex · fix it · 3s".into(), Tint::Rust)],
            prompt: None,
        };
        let (lines, row, _) = s.frame(60, &view, Colors::None);
        assert_eq!(lines[0], "◐ #2 complex · fix it · 3s");
        assert!(lines[1].starts_with('─'));
        assert_eq!(lines[2], "> half a message");
        assert_eq!(row, 2);
        assert_eq!(lines[4], "  supervised");

        // a question: the message waits, the input answers
        view.prompt = Some(q);
        s.begin_answer();
        let (lines, row, col) = s.frame(60, &view, Colors::None);
        assert_eq!(lines[2], "#2 complex wants to run: cargo test");
        assert_eq!(lines[5], "? y to allow · n to refuse");
        assert_eq!((row, col), (5, 2));
        assert_eq!(lines[7], "  Enter answers · Esc puts it aside");
        typed(&mut s, "/");
        assert!(names(&s).is_empty(), "no menu while answering");
        s.apply(key(KeyCode::Backspace));
        assert_eq!(s.apply(key(KeyCode::Enter)), Action::Submit(String::new()));
        assert_eq!(s.apply(key(KeyCode::Esc)), Action::Hide);
        s.end_answer();
        assert_eq!(s.text(), "half a message");
        // put aside: the bar says someone waits
        let (lines, ..) = s.frame(80, &view, Colors::None);
        assert!(lines[2].starts_with("> half"));
        assert!(
            lines[4].contains("An agent is waiting for you"),
            "{lines:?}"
        );
    }

    fn with_agents(s: &mut State, ids: &[u32]) {
        s.agents = ids.to_vec();
    }

    #[test]
    fn strip_keys_pick_and_open_an_agent() {
        let mut s = State::new(CMDS, &[]);
        // no agents: ↓ does nothing
        assert_eq!(s.apply(key(KeyCode::Down)), Action::Nothing);
        with_agents(&mut s, &[6, 7]);
        assert_eq!(s.apply(key(KeyCode::Down)), Action::Redraw);
        // the newest agent is picked first
        assert_eq!(s.picked(), Some(7));
        s.apply(key(KeyCode::Left));
        assert_eq!(s.picked(), Some(6));
        s.apply(key(KeyCode::Left));
        assert_eq!(s.picked(), Some(6));
        s.apply(key(KeyCode::Right));
        assert_eq!(
            s.apply(key(KeyCode::Enter)),
            Action::Submit("/agent 7".into())
        );
        assert_eq!(s.picked(), None);
        s.apply(key(KeyCode::Down));
        assert_eq!(
            s.apply(key(KeyCode::Char('o'))),
            Action::Submit("/agent 7 output".into())
        );
        s.apply(key(KeyCode::Down));
        // the last agent compares with the one before
        assert_eq!(
            s.apply(key(KeyCode::Char('c'))),
            Action::Submit("/compare 7 6".into())
        );
        s.apply(key(KeyCode::Down));
        s.apply(key(KeyCode::Left));
        assert_eq!(
            s.apply(key(KeyCode::Char('c'))),
            Action::Submit("/compare 6 7".into())
        );
        // @ starts a message to it
        s.apply(key(KeyCode::Down));
        s.apply(key(KeyCode::Char('@')));
        assert_eq!((s.text(), s.picked()), ("@7 ".to_string(), None));
        // Esc and ↑ go back; typing leaves the strip and types
        let mut s = State::new(CMDS, &[]);
        with_agents(&mut s, &[1]);
        s.apply(key(KeyCode::Down));
        s.apply(key(KeyCode::Esc));
        assert_eq!(s.picked(), None);
        s.apply(key(KeyCode::Down));
        s.apply(key(KeyCode::Up));
        assert_eq!(s.picked(), None);
        s.apply(key(KeyCode::Down));
        s.apply(key(KeyCode::Char('h')));
        assert_eq!((s.text(), s.picked()), ("h".to_string(), None));
        // the line under the input says what the keys do
        let mut s = State::new(CMDS, &[]);
        with_agents(&mut s, &[1]);
        s.apply(key(KeyCode::Down));
        s.agent_note = "#1 simple · running · fix it".into();
        let (lines, ..) = s.frame(160, &View::default(), Colors::None);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("#1 simple · running · fix it · Enter log · o output")),
            "{lines:?}"
        );
    }

    #[test]
    fn strip_does_not_take_tab_or_history() {
        let history = vec!["earlier".to_string()];
        let mut s = State::new(CMDS, &history);
        with_agents(&mut s, &[1]);
        s.hint = Some("Run the tests".into());
        // Tab takes the suggestion
        s.apply(key(KeyCode::Tab));
        assert_eq!(s.text(), "Run the tests");
        // with text in the input, ↓ is not the strip
        s.apply(key(KeyCode::Down));
        assert_eq!(s.picked(), None);
        // ↑ browses history; ↓ then goes back through it, not to the strip
        let mut s = State::new(CMDS, &history);
        with_agents(&mut s, &[1]);
        s.apply(key(KeyCode::Up));
        assert_eq!(s.text(), "earlier");
        s.apply(key(KeyCode::Down));
        assert_eq!((s.text(), s.picked()), (String::new(), None));
        // now at the newest, empty: ↓ is the strip
        s.apply(key(KeyCode::Down));
        assert_eq!(s.picked(), Some(1));
        // the placeholder says so when there are agents
        let s = State::new(CMDS, &[]);
        let mut t = State::new(CMDS, &[]);
        with_agents(&mut t, &[1]);
        let (a, ..) = s.frame(160, &View::default(), Colors::None);
        let (b, ..) = t.frame(160, &View::default(), Colors::None);
        assert!(
            !a[1].contains("↓ agents") && b[1].contains("↓ agents"),
            "{b:?}"
        );
    }

    #[test]
    fn strip_stop_asks_first() {
        let mut s = State::new(CMDS, &[]);
        with_agents(&mut s, &[6]);
        s.apply(key(KeyCode::Down));
        assert_eq!(s.apply(key(KeyCode::Char('s'))), Action::Redraw);
        let (lines, ..) = s.frame(80, &View::default(), Colors::None);
        assert!(
            lines.iter().any(|l| l.contains("Stop #6? y stops it")),
            "{lines:?}"
        );
        // anything but y keeps it, and stays in the strip
        assert_eq!(s.apply(key(KeyCode::Char('n'))), Action::Redraw);
        assert_eq!(s.picked(), Some(6));
        s.apply(key(KeyCode::Char('s')));
        assert_eq!(
            s.apply(key(KeyCode::Char('y'))),
            Action::Submit("/stop 6".into())
        );
        assert_eq!(s.picked(), None);
    }

    #[test]
    fn a_piece_takes_its_shorter_forms_before_others_go() {
        let s = State::new(CMDS, &[]);
        let strip = format!(
            "#6 search ◐ 3 calls → #7 answer · queued{SHORTER}#6 search ◐ → #7 answer ·{SHORTER}#6◐ → #7·"
        );
        let view = View {
            status: vec![
                ("Actions SUPERVISED".into(), Tint::Teal, 0),
                (strip, Tint::Plain, 0),
                ("Routing AUTO".into(), Tint::Plain, 0),
                ("$0.0030".into(), Tint::Dim, 2),
                ("/ for commands".into(), Tint::Dim, 4),
            ],
            ..Default::default()
        };
        let line = |w: usize| s.frame(w, &view, Colors::None).0[3].clone();
        assert_eq!(
            line(120),
            "  Actions SUPERVISED · #6 search ◐ 3 calls → #7 answer · queued · Routing AUTO · $0.0030 · / for commands"
        );
        // a hint goes before the strip shrinks
        assert_eq!(
            line(105),
            "  Actions SUPERVISED · #6 search ◐ 3 calls → #7 answer · queued · Routing AUTO · $0.0030"
        );
        assert_eq!(
            line(80),
            "  Actions SUPERVISED · #6 search ◐ → #7 answer · · Routing AUTO · $0.0030"
        );
        assert_eq!(
            line(60),
            "  Actions SUPERVISED · #6◐ → #7· · Routing AUTO · $0.0030"
        );
        // only then does a piece go; the strip stays, wrapping if it must
        assert_eq!(line(49), "  Actions SUPERVISED · #6◐ → #7· · Routing AUTO");
        let lines = s.frame(40, &view, Colors::None).0;
        assert_eq!(lines[3], "  Actions SUPERVISED · #6◐ → #7·");
        assert_eq!(lines[4], "  Routing AUTO");
    }
}
