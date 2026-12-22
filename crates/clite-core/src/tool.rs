//! The tool interface (implemented in `clite-tools`, plus agent-level tools in `clite-agent`).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::approval::{ActionReviewer, Approver, PermissionMode};
use crate::config::Config;
use crate::events::EventSink;
use crate::paths::Paths;

/// Lets a tool start a subagent (the `delegate_task` tool). Implemented by `clite-agent`.
#[async_trait]
pub trait Delegator: Send + Sync {
    /// Run one subagent on `goal` (with optional `context`) restricted to `toolsets`
    /// (empty = the parent's), and return its final report text. `index` is the task's place
    /// in its `delegate_task` call (0-based), for progress events.
    async fn delegate(
        &self,
        index: usize,
        goal: String,
        context: String,
        toolsets: Vec<String>,
        ctx: &ToolContext,
    ) -> Result<String, String>;

    /// Start one subagent in the background and return its spawn id at once. Its report comes
    /// back to the parent later, as a note before the parent's next model call.
    fn delegate_background(
        &self,
        _index: usize,
        _goal: String,
        _context: String,
        _toolsets: Vec<String>,
        _ctx: &ToolContext,
    ) -> Result<String, String> {
        Err("Background delegation is not available here.".into())
    }
}

/// What a tool handler may know about the call it is serving.
#[derive(Clone)]
pub struct ToolContext {
    pub session_id: String,
    /// Key for the per-task execution environment (cwd, background processes).
    pub task_id: String,
    pub tool_call_id: String,
    /// "cli", "tui", "batch", "cron", "api" ... "batch"/"cron"/"api" are unattended.
    pub platform: String,
    /// Working directory for this call.
    pub cwd: PathBuf,
    pub paths: Paths,
    pub config: Arc<Config>,
    pub approver: Arc<dyn Approver>,
    pub events: EventSink,
    pub cancel: CancellationToken,
    /// The permission mode in force for this call (normal, accept-edits, plan, auto, bypass).
    pub mode: PermissionMode,
    /// Decides, in auto mode, what normal mode would ask about. None: auto asks the user.
    pub reviewer: Option<Arc<dyn ActionReviewer>>,
    pub delegator: Option<Arc<dyn Delegator>>,
    /// Delegation depth of the calling agent.
    pub depth: u32,
    /// Per-session shared state that tools keep (todo list, approvals remembered for the
    /// session, ...). Keyed by tool-defined strings.
    pub session_state: Arc<SessionState>,
}

impl ToolContext {
    pub fn interrupted(&self) -> bool {
        self.cancel.is_cancelled()
    }
    pub fn unattended(&self) -> bool {
        matches!(self.platform.as_str(), "batch" | "cron" | "api" | "webhook")
    }
    /// A plain context for tests and scripts.
    pub fn for_test(cwd: PathBuf, paths: Paths) -> Self {
        ToolContext {
            session_id: "test".into(),
            task_id: "test".into(),
            tool_call_id: String::new(),
            platform: "cli".into(),
            cwd,
            paths,
            config: Arc::new(Config::default()),
            approver: Arc::new(crate::approval::DenyAll),
            events: EventSink::none(),
            cancel: CancellationToken::new(),
            mode: PermissionMode::Normal,
            reviewer: None,
            delegator: None,
            depth: 0,
            session_state: Arc::new(SessionState::default()),
        }
    }
}

/// Small typed bag of per-session state shared by tools.
#[derive(Default)]
pub struct SessionState {
    inner: std::sync::Mutex<std::collections::HashMap<String, Value>>,
}

impl SessionState {
    pub fn get(&self, key: &str) -> Option<Value> {
        self.inner.lock().unwrap().get(key).cloned()
    }
    pub fn set(&self, key: &str, value: Value) {
        self.inner.lock().unwrap().insert(key.to_string(), value);
    }
    pub fn update<R>(&self, key: &str, f: impl FnOnce(&mut Value) -> R) -> R {
        let mut map = self.inner.lock().unwrap();
        let v = map.entry(key.to_string()).or_insert(Value::Null);
        f(v)
    }
}

/// One executable capability the model can call.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// The toolset it belongs to ("file", "terminal", "todo", "delegation", ...).
    fn toolset(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON schema of the arguments.
    fn parameters(&self) -> Value;
    /// The schema the model sees under `config` (a tool whose arguments depend on settings,
    /// such as the terminal's `host`, overrides this). Defaults to [`Tool::parameters`].
    fn parameters_for(&self, _config: &Config) -> Value {
        self.parameters()
    }
    /// Whether the tool can run here (e.g. a binary or key is present).
    fn is_available(&self, _config: &Config) -> bool {
        true
    }
    /// Read-only tools may run in parallel with each other.
    fn read_only(&self) -> bool {
        false
    }
    /// Whether the tool ends its own work when `ctx.cancel` fires (a command is killed, a task
    /// sent to another agent is canceled there). An interrupt waits a moment for such a tool;
    /// any other is dropped where it is.
    fn winds_down(&self) -> bool {
        false
    }
    /// Run the tool. Returns the text that enters the conversation (usually JSON).
    async fn call(&self, args: Value, ctx: &ToolContext) -> String;
}

/// `{"error": message}` as a tool result.
pub fn tool_error(message: impl std::fmt::Display) -> String {
    json!({"error": message.to_string()}).to_string()
}

/// A JSON object as a tool result.
pub fn tool_result(value: Value) -> String {
    value.to_string()
}
