//! One MCP server (a process or an HTTP endpoint) and the request/response plumbing around it
//! (port of `McpServer` and `_StdioTransport` in `tools/mcp/client.py`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clite_core::{Config, Paths, Tool, ToolContext, tool_error, tool_result};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::http::{DEFAULT_HTTP_TIMEOUT_SECONDS, HttpTransport, clip};
use super::sampling::{self, SamplingSettings};
use super::tool::{McpTool, ToolKind};
use super::{McpPrompt, PROTOCOL_VERSION, py_str, tool_name, truthy};

pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CALL_TIMEOUT_SECONDS: f64 = 60.0;
/// A dead server is revived on the next connect; repeated failures back off.
pub const RECONNECT_BASE_DELAY_SECONDS: f64 = 5.0;
pub const RECONNECT_MAX_DELAY_SECONDS: f64 = 300.0;

/// Anything that stops an MCP server from answering: bad spec, dead process, HTTP error.
#[derive(Debug, Clone, PartialEq)]
pub struct McpError(pub String);

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for McpError {}

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>;
type Reply = Arc<dyn Fn(Value) + Send + Sync>;

/// State the transports' reader tasks share with the server.
struct Shared {
    name: String,
    home: PathBuf,
    pending: Pending,
    tools_changed: AtomicBool,
    resources_stale: AtomicBool,
    sampling: SamplingSettings,
    /// Sampling requests answered (or refused) on this connection.
    sampling_used: AtomicU32,
    /// Sampling requests being answered now: a request of ours that waits on the server is not
    /// timed out while the server waits on us (the user may be reading an approval card).
    sampling_in_flight: Arc<AtomicUsize>,
    sampling_last: Mutex<Option<Instant>>,
}

impl Shared {
    /// Whether a sampling request is being answered, or was answered within `window`.
    fn sampling_busy(&self, window: Duration) -> bool {
        self.sampling_in_flight.load(Ordering::SeqCst) > 0
            || self.sampling_last.lock().unwrap().is_some_and(|at| at.elapsed() < window)
    }

    /// A message from the server: a reply, a request, or a notification.
    fn handle_incoming(self: &Arc<Self>, message: Value, reply: &Reply) {
        if message.get("method").is_some() {
            self.handle_server_message(message, reply);
            return;
        }
        let Some(id) = message.get("id").and_then(Value::as_i64) else { return };
        if let Some(waiter) = self.pending.lock().unwrap().remove(&id) {
            let _ = waiter.send(message);
        }
    }

