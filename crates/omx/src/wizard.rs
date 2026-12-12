//! The guided router setup, for a person at a terminal: pick a model for each
//! role (Conductor, Simple, Complex) from arrow-key menus, and sign in to each
//! provider the first time it is picked (open its key page, paste the key,
//! check it with one free call).
//!
//! Used by the first run and by `omx init` when stdin and stdout are a
//! terminal; scripted input gets the line prompts in `setup` instead.

use std::collections::BTreeMap;
use std::io::IsTerminal;

use anyhow::{Context, Result, anyhow, bail};
use console::{Style, style};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Input, Password, Select};
use omx_core::config::{Config, ModelGroup, validate_env_key};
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
    Codex,
    Local,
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
    if pricing::is_subscription(id) {
        return "ChatGPT plan allowance".into();
    }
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
    if r == 2 {
        v.push(Choice::Codex);
    }
    v.push(Choice::Local);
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
            Choice::Codex => {
                if crate::codex::executable().is_some() {
                    "Sign in with ChatGPT via Codex · uses your plan allowance".into()
                } else {
                    "Sign in with ChatGPT via Codex · CLI unavailable".into()
                }
            }
            Choice::Local => "Local Ollama · no API key".into(),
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
        Choice::Codex => current.starts_with("codex/"),
        Choice::Local => current.starts_with("ollama/"),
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
    if provider == "codex" {
        bail!("Choose ChatGPT via Codex from the Complex model menu.");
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

/// One role's menu, with sign-in for a provider not signed in yet (its key
/// goes into `this_run`). None: Esc. Some(None): back to the menu.
fn pick_role(
    app: &mut App,
    step: usize,
    current: &str,
    this_run: &mut BTreeMap<String, String>,
) -> Result<Option<Option<Pick>>> {
    let t = theme();
    let dim = Style::new().dim();
    let role = &ROLES[step];
    let list = choices(step);
    let at = start_at(app, &list, current, this_run);
    let picked = ui(Select::with_theme(&t)
        .with_prompt(format!(
            "{} model {}",
            role.name,
            dim.apply_to("(↑↓ and Enter · Esc goes back)")
        ))
        .items(labels(app, &list, this_run))
        .default(at)
        .report(false)
        .interact_opt())?;
    let Some(i) = picked else {
        return Ok(None);
    };
    let pick = match &list[i] {
        Choice::Off => Some(Pick {
            id: "off".into(),
            env_key: String::new(),
        }),
        Choice::Local => pick_local(current)?,
        Choice::Codex => match pick_codex(app, current) {
            Ok(pick) => pick,
            Err(e) => {
                println!("  {e}");
                None
            }
        },
        Choice::Other => other_model(app, this_run)?,
        Choice::Model { preset, id } => {
            if signed_in(app, preset.env_key, this_run) {
                Some(Pick {
                    id: id.to_string(),
                    env_key: preset.env_key.to_string(),
                })
            } else {
                sign_in(preset.label, preset.id, preset.env_key, preset.key_url)?.map(|key| {
                    this_run.insert(preset.env_key.to_string(), key);
                    Pick {
                        id: id.to_string(),
                        env_key: preset.env_key.to_string(),
                    }
                })
            }
        }
    };
    if let Some(p) = &pick
        && matches!(list[i], Choice::Other)
        && p.id != "off"
    {
        ask_price(app, &p.id)?;
    }
    Ok(Some(pick))
}

fn pick_local(current: &str) -> Result<Option<Pick>> {
    let installed = [
        "ollama",
        "/Applications/Ollama.app/Contents/Resources/ollama",
    ]
    .into_iter()
    .find_map(|program| {
        std::process::Command::new(program)
            .arg("list")
            .output()
            .ok()
    });
    let choice = if let Some(output) = installed.filter(|output| output.status.success()) {
        let text = String::from_utf8_lossy(&output.stdout);
        let models: Vec<_> = text
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        if models.is_empty() {
            println!(
                "  Ollama has no installed models. Run `ollama pull <model>` or choose another provider."
            );
            return Ok(None);
        }
        let n = ui(Select::with_theme(&theme())
            .with_prompt("Installed Ollama model")
            .items(&models)
            .default(
                models
                    .iter()
                    .position(|name| current.strip_prefix("ollama/") == Some(*name))
                    .unwrap_or(0),
            )
            .interact_opt())?;
        let Some(n) = n else { return Ok(None) };
        models[n].to_string()
    } else {
        ui(Input::<String>::with_theme(&theme())
            .with_prompt("Installed Ollama model (use the name shown by ollama list)")
            .with_initial_text(current.strip_prefix("ollama/").unwrap_or_default())
            .validate_with(|name: &String| -> Result<(), &str> {
                if name.trim().is_empty() || name.chars().any(char::is_whitespace) {
                    Err("Enter a local model name without spaces")
                } else {
                    Ok(())
                }
            })
            .interact_text())?
    };
    let id = if choice.starts_with("ollama/") {
        choice
    } else {
        format!("ollama/{choice}")
    };
    Ok(Some(Pick {
        id,
        env_key: String::new(),
    }))
}

fn pick_codex(app: &App, current: &str) -> Result<Option<Pick>> {
    let executable = crate::codex::executable().context(
        "Codex CLI unavailable. Use an existing Codex installation or choose another provider.",
    )?;
    let models = block(crate::codex::models(
        &app.loaded.paths.home,
        &executable,
        true,
    ))?;
    let selected = ui(Select::with_theme(&theme())
        .with_prompt("ChatGPT model (Codex plan allowance)")
        .items(&models)
        .default(
            models
                .iter()
                .position(|m| current.strip_prefix("codex/") == Some(m))
                .unwrap_or(0),
        )
        .interact_opt())?;
    Ok(selected.map(|n| Pick {
        id: format!("codex/{}", models[n]),
        env_key: String::new(),
    }))
}

/// The role index for "conductor", "simple" or "complex".
pub fn role_index(name: &str) -> Option<usize> {
    ROLES.iter().position(|r| r.name.eq_ignore_ascii_case(name))
}

/// Edit one role, rolling back the staged models and keys on cancel or error.
pub fn change_role(app: &mut App, step: usize, id: Option<&str>) -> Result<bool> {
    let previous = app.loaded.clone();
    let result = change_role_inner(app, step, id);
    if !matches!(result, Ok(true)) {
        app.loaded = previous;
    }
    result
}

fn change_role_inner(app: &mut App, step: usize, id: Option<&str>) -> Result<bool> {
    let _ctrl_c = CtrlC::catch();
    let mut keys = BTreeMap::new();
    let role = ROLES[step].name.to_ascii_lowercase();
    let mut draft = RoleDraft::load(&app.loaded.config, &role);
    if let Some(id) = id {
        if draft.picks.first().is_some_and(|pick| pick.id == id) {
            return Ok(false);
        }
        if draft.picks.len() > 1 {
            if !available() {
                bail!("Open /router {role} at a terminal to change its model group.");
            }
            if !confirm(&format!("Replace the {role} group with {id}?"), false)? {
                return Ok(false);
            }
        }
        let Some(pick) = pick_by_id(app, step, id, &mut keys)? else {
            return Ok(false);
        };
        draft = RoleDraft {
            picks: vec![pick],
            team: false,
            names: BTreeMap::new(),
        };
    } else {
        if !available() {
            bail!(
                "pick a model: /router {role} <provider/model>, or open the editor at a terminal."
            );
        }
        let Some(edited) = edit_role(app, step, draft, &mut keys)? else {
            return Ok(false);
        };
        draft = edited;
        if !confirm("Save this model setup?", true)? {
            return Ok(false);
        }
    }
    draft.apply(&mut app.loaded.config, &role)?;
    save_drafts(app, keys)?;
    Ok(true)
}

fn confirm(prompt: &str, default: bool) -> Result<bool> {
    ui(Confirm::with_theme(&theme())
        .with_prompt(prompt)
        .default(default)
        .interact())
}

#[derive(Clone, PartialEq)]
struct RoleDraft {
    picks: Vec<Pick>,
    team: bool,
    names: BTreeMap<String, String>,
}

impl RoleDraft {
    fn load(config: &Config, role: &str) -> Self {
        let agents = config.team(role);
        let pick = |id: &str| Pick {
            id: id.to_string(),
            env_key: config
                .models
                .get(id)
                .map(|m| m.env_key.clone())
                .unwrap_or_default(),
        };
        let picks = if agents.is_empty() {
            config
                .routing
                .primary(role)
                .filter(|id| !id.is_empty())
                .into_iter()
                .chain(config.backups(role).iter().map(String::as_str))
                .map(pick)
                .collect()
        } else {
            agents
                .iter()
                .filter_map(|name| config.agents.get(name))
                .map(|profile| pick(&profile.model))
                .collect()
        };
        Self {
            picks,
            team: !agents.is_empty(),
            names: agents
                .iter()
                .filter_map(|name| {
                    config
                        .agents
                        .get(name)
                        .map(|profile| (profile.model.clone(), name.clone()))
                })
                .collect(),
        }
    }

    fn apply(self, config: &mut Config, role: &str) -> Result<()> {
        if self == Self::load(config, role) {
            return Ok(());
        }
        for (id, name) in &self.names {
            if config
                .agents
                .get(name)
                .is_some_and(|profile| profile.model != *id)
            {
                bail!("Agent name '{name}' already belongs to a different model.");
            }
        }
        let mut ids = self
            .picks
            .into_iter()
            .map(|pick| {
                setup::register_model(config, &pick);
                pick.id
            })
            .collect::<Vec<_>>();
        let group = if ids.len() < 2 {
            None
        } else if self.team {
            let former = config.team(role).to_vec();
            let agents = ids
                .iter()
                .map(|id| {
                    let original = former
                        .iter()
                        .find(|name| config.agents[*name].model == *id)
                        .cloned()
                        .unwrap_or_else(|| agent_for(config, id));
                    let Some(name) = self.names.get(id).filter(|name| **name != original) else {
                        return original;
                    };
                    let profile = config.agents[&original].clone();
                    config.agents.entry(name.clone()).or_insert(profile);
                    name.clone()
                })
                .collect();
            Some(ModelGroup::Team { agents })
        } else {
            Some(ModelGroup::Backups {
                models: ids.split_off(1),
            })
        };
        let primary = ids.remove(0);
        match role {
            "conductor" => config.routing.conductor = primary,
            "simple" => config.routing.simple = primary,
            "complex" => {
                config.routing.complex = primary;
                config.settings.pair.clear();
            }
            _ => unreachable!("wizard role"),
        }
        if let Some(group) = group {
            config.groups.insert(role.into(), group);
        } else {
            config.groups.remove(role);
        }
        Ok(())
    }

    fn labels(&self) -> Vec<String> {
        self.picks
            .iter()
            .enumerate()
            .map(|(i, pick)| {
                let duty = match (self.picks.len(), self.team, i) {
                    (_, _, _) if pick.id == "off" => "Off",
                    (1, _, _) => "Solo",
                    (_, true, 0) => "Writer",
                    (_, true, _) => "Read-only reviewer",
                    (_, false, 0) => "Primary",
                    (_, false, _) => "Backup",
                };
                let name = self.names.get(&pick.id).filter(|_| self.team);
                match name {
                    Some(name) => format!("{duty} · {} ({name})", pick.id),
                    None => format!("{duty} · {}", pick.id),
                }
            })
            .collect()
    }
}

fn agent_for(config: &mut Config, id: &str) -> String {
    if let Some(name) = config
        .named_agents()
        .into_iter()
        .find(|name| config.agents[*name].model == id)
    {
        return name.into();
    }
    let model = id.rsplit('/').next().unwrap_or(id);
    let base = if id.starts_with("codex/") && model.ends_with("astra") {
        "astra".to_string()
    } else if id.starts_with("anthropic/") {
        "claude".to_string()
    } else {
        model
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(16)
            .collect::<String>()
    };
    let base = if base.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && !matches!(base.as_str(), "simple" | "complex")
    {
        base.to_ascii_lowercase()
    } else {
        "model".into()
    };
    let mut name = base.clone();
    let mut suffix = 2;
    while config.agents.contains_key(&name) {
        name = format!("{base}-{suffix}");
        suffix += 1;
    }
    config.agents.entry(name.clone()).or_default().model = id.into();
    name
}

fn edit_role(
    app: &mut App,
    step: usize,
    mut draft: RoleDraft,
    keys: &mut BTreeMap<String, String>,
) -> Result<Option<RoleDraft>> {
    if draft.picks.is_empty() {
        loop {
            match pick_role(app, step, "", keys)? {
                None => return Ok(None),
                Some(None) => continue,
                Some(Some(pick)) => {
                    draft.picks.push(pick);
                    break;
                }
            }
        }
    }
    loop {
        let mut items = vec![
            "Done with this role".to_string(),
            "Add model".into(),
            "Replace primary".into(),
        ];
        let has_mode = step != 0 && draft.picks.len() > 1;
        if has_mode {
            items.push(if draft.team {
                "Mode · Work together (writer and reviewers)".into()
            } else {
                "Mode · Ordered backups".into()
            });
        }
        let action_count = items.len();
        items.extend(draft.labels());
        let Some(index) = ui(Select::with_theme(&theme())
            .with_prompt(format!(
                "{} models (↑↓ · Enter · Esc back)",
                ROLES[step].name
            ))
            .items(&items)
            .default(0)
            .interact_opt())?
        else {
            return Ok(None);
        };
        match index {
            0 => return Ok(Some(draft)),
            1 | 2 => {
                let replace = index == 2 || draft.picks[0].id == "off";
                let current = if replace {
                    draft.picks[0].id.as_str()
                } else {
                    ""
                };
                let Some(Some(pick)) = pick_role(app, step, current, keys)? else {
                    continue;
                };
                if pick.id == "off" {
                    if draft.picks.len() == 1
                        || confirm("Turn the Conductor off and remove its backups?", false)?
                    {
                        draft.picks = vec![pick];
                    }
                } else if draft.picks.iter().any(|p| p.id == pick.id) {
                    println!("  This role already includes {}.", pick.id);
                } else if replace {
                    draft.picks[0] = pick;
                } else if step == 0 && draft.picks.len() == 4 {
                    println!("  The Conductor supports up to three backups.");
                } else {
                    draft.picks.push(pick);
                    if step != 0 && draft.picks.len() == 2 {
                        let Some(team) = pick_mode(false)? else {
                            draft.picks.pop();
                            continue;
                        };
                        draft.team = team;
                    }
                }
            }
            3 if has_mode => {
                if let Some(team) = pick_mode(draft.team)? {
                    draft.team = team;
                }
            }
            _ => {
                let position = index - action_count;
                if draft.picks.len() < 2 {
                    continue;
                }
                let mut actions = vec![
                    "Make primary / writer",
                    "Move up",
                    "Move down",
                    "Remove model",
                ];
                if draft.team {
                    actions.push("Set agent name");
                }
                match ui(Select::with_theme(&theme())
                    .with_prompt(&draft.picks[position].id)
                    .items(actions)
                    .default(0)
                    .interact_opt())?
                {
                    Some(0) => draft.picks[..=position].rotate_right(1),
                    Some(1) if position > 0 => draft.picks.swap(position, position - 1),
                    Some(2) if position + 1 < draft.picks.len() => {
                        draft.picks.swap(position, position + 1)
                    }
                    Some(3) => {
                        let removed = draft.picks.remove(position);
                        draft.names.remove(&removed.id);
                    }
                    Some(4) => {
                        let id = &draft.picks[position].id;
                        let name = ui(Input::<String>::with_theme(&theme())
                            .with_prompt("Agent name (letters, numbers, - or _)")
                            .with_initial_text(draft.names.get(id).cloned().unwrap_or_default())
                            .allow_empty(true)
                            .validate_with(|name: &String| -> Result<(), &str> {
                                if name.is_empty() {
                                    return Ok(());
                                }
                                if !omx_core::config::is_agent_name(name)
                                    || matches!(name.as_str(), "simple" | "complex")
                                {
                                    return Err(
                                        "Use 1–20 letters, numbers, hyphens or underscores",
                                    );
                                }
                                if app
                                    .loaded
                                    .config
                                    .agents
                                    .get(name)
                                    .is_some_and(|profile| profile.model != *id)
                                    || draft
                                        .names
                                        .iter()
                                        .any(|(other, value)| other != id && value == name)
                                {
                                    return Err("Another model already uses this name");
                                }
                                Ok(())
                            })
                            .interact_text())?;
                        if !name.is_empty() {
                            draft.names.insert(id.clone(), name);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn pick_mode(team: bool) -> Result<Option<bool>> {
    let options = [
        "Ordered backups · try another model after a failure",
        "Work together · send the task to each provider (API charges and plan usage apply)",
    ];
    Ok(ui(Select::with_theme(&theme())
        .with_prompt("How should these models run?")
        .items(options)
        .default(usize::from(team))
        .interact_opt())?
    .map(|index| index == 1))
}

fn save_drafts(app: &mut App, keys: BTreeMap<String, String>) -> Result<()> {
    app.loaded.config.validate()?;
    let used = app.loaded.config.secret_env_keys();
    for (key, value) in keys {
        if used.contains(&key) {
            app.loaded.secrets.set(&key, &value)?;
        }
    }
    // Save credentials first so a successful config write never references keys
    // that could not be written.
    app.loaded.secrets.save(&app.loaded.paths.secrets())?;
    app.loaded.config.save(&app.loaded.paths.config())?;
    Ok(())
}

/// A model typed after /router: one omx knows, a provider it has a preset
/// for, or ollama. Others go through the menu's "Another model".
fn pick_by_id(
    app: &mut App,
    step: usize,
    id: &str,
    this_run: &mut BTreeMap<String, String>,
) -> Result<Option<Pick>> {
    if id == "off" {
        if step != 0 {
            bail!("only the Conductor can be off");
        }
        return Ok(Some(Pick {
            id: "off".into(),
            env_key: String::new(),
        }));
    }
    if !id.contains('/') {
        bail!("use provider/model, e.g. openai/gpt-5-mini");
    }
    let provider = id.split('/').next().unwrap_or("");
    if provider == "codex" {
        if step != 2 {
            bail!("ChatGPT via Codex is offered for Complex tasks.");
        }
        let executable = crate::codex::executable().context("Codex CLI unavailable.")?;
        let models = block(crate::codex::models(
            &app.loaded.paths.home,
            &executable,
            false,
        ))?;
        if !models
            .iter()
            .any(|model| id.strip_prefix("codex/") == Some(model))
        {
            bail!("That model is unavailable on the signed-in ChatGPT account.");
        }
        return Ok(Some(Pick {
            id: id.into(),
            env_key: String::new(),
        }));
    }
    let known = app.loaded.config.models.get(id).map(|m| m.env_key.clone());
    let preset = PRESETS.iter().find(|p| p.id == provider);
    let env_key = match (known, preset) {
        (Some(k), _) if !k.is_empty() => k,
        (_, Some(pr)) => pr.env_key.to_string(),
        _ if provider == "ollama" => String::new(),
        (Some(_), None) => String::new(),
        (None, None) => bail!(
            "omx doesn't know {provider} yet: run /router {} with no model and pick \"Another model\"",
            ROLES[step].name.to_lowercase()
        ),
    };
    if !env_key.is_empty() && !signed_in(app, &env_key, this_run) {
        let Some(pr) = preset.filter(|p| p.env_key == env_key) else {
            bail!(
                "{env_key} isn't set: run /router {} with no model to sign in",
                ROLES[step].name.to_lowercase()
            );
        };
        if !available() {
            bail!("{env_key} isn't set: set it, or run `omx init` at a terminal");
        }
        if pr.id == "anthropic" {
            println!("  {CLAUDE_TERMS_NOTE}");
        }
        match sign_in(pr.label, pr.id, pr.env_key, pr.key_url)? {
            Some(key) => {
                this_run.insert(env_key.clone(), key);
            }
            None => return Ok(None),
        }
    }
    Ok(Some(Pick {
        id: id.to_string(),
        env_key,
    }))
}

/// All effective models, labeled with their responsibilities.
pub fn router_rows(app: &App, config: &Config, indent: &str) -> Vec<String> {
    let teal = Style::new().color256(37);
    let mut rows = Vec::new();
    for role in &ROLES {
        let draft = RoleDraft::load(config, &role.name.to_ascii_lowercase());
        for (i, (label, pick)) in draft.labels().into_iter().zip(&draft.picks).enumerate() {
            let title = if i == 0 { role.name } else { "" };
            let rate = if pick.id == "off" {
                String::new()
            } else {
                price(app, &pick.id)
            };
            rows.push(format!(
                "{indent}{} {label}  {rate}",
                teal.apply_to(format!("{title:<10}"))
            ));
        }
    }
    rows
}

pub fn print_router(app: &App, config: &Config) {
    println!("\n  Your router");
    for row in router_rows(app, config, "    ") {
        println!("{row}");
    }
    println!("  Each role supports multiple models. Edit with /init models or /router <role>.");
    if !config.named_agents().is_empty() {
        println!("  Named agents · {}", config.named_agents().join(", "));
    }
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
    let previous = app.loaded.clone();
    let result = run_setup(app);
    if result.is_err() {
        app.loaded = previous;
    }
    result
}

fn run_setup(app: &mut App) -> Result<()> {
    let _ctrl_c = CtrlC::catch();
    let teal = Style::new().color256(37).bold();
    let dim = Style::new().dim();
    println!("\n  Model setup · provider API key / local Ollama / ChatGPT via Codex");
    if crate::codex::executable().is_none() {
        println!("  ChatGPT via Codex requires an available Codex CLI.");
    }
    println!("  Each role supports multiple models. Choose backups or an executor team.");
    println!("  ChatGPT via Codex is available for Complex work.");
    let mut drafts =
        ROLES.map(|role| RoleDraft::load(&app.loaded.config, &role.name.to_ascii_lowercase()));
    let mut keys = BTreeMap::new();
    let mut step = 0;
    while step < ROLES.len() {
        let role = &ROLES[step];
        println!(
            "\n  {}  {}  {}/3 {}: {}",
            teal.apply_to("Router setup"),
            teal.apply_to(dots(step)),
            step + 1,
            role.name,
            dim.apply_to(role.what)
        );
        match edit_role(app, step, drafts[step].clone(), &mut keys)? {
            Some(draft) => {
                drafts[step] = draft;
                step += 1;
            }
            None if step > 0 => step -= 1,
            None => bail!("Model setup cancelled."),
        }
    }
    for (role, draft) in ROLES.iter().zip(drafts) {
        println!("  {} · {}", role.name, draft.labels().join(" / "));
        draft.apply(&mut app.loaded.config, &role.name.to_ascii_lowercase())?;
    }
    if !confirm("Save model setup?", true)? {
        bail!("Model setup cancelled.");
    }
    save_drafts(app, keys)?;
    print_router(app, &app.loaded.config);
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
        assert_eq!(c.len(), PRESETS.len() + 3);
        assert!(c.contains(&Choice::Off));
        let s = choices(2);
        assert_eq!(s.len(), PRESETS.len() + 3);
        assert!(s.contains(&Choice::Codex) && s.contains(&Choice::Local));
        assert!(!s.contains(&Choice::Off));
        assert_eq!(s.last(), Some(&Choice::Other));
        assert_eq!(dots(0), "●○○");
        assert_eq!(dots(2), "●●●");
    }
}
