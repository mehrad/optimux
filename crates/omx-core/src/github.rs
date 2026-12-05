//! GitHub sign-in for omx's own git calls (ports the GitHub parts of
//! `core/workspace.py` and `core/gitsync.py`).
//!
//! The token comes from, in order: `OMX_GITHUB_TOKEN` in secrets.env, then
//! the GitHub CLI's own sign-in (`gh auth status --hostname github.com`),
//! then nothing. It is checked with `GET https://api.github.com/user`
//! (Bearer auth, API version 2022-11-28, redirects never leave
//! api.github.com), and the result is cached for 30 s in the database.
//!
//! Git gets the token only through `gh auth git-credential`, with
//! `GH_TOKEN` set in that one child process ([`git_command`]). Model-run
//! commands never see GH_TOKEN, GITHUB_TOKEN or the saved token (see
//! `tools::bash::command_env`).

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::Secrets;
use crate::store::{self, Store};

pub const TOKEN_ENV: &str = "OMX_GITHUB_TOKEN";
pub const API: &str = "https://api.github.com";
pub const API_VERSION: &str = "2022-11-28";
/// Seconds a check is reused.
pub const STATUS_TTL: f64 = 30.0;
const CACHE_META: &str = "github_status";
const TIMEOUT: Duration = Duration::from_secs(10);

/// The git options that route credentials to `gh auth git-credential`
/// (any other helper is cleared first).
pub const GIT_AUTH: [&str; 4] = [
    "-c",
    "credential.helper=",
    "-c",
    "credential.helper=!gh auth git-credential",
];
/// omx's own git calls never run hooks or an fsmonitor from the project's config.
pub const GIT_SAFE: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// OMX_GITHUB_TOKEN in secrets.env.
    Saved,
    /// The GitHub CLI's own sign-in.
    Gh,
}

impl Source {
    pub fn describe(self) -> &'static str {
        match self {
            Source::Saved => "the token saved in omx (OMX_GITHUB_TOKEN)",
            Source::Gh => "the GitHub CLI's sign-in (gh auth login)",
        }
    }
}

/// Who a token belongs to and what it may do.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub login: String,
    pub name: String,
    pub id: Option<u64>,
    /// Classic token scopes; None for fine-grained tokens (GitHub doesn't report them).
    pub scopes: Option<Vec<String>>,
    /// Something is wrong (a scope is missing).
    pub warning: String,
    /// A reminder that can't be checked from here.
    pub hint: String,
}

/// The result of a check, as cached.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub at: f64,
    pub source: Option<Source>,
    pub account: Option<Account>,
    /// Why there is no working sign-in ("" when there is one).
    pub error: String,
    /// Fingerprint of the token checked, so a new token isn't served an old result.
    pub token_id: String,
}

impl Status {
    pub fn ok(&self) -> bool {
        self.account.is_some() && self.error.is_empty()
    }
}

fn token_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[A-Za-z0-9_]{20,255}$").unwrap())
}

pub fn looks_like_token(t: &str) -> bool {
    token_re().is_match(t.trim())
}

/// A short, non-reversible id of a token (for the cache).
fn token_id(token: &str) -> String {
    // FNV-1a: enough to notice a different token; never the token itself
    let mut h: u64 = 0xcbf29ce484222325;
    for b in token.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Environment for omx's own git and gh calls: the base allow-list, no
/// prompts, and GH_TOKEN only when `token` is given.
pub fn child_env(token: Option<&str>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            crate::config::BASE_COMMAND_ENV.contains(&k.as_str())
                || k.starts_with("LC_")
                || k == "HTTPS_PROXY"
                || k == "https_proxy"
                || k == "NO_PROXY"
                || k == "XDG_CONFIG_HOME"
                || k == "GH_CONFIG_DIR"
        })
        .collect();
    env.extend(
        [
            ("GH_PROMPT_DISABLED", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GH_NO_UPDATE_NOTIFIER", "1"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string())),
    );
    if let Some(t) = token {
        env.push(("GH_TOKEN".into(), t.to_string()));
    }
    env
}

/// A git command for `dir` that may talk to GitHub: hooks off, credentials
/// only through gh with the token in this one child's environment.
pub fn git_command(dir: &Path, token: Option<&str>, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .env_clear()
        .envs(child_env(token))
        .args(GIT_SAFE);
    if token.is_some() {
        c.args(GIT_AUTH);
    }
    c.args(args);
    c
}

fn gh(args: &[&str], token: Option<&str>) -> Option<std::process::Output> {
    Command::new("gh")
        .args(args)
        .env_clear()
        .envs(child_env(token))
        .output()
        .ok()
}

/// The GitHub CLI is installed.
pub fn gh_installed() -> bool {
    gh(&["--version"], None).is_some_and(|o| o.status.success())
}

/// The token to use and where it came from: the saved one, else the GitHub
/// CLI's sign-in, else None.
pub fn find_token(secrets: &Secrets) -> Option<(Source, String)> {
    if let Some(t) = secrets
        .get(TOKEN_ENV)
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return Some((Source::Saved, t.to_string()));
    }
    let signed_in = gh(&["auth", "status", "--hostname", "github.com"], None)
        .is_some_and(|o| o.status.success());
    if !signed_in {
        return None;
    }
    let out = gh(&["auth", "token", "--hostname", "github.com"], None)?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !t.is_empty()).then_some((Source::Gh, t))
}

