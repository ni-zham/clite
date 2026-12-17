//! The Agent Client Protocol server (port of `acp/server.py` and `acp/entry.py`): an editor
//! (Zed and others) drives the agent over stdio.
//!
//! The wire is JSON-RPC 2.0, one JSON document per line, the same framing as the terminal
//! UI's pipe; the method names are ACP's. Like the RPC server this holds no conversation logic:
//! a session is a [`clite_agent::Runtime`] and [`session`] translates between its events and
//! `session/update` notifications.
//!
//! Requests run on their own tasks, so `session/cancel`, which the client sends while a turn is
//! still running, is read and acted on at once. Notifications never get a reply.

pub mod session;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

use crate::hub::{RuntimeFactory, SessionSpec};
use crate::transport::{ChannelTransport, Transport};
use session::AcpSession;

/// The MAJOR protocol version this agent speaks.
pub const PROTOCOL_VERSION: i64 = 1;
pub const AGENT_NAME: &str = "c-lite";
pub const AGENT_TITLE: &str = "C-lite";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const SESSION_NOT_FOUND: i64 = 4001;
pub const SESSION_BUSY: i64 = 4002;
pub const REQUEST_FAILED: i64 = 4003;

pub const CLIENT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub const METHODS: &[&str] =
    &["initialize", "session/new", "session/load", "session/prompt", "session/cancel"];

/// A protocol-level failure: it becomes a JSON-RPC error reply, never a crash.
#[derive(Debug, Clone, PartialEq)]
pub struct AcpError {
    pub code: i64,
    pub message: String,
}

impl AcpError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        AcpError { code, message: message.into() }
    }
}

type Outcome = Result<(Value, Option<Arc<AcpSession>>), AcpError>;

/// `value` as an object; an absent one is empty. Anything else is the client's bug.
pub fn mapping(value: Option<&Value>, what: &str) -> Result<Map<String, Value>, AcpError> {
    match value {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(AcpError::new(INVALID_PARAMS, format!("{what} must be an object"))),
    }
}

pub fn required_text(params: &Map<String, Value>, key: &str, what: &str) -> Result<String, AcpError> {
    match params.get(key).and_then(Value::as_str) {
        Some(text) if !text.trim().is_empty() => Ok(text.to_string()),
        _ => Err(AcpError::new(
            INVALID_PARAMS,
            format!("{} must be a non-empty string", if what.is_empty() { key } else { what }),
        )),
    }
}

/// The text of an ACP prompt: a non-empty list of text blocks. The handshake announced that
/// images, audio and embedded context are not taken, so a client that sends one is told so.
pub fn prompt_text(blocks: Option<&Value>) -> Result<String, AcpError> {
    let Some(Value::Array(blocks)) = blocks.filter(|b| b.as_array().is_some_and(|a| !a.is_empty())) else {
        return Err(AcpError::new(INVALID_PARAMS, "a prompt is a non-empty array of content blocks"));
    };
    let mut texts = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let Value::Object(block) = block else {
            return Err(AcpError::new(INVALID_PARAMS, format!("prompt[{index}] must be an object")));
        };
        let kind = block.get("type").cloned().unwrap_or(Value::Null);
        if kind != "text" {
            return Err(AcpError::new(
                INVALID_PARAMS,
                format!("prompt[{index}] is a {kind} block; this agent takes text prompts only"),
            ));
        }
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            return Err(AcpError::new(INVALID_PARAMS, format!("prompt[{index}] needs a text string")));
        };
        texts.push(text.to_string());
    }
    Ok(texts.join("\n"))
}

/// One instance per client connection (the editor spawns one process, so usually one).
pub struct AcpServer {
    pub factory: Arc<dyn RuntimeFactory>,
    transport: Arc<dyn Transport>,
    pub platform: String,
    sessions: Mutex<HashMap<String, Arc<AcpSession>>>,
    pub client_capabilities: Mutex<Value>,
    pub client_info: Mutex<Value>,
    initialized: AtomicBool,
    closed: AtomicBool,
    next_request: AtomicU64,
    in_flight: AtomicUsize,
    pending: Mutex<HashMap<String, oneshot::Sender<Option<Value>>>>,
    me: Weak<AcpServer>,
}

impl AcpServer {
    pub fn new(factory: Arc<dyn RuntimeFactory>, transport: Arc<dyn Transport>, platform: &str) -> Arc<Self> {
        Arc::new_cyclic(|me| AcpServer {
            factory,
            transport,
            platform: platform.to_string(),
            sessions: Mutex::new(HashMap::new()),
            client_capabilities: Mutex::new(json!({})),
            client_info: Mutex::new(json!({})),
            initialized: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            next_request: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
            pending: Mutex::new(HashMap::new()),
            me: me.clone(),
        })
    }

    // ── outgoing ─────────────────────────────────────────────────────────────────────────

