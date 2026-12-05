//! `omx init`: pick a provider and its key, then the Conductor, Simple and
//! Complex models. Writes ~/.omx/config.toml and ~/.omx/secrets.env (0600).
//!
//! Prompts read stdin, so it can be scripted; the key is read without echo
//! when stdin is a terminal.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{Result, bail};
use omx_core::config::validate_env_key;
use omx_core::pricing::{self, PriceSource};

use crate::app::App;

struct Preset {
    id: &'static str,
    label: &'static str,
    env_key: &'static str,
    /// conductor, simple, complex
    models: [&'static str; 3],
}

const PRESETS: &[Preset] = &[
    Preset {
        id: "anthropic",
        label: "Anthropic (Claude)",
        env_key: "ANTHROPIC_API_KEY",
        models: [
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-sonnet-5-5",
        ],
    },
    Preset {
        id: "openai",
        label: "OpenAI",
        env_key: "OPENAI_API_KEY",
        models: ["openai/gpt-5-nano", "openai/gpt-5-mini", "openai/gpt-5"],
    },
    Preset {
        id: "gemini",
        label: "Google Gemini",
        env_key: "GEMINI_API_KEY",
        models: [
            "gemini/gemini-3.6-flash",
            "gemini/gemini-3.6-flash",
            "gemini/gemini-3-pro-preview",
        ],
    },
    Preset {
        id: "deepseek",
        label: "DeepSeek",
        env_key: "DEEPSEEK_API_KEY",
        models: [
            "deepseek/deepseek-chat",
            "deepseek/deepseek-chat",
            "deepseek/deepseek-reasoner",
        ],
    },
];

struct Prompter {
    lines: std::io::StdinLock<'static>,
    tty: bool,
}

impl Prompter {
    fn new() -> Self {
        Prompter {
            lines: std::io::stdin().lock(),
            tty: std::io::stdin().is_terminal(),
        }
    }

    fn ask(&mut self, prompt: &str, default: &str) -> Result<String> {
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

    fn secret(&mut self, prompt: &str) -> Result<String> {
        if self.tty {
            return Ok(rpassword::prompt_password(format!("{prompt}: "))?
                .trim()
                .to_string());
        }
        self.ask(prompt, "")
    }
}

pub fn run(app: &mut App) -> Result<()> {
    let mut p = Prompter::new();
    let config = &mut app.loaded.config;
    println!("Set up omx: one provider and three models.");
    println!("  Conductor: a small model that sorts each request into simple or complex.");
    println!("  Simple: the cheap model that does most of the work.");
    println!("  Complex: the strong model for hard tasks (and the reference for savings).\n");
    for (i, pr) in PRESETS.iter().enumerate() {
        println!("  {}. {}", i + 1, pr.label);
    }
    println!(
        "  {}. Another provider (type the model ids)",
        PRESETS.len() + 1
    );
    let pick = p.ask("Provider", "1")?;
    let preset = pick
        .parse::<usize>()
        .ok()
        .and_then(|n| PRESETS.get(n.wrapping_sub(1)))
        .or_else(|| PRESETS.iter().find(|pr| pr.id == pick));

    let (env_key, defaults) = match preset {
        Some(pr) => (pr.env_key.to_string(), pr.models.map(str::to_string)),
        None => {
            let key = p.ask(
                "Name of the variable that holds the key (e.g. OPENROUTER_API_KEY)",
                "",
            )?;
            (key, [String::new(), String::new(), String::new()])
        }
    };
    validate_env_key(&env_key)?;
    let have = app.loaded.secrets.get(&env_key).is_some() || std::env::var_os(&env_key).is_some();
    let key = p.secret(&format!(
        "{env_key}{}",
        if have {
            " (Enter keeps the one you have)"
        } else {
            ""
        }
    ))?;
    if !key.is_empty() {
        app.loaded.secrets.set(&env_key, &key)?;
    } else if !have {
        println!("No key saved; set {env_key} in your shell or run `omx init` again.");
    }

    let conductor = p.ask(
        "Conductor model (or \"off\")",
        or(&config.routing.conductor, &defaults[0]),
    )?;
    let simple = p.ask("Simple model", or(&config.routing.simple, &defaults[1]))?;
    let complex = p.ask("Complex model", or(&config.routing.complex, &defaults[2]))?;
    if simple.is_empty() || complex.is_empty() || conductor.is_empty() {
        bail!("all three models are needed (the Conductor may be \"off\")");
    }
    config.routing.conductor = conductor.clone();
    config.routing.simple = simple.clone();
    config.routing.complex = complex.clone();
    for id in [&conductor, &simple, &complex] {
        if id == "off" {
            continue;
        }
        let entry = config.models.entry(id.clone()).or_default();
        if entry.env_key.is_empty() {
            entry.env_key = env_key.clone();
        }
    }
    // A model the price list doesn't know: ask for its prices, so costs and savings show
    for id in [&simple, &complex] {
        if let (PriceSource::Unknown, _) = pricing::prices_for(config, id) {
            println!("omx has no price for {id}. Enter it to see costs and savings (Enter skips).");
            let input = p.ask("  Input USD per million tokens", "")?;
            let output = p.ask("  Output USD per million tokens", "")?;
            if let (Ok(i), Ok(o)) = (input.parse::<f64>(), output.parse::<f64>()) {
                let m = config.models.get_mut(id.as_str()).expect("added above");
                m.input_cost_per_mtok = Some(i);
                m.output_cost_per_mtok = Some(o);
            }
        }
    }
    config.validate()?;
    config.save(&app.loaded.paths.config())?;
    app.loaded.secrets.save(&app.loaded.paths.secrets())?;
    println!(
        "\nSaved {} and {}. Run `omx` in a project to start.",
        app.loaded.paths.config().display(),
        app.loaded.paths.secrets().display()
    );
    Ok(())
}

fn or<'a>(current: &'a str, default: &'a str) -> &'a str {
    if current.is_empty() { default } else { current }
}
