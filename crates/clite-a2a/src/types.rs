//! The part of the A2A v1.0 data model the connector uses, in its JSON-RPC form.
//!
//! Written to be lenient on input: v1.0 peers send `ROLE_USER`, `TASK_STATE_WORKING` and
//! unified parts (`{"text": ...}`), while peers still on 0.3 send `user`, `working` and
//! `{"kind": "text", ...}`. Both are read; v1.0 is what goes out.

use serde::de::Deserializer;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, json};

/// The protocol version this connector speaks (the `A2A-Version` header).
pub const PROTOCOL_VERSION: &str = "1.0";

// ── roles ────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Agent,
}

impl Serialize for Role {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(match self {
            Role::User => "ROLE_USER",
            Role::Agent => "ROLE_AGENT",
        })
    }
}

impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Ok(match raw.to_ascii_lowercase().trim_start_matches("role_") {
            "agent" => Role::Agent,
            _ => Role::User,
        })
    }
}

// ── task states ──────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskState {
    Submitted,
    Working,
    InputRequired,
    AuthRequired,
    Completed,
    Failed,
    Canceled,
    Rejected,
    Unknown,
}

impl TaskState {
    pub fn wire(&self) -> &'static str {
        match self {
            TaskState::Submitted => "TASK_STATE_SUBMITTED",
            TaskState::Working => "TASK_STATE_WORKING",
            TaskState::InputRequired => "TASK_STATE_INPUT_REQUIRED",
            TaskState::AuthRequired => "TASK_STATE_AUTH_REQUIRED",
            TaskState::Completed => "TASK_STATE_COMPLETED",
            TaskState::Failed => "TASK_STATE_FAILED",
            TaskState::Canceled => "TASK_STATE_CANCELED",
            TaskState::Rejected => "TASK_STATE_REJECTED",
            TaskState::Unknown => "TASK_STATE_UNSPECIFIED",
        }
    }

    /// The short name used in tool results and logs (`working`, `input-required`, ...).
    pub fn short(&self) -> &'static str {
        match self {
            TaskState::Submitted => "submitted",
            TaskState::Working => "working",
            TaskState::InputRequired => "input-required",
            TaskState::AuthRequired => "auth-required",
            TaskState::Completed => "completed",
            TaskState::Failed => "failed",
            TaskState::Canceled => "canceled",
            TaskState::Rejected => "rejected",
            TaskState::Unknown => "unknown",
        }
    }

    /// Read any spelling: `TASK_STATE_INPUT_REQUIRED`, `input-required`, `input_required`.
    pub fn parse(raw: &str) -> TaskState {
        let s = raw.trim().to_ascii_lowercase().replace('_', "-");
        match s.trim_start_matches("task-state-") {
            "submitted" => TaskState::Submitted,
            "working" => TaskState::Working,
            "input-required" => TaskState::InputRequired,
            "auth-required" => TaskState::AuthRequired,
            "completed" => TaskState::Completed,
            "failed" => TaskState::Failed,
            "canceled" | "cancelled" => TaskState::Canceled,
            "rejected" => TaskState::Rejected,
            _ => TaskState::Unknown,
        }
    }

    /// No further change will come.
    pub fn is_terminal(&self) -> bool {
        matches!(self, TaskState::Completed | TaskState::Failed | TaskState::Canceled | TaskState::Rejected)
    }

    /// The task stopped and waits for the client (a question or a credential).
    pub fn is_interrupted(&self) -> bool {
        matches!(self, TaskState::InputRequired | TaskState::AuthRequired)
    }
}

impl Serialize for TaskState {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.wire())
    }
}

impl<'de> Deserialize<'de> for TaskState {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(TaskState::parse(&String::deserialize(d)?))
    }
}

// ── parts and messages ───────────────────────────────────────────────────────────────────

