//! Wire constants: error codes, names and the shape of a message (mirrors `rpc/contracts`).

use std::time::Duration;

use serde_json::{Value, json};

pub const PROTOCOL_VERSION: u64 = 1;

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const SESSION_NOT_FOUND: i64 = 4001;
pub const SESSION_BUSY: i64 = 4002;
pub const NOT_CONFIGURED: i64 = 4003;
pub const REQUEST_FAILED: i64 = 4004;

/// How long a server request (an approval, a clarification) waits for the client.
pub const SERVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub const METHOD_NAMES: &[&str] = &[
    "ping",
    "system.info",
    "profiles.list",
    "session.create",
    "session.info",
    "session.list",
    "session.history",
    "session.close",
    "session.attach",
    "session.interrupt",
    "session.steer",
    "session.title",
    "session.delete",
    "session.rename",
    "session.search",
    "session.pin",
    "session.archive",
    "session.export",
    "session.compress",
    "session.usage",
    "queue.list",
    "queue.remove",
    "queue.clear",
    "prompt.submit",
    "slash.exec",
    "commands.catalog",
    "complete.slash",
    "config.get",
    "config.list",
    "config.set",
    "model.list",
    "model.set",
    "providers.list",
    "setup.apply",
    "tools.list",
    "skills.list",
    "skills.view",
    "plugins.list",
    "plugins.set_enabled",
    "credentials.list",
    "credentials.set",
    "credentials.delete",
    "memory.get",
    "hooks.status",
    "mcp.status",
    "attachment.save",
    "memory.set",
    "cron.list",
    "cron.history",
    "cron.create",
    "cron.action",
    "cron.output",
    "logs.tail",
];

pub const EVENT_TYPES: &[&str] = &[
    "gateway.ready",
    "session.info",
    "turn.start",
    "turn.step",
    "message.delta",
    "reasoning.delta",
    "message.complete",
    "tool.start",
    "tool.complete",
    "status.update",
    "subagent.update",
    "queue.update",
    "turn.complete",
    "error",
];

pub const SERVER_REQUEST_NAMES: &[&str] = &["approval.request", "clarify.request"];

/// The `status.update` kinds a version 1 client knows.
pub const STATUS_KINDS: &[&str] =
    &["compressing", "compressed", "retry", "fallback", "warning", "title", "review"];

/// The `subagent.update` events a version 1 client knows.
pub const SUBAGENT_EVENTS: &[&str] = &["start", "tool", "complete"];

/// An error reply.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError { code, message: message.into(), data: None }
    }
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(REQUEST_FAILED, message)
    }
    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(SESSION_BUSY, message)
    }
    pub fn to_json(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

impl From<anyhow::Error> for RpcError {
    /// What the runtime refuses is a failed request, not a server fault.
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<RpcError>() {
            Ok(rpc) => rpc,
            Err(other) => RpcError::failed(format!("{other:#}")),
        }
    }
}

/// `{"jsonrpc": "2.0", "id": id, "result": result}` or the error form.
pub fn response(id: Value, outcome: Result<Value, RpcError>) -> Value {
    match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error.to_json()}),
    }
}

/// Params that failed to parse, as `INVALID_PARAMS` with `[{field, problem}]` details.
pub fn invalid_params(method: &str, error: &serde_json::Error) -> RpcError {
    let text = error.to_string();
    let field = text
        .split('`')
        .nth(1)
        .filter(|_| text.starts_with("missing field") || text.starts_with("unknown field"))
        .unwrap_or("")
        .to_string();
    let problem = text.split(" at line ").next().unwrap_or(&text).to_string();
    RpcError::new(INVALID_PARAMS, format!("invalid params for {method}"))
        .with_data(json!([{"field": field, "problem": problem}]))
}
