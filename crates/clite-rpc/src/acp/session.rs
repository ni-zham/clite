//! `AcpSession`: a runtime as one ACP session (port of `acp/session.py`).
//!
//! This is the translation layer and nothing else: a prompt becomes a turn, the agent's events
//! become `session/update` notifications, and an approval the agent asks for becomes a
//! `session/request_permission` to the editor. A slash command arrives as a prompt, as ACP runs
//! one, and is answered by the command itself without the model seeing it. The session id is
//! the store's own, so `session/load` can bring the conversation back tomorrow.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use clite_agent::presentation::{result_failed, tool_preview};
use clite_agent::{Runtime, SlashAction, TurnReport};
use clite_core::events::with_events;
use clite_core::{AgentEvent, ApprovalChoice, ApprovalRequest, Approver, EventSink, Role, StatusKind};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{AcpError, AcpServer, CLIENT_REQUEST_TIMEOUT, REQUEST_FAILED, SESSION_BUSY};

/// How much of a tool result goes back to the editor.
pub const RESULT_PREVIEW_CHARS: usize = 400;
const TITLE_WIDTH: usize = 120;
/// How long an approval waits for the tool call it belongs to to be announced.
const CALL_LOOKUP: Duration = Duration::from_millis(250);

/// ACP's tool-call kind, from what the tool does; anything else is "other".
pub fn tool_kind(name: &str) -> &'static str {
    match name {
        "read_file" | "vision_analyze" => "read",
        "search_files" | "session_search" | "skills_list" => "search",
        "web_fetch" | "web_search" => "fetch",
        "write_file" | "patch" => "edit",
        "terminal" | "execute_code" | "process" => "execute",
        _ => "other",
    }
}

/// What the editor may answer. "Allow for this session" is c-lite's own option, offered with
/// the kind `allow_once` and honoured as a session approval.
pub const PERMISSION_OPTIONS: &[(&str, &str, &str, ApprovalChoice)] = &[
    ("allow_once", "Allow once", "allow_once", ApprovalChoice::Once),
    ("allow_session", "Allow for this session", "allow_once", ApprovalChoice::Session),
    ("allow_always", "Always allow", "allow_always", ApprovalChoice::Always),
    ("reject_once", "Reject", "reject_once", ApprovalChoice::Deny),
];

/// The options for a request: those whose answer the request can take, and always Reject.
pub fn permission_options(allowed: &[ApprovalChoice]) -> Vec<Value> {
    PERMISSION_OPTIONS
        .iter()
        .filter(|(_, _, _, choice)| *choice == ApprovalChoice::Deny || allowed.contains(choice))
        .map(|(id, name, kind, _)| json!({"optionId": id, "name": name, "kind": kind}))
        .collect()
}

/// The client's answer as a choice. Silence, a cancelled prompt and an option never offered
/// all mean no: a client must not unlock a command by saying nothing.
pub fn permission_choice(reply: Option<&Value>, allowed: &[ApprovalChoice]) -> ApprovalChoice {
    let outcome = reply.and_then(|r| r.get("outcome")).filter(|o| o.is_object());
    let Some(outcome) = outcome.filter(|o| o.get("outcome").and_then(Value::as_str) == Some("selected"))
    else {
        return ApprovalChoice::Deny;
    };
    let Some(option) = outcome.get("optionId").and_then(Value::as_str) else { return ApprovalChoice::Deny };
    PERMISSION_OPTIONS
        .iter()
        .find(|(id, ..)| *id == option)
        .map(|(.., choice)| *choice)
        .filter(|c| allowed.contains(c))
        .unwrap_or(ApprovalChoice::Deny)
}

/// The `tool_call` update for a tool that has started (or a stored one being replayed).
pub fn tool_call_event(call_id: &str, name: &str, args: &Value) -> Value {
    let preview = tool_preview(name, args, TITLE_WIDTH);
    let mut update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call_id,
        "title": if preview.trim().is_empty() { name.to_string() } else { preview },
        "kind": tool_kind(name),
        "status": "in_progress",
        "rawInput": args,
        "content": [],
    });
    if let Some(path) = args.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        update["locations"] = json!([{"path": path}]);
    }
    update
}

/// The `tool_call_update` for a finished tool, its result clipped. No `rawOutput`: it could
/// carry the whole payload between two protocol messages.
pub fn tool_result_event(call_id: &str, result: &str) -> Value {
    let clipped: String = result.chars().take(RESULT_PREVIEW_CHARS).collect();
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "status": if result_failed(result) { "failed" } else { "completed" },
        "content": [{"type": "content", "content": {
            "type": "text",
            "text": if clipped.is_empty() { "(no output)".to_string() } else { clipped },
        }}],
    })
}

