//! What every command needs: the omx home, config, keys, database and the
//! project of the current folder.

use anyhow::{Context, Result};
use omx_core::config::{Config, Loaded};
use omx_core::paths::Paths;
use omx_core::project::Project;
use omx_core::store::Store;

pub struct App {
    pub loaded: Loaded,
    pub store: Store,
    pub project: Project,
    pub retired_chatgpt_routing: bool,
}

impl App {
    pub fn open() -> Result<Self> {
        let paths = Paths::default_home();
        let mut loaded = Loaded::load(paths.clone())?;
        let retired_chatgpt_routing = loaded.config.remove_retired_chatgpt_models();
        let store = Store::open(&paths.db())
            .with_context(|| format!("opening {}", paths.db().display()))?;
        // calls made before their model had a price get one now
        let _ = omx_core::usage::reprice(&store, &loaded.config);
        let cwd = std::env::current_dir().context("reading the current folder")?;
        Ok(App {
            loaded,
            store,
            project: Project::detect(&cwd),
            retired_chatgpt_routing,
        })
    }
}

impl App {
    /// The config with the project's `.omx/config.toml` applied, and what
    /// it tried to set that a project may not.
    pub fn effective_config(&self) -> Result<(Config, Vec<String>)> {
        Ok(self.loaded.config.with_project(&self.project.root)?)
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
