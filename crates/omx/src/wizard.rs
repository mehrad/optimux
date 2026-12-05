//! The guided router setup, for a person at a terminal: pick a model for each
//! role (Conductor, Simple, Complex) from arrow-key menus, and sign in to each
//! provider the first time it is picked (open its key page, paste the key,
//! check it with one free call).
//!
//! Used by the first run and by `omx init` when stdin and stdout are a
//! terminal; scripted input gets the line prompts in `setup` instead.

use std::collections::BTreeMap;
use std::io::IsTerminal;

use anyhow::{Result, anyhow, bail};
use console::{Style, style};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Input, Password, Select};
use omx_core::config::validate_env_key;
use omx_core::keycheck::{self, KeyCheck};
use omx_core::pricing;

use crate::app::App;
use crate::setup::{self, CLAUDE_TERMS_NOTE, PRESETS, Preset};

/// True when a person can answer menus.
pub fn available() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

struct Role {
    name: &'static str,
    what: &'static str,
}

const ROLES: [Role; 3] = [
    Role {
        name: "Conductor",
        what: "sorts each request into simple or complex",
    },
    Role {
        name: "Simple",
        what: "the cheap model that does most of the work",
    },
    Role {
        name: "Complex",
        what: "the strong model for hard tasks",
    },
];

/// One line of a role's menu.
#[derive(Debug, Clone, PartialEq)]
enum Choice {
    Model {
        preset: &'static Preset,
        id: &'static str,
    },
    Off,
    Other,
}

/// What the person picked for a role: the model id and the variable that
/// holds its key ("" for "off").
#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub id: String,
    pub env_key: String,
}

fn theme() -> ColorfulTheme {
    let teal = Style::new().color256(37);
    ColorfulTheme {
        prompt_prefix: style("  ?".to_string()).for_stderr().color256(37),
        success_prefix: style("  ✓".to_string()).for_stderr().color256(37),
        error_prefix: style("  ✗".to_string()).for_stderr().red(),
        active_item_prefix: style("  ❯".to_string()).for_stderr().color256(37),
        inactive_item_prefix: style("   ".to_string()).for_stderr(),
        active_item_style: teal.for_stderr().bold(),
        values_style: Style::new().for_stderr().color256(37),
        ..ColorfulTheme::default()
    }
}

/// Map a menu error to a clean exit (and bring the cursor back after Ctrl-C).
fn ui<T>(r: dialoguer::Result<T>) -> Result<T> {
    r.map_err(|e| {
        let _ = console::Term::stderr().show_cursor();
        match e {
            dialoguer::Error::IO(io) if io.kind() == std::io::ErrorKind::Interrupted => {
                anyhow!("setup cancelled; run `omx` or `omx init` to start again")
            }
            other => anyhow!("setup: {other}"),
        }
    })
}

/// Run an async check from this sync code, inside or outside a runtime.
fn block<F: std::future::Future>(f: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => tokio::task::block_in_place(|| h.block_on(f)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(f),
    }
}

/// "$0.05 in · $0.40 out per 1M tokens", or a note when the price isn't known.
fn price(app: &App, id: &str) -> String {
    match pricing::prices_for(&app.loaded.config, id).1 {
        Some(p) => format!(
            "${} in · ${} out per 1M tokens",
            money(p.input * 1e6),
            money(p.output * 1e6)
        ),
        None => "price not listed".into(),
    }
}

fn money(v: f64) -> String {
    // cents, and a third decimal only when it matters ($0.075)
    let three = format!("{v:.3}");
    if three.ends_with('0') {
        format!("{v:.2}")
    } else {
        three
    }
}

fn short_model(id: &str) -> &str {
    id.split_once('/').map(|(_, m)| m).unwrap_or(id)
}

/// The menu for role `r`: each provider's model for it, "off" for the
/// Conductor, and "another model".
fn choices(r: usize) -> Vec<Choice> {
    let mut v = Vec::new();
    for pr in PRESETS {
        v.push(Choice::Model {
            preset: pr,
            id: pr.models[r],
        });
    }
    if r == 0 {
        v.push(Choice::Off);
    }
    v.push(Choice::Other);
    v
}

fn signed_in(app: &App, env_key: &str, this_run: &BTreeMap<String, String>) -> bool {
    this_run.contains_key(env_key) || setup::has_key(app, env_key)
}

