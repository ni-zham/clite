//! Headless agent turns and read-only skill access for the MCP surface.
//!
//! Chats run one at a time. Each one builds a runtime on the "mcp" platform with the headless
//! toolset (nobody is watching, so approvals are denied), resumes the session handle it was
//! given, and closes it when the turn ends. A server only accepts the session handles it has
//! issued itself, and remembers at most `max_sessions` of them. When a chat ends (or times out)
//! the background processes it started are stopped and its execution environment released, as
//! C-lite's per-chat worker process does.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_agent::{Runtime, RuntimeOptions, TurnReport};
use clite_core::approval::DenyAll;
use clite_core::hooks::{self, hook_args};
use clite_core::{Config, EventSink, Paths, Tool, ToolContext};
use clite_tools::tools::skills::{SkillViewTool, SkillsListTool, discover_skills};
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
    active: Mutex<Option<Arc<Runtime>>>,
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
            active: Mutex::new(None),
        })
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

    /// Search the available skills (`skills_list`); an empty query gives the overview.
    pub async fn search(&self, query: &str, limit: u64, category: &str) -> Result<Value, String> {
        let out = SkillsListTool
            .call(json!({"query": query, "limit": limit, "category": category}), &self.context())
            .await;
        serde_json::from_str(&out).map_err(|e| format!("skills_list returned no JSON: {e}"))
    }

    /// Read an available skill's instructions or one of its files (`skill_view`).
    pub async fn read(&self, name: &str, file_path: Option<&str>) -> Result<Value, String> {
        let offered = discover_skills(&self.cwd, &self.paths, &self.config, false, false);
        if !offered.iter().any(|s| s.name == name) {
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

    /// Interrupt the chat that is running, if any.
    pub fn interrupt(&self) {
        if let Some(rt) = self.active.lock().unwrap().as_ref() {
            rt.interrupt();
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
    /// was cancelled or its connection dropped) the turn is interrupted and still closes
    /// before the next chat may start.
    pub async fn chat(
        self: &Arc<Self>,
        prompt: String,
        session_id: Option<String>,
    ) -> Result<ChatTurn, ChatError> {
        let service = self.clone();
        let task = tokio::spawn(async move {
            let _turn = service.chat_lock.clone().lock_owned().await;
            service.run_chat(prompt, session_id).await
        });
        struct InterruptOnDrop(Option<Arc<McpService>>);
        impl Drop for InterruptOnDrop {
            fn drop(&mut self) {
                if let Some(service) = self.0.take() {
                    service.interrupt();
                }
            }
        }
        let mut guard = InterruptOnDrop(Some(self.clone()));
        let result = task.await;
        guard.0 = None;
        match result {
            Ok(r) => r,
            Err(e) => Err(ChatError::Failed(format!("the chat task failed: {e}"))),
        }
    }

    async fn run_chat(&self, prompt: String, session_id: Option<String>) -> Result<ChatTurn, ChatError> {
        if let Some(id) = &session_id
            && !self.knows_session(id)
        {
            return Err(ChatError::Failed("Unknown session_id; use one returned by this MCP server".into()));
        }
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
        *self.active.lock().unwrap() = Some(rt.clone());
        let timeout = Duration::from_secs_f64(self.settings.timeout);
        let grace = Duration::from_secs_f64(self.settings.cancel_grace);
        let turn = rt.run_turn_report(prompt, EventSink::none());
        tokio::pin!(turn);
        let outcome = match tokio::time::timeout(timeout, &mut turn).await {
            Ok(Ok(report)) => Ok(report),
            Ok(Err(e)) => Err(ChatError::Failed(format!("{e:#}"))),
            Err(_) => {
                rt.interrupt();
                if tokio::time::timeout(grace, &mut turn).await.is_err() {
                    tracing::warn!("the timed-out MCP chat did not stop within its grace period");
                }
                Err(ChatError::Timeout)
            }
        };
        *self.active.lock().unwrap() = None;
        let session_id = rt.session_id();
        // As C-lite closes the agent (and its worker process tree) after every chat: the
        // background processes the chat started are stopped, its containers and remote
        // connections released.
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
        self.remember(&session_id);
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
