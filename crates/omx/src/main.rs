//! `omx`: a terminal coding agent that routes each request to a cheap or a
//! strong model. No server: everything runs in this process.

mod agents;
mod app;
mod banner;
mod chat;
mod editor;
mod github_cmd;
mod init_cmd;
mod memory_cmd;
mod render;
mod setup;
mod usage_cmd;
mod wizard;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "omx",
    version,
    about = "Terminal coding agent with cheap/strong model routing",
    long_about = "Terminal coding agent with cheap/strong model routing.\n\nRun `omx` in a project folder to chat. The first run sets omx up: it copies Optimux's setup if there is one, else uses a provider key from the environment, else asks for one. Run `omx init` to change the provider or models."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pick a provider, its key, and the Conductor, Simple and Complex models.
    Init,
    /// Copy memory, models, routing and keys from Optimux (~/.optimux) once.
    Import {
        /// Optimux's folder (default $OPTIMUX_HOME or ~/.optimux).
        #[arg(long)]
        from: Option<PathBuf>,
        /// Run again, copying only what omx doesn't have yet.
        #[arg(long)]
        force: bool,
    },
    /// Show calls, tokens, cost and savings.
    Usage {
        /// Only the project of the current folder.
        #[arg(long)]
        project: bool,
    },
    /// GitHub sign-in: status, login, logout.
    #[command(subcommand)]
    Github(github_cmd::GithubCmd),
    /// Show, edit, undo, export or import memory.
    #[command(subcommand)]
    Memory(memory_cmd::MemoryCmd),
}

fn main() {
    if let Err(e) = run() {
        eprintln!("omx: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let mut app = app::App::open()?;
    match cli.cmd {
        Some(Cmd::Init) => init_cmd::run(&mut app),
        Some(Cmd::Import { from, force }) => import(&mut app, from, force),
        Some(Cmd::Usage { project }) => usage_cmd::run(&app, project),
        Some(Cmd::Memory(cmd)) => memory_cmd::run(&mut app, cmd),
        Some(Cmd::Github(cmd)) => github_cmd::run(&mut app, cmd),
        None => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(chat::run(&mut app))
        }
    }
}

fn import(app: &mut app::App, from: Option<PathBuf>, force: bool) -> Result<()> {
    let src = from.unwrap_or_else(omx_core::paths::optimux_home);
    let loaded = &mut app.loaded;
    let report = omx_core::import::run(
        &src,
        &mut loaded.config,
        &mut loaded.secrets,
        &mut app.store,
        force,
    )?;
    loaded.config.save(&loaded.paths.config())?;
    loaded.secrets.save(&loaded.paths.secrets())?;
    println!(
        "Imported from {} (read only; nothing there was changed).",
        src.display()
    );
    for c in &report.copied {
        println!("  + {c}");
    }
    for s in &report.skipped {
        println!("  - {s}");
    }
    if report.copied.is_empty() {
        println!("Nothing new to copy.");
    }
    Ok(())
}
