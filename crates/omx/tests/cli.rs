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

/// Provider keys a developer's shell may hold; tests start without them.
const PROVIDER_KEYS: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "DEEPSEEK_API_KEY",
];

impl Env {
    fn omx(&self, args: &[&str], stdin: &str) -> Output {
        self.omx_with(args, stdin, &[])
    }

    /// Run omx with only `vars` as provider keys, and an Optimux home that
    /// doesn't exist unless a test makes it (never the real ~/.optimux).
    fn omx_with(&self, args: &[&str], stdin: &str, vars: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_omx"));
        cmd.args(args)
            .current_dir(&self.repo)
            .env("OMX_HOME", &self.home)
            .env("OPTIMUX_HOME", self.root.join("optimux"))
            .env("NO_COLOR", "1");
        for k in PROVIDER_KEYS {
            cmd.env_remove(k);
        }
        for (k, v) in vars {
            cmd.env(k, v);
        }
        let mut child = cmd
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
    // the model knows it is omx, and the router it runs in
    let first = seen[0].to_string();
    assert!(first.contains("About omx (you)"), "{first}");
    assert!(
        first.contains("Now: Conductor: off. Simple: acme/coder. Complex: acme/coder-pro. This reply: acme/coder (simple)."),
        "{first}"
    );
    let usage = ok(&e.omx(&["usage", "--project"], ""));
    assert!(usage.contains("Usage · alpha"), "{usage}");
    assert!(
        usage.contains("Savings: spent $0.0022; all on acme/coder-pro would have cost $0.02"),
        "{usage}"
    );
}

#[test]
fn retired_chatgpt_routing_requires_explicit_setup_and_keeps_history() {
    let e = setup();
    write_config(&e.home, "http://127.0.0.1:1");
    let path = e.home.join("config.toml");
    let old = config_of(&e).replace(
        "complex = \"acme/coder-pro\"",
        "complex = \"codex/old-model\"",
    ) + "\n[models.\"codex/old-model\"]\n";
    std::fs::write(&path, &old).unwrap();

    assert!(e.omx(&["usage"], "").status.success());
    let stopped = e.omx_with(&[], "hello\n", &[("OPENAI_API_KEY", "sk-test-0123456789")]);
    assert!(!stopped.status.success());
    assert!(text(&stopped).contains("ChatGPT subscription sign-in has been removed"));
    assert_eq!(config_of(&e), old);

    ok(&e.omx_with(
        &["init"],
        "1\n\n\n\nopenai/gpt-5-mini\n",
        &[("OPENAI_API_KEY", "sk-test-0123456789")],
    ));
    let migrated = config_of(&e);
    assert!(migrated.contains("complex = \"openai/gpt-5-mini\""));
    assert!(migrated.contains("simple = \"acme/coder\""));
    assert!(!migrated.contains("codex/"));
    assert!(e.omx(&[], "/exit\n").status.success());
}

#[test]
fn retired_chatgpt_model_cannot_be_selected_or_used_as_a_project_override() {
    let e = setup();
    write_config(&e.home, "http://127.0.0.1:1");
    let before = config_of(&e);
    let out = ok(&e.omx(
        &[],
        "/model codex/test\n/router complex codex/test\n/exit\n",
    ));
    assert_eq!(
        out.matches("ChatGPT subscription sign-in has been removed")
            .count(),
        2
    );
    assert_eq!(config_of(&e), before);
    let result = e.omx(&["bench", "--model", "codex/test", "--yes"], "");
    assert!(!result.status.success());
    assert!(text(&result).contains("ChatGPT subscription sign-in has been removed"));

    let project = e.repo.join(".omx");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("config.toml"),
        "[routing]\ncomplex = \"codex/test\"\n",
    )
    .unwrap();
    let stopped = e.omx(&[], "hello\n");
    assert!(!stopped.status.success());
    assert!(text(&stopped).contains("Choose a replacement in the project config"));
    assert_eq!(config_of(&e), before);
}

