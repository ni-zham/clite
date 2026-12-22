//! A runtime session whose events become JSON-RPC events (port of `rpc/session.py`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

use clite_agent::messages::{is_internal, is_summary, user_visible_text};
use clite_agent::presentation::{result_failed, tool_diffs, tool_preview, tool_summary};
use clite_agent::{Begun, BusyMode, Line, Next, Runtime, SlashAction, TURN_END, TurnQueue, TurnReport};
use clite_core::events::with_events;
use clite_core::{
    AgentEvent, ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice, EventSink, Role, StatusKind,
    SubagentEvent,
};

use crate::hub::{Hub, To};
use crate::peer::Asked;
use crate::protocol::{RpcError, SUBAGENT_EVENTS};
use crate::replay::EventLog;
use crate::server::RpcServer;

const RESULT_PREVIEW_CHARS: usize = 400;
const PREVIEW_WIDTH: usize = 120;
const TURN_TEXT_CHARS: usize = 2000;

/// What `prompt.submit` did with a line; the turn's id with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    Started(String),
    Queued(String),
    Steered,
    Rejected,
}

impl Submitted {
    /// The id of the turn the line became, if it became one.
    pub fn turn_id(&self) -> &str {
        match self {
            Submitted::Started(id) | Submitted::Queued(id) => id,
            Submitted::Steered | Submitted::Rejected => "",
        }
    }
}

#[derive(Debug, Clone)]
struct Turn {
    id: String,
    text: String,
    attachments: Vec<String>,
    enqueued_at: f64,
}

impl Turn {
    fn new(text: &str, attachments: Vec<String>) -> Turn {
        Turn { id: short_id(), text: text.to_string(), attachments, enqueued_at: now() }
    }
}

impl Line for Turn {
    fn text(&self) -> &str {
        &self.text
    }
    fn is_plain(&self) -> bool {
        self.attachments.is_empty()
    }
}

/// What ties a session to the connection it answers on. A session outlives its connection
/// (see `DetachedSessions`), so the link is rebound on `session.attach`.
pub struct Link {
    hub: Arc<Hub>,
    server: Mutex<Weak<RpcServer>>,
    /// The session got another connection.
    moved: Notify,
    closed: CancellationToken,
    id: OnceLock<String>,
}

impl Link {
    fn new(hub: Arc<Hub>, server: &Arc<RpcServer>) -> Arc<Self> {
        Arc::new(Link {
            hub,
            server: Mutex::new(Arc::downgrade(server)),
            moved: Notify::new(),
            closed: CancellationToken::new(),
            id: OnceLock::new(),
        })
    }
    fn id(&self) -> &str {
        self.id.get().map(String::as_str).unwrap_or("")
    }
    fn server(&self) -> Option<Arc<RpcServer>> {
        self.server.lock().unwrap().upgrade().filter(|s| !s.is_closed())
    }

    pub fn emit(&self, event_type: &str, payload: Value) {
        let to = || match self.server() {
            _ if self.closed.is_cancelled() => To::Nobody,
            Some(server) => server.to(),
            None => To::Log,
        };
        self.hub.emit(to, event_type, self.id(), payload);
    }

    /// The connection of the session, once it has one. `None` when the session is closed.
    async fn connected(&self) -> Option<Arc<RpcServer>> {
        loop {
            let moved = self.moved.notified();
            tokio::pin!(moved);
            moved.as_mut().enable(); // before the look, so that no move is missed
            if self.closed.is_cancelled() {
                return None;
            }
            if let Some(server) = self.server() {
                return Some(server);
            }
            tokio::select! {
                _ = &mut moved => {}
                _ = self.closed.cancelled() => {}
            }
        }
    }

    /// Ask the client and wait for its reply, at most `timeout`. A client that goes away and
    /// comes back in that time is asked again.
    async fn ask(&self, name: &str, params: Value, timeout: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let server = tokio::time::timeout_at(deadline, self.connected()).await.ok()??;
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match server.request_client(self.id(), name, &params, left).await {
                Asked::Answered(answer) => return answer,
                // A connection that is closing says so in a moment.
                Asked::Gone => tokio::task::yield_now().await,
            }
        }
    }
}

/// Approvals and questions go to the client as server requests; no answer is a no.
struct RpcApprover {
    link: Arc<Link>,
}