/// Why a check failed.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckError(pub String);

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckError {}

/// Warning and hint for a token's scopes (None = fine-grained).
pub fn scope_notes(scopes: Option<&[String]>) -> (String, String) {
    match scopes {
        Some(s) if !s.iter().any(|x| x == "repo") => {
            let w = if s.iter().any(|x| x == "public_repo") {
                "This token can reach public repositories only (it has public_repo, not repo)."
            } else {
                "This token is missing the 'repo' scope, so pushing to and creating repositories will fail."
            };
            (w.to_string(), String::new())
        }
        Some(_) => (String::new(), String::new()),
        None => (
            String::new(),
            "Fine-grained token: make sure it has access to the repositories you use (or All repositories), with \
             Contents set to Read and write (and Administration to create repositories). GitHub doesn't report \
             that until it is used."
                .to_string(),
        ),
    }
}

/// Ask GitHub who `token` belongs to. `api` is [`API`] except in tests;
/// redirects are followed only within its host.
pub async fn check(token: &str, api: &str) -> Result<Account, CheckError> {
    let token = token.trim();
    if !looks_like_token(token) {
        return Err(CheckError(
            "That doesn't look like a GitHub token (they start with github_pat_, ghp_ or gho_)."
                .into(),
        ));
    }
    let host = reqwest::Url::parse(api)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > 5 {
            attempt.error("too many redirects")
        } else if attempt.url().host_str() == Some(host.as_str()) {
            attempt.follow()
        } else {
            attempt.error("redirect outside api.github.com refused")
        }
    });
    let client = reqwest::Client::builder()
        .redirect(policy)
        .timeout(TIMEOUT)
        .user_agent(concat!("omx/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| CheckError(e.to_string()))?;
    let resp = client
        .get(format!("{}/user", api.trim_end_matches('/')))
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", API_VERSION)
        .send()
        .await
        .map_err(|e| {
            CheckError(format!(
                "Couldn't reach GitHub: {e}. If this machine needs a proxy, set HTTPS_PROXY."
            ))
        })?;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err(CheckError(
            "GitHub refused the token: it's wrong, expired or revoked.".into(),
        ));
    }
    if !status.is_success() {
        return Err(CheckError(format!("GitHub answered {status}.")));
    }
    let scopes: Option<Vec<String>> = resp
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        });
    let data: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| CheckError(format!("GitHub's answer: {e}")))?;
    let (warning, hint) = scope_notes(scopes.as_deref());
    Ok(Account {
        login: data["login"].as_str().unwrap_or("").to_string(),
        name: data["name"].as_str().unwrap_or("").to_string(),
        id: data["id"].as_u64(),
        scopes,
        warning,
        hint,
    })
}

fn cached(store: &Store, token_id: &str) -> Option<Status> {
    let s: Status = serde_json::from_str(&store.get_meta(CACHE_META).ok()??).ok()?;
    (s.token_id == token_id && store::now() - s.at < STATUS_TTL).then_some(s)
}

/// Forget the cached check (after login or logout).
pub fn clear_cache(store: &Store) -> crate::Result<()> {
    store.set_meta(CACHE_META, "")
}

