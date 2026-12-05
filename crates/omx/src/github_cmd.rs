//! `omx github status|login|logout`, and the startup warning of `omx`.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{Result, bail};
use clap::Subcommand;
use omx_core::github::{self, Source, TOKEN_ENV};

use crate::app::App;

#[derive(Subcommand)]
pub enum GithubCmd {
    /// Which sign-in omx uses, whose account it is, and what it may do.
    Status,
    /// Save a GitHub token for omx (checked first).
    Login,
    /// Remove the token saved in omx (gh's own sign-in stays).
    Logout,
}

/// The API to talk to: api.github.com, or a local test server named in
/// OMX_GITHUB_API (loopback only, so the token can't be sent elsewhere).
pub fn api() -> String {
    match std::env::var("OMX_GITHUB_API") {
        Ok(u) if u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:") => u,
        _ => github::API.to_string(),
    }
}

/// One line for `omx` to show at startup, when the project has a GitHub
/// remote and the sign-in doesn't work.
pub async fn startup_warning(app: &App) -> Option<String> {
    let (_, url) = github::github_remote(&app.project.root)?;
    let status = github::status(&app.store, &app.loaded.secrets, &api(), false).await;
    github::startup_warning(&status, &url)
}

pub fn run(app: &mut App, cmd: GithubCmd) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    match cmd {
        GithubCmd::Status => rt.block_on(status(app)),
        GithubCmd::Login => rt.block_on(login(app)),
        GithubCmd::Logout => logout(app),
    }
}

async fn status(app: &App) -> Result<()> {
    let s = github::status(&app.store, &app.loaded.secrets, &api(), true).await;
    match (&s.source, &s.account) {
        (Some(src), Some(a)) => {
            let name = if a.name.is_empty() {
                String::new()
            } else {
                format!(" ({})", a.name)
            };
            println!("Signed in as {}{name} with {}.", a.login, src.describe());
            match &a.scopes {
                Some(sc) => println!(
                    "Token scopes: {}",
                    if sc.is_empty() {
                        "none".into()
                    } else {
                        sc.join(", ")
                    }
                ),
                None => println!("Fine-grained token (GitHub doesn't report its permissions)."),
            }
            if !a.warning.is_empty() {
                println!("Warning: {}", a.warning);
            }
            if !a.hint.is_empty() {
                println!("{}", a.hint);
            }
        }
        (Some(src), None) => println!("{} doesn't work: {}", capitalize(src.describe()), s.error),
        (None, _) => println!("{}", s.error),
    }
    match github::github_remote(&app.project.root) {
        Some((name, url)) => println!(
            "This project: {name} → {}",
            github::repo_of(&url).unwrap_or(url)
        ),
        None if app.project.is_git => println!("This project has no GitHub remote."),
        None => {}
    }
    if !github::gh_installed() {
        println!(
            "The GitHub CLI (gh) isn't installed; git uses it to pass the token (https://cli.github.com)."
        );
    }
    Ok(())
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

fn read_token() -> Result<String> {
    if std::io::stdin().is_terminal() {
        println!(
            "Create a token at https://github.com/settings/tokens: a classic token with the 'repo' scope,"
        );
        println!(
            "or a fine-grained one with Contents (and Administration, to create repositories) set to Read and write."
        );
        return Ok(rpassword::prompt_password("GitHub token: ")?
            .trim()
            .to_string());
    }
    print!("GitHub token: ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

async fn login(app: &mut App) -> Result<()> {
    let token = read_token()?;
    if token.is_empty() {
        bail!("no token given; nothing changed");
    }
    let account = github::check(&token, &api())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    app.loaded.secrets.set(TOKEN_ENV, &token)?;
    app.loaded.secrets.save(&app.loaded.paths.secrets())?;
    github::clear_cache(&app.store)?;
    println!(
        "Saved. Signed in as {} ({}).",
        account.login,
        Source::Saved.describe()
    );
    if !account.warning.is_empty() {
        println!("Warning: {}", account.warning);
    }
    if !account.hint.is_empty() {
        println!("{}", account.hint);
    }
    Ok(())
}

fn logout(app: &mut App) -> Result<()> {
    let removed = app.loaded.secrets.remove(TOKEN_ENV);
    if removed {
        app.loaded.secrets.save(&app.loaded.paths.secrets())?;
        println!("Removed the GitHub token saved in omx.");
    } else {
        println!("No GitHub token was saved in omx.");
    }
    github::clear_cache(&app.store)?;
    println!("The GitHub CLI's own sign-in, if any, stays: `gh auth logout` removes it.");
    Ok(())
}
