//! `omx import`: a one-time copy from an Optimux home (`~/.optimux`).
//!
//! Read only on the Optimux side. Copied: memory (`memory/*.md`, project
//! memory for projects whose folder still exists under its projects root),
//! models and routing (`config/models.json`, `config/routing.json`), a few
//! settings (`config/settings.json`) and the keys in `secrets.env`
//! (`OPTIMUX_GITHUB_TOKEN` becomes `OMX_GITHUB_TOKEN`; Optimux's own access
//! token is never copied). Nothing omx already has is overwritten.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::{Config, ModelConfig, Secrets, Thinking};
use crate::memory::{self, Scope, Source, Target, WriteInfo};
use crate::store::Store;
use crate::{Error, Result};

/// Set in `meta` once an import ran.
pub const IMPORTED_META: &str = "imported_from_optimux";

/// What an import did, line by line, for people.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub copied: Vec<String>,
    pub skipped: Vec<String>,
}

fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// The models and routing of an Optimux home, as omx config (no I/O on omx's side).
pub fn models_and_routing(src: &Path, config: &mut Config, report: &mut Report) {
    if let Some(Value::Object(models)) = read_json(&src.join("config/models.json")) {
        for (id, d) in models {
            if crate::config::is_retired_chatgpt_model(&id) {
                report.skipped.push(format!(
                    "model {id}: ChatGPT subscription sign-in was removed"
                ));
                continue;
            }
            if config.models.contains_key(&id) {
                report.skipped.push(format!("model {id}: already in omx"));
                continue;
            }
            let num = |k: &str| d.get(k).and_then(Value::as_f64);
            let m = ModelConfig {
                name: str_of(&d, "name"),
                env_key: str_of(&d, "env_key"),
                thinking: Thinking::parse(&str_of(&d, "thinking")).unwrap_or_default(),
                api_base: str_of(&d, "api_base"),
                input_cost_per_mtok: num("input_cost_per_mtok"),
                output_cost_per_mtok: num("output_cost_per_mtok"),
                cached_input_cost_per_mtok: num("cached_input_cost_per_mtok"),
            };
            config.models.insert(id.clone(), m);
            report.copied.push(format!("model {id}"));
        }
    }
    if let Some(r) = read_json(&src.join("config/routing.json")) {
        let fields = [
            ("conductor", str_of(&r, "conductor_model")),
            ("simple", str_of(&r, "simple_model")),
            ("complex", str_of(&r, "complex_model")),
        ];
        for (name, value) in fields {
            let slot = match name {
                "conductor" => &mut config.routing.conductor,
                "simple" => &mut config.routing.simple,
                _ => &mut config.routing.complex,
            };
            if value.is_empty() {
                continue;
            }
            if crate::config::is_retired_chatgpt_model(&value) {
                report.skipped.push(format!(
                    "routing.{name}: ChatGPT subscription sign-in was removed"
                ));
                continue;
            }
            if slot.is_empty() {
                *slot = value.clone();
                report.copied.push(format!("routing.{name} = {value}"));
            } else if *slot != value {
                report
                    .skipped
                    .push(format!("routing.{name}: omx already uses {slot}"));
            }
        }
    }
    // A routed model Optimux didn't list (its built-in defaults): add it with the usual key name
    let routed = [
        config.routing.conductor.clone(),
        config.routing.simple.clone(),
        config.routing.complex.clone(),
    ];
    for id in routed {
        if id.is_empty() || id == crate::config::CONDUCTOR_OFF || config.models.contains_key(&id) {
            continue;
        }
        let provider = crate::llm::provider_of(&id).to_string();
        let env_key = format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"));
        config.models.insert(
            id.clone(),
            ModelConfig {
                env_key,
                ..Default::default()
            },
        );
        report.copied.push(format!("model {id}"));
    }
    if let Some(s) = read_json(&src.join("config/settings.json")) {
        let st = &mut config.settings;
        let defaults = crate::config::Settings::default();
        let int = |k: &str| s.get(k).and_then(Value::as_u64).map(|n| n as u32);
        if let Some(n) =
            int("max_steps_simple").filter(|_| st.max_steps_simple == defaults.max_steps_simple)
        {
            st.max_steps_simple = n;
        }
        if let Some(n) =
            int("max_steps_complex").filter(|_| st.max_steps_complex == defaults.max_steps_complex)
        {
            st.max_steps_complex = n;
        }
        if let Some(n) =
            int("command_timeout").filter(|_| st.command_timeout == defaults.command_timeout)
        {
            st.command_timeout = n;
        }
        if let Some(b) = s.get("confirm_auto_escalate").and_then(Value::as_bool) {
            st.confirm_auto_escalate = b;
        }
        if st.command_env.is_empty()
            && let Some(Value::Array(names)) = s.get("command_env")
        {
            st.command_env = names
                .iter()
                .filter_map(|n| n.as_str().map(str::to_string))
                .collect();
        }
        if st.git_name.is_empty() && st.git_email.is_empty() {
            st.git_name = str_of(&s, "git_name");
            st.git_email = str_of(&s, "git_email");
        }
        report.copied.push(
            "settings (step limits, command timeout, escalation question, git identity)".into(),
        );
    }
}

