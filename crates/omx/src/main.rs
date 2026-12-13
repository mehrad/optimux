//! `omx`: a terminal coding agent that routes each request to a cheap or a
//! strong model. No server: everything runs in this process.

mod agents;
mod app;
mod banner;
mod bench_cmd;
mod browse;
mod chat;
mod editor;
mod github_cmd;
mod hint;
mod init_cmd;
mod memory_cmd;
mod plot;
mod render;
mod report_cmd;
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
    /// Measure the Conductor: send labelled prompts and score its picks.
    Bench {
        /// A Conductor model to measure (repeat to compare several; default: the routing's).
        #[arg(long = "model", value_name = "MODEL")]
        models: Vec<String>,
        /// A suite of your own (TOML, the format of the bundled one).
        #[arg(long, value_name = "FILE")]
        suite: Option<PathBuf>,
        /// Ask about every prompt this many times.
        #[arg(long, default_value_t = 1)]
        repeat: usize,
        /// Calls at once.
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// Run without asking first (a run costs money).
        #[arg(long, short = 'y')]
        yes: bool,
        /// Don't keep the run for `omx report`.
        #[arg(long)]
        no_save: bool,
        /// Print the results as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Charts of routing, cost and savings, and benchmark runs.
    Report {
        /// Show only observed task quality.
        #[arg(long, conflicts_with = "bench")]
        quality: bool,
        /// Only the project of the current folder.
        #[arg(long)]
        project: bool,
        /// How many days back.
        #[arg(long, default_value_t = 30)]
        days: u32,
        /// Only the routing benchmark.
        #[arg(long)]
        bench: bool,
        /// Print the numbers as JSON.
        #[arg(long)]
        json: bool,
        /// How many of the most expensive requests to list.
        #[arg(long, default_value_t = omx_core::report::TOP_REQUESTS)]
        top: usize,
        /// Browse every request full-screen: what was asked, its cost and each call.
        #[arg(long, conflicts_with_all = ["json", "bench", "quality"])]
        browse: bool,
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
        Some(Cmd::Bench {
            models,
            suite,
            repeat,
            concurrency,
            yes,
            no_save,
            json,
        }) => {
            let opts = bench_cmd::Opts {
                models,
                suite,
                repeat,
                concurrency,
                json,
                yes,
                save: !no_save,
            };
            runtime()?.block_on(bench_cmd::run(&mut app, opts))
        }
        Some(Cmd::Report {
            project,
            days,
            browse: true,
            ..
        }) => browse::run(&app, project, days),
        Some(Cmd::Report {
            quality,
            project,
            days,
            bench,
            json,
            top,
            browse: false,
        }) => report_cmd::run(
            &app,
            &report_cmd::Opts {
                quality,
                project,
                days,
                bench,
                json,
                top,
            },
        ),
        Some(Cmd::Github(cmd)) => github_cmd::run(&mut app, cmd),
        None => runtime()?.block_on(chat::run(&mut app)),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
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
