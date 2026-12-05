//! `omx memory show|edit|undo|history|export|import`.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use omx_core::memory::{self, Scope, Source, Target, WriteInfo};

use crate::app::{App, when};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Kind {
    Personal,
    Professional,
    Project,
}

impl From<Kind> for Scope {
    fn from(k: Kind) -> Scope {
        match k {
            Kind::Personal => Scope::Personal,
            Kind::Professional => Scope::Professional,
            Kind::Project => Scope::Project,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum MemoryCmd {
    /// Print memory (all of it, or one kind).
    Show { kind: Option<Kind> },
    /// Edit memory in $VISUAL / $EDITOR (default: this project's).
    Edit {
        #[arg(default_value = "project")]
        kind: Kind,
    },
    /// Undo a change: the newest one, or the one with this number (see `history`).
    Undo { id: Option<i64> },
    /// List recent changes to the global memory and this project's.
    History {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Write all memory to a Markdown file (or stdout).
    Export {
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
    /// Read memory from a file made by `omx memory export`.
    Import { file: std::path::PathBuf },
}

pub fn run(app: &mut App, cmd: MemoryCmd) -> Result<()> {
    let project = app.project.key.clone();
    match cmd {
        MemoryCmd::Show { kind } => {
            let kinds: Vec<Scope> = match kind {
                Some(k) => vec![k.into()],
                None => Scope::ALL.to_vec(),
            };
            for (i, scope) in kinds.into_iter().enumerate() {
                let t = Target::of(scope, Some(&project))?;
                if i > 0 {
                    println!();
                }
                let title = match scope {
                    Scope::Project => {
                        format!("project memory: {} ({})", app.project.name, app.project.key)
                    }
                    s => format!("{} memory", s.as_str()),
                };
                println!("── {title} ──");
                print!("{}", ensure_newline(&memory::read(&app.store, &t)?));
            }
        }
        MemoryCmd::Edit { kind } => {
            let scope: Scope = kind.into();
            let t = Target::of(scope, Some(&project))?;
            let before = memory::read(&app.store, &t)?;
            let after = edit_in_editor(&before, scope.as_str())?;
            match memory::write(
                &mut app.store,
                &t,
                &after.text,
                Source::User,
                &WriteInfo {
                    summary: "Edited with omx memory edit",
                    ..Default::default()
                },
                true,
            ) {
                Ok(Some(id)) => {
                    after.discard();
                    println!(
                        "Saved {} memory (change #{id}; `omx memory undo` puts the old text back).",
                        scope.as_str()
                    );
                }
                Ok(None) => {
                    after.discard();
                    println!("No changes.");
                }
                Err(e) => {
                    let kept = after.keep()?;
                    bail!("{e}\nNothing was saved; your text is in {}", kept.display());
                }
            }
        }
        MemoryCmd::Undo { id } => {
            let (v, new) = match id {
                Some(id) => memory::undo(&mut app.store, id)?,
                None => memory::undo_last(&mut app.store, Some(&project))?,
            };
            match new {
                Some(n) => println!(
                    "Undid change #{} to {} memory (recorded as #{n}).",
                    v.id,
                    describe(&v)
                ),
                None => println!(
                    "{} memory already holds the text from before change #{}.",
                    describe(&v),
                    v.id
                ),
            }
        }
        MemoryCmd::History { limit } => {
            let list = memory::versions(&app.store, Some(&project), limit)?;
            if list.is_empty() {
                println!("No memory changes yet.");
            }
            for v in list {
                let delta = v.after.chars().count() as i64 - v.before.chars().count() as i64;
                let summary = if v.summary.is_empty() {
                    String::new()
                } else {
                    format!("  {}", v.summary)
                };
                println!(
                    "#{:<5} {}  {:<22} {:<8} {:+} chars{summary}",
                    v.id,
                    when(v.ts),
                    describe(&v),
                    v.source.as_str(),
                    delta
                );
            }
        }
        MemoryCmd::Export { output } => {
            let text = memory::export(&app.store)?;
            match output {
                Some(path) => {
                    std::fs::write(&path, &text)
                        .with_context(|| format!("writing {}", path.display()))?;
                    println!("Wrote {}", path.display());
                }
                None => std::io::stdout().write_all(text.as_bytes())?,
            }
        }
        MemoryCmd::Import { file } => {
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let n = memory::import(&mut app.store, &text)?;
            println!("Imported: {n} memory text(s) changed.");
        }
    }
    Ok(())
}

fn describe(v: &memory::Version) -> String {
    match v.scope {
        Scope::Project => format!(
            "project {}",
            Path::new(&v.project)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        ),
        s => s.as_str().to_string(),
    }
}

fn ensure_newline(s: &str) -> String {
    if s.ends_with('\n') {
        s.to_string()
    } else {
        format!("{s}\n")
    }
}

/// The text after editing, in a temporary file kept only if saving fails.
struct Edited {
    text: String,
    file: tempfile::NamedTempFile,
}

impl Edited {
    fn discard(self) {}

    fn keep(self) -> Result<std::path::PathBuf> {
        let (_, path) = self.file.keep().context("keeping the edited text")?;
        Ok(path)
    }
}

/// Open `text` in the user's editor ($VISUAL, $EDITOR, else vi), run through
/// the shell like git does, so `EDITOR="code --wait"` works.
fn edit_in_editor(text: &str, what: &str) -> Result<Edited> {
    let mut file = tempfile::Builder::new()
        .prefix(&format!("omx-{what}-"))
        .suffix(".md")
        .tempfile()?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "vi".into());
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg("sh")
        .arg(file.path())
        .status()
        .with_context(|| format!("starting the editor ({editor})"))?;
    if !status.success() {
        bail!("the editor ({editor}) exited with {status}; nothing was saved");
    }
    let text = std::fs::read_to_string(file.path())?;
    Ok(Edited { text, file })
}
