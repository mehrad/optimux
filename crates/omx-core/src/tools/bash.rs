//! `execute_bash`: run a model's shell command (ports `core/executor.py`
//! without the sandbox, which is not part of phase 1).
//!
//! The command gets an allow-listed environment (no keys or tokens), its own
//! process group (so a timeout stops everything it started), and its output
//! is capped (start and end kept) and passed through the secret mask.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::AsyncReadExt;

use crate::config::{BASE_COMMAND_ENV, Settings, check_command_env};
use crate::security::SecretMask;

/// (head, tail) bytes kept from each stream.
pub const STDOUT_CAP: (usize, usize) = (8_000, 16_000);
pub const STDERR_CAP: (usize, usize) = (2_000, 4_000);

/// The shell models write for (process substitution, `[[ ]]`, arrays).
fn shell() -> &'static str {
    [
        "/bin/bash",
        "/usr/bin/bash",
        "/usr/local/bin/bash",
        "/opt/homebrew/bin/bash",
    ]
    .into_iter()
    .find(|p| Path::new(p).exists())
    .unwrap_or("/bin/sh")
}

/// The environment a model-run command gets: an allow-list, not a copy.
/// Keys, tokens (GH_TOKEN, GITHUB_TOKEN, OMX_*) and omx's own settings never
/// pass, even if listed in `command_env`.
pub fn command_env<I>(settings: &Settings, secret_keys: &[String], base: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut allowed: Vec<String> = BASE_COMMAND_ENV.iter().map(|s| s.to_string()).collect();
    if check_command_env(&settings.command_env, secret_keys).is_ok() {
        allowed.extend(settings.command_env.iter().cloned());
    }
    let mut env: Vec<(String, String)> = base
        .into_iter()
        .filter(|(k, _)| allowed.contains(k) || k.starts_with("LC_"))
        .collect();
    if !env.iter().any(|(k, _)| k == "PATH") {
        env.push(("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()));
    }
    let (name, email) = (settings.git_name.trim(), settings.git_email.trim());
    if !name.is_empty() && !email.is_empty() {
        for (k, v) in [
            ("GIT_AUTHOR_NAME", name),
            ("GIT_AUTHOR_EMAIL", email),
            ("GIT_COMMITTER_NAME", name),
            ("GIT_COMMITTER_EMAIL", email),
        ] {
            env.push((k.into(), v.into()));
        }
    }
    env
}

/// One output stream: the first `head` bytes, the last `tail` bytes and
/// the total, in bounded memory.
struct Capped {
    head_n: usize,
    tail_n: usize,
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

impl Capped {
    fn new((head_n, tail_n): (usize, usize)) -> Self {
        Capped {
            head_n,
            tail_n,
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
        }
    }

    fn add(&mut self, mut chunk: &[u8]) {
        self.total += chunk.len();
        let room = self.head_n.saturating_sub(self.head.len());
        if room > 0 {
            let n = room.min(chunk.len());
            self.head.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
        }
        if !chunk.is_empty() {
            self.tail.extend_from_slice(chunk);
            if self.tail.len() > self.tail_n {
                let drop = self.tail.len() - self.tail_n;
                self.tail.drain(..drop);
            }
        }
    }

    /// The kept start and end, cut on line ends unless that drops more than
    /// half of a part.
    fn parts(&self) -> (&[u8], &[u8]) {
        let (mut head, mut tail) = (&self.head[..], &self.tail[..]);
        if self.total <= head.len() + tail.len() {
            return (head, tail);
        }
        if let Some(i) = head.iter().rposition(|b| *b == b'\n')
            && i >= head.len() / 2
        {
            head = &head[..=i];
        }
        if let Some(j) = tail.iter().position(|b| *b == b'\n')
            && j < tail.len() / 2
        {
            tail = &tail[j + 1..];
        }
        (head, tail)
    }

    fn cut(&self) -> usize {
        let (h, t) = self.parts();
        self.total - h.len() - t.len()
    }

    /// The kept output with saved keys hidden; (text, keys hidden).
    fn text(&self, mask: &SecretMask) -> (String, usize) {
        let (head, tail) = self.parts();
        let cut = self.total - head.len() - tail.len();
        if cut == 0 {
            let mut all = head.to_vec();
            all.extend_from_slice(tail);
            return mask.mask(&String::from_utf8_lossy(&all), false);
        }
        let (start, n1) = mask.mask(String::from_utf8_lossy(head).trim_end_matches('\n'), true);
        let (end, n2) = mask.mask(&String::from_utf8_lossy(tail), true);
        let note = format!(
            "\n\n[... {cut} bytes of output cut here by omx ({} in all). To see a part, run the command again with \
             grep, head, tail or sed -n. ...]\n\n",
            self.total
        );
        (format!("{start}{note}{end}"), n1 + n2)
    }
}

/// What a command did, as the model sees it (JSON in the tool message).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    /// Bytes of output dropped by the cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<usize>,
    /// Saved keys hidden in the output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<usize>,
    /// Why the command was stopped ("limit"), if it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

impl ExecResult {
    fn error(msg: String, code: i32) -> Self {
        ExecResult {
            stderr: msg,
            exit_code: code,
            ..Default::default()
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    let pgid = pid as libc::pid_t;
    // SIGTERM now, SIGKILL a second later for commands that ignore it
    unsafe {
        libc::killpg(pgid, libc::SIGTERM);
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    });
}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

async fn drain<R: tokio::io::AsyncRead + Unpin>(mut r: R, buf: &mut Capped) {
    let mut chunk = vec![0u8; 65536];
    while let Ok(n) = r.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        buf.add(&chunk[..n]);
    }
}

/// Run `command` with bash in `cwd`. `timeout` 0 = no limit.
pub async fn run(
    command: &str,
    cwd: &Path,
    env: &[(String, String)],
    timeout: u32,
    mask: &SecretMask,
) -> ExecResult {
    if command.trim().is_empty() {
        return ExecResult::error("No command was given.".into(), 2);
    }
    let mut cmd = tokio::process::Command::new(shell());
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return ExecResult::error(format!("Execution error: {e}"), 1),
    };
    let pid = child.id().unwrap_or(0);
    let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let mut out = Capped::new(STDOUT_CAP);
    let mut err = Capped::new(STDERR_CAP);
    let started = Instant::now();
    let work = async {
        tokio::join!(drain(stdout, &mut out), drain(stderr, &mut err));
        child.wait().await
    };
    let status = if timeout == 0 {
        Some(work.await)
    } else {
        tokio::time::timeout(Duration::from_secs(timeout as u64), work)
            .await
            .ok()
    };
    let (stdout, h1) = out.text(mask);
    let (mut stderr, h2) = err.text(mask);
    let cut = out.cut() + err.cut();
    let mut result = ExecResult {
        stdout,
        exit_code: 0,
        cut: (cut > 0).then_some(cut),
        hidden: (h1 + h2 > 0).then_some(h1 + h2),
        ..Default::default()
    };
    match status {
        Some(Ok(s)) => {
            result.exit_code = s.code().unwrap_or(-1);
            result.stderr = stderr;
        }
        Some(Err(e)) => {
            result.exit_code = 1;
            result.stderr = format!("{stderr}Execution error: {e}");
        }
        None => {
            kill_group(pid);
            if !stderr.is_empty() {
                stderr.push('\n');
            }
            result.stderr = format!(
                "{stderr}Command timed out after {timeout}s (ran {}s; the limit is settings.command_timeout). If it \
                 needs longer, ask the user to raise that limit; don't retry the same command.",
                started.elapsed().as_secs()
            );
            result.exit_code = 124;
            result.stopped = Some("limit".into());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Secrets;

    fn env() -> Vec<(String, String)> {
        command_env(&Settings::default(), &[], std::env::vars())
    }

    #[test]
    fn the_environment_is_an_allow_list() {
        let base = vec![
            ("PATH".to_string(), "/bin".to_string()),
            ("HOME".to_string(), "/h".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), "sk-x".to_string()),
            ("GH_TOKEN".to_string(), "ghp".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp".to_string()),
            ("LC_ALL".to_string(), "C".to_string()),
            ("NODE_ENV".to_string(), "dev".to_string()),
        ];
        let mut s = Settings::default();
        let names = |e: Vec<(String, String)>| e.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(
            names(command_env(&s, &[], base.clone())),
            ["PATH", "HOME", "LC_ALL"]
        );
        s.command_env = vec!["NODE_ENV".into()];
        assert_eq!(
            names(command_env(&s, &[], base.clone())),
            ["PATH", "HOME", "LC_ALL", "NODE_ENV"]
        );
        // a token in the list makes the whole list invalid: nothing extra passes
        s.command_env = vec!["NODE_ENV".into(), "GH_TOKEN".into()];
        assert_eq!(
            names(command_env(&s, &[], base.clone())),
            ["PATH", "HOME", "LC_ALL"]
        );
        s.command_env.clear();
        s.git_name = "A".into();
        s.git_email = "a@b.c".into();
        assert!(names(command_env(&s, &[], Vec::new())).contains(&"GIT_AUTHOR_EMAIL".to_string()));
    }

    #[tokio::test]
    async fn runs_and_reports_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let r = run(
            "echo hi; echo err >&2; exit 3",
            dir.path(),
            &env(),
            10,
            &SecretMask::default(),
        )
        .await;
        assert_eq!(
            (r.stdout.as_str(), r.stderr.as_str(), r.exit_code),
            ("hi\n", "err\n", 3)
        );
        let r = run("pwd", dir.path(), &env(), 10, &SecretMask::default()).await;
        assert!(
            r.stdout
                .trim_end()
                .ends_with(dir.path().file_name().unwrap().to_str().unwrap())
        );
        let json = run("true", dir.path(), &env(), 10, &SecretMask::default())
            .await
            .to_json();
        assert_eq!(json, r#"{"stdout":"","stderr":"","exit_code":0}"#);
    }

    #[tokio::test]
    async fn keys_in_output_and_environment_are_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let key = "sk-test-0123456789abcdef";
        std::fs::write(dir.path().join(".env"), format!("K={key}\n")).unwrap();
        let mask = SecretMask::new(
            &Secrets::parse(&format!("OPENAI_API_KEY={key}\n")),
            Vec::new(),
        );
        let base = vec![
            ("PATH".to_string(), std::env::var("PATH").unwrap()),
            ("OPENAI_API_KEY".to_string(), key.to_string()),
        ];
        let env = command_env(&Settings::default(), &[], base);
        let r = run("cat .env; env", dir.path(), &env, 10, &mask).await;
        assert!(!r.stdout.contains(key), "{}", r.stdout);
        assert!(r.stdout.contains("K=••••(OPENAI_API_KEY)"));
        assert_eq!(r.hidden, Some(1));
    }

    #[tokio::test]
    async fn long_output_is_cut_in_the_middle() {
        let dir = tempfile::tempdir().unwrap();
        let r = run(
            "seq 1 20000",
            dir.path(),
            &env(),
            10,
            &SecretMask::default(),
        )
        .await;
        assert!(r.stdout.starts_with("1\n2\n") && r.stdout.trim_end().ends_with("20000"));
        assert!(r.stdout.contains("bytes of output cut here by omx"));
        assert!(r.cut.unwrap() > 50_000);
    }

    #[tokio::test]
    async fn a_command_past_its_limit_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let r = run(
            "echo started; sleep 30",
            dir.path(),
            &env(),
            1,
            &SecretMask::default(),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!((r.exit_code, r.stopped.as_deref()), (124, Some("limit")));
        assert!(r.stderr.contains("timed out after 1s"));
    }
}
