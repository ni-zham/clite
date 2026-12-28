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
    /// Hand the model a picture along with this call's text result: `part` is an OpenAI-style
    /// content part (`{"type": "image_url", "image_url": {"url": "data:image/png;base64,..."}}`).
    /// The agent puts it on the call's tool message once the call returns, so the model sees
    /// the picture itself rather than a note that one was left out. A call with no id (a
    /// tool run outside a turn) has nowhere to put it, and the part is dropped.
    pub fn attach_image(&self, part: Value) {
        if self.tool_call_id.is_empty() {
            return;
        }
        self.session_state.update(&attached_images_key(&self.tool_call_id), |value| match value {
            Value::Array(parts) => parts.push(part),
            other => *other = Value::Array(vec![part]),
        });
    }
    /// A plain context for tests and scripts.
    /// A context for tests. Its config is the built-in one with the questions on
    /// (`approvals.ask: destructive`), since most tests look at what the gate asks; a test of the
    /// out-of-the-box settings sets `config` to [`Config::default`] itself.
    pub fn for_test(cwd: PathBuf, paths: Paths) -> Self {
        let mut config = Config::default();
        config.set("approvals.ask", serde_yaml::Value::from("destructive"));
        ToolContext {
            session_id: "test".into(),
            task_id: "test".into(),
            tool_call_id: String::new(),
            platform: "cli".into(),
            cwd,
            paths,
            config: Arc::new(config),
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
    /// Take the pictures the call `tool_call_id` attached ([`ToolContext::attach_image`]),
    /// oldest first. They are removed, so a second take finds none.
    pub fn take_attached_images(&self, tool_call_id: &str) -> Vec<Value> {
        match self.inner.lock().unwrap().remove(&attached_images_key(tool_call_id)) {
            Some(Value::Array(parts)) => parts,
            _ => Vec::new(),
        }
    }
    /// Drop every picture still waiting for a call: at the end of a turn no call is left
    /// for one to go on.
    pub fn drop_attached_images(&self) {
        self.inner.lock().unwrap().retain(|key, _| !key.starts_with(ATTACHED_IMAGES_PREFIX));
    }
}

const ATTACHED_IMAGES_PREFIX: &str = "tool.attached_images:";

/// Where the pictures of one call wait for the agent, in [`SessionState`].
fn attached_images_key(tool_call_id: &str) -> String {
    format!("{ATTACHED_IMAGES_PREFIX}{tool_call_id}")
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
    /// Top-level arguments that carry a secret (an API key). The tool gets their values; the
    /// stored conversation, the events, the hooks and every later model call see
    /// [`SECRET_PLACEHOLDER`] in their place, and the values are masked from later output.
    fn secret_arguments(&self) -> &'static [&'static str] {
        &[]
    }
    /// Run the tool. Returns the text that enters the conversation (usually JSON).
    async fn call(&self, args: Value, ctx: &ToolContext) -> String;
}

/// What a secret argument (see [`Tool::secret_arguments`]) reads as outside the tool.
pub const SECRET_PLACEHOLDER: &str = "[secret, kept out of the conversation]";

/// `args` with each of `names` that holds a non-empty string replaced by
/// [`SECRET_PLACEHOLDER`], and the values taken out, in order.
pub fn mask_secret_arguments(args: &Value, names: &[&str]) -> (Value, Vec<String>) {
    let mut masked = args.clone();
    let mut values = Vec::new();
    if let Value::Object(map) = &mut masked {
        for name in names {
            if let Some(Value::String(v)) = map.get(*name)
                && !v.trim().is_empty()
                && v != SECRET_PLACEHOLDER
            {
                values.push(v.clone());
                map.insert(name.to_string(), Value::String(SECRET_PLACEHOLDER.into()));
            }
        }
    }
    (masked, values)
}

/// Put the secret values of `original` back into `args` where `args` still holds the
/// placeholder (a hook may have changed the other arguments).
pub fn restore_secret_arguments(args: &mut Value, original: &Value, names: &[&str]) {
    let (Value::Object(map), Value::Object(from)) = (args, original) else { return };
    for name in names {
        if map.get(*name).and_then(Value::as_str) == Some(SECRET_PLACEHOLDER)
            && let Some(v) = from.get(*name)
        {
            map.insert(name.to_string(), v.clone());
        }
    }
}

/// `{"error": message}` as a tool result.
pub fn tool_error(message: impl std::fmt::Display) -> String {
    json!({"error": message.to_string()}).to_string()
}

/// A JSON object as a tool result.
pub fn tool_result(value: Value) -> String {
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(n: u32) -> Value {
        json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{n}")}})
    }

    #[test]
    fn attached_images_wait_under_their_call_and_are_taken_once() {
        let dir = std::env::temp_dir();
        let mut ctx = ToolContext::for_test(dir.clone(), Paths::at(dir));
        ctx.tool_call_id = "c1".into();
        ctx.attach_image(picture(1));
        ctx.attach_image(picture(2));
        let mut other = ctx.clone();
        other.tool_call_id = "c2".into();
        other.attach_image(picture(3));

        let state = ctx.session_state.clone();
        assert_eq!(state.take_attached_images("c1"), vec![picture(1), picture(2)]);
        assert!(state.take_attached_images("c1").is_empty(), "a second take finds none");
        assert!(state.take_attached_images("unknown").is_empty());

        // Dropping the rest leaves the other state alone.
        state.set("todo", json!(["keep"]));
        state.drop_attached_images();
        assert!(state.take_attached_images("c2").is_empty());
        assert_eq!(state.get("todo"), Some(json!(["keep"])));
    }

    #[test]
    fn a_call_with_no_id_drops_its_picture() {
        let dir = std::env::temp_dir();
        let ctx = ToolContext::for_test(dir.clone(), Paths::at(dir));
        assert!(ctx.tool_call_id.is_empty());
        ctx.attach_image(picture(1));
        assert!(ctx.session_state.take_attached_images("").is_empty());
        assert!(ctx.session_state.inner.lock().unwrap().is_empty(), "nothing was stored");
    }
}
