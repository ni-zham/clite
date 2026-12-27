//! One MCP server (a process or an HTTP endpoint): starting it, what it offers, and asking it
//! (port of `McpServer` in `tools/mcp/client.py`).
//!
//! The sessions of a home share one [`McpServer`], and it outlives its [`Connection`]: a
//! server that crashed, or forgot its HTTP session, is started again by the next call, for
//! every session that has its tools. One that does not start is left alone for a while.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use clite_core::{Config, Paths, Tool, ToolContext, tool_error, tool_result};
use serde_json::{Map, Value, json};

use super::approval::ApprovalPolicy;
use super::connection::Connection;
use super::http::{DEFAULT_HTTP_TIMEOUT_SECONDS, Failure};
use super::sampling::{Caller, SamplingSettings};
use super::tool::{McpTool, ToolKind};
use super::{McpPrompt, PROTOCOL_VERSION, py_str, tool_name, truthy};

pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CALL_TIMEOUT_SECONDS: f64 = 60.0;
/// A server that does not start is tried again after this long, and after twice as long each
/// time it fails again.
pub const RECONNECT_BASE_DELAY_SECONDS: f64 = 5.0;
pub const RECONNECT_MAX_DELAY_SECONDS: f64 = 300.0;
/// The most one picture in a tool result may weigh once decoded, unless the server's spec
/// says otherwise (`max_image_bytes`).
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// The most pictures one tool result (or one resource read) hands the model.
pub const MAX_IMAGES_PER_RESULT: usize = 8;

/// Anything that stops an MCP server from answering: bad spec, dead process, HTTP error.
#[derive(Debug, Clone, PartialEq)]
pub struct McpError(pub String);

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for McpError {}

/// What a server offers.
#[derive(Default)]
struct Offer {
    capabilities: Map<String, Value>,
    server_info: Map<String, Value>,
    tools: Vec<Value>,
    resources: Vec<Value>,
    prompts: Vec<McpPrompt>,
}

#[derive(Default)]
struct ServerState {
    offer: Offer,
    /// Somebody wants it to run: a call may start it again.
    wanted: bool,
    failures: u32,
    retry_after: Option<Instant>,
    last_error: String,
}

/// One MCP server (see the module docs).
pub struct McpServer {
    pub name: String,
    pub spec: Value,
    pub timeout: Duration,
    paths: Paths,
    config: Config,
    sampling: SamplingSettings,
    connection: Mutex<Option<Arc<Connection>>>,
    /// Held while it is started: who needs it meanwhile waits for that start.
    starting: tokio::sync::Mutex<()>,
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
            timeout: clite_core::seconds(seconds),
            paths: paths.clone(),
            config: config.clone(),
            sampling: SamplingSettings::from_spec(&spec),
            connection: Mutex::new(None),
            starting: tokio::sync::Mutex::new(()),
            state: Mutex::default(),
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

    // ── connecting ───────────────────────────────────────────────────────────────────────

    /// Connect, shake hands and read the tools, resources and prompts. A connection it already
    /// has is given up.
    pub async fn start(&self) -> Result<(), McpError> {
        let _one = self.starting.lock().await;
        self.state.lock().unwrap().wanted = true;
        self.connect().await
    }

    /// Make it ready for a session that is being built: start it unless it runs, and read its
    /// tools again if it announced that they changed.
    pub(super) async fn prepare(&self) -> Result<(), McpError> {
        let _one = self.starting.lock().await;
        self.state.lock().unwrap().wanted = true;
        if self.is_alive() {
            if !self.tools_changed() {
                return Ok(());
            }
            match self.refresh().await {
                Ok(()) => return Ok(()),
                Err(e) => tracing::warn!("mcp server {} could not refresh its tool list: {e}", self.name),
            }
        }
        self.connect().await
    }