/// One piece of content. Exactly one of `text`, `raw` (base64), `url` or `data` is set.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Part { text: Some(text.into()), ..Default::default() }
    }
    pub fn data(data: Value) -> Self {
        Part { data: Some(data), media_type: Some("application/json".into()), ..Default::default() }
    }
    pub fn file(raw_base64: String, filename: &str, media_type: &str) -> Self {
        Part {
            raw: Some(raw_base64),
            filename: Some(filename.to_string()),
            media_type: Some(media_type.to_string()),
            ..Default::default()
        }
    }

    /// Read a part in v1.0 form or the 0.3 `kind` form (`{"kind":"file","file":{"bytes"|"uri"}}`).
    pub fn from_value(value: &Value) -> Part {
        let get = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let mut part = Part {
            text: get("text"),
            raw: get("raw"),
            url: get("url"),
            data: value.get("data").filter(|d| !d.is_null()).cloned(),
            media_type: get("mediaType").or_else(|| get("mimeType")),
            filename: get("filename"),
            metadata: value.get("metadata").filter(|m| !m.is_null()).cloned(),
        };
        if let Some(file) = value.get("file").and_then(Value::as_object) {
            let field = |key: &str| file.get(key).and_then(Value::as_str).map(str::to_string);
            part.raw = part.raw.or_else(|| field("bytes"));
            part.url = part.url.or_else(|| field("uri"));
            part.filename = part.filename.or_else(|| field("name"));
            part.media_type = part.media_type.or_else(|| field("mimeType")).or_else(|| field("mediaType"));
        }
        part
    }
}

impl<'de> Deserialize<'de> for Part {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Part::from_value(&Value::deserialize(d)?))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub role: Role,
    #[serde(default)]
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
}

impl Message {
    pub fn new(role: Role, parts: Vec<Part>) -> Self {
        Message {
            message_id: uuid::Uuid::new_v4().to_string(),
            context_id: None,
            task_id: None,
            role,
            parts,
            metadata: None,
            extensions: Vec::new(),
        }
    }

    pub fn agent_text(text: impl Into<String>) -> Self {
        Message::new(Role::Agent, vec![Part::text(text)])
    }

    /// Every text part, joined by blank lines.
    pub fn text(&self) -> String {
        join_text(&self.parts)
    }

    /// A metadata object to write into (created when absent).
    pub fn metadata_mut(&mut self) -> &mut Map<String, Value> {
        if !matches!(self.metadata, Some(Value::Object(_))) {
            self.metadata = Some(Value::Object(Map::new()));
        }
        match self.metadata.as_mut() {
            Some(Value::Object(map)) => map,
            _ => unreachable!("set to an object above"),
        }
    }
}

