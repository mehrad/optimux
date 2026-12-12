//! ChatGPT subscription access through the local Codex App Server.

use std::collections::VecDeque;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use omx_core::llm::genai_provider::GenaiProvider;
use omx_core::llm::{
    ChatRequest, Completion, LlmError, Provider, Sink, StreamEvent, ToolCall, Usage,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const BUNDLED: &str = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex";
const RPC_TIMEOUT: Duration = Duration::from_secs(20);

pub fn executable() -> Option<PathBuf> {
    env::var_os("PATH")
        .into_iter()
        .flat_map(|path| env::split_paths(&path).collect::<Vec<_>>())
        .filter(|path| path.is_absolute())
        .map(|path| path.join("codex"))
        .chain(std::iter::once(PathBuf::from(BUNDLED)))
        .find(|path| path.is_file())
}

struct Server {
    child: Child,
    workdir: tempfile::TempDir,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    next: u64,
    notifications: VecDeque<Value>,
}

impl Server {
    async fn start(executable: &Path, home: &Path) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700).recursive(true).create(home)?;
        let metadata = home.symlink_metadata()?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            bail!("Codex needs a private directory at {}", home.display());
        }
        let workdir = tempfile::tempdir()?;
        let mut child = Command::new(executable)
            .args([
                "app-server",
                "--listen",
                "stdio://",
                "--disable",
                "shell_tool",
                "--disable",
                "unified_exec",
                "--disable",
                "hooks",
                "--disable",
                "plugins",
                "-c",
                "web_search=\"disabled\"",
            ])
            .current_dir(workdir.path())
            .env_clear()
            .envs(
                ["HOME", "PATH", "LANG", "TMPDIR"]
                    .into_iter()
                    .filter_map(|name| env::var_os(name).map(|value| (name, value))),
            )
            .env("CODEX_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Could not start Codex App Server")?;
        let input = child.stdin.take().context("Codex stdin unavailable")?;
        let output =
            BufReader::new(child.stdout.take().context("Codex stdout unavailable")?).lines();
        let mut server = Self {
            child,
            workdir,
            input,
            output,
            next: 1,
            notifications: VecDeque::new(),
        };
        if let Err(error) = server.initialize().await {
            let _ = server.child.kill().await;
            return Err(error);
        }
        Ok(server)
    }

    async fn initialize(&mut self) -> Result<()> {
        self.rpc(
            "initialize",
            json!({"clientInfo":{"name":"omx","title":"OMX","version":env!("CARGO_PKG_VERSION")}}),
        )
        .await?;
        self.send(json!({"method":"initialized"})).await
    }

    async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.input.write_all(&bytes).await?;
        self.input.flush().await?;
        Ok(())
    }

    async fn next_event(&mut self) -> Result<Value> {
        match self.notifications.pop_front() {
            Some(event) => Ok(event),
            None => self.receive().await,
        }
    }

    async fn receive(&mut self) -> Result<Value> {
        loop {
            let line = self
                .output
                .next_line()
                .await?
                .context("Codex App Server disconnected")?;
            let message: Value =
                serde_json::from_str(&line).context("Codex sent malformed JSON")?;
            if let Some(id) = message
                .get("id")
                .filter(|_| message.get("method").is_some())
            {
                // OMX executes all proposed actions through its own tool policy.
                self.send(json!({"id":id,"error":{"code":-32601,"message":"Action unavailable in the isolated Codex turn"}})).await?;
                continue;
            }
            return Ok(message);
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        timeout(RPC_TIMEOUT, async {
            self.send(json!({"id":id,"method":method,"params":params}))
                .await?;
            loop {
                let message = self.receive().await?;
                if message["id"].as_u64() != Some(id) {
                    if matches!(
                        message["method"].as_str(),
                        Some(
                            "account/login/completed"
                                | "turn/completed"
                                | "thread/tokenUsage/updated"
                                | "item/completed"
                        )
                    ) {
                        self.notifications.push_back(message);
                    }
                    continue;
                }
                if message.get("error").is_some() {
                    bail!("Codex rejected {method}");
                }
                return message
                    .get("result")
                    .cloned()
                    .context("Codex reply missing result");
            }
        })
        .await
        .with_context(|| format!("Codex timed out during {method}"))?
    }

    async fn signed_in(&mut self) -> Result<bool> {
        let account = self
            .rpc("account/read", json!({"refreshToken": false}))
            .await?;
        Ok(account["account"]["type"] == "chatgpt")
    }
}