    /// The connection to ask over. A server that is gone is started again first.
    async fn connected(&self) -> Result<Arc<Connection>, McpError> {
        if let Some(connection) = self.usable() {
            return Ok(connection);
        }
        let _one = self.starting.lock().await;
        if let Some(connection) = self.usable() {
            return Ok(connection); // somebody else started it meanwhile
        }
        {
            let state = self.state.lock().unwrap();
            if !state.wanted {
                return Err(McpError(format!("mcp server '{}' is not connected", self.name)));
            }
            if let Some(at) = state.retry_after.filter(|at| Instant::now() < *at) {
                return Err(McpError(format!(
                    "mcp server '{}' is down; it is tried again in {:.0}s ({})",
                    self.name,
                    at.saturating_duration_since(Instant::now()).as_secs_f64().ceil(),
                    state.last_error
                )));
            }
        }
        tracing::info!("mcp server {} is gone; starting it again", self.name);
        self.connect().await?;
        self.usable().ok_or_else(|| McpError(format!("mcp server '{}' exited", self.name)))
    }

    fn usable(&self) -> Option<Arc<Connection>> {
        self.connection.lock().unwrap().clone().filter(|c| c.is_usable())
    }

    /// Open a new connection in place of the one so far, and keep count of failures. The
    /// caller holds `starting`.
    async fn connect(&self) -> Result<(), McpError> {
        let opened = self.open().await;
        let mut state = self.state.lock().unwrap();
        match opened {
            Ok((connection, offer)) if state.wanted => {
                state.offer = offer;
                state.failures = 0;
                state.retry_after = None;
                drop(state);
                // Requests that are out on the old one still get their answer over it.
                *self.connection.lock().unwrap() = Some(connection);
                Ok(())
            }
            Ok(_) => Err(McpError(format!("mcp server '{}' was stopped", self.name))),
            Err(e) => {
                state.failures += 1;
                let delay = clite_core::seconds(backoff_seconds(state.failures));
                state.retry_after = Some(Instant::now() + delay);
                state.last_error = e.0.clone();
                Err(e)
            }
        }
    }