#[async_trait]
impl Approver for RpcApprover {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        let config = self.link.hub.factory.config();
        let timeout = config
            .get_f64("approvals.timeout")
            .filter(|t| *t > 0.0)
            .map(clite_core::seconds)
            .unwrap_or(crate::protocol::SERVER_REQUEST_TIMEOUT);
        let choices: Vec<&str> = request.choices.iter().map(ApprovalChoice::as_str).collect();
        let params = json!({
            "session_id": self.link.id(),
            "command": request.command,
            "description": request.description,
            "pattern_keys": request.pattern_keys,
            "choices": choices,
        });
        let reply = self.link.ask("approval.request", params, timeout).await;
        reply
            .and_then(|r| r["choice"].as_str().and_then(ApprovalChoice::parse))
            .filter(|c| request.choices.contains(c))
            .unwrap_or(ApprovalChoice::Deny)
    }

    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        // The contract carries labels only; a client shows no descriptions.
        let choices = ClarifyChoice::labels(&choices);
        let params = json!({"session_id": self.link.id(), "question": question, "choices": choices});
        let reply = self.link.ask("clarify.request", params, crate::protocol::SERVER_REQUEST_TIMEOUT).await?;
        reply["answer"].as_str().map(str::to_string).filter(|a| !a.is_empty())
    }
}

pub struct RpcSession {
    pub id: String,
    pub runtime: Arc<Runtime>,
    link: Arc<Link>,
    queue: TurnQueue<Turn>,
    /// Held while the queue changes and the change is told, so that clients hear of the
    /// changes in the order they happened.
    order: Mutex<()>,
    closing: AtomicBool,
    released: CancellationToken,
    me: Weak<RpcSession>,
}

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

fn clip_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

impl RpcSession {
    /// Build the runtime and register the session on `server`.
    pub async fn create(server: &Arc<RpcServer>, spec: crate::hub::SessionSpec) -> anyhow::Result<Arc<Self>> {
        let link = Link::new(server.hub().clone(), server);
        let approver = Arc::new(RpcApprover { link: link.clone() });
        let runtime = server.hub().factory.create(&spec, approver).await?;
        let id = short_id();
        link.id.set(id.clone()).ok();
        Ok(Arc::new_cyclic(|me| RpcSession {
            id,
            queue: TurnQueue::new(runtime.clone()),
            runtime,
            link,
            order: Mutex::new(()),
            closing: AtomicBool::new(false),
            released: CancellationToken::new(),
            me: me.clone(),
        }))
    }

    /// Serve the session on `server` from now on. `log` is the hub's: while it is locked, no
    /// event is sent and no other connection takes the session. False when the session has
    /// just been closed, because its client was away for too long.
    pub(crate) fn move_to(self: &Arc<Self>, server: &Arc<RpcServer>, log: &mut EventLog) -> bool {
        match self.link.server() {
            Some(old) if Arc::ptr_eq(&old, server) => return !self.is_closed(),
            Some(old) => {
                old.release_session(&self.id);
                let told = json!({"message": "This conversation was opened in another window.", "code": 0});
                old.write_event(log.number("error", &self.id, told));
            }
            None if self.link.hub.detached.adopt(&self.id).is_none() => return false,
            None => {}
        }
        *self.link.server.lock().unwrap() = Arc::downgrade(server);
        server.add_session(self.clone());
        self.link.moved.notify_waiters();
        true
    }

    fn emit(&self, event_type: &str, payload: Value) {
        self.link.emit(event_type, payload);
    }

    fn order(&self) -> MutexGuard<'_, ()> {
        self.order.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A turn is running or waiting.
    pub fn busy(&self) -> bool {
        self.queue.busy()
    }

    pub fn is_closed(&self) -> bool {
        self.link.closed.is_cancelled()
    }

    // ── state ────────────────────────────────────────────────────────────────────────────

    pub fn info(&self) -> Value {
        let rt = &self.runtime;
        let agent = rt.agent();
        let route = agent.route();
        let settings = agent.compress_settings();
        let ctx = rt.context_usage();
        let percent = if ctx.window_tokens > 0 {
            (ctx.used_tokens as f64 * 1000.0 / ctx.window_tokens as f64).round() / 10.0
        } else {
            0.0
        };
        let mut tools: Vec<String> = agent.tool_names().iter().cloned().collect();
        tools.sort();
        json!({
            "session_id": self.id,
            "stored_session_id": agent.session_id,
            "title": agent.title(),
            "platform": rt.platform(),
            "model": route.model,
            "provider": route.provider,
            "cwd": rt.cwd().display().to_string(),
            // The runtime's own state, as Python's `ChatSession.info`: a turn that has ended
            // reports idle even while the queue's worker is on its way out.
            "busy": rt.is_busy(),
            "yolo": rt.yolo(),
            "mode": rt.mode().as_str(),
            "message_count": agent.message_count(),
            "tools": tools,
            "toolsets": rt.config().get_list("toolsets"),
            "reasoning_effort": agent.reasoning_effort(),
            "context": {
                "engine": "compressor",
                "context_length": ctx.window_tokens,
                "threshold_tokens": settings.threshold_tokens,
                "last_prompt_tokens": agent.last_prompt_tokens(),
                "compression_count": agent.compression_count(),
                "usage_percent": percent,
                "messages": agent.message_count(),
                "model": route.model,
                "provider": route.provider,
            },
        })
    }