    fn handle_server_message(self: &Arc<Self>, message: Value, reply: &Reply) {
        let method = message.get("method").map(py_str).unwrap_or_default();
        let Some(id) = message.get("id").cloned() else {
            if method == "notifications/tools/list_changed" {
                // The running session keeps the tools it was built with; the next one re-reads.
                self.tools_changed.store(true, Ordering::SeqCst);
                tracing::info!(
                    "mcp server {} changed its tool list; it applies to the next session",
                    self.name
                );
            } else if method == "notifications/resources/list_changed" {
                self.resources_stale.store(true, Ordering::SeqCst);
            }
            return;
        };
        if method == "ping" {
            reply(json!({"jsonrpc": "2.0", "id": id, "result": {}}));
        } else if method == "sampling/createMessage" && self.sampling.enabled {
            self.answer_sampling(id, message.get("params").cloned().unwrap_or_else(|| json!({})), reply);
        } else {
            // sampling, roots, elicitation: capabilities this client did not announce
            reply(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("{method} is not supported by this client")},
            }));
        }
    }

    /// Answer a sampling request in the background: the model call (and the user's approval)
    /// must not hold up the reader, which also carries the replies we wait for.
    fn answer_sampling(self: &Arc<Self>, id: Value, params: Value, reply: &Reply) {
        let error = |code: i64, message: String| json!({"jsonrpc": "2.0", "id": id.clone(), "error": {"code": code, "message": message}});
        if self.sampling_used.fetch_add(1, Ordering::SeqCst) >= self.sampling.max_requests {
            reply(error(
                -32603,
                format!(
                    "this client answers at most {} sampling requests per connection",
                    self.sampling.max_requests
                ),
            ));
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            reply(error(-32603, "sampling is not available right now".into()));
            return;
        };
        self.sampling_in_flight.fetch_add(1, Ordering::SeqCst);
        let shared = self.clone();
        let reply = reply.clone();
        handle.spawn(async move {
            let outcome =
                sampling::create_message(&shared.home, &shared.name, &shared.sampling, &params).await;
            *shared.sampling_last.lock().unwrap() = Some(Instant::now());
            let answer = match outcome {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err((code, message)) => {
                    tracing::info!("mcp server {}: sampling request refused: {message}", shared.name);
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                }
            };
            reply(answer);
            shared.sampling_in_flight.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn fail_pending(&self) {
        self.pending.lock().unwrap().clear();
    }
}

/// One server process and the line-delimited JSON-RPC around it.
struct StdioTransport {
    outgoing: mpsc::UnboundedSender<String>,
    alive: Arc<AtomicBool>,
    child: Mutex<Option<tokio::process::Child>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    stderr_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl StdioTransport {
    fn start(server: &McpServer, shared: Arc<Shared>) -> Result<Self, McpError> {
        let name = &server.name;
        let spec = &server.spec;
        let command = spec.get("command").map(py_str).filter(|c| !c.is_empty() && c != "None");
        let Some(command) = command else {
            return Err(McpError(format!("mcp server '{name}' has no command and no url")));
        };
        let args: Vec<String> = spec
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(py_str).collect())
            .unwrap_or_default();
        let child_env = server.child_env()?;
        let mut cmd = tokio::process::Command::new(clite_tools::env::program(&command));
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env_clear()
            .envs(child_env);
        if let Some(cwd) = spec.get("cwd").map(py_str).filter(|c| !c.is_empty() && c != "None") {
            cmd.current_dir(cwd);
        }
        let mut child =
            cmd.spawn().map_err(|e| McpError(format!("could not start mcp server '{name}': {e}")))?;
        let stdin = child.stdin.take().ok_or_else(|| McpError(format!("mcp server '{name}': no stdin")))?;
        let stdout =
            child.stdout.take().ok_or_else(|| McpError(format!("mcp server '{name}': no stdout")))?;
        let stderr = child.stderr.take();
        let alive = Arc::new(AtomicBool::new(true));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();

        // Writer: one JSON message per line.
        let writer_alive = alive.clone();
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    writer_alive.store(false, Ordering::SeqCst);
                    break;
                }
            }
            // Dropping stdin closes the server's input.
        });

        // Reader: replies, requests and notifications.
        let reader_alive = alive.clone();
        let reply_tx = tx.clone();
        let reply: Reply = Arc::new(move |message: Value| {
            let _ = reply_tx.send(message.to_string());
        });
        let reader_name = name.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(message) if message.is_object() => shared.handle_incoming(message, &reply),
                    Ok(_) => {}
                    Err(_) => {
                        tracing::debug!("mcp server {reader_name} wrote a non-JSON line: {}", clip(line, 200))
                    }
                }
            }
            // The server is gone: wake everything still waiting.
            reader_alive.store(false, Ordering::SeqCst);
            shared.fail_pending();
        });

        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        let stderr_task = stderr.map(|stderr| {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut t = tail.lock().unwrap();
                    t.push(line.trim_end().to_string());
                    if t.len() > 20 {
                        t.remove(0);
                    }
                }
            })
        });
        Ok(StdioTransport {
            outgoing: tx,
            alive,
            child: Mutex::new(Some(child)),
            stderr_tail,
            stderr_task: Mutex::new(stderr_task),
        })
    }

    fn send(&self, message: &Value, name: &str) -> Result<(), McpError> {
        if !self.is_alive() {
            return Err(McpError(format!("mcp server '{name}' is not running")));
        }
        self.outgoing
            .send(message.to_string())
            .map_err(|_| McpError(format!("mcp server '{name}' closed its input")))
    }

    fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        let mut guard = self.child.lock().unwrap();
        match guard.as_mut().map(|c| c.try_wait()) {
            Some(Ok(None)) => true,
            _ => {
                self.alive.store(false, Ordering::SeqCst);
                false
            }
        }
    }

    async fn stderr_hint(&self) -> String {
        // stdout EOF can precede the stderr reader's last lines.
        let task = self.stderr_task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        }
        let tail = self.stderr_tail.lock().unwrap();
        if tail.is_empty() {
            return String::new();
        }
        let start = tail.len().saturating_sub(3);
        format!(" (stderr: {})", tail[start..].join(" | "))
    }

    fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child {
            // Closing stdin (the writer ends when every sender is gone) lets a polite server exit;
            // a server still running two seconds later is killed.
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn(async move {
                        if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                            let _ = child.kill().await;
                        }
                    });
                }
                Err(_) => {
                    let _ = child.start_kill();
                }
            }
        }
    }
}

enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

#[derive(Default)]
struct ServerState {
    tools: Vec<Value>,
    resources: Vec<Value>,
    prompts: Vec<McpPrompt>,
    capabilities: Map<String, Value>,
    server_info: Map<String, Value>,
    registered: Vec<Arc<dyn Tool>>,
    failures: u32,
    retry_after: Option<Instant>,
}

/// One MCP server and the request/response plumbing around it.
pub struct McpServer {
    pub name: String,
    pub spec: Value,
    pub timeout: Duration,
    paths: Paths,
    config: Config,
    shared: Arc<Shared>,
    transport: Mutex<Option<Arc<Transport>>>,
    next_id: AtomicI64,
    state: Mutex<ServerState>,
}

impl McpServer {
    pub fn new(name: &str, spec: Value, paths: &Paths, config: &Config) -> Arc<Self> {
        let is_http = spec.get("url").is_some_and(truthy) && !spec.get("command").is_some_and(truthy);
        let default = if is_http { DEFAULT_HTTP_TIMEOUT_SECONDS } else { DEFAULT_CALL_TIMEOUT_SECONDS };
        let seconds = spec
            .get("timeout")
            .and_then(|t| t.as_f64().or_else(|| t.as_str().and_then(|s| s.parse().ok())))
            .filter(|t| *t > 0.0)
            .unwrap_or(default);
        Arc::new(McpServer {
            name: name.to_string(),
            timeout: Duration::from_secs_f64(seconds),
            paths: paths.clone(),
            config: config.clone(),
            shared: Arc::new(Shared {
                name: name.to_string(),
                home: paths.home.clone(),
                pending: Arc::default(),
                tools_changed: AtomicBool::new(false),
                resources_stale: AtomicBool::new(false),
                sampling: SamplingSettings::from_spec(&spec),
                sampling_used: AtomicU32::new(0),
                sampling_in_flight: Arc::new(AtomicUsize::new(0)),
                sampling_last: Mutex::new(None),
            }),
            transport: Mutex::new(None),
            next_id: AtomicI64::new(0),
            state: Mutex::new(ServerState::default()),
            spec,
        })
    }

    pub fn is_http(&self) -> bool {
        self.spec.get("url").is_some_and(truthy) && !self.spec.get("command").is_some_and(truthy)
    }

    /// The environment of a stdio server: the agent's own, without credentials, plus `env`.
    ///
    /// A value holding a `${NAME}` / `$NAME` reference is resolved from `.env` (as header values
    /// are), and the resolved value is redacted from what the model reads, so a token reaches the
    /// server from `.env` without being written into the config. Such a reference is a deliberate
    /// pass of a credential to this server, so the variable is set even when its name would
    /// otherwise be scrubbed; a missing variable is an error.
    pub(crate) fn child_env(&self) -> Result<Vec<(String, String)>, McpError> {
        let mut ctx = ToolContext::for_test(PathBuf::from("."), self.paths.clone());
        ctx.config = Arc::new(self.config.clone());
        let mut env = clite_tools::gate::scrubbed_env(&ctx);
        let kept: std::collections::HashSet<String> = env.iter().map(|(k, _)| k.clone()).collect();
        let removed: std::collections::HashSet<String> = std::env::vars_os()
            .filter_map(|(k, _)| k.into_string().ok())
            .filter(|k| !kept.contains(k))
            .chain(self.paths.load_secrets().into_iter().map(|(k, _)| k))
            .collect();
        let set = |env: &mut Vec<(String, String)>, k: &str, v: &str| {
            env.retain(|(ek, _)| ek != k);
            env.push((k.to_string(), v.to_string()));
        };
        if !env.iter().any(|(k, _)| k == "TERM") {
            set(&mut env, "TERM", "dumb");
        }
        set(&mut env, "PAGER", "cat");
        set(&mut env, "GIT_PAGER", "cat");
        if let Some(extra) = self.spec.get("env").and_then(Value::as_object) {
            for (k, v) in extra {
                let raw = py_str(v);
                if super::http::value_has_reference(&raw) {
                    let resolved = super::http::resolve_env_value(&self.paths, &raw, k, &self.name, true)?;
                    set(&mut env, k, &resolved);
                } else if !removed.contains(k) || self.config.get_list("terminal.env_passthrough").contains(k)
                {
                    set(&mut env, k, &raw);
                }
            }
        }
        Ok(env)
    }