fn labels(app: &App, list: &[Choice], this_run: &BTreeMap<String, String>) -> Vec<String> {
    let dim = Style::new().for_stderr().dim();
    let ok = Style::new().for_stderr().color256(37);
    let width = list
        .iter()
        .map(|c| match c {
            Choice::Model { preset, id } => preset.short.len() + 3 + short_model(id).len(),
            _ => 0,
        })
        .max()
        .unwrap_or(0);
    list.iter()
        .map(|c| match c {
            Choice::Model { preset, id } => {
                let name = format!("{} · {}", preset.short, short_model(id));
                let mark = if signed_in(app, preset.env_key, this_run) {
                    format!("  {}", ok.apply_to("✓ signed in"))
                } else {
                    String::new()
                };
                format!(
                    "{name:<width$}   {}{mark}",
                    dim.apply_to(price(app, id)),
                    width = width + 1
                )
            }
            Choice::Off => format!(
                "Off {}",
                dim.apply_to("(no Conductor: every request goes to Simple)")
            ),
            Choice::Other => format!(
                "Another model {}",
                dim.apply_to("(type its id, e.g. openrouter/… or ollama/…)")
            ),
        })
        .collect()
}

/// Where the cursor starts: the current model, else a model whose provider
/// is signed in, else the first.
fn start_at(
    app: &App,
    list: &[Choice],
    current: &str,
    this_run: &BTreeMap<String, String>,
) -> usize {
    let by_current = list.iter().position(|c| match c {
        Choice::Model { id, .. } => *id == current,
        Choice::Off => current == "off",
        Choice::Other => false,
    });
    by_current
        .or_else(|| {
            list.iter().position(|c| match c {
                Choice::Model { preset, .. } => signed_in(app, preset.env_key, this_run),
                _ => false,
            })
        })
        .unwrap_or(0)
}

fn dots(step: usize) -> String {
    (0..3)
        .map(|i| if i <= step { "●" } else { "○" })
        .collect::<Vec<_>>()
        .join("")
}