    /// Send a notification (no id, no reply). False when the peer is gone.
    pub fn notify(&self, method: &str, params: Value) -> bool {
        self.transport.write(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// Ask the client something and wait for its reply. `None` on timeout, an error reply or
    /// a disconnect; the caller decides what silence means (for a permission: no).
    pub async fn request_client(&self, method: &str, params: Value, timeout: Duration) -> Option<Value> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let id = format!("acp-{}", self.next_request.fetch_add(1, Ordering::SeqCst) + 1);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let sent =
            self.transport.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let reply = if sent {
            tokio::time::timeout(timeout, rx).await.ok().and_then(Result::ok).flatten()
        } else {
            None
        };
        self.pending.lock().unwrap().remove(&id);
        reply.filter(Value::is_object)
    }

    fn respond(&self, id: Option<Value>, outcome: Result<Value, AcpError>) {
        let Some(id) = id else { return }; // a notification: no reply, ever
        let message = match outcome {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}}),
        };
        self.transport.write(message);
    }

    // ── incoming ─────────────────────────────────────────────────────────────────────────

    pub fn handle_line(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(message) => self.handle_message(message),
            Err(_) => self.respond(Some(Value::Null), Err(AcpError::new(PARSE_ERROR, "invalid JSON"))),
        }
    }

    pub fn handle_message(&self, message: Value) {
        let Value::Object(map) = message else {
            self.respond(
                Some(Value::Null),
                Err(AcpError::new(INVALID_REQUEST, "a message must be a JSON object")),
            );
            return;
        };
        // An absent id is a notification; a null id is a request that still gets a reply.
        let id = map.get("id").cloned();
        let Some(method) = map.get("method") else {
            let key = match &id {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => return,
            };
            if let Some(tx) = self.pending.lock().unwrap().remove(&key) {
                let result = if map.contains_key("error") { None } else { map.get("result").cloned() };
                let _ = tx.send(result);
            }
            return;
        };
        let name = method.as_str().unwrap_or("").to_string();
        if !METHODS.contains(&name.as_str()) {
            self.respond(id, Err(AcpError::new(METHOD_NOT_FOUND, format!("unknown method: {name}"))));
            return;
        }
        let params = match mapping(map.get("params"), &format!("params of {name}")) {
            Ok(p) => p,
            Err(e) => {
                self.respond(id, Err(e));
                return;
            }
        };
        if name == "session/cancel" {
            // Inline, so a cancel is never queued behind the prompt it stops.
            let outcome = self.cancel(&params);
            self.respond(id, outcome);
            return;
        }
        let Some(me) = self.me.upgrade() else { return };
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            let outcome = me.dispatch(&name, params).await;
            match outcome {
                Ok((result, announce)) => {
                    me.respond(id, Ok(result));
                    // The session id means nothing to the client until the reply arrives, so the
                    // list of commands follows the reply rather than racing it.
                    if let Some(session) = announce {
                        session.announce_commands();
                    }
                }
                Err(e) => me.respond(id, Err(e)),
            }
            me.in_flight.fetch_sub(1, Ordering::SeqCst);
        });
    }

    async fn dispatch(&self, name: &str, params: Map<String, Value>) -> Outcome {
        match name {
            "initialize" => self.initialize(&params).map(|v| (v, None)),
            "session/new" => self.session_new(&params).await,
            "session/load" => self.session_load(&params).await,
            "session/prompt" => {
                let id = required_text(&params, "sessionId", "session/prompt needs a sessionId")?;
                let session = self.get_session(&id)?;
                let text = prompt_text(params.get("prompt"))?;
                let reason = session.prompt(&text).await?;
                Ok((json!({"stopReason": reason}), None))
            }
            _ => Err(AcpError::new(METHOD_NOT_FOUND, format!("unknown method: {name}"))),
        }
    }

    /// Negotiate the protocol version and exchange capabilities. A client that speaks another
    /// version gets ours back and decides; the handshake is not refused.
    fn initialize(&self, params: &Map<String, Value>) -> Result<Value, AcpError> {
        let version = match params.get("protocolVersion") {
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.as_i64().unwrap_or(-1),
            _ => return Err(AcpError::new(INVALID_PARAMS, "initialize needs an integer protocolVersion")),
        };
        if version != PROTOCOL_VERSION {
            tracing::warn!(
                "ACP client asked for protocol version {version}; this agent speaks {PROTOCOL_VERSION}"
            );
        }
        *self.client_capabilities.lock().unwrap() =
            Value::Object(mapping(params.get("clientCapabilities"), "clientCapabilities")?);
        *self.client_info.lock().unwrap() = Value::Object(mapping(params.get("clientInfo"), "clientInfo")?);
        self.initialized.store(true, Ordering::SeqCst);
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
            },
            "agentInfo": {"name": AGENT_NAME, "title": AGENT_TITLE, "version": env!("CARGO_PKG_VERSION")},
            "authMethods": [],
        }))
    }

    fn require_initialized(&self) -> Result<(), AcpError> {
        if self.initialized.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(AcpError::new(
                INVALID_REQUEST,
                "initialize first: the session needs the negotiated capabilities",
            ))
        }
    }

    async fn session_new(&self, params: &Map<String, Value>) -> Outcome {
        self.require_initialized()?;
        let cwd = session_cwd(params, "session/new")?;
        note_mcp_servers(params);
        let session = self.open(cwd, None).await?;
        Ok((json!({"sessionId": session.id}), Some(session)))
    }

    /// Reopen a stored conversation: its history is replayed, then the result is empty.
    async fn session_load(&self, params: &Map<String, Value>) -> Outcome {
        self.require_initialized()?;
        let id = required_text(params, "sessionId", "session/load needs a sessionId")?;
        let cwd = session_cwd(params, "session/load")?;
        note_mcp_servers(params);
        let session = self.open(cwd, Some(id)).await?;
        session.replay();
        Ok((json!({}), Some(session)))
    }

    async fn open(&self, cwd: String, resume: Option<String>) -> Result<Arc<AcpSession>, AcpError> {
        let spec = SessionSpec {
            cwd: Some(cwd),
            resume: resume.clone(),
            platform: self.platform.clone(),
            ..SessionSpec::default()
        };
        let link = session::Link::new(self.me.clone());
        let runtime = match self.factory.create(&spec, link.clone()).await {
            Ok(r) => r,
            Err(e) if resume.is_some() => {
                return Err(AcpError::new(
                    SESSION_NOT_FOUND,
                    format!("no stored session matches {:?}: {e:#}", resume.unwrap()),
                ));
            }
            Err(e) => return Err(AcpError::new(INTERNAL_ERROR, format!("{e:#}"))),
        };
        let session = AcpSession::new(runtime, link);
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.contains_key(&session.id) {
            // Two live agents on one stored conversation would write over each other.
            return Err(AcpError::new(INVALID_REQUEST, format!("session {:?} is already open", session.id)));
        }
        sessions.insert(session.id.clone(), session.clone());
        Ok(session)
    }

    fn cancel(&self, params: &Map<String, Value>) -> Result<Value, AcpError> {
        match params.get("sessionId").and_then(Value::as_str).and_then(|id| self.find_session(id)) {
            Some(session) => session.cancel(),
            None => tracing::debug!("session/cancel for an unknown session"),
        }
        Ok(json!({}))
    }

    pub fn find_session(&self, id: &str) -> Option<Arc<AcpSession>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    pub fn get_session(&self, id: &str) -> Result<Arc<AcpSession>, AcpError> {
        self.find_session(id).ok_or_else(|| {
            AcpError::new(SESSION_NOT_FOUND, format!("no session {id:?}; call session/new first"))
        })
    }

    // ── lifecycle ────────────────────────────────────────────────────────────────────────

    /// Wait until no request is in flight and no session runs a turn.
    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let busy = self.sessions.lock().unwrap().values().any(|s| s.busy());
            if self.in_flight.load(Ordering::SeqCst) == 0 && !busy {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        // Dropping the senders unblocks anything waiting on the client.
        self.pending.lock().unwrap().clear();
        let sessions: Vec<_> = self.sessions.lock().unwrap().drain().map(|(_, s)| s).collect();
        for session in sessions {
            session.cancel();
        }
        self.transport.close();
    }
}