    pub fn emit_info(&self) {
        self.emit("session.info", self.info());
    }

    /// The transcript in display form (internal notes left out).
    pub fn history(&self) -> Value {
        let messages: Vec<Value> = self
            .runtime
            .agent()
            .messages()
            .iter()
            .filter(|m| !is_internal(m))
            .map(|m| {
                json!({
                    "role": match m.role {
                        Role::User => "user",
                        Role::Assistant => "assistant",
                        Role::Tool => "tool",
                        Role::System => "system",
                    },
                    "text": user_visible_text(m),
                    "tool_name": m.name.clone().unwrap_or_default(),
                    "tool_calls": m.tool_calls.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
                    "is_summary": is_summary(m),
                    "timestamp": Value::Null,
                })
            })
            .collect();
        json!({"messages": messages})
    }

    pub fn queue_snapshot(&self) -> Value {
        let waiting = self.queue.waiting();
        let item = |t: &Turn| json!({"turn_id": t.id, "text": t.text, "enqueued_at": t.enqueued_at});
        json!({"items": waiting.iter().map(item).collect::<Vec<_>>()})
    }

    fn note_queue(&self, event: &str, turn: Option<&Turn>) {
        self.emit(
            "queue.update",
            json!({
                "event": event,
                "turn_id": turn.map(|t| t.id.as_str()).unwrap_or(""),
                "text": turn.map(|t| t.text.as_str()).unwrap_or(""),
                "enqueued_at": turn.map(|t| t.enqueued_at).unwrap_or(0.0),
            }),
        );
    }

    pub fn queue_remove(&self, turn_id: &str) -> bool {
        let _order = self.order();
        let removed = self.queue.remove(|t| t.id == turn_id);
        if let Some(turn) = &removed {
            self.note_queue("removed", Some(turn));
        }
        removed.is_some()
    }

    pub fn queue_clear(&self) {
        let _order = self.order();
        self.queue.clear();
        self.note_queue("clear", None);
    }

    // ── turns ────────────────────────────────────────────────────────────────────────────

