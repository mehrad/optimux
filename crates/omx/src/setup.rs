//! First-run setup: when `omx` starts with no routing, set it up without
//! sending people to `omx init`.
//!
//! In order:
//! 1. An Optimux home (`$OPTIMUX_HOME` or `~/.optimux`) that was never
//!    imported is imported (read only on Optimux's side).
//! 2. A key already in the environment or in secrets.env picks that
//!    provider's preset models, with no questions. A Claude key is never
//!    picked on its own: omx asks first (see [`CLAUDE_TERMS_NOTE`]).
//! 3. Nothing found: one question, the provider, then its key.
//!
//! `omx init` uses the same presets and prompts to change things later.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{Result, bail};
use omx_core::config::Config;

use crate::app::App;

pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub env_key: &'static str,
    /// conductor, simple, complex: cheap models for the first two and the
    /// provider's strongest for Complex.
    pub models: [&'static str; 3],
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "anthropic",
        label: "Anthropic (Claude)",
        env_key: "ANTHROPIC_API_KEY",
        models: [
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-opus-5-5",
        ],
    },
    Preset {
        id: "openai",
        label: "OpenAI",
        env_key: "OPENAI_API_KEY",
        models: ["openai/gpt-5-nano", "openai/gpt-5-mini", "openai/gpt-5.6"],
    },
    Preset {
        id: "gemini",
        label: "Google Gemini",
        env_key: "GEMINI_API_KEY",
        models: [
            "gemini/gemini-3.6-flash",
            "gemini/gemini-3.6-flash",
            "gemini/gemini-3.1-pro-preview",
        ],
    },
    Preset {
        id: "deepseek",
        label: "DeepSeek",
        env_key: "DEEPSEEK_API_KEY",
        models: [
            "deepseek/deepseek-chat",
            "deepseek/deepseek-chat",
            "deepseek/deepseek-v4-pro",
        ],
    },
];

/// Shown before a Claude key is used.
pub const CLAUDE_TERMS_NOTE: &str = "omx doesn't use a Claude key on its own. Before you do, check \
     that using it from a third-party tool like omx fits Anthropic's terms for your account.";

pub fn preset(id: &str) -> &'static Preset {
    PRESETS.iter().find(|p| p.id == id).expect("a known preset")
}

/// Line-by-line prompts on stdin, so setup can be scripted. A key is read
/// without echo when stdin is a terminal.
pub struct Prompter {
    lines: std::io::StdinLock<'static>,
    tty: bool,
}

impl Prompter {
    pub fn new() -> Self {
        Prompter {
            lines: std::io::stdin().lock(),
            tty: std::io::stdin().is_terminal(),
        }
    }

    pub fn ask(&mut self, prompt: &str, default: &str) -> Result<String> {
        if default.is_empty() {
            print!("{prompt}: ");
        } else {
            print!("{prompt} [{default}]: ");
        }
        std::io::stdout().flush()?;
        let mut s = String::new();
        if self.lines.read_line(&mut s)? == 0 {
            bail!("input ended before setup finished");
        }
        let s = s.trim();
        Ok(if s.is_empty() {
            default.to_string()
        } else {
            s.to_string()
        })
    }

    pub fn secret(&mut self, prompt: &str) -> Result<String> {
        if self.tty {
            return Ok(rpassword::prompt_password(format!("{prompt}: "))?
                .trim()
                .to_string());
        }
        self.ask(prompt, "")
    }

    pub fn yes(&mut self, prompt: &str) -> Result<bool> {
        let a = self.ask(&format!("{prompt} [y/N]"), "")?;
        Ok(matches!(a.to_lowercase().as_str(), "y" | "yes"))
    }
}

pub fn routing_ready(config: &Config) -> bool {
    let r = &config.routing;
    !(r.conductor.is_empty() || r.simple.is_empty() || r.complex.is_empty())
}

/// Set routing to `models` and tie each model to `env_key` (a model that
/// already names its own key keeps it).
pub fn apply_models(config: &mut Config, env_key: &str, models: &[String; 3]) {
    config.routing.conductor = models[0].clone();
    config.routing.simple = models[1].clone();
    config.routing.complex = models[2].clone();
    for id in models {
        if id == "off" {
            continue;
        }
        let entry = config.models.entry(id.clone()).or_default();
        if entry.env_key.is_empty() {
            entry.env_key = env_key.to_string();
        }
    }
}

fn has_key(app: &App, env_key: &str) -> bool {
    app.loaded
        .secrets
        .get(env_key)
        .is_some_and(|v| !v.is_empty())
        || std::env::var_os(env_key).is_some_and(|v| !v.is_empty())
}