/// Find the token and check it, reusing a check younger than 30 s.
pub async fn status(store: &Store, secrets: &Secrets, api: &str, fresh: bool) -> Status {
    let Some((source, token)) = find_token(secrets) else {
        let reason = if gh_installed() {
            "GitHub isn't set up: run `omx github login` (or `gh auth login`)."
        } else {
            "GitHub isn't set up: run `omx github login`."
        };
        return Status {
            at: store::now(),
            source: None,
            account: None,
            error: reason.into(),
            token_id: String::new(),
        };
    };
    let id = token_id(&token);
    if !fresh && let Some(s) = cached(store, &id) {
        return s;
    }
    let s = match check(&token, api).await {
        Ok(a) => Status {
            at: store::now(),
            source: Some(source),
            account: Some(a),
            error: String::new(),
            token_id: id,
        },
        Err(e) => Status {
            at: store::now(),
            source: Some(source),
            account: None,
            error: e.0,
            token_id: id,
        },
    };
    if let Ok(json) = serde_json::to_string(&s) {
        let _ = store.set_meta(CACHE_META, &json);
    }
    s
}

fn remote_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^(?:https://(?:[^@/]+@)?github\.com/|git@github\.com:|ssh://git@github\.com/)([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+?)(?:\.git)?/?$",
        )
        .unwrap()
    })
}

/// `owner/repo` of a GitHub remote URL.
pub fn repo_of(remote: &str) -> Option<String> {
    let c = remote_re().captures(remote.trim())?;
    Some(format!("{}/{}", &c[1], &c[2]))
}

/// The first GitHub remote of a repository: (name, url).
pub fn github_remote(dir: &Path) -> Option<(String, String)> {
    let out = git_command(dir, None, &["remote", "-v"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let mut remotes: Vec<(String, String)> = text
        .lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let (name, url) = (parts.next()?, parts.next()?);
            repo_of(url).map(|_| (name.to_string(), url.to_string()))
        })
        .collect();
    remotes.sort_by_key(|(n, _)| n != "origin");
    remotes.into_iter().next()
}