#[test]
fn router_commands_change_and_save_the_models() {
    let e = setup();
    write_config(&e.home, "http://127.0.0.1:1");
    let script = "/router\n/conductor acme/coder\n/router simple openai/gpt-5-mini\n\
                  /router complex nope\n/router complex zork/x\n/router simple\n/router mystery\n/exit\n";
    let out = ok(&e.omx_with(&[], script, &[("OPENAI_API_KEY", "sk-test-0123456789")]));
    assert!(out.contains("Your router"), "{out}");
    assert!(out.contains("use provider/model"), "{out}");
    assert!(out.contains("omx doesn't know zork yet"), "{out}");
    assert!(
        out.contains("pick a model: /router simple <provider/model>"),
        "{out}"
    );
    assert!(
        out.contains("Use /router conductor|simple|complex"),
        "{out}"
    );
    let config = config_of(&e);
    assert!(config.contains("conductor = \"acme/coder\""), "{config}");
    assert!(
        config.contains("simple = \"openai/gpt-5-mini\""),
        "{config}"
    );
    assert!(config.contains("complex = \"acme/coder-pro\""), "{config}");
    // a model of a provider with no key isn't picked without a terminal
    let out = ok(&e.omx(
        &[],
        "/router complex gemini/gemini-3.1-pro-preview\n/conductor off\n/exit\n",
    ));
    assert!(out.contains("GEMINI_API_KEY isn't set"), "{out}");
    let config = config_of(&e);
    assert!(config.contains("conductor = \"off\""), "{config}");
    assert!(config.contains("complex = \"acme/coder-pro\""), "{config}");
}

fn config_of(e: &Env) -> String {
    std::fs::read_to_string(e.home.join("config.toml")).unwrap_or_default()
}

#[test]
fn first_run_with_nothing_and_no_input_explains_what_to_do() {
    let e = setup();
    let o = e.omx(&[], "");
    assert!(!o.status.success());
    let out = text(&o);
    assert!(
        out.contains("Provider") && out.contains("omx init"),
        "{out}"
    );
    assert!(out.contains("OPENAI_API_KEY"), "{out}");
}

#[test]
fn first_run_uses_a_key_from_the_environment_without_asking() {
    let e = setup();
    let out = ok(&e.omx_with(&[], "/exit\n", &[("GEMINI_API_KEY", "gm-0123456789")]));
    assert!(
        out.contains("Set up omx with Google Gemini (GEMINI_API_KEY)"),
        "{out}"
    );
    assert!(!out.contains("Provider"), "no questions: {out}");
    assert!(out.contains("Type /help"), "the chat started: {out}");
    let config = config_of(&e);
    assert!(
        config.contains("complex = \"gemini/gemini-3.1-pro-preview\""),
        "{config}"
    );
    // the key stays in the environment; omx doesn't copy it
    let secrets = std::fs::read_to_string(e.home.join("secrets.env")).unwrap_or_default();
    assert!(!secrets.contains("gm-0123456789"), "{secrets}");
    // set up once: the next run just starts
    let again = ok(&e.omx_with(&[], "/exit\n", &[("GEMINI_API_KEY", "gm-0123456789")]));
    assert!(!again.contains("Set up omx"), "{again}");
}

#[test]
fn first_run_prefers_another_key_over_claude() {
    let e = setup();
    let out = ok(&e.omx_with(
        &[],
        "/exit\n",
        &[
            ("ANTHROPIC_API_KEY", "sk-ant-0123456789"),
            ("DEEPSEEK_API_KEY", "ds-0123456789"),
        ],
    ));
    assert!(out.contains("Set up omx with DeepSeek"), "{out}");
    assert!(!out.contains("Anthropic's terms"), "{out}");
}

#[test]
fn first_run_asks_before_using_a_claude_key() {
    let e = setup();
    let claude = [("ANTHROPIC_API_KEY", "sk-ant-0123456789")];
    // declined: falls back to the provider question; input ends there
    let no = e.omx_with(&[], "n\n", &claude);
    let out = text(&no);
    assert!(!no.status.success(), "{out}");
    assert!(out.contains("Anthropic's terms"), "{out}");
    assert!(out.contains("Provider"), "{out}");
    assert!(!config_of(&e).contains("claude"), "nothing saved");
    // accepted
    let out = ok(&e.omx_with(&[], "y\n/exit\n", &claude));
    assert!(out.contains("Set up omx with Anthropic"), "{out}");
    assert!(
        config_of(&e).contains("complex = \"anthropic/claude-opus-5-5\""),
        "{}",
        config_of(&e)
    );
}

