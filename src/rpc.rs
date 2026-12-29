//! Codex app-server uses one JSON-RPC message per line, without a jsonrpc field.
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::timeout,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Integer(i64),
    String(String),
}

#[derive(Debug)]
pub struct NoActiveTurn;

impl std::fmt::Display for NoActiveTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Codex turn/steer: no active turn to steer")
    }
}

impl std::error::Error for NoActiveTurn {}

pub struct Client {
    child: Child,
    pub interactive: bool,
    pub key_override: Option<String>,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    diagnostics: Option<JoinHandle<String>>,
    next_id: u64,
    events: VecDeque<Value>,
}

// Dropping a bare JoinHandle detaches the task. Esc and quit should instead
// drop the in-flight client (and its kill_on_drop child).
pub struct Warmup(JoinHandle<Result<Client>>);

impl Warmup {
    pub fn start(cwd: PathBuf) -> Self {
        Self(tokio::spawn(async move { Client::start(&cwd, true).await }))
    }
}

impl Drop for Warmup {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn codex_path() -> PathBuf {
    if let Some(path) = std::env::var_os("TSH_CODEX").filter(|p| !p.is_empty()) {
        return path.into();
    }
    // Prefer the desktop runtime so both clients use the same model cache version.
    if let Some(path) = std::env::var_os("CODEX_APP_RUNTIME_CLI_PATH").map(PathBuf::from)
        && path.is_absolute()
        && path.is_file()
    {
        return path;
    }
    #[cfg(target_os = "macos")]
    {
        let bundled = Path::new(
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
        );
        if bundled.is_file() {
            return bundled.into();
        }
    }
    "codex".into()
}

impl Client {
    pub async fn for_chat(cwd: &Path, warmup: Option<Warmup>) -> Result<Self> {
        if let Some(mut warmup) = warmup {
            // Retry a failed background launch on demand. If the user already
            // waited for initialization, don't make them wait through it twice.
            let finished = warmup.0.is_finished();
            match (&mut warmup.0).await? {
                Ok(mut client) => {
                    if client.child.try_wait()?.is_none() {
                        return Ok(client);
                    }
                }
                Err(error) if !finished => return Err(error),
                Err(_) => {}
            }
        }
        Self::start(cwd, true).await
    }