/// False over SSH, on Linux without a display, and with OMX_NO_BROWSER set.
fn can_open_browser() -> bool {
    if std::env::var_os("OMX_NO_BROWSER").is_some() || std::env::var_os("SSH_CONNECTION").is_some()
    {
        return false;
    }
    cfg!(target_os = "macos")
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn open_in_browser(url: &str) -> bool {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(cmd)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Sign in to a provider: its key page, the key, a live check. Ok(None)
/// when the person goes back to the menu.
fn sign_in(label: &str, provider: &str, env_key: &str, key_url: &str) -> Result<Option<String>> {
    let t = theme();
    let teal = Style::new().color256(37).bold();
    let dim = Style::new().dim();
    println!("\n  {}", teal.apply_to(format!("Sign in to {label}")));
    if provider == "anthropic" {
        println!("  {}", dim.apply_to(CLAUDE_TERMS_NOTE));
    }
    if !key_url.is_empty() {
        println!("  Create an API key at {}", style(key_url).underlined());
        let open = can_open_browser()
            && ui(Confirm::with_theme(&t)
                .with_prompt("Open that page in your browser?")
                .default(true)
                .interact())?;
        if open && !open_in_browser(key_url) {
            println!(
                "  {}",
                dim.apply_to("Couldn't open a browser; open the link above.")
            );
        }
    }
    loop {
        let key = ui(Password::with_theme(&t)
            .with_prompt(format!("Paste your {env_key} (Enter to go back)"))
            .allow_empty_password(true)
            .report(false)
            .interact())?;
        let key = key.trim().to_string();
        if key.is_empty() {
            println!("  {}", dim.apply_to("No key: back to the menu."));
            return Ok(None);
        }
        if !keycheck::can_check(provider) {
            println!(
                "  {} Saved. omx can't check {label} keys before the first chat.",
                style("•").dim()
            );
            return Ok(Some(key));
        }
        eprint!("  {}", dim.apply_to("Checking the key with one free call…"));
        let result = block(keycheck::check(provider, &key, None));
        eprint!("\r\x1b[2K");
        match result {
            KeyCheck::Works => {
                println!("  {} {label} accepted the key.", teal.apply_to("✓"));
                return Ok(Some(key));
            }
            KeyCheck::Refused(why) => {
                println!("  {} {why} Try another key.", style("✗").red().bold());
            }
            KeyCheck::Unsure(why) => {
                println!(
                    "  {} Couldn't check the key: {why}",
                    style("!").yellow().bold()
                );
                if ui(Confirm::with_theme(&t)
                    .with_prompt("Save it anyway?")
                    .default(true)
                    .interact())?
                {
                    return Ok(Some(key));
                }
            }
        }
    }
}

/// "Another model": its id, the variable for its key, and its key.
fn other_model(app: &App, this_run: &mut BTreeMap<String, String>) -> Result<Option<Pick>> {
    let t = theme();
    let id: String = ui(Input::with_theme(&t)
        .with_prompt("Model id (provider/model, Enter to go back)")
        .allow_empty(true)
        .validate_with(|s: &String| -> Result<(), &str> {
            if s.is_empty() || s.contains('/') {
                Ok(())
            } else {
                Err("Use provider/model, e.g. openrouter/qwen/qwen3-coder")
            }
        })
        .interact_text())?;
    let id = id.trim().to_string();
    if id.is_empty() {
        return Ok(None);
    }
    let provider = id.split('/').next().unwrap_or("");
    if let Some(pr) = PRESETS.iter().find(|p| p.id == provider) {
        return Ok(Some(Pick {
            id,
            env_key: pr.env_key.to_string(),
        }));
    }
    if provider == "ollama" {
        return Ok(Some(Pick {
            id,
            env_key: String::new(),
        }));
    }
    let suggested = format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"));
    let env_key: String = ui(Input::with_theme(&t)
        .with_prompt("Variable that holds its key")
        .default(suggested)
        .validate_with(|s: &String| validate_env_key(s).map_err(|e| e.to_string()))
        .interact_text())?;
    if !signed_in(app, &env_key, this_run) {
        match sign_in(provider, provider, &env_key, "")? {
            Some(key) => {
                this_run.insert(env_key.clone(), key);
            }
            None => return Ok(None),
        }
    }
    Ok(Some(Pick { id, env_key }))
}

/// Ask for a price the list doesn't know, so costs and savings show.
fn ask_price(app: &mut App, id: &str) -> Result<()> {
    if pricing::prices_for(&app.loaded.config, id).1.is_some() {
        return Ok(());
    }
    let t = theme();
    println!(
        "  {}",
        Style::new().dim().apply_to(format!(
            "omx has no price for {id}. Enter it to see costs and savings (Enter skips)."
        ))
    );
    let input: String = ui(Input::with_theme(&t)
        .with_prompt("Input USD per 1M tokens")
        .allow_empty(true)
        .interact_text())?;
    let output: String = ui(Input::with_theme(&t)
        .with_prompt("Output USD per 1M tokens")
        .allow_empty(true)
        .interact_text())?;
    if let (Ok(i), Ok(o)) = (input.trim().parse::<f64>(), output.trim().parse::<f64>()) {
        let m = app.loaded.config.models.entry(id.to_string()).or_default();
        m.input_cost_per_mtok = Some(i);
        m.output_cost_per_mtok = Some(o);
    }
    Ok(())
}

/// "Your router": each role's model and price, and where it was saved.
pub fn print_router(app: &App) {
    let teal = Style::new().color256(37).bold();
    let dim = Style::new().dim();
    let r = &app.loaded.config.routing;
    let picks = [r.conductor.clone(), r.simple.clone(), r.complex.clone()];
    println!("\n  {}", teal.apply_to("Your router"));
    let width = picks.iter().map(|p| p.len()).max().unwrap_or(0);
    for (role, id) in ROLES.iter().zip(&picks) {
        let price = if id == "off" {
            String::new()
        } else {
            price(app, id)
        };
        println!(
            "    {:<10} {:<width$}   {}",
            role.name,
            id,
            dim.apply_to(price)
        );
    }
    println!(
        "  {}\n",
        dim.apply_to(format!(
            "Saved to {}. Change it any time with `omx init`.",
            app.loaded.paths.home.display()
        ))
    );
}

/// While the wizard runs, Ctrl-C brings the cursor back (menus hide it)
/// and exits; the default comes back afterwards.
struct CtrlC;

extern "C" fn on_ctrl_c(_: libc::c_int) {
    const MSG: &[u8] = b"\x1b[?25h\nomx: setup cancelled; run `omx` or `omx init` to start again\n";
    // only async-signal-safe calls here
    unsafe {
        libc::write(2, MSG.as_ptr().cast(), MSG.len());
        libc::_exit(130);
    }
}

impl CtrlC {
    fn catch() -> Self {
        unsafe {
            libc::signal(libc::SIGINT, on_ctrl_c as *const () as libc::sighandler_t);
        }
        CtrlC
    }
}

impl Drop for CtrlC {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }
}

/// The whole guided setup. Saves config and keys at the end.
pub fn run(app: &mut App) -> Result<()> {
    let _ctrl_c = CtrlC::catch();
    let t = theme();
    let teal = Style::new().color256(37).bold();
    let dim = Style::new().dim();
    println!("\n  omx sends each request to one of three models:");
    for r in &ROLES {
        println!(
            "    {} {:<10} {}",
            teal.apply_to("●"),
            r.name,
            dim.apply_to(r.what)
        );
    }
    println!(
        "  {}",
        dim.apply_to(
            "Pick a model for each. The first time you pick a provider, omx helps you sign in."
        )
    );

    let current = {
        let r = &app.loaded.config.routing;
        [r.conductor.clone(), r.simple.clone(), r.complex.clone()]
    };
    let mut picks: [Option<Pick>; 3] = [None, None, None];
    let mut this_run: BTreeMap<String, String> = BTreeMap::new();
    let mut step = 0;
    while step < 3 {
        let role = &ROLES[step];
        println!(
            "\n  {}  {}  {}/3 {}: {}",
            teal.apply_to("Router setup"),
            teal.apply_to(dots(step)),
            step + 1,
            role.name,
            dim.apply_to(role.what)
        );
        let list = choices(step);
        let start = picks[step]
            .as_ref()
            .map(|p| p.id.as_str())
            .unwrap_or(&current[step])
            .to_string();
        let at = start_at(app, &list, &start, &this_run);
        let picked = ui(Select::with_theme(&t)
            .with_prompt(format!(
                "{} model {}",
                role.name,
                dim.apply_to("(↑↓ and Enter · Esc goes back)")
            ))
            .items(labels(app, &list, &this_run))
            .default(at)
            .report(false)
            .interact_opt())?;
        let Some(i) = picked else {
            if step == 0 {
                bail!("setup cancelled; run `omx` or `omx init` to start again");
            }
            step -= 1;
            continue;
        };
        let pick = match &list[i] {
            Choice::Off => Some(Pick {
                id: "off".into(),
                env_key: String::new(),
            }),
            Choice::Other => other_model(app, &mut this_run)?,
            Choice::Model { preset, id } => {
                if signed_in(app, preset.env_key, &this_run) {
                    Some(Pick {
                        id: id.to_string(),
                        env_key: preset.env_key.to_string(),
                    })
                } else {
                    match sign_in(preset.label, preset.id, preset.env_key, preset.key_url)? {
                        Some(key) => {
                            this_run.insert(preset.env_key.to_string(), key);
                            Some(Pick {
                                id: id.to_string(),
                                env_key: preset.env_key.to_string(),
                            })
                        }
                        None => None,
                    }
                }
            }
        };
        if let Some(p) = pick {
            if matches!(list[i], Choice::Other) && p.id != "off" {
                ask_price(app, &p.id)?;
            }
            println!("  {} {:<10} {}", teal.apply_to("✓"), role.name, p.id);
            picks[step] = Some(p);
            step += 1;
        }
    }

    let picks = picks.map(|p| p.expect("every role picked"));
    for (k, v) in &this_run {
        app.loaded.secrets.set(k, v)?;
    }
    setup::set_models(&mut app.loaded.config, &picks);
    setup::save(app)?;

    print_router(app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_reads_well() {
        assert_eq!(money(0.05), "0.05");
        assert_eq!(money(0.4), "0.40");
        assert_eq!(money(2.0), "2.00");
        assert_eq!(money(1.25), "1.25");
        assert_eq!(money(0.075), "0.075");
    }

    #[test]
    fn menus_have_every_provider_and_conductor_can_be_off() {
        let c = choices(0);
        assert_eq!(c.len(), PRESETS.len() + 2);
        assert!(c.contains(&Choice::Off));
        let s = choices(2);
        assert_eq!(s.len(), PRESETS.len() + 1);
        assert!(!s.contains(&Choice::Off));
        assert_eq!(s.last(), Some(&Choice::Other));
        assert_eq!(dots(0), "●○○");
        assert_eq!(dots(2), "●●●");
    }
}