#[test]
fn first_run_with_nothing_asks_one_provider_and_key_question() {
    let e = setup();
    // OpenAI is the default; then the key; then the chat
    let out = ok(&e.omx(&[], "\nsk-test-0123456789\n/exit\n"));
    assert_eq!(out.matches("Provider [").count(), 1, "{out}");
    assert!(!out.contains("model ["), "no model questions: {out}");
    assert!(out.contains("Set up omx with OpenAI"), "{out}");
    assert!(out.contains("Type /help"), "{out}");
    let secrets = std::fs::read_to_string(e.home.join("secrets.env")).unwrap();
    assert!(
        secrets.contains("OPENAI_API_KEY=sk-test-0123456789"),
        "{secrets}"
    );
    assert!(config_of(&e).contains("complex = \"openai/gpt-5.6\""));
}

#[test]
fn first_run_copies_an_optimux_home() {
    let e = setup();
    let src = e.root.join("optimux");
    std::fs::create_dir_all(src.join("config")).unwrap();
    std::fs::write(
        src.join("config/routing.json"),
        r#"{"conductor_model": "off", "simple_model": "deepseek/deepseek-chat", "complex_model": "deepseek/deepseek-reasoner"}"#,
    )
    .unwrap();
    std::fs::write(src.join("secrets.env"), "DEEPSEEK_API_KEY=ds-0123456789\n").unwrap();
    // an environment key is ignored when Optimux's setup is complete
    let out = ok(&e.omx_with(&[], "/exit\n", &[("OPENAI_API_KEY", "sk-0123456789")]));
    assert!(out.contains("Copied your Optimux setup"), "{out}");
    assert!(!out.contains("Set up omx with"), "{out}");
    assert!(out.contains("deepseek/deepseek-reasoner"), "{out}");
    let secrets = std::fs::read_to_string(e.home.join("secrets.env")).unwrap();
    assert!(
        secrets.contains("DEEPSEEK_API_KEY=ds-0123456789"),
        "{secrets}"
    );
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
    // Anthropic; key; default models (all priced in the bundled list)
    let out = ok(&e.omx(&["init"], "4\nsk-ant-test-0123456789\n\n\n\n"));
    assert!(out.contains("Saved"), "{out}");
    assert!(out.contains("Anthropic's terms"), "{out}");
    let config = std::fs::read_to_string(e.home.join("config.toml")).unwrap();
    assert!(
        config.contains("complex = \"anthropic/claude-opus-5-5\""),
        "{config}"
    );
    assert!(!config.contains("input_cost_per_mtok"), "{config}");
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

/// The config of `write_config` with `acme/coder` as the Conductor.
fn write_config_with_conductor(home: &Path, base: &str) {
    write_config(home, base);
    let path = home.join("config.toml");
    let config = std::fs::read_to_string(&path)
        .unwrap()
        .replace(r#"conductor = "off""#, r#"conductor = "acme/coder""#);
    std::fs::write(path, config).unwrap();
}

const SMALL_SUITE: &str = r#"
name = "small"

[[case]]
id = "greet"
expect = "chat"
prompt = "hi"

[[case]]
id = "lookup"
expect = "simple"
prompt = "list the files"

[[case]]
id = "refactor"
expect = "complex"
prompt = "refactor everything"
"#;

#[test]
fn bench_scores_the_conductor_and_report_draws_it() {
    let e = setup();
    // one call at a time, so the answers come in the suite's order;
    // the third is wrong (complex expected)
    let (base, seen) = fake_server(vec![
        text_sse(r#"{"complexity": "chat"}"#),
        text_sse(r#"{"complexity": "simple"}"#),
        text_sse(r#"{"complexity": "simple"}"#),
    ]);
    write_config_with_conductor(&e.home, &base);
    let suite = e.root.join("small.toml");
    std::fs::write(&suite, SMALL_SUITE).unwrap();
    let suite = suite.to_str().unwrap();

    // without --yes and no terminal it won't spend money
    let refused = e.omx(&["bench", "--suite", suite], "");
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(text(&refused).contains("--yes"), "{}", text(&refused));

    let out = ok(&e.omx(
        &[
            "bench",
            "--suite",
            suite,
            "--concurrency",
            "1",
            "--yes",
            "--json",
        ],
        "",
    ));
    let v: Value = serde_json::from_str(&out).unwrap();
    let score = &v[0]["score"];
    assert_eq!(score["correct"], 2, "{out}");
    assert_eq!(score["under"], 1, "{out}");
    assert_eq!(v[0]["run"]["conductor"], "acme/coder");
    assert_eq!(seen.lock().unwrap().len(), 3);

    // the calls show in usage, under "bench"
    let usage = ok(&e.omx(&["usage"], ""));
    assert!(usage.contains("bench"), "{usage}");

    let report = ok(&e.omx(&["report"], ""));
    for want in [
        "Routing benchmark",
        "67% right (2/3)",
        "under-routed 1",
        "[1]",
        "refactor",
        "complex → simple",
        "Spending",
    ] {
        assert!(report.contains(want), "{want}: {report}");
    }
    // piped: plain ASCII, no escapes
    assert!(
        !report.contains('\x1b') && !report.contains('█'),
        "{report}"
    );

    let json = ok(&e.omx(&["report", "--json", "--days", "7"], ""));
    let r: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(r["days"], 7);
    assert_eq!(r["bench_runs"].as_array().unwrap().len(), 1);
    assert_eq!(r["daily"].as_array().unwrap().len(), 7);
}

#[test]
fn report_with_nothing_yet() {
    let e = setup();
    let out = ok(&e.omx(&["report", "--project"], ""));
    assert!(out.contains("No requests in this period."), "{out}");
    assert!(out.contains("No model calls in this period."), "{out}");
    assert!(out.contains("`omx bench`"), "{out}");
}

#[test]
fn report_browse_needs_a_terminal() {
    let e = setup();
    let o = e.omx(&["report", "--browse"], "");
    assert!(!o.status.success());
    let out = text(&o);
    assert!(out.contains("--browse needs a terminal"), "{out}");
    assert!(out.contains("--top N"), "{out}");
}

fn named_tool_call_sse(name: &str, args: Value) -> String {
    chunk(
        json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}),
        None,
    ) + &chunk(json!({}), Some("tool_calls"))
        + &usage_chunk()
}

#[test]
fn the_chat_reads_omx_stats_and_draws_a_chart() {
    let e = setup();
    let answer = "Your cost by model:\n```chart\n{\"type\": \"bar\", \"unit\": \"$\", \"labels\": [\"acme/coder\", \"acme/coder-pro\"], \"values\": [0.002, 0.02]}\n```\nMost went to the strong model.";
    let (base, seen) = fake_server(vec![
        named_tool_call_sse("omx_stats", json!({"days": 7})),
        text_sse(answer),
    ]);
    write_config(&e.home, &base);
    let out = ok(&e.omx(&[], "chart my cost by model\n/exit\n"));
    // no question asked, the numbers read
    assert!(
        out.contains("Reading omx's numbers: the last 7 days"),
        "{out}"
    );
    assert!(!out.contains("[y/N]"), "{out}");
    // the chart is drawn (plain ASCII when piped), its JSON isn't printed
    assert!(out.contains("Your cost by model:"), "{out}");
    assert!(out.contains("acme/coder-pro #"), "{out}");
    assert!(out.contains("$0.02"), "{out}");
    assert!(!out.contains("\"type\""), "{out}");
    assert!(out.contains("Most went to the strong model."), "{out}");
    // the model got the numbers and was told about charts
    let sent = seen.lock().unwrap();
    let system = sent[0]["messages"][0]["content"].as_str().unwrap_or("");
    assert!(system.contains("```chart"), "{system}");
    let tools: Vec<&str> = sent[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(tools.contains(&"omx_stats"), "{tools:?}");
    let result = sent[1]["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(
        result.contains("daily") && result.contains("dollars"),
        "{result}"
    );
}