    pub async fn start(cwd: &Path, interactive: bool) -> Result<Self> {
        let api_key = std::env::var("CODEX_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self::launch(codex_path(), cwd, interactive, api_key, None).await
    }

    // A running process cannot inherit a newly found or typed credential. Start
    // a candidate server and keep the current one alive until replay succeeds.
    pub async fn with_key(&self, cwd: &Path, name: &str, value: &str) -> Result<Self> {
        let api_key = std::env::var("CODEX_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self::launch(
            codex_path(),
            cwd,
            self.interactive,
            api_key,
            Some((name, value)),
        )
        .await
    }

    pub async fn launch(
        executable: PathBuf,
        cwd: &Path,
        interactive: bool,
        api_key: Option<String>,
        credential: Option<(&str, &str)>,
    ) -> Result<Self> {
        let mut command = Command::new(&executable);
        command.args(["app-server", "--listen", "stdio://"]);
        if api_key.is_some() {
            // The standalone server doesn't enable env-key login. Never put the key in argv.
            command.args(["-c", r#"cli_auth_credentials_store="ephemeral""#]);
            command.env_remove("CODEX_API_KEY");
        }
        if let Some((_, value)) = credential {
            command.env(crate::credentials::OVERRIDE, value);
        }
        let mut child = command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!(
                "Failed to start {} app-server. Install the Codex CLI or set TSH_CODEX to its path",
                executable.display()
            ))?;

        // Drain stderr separately so server logs can't corrupt the terminal or block stdout.
        let mut stderr = child.stderr.take().unwrap();
        let diagnostics = tokio::spawn(async move {
            let mut tail = VecDeque::new();
            let mut bytes = [0; 4096];
            while let Ok(n @ 1..) = stderr.read(&mut bytes).await {
                tail.extend(&bytes[..n]);
                tail.drain(..tail.len().saturating_sub(4096));
            }
            String::from_utf8_lossy(tail.make_contiguous())
                .trim()
                .replace(char::is_control, " ")
        });
        let mut client = Self {
            interactive,
            key_override: credential.map(|(name, _)| name.to_owned()),
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            diagnostics: Some(diagnostics),
            next_id: 0,
            events: VecDeque::new(),
        };
        client
            .call(
                "initialize",
                json!({
                    "clientInfo": {"name":"turtleshell","version":env!("CARGO_PKG_VERSION")},
                    "capabilities": {
                        "experimentalApi":true, "requiredHumanApproval":interactive,
                        "mcpServerOpenaiFormElicitation":true
                    }
                }),
            )
            .await?;
        client.send(json!({"method":"initialized"})).await?;
        if let Some(key) = api_key {
            let config = client
                .call("config/read", json!({"includeLayers":false}))
                .await?;
            ensure!(
                config["config"]["cli_auth_credentials_store"] == "ephemeral",
                "Codex did not enable in-memory credentials. Refusing to persist CODEX_API_KEY"
            );
            client
                .call(
                    "account/login/start",
                    json!({"type":"apiKey","apiKey":key.trim()}),
                )
                .await?;
        }
        Ok(client)
    }

    pub async fn send(&mut self, message: Value) -> Result<()> {
        let mut line = serde_json::to_vec(&message)?;
        line.push(b'\n');
        self.input
            .write_all(&line)
            .await
            .context("Failed to write to codex app-server")
    }

    async fn read(&mut self) -> Result<Value> {
        // next_line preserves partially read messages if tokio::select! cancels this read.
        let Some(line) = self.output.next_line().await? else {
            let diagnostics = self
                .diagnostics
                .take()
                .context("Codex app-server disconnected")?;
            let detail = timeout(Duration::from_secs(1), diagnostics)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            bail!("Codex app-server closed its output. {detail}");
        };
        serde_json::from_str(&line).context("Invalid JSON from codex app-server")
    }

    // There is only one outstanding client call. Server requests have an independent
    // ID space and can arrive (along with notifications) before the matching result.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id":id,"method":method,"params":params}))
            .await?;
        timeout(Duration::from_secs(60), async {
            loop {
                let mut message = self.read().await?;
                if message["method"].is_string() {
                    self.events.push_back(message);
                    continue;
                }
                ensure!(
                    message["id"] == id,
                    "Unexpected response ID from Codex for {method}"
                );
                if let Some(error) = message.get("error") {
                    // Only an explicit rejection is safe to retry as a new turn.
                    if method == "turn/steer"
                        && error["code"] == -32600
                        && matches!(
                            error["message"].as_str(),
                            Some("no active turn to steer" | "no active turn")
                        )
                    {
                        return Err(NoActiveTurn.into());
                    }
                    bail!(
                        "Codex {method}: {}",
                        error["message"].as_str().unwrap_or("unknown error")
                    );
                }
                return message
                    .get_mut("result")
                    .map(Value::take)
                    .with_context(|| format!("Missing Codex {method} result"));
            }
        })
        .await
        .with_context(|| format!("Timed out waiting for Codex {method}"))?
    }

    // Preserve other threads' notifications and requests while a temporary
    // compaction thread completes. Only the line read is cancelled on timeout.
    pub async fn next_for_thread(&mut self, id: &str) -> Result<Value> {
        let belongs = |e: &Value| e["params"]["threadId"] == id && e.get("id").is_none();
        if let Some(i) = self.events.iter().position(belongs) {
            return Ok(self.events.remove(i).unwrap());
        }
        loop {
            let event = self.read().await?;
            if belongs(&event) {
                return Ok(event);
            }
            self.events.push_back(event);
        }
    }

    pub async fn next_event(&mut self) -> Result<Value> {
        if let Some(event) = self.events.pop_front() {
            return Ok(event);
        }
        self.read().await
    }

    pub async fn shutdown(mut self) -> Result<()> {
        drop(self.input);
        // Keep draining the pipe while Codex finishes an active turn on EOF.
        let exit = async {
            let mut stdout = self.output.into_inner();
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
            self.child.wait().await
        };
        match timeout(Duration::from_secs(3), exit).await {
            Ok(status) => {
                let status = status?;
                ensure!(status.success(), "codex app-server exited with {status}");
            }
            Err(_) => self.child.kill().await?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn cancelling_first_send_aborts_initialization() {
        let warmup = Warmup(tokio::spawn(std::future::pending()));
        let task = warmup.0.abort_handle();
        let connect = Client::for_chat(Path::new("."), Some(warmup));
        // Poll once, then drop the pending connection as Esc would.
        assert!(connect.now_or_never().is_none());
        tokio::task::yield_now().await;
        assert!(task.is_finished());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn first_send_reuses_the_warm_client_with_current_settings() {
        use crate::session::{
            Permissions, SessionInfo,
            tests::{client, requests},
        };

        let dir = tempfile::tempdir().unwrap();
        let server = client(
            &dir,
            r#"
receive
echo '{"id":2,"result":{"thread":{"id":"t"},"model":"chosen"}}'
receive
echo '{"id":3,"result":{}}'
receive
echo '{"id":4,"result":{"turn":{"id":"first"}}}'
"#,
        )
        .await;
        let warmup = Warmup(tokio::spawn(async move { Ok(server) }));
        let mut info = SessionInfo::initial(dir.path().into(), None, None, None);
        info.model = "chosen".into();
        info.permissions = Some(Permissions::Workspace);
        let mut session = info.start(Some(warmup), None).await.unwrap();
        session.start_turn("hello".into()).await.unwrap();
        session.shutdown().await.unwrap();

        let sent = requests(&dir);
        assert_eq!(
            sent.iter().map(|m| &m["method"]).collect::<Vec<_>>(),
            [
                "initialize",
                "initialized",
                "thread/start",
                "thread/settings/update",
                "turn/start"
            ]
        );
        assert_eq!(sent[2]["params"]["model"], "chosen");
        assert_eq!(sent[3]["params"]["sandboxPolicy"]["type"], "workspaceWrite");
    }
}
