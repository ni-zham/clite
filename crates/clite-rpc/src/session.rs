//! A runtime session whose events become JSON-RPC events (port of `rpc/session.py`), with the
//! turn queue and busy policy of `runtime/session.py`'s `TurnQueue`.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};

use clite_agent::messages::{STEER_PREFIX, is_internal, is_summary, user_visible_text};
use clite_agent::presentation::{result_failed, tool_diffs, tool_preview, tool_summary};
use clite_agent::{Runtime, SlashAction, TurnReport};
use clite_core::{
    AgentEvent, ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice, EventSink, Role, StatusKind,
    SubagentEvent,
};

use crate::hub::Hub;
use crate::protocol::{RpcError, SUBAGENT_EVENTS};
use crate::server::RpcServer;

const RESULT_PREVIEW_CHARS: usize = 400;
const PREVIEW_WIDTH: usize = 120;
const TURN_TEXT_CHARS: usize = 2000;

/// What `prompt.submit` did with a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submitted {
    Started,
    Queued,
    Steered,
    Rejected,
}

/// What a line that arrives during a turn does (`display.busy_input_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyMode {
    Interrupt,
    Queue,
    Steer,
    Reject,
}

impl BusyMode {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "interrupt" => BusyMode::Interrupt,
            "queue" => BusyMode::Queue,
            "steer" => BusyMode::Steer,
            "reject" => BusyMode::Reject,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
struct Turn {
    id: String,
    text: String,
    attachments: Vec<String>,
    enqueued_at: f64,
}

#[derive(Default)]
struct Queue {
    turns: VecDeque<Turn>,
    /// Ids announced as "enqueued": only these get a "started".
    waiting: HashSet<String>,
    /// A turn was taken off the queue and has not announced its end yet.
    running: bool,
    worker: bool,
}

/// What ties a session to the connection it answers on. A session outlives its connection
/// (see `DetachedSessions`), so the link is rebound on `session.attach`.
pub struct Link {
    hub: Arc<Hub>,
    server: Mutex<Weak<RpcServer>>,
    id: OnceLock<String>,
}

impl Link {
    fn new(hub: Arc<Hub>, server: &Arc<RpcServer>) -> Arc<Self> {
        Arc::new(Link { hub, server: Mutex::new(Arc::downgrade(server)), id: OnceLock::new() })
    }
    fn id(&self) -> &str {
        self.id.get().map(String::as_str).unwrap_or("")
    }
    fn server(&self) -> Option<Arc<RpcServer>> {
        self.server.lock().unwrap().upgrade().filter(|s| !s.is_closed())
    }
    pub fn emit(&self, event_type: &str, payload: Value) {
        match self.server() {
            Some(server) => server.emit(event_type, self.id(), payload),
            None => self.hub.emit(None, event_type, self.id(), payload),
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
        let Some(server) = self.link.server() else { return ApprovalChoice::Deny };
        let timeout = server
            .config()
            .get_f64("approvals.timeout")
            .filter(|t| *t > 0.0)
            .map(Duration::from_secs_f64)
            .unwrap_or(crate::protocol::SERVER_REQUEST_TIMEOUT);
        let choices: Vec<&str> = request.choices.iter().map(ApprovalChoice::as_str).collect();
        let params = json!({
            "session_id": self.link.id(),
            "command": request.command,
            "description": request.description,
            "pattern_keys": request.pattern_keys,
            "choices": choices,
        });
        let reply = server.request_client("approval.request", params, timeout).await;
        reply
            .and_then(|r| r["choice"].as_str().and_then(ApprovalChoice::parse))
            .filter(|c| request.choices.contains(c))
            .unwrap_or(ApprovalChoice::Deny)
    }

    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        let server = self.link.server()?;
        // The contract carries labels only; a client shows no descriptions.
        let choices = ClarifyChoice::labels(&choices);
        let params = json!({"session_id": self.link.id(), "question": question, "choices": choices});
        let reply =
            server.request_client("clarify.request", params, crate::protocol::SERVER_REQUEST_TIMEOUT).await?;
        reply["answer"].as_str().map(str::to_string).filter(|a| !a.is_empty())
    }
}

pub struct RpcSession {
    pub id: String,
    pub runtime: Arc<Runtime>,
    link: Arc<Link>,
    queue: Mutex<Queue>,
    closed: AtomicBool,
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
            runtime,
            link,
            queue: Mutex::new(Queue::default()),
            closed: AtomicBool::new(false),
            me: me.clone(),
        }))
    }

    pub(crate) fn rebind(&self, server: &Arc<RpcServer>) {
        *self.link.server.lock().unwrap() = Arc::downgrade(server);
    }

    fn emit(&self, event_type: &str, payload: Value) {
        self.link.emit(event_type, payload);
    }

    /// A turn is running or waiting.
    pub fn busy(&self) -> bool {
        let q = self.queue.lock().unwrap();
        self.runtime.is_busy() || q.running || !q.turns.is_empty()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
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
        let q = self.queue.lock().unwrap();
        let items: Vec<Value> = q
            .turns
            .iter()
            .map(|t| json!({"turn_id": t.id, "text": t.text, "enqueued_at": t.enqueued_at}))
            .collect();
        json!({"items": items})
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
        let removed = {
            let mut q = self.queue.lock().unwrap();
            let at = q.turns.iter().position(|t| t.id == turn_id);
            at.and_then(|i| q.turns.remove(i)).inspect(|t| {
                q.waiting.remove(&t.id);
            })
        };
        if let Some(turn) = &removed {
            self.note_queue("removed", Some(turn));
        }
        removed.is_some()
    }

    pub fn queue_clear(&self) {
        {
            let mut q = self.queue.lock().unwrap();
            q.turns.clear();
            q.waiting.clear();
        }
        self.note_queue("clear", None);
    }

    // ── turns ────────────────────────────────────────────────────────────────────────────

    /// Guide the running turn: the note reaches the model after the next tool results.
    pub fn steer(&self, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            self.runtime.agent().queue_note(&format!("{STEER_PREFIX}{text}]"));
        }
    }

    pub fn interrupt(&self) {
        self.runtime.interrupt();
    }

    /// Start, queue, steer or reject a line, by `mode` (default `display.busy_input_mode`).
    pub fn submit(
        &self,
        text: &str,
        mode: Option<BusyMode>,
        attachments: Vec<String>,
    ) -> (Submitted, String) {
        let mode = mode.unwrap_or_else(|| {
            BusyMode::parse(&self.runtime.config().get_str("display.busy_input_mode"))
                .unwrap_or(BusyMode::Queue)
        });
        let turn = Turn { id: short_id(), text: text.to_string(), attachments, enqueued_at: now() };
        let id = turn.id.clone();
        let mut start_worker = false;
        let outcome = {
            let mut q = self.queue.lock().unwrap();
            if self.runtime.is_busy() || q.running || !q.turns.is_empty() {
                match mode {
                    BusyMode::Steer => {
                        drop(q);
                        self.steer(text);
                        return (Submitted::Steered, String::new());
                    }
                    BusyMode::Reject => return (Submitted::Rejected, String::new()),
                    BusyMode::Queue | BusyMode::Interrupt => {
                        q.waiting.insert(turn.id.clone());
                        q.turns.push_back(turn.clone());
                        Submitted::Queued
                    }
                }
            } else {
                q.turns.push_back(turn.clone());
                if !q.worker {
                    q.worker = true;
                    start_worker = true;
                }
                Submitted::Started
            }
        };
        if outcome == Submitted::Queued {
            self.note_queue("enqueued", Some(&turn));
            if mode == BusyMode::Interrupt {
                self.runtime.interrupt();
            }
        }
        if start_worker && let Some(me) = self.me.upgrade() {
            tokio::spawn(me.drain());
        }
        (outcome, id)
    }

    async fn drain(self: Arc<Self>) {
        loop {
            let (turn, started) = {
                let mut q = self.queue.lock().unwrap();
                q.running = false;
                if self.is_closed() {
                    q.turns.clear();
                }
                let Some(turn) = q.turns.pop_front() else {
                    q.worker = false;
                    return;
                };
                q.running = true;
                let started = q.waiting.remove(&turn.id);
                (turn, started)
            };
            if started {
                self.note_queue("started", Some(&turn));
            }
            self.run_turn(turn).await;
        }
    }

    fn turn_finished(&self) {
        self.queue.lock().unwrap().running = false;
    }

    async fn run_turn(&self, turn: Turn) {
        self.emit("turn.start", json!({"turn_id": turn.id, "text": clip_chars(&turn.text, TURN_TEXT_CHARS)}));
        let started = Instant::now();
        for path in &turn.attachments {
            if let Err(e) = self.runtime.queue_image(path) {
                self.emit("error", json!({"message": format!("{e:#}"), "code": 0}));
            }
        }
        let (sink, mut rx) = EventSink::channel();
        let run = self.runtime.run_turn_report(turn.text.clone(), sink);
        tokio::pin!(run);
        let result = loop {
            tokio::select! {
                biased;
                Some(event) = rx.recv() => self.forward(event),
                result = &mut run => {
                    while let Ok(event) = rx.try_recv() {
                        self.forward(event);
                    }
                    break result;
                }
            }
        };
        let seconds = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        let payload = match result {
            Ok(report) => turn_complete(&turn.id, &report, seconds),
            Err(e) => {
                let message = format!("{e:#}");
                self.emit("error", json!({"message": message, "code": 0}));
                json!({
                    "turn_id": turn.id,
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
                })
            }
        };
        self.emit_info();
        // A command sent in reply to turn.complete must not find the session busy.
        self.turn_finished();
        self.emit("turn.complete", payload);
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
                let (_, turn_id) = self.submit(&prompt, Some(BusyMode::Queue), Vec::new());
                (String::new(), json!("submit"), turn_id)
            }
            Some(SlashAction::Queue(prompt)) => {
                let (_, turn_id) = self.submit(&prompt, Some(BusyMode::Queue), Vec::new());
                (result.text, json!("queue"), turn_id)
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
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut q = self.queue.lock().unwrap();
            q.turns.clear();
            q.waiting.clear();
        }
        self.runtime.interrupt();
        // Release the session's container or remote connections (docker rm, ssh -O exit).
        let session_id = self.runtime.session_id();
        std::thread::spawn(move || clite_tools::environments::cleanup_environment(&session_id));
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
