//! Headless agent turns and read-only skill access for the MCP surface.
//!
//! Chats run one at a time. Each one builds a runtime on the "mcp" platform with the headless
//! toolset (nobody is watching, so approvals are denied), resumes the session handle it was
//! given, and closes it when the turn ends. A server only accepts the session handles it has
//! issued itself, and remembers at most `max_sessions` of them. When a chat ends (or times out)
//! the background processes it started are stopped and its execution environment released.
//!
//! `clite-rust mcp serve` runs every chat in its own worker process (`clite-rust mcp worker`,
//! see [`crate::process`] and [`crate::worker`]), as C-lite does: a turn that hangs or crashes
//! takes only its worker with it, and a timeout or cancellation ends the worker's whole process
//! tree. A service built without a worker command runs chats in this process (embedding and
//! tests, like C-lite's injected client).

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_agent::{Runtime, RuntimeOptions, TurnReport};
use clite_core::approval::DenyAll;
use clite_core::hooks::{self, hook_args};
use clite_core::{CancellationToken, Config, EventSink, Paths, Tool, ToolContext};
use clite_tools::tools::skills::{Skill, SkillViewTool, discover_skills, list_skills, visible_skills};
use serde_json::{Value, json};

use crate::settings::McpSettings;

/// How a chat failed before it produced a turn result.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatError {
    /// The chat ran past the configured timeout and was interrupted.
    Timeout,
    /// Anything else (bad session handle, provider setup ...), already readable.
    Failed(String),
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatError::Timeout => f.write_str("C-lite chat exceeded its configured timeout"),
            ChatError::Failed(e) => f.write_str(e),
        }
    }
}

/// What one chat turn produced.
#[derive(Debug, Clone)]
pub struct ChatTurn {
    pub session_id: String,
    pub report: TurnReport,
}

/// The program a chat's worker process runs: `clite-rust mcp worker` in the binary.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Extra environment for the worker (it inherits the server's).
    pub env: Vec<(String, String)>,
}

impl WorkerCommand {
    /// This executable with `mcp worker`.
    pub fn current_exe() -> std::io::Result<Self> {
        Ok(WorkerCommand {
            program: std::env::current_exe()?,
            args: vec!["mcp".into(), "worker".into()],
            env: Vec::new(),
        })
    }
}

/// How one chat is stopped from outside: its caller went away, the client cancelled it, or
/// the server is closing.
#[derive(Default)]
pub struct ChatControl {
    pub cancel: CancellationToken,
}