/// Stored arguments as an object; what cannot be read is replayed as `{}`.
pub fn decode_arguments(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(v @ Value::Object(_)) => v,
        _ => json!({}),
    }
}

/// The task list as an ACP plan; cancelled items stay out (showing them done would lie).
pub fn plan_entries(todos: &[clite_agent::TodoItem]) -> Vec<Value> {
    todos
        .iter()
        .filter(|t| matches!(t.status.as_str(), "pending" | "in_progress" | "completed"))
        .map(|t| json!({"content": t.content, "priority": "medium", "status": t.status}))
        .collect()
}

/// The slash commands an editor may type, in the protocol's words.
pub fn command_list() -> Vec<Value> {
    Runtime::slash_commands()
        .iter()
        .map(|c| {
            let mut command = json!({"name": c.name, "description": c.help});
            if !c.args_hint.is_empty() {
                command["input"] = json!({"hint": c.args_hint});
            }
            command
        })
        .collect()
}

/// The `stopReason` of a finished turn. A turn that ended without an answer is a failed
/// request, not an empty reply.
pub fn stop_reason(report: &TurnReport) -> Result<&'static str, AcpError> {
    if report.interrupted || report.exit_reason == "interrupted" {
        return Ok("cancelled");
    }
    if report.completed {
        return Ok("end_turn");
    }
    match report.exit_reason.as_str() {
        "refusal" => Ok("refusal"),
        "budget_exhausted" => Ok("max_turn_requests"),
        other => Err(AcpError::new(
            REQUEST_FAILED,
            report.error.clone().unwrap_or_else(|| format!("the turn ended without an answer ({other})")),
        )),
    }
}

/// What the session and its approver share: built before the runtime, filled in after.
pub struct Link {
    server: Weak<AcpServer>,
    id: OnceLock<String>,
    /// Tool calls announced but not finished: (call id, tool name, the `tool_call` update).
    calls: Mutex<Vec<(String, String, Value)>>,
    approvals: AtomicU64,
}

impl Link {
    pub fn new(server: Weak<AcpServer>) -> Arc<Self> {
        Arc::new(Link {
            server,
            id: OnceLock::new(),
            calls: Mutex::new(Vec::new()),
            approvals: AtomicU64::new(0),
        })
    }

    fn id(&self) -> String {
        self.id.get().cloned().unwrap_or_default()
    }

    fn update(&self, update: Value) {
        if let Some(server) = self.server.upgrade() {
            server.notify("session/update", json!({"sessionId": self.id(), "update": update}));
        }
    }

    fn chunk(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            self.update(json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}));
        }
    }

    /// The running call of this tool, newest first; tools run in parallel, so the name picks
    /// the call when there is one of each.
    fn running_call(&self, tool: &str) -> Option<Value> {
        let calls = self.calls.lock().unwrap();
        calls.iter().rev().find(|(_, name, _)| name == tool).map(|(.., call)| call.clone())
    }

    /// A call to hang a permission on when no tool call is running.
    fn stand_in_call(&self, command: &str) -> Value {
        let number = self.approvals.fetch_add(1, Ordering::SeqCst) + 1;
        json!({
            "toolCallId": format!("approval-{number}"),
            "title": command,
            "kind": "execute",
            "status": "pending",
            "rawInput": {"command": command},
            "content": [],
        })
    }
}

#[async_trait]
impl Approver for Link {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        let Some(server) = self.server.upgrade() else { return ApprovalChoice::Deny };
        // The tool's start is announced from the event stream; give it a moment to land so the
        // question points at the call it is about.
        let deadline = tokio::time::Instant::now() + CALL_LOOKUP;
        let mut call = self.running_call(&request.tool_name);
        while call.is_none() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
            call = self.running_call(&request.tool_name);
        }
        let mut call = call.unwrap_or_else(|| self.stand_in_call(&request.command));
        if let Some(object) = call.as_object_mut() {
            object.remove("sessionUpdate");
        }
        let timeout = server
            .factory
            .config()
            .get_f64("approvals.timeout")
            .filter(|t| *t > 0.0)
            .map(clite_core::seconds)
            .unwrap_or(CLIENT_REQUEST_TIMEOUT);
        let params = json!({
            "sessionId": self.id(),
            "toolCall": call,
            "options": permission_options(&request.choices),
        });
        let reply = server.request_client(&self.id(), "session/request_permission", &params, timeout).await;
        permission_choice(reply.as_ref(), &request.choices)
    }
}

pub struct AcpSession {
    pub id: String,
    pub runtime: Arc<Runtime>,
    link: Arc<Link>,
    /// The prompt that runs, and what cancels it. One at a time: a second one is refused as
    /// busy, never queued.
    running: Mutex<Option<CancellationToken>>,
}