    async fn open(&self) -> Result<(Arc<Connection>, Offer), McpError> {
        let connection = Arc::new(Connection::open(self)?);
        let hello = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": self.client_capabilities(),
            "clientInfo": {"name": "clite", "version": clite_core::VERSION},
        });
        let answer = connection.request("initialize", &hello, STARTUP_TIMEOUT, None).await?;
        let answer = result_of(answer)?;
        let object = |key: &str| answer.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
        let version = answer.get("protocolVersion").map(py_str).filter(|v| !v.is_empty());
        connection.agreed_on(version.unwrap_or_else(|| PROTOCOL_VERSION.into()));
        connection.notify("notifications/initialized").await?;
        let offer = self.read_offer(&connection, object("capabilities"), object("serverInfo")).await?;
        Ok((connection, offer))
    }

    async fn read_offer(
        &self,
        connection: &Connection,
        capabilities: Map<String, Value>,
        server_info: Map<String, Value>,
    ) -> Result<Offer, McpError> {
        let supports = |capability: &str| capabilities.get(capability).is_some_and(Value::is_object);
        let tools = list_all(connection, "tools/list", "tools").await?;
        let resources = match supports("resources") {
            true => list_all(connection, "resources/list", "resources").await?,
            false => vec![],
        };
        let prompts = match supports("prompts") {
            true => list_all(connection, "prompts/list", "prompts").await?,
            false => vec![],
        };
        let prompts =
            prompts.iter().filter(|e| e.get("name").is_some_and(truthy)).map(|e| self.to_prompt(e)).collect();
        Ok(Offer { capabilities, server_info, tools, resources, prompts })
    }

    /// Read the tools, resources and prompts again (after a change announcement).
    async fn refresh(&self) -> Result<(), McpError> {
        let connection =
            self.usable().ok_or_else(|| McpError(format!("mcp server '{}' is not connected", self.name)))?;
        // One announced from here on is another change.
        connection.inbox.tools_changed.store(false, Ordering::SeqCst);
        let (capabilities, server_info) = {
            let offer = &self.state.lock().unwrap().offer;
            (offer.capabilities.clone(), offer.server_info.clone())
        };
        let offer = self.read_offer(&connection, capabilities, server_info).await?;
        self.state.lock().unwrap().offer = offer;
        Ok(())
    }

    /// What this client offers the server: sampling, when it is enabled for the server.
    pub fn client_capabilities(&self) -> Value {
        if self.sampling.enabled { json!({"sampling": {}}) } else { json!({}) }
    }

    /// The server's `sampling:` settings.
    pub fn sampling_settings(&self) -> &SamplingSettings {
        &self.sampling
    }

    pub(super) fn paths(&self) -> &Paths {
        &self.paths
    }

    pub(super) fn home(&self) -> &Path {
        &self.paths.home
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

    /// One request; its `result` object (empty when the server sent something else).
    async fn request(&self, method: &str, params: Value, caller: Option<Caller>) -> Result<Value, McpError> {
        let connection = self.connected().await?;
        let answer = match connection.request(method, &params, self.timeout, caller.clone()).await {
            Err(Failure::SessionLost(_)) => {
                self.connected().await?.request(method, &params, self.timeout, caller).await?
            }
            answer => answer?,
        };
        result_of(answer)
    }

    // ── tools ────────────────────────────────────────────────────────────────────────────

    pub async fn call_tool(&self, tool: &str, arguments: Value) -> String {
        self.call_tool_for(None, tool, arguments).await
    }

    /// Call a tool for the session of `ctx`, with no approval asked here: for a wrapper that put
    /// the call to the gate itself (`clite-relaydesk`). Pictures in the result reach that
    /// session's model, as from [`McpTool`](super::McpTool).
    pub async fn call_tool_in(&self, ctx: &ToolContext, tool: &str, arguments: Value) -> String {
        self.call_tool_for(Some(Arc::new(ctx.clone())), tool, arguments).await
    }

    /// The most one picture from this server may weigh once decoded: the spec's
    /// `max_image_bytes` (a positive number), or [`DEFAULT_MAX_IMAGE_BYTES`].
    fn max_image_bytes(&self) -> usize {
        self.spec
            .get("max_image_bytes")
            .and_then(|n| n.as_f64().or_else(|| n.as_str().and_then(|s| s.trim().parse().ok())))
            .filter(|n| *n >= 1.0)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_MAX_IMAGE_BYTES)
    }

    /// Call a tool for the session of `caller`: what the server asks our model meanwhile is
    /// that session's to allow and to answer.
    ///
    /// Pictures in the result (`image` blocks, and embedded `resource` blocks holding an image
    /// `blob`) are handed to that session's model with [`ToolContext::attach_image`], and the
    /// text says so in their place. With no session to hand them to, they are left out as
    /// before.
    pub(super) async fn call_tool_for(&self, caller: Option<Caller>, tool: &str, arguments: Value) -> String {
        let params = json!({"name": tool, "arguments": arguments});
        let result = match self.request("tools/call", params, caller.clone()).await {
            Ok(r) => r,
            Err(e) => return tool_error(e),
        };
        let mut images = Images::new(caller.as_deref(), self.max_image_bytes());
        let mut parts = Vec::new();
        for block in result.get("content").and_then(Value::as_array).into_iter().flatten() {
            if !block.is_object() {
                continue;
            }
            let kind = block.get("type").and_then(Value::as_str);
            if kind == Some("text") {
                parts.push(block.get("text").map(py_str).unwrap_or_default());
                continue;
            }
            // An image block keeps its bytes in `data`, an embedded resource in `blob`.
            let picture = match kind {
                Some("image") => Some((block, "data")),
                Some("resource") => block.get("resource").filter(|r| is_image_blob(r)).map(|r| (r, "blob")),
                _ => None,
            };
            match picture {
                Some((picture, field)) if images.can_attach() => {
                    parts.push(match images.take(picture, field) {
                        (n, Ok(what)) => format!("[image {n}: {what}, attached]"),
                        (n, Err(why)) => format!("[image {n}: not attached, {why}]"),
                    })
                }
                _ => {
                    let kind = block.get("type").map(py_str).unwrap_or_else(|| "unknown".into());
                    parts.push(format!("[{kind} content omitted]"));
                }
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
        let resources = match self.connected().await {
            Ok(connection) => list_all(&connection, "resources/list", "resources").await,
            Err(e) => Err(e),
        };
        let resources = match resources {
            Ok(r) => r,
            Err(e) => return tool_error(e),
        };
        self.state.lock().unwrap().offer.resources = resources.clone();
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
        self.read_resource_for(None, uri).await
    }

    /// Read one resource for the session of `caller`: an image `blob` is handed to that
    /// session's model, as pictures in a tool result are, and its entry says so. Other binary
    /// contents, and every one with no session, are noted by type.
    pub(super) async fn read_resource_for(&self, caller: Option<Caller>, uri: &str) -> String {
        if uri.is_empty() {
            return tool_error(format!(
                "uri is required; call {} to see the available URIs",
                tool_name(&self.name, "list_resources")
            ));
        }
        // The caller is only for pictures: a read is not a turn the server may ask our model in.
        let result = match self.request("resources/read", json!({"uri": uri}), None).await {
            Ok(r) => r,
            Err(e) => return tool_error(format!("could not read {uri}: {e}")),
        };
        let mut images = Images::new(caller.as_deref(), self.max_image_bytes());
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
                _ if is_image_blob(block) && images.can_attach() => {
                    let note = match images.take(block, "blob") {
                        (_, Ok(what)) => format!("image attached ({what})"),
                        (_, Err(why)) => format!("image not attached: {why}"),
                    };
                    contents.push(json!({"uri": block_uri, "mimeType": mime, "note": note}))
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

    /// This server's tools, for a session that is being built. The session keeps them: a tool
    /// list that changes later is for the next one.
    pub fn registered(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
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
        let policy = ApprovalPolicy::from_spec(&self.spec);
        let (tools, has_resources) = {
            let offer = &self.state.lock().unwrap().offer;
            (offer.tools.clone(), offer.capabilities.get("resources").is_some_and(Value::is_object))
        };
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
                tool.get("annotations").filter(|a| a.is_object()).cloned().unwrap_or(Value::Null),
                policy.clone(),
            )));
        }
        if has_resources {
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
                Value::Null,
                ApprovalPolicy::default(),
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
                Value::Null,
                ApprovalPolicy::default(),
            )));
        }
        registered
    }

    pub fn registered_names(self: &Arc<Self>) -> Vec<String> {
        self.registered().iter().map(|t| t.name().to_string()).collect()
    }
    /// The tools as the server listed them (name, description, inputSchema).
    pub fn tools(&self) -> Vec<Value> {
        self.state.lock().unwrap().offer.tools.clone()
    }
    pub fn resources(&self) -> Vec<Value> {
        self.state.lock().unwrap().offer.resources.clone()
    }
    pub fn prompts(&self) -> Vec<McpPrompt> {
        self.state.lock().unwrap().offer.prompts.clone()
    }
    pub fn server_info(&self) -> Map<String, Value> {
        self.state.lock().unwrap().offer.server_info.clone()
    }
    /// Whether the server announced a new tool list since the tools were read.
    pub fn tools_changed(&self) -> bool {
        let connection = self.connection.lock().unwrap();
        connection.as_ref().is_some_and(|c| c.inbox.tools_changed.load(Ordering::SeqCst))
    }

    pub fn is_alive(&self) -> bool {
        self.connection.lock().unwrap().as_ref().is_some_and(|c| c.is_alive())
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

    // ── the end ──────────────────────────────────────────────────────────────────────────

    /// Stop it for good: no call starts it again. Its process gets a moment to finish.
    pub fn stop(&self) {
        self.disconnect();
    }

    /// Stop it, and wait until it is gone.
    pub async fn shut_down(&self) {
        if let Some(connection) = self.disconnect() {
            connection.gone().await;
        }
    }

    fn disconnect(&self) -> Option<Arc<Connection>> {
        self.state.lock().unwrap().wanted = false;
        let connection = self.connection.lock().unwrap().take();
        if let Some(connection) = &connection {
            connection.close();
        }
        connection
    }

    /// Whether it may be started: it did not fail to a moment ago.
    pub fn ready_for_retry(&self) -> bool {
        self.state.lock().unwrap().retry_after.is_none_or(|at| Instant::now() >= at)
    }
}