impl ChatControl {
    pub fn stop(&self) {
        self.cancel.cancel();
    }
    pub fn stopped(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// Called once a chat's session exists: its id and the names of the tools it has.
pub type OnStarted<'a> = &'a (dyn Fn(&str, Vec<String>) + Send + Sync);

pub struct McpService {
    pub paths: Paths,
    pub cwd: PathBuf,
    pub config: Config,
    pub settings: McpSettings,
    pub max_turns: Option<u32>,
    /// Provider to use instead of the configured one (tests use "mock").
    pub provider: Option<String>,
    pub model: Option<String>,
    sessions: Mutex<VecDeque<String>>,
    chat_lock: Arc<tokio::sync::Mutex<()>>,
    /// The chats waiting for their turn or running.
    controls: Mutex<Vec<Arc<ChatControl>>>,
    /// None: chats run in this process.
    worker: Mutex<Option<WorkerCommand>>,
    /// The tools the last chat reported (outbound MCP servers connect inside the worker).
    worker_tools: Mutex<BTreeSet<String>>,
}

impl McpService {
    pub fn new(paths: Paths, cwd: PathBuf, config: Config, settings: McpSettings) -> Arc<Self> {
        Self::with(paths, cwd, config, settings, None, None, None)
    }

    /// A service with a turn limit, and a provider or model other than the configured one.
    pub fn with(
        paths: Paths,
        cwd: PathBuf,
        config: Config,
        settings: McpSettings,
        max_turns: Option<u32>,
        provider: Option<String>,
        model: Option<String>,
    ) -> Arc<Self> {
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        Arc::new(McpService {
            paths,
            cwd,
            config,
            settings,
            max_turns,
            provider,
            model,
            sessions: Mutex::new(VecDeque::new()),
            chat_lock: Arc::new(tokio::sync::Mutex::new(())),
            controls: Mutex::new(Vec::new()),
            worker: Mutex::new(None),
            worker_tools: Mutex::new(BTreeSet::new()),
        })
    }

    /// Run every later chat in a worker process started with `command`.
    pub fn set_worker(&self, command: WorkerCommand) {
        *self.worker.lock().unwrap() = Some(command);
    }

    /// The worker command, when chats run in worker processes.
    pub fn worker(&self) -> Option<WorkerCommand> {
        self.worker.lock().unwrap().clone()
    }

    /// The tools the last chat reported having.
    pub fn worker_tools(&self) -> BTreeSet<String> {
        self.worker_tools.lock().unwrap().clone()
    }

    pub(crate) fn capture_tools(&self, names: impl IntoIterator<Item = String>) {
        *self.worker_tools.lock().unwrap() = names.into_iter().collect();
    }

    /// The toolsets chats get: `platform_toolsets.mcp` when set, else the headless toolset.
    pub fn toolsets(&self) -> Vec<String> {
        let configured = self.config.get_list("platform_toolsets.mcp");
        if configured.is_empty() { vec!["clite-cron".to_string()] } else { configured }
    }

    fn context(&self) -> ToolContext {
        let mut ctx = ToolContext::for_test(self.cwd.clone(), self.paths.clone());
        ctx.platform = "mcp".into();
        ctx.session_id = "mcp".into();
        ctx.task_id = "mcp".into();
        ctx.config = Arc::new(self.config.clone());
        ctx
    }

    /// The tools chats have: the chat toolsets resolved (`disabled_toolsets` subtracted), plus
    /// the tools the last chat reported, such as those of outbound MCP servers it connected.
    pub fn tool_names(&self) -> Vec<String> {
        let all = clite_tools::builtin_tools();
        let disabled = self.config.get_list("disabled_toolsets");
        let mut names: BTreeSet<String> =
            clite_tools::resolve_enabled(&self.toolsets(), &disabled, &self.config, &all)
                .into_iter()
                .collect();
        names.extend(self.worker_tools());
        names.into_iter().collect()
    }

    /// The skills this server offers: installed ones whose `requires_*` / `fallback_for_*`
    /// conditions hold for the chats' tools and toolsets, as C-lite's catalog filters them.
    pub fn offered_skills(&self) -> Vec<Skill> {
        let installed = discover_skills(&self.cwd, &self.paths, &self.config, false, false);
        visible_skills(installed, &self.tool_names(), &self.toolsets())
    }

    /// Search the available skills (`skills_list`); an empty query gives the overview.
    pub async fn search(&self, query: &str, limit: u64, category: &str) -> Result<Value, String> {
        let args = json!({"query": query, "limit": limit, "category": category});
        let out = list_skills(self.offered_skills(), &args);
        serde_json::from_str(&out).map_err(|e| format!("skills_list returned no JSON: {e}"))
    }

    /// Read an available skill's instructions or one of its files (`skill_view`).
    pub async fn read(&self, name: &str, file_path: Option<&str>) -> Result<Value, String> {
        if !self.offered_skills().iter().any(|s| s.name == name) {
            return Err(format!("Skill {} is not available to this MCP server", py_repr(name)));
        }
        let out = SkillViewTool.call(json!({"name": name, "file_path": file_path}), &self.context()).await;
        let result: Value =
            serde_json::from_str(&out).map_err(|e| format!("skill_view returned no JSON: {e}"))?;
        match result.get("error") {
            Some(error) if !error.is_null() && error != &json!("") && error != &json!(false) => {
                Err(error.as_str().map(str::to_string).unwrap_or_else(|| error.to_string()))
            }
            _ => Ok(result),
        }
    }

    /// Stop every chat that runs or waits for its turn.
    pub fn interrupt(&self) {
        for control in self.controls.lock().unwrap().iter() {
            control.stop();
        }
    }

    /// Whether this server issued `session_id` (and still remembers it).
    pub fn knows_session(&self, session_id: &str) -> bool {
        self.sessions.lock().unwrap().iter().any(|s| s == session_id)
    }

    fn remember(&self, session_id: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|s| s != session_id);
        sessions.push_back(session_id.to_string());
        while sessions.len() > self.settings.max_sessions {
            sessions.pop_front();
        }
    }

    /// Run one chat turn. Chats are serialized; when the caller stops waiting (its request
    /// was cancelled or its connection dropped) the chat is stopped: one that waits for its
    /// turn never starts, one that runs is interrupted and still closes before the next chat
    /// may start.
    pub async fn chat(
        self: &Arc<Self>,
        prompt: String,
        session_id: Option<String>,
    ) -> Result<ChatTurn, ChatError> {
        let control = Arc::new(ChatControl::default());
        self.controls.lock().unwrap().push(control.clone());
        let (service, mine) = (self.clone(), control.clone());
        let task = tokio::spawn(async move {
            let result = {
                let _turn = service.chat_lock.clone().lock_owned().await;
                if mine.stopped() {
                    Err(ChatError::Failed("The chat was cancelled before it started".into()))
                } else {
                    service.run_chat(prompt, session_id, &mine).await
                }
            };
            service.controls.lock().unwrap().retain(|c| !Arc::ptr_eq(c, &mine));
            result
        });
        struct StopOnDrop(Option<Arc<ChatControl>>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                if let Some(control) = self.0.take() {
                    control.stop();
                }
            }
        }
        let mut guard = StopOnDrop(Some(control));
        let result = task.await;
        guard.0 = None;
        match result {
            Ok(r) => r,
            Err(e) => Err(ChatError::Failed(format!("the chat task failed: {e}"))),
        }
    }

