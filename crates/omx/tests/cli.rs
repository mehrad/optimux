//! `omx`, `omx init`, `omx import` and `omx usage` end to end: the real
//! binary, a temporary omx home, and a fake OpenAI-compatible server.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    root: PathBuf,
}

fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("omx-home");
    let repo = root.join("alpha");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    Env {
        home,
        repo,
        root,
        _dir: dir,
    }
}

impl Env {
    fn omx(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_omx"))
            .args(args)
            .current_dir(&self.repo)
            .env("OMX_HOME", &self.home)
            .env("NO_COLOR", "1")
            .env_remove("OPTIMUX_HOME")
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

fn ok(o: &Output) -> String {
    assert!(o.status.success(), "failed: {}", text(o));
    text(o)
}

/// Serve the canned SSE bodies one per connection; record request bodies.
fn fake_server(bodies: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for body in bodies {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let end = loop {
                let n = sock.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < end + len {
                let n = sock.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            log.lock()
                .unwrap()
                .push(serde_json::from_slice(&buf[end..end + len]).unwrap_or(Value::Null));
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        }
    });
    (format!("http://{addr}/v1"), seen)
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"id": "c", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    )
}

fn usage_chunk() -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"id": "c", "object": "chat.completion.chunk", "choices": [], "usage": {"prompt_tokens": 1000, "completion_tokens": 50}})
    )
}

fn tool_call_sse(command: &str) -> String {
    let args = json!({"command": command}).to_string();
    chunk(
        json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "execute_bash", "arguments": args}}]}),
        None,
    ) + &chunk(json!({}), Some("tool_calls"))
        + &usage_chunk()
}

fn text_sse(text: &str) -> String {
    chunk(json!({"role": "assistant", "content": text}), None)
        + &chunk(json!({}), Some("stop"))
        + &usage_chunk()
}

fn write_config(home: &Path, base: &str) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            r#"[routing]
conductor = "off"
simple = "acme/coder"
complex = "acme/coder-pro"

[models."acme/coder"]
env_key = "ACME_API_KEY"
api_base = "{base}"
input_cost_per_mtok = 1.0
output_cost_per_mtok = 2.0

[models."acme/coder-pro"]
env_key = "ACME_API_KEY"
api_base = "{base}"
input_cost_per_mtok = 10.0
output_cost_per_mtok = 20.0
"#
        ),
    )
    .unwrap();
    std::fs::write(home.join("secrets.env"), "ACME_API_KEY=acme-test-key-123\n").unwrap();
}

#[test]
fn chat_runs_an_approved_command_and_records_usage() {
    let e = setup();
    let (base, seen) = fake_server(vec![
        tool_call_sse("echo hi > made.txt"),
        text_sse("Made made.txt."),
    ]);
    write_config(&e.home, &base);
    let out = ok(&e.omx(&[], "please make a file\ny\n/cost\n/exit\n"));
    assert!(out.contains("Routed to: acme/coder (simple)"), "{out}");
    assert!(out.contains("Run: echo hi > made.txt"), "{out}");
    assert!(out.contains("Made made.txt."), "{out}");
    assert_eq!(
        std::fs::read_to_string(e.repo.join("made.txt")).unwrap(),
        "hi\n"
    );
    assert!(out.contains("This chat: $0.0022 over 2 calls"), "{out}");
    // the key went to the server, the command's result came back to the model
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].to_string().contains("exit_code"), "{}", seen[1]);
    let usage = ok(&e.omx(&["usage", "--project"], ""));
    assert!(usage.contains("Usage of alpha"), "{usage}");
    assert!(
        usage.contains("Savings: spent $0.0022, acme/coder-pro would have cost $0.02"),
        "{usage}"
    );
}

#[test]
fn chat_without_routing_says_to_run_init() {
    let e = setup();
    let o = e.omx(&[], "");
    assert!(!o.status.success());
    assert!(text(&o).contains("omx init"), "{}", text(&o));
}

#[test]
fn a_declined_command_is_not_run() {
    let e = setup();
    let (base, _) = fake_server(vec![
        tool_call_sse("touch nope.txt"),
        text_sse("OK, I won't."),
    ]);
    write_config(&e.home, &base);
    let out = ok(&e.omx(&[], "make a file\nn\n"));
    assert!(out.contains("OK, I won't."), "{out}");
    assert!(!e.repo.join("nope.txt").exists());
}