/// Ends the prompt of a session when it is dropped.
struct Running<'a>(&'a AcpSession);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.lock().unwrap().take();
    }
}

impl AcpSession {
    pub fn new(runtime: Arc<Runtime>, link: Arc<Link>) -> Arc<Self> {
        let id = runtime.session_id();
        let _ = link.id.set(id.clone());
        Arc::new(AcpSession { id, runtime, link, running: Mutex::new(None) })
    }

    pub fn busy(&self) -> bool {
        self.running.lock().unwrap().is_some() || self.runtime.is_busy()
    }

    pub fn cancel(&self) {
        if let Some(prompt) = self.running.lock().unwrap().as_ref() {
            prompt.cancel();
        }
        self.runtime.interrupt();
    }

    /// Run one prompt to its end and return its `stopReason`.
    pub async fn prompt(&self, text: &str) -> Result<&'static str, AcpError> {
        let busy = || AcpError::new(SESSION_BUSY, "a turn is already running in this session");
        let cancelled = CancellationToken::new();
        {
            let mut running = self.running.lock().unwrap();
            if running.is_some() {
                return Err(busy());
            }
            *running = Some(cancelled.clone());
        }
        let _running = Running(self);
        // From here on a cancel finds it; the rest does not hold up what the client sends next.
        tokio::task::yield_now().await;
        let (name, _) = clite_agent::slash::split_command(text);
        let mut input = text.to_string();
        if !name.is_empty() {
            let result = self.runtime.slash(text).await;
            match result.action {
                Some(SlashAction::Submit(submitted)) => input = submitted,
                _ => {
                    self.link.chunk("agent_message_chunk", &result.text);
                    return Ok("end_turn");
                }
            }
        }
        let turn = self.runtime.begin_turn().map_err(|_| busy())?;
        if cancelled.is_cancelled() {
            self.runtime.interrupt(); // it came before there was a turn
        }
        let (sink, mut events) = EventSink::channel();
        let hand_on = |event| forward_event(&self.link, &self.runtime, event);
        let report = with_events(turn.run(input, sink), &mut events, hand_on).await;
        self.link.calls.lock().unwrap().clear();
        // The title is made after the turn.
        let (link, runtime) = (self.link.clone(), Arc::downgrade(&self.runtime));
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(runtime) = runtime.upgrade() else { return };
                if matches!(event, AgentEvent::Status { kind: StatusKind::Title, .. }) {
                    forward_event(&link, &runtime, event);
                }
            }
        });
        stop_reason(&report)
    }

    /// Send the stored conversation back as updates, as `session/load` asks: what was typed,
    /// what was answered and the calls in between, results clipped like live ones.
    pub fn replay(&self) {
        for message in self.runtime.history() {
            if clite_agent::messages::is_internal(&message) {
                continue;
            }
            match message.role {
                Role::User => self.link.chunk("user_message_chunk", message.text()),
                Role::Assistant => {
                    self.link.chunk("agent_message_chunk", message.text());
                    for call in &message.tool_calls {
                        self.link.update(tool_call_event(
                            &call.id,
                            &call.name,
                            &decode_arguments(&call.arguments),
                        ));
                    }
                }
                Role::Tool => self
                    .link
                    .update(tool_result_event(message.tool_call_id.as_deref().unwrap_or(""), message.text())),
                _ => {}
            }
        }
    }

    /// Tell the client which commands it can type; sent once, after the session is made.
    pub fn announce_commands(&self) {
        self.link.update(
            json!({"sessionUpdate": "available_commands_update", "availableCommands": command_list()}),
        );
    }
}

fn forward_event(link: &Link, runtime: &Runtime, event: AgentEvent) {
    match event {
        AgentEvent::Delta { text } => link.chunk("agent_message_chunk", &text),
        AgentEvent::Reasoning { text } => link.chunk("agent_thought_chunk", &text),
        AgentEvent::ToolStart { call_id, name, args } => {
            let call = tool_call_event(&call_id, &name, &args);
            link.calls.lock().unwrap().push((call_id, name, call.clone()));
            link.update(call);
        }
        AgentEvent::ToolComplete { call_id, name, result, .. } => {
            link.calls.lock().unwrap().retain(|(id, ..)| *id != call_id);
            link.update(tool_result_event(&call_id, &result));
            if name == "todo" {
                link.update(json!({"sessionUpdate": "plan", "entries": plan_entries(&runtime.todos())}));
            }
        }
        // The only status ACP has a place for is the session's title.
        AgentEvent::Status { kind: StatusKind::Title, .. } => {
            link.update(json!({"sessionUpdate": "session_info_update", "title": runtime.title()}));
        }
        _ => {}
    }
}