/// The one-line warning for `omx` at startup: the project has a GitHub
/// remote and the sign-in doesn't work (or lacks the `repo` scope).
pub fn startup_warning(status: &Status, remote: &str) -> Option<String> {
    let repo = repo_of(remote).unwrap_or_else(|| remote.to_string());
    if !status.ok() {
        return Some(format!(
            "GitHub ({repo}): {} See `omx github status`.",
            status.error
        ));
    }
    let w = &status.account.as_ref()?.warning;
    (!w.is_empty()).then(|| format!("GitHub ({repo}): {w}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn remotes() {
        for (url, repo) in [
            ("https://github.com/acme/tool.git", Some("acme/tool")),
            ("https://user@github.com/acme/tool", Some("acme/tool")),
            ("git@github.com:acme/tool.git", Some("acme/tool")),
            ("ssh://git@github.com/acme/tool.git", Some("acme/tool")),
            ("https://gitlab.com/acme/tool.git", None),
            ("https://github.com.evil.example/acme/tool", None),
        ] {
            assert_eq!(repo_of(url).as_deref(), repo, "{url}");
        }
    }

    #[test]
    fn scopes() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            scope_notes(Some(&s(&["repo", "workflow"]))),
            (String::new(), String::new())
        );
        assert!(
            scope_notes(Some(&s(&["public_repo"])))
                .0
                .contains("public repositories only")
        );
        assert!(
            scope_notes(Some(&s(&["gist"])))
                .0
                .contains("missing the 'repo' scope")
        );
        let (w, h) = scope_notes(None);
        assert!(w.is_empty() && h.contains("Fine-grained token"));
    }

    #[test]
    fn git_gets_the_token_only_through_gh() {
        let dir = tempfile::tempdir().unwrap();
        let c = git_command(dir.path(), Some("ghp_secret"), &["push", "origin"]);
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            args,
            [
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "credential.helper=",
                "-c",
                "credential.helper=!gh auth git-credential",
                "push",
                "origin"
            ]
        );
        let envs: Vec<(String, Option<String>)> = c
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();
        assert!(envs.contains(&("GH_TOKEN".into(), Some("ghp_secret".into()))));
        assert!(
            !envs
                .iter()
                .any(|(k, _)| k == "GITHUB_TOKEN" || k == TOKEN_ENV)
        );
        let plain = git_command(dir.path(), None, &["status"]);
        assert!(!plain.get_envs().any(|(k, _)| k == "GH_TOKEN"));
        assert!(
            !plain
                .get_args()
                .any(|a| a.to_string_lossy().contains("credential"))
        );
    }

    #[test]
    fn startup_warnings() {
        let ok = Status {
            at: 0.0,
            source: Some(Source::Saved),
            account: Some(Account {
                login: "me".into(),
                ..Default::default()
            }),
            error: String::new(),
            token_id: String::new(),
        };
        assert_eq!(startup_warning(&ok, "git@github.com:a/b.git"), None);
        let mut scoped = ok.clone();
        scoped.account.as_mut().unwrap().warning = "missing repo".into();
        assert_eq!(
            startup_warning(&scoped, "git@github.com:a/b.git").unwrap(),
            "GitHub (a/b): missing repo"
        );
        let bad = Status {
            account: None,
            error: "GitHub refused the token.".into(),
            ..ok
        };
        assert!(
            startup_warning(&bad, "https://github.com/a/b")
                .unwrap()
                .starts_with("GitHub (a/b): GitHub refused")
        );
    }

    /// A one-shot HTTP server: answers each connection with the next response.
    fn serve(responses: Vec<String>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for r in responses {
                let Ok((mut s, _)) = l.accept() else { return };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let _ = s.write_all(r.as_bytes());
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn reply(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    const TOKEN: &str = "ghp_0123456789abcdefghijABCDEFGHIJ";

    #[tokio::test]
    async fn check_reads_login_and_scopes() {
        let (api, seen) = serve(vec![reply(
            "200 OK",
            "x-oauth-scopes: gist, read:org\r\n",
            r#"{"login": "octo", "name": "Octo Cat", "id": 42}"#,
        )]);
        let a = check(TOKEN, &api).await.unwrap();
        assert_eq!((a.login.as_str(), a.id), ("octo", Some(42)));
        assert_eq!(
            a.scopes.as_deref(),
            Some(&["gist".to_string(), "read:org".to_string()][..])
        );
        assert!(a.warning.contains("'repo' scope"));
        let req = seen.lock().unwrap()[0].clone();
        assert!(req.starts_with("get /user "));
        assert!(req.contains(&format!("authorization: bearer {}", TOKEN.to_lowercase())));
        assert!(req.contains("x-github-api-version: 2022-11-28"));
    }

    #[tokio::test]
    async fn check_errors() {
        assert!(
            check("not a token", "http://127.0.0.1:1")
                .await
                .unwrap_err()
                .0
                .contains("doesn't look like")
        );
        let (api, _) = serve(vec![reply(
            "401 Unauthorized",
            "",
            r#"{"message": "Bad credentials"}"#,
        )]);
        assert!(
            check(TOKEN, &api)
                .await
                .unwrap_err()
                .0
                .contains("refused the token")
        );
        // a redirect to another host is never followed (the token would go along)
        let (api, _) = serve(vec![reply(
            "302 Found",
            "location: http://example.invalid/user\r\n",
            "",
        )]);
        let e = check(TOKEN, &api).await.unwrap_err().0;
        assert!(e.contains("Couldn't reach GitHub"), "{e}");
        assert!(e.contains("redirect"), "{e}");
    }

    #[test]
    fn cached_time_reads_back_exactly() {
        // serde_json parses this one ULP off without its float_roundtrip
        // feature, which made the cache test fail now and then
        let at = 1796497029.6811361_f64;
        let back: f64 = serde_json::from_str(&serde_json::to_string(&at).unwrap()).unwrap();
        assert_eq!(back.to_bits(), at.to_bits());
    }

    #[tokio::test]
    async fn status_is_cached_for_the_same_token() {
        let store = Store::open_in_memory().unwrap();
        let mut secrets = Secrets::default();
        secrets.set(TOKEN_ENV, TOKEN).unwrap();
        // one answer only: the second status must come from the cache
        let (api, seen) = serve(vec![reply(
            "200 OK",
            "x-oauth-scopes: repo\r\n",
            r#"{"login": "octo", "id": 1}"#,
        )]);
        let a = status(&store, &secrets, &api, false).await;
        assert!(a.ok() && a.source == Some(Source::Saved), "{a:?}");
        let b = status(&store, &secrets, &api, false).await;
        assert_eq!(a, b);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // another token isn't served the old result
        secrets
            .set(TOKEN_ENV, "ghp_another0123456789abcdefghij")
            .unwrap();
        let c = status(&store, &secrets, &api, false).await;
        assert!(!c.ok());
        clear_cache(&store).unwrap();
        assert!(cached(&store, &a.token_id).is_none());
    }
}
