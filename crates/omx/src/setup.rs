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

#[derive(Debug, PartialEq)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    /// For menus: "OpenAI", "Claude".
    pub short: &'static str,
    pub env_key: &'static str,
    /// Where to create an API key.
    pub key_url: &'static str,
    /// conductor, simple, complex: cheap models for the first two and the
    /// provider's strongest for Complex.
    pub models: [&'static str; 3],
}

/// Claude is last: it is never picked on its own (see [`CLAUDE_TERMS_NOTE`]).
pub const PRESETS: &[Preset] = &[
    Preset {
        id: "openai",
        label: "OpenAI",
        short: "OpenAI",
        env_key: "OPENAI_API_KEY",
        key_url: "https://platform.openai.com/api-keys",
        models: ["openai/gpt-5-nano", "openai/gpt-5-mini", "openai/gpt-5.6"],
    },
    Preset {
        id: "gemini",
        label: "Google Gemini",
        short: "Gemini",
        env_key: "GEMINI_API_KEY",
        key_url: "https://aistudio.google.com/apikey",
        models: [
            "gemini/gemini-3.6-flash",
            "gemini/gemini-3.6-flash",
            "gemini/gemini-3.1-pro-preview",
        ],
    },
    Preset {
        id: "deepseek",
        label: "DeepSeek",
        short: "DeepSeek",
        env_key: "DEEPSEEK_API_KEY",
        key_url: "https://platform.deepseek.com/api_keys",
        models: [
            "deepseek/deepseek-chat",
            "deepseek/deepseek-chat",
            "deepseek/deepseek-v4-pro",
        ],
    },
    Preset {
        id: "anthropic",
        label: "Anthropic (Claude)",
        short: "Claude",
        env_key: "ANTHROPIC_API_KEY",
        key_url: "https://console.anthropic.com/settings/keys",
        models: [
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-opus-5-5",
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
    set_models(
        config,
        &models.clone().map(|id| crate::wizard::Pick {
            id,
            env_key: env_key.to_string(),
        }),
    );
}

/// Set routing to the three picks, each with its own key variable (a model
/// that already names its own key keeps it).
pub fn set_models(config: &mut Config, picks: &[crate::wizard::Pick; 3]) {
    for (role, pick) in ["conductor", "simple", "complex"].into_iter().zip(picks) {
        if config.routing.primary(role) != Some(&pick.id) {
            config.groups.remove(role);
            if role == "complex" {
                config.settings.pair.clear();
            }
        }
        register_model(config, pick);
    }
    config.routing.conductor = picks[0].id.clone();
    config.routing.simple = picks[1].id.clone();
    config.routing.complex = picks[2].id.clone();
}

pub fn register_model(config: &mut Config, pick: &crate::wizard::Pick) {
    if pick.id != "off" {
        let entry = config.models.entry(pick.id.clone()).or_default();
        if entry.env_key.is_empty() {
            entry.env_key = pick.env_key.clone();
        }
    }
}

pub fn has_key(app: &App, env_key: &str) -> bool {
    app.loaded
        .secrets
        .get(env_key)
        .is_some_and(|v| !v.is_empty())
        || std::env::var_os(env_key).is_some_and(|v| !v.is_empty())
}

pub fn save(app: &App) -> Result<()> {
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
    if crate::wizard::available() {
        println!("  ✓ Signed in to {} with {}.", pr.label, pr.env_key);
        crate::wizard::print_router(app, &app.loaded.config);
    } else {
        println!(
            "Set up omx with {} ({}). Change it any time with `omx init`.",
            pr.label, pr.env_key
        );
    }
    Ok(())
}

/// Make sure routing is set up, doing it now if needed. Ok(true) when
/// something was set up.
pub fn ensure_setup(app: &mut App) -> Result<bool> {
    if app.retired_chatgpt_routing {
        bail!(omx_core::config::CHATGPT_LOGIN_REMOVED);
    }
    if routing_ready(&app.loaded.config) {
        return Ok(false);
    }
    let tty = crate::wizard::available();
    if tty {
        crate::banner::print(crate::banner::Colors::detect());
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
                    "{}Copied your Optimux setup from {} ({} items; nothing there was changed).",
                    if tty { "  ✓ " } else { "" },
                    src.display(),
                    report.copied.len()
                );
                if routing_ready(&app.loaded.config) {
                    if tty {
                        crate::wizard::print_router(app, &app.loaded.config);
                    }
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
    let claude = preset("anthropic");
    if has_key(app, claude.env_key) {
        println!("Found {} and no other provider key.", claude.env_key);
        println!("{CLAUDE_TERMS_NOTE}");
        let yes = if tty {
            dialoguer::Confirm::with_theme(&dialoguer::theme::ColorfulTheme::default())
                .with_prompt("Use your Claude key?")
                .default(false)
                .interact()
                .map_err(|e| {
                    let _ = console::Term::stderr().show_cursor();
                    anyhow::anyhow!("setup cancelled: {e}")
                })?
        } else {
            Prompter::new().yes("Use it")?
        };
        if yes {
            use_preset(app, claude)?;
            return Ok(true);
        }
    }

    // 3. Nothing usable: guided setup at a terminal.
    if tty {
        crate::wizard::run(app)?;
        return Ok(true);
    }
    // ...or one question when input is scripted.
    let mut p = Prompter::new();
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