/// The keys of an Optimux secrets.env, added to omx's where omx has none.
pub fn keys(src: &Path, secrets: &mut Secrets, report: &mut Report) -> Result<()> {
    let theirs = match std::fs::read_to_string(src.join("secrets.env")) {
        Ok(t) => Secrets::parse(&t),
        Err(_) => return Ok(()),
    };
    for key in theirs.keys() {
        let Some(value) = theirs.get(key) else {
            continue;
        };
        let ours = match key {
            "OPTIMUX_TOKEN" => continue, // the web UI's access token: nothing to do with omx
            "OPTIMUX_GITHUB_TOKEN" => "OMX_GITHUB_TOKEN",
            k if k.starts_with("OPTIMUX_") || k.starts_with("CODEMUX_") => continue,
            k => k,
        };
        if secrets.get(ours).is_some() {
            report
                .skipped
                .push(format!("key {ours}: already set in omx"));
            continue;
        }
        if secrets.set(ours, value).is_ok() {
            report.copied.push(format!("key {ours}"));
        } else {
            report
                .skipped
                .push(format!("key {key}: not a valid name or value"));
        }
    }
    Ok(())
}

/// Memory: personal, professional, and each project whose folder exists
/// under Optimux's projects root (omx keys projects by their path). Only
/// memory omx has never written is filled.
pub fn memory_files(src: &Path, store: &mut Store, report: &mut Report) -> Result<()> {
    let dir = src.join("memory");
    let root: Option<PathBuf> = read_json(&src.join("config/settings.json"))
        .map(|s| str_of(&s, "projects_root"))
        .filter(|r| !r.is_empty())
        .map(|r| crate::paths::expand_tilde(&r));
    let put = |store: &mut Store,
               report: &mut Report,
               t: Target<'_>,
               text: &str,
               label: String|
     -> Result<()> {
        if memory::stored(store, &t)?.is_some() {
            report.skipped.push(format!("{label}: omx already has it"));
            return Ok(());
        }
        let info = WriteInfo {
            summary: "imported from Optimux",
            ..Default::default()
        };
        // the size limit isn't applied: it is the user's own text, kept whole
        memory::write(store, &t, text, Source::Import, &info, false)?;
        report.copied.push(label);
        Ok(())
    };
    for scope in [Scope::Personal, Scope::Professional] {
        if let Ok(text) = std::fs::read_to_string(dir.join(format!("{}.md", scope.as_str()))) {
            put(
                store,
                report,
                Target::of(scope, None)?,
                &text,
                format!("{} memory", scope.as_str()),
            )?;
        }
    }
    let Ok(entries) = std::fs::read_dir(dir.join("projects")) else {
        return Ok(());
    };
    let mut files: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    files.sort();
    for file in files {
        let Some(name) = file
            .file_stem()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if file.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let folder = root.as_ref().map(|r| r.join(&name)).filter(|p| p.is_dir());
        let Some(folder) = folder else {
            report.skipped.push(format!(
                "project memory {name}: its folder wasn't found under the projects root"
            ));
            continue;
        };
        let project = crate::project::Project::detect(&folder);
        put(
            store,
            report,
            Target::project(&project.key),
            &text,
            format!("project memory {name} ({})", project.root.display()),
        )?;
    }
    Ok(())
}