/// The pictures of one tool result (or resource read) on their way to the calling session's
/// model. Each is numbered in the order it came, whether it is attached or not.
struct Images<'a> {
    caller: Option<&'a ToolContext>,
    limit: usize,
    seen: usize,
    attached: usize,
}

impl<'a> Images<'a> {
    fn new(caller: Option<&'a ToolContext>, limit: usize) -> Self {
        Images { caller, limit, seen: 0, attached: 0 }
    }

    /// Whether there is a call to attach pictures to. Outside a turn (no caller, or a caller
    /// with no call id) a picture would be dropped, so the text keeps the old placeholder.
    fn can_attach(&self) -> bool {
        self.caller.is_some_and(|c| !c.tool_call_id.is_empty())
    }

    /// Check one picture (its bytes in `field`, base64) and attach it. Gives its number and
    /// either what was attached ("image/png, 12 KB") or why it was not.
    fn take(&mut self, picture: &Value, field: &str) -> (usize, Result<String, String>) {
        self.seen += 1;
        (self.seen, self.check(picture, field))
    }

    fn check(&mut self, picture: &Value, field: &str) -> Result<String, String> {
        let raw_mime = picture.get("mimeType").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if raw_mime.is_empty() {
            return Err("no image type given".into());
        }
        let Some(mime) = image_mime(raw_mime) else {
            return Err(format!("unsupported type {raw_mime} (png, jpeg, gif and webp are)"));
        };
        if self.attached >= MAX_IMAGES_PER_RESULT {
            return Err(format!("more than {MAX_IMAGES_PER_RESULT} images in one result"));
        }
        let Some(data) = picture.get(field).and_then(Value::as_str) else {
            return Err("no image data".into());
        };
        // Some servers wrap long base64 over lines, or leave out the padding.
        let data: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let bytes = match LENIENT_BASE64.decode(data.as_bytes()) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => return Err("no image data".into()),
            Err(_) => return Err("not valid base64".into()),
        };
        if bytes.len() > self.limit {
            return Err(format!("{} is over the {} limit", human_size(bytes.len()), human_size(self.limit)));
        }
        let url = format!("data:{mime};base64,{}", STANDARD.encode(&bytes));
        if let Some(caller) = self.caller {
            caller.attach_image(json!({"type": "image_url", "image_url": {"url": url}}));
        }
        self.attached += 1;
        Ok(format!("{mime}, {}", human_size(bytes.len())))
    }
}

