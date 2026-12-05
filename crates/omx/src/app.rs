//! What every command needs: the omx home, config, keys, database and the
//! project of the current folder.

use anyhow::{Context, Result};
use omx_core::config::Loaded;
use omx_core::paths::Paths;
use omx_core::project::Project;
use omx_core::store::Store;

pub struct App {
    #[allow(dead_code)] // read by the chat (step 7)
    pub loaded: Loaded,
    pub store: Store,
    pub project: Project,
}

impl App {
    pub fn open() -> Result<Self> {
        let paths = Paths::default_home();
        let loaded = Loaded::load(paths.clone())?;
        let store = Store::open(&paths.db())
            .with_context(|| format!("opening {}", paths.db().display()))?;
        let cwd = std::env::current_dir().context("reading the current folder")?;
        Ok(App {
            loaded,
            store,
            project: Project::detect(&cwd),
        })
    }
}

/// A date and time for people, in local time.
pub fn when(ts: f64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}