/// The text parts of `parts`, joined by blank lines.
pub fn join_text(parts: &[Part]) -> String {
    parts.iter().filter_map(|p| p.text.as_deref()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n")
}

// ── tasks ────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatus {
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

impl TaskStatus {
    pub fn new(state: TaskState, text: Option<&str>) -> Self {
        TaskStatus {
            state,
            message: text.filter(|t| !t.is_empty()).map(Message::agent_text),
            timestamp: Some(now_rfc3339()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub artifact_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    #[serde(default)]
    pub context_id: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

impl Task {
    pub fn new(id: String, context_id: String) -> Self {
        Task {
            id,
            context_id,
            status: TaskStatus::new(TaskState::Submitted, None),
            artifacts: Vec::new(),
            history: Vec::new(),
            metadata: None,
        }
    }

    /// What the task has to say: its artifacts' text, else its status message.
    pub fn result_text(&self) -> String {
        let artifacts: Vec<String> =
            self.artifacts.iter().map(|a| join_text(&a.parts)).filter(|t| !t.is_empty()).collect();
        if !artifacts.is_empty() {
            return artifacts.join("\n\n");
        }
        self.status.message.as_ref().map(Message::text).unwrap_or_default()
    }

    /// The 0.3 shape: the same object with `"kind": "task"`.
    pub fn legacy_json(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut value {
            map.insert("kind".into(), json!("task"));
        }
        value
    }
}

/// What `SendMessage` returned: a task, or a direct message for a request that needed none.
#[derive(Debug, Clone, PartialEq)]
pub enum SendResult {
    Task(Task),
    Message(Message),
}

impl SendResult {
    /// Read `{"task": ...}` / `{"message": ...}` (v1.0) or a bare task / message (0.3).
    pub fn from_value(value: &Value) -> Result<SendResult, String> {
        let parse_task =
            |v: &Value| serde_json::from_value::<Task>(v.clone()).map_err(|e| format!("bad task: {e}"));
        let parse_message =
            |v: &Value| serde_json::from_value::<Message>(v.clone()).map_err(|e| format!("bad message: {e}"));
        if let Some(task) = value.get("task") {
            return parse_task(task).map(SendResult::Task);
        }
        if let Some(message) = value.get("message").filter(|m| m.is_object()) {
            return parse_message(message).map(SendResult::Message);
        }
        match value.get("kind").and_then(Value::as_str) {
            Some("task") => parse_task(value).map(SendResult::Task),
            Some("message") => parse_message(value).map(SendResult::Message),
            _ if value.get("status").is_some() && value.get("id").is_some() => {
                parse_task(value).map(SendResult::Task)
            }
            _ if value.get("parts").is_some() => parse_message(value).map(SendResult::Message),
            _ => Err("the reply is neither a task nor a message".into()),
        }
    }
}

/// Read a task from `{"task": ...}` or a bare task.
pub fn task_from_value(value: &Value) -> Result<Task, String> {
    let inner = value.get("task").unwrap_or(value);
    serde_json::from_value(inner.clone()).map_err(|e| format!("bad task: {e}"))
}

// ── the agent card ───────────────────────────────────────────────────────────────────────

/// What C-lite tells others about itself, at `/.well-known/agent-card.json`. Written with the
/// v1.0 `supportedInterfaces` and the 0.3 `url`/`preferredTransport` both, so either reads it.
pub fn agent_card(
    name: &str,
    description: &str,
    url: &str,
    skills: &[(String, String)],
    extensions: &[(&str, &str)],
) -> Value {
    let skills: Vec<Value> = skills
        .iter()
        .map(|(id, description)| json!({"id": id, "name": id, "description": description, "tags": []}))
        .collect();
    let extensions: Vec<Value> = extensions
        .iter()
        .map(|(uri, description)| json!({"uri": uri, "description": description, "required": false}))
        .collect();
    json!({
        "name": name,
        "description": description,
        "version": env!("CARGO_PKG_VERSION"),
        "protocolVersion": PROTOCOL_VERSION,
        "supportedInterfaces": [{"url": url, "protocolBinding": "JSONRPC", "protocolVersion": PROTOCOL_VERSION}],
        "url": url,
        "preferredTransport": "JSONRPC",
        "capabilities": {"streaming": true, "pushNotifications": false, "extensions": extensions},
        "defaultInputModes": ["text/plain", "application/json"],
        "defaultOutputModes": ["text/plain"],
        "skills": skills,
        "securitySchemes": {"bearer": {"httpAuthSecurityScheme": {"scheme": "Bearer"}}},
    })
}

/// The parts of another agent's card the connector shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CardSummary {
    pub name: String,
    pub description: String,
    pub url: String,
    pub streaming: bool,
    pub skills: Vec<String>,
}

impl CardSummary {
    pub fn from_value(card: &Value) -> CardSummary {
        let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
        let url = card
            .get("supportedInterfaces")
            .and_then(Value::as_array)
            .and_then(|list| list.first())
            .and_then(|i| i.get("url"))
            .or_else(|| card.get("url"));
        let skills = card
            .get("skills")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|s| s.get("name").or_else(|| s.get("id")).and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        CardSummary {
            name: text(card.get("name")),
            description: text(card.get("description")),
            url: text(url),
            streaming: card.pointer("/capabilities/streaming").and_then(Value::as_bool).unwrap_or(false),
            skills,
        }
    }
}

// ── JSON-RPC ─────────────────────────────────────────────────────────────────────────────

/// JSON-RPC and A2A error codes.
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL: i64 = -32603;
    pub const TASK_NOT_FOUND: i64 = -32001;
    pub const TASK_NOT_CANCELABLE: i64 = -32002;
    pub const PUSH_NOT_SUPPORTED: i64 = -32003;
    pub const UNSUPPORTED_OPERATION: i64 = -32004;
}

pub fn rpc_request(id: &Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The v1.0 name of a method, and whether the caller used a 0.3 alias.
pub fn canonical_method(method: &str) -> (&str, bool) {
    match method {
        "message/send" => ("SendMessage", true),
        "message/stream" => ("SendStreamingMessage", true),
        "tasks/get" => ("GetTask", true),
        "tasks/cancel" => ("CancelTask", true),
        "tasks/resubscribe" => ("SubscribeToTask", true),
        "tasks/list" => ("ListTasks", true),
        other => (other, false),
    }
}

/// The 0.3 alias of a v1.0 method, for a peer that does not know the new names.
pub fn legacy_method(method: &str) -> Option<&'static str> {
    match method {
        "SendMessage" => Some("message/send"),
        "SendStreamingMessage" => Some("message/stream"),
        "GetTask" => Some("tasks/get"),
        "CancelTask" => Some("tasks/cancel"),
        "SubscribeToTask" => Some("tasks/resubscribe"),
        _ => None,
    }
}

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