    /// Tell the running turn something: the model reads it before its next step. With no turn
    /// to tell it to, it is a message like any other.
    pub fn steer(&self, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            self.submit(text, Some(BusyMode::Steer), Vec::new());
        }
    }

    pub fn interrupt(&self) {
        self.queue.interrupt();
    }

    /// Start, queue, steer or reject a line, by `mode` (default `display.busy_input_mode`).
    pub fn submit(&self, text: &str, mode: Option<BusyMode>, attachments: Vec<String>) -> Submitted {
        let mode = mode.unwrap_or_else(|| BusyMode::from_config(&self.runtime.config()));
        let turn = Turn::new(text, attachments);
        let _order = self.order();
        match self.queue.submit(turn.clone(), mode) {
            clite_agent::Submitted::Started(next) => {
                if let Some(me) = self.me.upgrade() {
                    tokio::spawn(me.work(next));
                }
                Submitted::Started(turn.id)
            }
            clite_agent::Submitted::Queued { .. } => {
                self.note_queue("enqueued", Some(&turn));
                Submitted::Queued(turn.id)
            }
            clite_agent::Submitted::Steered => Submitted::Steered,
            clite_agent::Submitted::Rejected(_) => Submitted::Rejected,
        }
    }

    /// Runs the turns, from `next` until none waits.
    async fn work(self: Arc<Self>, mut next: Next<Turn>) {
        loop {
            let Next { line, turn } = next;
            let (complete, unread) = self.run_turn(line, turn).await;
            self.emit_info();
            // The session is free before the end of the turn is told: whoever answers to that
            // must not find it busy.
            let _order = self.order();
            let unread: Vec<Turn> = unread.iter().map(|text| Turn::new(text, Vec::new())).collect();
            let added = unread.clone();
            let following = self.queue.finish(unread);
            self.emit("turn.complete", complete);
            added.iter().for_each(|turn| self.note_queue("enqueued", Some(turn)));
            let Some(following) = following else { return };
            self.note_queue("started", Some(&following.line));
            next = following;
        }
    }

    /// Run one turn. Returns its `turn.complete`, and what the user added that it did not read.
    async fn run_turn(&self, line: Turn, turn: Begun) -> (Value, Vec<String>) {
        self.emit("turn.start", json!({"turn_id": line.id, "text": clip_chars(&line.text, TURN_TEXT_CHARS)}));
        let started = Instant::now();
        for path in &line.attachments {
            if let Err(e) = self.runtime.queue_image(path) {
                self.emit("error", json!({"message": format!("{e:#}"), "code": 0}));
            }
        }
        let (sink, mut events) = EventSink::channel();
        let result = with_events(turn.run(line.text, sink), &mut events, |e| self.forward(e)).await;
        self.forward_later(events);
        let seconds = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        match result {
            Ok(mut report) => {
                let unread = std::mem::take(&mut report.unread);
                (turn_complete(&line.id, &report, seconds), unread)
            }
            Err(e) => {
                let message = format!("{e:#}");
                self.emit("error", json!({"message": message, "code": 0}));
                let failed = json!({
                    "turn_id": line.id,
                    "final_response": "",
                    "completed": false,
                    "interrupted": false,
                    "error": message,
                    "exit_reason": "internal_error",
                    "api_calls": 0,
                    "duration": seconds,
                    "usage": usage_totals(&Default::default()),
                    "cost_usd": Value::Null,
                    "estimated_cost_usd": Value::Null,
                });
                (failed, Vec::new())
            }
        }
    }

    /// The title is made after the turn, and a subagent in the background goes on after it:
    /// they are told too, for as long as somebody may send them.
    fn forward_later(&self, mut events: UnboundedReceiver<AgentEvent>) {
        let session = self.me.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(session) = session.upgrade().filter(|s| !s.is_closed()) else { return };
                if matches!(
                    event,
                    AgentEvent::Status { kind: StatusKind::Title, .. } | AgentEvent::Subagent { .. }
                ) {
                    session.forward(event);
                }
            }
        });
    }

    fn forward(&self, event: AgentEvent) {
        match event {
            AgentEvent::Delta { text } => self.emit("message.delta", json!({"text": text})),
            AgentEvent::Reasoning { text } => self.emit("reasoning.delta", json!({"text": text})),
            AgentEvent::Step { iteration } => self.emit("turn.step", json!({"iteration": iteration})),
            AgentEvent::ResponseStart | AgentEvent::Usage { .. } => {}
            AgentEvent::Message { message } => self.emit(
                "message.complete",
                json!({
                    "role": match message.role {
                        Role::User => "user",
                        Role::Assistant => "assistant",
                        Role::Tool => "tool",
                        Role::System => "system",
                    },
                    "text": message.text(),
                    "tool_calls": message.tool_calls.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
                }),
            ),
            AgentEvent::ToolStart { call_id, name, args } => {
                let preview = tool_preview(&name, &args, PREVIEW_WIDTH);
                let args = if args.is_object() { args } else { json!({}) };
                self.emit(
                    "tool.start",
                    json!({"call_id": call_id, "name": name, "args": args, "preview": preview}),
                )
            }
            AgentEvent::ToolComplete { call_id, name, result, seconds, .. } => {
                let diff: Vec<String> = tool_diffs(&result).into_iter().map(|(_, text)| text).collect();
                self.emit(
                    "tool.complete",
                    json!({
                        "call_id": call_id,
                        "name": name,
                        "duration": (seconds * 1000.0).round() / 1000.0,
                        "failed": result_failed(&result),
                        "result_preview": clip_chars(&result, RESULT_PREVIEW_CHARS),
                        "diff": diff.join("\n"),
                        "summary": tool_summary(&result, PREVIEW_WIDTH),
                    }),
                )
            }
            AgentEvent::Status { kind: StatusKind::Title, .. } => self.emit_info(),
            AgentEvent::Status { kind, text } => {
                let kind = serde_json::to_value(kind).unwrap_or_else(|_| json!("warning"));
                self.emit("status.update", json!({"kind": kind, "text": text}))
            }
            AgentEvent::Subagent { event, payload } => {
                if event == SubagentEvent::Text {
                    return;
                }
                let event = serde_json::to_value(event).unwrap_or_default();
                if !SUBAGENT_EVENTS.contains(&event.as_str().unwrap_or("")) {
                    return;
                }
                let s = |k: &str| match &payload[k] {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                let n = |k: &str| payload[k].as_u64().unwrap_or(0);
                self.emit(
                    "subagent.update",
                    json!({
                        "event": event,
                        "index": n("index"),
                        "goal": s("goal"),
                        "tool": s("tool"),
                        "status": s("status"),
                        "args": s("args"),
                        "iteration": n("iteration"),
                        "model": s("model"),
                        "spawn_id": s("spawn_id"),
                    }),
                )
            }
        }
    }

    // ── slash commands ───────────────────────────────────────────────────────────────────

    pub async fn run_slash(&self, command: &str) -> Result<Value, RpcError> {
        let line = if command.trim_start().starts_with('/') {
            command.trim().to_string()
        } else {
            format!("/{}", command.trim())
        };
        let name = line.trim_start_matches('/').split_whitespace().next().unwrap_or("").to_lowercase();
        let known =
            Runtime::slash_commands().iter().find(|c| c.name == name || c.aliases.contains(&name.as_str()));
        if self.busy() && !known.is_some_and(|c| c.busy_allowed) {
            return Err(RpcError::busy(format!(
                "/{name} has to wait: a turn is running. Use /stop first, or try again after it."
            )));
        }
        let result = self.runtime.slash(&line).await;
        let data = if result.data.is_null() { json!({}) } else { result.data.clone() };
        let (text, action, turn_id) = match result.action {
            Some(SlashAction::Submit(prompt)) => {
                let turn = self.submit(&prompt, Some(BusyMode::Queue), Vec::new());
                (String::new(), json!("submit"), turn.turn_id().to_string())
            }
            Some(SlashAction::Queue(prompt)) => {
                let turn = self.submit(&prompt, Some(BusyMode::Queue), Vec::new());
                (result.text, json!("queue"), turn.turn_id().to_string())
            }
            Some(SlashAction::Stop) => {
                self.interrupt();
                (result.text, json!("stop"), String::new())
            }
            Some(SlashAction::NewSession) => (result.text, json!("new"), String::new()),
            Some(SlashAction::Resumed) => (result.text, json!("resume"), String::new()),
            Some(SlashAction::Quit) => (result.text, json!("quit"), String::new()),
            Some(SlashAction::Clipboard(copy)) => (copy, json!("clipboard"), String::new()),
            Some(SlashAction::Clear) => (result.text, json!("clear"), String::new()),
            None => (result.text, Value::Null, String::new()),
        };
        if result.is_error && action.is_null() {
            return Ok(json!({"text": text, "action": "error", "turn_id": turn_id, "data": data}));
        }
        Ok(json!({"text": text, "action": action, "turn_id": turn_id, "data": data}))
    }

    /// Stop everything: drop the queue, interrupt the turn, refuse new work.
    pub fn close(&self) {
        let Some(me) = self.me.upgrade() else { return };
        if !self.closing.swap(true, Ordering::SeqCst) {
            self.link.closed.cancel();
            self.queue.close();
            tokio::spawn(me.release());
        }
    }

    /// Release the session's container or remote connections (docker rm, ssh -O exit) once its
    /// turn has ended: the command that was stopped may still use them.
    async fn release(self: Arc<Self>) {
        self.queue.ended(TURN_END).await;
        let session_id = self.runtime.session_id();
        let clean = move || clite_tools::environments::cleanup_environment(&session_id);
        let _ = tokio::task::spawn_blocking(clean).await;
        self.released.cancel();
    }

    /// Wait until a closed session has let go of everything.
    pub async fn released(&self) {
        self.released.cancelled().await;
    }
}

pub fn usage_totals(usage: &clite_core::Usage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_write_tokens": usage.cache_write_tokens,
        "reasoning_tokens": usage.reasoning_tokens,
        "prompt_tokens": usage.prompt_tokens(),
        "estimated_cost_usd": Value::Null,
    })
}

fn turn_complete(turn_id: &str, report: &TurnReport, seconds: f64) -> Value {
    let mut usage = usage_totals(&report.usage);
    usage["estimated_cost_usd"] = json!(report.cost_usd);
    json!({
        "turn_id": turn_id,
        "final_response": report.final_text,
        "completed": report.completed,
        "interrupted": report.interrupted,
        "error": report.error,
        "exit_reason": report.exit_reason,
        "api_calls": report.api_calls,
        "duration": seconds,
        "usage": usage,
        "cost_usd": report.cost_usd,
        "estimated_cost_usd": report.cost_usd,
    })
}