pub async fn models(omx_home: &Path, executable: &Path, login: bool) -> Result<Vec<String>> {
    let mut server = Server::start(executable, &omx_home.join("codex")).await?;
    let result = list_models(&mut server, login).await;
    // Reap the child before opening the terminal picker. On macOS a late
    // SIGCHLD can interrupt dialoguer's read and be interpreted as Ctrl-C.
    let stopped = server
        .child
        .kill()
        .await
        .context("Could not stop Codex App Server");
    let models = result?;
    stopped?;
    Ok(models)
}

async fn list_models(server: &mut Server, login: bool) -> Result<Vec<String>> {
    if !server.signed_in().await? {
        if !login {
            bail!("ChatGPT sign-in required. Open /init models and choose ChatGPT via Codex.");
        }
        let interactive_browser =
            env::var_os("OMX_NO_BROWSER").is_none() && env::var_os("SSH_CONNECTION").is_none();
        let kind = if interactive_browser {
            "chatgpt"
        } else {
            "chatgptDeviceCode"
        };
        let info = server
            .rpc("account/login/start", json!({"type":kind}))
            .await?;
        let id = info["loginId"].as_str().context("Missing Codex login ID")?;
        if kind == "chatgpt" {
            let url = info["authUrl"].as_str().context("Missing login URL")?;
            println!("Open this URL to sign in with ChatGPT\n{url}");
        } else {
            let url = info["verificationUrl"]
                .as_str()
                .context("Missing verification URL")?;
            let code = info["userCode"].as_str().context("Missing device code")?;
            println!("Open {url} and enter {code} to sign in with ChatGPT.");
        }
        let result = timeout(Duration::from_secs(180), async {
            loop {
                let message = server.next_event().await?;
                if message["method"] == "account/login/completed"
                    && message["params"]["loginId"].as_str() == Some(id)
                {
                    if message["params"]["success"] == true {
                        return Ok(());
                    }
                    bail!("ChatGPT sign-in did not complete.");
                }
            }
        })
        .await;
        match result {
            Ok(result) => result?,
            Err(_) => {
                let _ = server
                    .rpc("account/login/cancel", json!({"loginId":id}))
                    .await;
                bail!("ChatGPT sign-in timed out.");
            }
        }
        if !server.signed_in().await? {
            bail!("Codex did not report a ChatGPT account.");
        }
    }
    let mut out = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let models = server
            .rpc("model/list", json!({"cursor":cursor,"limit":100}))
            .await?;
        let data = models["data"]
            .as_array()
            .context("Codex did not return models")?;
        out.extend(
            data.iter()
                .filter(|item| item["hidden"] != true)
                .filter_map(|item| item["model"].as_str().map(str::to_owned)),
        );
        let next = &models["nextCursor"];
        if next.is_null() || *next == cursor {
            break;
        }
        cursor = next.clone();
    }
    if out.is_empty() {
        bail!("Codex did not list any eligible models.");
    }
    Ok(out)
}

pub struct ChatProvider {
    pub api: GenaiProvider,
    pub omx_home: PathBuf,
}

#[async_trait]
impl Provider for ChatProvider {
    async fn stream(&self, req: &ChatRequest, sink: Sink<'_>) -> Result<Completion, LlmError> {
        let Some(model) = req.model.strip_prefix("codex/") else {
            return self.api.stream(req, sink).await;
        };
        let result = timeout(
            req.options.timeout.unwrap_or(Duration::from_secs(150)),
            self.complete_on_codex(req, model, sink),
        )
        .await;
        match result {
            Ok(Ok(completion)) => Ok(completion),
            Ok(Err(error)) => {
                let mut error = LlmError::new(error.to_string());
                // Never repeat a possibly submitted subscription turn after a disconnect.
                error.streamed = true;
                Err(error)
            }
            Err(_) => {
                let mut error = LlmError::timed_out("The Codex turn timed out.");
                error.streamed = true;
                Err(error)
            }
        }
    }
}

