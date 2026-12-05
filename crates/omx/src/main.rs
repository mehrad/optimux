//! `omx`: terminal-first coding agent. Commands are added step by step.

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "omx",
    version,
    about = "Terminal coding agent with cheap/strong model routing"
)]
struct Cli {}

fn main() -> anyhow::Result<()> {
    let _cli = Cli::parse();
    let paths = omx_core::paths::Paths::default_home();
    let _store = omx_core::store::Store::open(&paths.db())?;
    Ok(())
}