/// The absolute working directory a session carries.
fn session_cwd(params: &Map<String, Value>, method: &str) -> Result<String, AcpError> {
    let cwd = required_text(params, "cwd", &format!("{method} needs an absolute cwd"))?;
    if !std::path::Path::new(&cwd).is_absolute() {
        return Err(AcpError::new(INVALID_PARAMS, format!("{method} needs an absolute cwd, got {cwd:?}")));
    }
    Ok(cwd)
}

/// MCP servers a client offers are accepted and logged: c-lite takes its own from its config.
fn note_mcp_servers(params: &Map<String, Value>) {
    let count = match params.get("mcpServers") {
        Some(Value::Array(a)) => a.len(),
        None | Some(Value::Null) => 0,
        Some(_) => 1,
    };
    if count > 0 {
        tracing::warn!(
            "the client offered {count} MCP server(s); c-lite takes its MCP servers from its own config, so these are ignored"
        );
    }
}

/// Serve one editor on `input` and `output` until the input ends (`clite-rust acp`).
pub async fn serve<R, W>(factory: Arc<dyn RuntimeFactory>, input: R, mut output: W) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (transport, mut rx) = ChannelTransport::new();
    let server = AcpServer::new(factory, transport, "acp");
    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let mut line = serde_json::to_vec(&message).unwrap_or_default();
            line.push(b'\n');
            if output.write_all(&line).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    let mut lines = BufReader::new(input).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => server.handle_line(&line),
                _ => break,
            },
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    server.wait_idle(Duration::from_secs(2)).await;
    server.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(())
}

#[cfg(test)]
mod tests;