fn save(app: &App) -> Result<()> {
    app.loaded.config.validate()?;
    app.loaded.config.save(&app.loaded.paths.config())?;
    app.loaded.secrets.save(&app.loaded.paths.secrets())?;
    Ok(())
}

fn use_preset(app: &mut App, pr: &Preset) -> Result<()> {
    apply_models(
        &mut app.loaded.config,
        pr.env_key,
        &pr.models.map(str::to_string),
    );
    save(app)?;
    println!(
        "Set up omx with {} ({}). Change it any time with `omx init`.",
        pr.label, pr.env_key
    );
    Ok(())
}

/// Make sure routing is set up, doing it now if needed. Ok(true) when
/// something was set up.
pub fn ensure_setup(app: &mut App) -> Result<bool> {
    if routing_ready(&app.loaded.config) {
        return Ok(false);
    }

    // 1. Optimux's settings, once.
    let src = omx_core::paths::optimux_home();
    if src.is_dir()
        && app
            .store
            .get_meta(omx_core::import::IMPORTED_META)?
            .is_none()
    {
        let loaded = &mut app.loaded;
        match omx_core::import::run(
            &src,
            &mut loaded.config,
            &mut loaded.secrets,
            &mut app.store,
            false,
        ) {
            Ok(report) => {
                save(app)?;
                println!(
                    "Copied your Optimux setup from {} ({} items; nothing there was changed).",
                    src.display(),
                    report.copied.len()
                );
                if routing_ready(&app.loaded.config) {
                    return Ok(true);
                }
            }
            Err(e) => println!("Couldn't copy Optimux's setup from {}: {e}", src.display()),
        }
    }

    // 2. A key that's already there. Claude only after asking.
    if let Some(pr) = PRESETS
        .iter()
        .find(|p| p.id != "anthropic" && has_key(app, p.env_key))
    {
        use_preset(app, pr)?;
        return Ok(true);
    }
    let mut p = Prompter::new();
    let claude = preset("anthropic");
    if has_key(app, claude.env_key) {
        println!("Found {} and no other provider key.", claude.env_key);
        println!("{CLAUDE_TERMS_NOTE}");
        if p.yes("Use it")? {
            use_preset(app, claude)?;
            return Ok(true);
        }
    }

    // 3. Nothing usable: the one question.
    println!("omx needs a model provider and its API key.");
    for (i, pr) in PRESETS.iter().enumerate() {
        println!("  {}. {}", i + 1, pr.label);
    }
    println!("  (Another provider or your own models: run `omx init`.)");
    let default = PRESETS
        .iter()
        .position(|pr| pr.id == "openai")
        .map(|i| (i + 1).to_string())
        .unwrap_or_default();
    let pr = loop {
        let pick = p.ask("Provider", &default).map_err(no_input)?;
        let found = pick
            .parse::<usize>()
            .ok()
            .and_then(|n| PRESETS.get(n.wrapping_sub(1)))
            .or_else(|| PRESETS.iter().find(|pr| pr.id == pick.to_lowercase()));
        match found {
            Some(pr) => break pr,
            None => println!("Pick 1 to {}.", PRESETS.len()),
        }
    };
    if pr.id == "anthropic" {
        println!("{CLAUDE_TERMS_NOTE}");
    }
    let key = loop {
        let key = p.secret(pr.env_key).map_err(no_input)?;
        if !key.is_empty() {
            break key;
        }
        println!("The key is needed to talk to {}.", pr.label);
    };
    app.loaded.secrets.set(pr.env_key, &key)?;
    use_preset(app, pr)?;
    Ok(true)
}

fn no_input(e: anyhow::Error) -> anyhow::Error {
    e.context("omx isn't set up: set a provider key such as OPENAI_API_KEY, or run `omx init`")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_valid_and_complex_is_priced_where_listed() {
        for pr in PRESETS {
            let mut c = Config::default();
            apply_models(&mut c, pr.env_key, &pr.models.map(str::to_string));
            assert!(routing_ready(&c));
            c.validate().unwrap();
        }
        for id in [
            "openai/gpt-5.6",
            "gemini/gemini-3.1-pro-preview",
            "deepseek/deepseek-v4-pro",
        ] {
            assert!(omx_core::pricing::listed(id).is_some(), "{id}");
        }
    }

    #[test]
    fn apply_keeps_a_models_own_key() {
        let mut c = Config::default();
        c.models.entry("x/y".into()).or_default().env_key = "MINE_API_KEY".into();
        apply_models(
            &mut c,
            "OTHER_API_KEY",
            &["off".into(), "x/y".into(), "x/z".into()],
        );
        assert_eq!(c.models["x/y"].env_key, "MINE_API_KEY");
        assert_eq!(c.models["x/z"].env_key, "OTHER_API_KEY");
        assert!(!c.models.contains_key("off"));
    }
}