    // ── process and wire ─────────────────────────────────────────────────────────────────

    /// Connect, shake hands and read the tools, resources and prompts.
    pub async fn start(self: &Arc<Self>) -> Result<(), McpError> {
        let transport = if self.is_http() {
            Transport::Http(HttpTransport::start(
                &self.name,
                &self.spec,
                &self.paths,
                self.timeout,
                self.shared.sampling_in_flight.clone(),
            )?)
        } else {
            Transport::Stdio(StdioTransport::start(self, self.shared.clone())?)
        };
        *self.transport.lock().unwrap() = Some(Arc::new(transport));
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": self.client_capabilities(),
                    "clientInfo": {"name": "clite", "version": clite_core::VERSION},
                }),
                Some(STARTUP_TIMEOUT),
            )
            .await?;
        {
            let mut st = self.state.lock().unwrap();
            st.server_info = result.get("serverInfo").and_then(Value::as_object).cloned().unwrap_or_default();
            st.capabilities =
                result.get("capabilities").and_then(Value::as_object).cloned().unwrap_or_default();
        }
        if let Some(Transport::Http(http)) = self.transport().as_deref() {
            let version = result.get("protocolVersion").map(py_str).filter(|v| !v.is_empty());
            *http.protocol_version.lock().unwrap() = Some(version.unwrap_or_else(|| PROTOCOL_VERSION.into()));
        }
        self.notify("notifications/initialized", None).await?;
        self.refresh().await
    }

    /// Re-read the tools, resources and prompts (after a change announcement).
    pub async fn refresh(&self) -> Result<(), McpError> {
        let tools = self.list_paginated("tools/list", "tools").await?;
        let resources = if self.supports("resources") {
            self.list_paginated("resources/list", "resources").await?
        } else {
            vec![]
        };
        let prompts = if self.supports("prompts") {
            self.list_paginated("prompts/list", "prompts")
                .await?
                .into_iter()
                .filter(|e| e.get("name").is_some_and(truthy))
                .map(|e| self.to_prompt(&e))
                .collect()
        } else {
            vec![]
        };
        let mut st = self.state.lock().unwrap();
        st.tools = tools;
        st.resources = resources;
        st.prompts = prompts;
        self.shared.tools_changed.store(false, Ordering::SeqCst);
        self.shared.resources_stale.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// What this client offers the server: sampling, when it is enabled for the server.
    pub fn client_capabilities(&self) -> Value {
        if self.shared.sampling.enabled { json!({"sampling": {}}) } else { json!({}) }
    }

    /// The server's `sampling:` settings.
    pub fn sampling_settings(&self) -> &SamplingSettings {
        &self.shared.sampling
    }

    fn transport(&self) -> Option<Arc<Transport>> {
        self.transport.lock().unwrap().clone()
    }

    fn supports(&self, capability: &str) -> bool {
        self.state.lock().unwrap().capabilities.get(capability).is_some_and(Value::is_object)
    }

    fn to_prompt(&self, entry: &Value) -> McpPrompt {
        McpPrompt {
            server: self.name.clone(),
            name: entry.get("name").map(py_str).unwrap_or_default(),
            description: entry.get("description").filter(|d| truthy(d)).map(py_str).unwrap_or_default(),
            arguments: entry
                .get("arguments")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter(|x| x.is_object()).cloned().collect())
                .unwrap_or_default(),
        }
    }

    async fn list_paginated(&self, method: &str, key: &str) -> Result<Vec<Value>, McpError> {
        let mut items = Vec::new();
        let mut cursor: Option<Value> = None;
        for _ in 0..50 {
            // a server that never stops paginating must not hang startup
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.request(method, params, Some(STARTUP_TIMEOUT)).await?;
            if let Some(list) = result.get(key).and_then(Value::as_array) {
                items.extend(list.iter().filter(|i| i.is_object()).cloned());
            }
            cursor = result.get("nextCursor").filter(|c| truthy(c)).cloned();
            if cursor.is_none() {
                break;
            }
        }
        Ok(items)
    }

    async fn send(&self, message: Value) -> Result<(), McpError> {
        let Some(transport) = self.transport() else {
            return Err(McpError(format!("mcp server '{}' is not connected", self.name)));
        };
        match transport.as_ref() {
            Transport::Stdio(stdio) => match stdio.send(&message, &self.name) {
                Ok(()) => Ok(()),
                Err(e) => Err(McpError(format!("{e}{}", stdio.stderr_hint().await))),
            },
            Transport::Http(http) => {
                let answer_transport = transport.clone();
                let reply_fn: Reply = Arc::new(move |answer: Value| {
                    let transport = answer_transport.clone();
                    tokio::spawn(async move {
                        if let Transport::Http(http) = transport.as_ref() {
                            let _ = http.send(&answer, &|_| {}).await;
                        }
                    });
                });
                let shared = self.shared.clone();
                // Every message the reply carries (a stream may hold server requests before the
                // answer) is handled as it arrives.
                http.send(&message, &move |incoming| shared.handle_incoming(incoming, &reply_fn)).await
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params.filter(truthy) {
            message["params"] = p;
        }
        self.send(message).await
    }

    /// One request; its `result` object (empty when the server sent something else).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        let params = if params.is_null() { json!({}) } else { params };
        let wait = timeout.unwrap_or(self.timeout);
        let outcome = async {
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
            let mut rx = rx;
            loop {
                match tokio::time::timeout(wait, &mut rx).await {
                    // The server is waiting on a sampling answer of ours: keep waiting too.
                    Err(_) if self.shared.sampling_busy(wait) => continue,
                    Err(_) => {
                        break Err(McpError(format!(
                            "mcp server '{}' did not answer {method} within {:.0}s",
                            self.name,
                            wait.as_secs_f64()
                        )));
                    }
                    Ok(Err(_)) => {
                        break Err(McpError(format!(
                            "mcp server '{}' exited{}",
                            self.name,
                            self.stderr_hint().await
                        )));
                    }
                    Ok(Ok(message)) => break Ok(message),
                }
            }
        }
        .await;
        self.shared.pending.lock().unwrap().remove(&id);
        let message = outcome?;
        if let Some(error) = message.get("error") {
            let text = error.get("message").map(py_str).unwrap_or_else(|| "error".into());
            let code = error.get("code").map(py_str).unwrap_or_else(|| "None".into());
            return Err(McpError(format!("{text} (code {code})")));
        }
        Ok(message.get("result").filter(|r| r.is_object()).cloned().unwrap_or_else(|| json!({})))
    }

    async fn stderr_hint(&self) -> String {
        match self.transport().as_deref() {
            Some(Transport::Stdio(stdio)) => stdio.stderr_hint().await,
            _ => String::new(),
        }
    }

    // ── tools ────────────────────────────────────────────────────────────────────────────

    pub async fn call_tool(&self, tool: &str, arguments: Value) -> String {
        let result =
            match self.request("tools/call", json!({"name": tool, "arguments": arguments}), None).await {
                Ok(r) => r,
                Err(e) => return tool_error(e),
            };
        let mut parts = Vec::new();
        for block in result.get("content").and_then(Value::as_array).into_iter().flatten() {
            if !block.is_object() {
                continue;
            }
            if block.get("type").and_then(Value::as_str) == Some("text") {
                parts.push(block.get("text").map(py_str).unwrap_or_default());
            } else {
                let kind = block.get("type").map(py_str).unwrap_or_else(|| "unknown".into());
                parts.push(format!("[{kind} content omitted]"));
            }
        }
        let text = parts.join("\n");
        if result.get("isError").is_some_and(truthy) {
            return tool_error(if text.is_empty() { "the tool reported an error".to_string() } else { text });
        }
        let mut payload = json!({"result": text});
        if let Some(structured) = result.get("structuredContent").filter(|s| s.is_object()) {
            payload["structured"] = structured.clone();
        }
        tool_result(payload)
    }

    /// The server's resources as a tool result, re-read live so it is never stale.
    pub async fn list_resources(&self) -> String {
        let resources = match self.list_paginated("resources/list", "resources").await {
            Ok(r) => r,
            Err(e) => return tool_error(e),
        };
        self.state.lock().unwrap().resources = resources.clone();
        if resources.is_empty() {
            return tool_result(json!({"resources": [], "note": "this server exposes no resources"}));
        }
        let or_empty = |e: &Value, k: &str| e.get(k).filter(|v| truthy(v)).cloned().unwrap_or(json!(""));
        let rows: Vec<Value> = resources
            .iter()
            .map(|e| {
                json!({
                    "uri": e.get("uri").cloned().unwrap_or(Value::Null),
                    "name": e.get("name").filter(|v| truthy(v)).or(e.get("uri")).cloned().unwrap_or(Value::Null),
                    "description": or_empty(e, "description"),
                    "mimeType": or_empty(e, "mimeType"),
                })
            })
            .collect();
        tool_result(json!({"resources": rows}))
    }

    /// Read one resource by `uri`; text contents are returned, binary is noted by type.
    pub async fn read_resource(&self, uri: &str) -> String {
        if uri.is_empty() {
            return tool_error(format!(
                "uri is required; call {} to see the available URIs",
                tool_name(&self.name, "list_resources")
            ));
        }
        let result = match self.request("resources/read", json!({"uri": uri}), None).await {
            Ok(r) => r,
            Err(e) => return tool_error(format!("could not read {uri}: {e}")),
        };
        let mut contents = Vec::new();
        for block in result.get("contents").and_then(Value::as_array).into_iter().flatten() {
            if !block.is_object() {
                continue;
            }
            let block_uri = block.get("uri").filter(|v| truthy(v)).cloned().unwrap_or(json!(uri));
            let mime = block.get("mimeType").filter(|v| truthy(v)).cloned().unwrap_or(json!(""));
            match block.get("text") {
                Some(Value::String(text)) => {
                    contents.push(json!({"uri": block_uri, "mimeType": mime, "text": text}))
                }
                _ => contents
                    .push(json!({"uri": block_uri, "mimeType": mime, "note": "non-text content omitted"})),
            }
        }
        if contents.is_empty() {
            return tool_result(json!({"uri": uri, "contents": [], "note": "the resource is empty"}));
        }
        tool_result(json!({"uri": uri, "contents": contents}))
    }

    /// Build this server's tools. Called when a session is built or refreshed, never from a
    /// notification: the tool list a session was created with stays fixed.
    pub fn register_tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        let selection = self.spec.get("tools");
        let names = |k: &str| -> Vec<String> {
            selection
                .and_then(|s| s.get(k))
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default()
        };
        let (include, exclude) = (names("include"), names("exclude"));
        let toolset = format!("mcp-{}", self.name);
        let tools = self.state.lock().unwrap().tools.clone();
        let mut registered: Vec<Arc<dyn Tool>> = Vec::new();
        for tool in &tools {
            let name = tool.get("name").map(py_str).unwrap_or_default();
            if (!include.is_empty() && !include.contains(&name)) || exclude.contains(&name) {
                continue;
            }
            let description =
                tool.get("description").filter(|d| truthy(d)).map(py_str).unwrap_or(name.clone());
            let parameters = tool
                .get("inputSchema")
                .filter(|s| truthy(s))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            registered.push(Arc::new(McpTool::new(
                self.clone(),
                tool_name(&self.name, &name),
                toolset.clone(),
                format!("[{}] {description}", self.name),
                parameters,
                ToolKind::Call(name),
            )));
        }
        if self.supports("resources") {
            let list_name = tool_name(&self.name, "list_resources");
            let read_name = tool_name(&self.name, "read_resource");
            registered.push(Arc::new(McpTool::new(
                self.clone(),
                list_name.clone(),
                toolset.clone(),
                format!(
                    "[{}] List the resources this server exposes (URIs you can read with {read_name})",
                    self.name
                ),
                json!({"type": "object", "properties": {}}),
                ToolKind::ListResources,
            )));
            registered.push(Arc::new(McpTool::new(
                self.clone(),
                read_name,
                toolset,
                format!("[{}] Read one resource by URI (from {list_name})", self.name),
                json!({
                    "type": "object",
                    "properties": {"uri": {"type": "string", "description": "The resource URI to read"}},
                    "required": ["uri"],
                }),
                ToolKind::ReadResource,
            )));
        }
        self.state.lock().unwrap().registered = registered.clone();
        registered
    }

    /// The tools registered for the sessions this server serves.
    pub fn registered(&self) -> Vec<Arc<dyn Tool>> {
        self.state.lock().unwrap().registered.clone()
    }
    pub fn registered_names(&self) -> Vec<String> {
        self.registered().iter().map(|t| t.name().to_string()).collect()
    }
    /// The tools as the server listed them (name, description, inputSchema).
    pub fn tools(&self) -> Vec<Value> {
        self.state.lock().unwrap().tools.clone()
    }
    pub fn resources(&self) -> Vec<Value> {
        self.state.lock().unwrap().resources.clone()
    }
    pub fn prompts(&self) -> Vec<McpPrompt> {
        self.state.lock().unwrap().prompts.clone()
    }
    pub fn server_info(&self) -> Map<String, Value> {
        self.state.lock().unwrap().server_info.clone()
    }
    /// Whether the server announced a new tool list since the tools were read.
    pub fn tools_changed(&self) -> bool {
        self.shared.tools_changed.load(Ordering::SeqCst)
    }

    pub fn is_alive(&self) -> bool {
        if let Some(at) = self.state.lock().unwrap().retry_after
            && Instant::now() < at
        {
            return false;
        }
        match self.transport().as_deref() {
            Some(Transport::Stdio(t)) => t.is_alive(),
            Some(Transport::Http(t)) => t.is_alive(),
            None => false,
        }
    }

    /// Fetch a prompt's messages as text. Errors become text.
    pub async fn read_prompt(&self, prompt: &str, arguments: Map<String, Value>) -> String {
        let args: Map<String, Value> =
            arguments.into_iter().filter(|(_, v)| !v.is_null() && v.as_str() != Some("")).collect();
        match self.request("prompts/get", json!({"name": prompt, "arguments": args}), None).await {
            Ok(result) => render_prompt_messages(&result),
            Err(e) => format!("Could not load prompt '{prompt}' from {}: {e}", self.name),
        }
    }

    // ── lifecycle ────────────────────────────────────────────────────────────────────────

    pub fn stop(&self) {
        let transport = self.transport.lock().unwrap().take();
        if let Some(t) = transport {
            match t.as_ref() {
                Transport::Stdio(s) => s.close(),
                Transport::Http(h) => h.close(),
            }
        }
        self.shared.fail_pending();
    }

    /// Record a failure and back off before the next attempt. Returns the delay.
    pub fn mark_failure(&self) -> Duration {
        let mut st = self.state.lock().unwrap();
        st.failures += 1;
        let delay = backoff_seconds(st.failures);
        st.retry_after = Some(Instant::now() + Duration::from_secs_f64(delay));
        Duration::from_secs_f64(delay)
    }

    pub fn clear_failure(&self) {
        let mut st = self.state.lock().unwrap();
        st.failures = 0;
        st.retry_after = None;
    }

    /// True when the backoff window has passed and the server may be dialed again.
    pub fn ready_for_retry(&self) -> bool {
        self.state.lock().unwrap().retry_after.is_none_or(|at| Instant::now() >= at)
    }

    pub fn retry_seconds_left(&self) -> f64 {
        self.state
            .lock()
            .unwrap()
            .retry_after
            .map(|at| at.saturating_duration_since(Instant::now()).as_secs_f64())
            .unwrap_or(0.0)
    }
}

/// The delay before the next attempt: base * 2^(failures-1), capped.
pub fn backoff_seconds(failures: u32) -> f64 {
    let exp = failures.saturating_sub(1).min(30) as i32;
    (RECONNECT_BASE_DELAY_SECONDS * 2f64.powi(exp)).min(RECONNECT_MAX_DELAY_SECONDS)
}

/// Turn a `prompts/get` result into one text block for the user message.
pub fn render_prompt_messages(result: &Value) -> String {
    let mut parts = Vec::new();
    let description = result.get("description").filter(|d| truthy(d)).map(py_str).unwrap_or_default();
    if !description.trim().is_empty() {
        parts.push(description.trim().to_string());
    }
    for message in result.get("messages").and_then(Value::as_array).into_iter().flatten() {
        let Some(content) = message.get("content") else { continue };
        let text = match content {
            Value::Object(o) => o.get("text").and_then(Value::as_str),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        };
        if let Some(t) = text.map(str::trim).filter(|t| !t.is_empty()) {
            parts.push(t.to_string());
        }
    }
    if parts.is_empty() { "(the prompt produced no messages)".to_string() } else { parts.join("\n\n") }
}