/// Run the whole import from `src` into omx's config, keys and database.
/// Refused when it ran before, unless `force`.
pub fn run(
    src: &Path,
    config: &mut Config,
    secrets: &mut Secrets,
    store: &mut Store,
    force: bool,
) -> Result<Report> {
    if !src.is_dir() {
        return Err(Error::Invalid(format!("{} doesn't exist.", src.display())));
    }
    if !force && let Some(when) = store.get_meta(IMPORTED_META)? {
        return Err(Error::Invalid(format!(
            "Already imported (at {when}). Run `omx import --force` to copy what omx doesn't have yet."
        )));
    }
    let mut report = Report::default();
    models_and_routing(src, config, &mut report);
    keys(src, secrets, &mut report)?;
    memory_files(src, store, &mut report)?;
    store.set_meta(IMPORTED_META, &format!("{}", crate::store::now() as i64))?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn optimux_home(projects_root: &Path) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::create_dir_all(p.join("config")).unwrap();
        std::fs::create_dir_all(p.join("memory/projects")).unwrap();
        std::fs::write(
            p.join("config/models.json"),
            r#"{"anthropic/claude-haiku-4-5": {"name": "Haiku", "env_key": "ANTHROPIC_API_KEY", "thinking": "low",
                "input_cost_per_mtok": 1.0, "output_cost_per_mtok": 5.0, "extra": true}}"#,
        )
        .unwrap();
        std::fs::write(
            p.join("config/routing.json"),
            r#"{"conductor_model": "off", "simple_model": "anthropic/claude-haiku-4-5", "complex_model": "x/y"}"#,
        )
        .unwrap();
        std::fs::write(
            p.join("config/settings.json"),
            format!(r#"{{"projects_root": "{}", "max_steps_simple": 10, "git_name": "A", "git_email": "a@b.c"}}"#, projects_root.display()),
        )
        .unwrap();
        std::fs::write(
            p.join("secrets.env"),
            "ANTHROPIC_API_KEY=sk-ant-0123456789\nOPTIMUX_TOKEN=webtoken123456\nOPTIMUX_GITHUB_TOKEN=ghp_0123456789\n",
        )
        .unwrap();
        std::fs::write(p.join("memory/personal.md"), "# Personal\n- likes tea\n").unwrap();
        std::fs::write(p.join("memory/projects/shop.md"), "# shop\n- uses pnpm\n").unwrap();
        std::fs::write(p.join("memory/projects/gone.md"), "# gone\n").unwrap();
        d
    }

    #[test]
    fn imports_once_without_overwriting() {
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(projects.path().join("shop")).unwrap();
        let src = optimux_home(projects.path());
        let mut config = Config::default();
        config.routing.complex = "mine/strong".into();
        let mut secrets = Secrets::default();
        let mut store = Store::open_in_memory().unwrap();
        memory::write(
            &mut store,
            &Target::professional(),
            "# mine\n",
            Source::User,
            &WriteInfo::default(),
            true,
        )
        .unwrap();

        let r = run(src.path(), &mut config, &mut secrets, &mut store, false).unwrap();
        let m = &config.models["anthropic/claude-haiku-4-5"];
        assert_eq!(
            (m.name.as_str(), m.thinking, m.input_cost_per_mtok),
            ("Haiku", Thinking::Low, Some(1.0))
        );
        assert_eq!(config.routing.conductor, "off");
        assert_eq!(config.routing.complex, "mine/strong", "not overwritten");
        assert_eq!(config.settings.max_steps_simple, 10);
        assert_eq!(config.settings.git_name, "A");
        assert_eq!(secrets.get("ANTHROPIC_API_KEY"), Some("sk-ant-0123456789"));
        assert_eq!(secrets.get("OMX_GITHUB_TOKEN"), Some("ghp_0123456789"));
        assert!(secrets.get("OPTIMUX_TOKEN").is_none());
        assert_eq!(
            memory::read(&store, &Target::personal()).unwrap(),
            "# Personal\n- likes tea\n"
        );
        assert_eq!(
            memory::read(&store, &Target::professional()).unwrap(),
            "# mine\n"
        );
        let shop = crate::project::Project::detect(&projects.path().join("shop"));
        assert_eq!(
            memory::read(&store, &Target::project(&shop.key)).unwrap(),
            "# shop\n- uses pnpm\n"
        );
        assert!(r.skipped.iter().any(|s| s.contains("project memory gone")));
        assert!(r.skipped.iter().any(|s| s.contains("routing.complex")));
        let v = memory::versions(&store, None, 10).unwrap();
        assert!(v.iter().any(|v| v.source == Source::Import));

        let again = run(src.path(), &mut config, &mut secrets, &mut store, false).unwrap_err();
        assert!(again.to_string().contains("Already imported"));
        let forced = run(src.path(), &mut config, &mut secrets, &mut store, true).unwrap();
        assert!(
            forced.copied.iter().all(|c| c.starts_with("settings")),
            "{:?}",
            forced.copied
        );
    }

    #[test]
    fn a_missing_home_is_an_error() {
        let mut store = Store::open_in_memory().unwrap();
        let e = run(
            Path::new("/nonexistent/optimux"),
            &mut Config::default(),
            &mut Secrets::default(),
            &mut store,
            false,
        );
        assert!(e.unwrap_err().to_string().contains("doesn't exist"));
    }
}
