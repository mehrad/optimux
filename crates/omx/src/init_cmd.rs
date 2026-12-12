//! `omx init`: pick a provider and its key, then the Conductor, Simple and
//! Complex models. Writes ~/.omx/config.toml and ~/.omx/secrets.env (0600).
//!
//! Prompts read stdin, so it can be scripted; the key is read without echo
//! when stdin is a terminal.

use anyhow::{Result, bail};
use omx_core::config::validate_env_key;
use omx_core::pricing::{self, PriceSource};

use crate::app::App;
use crate::setup::{CLAUDE_TERMS_NOTE, PRESETS, Prompter, apply_models};

pub fn run(app: &mut App) -> Result<()> {
    if app.retired_chatgpt_routing {
        println!(
            "ChatGPT subscription sign-in has been removed. Review your saved routing and choose replacement models."
        );
    }
    if crate::wizard::available() {
        crate::banner::print(crate::banner::Colors::detect());
        return crate::wizard::run(app);
    }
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
        Some(pr) => {
            if pr.id == "anthropic" {
                println!("{CLAUDE_TERMS_NOTE}");
            }
            (pr.env_key.to_string(), pr.models.map(str::to_string))
        }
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
    if [&conductor, &simple, &complex]
        .into_iter()
        .any(|id| omx_core::config::is_retired_chatgpt_model(id))
    {
        bail!(omx_core::config::CHATGPT_LOGIN_REMOVED);
    }
    apply_models(
        config,
        &env_key,
        &[conductor, simple.clone(), complex.clone()],
    );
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