/// Base64 as servers send it: the standard alphabet, with or without padding.
const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The picture types a model takes, by their canonical name; `image/jpg` is jpeg.
fn image_mime(raw: &str) -> Option<&'static str> {
    let base = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

/// Whether a resource's contents are a picture: an image type with a `blob`.
fn is_image_blob(resource: &Value) -> bool {
    let mime = resource.get("mimeType").and_then(Value::as_str).unwrap_or("");
    resource.get("blob").is_some_and(Value::is_string)
        && mime.trim().to_ascii_lowercase().starts_with("image/")
}

/// A size as people read it: "300 bytes", "12 KB", "5 MB", "2.5 MB".
fn human_size(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = 1024 * 1024;
    if bytes < KB {
        format!("{bytes} bytes")
    } else if bytes < MB {
        format!("{} KB", (bytes + KB / 2) / KB)
    } else {
        let mb = format!("{:.1}", bytes as f64 / MB as f64);
        format!("{} MB", mb.strip_suffix(".0").unwrap_or(&mb))
    }
}

/// Every entry of a listing, over all its pages.
async fn list_all(connection: &Connection, method: &str, key: &str) -> Result<Vec<Value>, McpError> {
    let mut items = Vec::new();
    let mut params = json!({});
    for _ in 0..50 {
        // a server that never stops paginating must not hang startup
        let answer = result_of(connection.request(method, &params, STARTUP_TIMEOUT, None).await?)?;
        if let Some(list) = answer.get(key).and_then(Value::as_array) {
            items.extend(list.iter().filter(|i| i.is_object()).cloned());
        }
        match answer.get("nextCursor").filter(|c| truthy(c)) {
            Some(cursor) => params = json!({"cursor": cursor}),
            None => break,
        }
    }
    Ok(items)
}

/// The `result` of an answer, or the error it carries.
fn result_of(answer: Value) -> Result<Value, McpError> {
    if let Some(error) = answer.get("error") {
        let text = error.get("message").map(py_str).unwrap_or_else(|| "error".into());
        let code = error.get("code").map(py_str).unwrap_or_else(|| "None".into());
        return Err(McpError(format!("{text} (code {code})")));
    }
    Ok(answer.get("result").filter(|r| r.is_object()).cloned().unwrap_or_else(|| json!({})))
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