impl ChatProvider {
    async fn complete_on_codex(
        &self,
        req: &ChatRequest,
        model: &str,
        sink: Sink<'_>,
    ) -> Result<Completion> {
        let executable = executable()
            .context("Codex CLI unavailable. Open /init models to change providers.")?;
        self.complete_with_executable(req, model, &executable, sink)
            .await
    }

    async fn complete_with_executable(
        &self,
        req: &ChatRequest,
        model: &str,
        executable: &Path,
        sink: Sink<'_>,
    ) -> Result<Completion> {
        let mut server = Server::start(executable, &self.omx_home.join("codex")).await?;
        if !server.signed_in().await? {
            bail!("ChatGPT sign-in required. Open /init models and choose ChatGPT via Codex.");
        }
        let workdir = server.workdir.path().to_path_buf();
        let begun = server.rpc("thread/start", json!({
            "model":model, "cwd":workdir, "ephemeral":true, "sandbox":"read-only", "approvalPolicy":"never",
            "baseInstructions":"You are one model in OMX. Use the given messages and tool schemas. Return either a final text answer or a request for OMX to run one listed tool. The argument field must be a JSON object encoded as a string. Do not use your own tools."
        })).await?;
        let thread = begun["thread"]["id"]
            .as_str()
            .context("Missing Codex thread ID")?;
        let content = serde_json::to_string(&json!({"messages":req.messages,"tools":req.tools}))?;
        let started = server.rpc("turn/start", json!({
            "threadId":thread,"input":[{"type":"text","text":content}], "model":model,
            "approvalPolicy":"never", "sandboxPolicy":{"type":"readOnly","networkAccess":false},
            "outputSchema":{
                "type":"object","properties":{"text":{"type":"string"},"tool":{"type":"string"},"arguments":{"type":"string"}},
                "required":["text","tool","arguments"],"additionalProperties":false
            }
        })).await?;
        let turn = started["turn"]["id"]
            .as_str()
            .context("Missing Codex turn ID")?;
        let mut usage = None;
        let mut answer = String::new();
        loop {
            let event = server.next_event().await?;
            let p = &event["params"];
            if p["threadId"].as_str() != Some(thread) {
                continue;
            }
            match event["method"].as_str() {
                Some("item/completed") if p["turnId"].as_str() == Some(turn) => {
                    let item = &p["item"];
                    if item["type"] == "agentMessage"
                        && item["phase"] != "commentary"
                        && let Some(text) = item["text"].as_str()
                    {
                        answer = text.to_owned();
                    }
                }
                Some("thread/tokenUsage/updated") if p["turnId"].as_str() == Some(turn) => {
                    let totals = &p["tokenUsage"]["total"];
                    if let (Some(input), Some(output)) = (
                        totals["inputTokens"].as_u64(),
                        totals["outputTokens"].as_u64(),
                    ) {
                        usage = Some(Usage {
                            prompt_tokens: input,
                            completion_tokens: output,
                            cached_tokens: totals["cachedInputTokens"].as_u64().unwrap_or_default(),
                            cache_write_tokens: totals["cacheWriteInputTokens"]
                                .as_u64()
                                .unwrap_or_default(),
                            reasoning_tokens: totals["reasoningOutputTokens"]
                                .as_u64()
                                .unwrap_or_default(),
                        });
                    }
                }
                Some("turn/completed") if p["turn"]["id"].as_str() == Some(turn) => {
                    if p["turn"]["status"] != "completed" {
                        bail!(
                            "Codex turn ended before producing an answer. Check ChatGPT sign-in or plan allowance."
                        );
                    }
                    let mut completed = decode(&answer, req)?;
                    completed.usage = usage;
                    if !completed.text.is_empty() {
                        sink(StreamEvent::Text(completed.text.clone()));
                    }
                    if let Some(tool) = completed.tool_calls.first() {
                        sink(StreamEvent::ToolCall {
                            name: tool.name.clone(),
                        });
                    }
                    return Ok(completed);
                }
                _ => {}
            }
        }
    }
}

