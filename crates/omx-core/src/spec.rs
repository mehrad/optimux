//! OpenSpec state and workflow instructions for the active project.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

use crate::tools::{Event, ToolEnv, Ui};

#[derive(Clone, Copy)]
pub enum Action {
    New,
    Plan,
    Apply,
    Verify,
    Archive,
}

impl Action {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "new" => Some(Self::New),
            "plan" => Some(Self::Plan),
            "apply" => Some(Self::Apply),
            "verify" => Some(Self::Verify),
            "archive" => Some(Self::Archive),
            _ => None,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::New => "Create a feature proposal",
            Self::Plan => "Break down requirements and implementation tasks",
            Self::Apply => "Apply the remaining tasks",
            Self::Verify => "Verify requirements against implementation and tests",
            Self::Archive => "Verify and archive the completed change",
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

pub fn request(action: &str, target: &str) -> Option<String> {
    let action = Action::parse(action)?;
    if matches!(action, Action::New) && target.is_empty() {
        return None;
    }
    Some(format!(
        "OpenSpec workflow requested explicitly. {}. {}\n         Start by calling openspec_workflow for the selected operation. Resolve the change using the current project and conversation.",
        action.description(),
        if target.is_empty() {
            String::new()
        } else {
            format!("User-supplied change or description: {target}")
        },
    ))
}

/// Run only fixed read operations. Writes use OMX's usual command and diff approvals.
async fn query(env: &ToolEnv<'_>, args: &[&str]) -> Result<Value, String> {
    let command = Command::new("openspec")
        .args(args)
        .current_dir(&env.project.root)
        .env_clear()
        .envs(env.command_env.iter().map(|(k, v)| (k, v)))
        .env("OPENSPEC_TELEMETRY", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let result = tokio::time::timeout(
        Duration::from_secs(u64::from(env.command_timeout.max(1))),
        command,
    )
    .await
    .map_err(|_| "OpenSpec did not respond before the command timeout.".to_string())?
    .map_err(|e| format!("Could not start OpenSpec. {e}"))?;
    if !result.status.success() {
        // The CLI can put structured validation findings on stdout even on failure.
        if result.stdout.is_empty() {
            let detail = env.mask.mask_str(&String::from_utf8_lossy(&result.stderr));
            return Err(format!(
                "OpenSpec exited with {}. {}",
                result.status,
                detail.chars().take(500).collect::<String>()
            ));
        }
    }
    if result.stdout.len() > 128 * 1024 {
        return Err("OpenSpec returned too much data. Inspect the change directly.".into());
    }
    let safe = env.mask.mask_str(&String::from_utf8_lossy(&result.stdout));
    serde_json::from_str(&safe).map_err(|_| "OpenSpec did not return valid JSON.".into())
}

pub async fn inspect(
    env: &ToolEnv<'_>,
    ui: &mut dyn Ui,
    action: &str,
    id: &str,
    artifact: Option<&str>,
) -> String {
    let Some(action) = Action::parse(action) else {
        return json!({"error": "Choose new, plan, apply, verify or archive."}).to_string();
    };
    if !id.is_empty() && !valid_id(id) {
        return json!({"error": "Change names use lowercase letters, digits and hyphens."})
            .to_string();
    }
    if !initialized(&env.project.root) {
        return json!({"error": "OpenSpec is not configured in this project. Offer a draft in chat or explain how to initialize it."}).to_string();
    }
    let list = match query(env, &["list", "--json"]).await {
        Ok(list) => list,
        Err(error) => return json!({ "error": error }).to_string(),
    };
    let ids: Vec<&str> = list["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["name"].as_str())
        .filter(|name| valid_id(name))
        .collect();
    let selected = if !id.is_empty() {
        id
    } else if !matches!(action, Action::New)
        && let [only] = ids.as_slice()
    {
        only
    } else {
        return json!({"changes": ids, "next": "Resolve the change ID with the user's request and context. Ask when several changes match."}).to_string();
    };
    let exists = ids.contains(&selected);
    if !exists && !matches!(action, Action::New) {
        return json!({"error": "No active change with that ID.", "changes": ids}).to_string();
    }
    ui.event(Event::Announcement(format!(
        "OpenSpec · {} · {selected}",
        action.description()
    )));
    let result = match (action, exists) {
        (Action::New, false) => query(env, &["instructions", "create", "--json"]).await,
        (Action::New | Action::Plan, true) => match artifact {
            Some(name) if valid_id(name) => {
                query(env, &["instructions", name, "--change", selected, "--json"]).await
            }
            Some(_) => Err("Invalid artifact ID.".into()),
            None => query(env, &["status", "--change", selected, "--json"]).await,
        },
        (Action::Apply, _) => {
            query(
                env,
                &["instructions", "apply", "--change", selected, "--json"],
            )
            .await
        }
        (Action::Verify, _) => {
            query(
                env,
                &[
                    "validate",
                    selected,
                    "--type",
                    "change",
                    "--strict",
                    "--no-interactive",
                    "--json",
                ],
            )
            .await
        }
        (Action::Archive, _) => {
            query(
                env,
                &["instructions", "archive", "--change", selected, "--json"],
            )
            .await
        }
        (Action::Plan, false) => unreachable!("missing change checked above"),
    };
    match result {
        Ok(data) => json!({"change":selected, "exists":exists, "data":data}).to_string(),
        Err(error) => json!({"change":selected, "error":error}).to_string(),
    }
}

pub fn initialized(root: &Path) -> bool {
    let path = root.join("openspec");
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
        && ["config.yaml", "changes"].iter().all(|name| {
            path.join(name)
                .symlink_metadata()
                .is_ok_and(|m| !m.file_type().is_symlink())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_commands_need_a_known_action_and_a_new_change_needs_a_description() {
        assert!(request("run", "plan").is_none());
        assert!(request("new", "").is_none());
        assert!(request("plan", "").unwrap().contains("Break down"));
        assert!(!valid_id("../other"));
        assert!(!valid_id("a--b"));
        assert!(valid_id("feature-2"));
    }
}
