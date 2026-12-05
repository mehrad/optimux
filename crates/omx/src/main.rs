//! `omx`: a terminal coding agent that routes each request to a cheap or a
//! strong model. No server: everything runs in this process.

mod app;
mod memory_cmd;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "omx",
    version,
    about = "Terminal coding agent with cheap/strong model routing"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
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
        Some(Cmd::Memory(cmd)) => memory_cmd::run(&mut app, cmd),
        None => {
            println!("The chat comes in a later step. Try `omx memory show`.");
            Ok(())
        }
    }
}