fn decode(answer: &str, req: &ChatRequest) -> Result<Completion> {
    let value: Value =
        serde_json::from_str(answer).context("Codex did not return an OMX response")?;
    let tool = value["tool"].as_str().unwrap_or("");
    if tool.is_empty() {
        return Ok(Completion {
            text: value["text"]
                .as_str()
                .context("Missing Codex response text")?
                .to_owned(),
            ..Default::default()
        });
    }
    if !req.tools.iter().any(|t| t.name == tool) {
        bail!("Codex requested a tool that is unavailable to this agent.");
    }
    let arguments = value["arguments"]
        .as_str()
        .context("Missing tool arguments")?;
    if !serde_json::from_str::<Value>(arguments)?.is_object() {
        bail!("Codex returned invalid tool arguments.");
    }
    Ok(Completion {
        tool_calls: vec![ToolCall {
            id: omx_core::tiers::new_id("cx"),
            name: tool.to_owned(),
            arguments: arguments.to_owned(),
            thought_signatures: Vec::new(),
        }],
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use omx_core::llm::ToolSpec;

    #[tokio::test]
    async fn fake_app_server_yields_one_answer_and_one_usage_snapshot() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("fake-codex");
        std::fs::write(&executable, r####"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt"}}}' ;;
        *'"method":"thread/start"'*)
            case "$line" in *'"sandbox":"read-only"'*) ;; *) exit 1 ;; esac
            printf '%s\n' '{"id":3,"result":{"thread":{"id":"t"}}}' ;;
        *'"method":"turn/start"'*)
            printf '%s\n' '{"method":"thread/tokenUsage/updated","params":{"threadId":"t","turnId":"u","tokenUsage":{"total":{"inputTokens":10,"outputTokens":2}}}}'
            printf '%s\n' '{"id":4,"result":{"turn":{"id":"u"}}}'
            printf '%s\n' '{"method":"item/completed","params":{"threadId":"other","turnId":"u","item":{"type":"agentMessage","text":"unrelated"}}}'
            printf '%s\n' '{"method":"item/completed","params":{"threadId":"t","turnId":"u","item":{"type":"agentMessage","text":"{\"text\":\"finished\",\"tool\":\"\",\"arguments\":\"{}\"}"}}}'
            printf '%s\n' '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}' ;;
    esac
done
"####).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let provider = ChatProvider {
            api: GenaiProvider::new(),
            omx_home: dir.path().into(),
        };
        let req = ChatRequest {
            model: "codex/test".into(),
            messages: Vec::new(),
            tools: Vec::new(),
            options: Default::default(),
        };
        let done = timeout(
            Duration::from_secs(5),
            provider.complete_with_executable(&req, "test", &executable, &mut |_| {}),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(done.text, "finished");
        assert_eq!(done.usage.unwrap().prompt_tokens, 10);
    }

    #[test]
    fn structured_codex_output_only_requests_allowed_tools() {
        let mut req = ChatRequest {
            model: "codex/test".into(),
            messages: Vec::new(),
            tools: Vec::new(),
            options: Default::default(),
        };
        let answer = r#"{"text":"","tool":"execute_bash","arguments":"{}"}"#;
        assert!(decode(answer, &req).is_err());
        req.tools.push(ToolSpec {
            name: "execute_bash".into(),
            description: String::new(),
            parameters: Value::Null,
        });
        assert_eq!(
            decode(answer, &req).unwrap().tool_calls[0].name,
            "execute_bash"
        );
        let text = r#"{"text":"complete","tool":"","arguments":"{}"}"#;
        assert_eq!(decode(text, &req).unwrap().text, "complete");
    }
}
