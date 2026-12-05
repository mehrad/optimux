//! `omx github` end to end, with a fake GitHub API on loopback and a fake
//! `gh` that is signed out (the machine's own gh sign-in never leaks in).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    bin: PathBuf,
}

fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("omx-home");
    let repo = root.join("alpha");
    let bin = root.join("bin");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        )
    };
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/acme/alpha.git",
    ]);
    Env {
        home,
        repo,
        bin,
        _dir: dir,
    }
}

impl Env {
    fn omx(&self, args: &[&str], stdin: &str, api: &str) -> Output {
        let path = format!(
            "{}:/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin",
            self.bin.display()
        );
        let mut child = Command::new(env!("CARGO_BIN_EXE_omx"))
            .args(args)
            .current_dir(&self.repo)
            .env("OMX_HOME", &self.home)
            .env("OMX_GITHUB_API", api)
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Answers each connection with the next response; records the requests.
fn api(responses: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for r in responses {
            let Ok((mut s, _)) = l.accept() else { return };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).to_string());
            let _ = s.write_all(r.as_bytes());
        }
    });
    (format!("http://{addr}"), seen)
}

fn user(scopes: &str) -> String {
    let body = r#"{"login": "octo", "name": "Octo Cat", "id": 7}"#;
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-oauth-scopes: {scopes}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn refused() -> String {
    let body = r#"{"message": "Bad credentials"}"#;
    format!(
        "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

const TOKEN: &str = "ghp_0123456789abcdefghijABCDEFGHIJ";

#[test]
fn login_status_logout() {
    let e = setup();
    let none = e.omx(&["github", "status"], "", "http://127.0.0.1:1");
    assert!(
        text(&none).contains("GitHub isn't set up"),
        "{}",
        text(&none)
    );
    assert!(
        text(&none).contains("This project: origin → acme/alpha"),
        "{}",
        text(&none)
    );

    let (url, seen) = api(vec![user("public_repo"), user("repo, workflow")]);
    let login = e.omx(&["github", "login"], &format!("{TOKEN}\n"), &url);
    let out = text(&login);
    assert!(login.status.success(), "{out}");
    assert!(out.contains("Signed in as octo"), "{out}");
    assert!(out.contains("public repositories only"), "{out}");
    assert!(
        std::fs::read_to_string(e.home.join("secrets.env"))
            .unwrap()
            .contains(&format!("OMX_GITHUB_TOKEN={TOKEN}"))
    );
    let req = seen.lock().unwrap()[0].to_lowercase();
    assert!(
        req.contains("x-github-api-version: 2022-11-28") && req.contains("authorization: bearer")
    );

    let status = text(&e.omx(&["github", "status"], "", &url));
    assert!(
        status.contains("Signed in as octo (Octo Cat) with the token saved in omx"),
        "{status}"
    );
    assert!(status.contains("Token scopes: repo, workflow"), "{status}");

    let logout = text(&e.omx(&["github", "logout"], "", &url));
    assert!(logout.contains("Removed the GitHub token"), "{logout}");
    assert!(
        !std::fs::read_to_string(e.home.join("secrets.env"))
            .unwrap()
            .contains("OMX_GITHUB_TOKEN")
    );
}

#[test]
fn a_refused_token_is_not_saved() {
    let e = setup();
    let (url, _) = api(vec![refused()]);
    let o = e.omx(&["github", "login"], &format!("{TOKEN}\n"), &url);
    assert!(!o.status.success());
    assert!(text(&o).contains("refused the token"), "{}", text(&o));
    assert!(
        !e.home.join("secrets.env").exists()
            || !std::fs::read_to_string(e.home.join("secrets.env"))
                .unwrap()
                .contains(TOKEN)
    );
}

#[test]
fn the_chat_warns_at_startup_when_the_sign_in_fails() {
    let e = setup();
    std::fs::create_dir_all(&e.home).unwrap();
    std::fs::write(
        e.home.join("config.toml"),
        "[routing]\nconductor = \"off\"\nsimple = \"acme/a\"\ncomplex = \"acme/b\"\n\n[models.\"acme/a\"]\n\n[models.\"acme/b\"]\n",
    )
    .unwrap();
    std::fs::write(
        e.home.join("secrets.env"),
        format!("OMX_GITHUB_TOKEN={TOKEN}\n"),
    )
    .unwrap();
    let (url, _) = api(vec![refused()]);
    let out = text(&e.omx(&[], "/exit\n", &url));
    let line = out
        .lines()
        .find(|l| l.starts_with("GitHub (acme/alpha)"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(line.contains("refused the token"), "{line}");
}
