//! The welcome banner: a rusty, teal-finned fish in color pixel art.
//!
//! Each text cell shows two pixels stacked, with the half-block characters
//! ▀ and ▄ (foreground for one pixel, background for the other). 24-bit
//! color where the terminal says it has it, the 256-color palette elsewhere,
//! and no art at all without color.

use std::io::IsTerminal;

/// 34 x 16 pixels; '.' is see-through. Legend in [`color`].
const FISH: [&str; 16] = [
    "...............tttt...............",
    ".............ttTTTTttt..........o.",
    ".t...........tTTTTTTTTtt..........",
    ".tt..........DDDDDDDDDDD.......o..",
    ".tTt......DDDRRRRRRRRRRRDDD......o",
    ".tTTtt..DDRRRrRRrRRRRRDRRRRDD.....",
    ".ttTTTtDRRrRRRRRRRRRRDRRRWWWRD....",
    "...tTTDRRRRRrRRrRRrRRDRRWWWKWRD...",
    "...tTTDRRrRRRRRRRRRRRDRRWWKKWRD...",
    "...tTTDRRRRRRRRRRRRRRRDRRWWWRMD...",
    ".ttTTTtDYYYYYYYYYYYYYYYPPYYRMD....",
    ".tTTTt..DYYYYYYYYYYYYYYYYYYRD.....",
    ".tTTt....DDDYYYYYYYYYYYYYDDD......",
    ".tTt........DDDDDDDDDDDDD.........",
    ".tt............tTTt...............",
    "................tttt..............",
];

fn color(c: u8) -> Option<(u8, u8, u8)> {
    Some(match c {
        b'R' => (199, 84, 38),   // rust body
        b'r' => (226, 120, 62),  // scale highlights
        b'D' => (120, 46, 22),   // dark rust outline
        b'Y' => (240, 168, 110), // belly
        b'T' => (32, 178, 160),  // teal fins
        b't' => (16, 120, 110),  // fin edges
        b'W' => (250, 250, 245), // eye
        b'K' => (25, 25, 35),    // pupil
        b'P' => (240, 120, 130), // blush
        b'M' => (90, 30, 20),    // smile
        b'o' => (150, 215, 235), // bubbles
        _ => return None,
    })
}

/// Rust, for the name.
pub const RUST: (u8, u8, u8) = (199, 84, 38);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colors {
    None,
    Ansi256,
    TrueColor,
}

impl Colors {
    /// What stdout can show.
    pub fn detect() -> Self {
        if !std::io::stdout().is_terminal() || std::env::var_os("NO_COLOR").is_some() {
            return Colors::None;
        }
        let colorterm = std::env::var("COLORTERM").unwrap_or_default();
        let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
        if matches!(colorterm.as_str(), "truecolor" | "24bit")
            || matches!(
                program.as_str(),
                "iTerm.app" | "WezTerm" | "vscode" | "ghostty" | "WarpTerminal"
            )
        {
            Colors::TrueColor
        } else {
            Colors::Ansi256
        }
    }

    fn code(self, fg: bool, (r, g, b): (u8, u8, u8)) -> String {
        let layer = if fg { 38 } else { 48 };
        match self {
            Colors::None => String::new(),
            Colors::TrueColor => format!("\x1b[{layer};2;{r};{g};{b}m"),
            Colors::Ansi256 => format!("\x1b[{layer};5;{}m", ansi256(r, g, b)),
        }
    }

    /// The code that sets the text color to `rgb` ("" without color).
    pub fn fg(self, rgb: (u8, u8, u8)) -> String {
        self.code(true, rgb)
    }

    /// `s` in bold color `rgb`.
    pub fn paint(self, rgb: (u8, u8, u8), s: &str) -> String {
        match self {
            Colors::None => s.to_string(),
            _ => format!("\x1b[1m{}{s}\x1b[0m", self.code(true, rgb)),
        }
    }
}

/// The nearest color of the 256-color palette (its 6x6x6 cube and grays;
/// the cube's steps are 0, 95, 135, 175, 215 and 255, not even).
fn ansi256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let rgb_of = |n: u8| -> (i32, i32, i32) {
        if n >= 232 {
            let v = 8 + (n as i32 - 232) * 10;
            (v, v, v)
        } else {
            let n = n as usize - 16;
            (LEVELS[n / 36], LEVELS[(n / 6) % 6], LEVELS[n % 6])
        }
    };
    let (r, g, b) = (r as i32, g as i32, b as i32);
    (16..=255u8)
        .min_by_key(|&n| {
            let (x, y, z) = rgb_of(n);
            // weighted for how eyes see red, green and blue
            3 * (x - r).pow(2) + 4 * (y - g).pow(2) + 2 * (z - b).pow(2)
        })
        .expect("a palette")
}

/// The fish as terminal lines (empty without color).
pub fn fish(colors: Colors) -> Vec<String> {
    if colors == Colors::None {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for pair in FISH.chunks(2) {
        let (top, bottom) = (pair[0].as_bytes(), pair[1].as_bytes());
        let mut line = String::from("  ");
        for x in 0..top.len() {
            match (color(top[x]), color(bottom[x])) {
                (None, None) => line.push(' '),
                (Some(t), None) => {
                    line.push_str(&colors.code(true, t));
                    line.push('▀');
                    line.push_str("\x1b[0m");
                }
                (None, Some(b)) => {
                    line.push_str(&colors.code(true, b));
                    line.push('▄');
                    line.push_str("\x1b[0m");
                }
                (Some(t), Some(b)) => {
                    line.push_str(&colors.code(true, t));
                    line.push_str(&colors.code(false, b));
                    line.push('▀');
                    line.push_str("\x1b[0m");
                }
            }
        }
        lines.push(line.trim_end().to_string());
    }
    lines
}

/// The fish, then omx's name and what it does.
pub fn print(colors: Colors) {
    println!();
    for l in fish(colors) {
        println!("{l}");
    }
    println!(
        "\n  {} {}  ·  a coding agent that routes each request to a cheap or a strong model\n",
        colors.paint(RUST, "omx"),
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_is_even_and_every_pixel_has_a_color() {
        assert_eq!(FISH.len() % 2, 0);
        for row in FISH {
            assert_eq!(row.len(), FISH[0].len(), "{row}");
            for c in row.bytes() {
                assert!(c == b'.' || color(c).is_some(), "{}", c as char);
            }
        }
    }

    #[test]
    fn fish_lines() {
        assert!(fish(Colors::None).is_empty());
        let t = fish(Colors::TrueColor);
        assert_eq!(t.len(), 8);
        assert!(t[3].contains("\x1b[38;2;199;84;38m"));
        assert!(t.iter().all(|l| l.ends_with("\x1b[0m")));
        let a = fish(Colors::Ansi256);
        assert!(a[3].contains("\x1b[38;5;"));
        assert_eq!(ansi256(0, 0, 0), 16);
        assert_eq!(ansi256(255, 255, 255), 231);
    }
}