#[test]
fn init_writes_config_and_a_private_key_file() {
    let e = setup();
    // Anthropic; key; default models; prices for the unlisted Complex model
    let out = ok(&e.omx(&["init"], "1\nsk-ant-test-0123456789\n\n\n\n3\n15\n"));
    assert!(out.contains("Saved"), "{out}");
    let config = std::fs::read_to_string(e.home.join("config.toml")).unwrap();
    assert!(
        config.contains("complex = \"anthropic/claude-sonnet-5-5\""),
        "{config}"
    );
    assert!(config.contains("input_cost_per_mtok = 3.0"), "{config}");
    let secrets = std::fs::read_to_string(e.home.join("secrets.env")).unwrap();
    assert!(secrets.contains("ANTHROPIC_API_KEY=sk-ant-test-0123456789"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(e.home.join("secrets.env"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn import_copies_from_an_optimux_home_once() {
    let e = setup();
    let src = e.root.join("optimux");
    std::fs::create_dir_all(src.join("config")).unwrap();
    std::fs::create_dir_all(src.join("memory/projects")).unwrap();
    std::fs::write(
        src.join("config/routing.json"),
        r#"{"conductor_model": "off", "simple_model": "gemini/gemini-3.6-flash", "complex_model": "anthropic/claude-sonnet-5-5"}"#,
    )
    .unwrap();
    std::fs::write(
        src.join("config/settings.json"),
        format!(r#"{{"projects_root": "{}"}}"#, e.root.display()),
    )
    .unwrap();
    std::fs::write(
        src.join("secrets.env"),
        "GEMINI_API_KEY=gm-0123456789\nOPTIMUX_TOKEN=web-0123456789\n",
    )
    .unwrap();
    std::fs::write(
        src.join("memory/projects/alpha.md"),
        "# alpha\n- tests: cargo test\n",
    )
    .unwrap();
    let before = std::fs::read_to_string(src.join("secrets.env")).unwrap();

    let out = ok(&e.omx(&["import", "--from", src.to_str().unwrap()], ""));
    assert!(
        out.contains("+ routing.simple = gemini/gemini-3.6-flash"),
        "{out}"
    );
    assert!(out.contains("+ project memory alpha"), "{out}");
    let mem = ok(&e.omx(&["memory", "show", "project"], ""));
    assert!(mem.contains("- tests: cargo test"), "{mem}");
    let secrets = std::fs::read_to_string(e.home.join("secrets.env")).unwrap();
    assert!(secrets.contains("GEMINI_API_KEY=gm-0123456789") && !secrets.contains("OPTIMUX_TOKEN"));
    assert_eq!(
        std::fs::read_to_string(src.join("secrets.env")).unwrap(),
        before,
        "Optimux's files are untouched"
    );
    let again = e.omx(&["import", "--from", src.to_str().unwrap()], "");
    assert!(!again.status.success() && text(&again).contains("Already imported"));
}

#[test]
fn usage_with_no_calls() {
    let e = setup();
    let out = ok(&e.omx(&["usage"], ""));
    assert!(out.contains("No model calls yet."), "{out}");
}

#[test]
fn model_commands_never_see_tokens_or_keys() {
    let e = setup();
    let (base, seen) = fake_server(vec![tool_call_sse("env"), text_sse("Done.")]);
    write_config(&e.home, &base);
    let mut child = Command::new(env!("CARGO_BIN_EXE_omx"))
        .current_dir(&e.repo)
        .env("OMX_HOME", &e.home)
        .env("NO_COLOR", "1")
        .env("GH_TOKEN", "gho_fromtheshell0123456789")
        .env("GITHUB_TOKEN", "ghp_fromtheshell0123456789")
        .env("OPENAI_API_KEY", "sk-fromtheshell0123456789")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"show the environment\ny\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let sent = seen.lock().unwrap()[1].to_string();
    assert!(sent.contains("PATH="), "the command ran: {sent}");
    for leaked in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "fromtheshell",
        "ACME_API_KEY",
        "acme-test-key",
    ] {
        assert!(!sent.contains(leaked), "{leaked} reached the model: {sent}");
    }
}