    async fn run_chat(
        &self,
        prompt: String,
        session_id: Option<String>,
        control: &ChatControl,
    ) -> Result<ChatTurn, ChatError> {
        if let Some(id) = &session_id
            && !self.knows_session(id)
        {
            return Err(ChatError::Failed("Unknown session_id; use one returned by this MCP server".into()));
        }
        let turn = match self.worker() {
            Some(command) => crate::process::isolated_turn(self, &command, prompt, session_id, control).await,
            None => {
                let timeout = Duration::from_secs_f64(self.settings.timeout);
                let started = |_: &str, tools: Vec<String>| self.capture_tools(tools);
                self.run_in_process(prompt, session_id, control, Some(timeout), Some(&started)).await
            }
        }?;
        self.remember(&turn.session_id);
        Ok(turn)
    }

    /// One chat turn in this process: build the runtime, run the turn (interrupted when
    /// `control` stops it or `timeout` passes), then close the session. `on_started` hears the
    /// session id and the tool names once the runtime exists.
    pub async fn run_in_process(
        &self,
        prompt: String,
        session_id: Option<String>,
        control: &ChatControl,
        timeout: Option<Duration>,
        on_started: Option<OnStarted<'_>>,
    ) -> Result<ChatTurn, ChatError> {
        let options = RuntimeOptions {
            paths: self.paths.clone(),
            config: self.config.clone(),
            platform: "mcp".into(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            toolsets: Some(self.toolsets()),
            cwd: Some(self.cwd.clone()),
            yolo: false,
            mode: None,
            resume: session_id,
            max_turns: self.max_turns,
        };
        let rt = Runtime::new(options, Arc::new(DenyAll))
            .await
            .map_err(|e| ChatError::Failed(clite_tools::gate::redact(&format!("{e:#}"))))?;
        let session_id = rt.session_id();
        if let Some(started) = on_started {
            let mut tools: Vec<String> = rt.agent().tool_names().iter().cloned().collect();
            tools.sort();
            started(&session_id, tools);
        }
        let watcher = {
            let (cancel, rt) = (control.cancel.clone(), rt.clone());
            tokio::spawn(async move {
                cancel.cancelled().await;
                rt.interrupt();
            })
        };
        let grace = Duration::from_secs_f64(self.settings.cancel_grace);
        let turn = rt.run_turn_report(prompt, EventSink::none());
        tokio::pin!(turn);
        let outcome = match timeout {
            None => turn.await.map_err(|e| ChatError::Failed(format!("{e:#}"))),
            Some(limit) => match tokio::time::timeout(limit, &mut turn).await {
                Ok(Ok(report)) => Ok(report),
                Ok(Err(e)) => Err(ChatError::Failed(format!("{e:#}"))),
                Err(_) => {
                    rt.interrupt();
                    if tokio::time::timeout(grace, &mut turn).await.is_err() {
                        tracing::warn!("the timed-out MCP chat did not stop within its grace period");
                    }
                    Err(ChatError::Timeout)
                }
            },
        };
        watcher.abort();
        // As C-lite closes the agent after every chat: the background processes the chat
        // started are stopped, its containers and remote connections released.
        let released = session_id.clone();
        let _ = tokio::task::spawn_blocking(move || clite_tools::env::reset_environment(&released)).await;
        hooks::fire_and_forget(
            &self.paths.home,
            "on_session_end",
            hook_args([
                ("session_id", json!(session_id)),
                ("platform", json!("mcp")),
                ("reason", json!("mcp_complete")),
                ("message_count", json!(rt.history().len())),
            ]),
        );
        let report = outcome?;
        Ok(ChatTurn { session_id, report })
    }
}

/// Python's repr of a string (single quotes unless the text holds one).
fn py_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// A small, redacted result rather than the full private transcript.
pub fn chat_result(turn: &ChatTurn) -> Value {
    let r = &turn.report;
    json!({
        "session_id": turn.session_id,
        "response": clite_tools::gate::redact(&r.final_text),
        "completed": r.completed,
        "interrupted": r.interrupted,
        "exit_reason": r.exit_reason,
        "error": r.error.as_deref().filter(|e| !e.is_empty()).map(clite_tools::gate::redact),
    })
}
