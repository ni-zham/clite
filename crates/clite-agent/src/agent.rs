//! `Agent`: one conversation and the turn loop (port of `agent/agent.py`, `loop.py`,
//! `turn/*.py` and `tool_executor.py`).
//!
//! A turn: the user's message (with recalled memory and the nudge appended) is stored, then
//! each iteration checks interrupt and budgets, compresses when the prompt is near the window,
//! calls the model with the recovery ladder around it (retry with backoff, fallback routes,
//! compress on overflow), validates the response (refusal, empty, cut off by the output
//! limit) and either runs the tool calls and loops or finishes with the text.
//!
//! Every await point races the turn's `CancellationToken`, and whatever way a turn ends,
//! every tool call in the history has a result.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use clite_core::{
    ActionReviewer, AgentEvent, Approver, ChatRequest, Config, Delegator, EventSink, FinishReason, Message,
    ModeCell, NormalizedResponse, Paths, PermissionMode, Provider, ProviderError, RequestParams, Role,
    SECRET_PLACEHOLDER, SessionState, StatusKind, StreamChunk, Tool, ToolCall, ToolContext, ToolSchema,
    Usage, mask_secret_arguments, restore_secret_arguments, tool_error,
};
use clite_providers::Route;
use futures::StreamExt;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::compress::{self, CompressSettings};
use crate::memory::MemoryManager;
use crate::messages::{self, CUT_OFF_ERROR, internal_user_message, is_internal};
use crate::prompt::{self, PromptInputs, PromptTiers};
use crate::store::Store;
use crate::title;
use crate::turn::TurnControl;

pub const MAX_EMPTY_RETRIES: u32 = 2;
pub const MAX_LENGTH_CONTINUATIONS: u32 = 3;
pub const MAX_BACKOFF_SECONDS: f64 = 30.0;
pub const EMPTY_RESPONSE_TEXT: &str =
    "(The model returned an empty response. Try rephrasing, or switch models with /model.)";
pub const REFUSAL_TEXT: &str = "(The model declined to respond to this request.)";
pub const TOOL_INTERRUPTED: &str = "interrupted: the user stopped this tool while it ran";
/// How long an interrupt waits for a tool that ends its own work (see [`Tool::winds_down`]).
const WIND_DOWN: Duration = Duration::from_secs(8);

/// Builds providers for routes, and lists fallbacks. The default goes through
/// `clite-providers`; tests script their own.
pub trait ProviderSource: Send + Sync {
    fn build(&self, route: &Route) -> anyhow::Result<Arc<dyn Provider>>;
    fn fallbacks(&self) -> Vec<Route>;
}

pub struct DefaultProviderSource {
    pub paths: Paths,
    pub config: Arc<Config>,
}

impl ProviderSource for DefaultProviderSource {
    fn build(&self, route: &Route) -> anyhow::Result<Arc<dyn Provider>> {
        clite_providers::build_provider(&self.paths, &self.config, route)
    }
    fn fallbacks(&self) -> Vec<Route> {
        crate::deps::fallback_routes(&self.paths, &self.config)
    }
}

/// What every agent of a runtime shares (a child agent inherits it).
#[derive(Clone)]
pub struct AgentSetup {
    pub paths: Paths,
    pub config: Arc<Config>,
    pub platform: String,
    pub cwd: PathBuf,
    pub approver: Arc<dyn Approver>,
    pub source: Arc<dyn ProviderSource>,
    pub store: Option<Arc<dyn Store>>,
    /// The memory files (None: memory is off).
    pub memory: Option<Arc<dyn crate::memory::MemoryApi>>,
    /// The tools this agent may use (before agent-level tools are added).
    pub tools: Vec<Arc<dyn Tool>>,
    /// Add `memory` and `session_search`.
    pub agent_tools: bool,
    pub max_turns: Option<u32>,
    pub profile_name: String,
}

/// How a turn ended, for the runtime.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnReport {
    pub final_text: String,
    pub completed: bool,
    pub interrupted: bool,
    pub error: Option<String>,
    pub exit_reason: String,
    pub usage: Usage,
    pub iterations: u32,
    pub api_calls: u32,
    /// Estimated cost of the turn's priced model calls; None when none was priced.
    pub cost_usd: Option<f64>,
    /// The tool calls the model made.
    pub calls: Vec<ToolCall>,
    /// What the user said to the turn (`Runtime::steer`) when it was already ending: whoever ran
    /// the turn sends it on as a message of its own.
    pub unread: Vec<String>,
}

impl TurnReport {
    /// A turn that was stopped before the model saw anything.
    pub fn interrupted() -> TurnReport {
        TurnReport { interrupted: true, exit_reason: "interrupted".into(), ..Default::default() }
    }
}

#[derive(Default)]
struct AgentState {
    messages: Vec<Message>,
    /// Bumped by every change that is not an append (undo, compression, reset), so a
    /// compression can tell whether the transcript it summarised is still the one in place.
    epoch: u64,
    system_prompt: Option<String>,
    title: String,
    title_requested: bool,
    session_ready: bool,
    usage: Usage,
    /// Estimated cost over the life of the session; None while nothing was priced.
    cost_usd: Option<f64>,
    /// Models this session called that have no price, so `cost_usd` is without them. After a
    /// resume: the session's own model, and what is called from then on.
    unpriced: BTreeSet<String>,
    /// Model calls over the life of the session.
    api_calls: u64,
    /// Calls counted before the session had its row (the attachments are read first), with
    /// what each cost. `ensure_session` stores them.
    unstored: Vec<(Usage, Option<f64>)>,
    last_prompt_tokens: u64,
    anchor_count: usize,
    compression_count: u32,
    /// For the next model call (reports of background subagents).
    notes: Vec<String>,
    /// The mode the model was last told about.
    told_mode: Option<PermissionMode>,
}

/// A tool call with its parsed arguments (or why they could not be parsed).
type ParsedCall = (ToolCall, Result<Map<String, Value>, String>);

pub struct Agent {
    pub session_id: String,
    pub depth: u32,
    pub parent_id: Option<String>,
    setup: AgentSetup,
    route: Mutex<Route>,
    provider: Mutex<Arc<dyn Provider>>,
    context_length: Mutex<u64>,
    tools: Vec<Arc<dyn Tool>>,
    tool_names: HashSet<String>,
    state: Mutex<AgentState>,
    /// Held while the session's row in the store, and what this agent knows of it, change
    /// together. Taken before `state`.
    row: Mutex<()>,
    events: Mutex<EventSink>,
    pub session_state: Arc<SessionState>,
    pub memory: Arc<MemoryManager>,
    mode: Mutex<Arc<ModeCell>>,
    reasoning_effort: Mutex<String>,
    max_turns: Option<u32>,
    /// Sees every tool call before and after it runs (an unattended task's effect ledger).
    tool_gate: Mutex<Option<Arc<dyn clite_core::approval::ToolGate>>>,
    iterations_used: AtomicU32,
    /// Background subagents this agent started: each one's stop token and task.
    background: Mutex<Vec<(CancellationToken, tokio::task::JoinHandle<()>)>>,
    weak_self: Weak<Agent>,
}

struct TurnState {
    started: Instant,
    iteration: u32,
    api_calls: u32,
    usage: Usage,
    cost_usd: Option<f64>,
    response: Option<NormalizedResponse>,
    final_response: Option<String>,
    partial_text: String,
    completed: bool,
    interrupted: bool,
    error: Option<String>,
    exit_reason: String,
    calls: Vec<ToolCall>,
    api_retries: u32,
    compression_attempts: u32,
    empty_retries: u32,
    length_continuations: u32,
    fallback_index: usize,
    route: Route,
    provider: Arc<dyn Provider>,
    turn: Arc<TurnControl>,
    cancel: CancellationToken,
}

impl TurnState {
    fn stopped(&mut self) -> Flow {
        self.interrupted = true;
        self.exit_reason = "interrupted".into();
        Flow::Break
    }
}

enum Flow {
    Proceed,
    Continue,
    Break,
}

enum Recovery {
    Retry,
    Restart,
    Fail,
}

/// Result of a compression attempt.
#[derive(Debug, Clone, PartialEq)]
pub enum Compression {
    Changed {
        before: usize,
        after: usize,
    },
    Nothing,
    /// The transcript changed under it (undo, another compression): nothing was rewritten.
    Conflict,
    /// A turn, or something else that changes the conversation, is running.
    Busy,
}

fn backoff(attempt: u32, retry_after: Option<f64>) -> f64 {
    if let Some(r) = retry_after {
        return r.clamp(0.0, 120.0);
    }
    let jitter = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0)
        % 500) as f64
        / 1000.0;
    2f64.powi(attempt as i32).min(MAX_BACKOFF_SECONDS) + jitter
}

/// Whether a failure that survived the retries should move to the next fallback route.
fn should_fallback(error: &ProviderError) -> bool {
    match error {
        ProviderError::Cancelled | ProviderError::ContextTooLong(_) => false,
        ProviderError::Http { status, retryable, .. } => *retryable || matches!(status, 401..=404),
        ProviderError::Connection(_) | ProviderError::BadResponse(_) | ProviderError::Config(_) => true,
    }
}

/// A model call's failure as the user (and the stored transcript) sees it: credentials, OAuth
/// tokens and bearer headers an error body may echo are masked.
fn user_message_text(error: &ProviderError) -> String {
    let text = match error {
        ProviderError::Http { status, message, .. } => {
            let m = message.trim();
            let m: String = m.chars().take(300).collect();
            format!("HTTP {status}: {m}")
        }
        other => other.to_string(),
    };
    clite_tools::gate::redact(&text)
}

impl Agent {
    /// A top-level agent. Loads the session's history when it exists in the store.
    pub fn new(
        setup: AgentSetup,
        session_id: Option<String>,
        route: Route,
        provider: Arc<dyn Provider>,
    ) -> Arc<Agent> {
        Self::build(setup, session_id, route, provider, 0, None)
    }

    fn build(
        setup: AgentSetup,
        session_id: Option<String>,
        route: Route,
        provider: Arc<dyn Provider>,
        depth: u32,
        parent_id: Option<String>,
    ) -> Arc<Agent> {
        let session_id = session_id.unwrap_or_else(new_session_id);
        let memory = Arc::new(if depth == 0 && setup.memory.is_some() {
            MemoryManager::new(&setup.config, setup.memory.clone(), Some(setup.paths.memories_dir()))
        } else {
            MemoryManager::disabled()
        });
        let context_length = crate::deps::context_length(&setup.config, &route, Some(&provider));
        let max_turns = setup.max_turns.or_else(|| setup.config.get_u64("agent.max_turns").map(|v| v as u32));
        let reasoning = setup.config.get_str("agent.reasoning_effort");
        Arc::new_cyclic(|weak: &Weak<Agent>| {
            let mut tools = setup.tools.clone();
            // `vision_analyze` needs this agent's model routes: the enabled stand-in is swapped
            // for the working tool.
            for tool in tools.iter_mut() {
                if tool.name() == clite_tools::media::vision::NAME {
                    *tool = Arc::new(crate::vision::AgentVisionTool { agent: weak.clone() });
                }
            }
            if setup.agent_tools {
                let existing: HashSet<String> = tools.iter().map(|t| t.name().to_string()).collect();
                if memory.active() && !existing.contains("memory") {
                    tools.push(Arc::new(crate::tools::MemoryTool { manager: memory.clone() }));
                }
                if memory.vault_enabled() && !existing.contains("recall") {
                    tools.push(Arc::new(crate::tools::RecallTool::new(
                        memory.clone(),
                        &setup.paths,
                        &setup.config,
                    )));
                }
                if memory.vault_enabled() && !existing.contains(crate::graph_tool::NAME) {
                    tools.push(Arc::new(crate::graph_tool::MemoryGraphTool { manager: memory.clone() }));
                }
                if let Some(store) = &setup.store
                    && !existing.contains("session_search")
                {
                    tools.push(Arc::new(crate::tools::SessionSearchTool { store: store.clone() }));
                }
            }
            let tool_names = tools.iter().map(|t| t.name().to_string()).collect();
            let agent = Agent {
                session_id: session_id.clone(),
                depth,
                parent_id,
                route: Mutex::new(route),
                provider: Mutex::new(provider),
                context_length: Mutex::new(context_length),
                tools,
                tool_names,
                state: Mutex::new(AgentState::default()),
                row: Mutex::new(()),
                events: Mutex::new(EventSink::none()),
                session_state: Arc::new(SessionState::default()),
                memory,
                mode: Mutex::new(Arc::new(ModeCell::default())),
                reasoning_effort: Mutex::new(reasoning),
                max_turns,
                tool_gate: Mutex::new(None),
                iterations_used: AtomicU32::new(0),
                background: Mutex::new(Vec::new()),
                weak_self: weak.clone(),
                setup,
            };
            agent.load_existing();
            agent
        })
    }

    fn load_existing(&self) {
        let Some(store) = &self.setup.store else { return };
        let Ok(Some(info)) = store.get_session(&self.session_id) else { return };
        let messages = store.load_messages(&self.session_id).unwrap_or_default();
        // The row keeps one sum, not which calls are in it: whether the session's own model has
        // a price is looked up again.
        let route = self.route();
        let (paths, config) = (&self.setup.paths, &self.setup.config);
        let unpriced = info.model == route.model
            && clite_providers::resolve_model_pricing(paths, config, &route.provider, &route.model).is_none();
        let mut s = self.state.lock().unwrap();
        s.messages = messages;
        s.title = info.title.clone();
        s.title_requested = !info.title.is_empty();
        s.session_ready = true;
        s.usage = info.usage;
        if let Ok((calls, cost)) = store.session_cost(&self.session_id) {
            s.api_calls = calls;
            s.cost_usd = cost;
            if calls > 0 && unpriced {
                s.unpriced.insert(route.model);
            }
        }
        drop(s);
        self.memory.initialize(&self.session_id);
    }

    // ── accessors ────────────────────────────────────────────────────────────────────────

    pub fn setup(&self) -> &AgentSetup {
        &self.setup
    }
    pub fn config(&self) -> &Config {
        &self.setup.config
    }
    pub fn route(&self) -> Route {
        self.route.lock().unwrap().clone()
    }
    pub fn provider(&self) -> Arc<dyn Provider> {
        self.provider.lock().unwrap().clone()
    }
    pub fn context_length(&self) -> u64 {
        *self.context_length.lock().unwrap()
    }
    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }
    pub fn tool_names(&self) -> &HashSet<String> {
        &self.tool_names
    }
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.tools
            .iter()
            .map(|t| ToolSchema {
                name: t.name().into(),
                description: t.description().into(),
                parameters: t.parameters_for(&self.setup.config),
            })
            .collect()
    }
    pub fn messages(&self) -> Vec<Message> {
        self.state.lock().unwrap().messages.clone()
    }
    pub fn message_count(&self) -> usize {
        self.state.lock().unwrap().messages.len()
    }
    pub fn title(&self) -> String {
        self.state.lock().unwrap().title.clone()
    }
    pub fn usage(&self) -> Usage {
        self.state.lock().unwrap().usage
    }
    /// Estimated cost of the session so far (None: nothing could be priced).
    pub fn cost_usd(&self) -> Option<f64> {
        self.state.lock().unwrap().cost_usd
    }
    /// Models this session called that have no price, so `cost_usd` is without them.
    pub fn unpriced_models(&self) -> Vec<String> {
        self.state.lock().unwrap().unpriced.iter().cloned().collect()
    }
    /// Model calls over the life of the session.
    pub fn api_call_total(&self) -> u64 {
        self.state.lock().unwrap().api_calls
    }
    pub fn compression_count(&self) -> u32 {
        self.state.lock().unwrap().compression_count
    }
    pub fn last_prompt_tokens(&self) -> u64 {
        self.state.lock().unwrap().last_prompt_tokens
    }
    /// The permission mode in force (shared with subagents and the UI).
    pub fn mode(&self) -> PermissionMode {
        self.mode.lock().unwrap().get()
    }
    pub fn mode_cell(&self) -> Arc<ModeCell> {
        self.mode.lock().unwrap().clone()
    }
    /// Share `cell` as this agent's mode (the runtime's, or a parent's).
    pub fn set_mode_cell(&self, cell: Arc<ModeCell>) {
        *self.mode.lock().unwrap() = cell;
    }
    pub fn reasoning_effort(&self) -> String {
        self.reasoning_effort.lock().unwrap().clone()
    }
    pub fn set_reasoning_effort(&self, level: &str) {
        *self.reasoning_effort.lock().unwrap() = level.to_string();
    }
    pub fn session_ready(&self) -> bool {
        self.state.lock().unwrap().session_ready
    }
    pub fn system_prompt(&self) -> Option<String> {
        self.state.lock().unwrap().system_prompt.clone()
    }
    fn events(&self) -> EventSink {
        self.events.lock().unwrap().clone()
    }
    pub fn set_events(&self, sink: EventSink) {
        *self.events.lock().unwrap() = sink;
    }

    /// The prompt used for tokens estimates and requests; built on first use.
    pub fn ensure_prompt(&self) -> String {
        if let Some(p) = self.state.lock().unwrap().system_prompt.clone() {
            return p;
        }
        let built = self.build_prompt();
        let mut s = self.state.lock().unwrap();
        s.system_prompt.get_or_insert(built).clone()
    }

    pub fn prompt_tiers(&self) -> PromptTiers {
        let route = self.route();
        let inputs = self.prompt_inputs(&route);
        prompt::build_tiers(&inputs)
    }

    fn prompt_inputs<'a>(&'a self, route: &'a Route) -> PromptInputs<'a> {
        PromptInputs {
            paths: &self.setup.paths,
            config: &self.setup.config,
            platform: &self.setup.platform,
            tool_names: &self.tool_names,
            cwd: &self.setup.cwd,
            model: &route.model,
            provider: &route.provider,
            context_length: self.context_length(),
            memory_block: self.memory.system_prompt_block(),
            depth: self.depth,
            profile_name: self.setup.profile_name.clone(),
            skip_context_files: false,
            now: None,
        }
    }

    fn build_prompt(&self) -> String {
        let route = self.route();
        prompt::build_system_prompt(&self.prompt_inputs(&route))
    }

    pub fn rebuild_system_prompt(&self) {
        let built = self.build_prompt();
        self.state.lock().unwrap().system_prompt = Some(built);
    }

    fn row(&self) -> MutexGuard<'_, ()> {
        self.row.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Create the session row and build the system prompt, once. The row exists when this
    /// returns, whoever made it.
    pub fn ensure_session(&self) {
        self.ensure_prompt();
        {
            let _row = self.row();
            if self.session_ready() {
                return;
            }
            self.create_row();
            let unstored = {
                let mut s = self.state.lock().unwrap();
                s.session_ready = true;
                std::mem::take(&mut s.unstored)
            };
            for (usage, cost) in &unstored {
                self.store_usage(usage, *cost);
            }
        }
        self.memory.initialize(&self.session_id);
        crate::ext::fire_detached(
            &self.setup.paths.home,
            "on_session_start",
            vec![
                ("session_id", json!(self.session_id)),
                ("platform", json!(self.setup.platform)),
                ("model", json!(self.route().model)),
            ],
        );
        self.consolidate_memory(crate::consolidation::Trigger::SessionStart);
    }

    fn create_row(&self) {
        let Some(store) = &self.setup.store else { return };
        let model = self.route().model;
        let parent = self.parent_id.as_deref();
        if let Err(e) = store.create_session(&self.session_id, &self.setup.platform, &model, parent) {
            tracing::warn!("could not create session {}: {e}", self.session_id);
        } else if self.depth > 0 {
            // A subagent's transcript stays searchable but out of the session list.
            if let Err(e) = store.set_hidden(&self.session_id, true) {
                tracing::warn!("could not hide subagent session {}: {e}", self.session_id);
            }
        }
    }

    /// Turn finished sessions into vault memory in the background, when this is the
    /// top-level conversation of a home with stored sessions and a vault.
    fn consolidate_memory(&self, why: crate::consolidation::Trigger) {
        if self.depth == 0 && self.setup.store.is_some() && self.memory.vault_enabled() {
            crate::consolidation::trigger(&self.setup.paths, &self.setup.config, why);
        }
    }

    // ── transcript ───────────────────────────────────────────────────────────────────────

    /// Add a message; durable when this returns.
    pub fn append_message(&self, message: Message) {
        let mut s = self.state.lock().unwrap();
        s.messages.push(message.clone());
        drop(s);
        if let Some(store) = &self.setup.store
            && let Err(e) = store.append_messages(&self.session_id, std::slice::from_ref(&message))
        {
            tracing::warn!("could not store a message of {}: {e}", self.session_id);
        }
    }

    /// Add a message of the agent's own between turns. The caller holds the conversation
    /// (`Runtime::append_between_turns`): during a turn it would land in the middle of it.
    pub(crate) fn append_closed(&self, message: Message) {
        self.ensure_session(); // a session that never had a turn is not stored yet
        self.close_open_tool_calls(messages::lost_result());
        self.append_message(message);
    }

    /// Take back an assistant message added between turns that could not be delivered, when it
    /// is still the last one. The caller holds the conversation.
    pub(crate) fn retract_last_assistant(&self, content: &str) -> bool {
        let mut messages = self.messages();
        let last = messages.last().is_some_and(|m| m.role == Role::Assistant && m.text() == content);
        if last {
            messages.pop();
            self.replace_messages(messages);
        }
        last
    }

    fn append_and_emit(&self, message: Message) {
        self.append_message(message.clone());
        self.events().emit(AgentEvent::Message { message });
    }

    /// Replace the whole transcript (undo, retry); persisted at once.
    pub fn replace_messages(&self, messages: Vec<Message>) {
        let mut s = self.state.lock().unwrap();
        s.messages = messages.clone();
        s.epoch += 1;
        s.last_prompt_tokens = 0;
        s.anchor_count = 0;
        let ready = s.session_ready;
        drop(s);
        if ready
            && let Some(store) = &self.setup.store
            && let Err(e) = store.replace_messages(&self.session_id, &messages)
        {
            tracing::warn!("could not rewrite the transcript of {}: {e}", self.session_id);
        }
    }

    /// Remove the last user turn and everything after it. Returns the removed user text.
    pub fn undo(&self) -> Option<String> {
        let messages = self.messages();
        let index = messages
            .iter()
            .rposition(|m| m.role == Role::User && !is_internal(m) && !messages::is_summary(m))?;
        let text = messages::user_visible_text(&messages[index]);
        self.replace_messages(messages[..index].to_vec());
        Some(text)
    }

    /// Let `gate` see (and maybe skip) every tool call this agent makes from now on.
    pub fn set_tool_gate(&self, gate: Option<Arc<dyn clite_core::approval::ToolGate>>) {
        *self.tool_gate.lock().unwrap() = gate;
    }

    pub fn set_title(&self, title: &str) -> String {
        let title: String = title.trim().chars().take(title::MAX_TITLE_CHARS.max(100)).collect();
        self.ensure_session();
        let _row = self.row();
        {
            let mut s = self.state.lock().unwrap();
            s.title = title.clone();
            s.title_requested = true;
        }
        self.write_title(&title);
        title
    }

    fn write_title(&self, title: &str) {
        if let Some(store) = &self.setup.store
            && let Err(e) = store.set_title(&self.session_id, title)
        {
            tracing::warn!("could not store the title of {}: {e}", self.session_id);
        }
    }

    /// Queue a note for the next model call, of this turn or the next one.
    pub fn queue_note(&self, text: &str) {
        if !text.trim().is_empty() {
            self.state.lock().unwrap().notes.push(text.trim().to_string());
        }
    }

    /// What the model has not read yet: finished background work, a switched mode, and what the
    /// user added.
    fn take_notes(&self, turn: &TurnControl) -> Vec<String> {
        let mode = self.mode();
        let mut s = self.state.lock().unwrap();
        let mut notes = std::mem::take(&mut s.notes);
        if self.depth == 0 && s.told_mode.replace(mode).is_some_and(|told| told != mode) {
            notes.push(format!("[{}]", mode_note(mode)));
        }
        drop(s);
        notes.extend(turn.take_steers().iter().map(|text| messages::steer_note(text)));
        notes
    }

    // ── model ────────────────────────────────────────────────────────────────────────────

    /// Use another route from the next turn on; the prompt is rebuilt to name the model.
    pub fn switch_model(&self, route: Route, provider: Arc<dyn Provider>) {
        let length = crate::deps::context_length(&self.setup.config, &route, Some(&provider));
        *self.context_length.lock().unwrap() = length;
        *self.route.lock().unwrap() = route.clone();
        *self.provider.lock().unwrap() = provider;
        {
            let mut s = self.state.lock().unwrap();
            for m in s.messages.iter_mut() {
                m.provider_data = None; // signed by the old model; void for the new one
            }
            s.last_prompt_tokens = 0;
            s.anchor_count = 0;
        }
        if self.session_ready() {
            self.rebuild_system_prompt();
            if let Some(store) = &self.setup.store {
                let _ = store.set_model(&self.session_id, &route.model);
            }
        }
    }

    pub fn compress_settings(&self) -> CompressSettings {
        CompressSettings::from_config(&self.setup.config, self.context_length())
    }

    /// The prompt size now: anchored to the provider's last number.
    pub fn estimated_prompt_tokens(&self) -> u64 {
        let prompt = self.ensure_prompt();
        let tools = self.tool_schemas();
        let s = self.state.lock().unwrap();
        compress::estimate_prompt_tokens(&s.messages, &prompt, &tools, s.last_prompt_tokens, s.anchor_count)
    }

    // ── background subagents ─────────────────────────────────────────────────────────────

    /// Stop the background subagents this agent started (their reports still come back,
    /// marked interrupted).
    pub fn stop_background(&self) {
        for (token, _) in self.background.lock().unwrap().iter() {
            token.cancel();
        }
    }

    /// Run `work` (a background subagent) on a task that `stop_background` stops and
    /// `wait_for_background` waits for. `asked_by` is the turn that wants it: one that is being
    /// stopped starts nothing any more.
    pub(crate) fn spawn_background(
        &self,
        token: CancellationToken,
        asked_by: &CancellationToken,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        let mut background = self.background.lock().unwrap();
        background.retain(|(_, task)| !task.is_finished());
        background.push((token.clone(), tokio::spawn(work)));
        if asked_by.is_cancelled() {
            token.cancel();
        }
    }

    /// How many background subagents are still running.
    pub fn background_running(&self) -> usize {
        self.background.lock().unwrap().iter().filter(|(_, task)| !task.is_finished()).count()
    }

    /// Wait (up to `timeout`) for the background subagents this agent started to finish. They
    /// can still be stopped meanwhile.
    pub async fn wait_for_background(&self, timeout: Duration) {
        let done = async {
            while self.background_running() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let _ = tokio::time::timeout(timeout, done).await;
    }

    /// Notes queued for the next model call that it has not read yet.
    pub fn pending_notes(&self) -> Vec<String> {
        self.state.lock().unwrap().notes.clone()
    }

    // ── a turn ───────────────────────────────────────────────────────────────────────────

    /// Run one full turn for `user` (whose text/parts the caller built). Returns how it ended.
    /// The caller sees to it that nothing else changes the conversation meanwhile
    /// (`Runtime::run_turn_report`); `turn` is how it is stopped and talked to.
    pub async fn run_turn(&self, user: Message, events: EventSink, turn: Arc<TurnControl>) -> TurnReport {
        let report = self.run_turn_inner(user, events, turn).await;
        // Release the caller's sink so its receiver ends with the turn.
        self.set_events(EventSink::none());
        report
    }

    async fn run_turn_inner(&self, user: Message, events: EventSink, turn: Arc<TurnControl>) -> TurnReport {
        self.set_events(events);
        self.iterations_used.store(0, Ordering::SeqCst);
        self.ensure_session();

        let user_text = user.text().to_string();
        let mut user = user;
        let mut extra = Vec::new();
        if self.memory.active() || self.setup.store.is_some() {
            let recalled = self.memory.prefetch(&user_text, &self.session_id, self.setup.store.as_deref());
            if !recalled.is_empty() {
                extra.push(recalled);
            }
            if self.tool_names.contains("memory") {
                let nudge = self.memory.turn_nudge();
                if !nudge.is_empty() {
                    extra.push(nudge);
                }
            }
        }
        if self.depth == 0 {
            let mode = self.mode();
            let told = self.state.lock().unwrap().told_mode.replace(mode);
            if mode == PermissionMode::Plan {
                extra.push(crate::memory::wrap_mode_context(PLAN_MODE_NOTE));
            } else if told == Some(PermissionMode::Plan) {
                // The plan note of an earlier turn is still in the conversation.
                extra.push(crate::memory::wrap_mode_context(mode_note(mode)));
            }
        }
        let first_turn = !self.state.lock().unwrap().messages.iter().any(|m| m.role == Role::User);
        extra.extend(
            crate::ext::pre_llm_call(
                &self.setup.paths.home,
                &self.session_id,
                &user_text,
                &self.setup.platform,
                &self.route().model,
                first_turn,
            )
            .await,
        );
        if !extra.is_empty() {
            let addition = extra.join("\n\n");
            user.content = Some(messages::append_text(user.text(), &addition));
            if let Some(parts) = user.parts.as_mut() {
                parts.push(json!({"type": "text", "text": addition}));
            }
        }
        if self.depth == 0 && !messages::is_internal(&user) {
            // Edits from here on are one checkpoint turn for /rollback (goal follow-ups and
            // subagents included).
            clite_tools::checkpoints::begin_turn(&self.session_state, &self.setup.paths, &self.session_id);
        }
        // Open only when an earlier process died in the middle of its turn.
        self.close_open_tool_calls(messages::lost_result());
        self.append_message(user);

        let route = self.route();
        let provider = self.provider();
        let mut st = TurnState {
            started: Instant::now(),
            iteration: 0,
            api_calls: 0,
            usage: Usage::default(),
            cost_usd: None,
            response: None,
            final_response: None,
            partial_text: String::new(),
            completed: false,
            interrupted: false,
            error: None,
            exit_reason: String::new(),
            calls: Vec::new(),
            api_retries: 0,
            compression_attempts: 0,
            empty_retries: 0,
            length_continuations: 0,
            fallback_index: 0,
            route,
            provider,
            cancel: turn.cancel().clone(),
            turn,
        };

        loop {
            match self.begin_iteration(&mut st).await {
                Flow::Break => break,
                Flow::Continue => continue,
                Flow::Proceed => {}
            }
            self.prepare_iteration(&mut st).await;
            match self.call_model(&mut st).await {
                Flow::Break => break,
                Flow::Continue => {
                    self.refund_iteration();
                    continue;
                }
                Flow::Proceed => {}
            }
            match self.normalize_response(&mut st) {
                Flow::Break => break,
                Flow::Continue => continue,
                Flow::Proceed => {}
            }
            match self.dispatch_response(&mut st).await {
                Flow::Break => break,
                _ => continue,
            }
        }
        self.finalize_turn(st, &user_text).await
    }

    fn refund_iteration(&self) {
        // A compare-and-swap loop: works on the minimum Rust (1.88) and on newer releases, where
        // fetch_update is deprecated in favour of try_update.
        let mut current = self.iterations_used.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(1);
            match self.iterations_used.compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(seen) => current = seen,
            }
        }
    }

    async fn begin_iteration(&self, st: &mut TurnState) -> Flow {
        if st.cancel.is_cancelled() {
            return st.stopped();
        }
        if let Some(budget) = self.spent_budget(st) {
            return self.wrap_up(st, budget).await;
        }
        self.iterations_used.fetch_add(1, Ordering::SeqCst);
        st.iteration += 1;
        for note in self.take_notes(&st.turn) {
            self.append_message(internal_user_message(note));
        }
        self.events().emit(AgentEvent::Step { iteration: st.iteration });
        Flow::Proceed
    }

    /// The budget of the turn that is used up, if one is.
    fn spent_budget(&self, st: &TurnState) -> Option<&'static str> {
        let seconds = self.setup.config.get_f64("agent.run_budget_seconds").filter(|v| *v > 0.0);
        if seconds.is_some_and(|limit| st.started.elapsed().as_secs_f64() > limit) {
            return Some("time budget");
        }
        let iterations = self.max_turns.filter(|v| *v > 0);
        let used = self.iterations_used.load(Ordering::SeqCst);
        iterations.is_some_and(|limit| used >= limit).then_some("iteration budget")
    }

    /// The budget is spent: one last call without tools, so the user gets a real status.
    async fn wrap_up(&self, st: &mut TurnState, reason: &str) -> Flow {
        st.exit_reason = "budget_exhausted".into();
        self.append_message(internal_user_message(messages::WRAP_UP_REQUEST.replace("{reason}", reason)));
        let request = self.build_request(st, false);
        let sink = self.events();
        let on_chunk = move |chunk: StreamChunk| {
            if let StreamChunk::Text(t) = chunk {
                sink.emit(AgentEvent::Delta { text: t });
            }
        };
        let fallback = messages::WRAP_UP_FALLBACK.replace("{reason}", reason);
        let provider = st.provider.clone();
        let text = tokio::select! {
            r = provider.complete(&request, &on_chunk, &st.cancel) => match r {
                Ok(resp) => {
                    self.record_usage(st, resp.usage.as_ref(), &resp.model);
                    let t = resp.content.unwrap_or_default();
                    if t.trim().is_empty() { fallback } else { t.trim().to_string() }
                }
                Err(e) => {
                    tracing::warn!("wrap-up call failed: {e}");
                    fallback
                }
            },
            _ = st.cancel.cancelled() => fallback,
        };
        let mut message = Message::assistant(text.clone());
        message.finish_reason = Some(FinishReason::Stop);
        self.append_and_emit(message);
        st.final_response = Some(format!("{}{}", st.partial_text, text));
        Flow::Break
    }

    /// Compress before calling the model when the conversation is already near the window.
    async fn prepare_iteration(&self, st: &mut TurnState) {
        let settings = self.compress_settings();
        if !settings.enabled || st.compression_attempts >= settings.max_attempts {
            return;
        }
        if settings.should_compress(self.estimated_prompt_tokens()) {
            st.compression_attempts += 1;
            self.compress_now(None, "threshold", &st.cancel).await;
        }
    }

    fn build_request(&self, st: &TurnState, with_tools: bool) -> ChatRequest {
        let prompt = self.ensure_prompt();
        let history = self.messages();
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(Message::system(prompt));
        for mut m in messages::sanitize_for_api(&history) {
            if m.role == Role::Tool
                && let Some(c) = &m.content
            {
                let compact = messages::compact_tool_result(c);
                messages::set_tool_text(&mut m, compact);
            }
            messages.push(m);
        }
        let config = &self.setup.config;
        let params = RequestParams {
            max_tokens: config.get_u64("model.max_tokens").filter(|v| *v > 0),
            temperature: None,
            reasoning_effort: self.reasoning_effort(),
            show_reasoning: config.get_bool("display.show_reasoning", false),
            session_id: self.session_id.clone(),
            timeout_secs: config.get_f64("agent.api_timeout").filter(|v| *v > 0.0).unwrap_or(600.0),
            extra_body: Default::default(),
        };
        ChatRequest {
            model: st.route.model.clone(),
            messages,
            tools: if with_tools { self.tool_schemas() } else { Vec::new() },
            params,
        }
    }

    /// Count one of the turn's own calls, which also says how full the context window is.
    fn record_usage(&self, st: &mut TurnState, usage: Option<&Usage>, model: &str) {
        let Some(usage) = usage else { return };
        st.usage.add(usage);
        if usage.prompt_tokens() > 0 {
            let mut s = self.state.lock().unwrap();
            s.last_prompt_tokens = usage.prompt_tokens();
            s.anchor_count = s.messages.len();
        }
        if let Some(c) = self.count_call(&st.route, usage, model, &self.events()) {
            st.cost_usd = Some(st.cost_usd.unwrap_or(0.0) + c);
        }
    }

    /// Count one model call in the session (its totals and its row) and tell `events`. Returns
    /// what the call cost, when `route` has a price; `model` is the one that answered.
    pub(crate) fn count_call(
        &self,
        route: &Route,
        usage: &Usage,
        model: &str,
        events: &EventSink,
    ) -> Option<f64> {
        // Priced at the route's model: a response may name a dated variant of it.
        let cost = clite_providers::estimate_cost(
            &self.setup.paths,
            &self.setup.config,
            &route.provider,
            &route.model,
            usage,
        );
        {
            let mut s = self.state.lock().unwrap();
            s.usage.add(usage);
            s.api_calls += 1;
            match cost {
                Some(c) => s.cost_usd = Some(s.cost_usd.unwrap_or(0.0) + c),
                None => {
                    s.unpriced.insert(route.model.clone());
                }
            }
        }
        self.store_usage(usage, cost);
        let model = if model.is_empty() { route.model.clone() } else { model.to_string() };
        events.emit(AgentEvent::Usage { usage: *usage, model });
        cost
    }

    /// Add one call to the session's row. A session nothing was said in has none yet: the call
    /// waits for `ensure_session`, so reading that was interrupted leaves no empty session.
    fn store_usage(&self, usage: &Usage, cost: Option<f64>) {
        let Some(store) = &self.setup.store else { return };
        {
            let mut s = self.state.lock().unwrap();
            if !s.session_ready {
                s.unstored.push((*usage, cost));
                return;
            }
        }
        if let Err(e) = store.add_usage_cost(&self.session_id, usage, cost) {
            tracing::warn!("could not store usage: {e}");
        }
    }

    async fn call_model(&self, st: &mut TurnState) -> Flow {
        loop {
            let request = self.build_request(st, true);
            let sink = self.events();
            let on_chunk = move |chunk: StreamChunk| match chunk {
                StreamChunk::Text(t) => sink.emit(AgentEvent::Delta { text: t }),
                StreamChunk::Reasoning(t) => sink.emit(AgentEvent::Reasoning { text: t }),
                StreamChunk::ResponseStart => sink.emit(AgentEvent::ResponseStart),
                StreamChunk::ToolCallStart { .. } => {}
            };
            let home = self.setup.paths.home.clone();
            let (model, provider_name) = (st.route.model.clone(), st.route.provider.clone());
            let call = |pairs: Vec<(&'static str, Value)>| {
                let mut all = vec![
                    ("session_id", json!(self.session_id)),
                    ("model", json!(model)),
                    ("provider", json!(provider_name)),
                ];
                all.extend(pairs);
                all
            };
            let pre = call(vec![
                ("message_count", json!(request.messages.len())),
                ("api_call", json!(st.api_calls + 1)),
            ]);
            crate::ext::fire(&home, "pre_api_request", pre).await;
            let provider = st.provider.clone();
            let result = tokio::select! {
                r = provider.complete(&request, &on_chunk, &st.cancel) => r,
                _ = st.cancel.cancelled() => Err(ProviderError::Cancelled),
            };
            match result {
                Ok(response) => {
                    st.api_calls += 1;
                    st.api_retries = 0;
                    self.record_usage(st, response.usage.as_ref(), &response.model.clone());
                    let post = call(vec![
                        ("usage", json!(response.usage)),
                        ("finish_reason", json!(response.finish_reason)),
                        ("api_call", json!(st.api_calls)),
                    ]);
                    crate::ext::fire(&home, "post_api_request", post).await;
                    st.response = Some(response);
                    return Flow::Proceed;
                }
                Err(error) => {
                    if matches!(error, ProviderError::Cancelled) || st.cancel.is_cancelled() {
                        return st.stopped();
                    }
                    tracing::warn!("model call failed: {}", clite_tools::gate::redact(&error.to_string()));
                    let failed = call(vec![
                        ("reason", json!(crate::ext::error_reason(&error))),
                        (
                            "status_code",
                            json!(match &error {
                                ProviderError::Http { status, .. } => Some(*status),
                                _ => None,
                            }),
                        ),
                        ("message", json!(clite_tools::gate::redact(&error.to_string()))),
                    ]);
                    crate::ext::fire(&home, "api_request_error", failed).await;
                    match self.recover(st, &error).await {
                        Recovery::Retry => continue,
                        Recovery::Restart => return Flow::Continue,
                        Recovery::Fail if st.cancel.is_cancelled() => return st.stopped(),
                        Recovery::Fail => {
                            st.error = Some(user_message_text(&error));
                            st.exit_reason = "api_error".into();
                            return Flow::Break;
                        }
                    }
                }
            }
        }
    }

    async fn recover(&self, st: &mut TurnState, error: &ProviderError) -> Recovery {
        let settings = self.compress_settings();
        if matches!(error, ProviderError::ContextTooLong(_)) {
            if settings.enabled && st.compression_attempts < settings.max_attempts {
                st.compression_attempts += 1;
                if let Compression::Changed { .. } =
                    self.compress_now(None, "context_too_long", &st.cancel).await
                {
                    return Recovery::Restart;
                }
            }
            return Recovery::Fail;
        }
        let max_retries = self.setup.config.get_u64("agent.api_max_retries").unwrap_or(3) as u32;
        if error.is_retryable() && st.api_retries < max_retries {
            st.api_retries += 1;
            let retry_after = match error {
                ProviderError::Http { retry_after, .. } => *retry_after,
                _ => None,
            };
            let delay = backoff(st.api_retries, retry_after);
            self.events().status(
                StatusKind::Retry,
                format!(
                    "{} - retrying in {:.0}s ({}/{})",
                    user_message_text(error),
                    delay,
                    st.api_retries,
                    max_retries
                ),
            );
            tokio::select! {
                _ = tokio::time::sleep(clite_core::seconds(delay)) => return Recovery::Retry,
                _ = st.cancel.cancelled() => return Recovery::Fail,
            }
        }
        if should_fallback(error) {
            let fallbacks = self.setup.source.fallbacks();
            while st.fallback_index < fallbacks.len() {
                let candidate = fallbacks[st.fallback_index].clone();
                st.fallback_index += 1;
                if candidate.provider == st.route.provider && candidate.model == st.route.model {
                    continue;
                }
                match self.setup.source.build(&candidate) {
                    Ok(provider) => {
                        self.events().status(
                            StatusKind::Fallback,
                            format!(
                                "{} - falling back to {} via {}",
                                user_message_text(error),
                                candidate.model,
                                candidate.provider
                            ),
                        );
                        st.route = candidate;
                        st.provider = provider;
                        st.api_retries = 0;
                        return Recovery::Retry;
                    }
                    Err(e) => tracing::warn!("fallback {} unusable: {e}", candidate.provider),
                }
            }
        }
        Recovery::Fail
    }

    fn normalize_response(&self, st: &mut TurnState) -> Flow {
        let response = st.response.clone().expect("a response");
        let text = response.content.clone().unwrap_or_default();
        let text = text.trim();
        if response.tool_calls.is_empty()
            && text.is_empty()
            && response.finish_reason == FinishReason::ContentFilter
        {
            let notice = if response.refusal.trim().is_empty() {
                REFUSAL_TEXT.to_string()
            } else {
                format!("(The model declined to respond to this request. {})", response.refusal.trim())
            };
            let mut m = Message::assistant(notice.clone());
            m.finish_reason = Some(FinishReason::ContentFilter);
            self.append_and_emit(m);
            st.final_response = Some(format!("{}{}", st.partial_text, notice));
            st.error = Some("refusal".into());
            st.exit_reason = "refusal".into();
            return Flow::Break;
        }
        if response.tool_calls.is_empty() && text.is_empty() {
            if st.empty_retries < MAX_EMPTY_RETRIES {
                st.empty_retries += 1;
                self.refund_iteration();
                self.events().status(
                    StatusKind::Retry,
                    format!(
                        "empty response from the model, retrying ({}/{})",
                        st.empty_retries, MAX_EMPTY_RETRIES
                    ),
                );
                return Flow::Continue;
            }
            let mut m = Message::assistant(EMPTY_RESPONSE_TEXT);
            m.finish_reason = Some(FinishReason::Stop);
            self.append_and_emit(m);
            st.final_response = Some(format!("{}{}", st.partial_text, EMPTY_RESPONSE_TEXT));
            st.error = Some("empty_response".into());
            st.exit_reason = "empty_response".into();
            return Flow::Break;
        }
        if response.finish_reason == FinishReason::Length
            && response.tool_calls.is_empty()
            && st.length_continuations < MAX_LENGTH_CONTINUATIONS
        {
            st.length_continuations += 1;
            st.partial_text.push_str(response.content.as_deref().unwrap_or(""));
            self.append_and_emit(response.to_assistant_message());
            self.append_message(internal_user_message(messages::CONTINUE_REQUEST));
            self.events().status(StatusKind::Warning, "response hit the output limit, continuing");
            return Flow::Continue;
        }
        Flow::Proceed
    }

    async fn dispatch_response(&self, st: &mut TurnState) -> Flow {
        let response = st.response.take().expect("a response");
        if !response.tool_calls.is_empty() {
            if response.finish_reason == FinishReason::Length {
                self.events().status(
                    StatusKind::Warning,
                    "the response hit the output limit while writing a tool call",
                );
            }
            // A secret argument (an API key for provider_add) reaches the tool and nothing else.
            let mut stored = response.to_assistant_message();
            self.mask_secret_calls(&mut stored);
            st.calls.extend(stored.tool_calls.iter().cloned());
            self.append_and_emit(stored);
            let results = self.run_tool_round(st, &response.tool_calls).await;
            for r in results {
                self.append_and_emit(r);
            }
            if st.cancel.is_cancelled() {
                return st.stopped(); // what was said meanwhile is kept for the next turn
            }
            for notice in self.round_notices(&st.turn) {
                self.append_message(internal_user_message(notice));
            }
            return Flow::Continue;
        }
        let mut text = response.content.clone().unwrap_or_default();
        let mut message = response.to_assistant_message();
        if let Some(replacement) = crate::ext::transform_llm_output(
            &self.setup.paths.home,
            &self.session_id,
            &text,
            &self.setup.platform,
            &st.route.model,
        )
        .await
        {
            text = replacement;
            message.content = Some(text.clone());
        }
        self.append_and_emit(message);
        if st.turn.steered() && !st.cancel.is_cancelled() && self.spent_budget(st).is_none() {
            // The user added something while this was being written: that is answered too.
            st.partial_text.push_str(&text);
            st.partial_text.push_str("\n\n");
            return Flow::Continue;
        }
        st.final_response = Some(format!("{}{}", st.partial_text, text));
        st.completed = true;
        st.exit_reason = "completed".into();
        Flow::Break
    }

    /// Notes that arrived meanwhile and a warning that the budget is nearly spent follow
    /// the tool results, each as a message of its own.
    fn round_notices(&self, turn: &TurnControl) -> Vec<String> {
        let mut notices = self.take_notes(turn);
        if let Some(limit) = self.max_turns.filter(|v| *v > 0) {
            let remaining = limit.saturating_sub(self.iterations_used.load(Ordering::SeqCst));
            if remaining <= (limit / 10).max(1) {
                notices.push(format!(
                    "[BUDGET: {remaining} tool-calling iteration(s) left in this turn. Wrap up and give the user your answer.]"
                ));
            }
        }
        notices
    }

    // ── tools ────────────────────────────────────────────────────────────────────────────

    fn find_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name).cloned()
    }

    /// The secret arguments of `name`'s tool (see [`Tool::secret_arguments`]).
    fn secret_arguments(&self, name: &str) -> &'static [&'static str] {
        self.find_tool(name).map(|t| t.secret_arguments()).unwrap_or(&[])
    }

    /// Replace the secret arguments of `message`'s tool calls with the placeholder, in the
    /// calls and in what the provider replays (`provider_data`), and have every later output
    /// mask their values.
    fn mask_secret_calls(&self, message: &mut Message) {
        let mut secrets: Vec<String> = Vec::new();
        for call in message.tool_calls.iter_mut() {
            let names = self.secret_arguments(&call.name);
            if names.is_empty() {
                continue;
            }
            let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else { continue };
            let (masked, values) = mask_secret_arguments(&args, names);
            if values.is_empty() {
                continue;
            }
            call.arguments = masked.to_string();
            secrets.extend(values);
        }
        if secrets.is_empty() {
            return;
        }
        for value in &secrets {
            clite_tools::gate::register_credential_value(value);
        }
        if let Some(data) = message.provider_data.take() {
            let mut text = data.to_string();
            for value in &secrets {
                let inner = Value::String(value.clone()).to_string();
                let inner = &inner[1..inner.len() - 1];
                if !inner.is_empty() {
                    text = text.replace(inner, SECRET_PLACEHOLDER);
                }
            }
            message.provider_data = serde_json::from_str(&text).ok().or(Some(data));
        }
    }

    fn reviewer(&self, mode: PermissionMode) -> Option<Arc<dyn ActionReviewer>> {
        (mode == PermissionMode::Auto).then(|| {
            Arc::new(crate::reviewer::AgentReviewer::new(self.weak_self.clone())) as Arc<dyn ActionReviewer>
        })
    }

    pub(crate) fn tool_context(&self, call_id: &str, cancel: &CancellationToken) -> ToolContext {
        let mode = self.mode();
        let max_depth =
            self.setup.config.get_u64("delegation.max_spawn_depth").filter(|v| *v > 0).unwrap_or(1) as u32;
        let delegator: Option<Arc<dyn Delegator>> = if self.depth < max_depth {
            Some(Arc::new(crate::delegation::AgentDelegator { parent: self.weak_self.clone() }))
        } else {
            None
        };
        ToolContext {
            session_id: self.session_id.clone(),
            task_id: self.session_id.clone(),
            tool_call_id: call_id.to_string(),
            platform: self.setup.platform.clone(),
            cwd: self.setup.cwd.clone(),
            paths: self.setup.paths.clone(),
            config: self.setup.config.clone(),
            approver: self.setup.approver.clone(),
            events: self.events(),
            cancel: cancel.clone(),
            mode,
            reviewer: self.reviewer(mode),
            delegator,
            depth: self.depth,
            session_state: self.session_state.clone(),
        }
    }

    fn gate_before(&self, name: &str, args: &Value) -> Option<String> {
        let gate = self.tool_gate.lock().unwrap().clone();
        gate.and_then(|g| g.before(name, args))
    }

    async fn run_one(
        &self,
        call: &ToolCall,
        args: &Result<Map<String, Value>, String>,
        cancel: &CancellationToken,
    ) -> String {
        let args = match args {
            Err(e) => return tool_error(e),
            Ok(a) => Value::Object(a.clone()),
        };
        if cancel.is_cancelled() {
            return messages::cancelled_result();
        }
        let events = self.events();
        let secret_names = self.secret_arguments(&call.name);
        // What the events, the hooks and the ledger see: the secrets masked.
        let (shown, _) = mask_secret_arguments(&args, secret_names);
        events.emit(AgentEvent::ToolStart {
            call_id: call.id.clone(),
            name: call.name.clone(),
            args: shown.clone(),
        });
        let started = Instant::now();
        let result = match self.find_tool(&call.name) {
            None => tool_error(format!("Unknown tool: {}", call.name)),
            Some(tool) if self.mode() == PermissionMode::Plan && !allowed_in_plan(tool.as_ref()) => {
                tool_error(clite_tools::gate::PLAN_REFUSAL)
            }
            Some(_) if let Some(skipped) = self.gate_before(&call.name, &shown) => skipped,
            Some(tool) => {
                let ctx = self.tool_context(&call.id, cancel);
                let hook = crate::ext::ToolHookCall {
                    home: &self.setup.paths.home,
                    tool_name: &call.name,
                    session_id: &self.session_id,
                    platform: &self.setup.platform,
                    tool_call_id: &call.id,
                    cwd: &self.setup.cwd,
                };
                match hook.before(shown.clone()).await {
                    Err(blocked) => blocked,
                    Ok(hook_args) => {
                        let started = Instant::now();
                        let mut call_args = hook_args.clone();
                        restore_secret_arguments(&mut call_args, &args, secret_names);
                        let mut running = tool.call(call_args, &ctx);
                        let result = tokio::select! {
                            r = &mut running => r,
                            _ = cancel.cancelled() => {
                                // Dropped here, a command would run on without anyone.
                                let ended = match tool.winds_down() {
                                    true => tokio::time::timeout(WIND_DOWN, running).await.ok(),
                                    false => None,
                                };
                                ended.unwrap_or_else(|| tool_error(TOOL_INTERRUPTED))
                            }
                        };
                        let result = hook.transform(&hook_args, result).await;
                        let result = crate::deps::truncate_output(&result, &self.setup.config);
                        hook.after(&hook_args, &result, started.elapsed().as_secs_f64()).await;
                        let gate = self.tool_gate.lock().unwrap().clone();
                        if let Some(gate) = gate {
                            gate.after(&call.name, &hook_args, &result);
                        }
                        result
                    }
                }
            }
        };
        events.emit(AgentEvent::ToolComplete {
            call_id: call.id.clone(),
            name: call.name.clone(),
            args: shown,
            result: result.clone(),
            seconds: started.elapsed().as_secs_f64(),
        });
        result
    }

    /// Run one round of tool calls; results come back in the model's order. A batch runs
    /// in parallel only when every call is a known read-only tool with valid arguments.
    async fn run_tool_round(&self, st: &TurnState, calls: &[ToolCall]) -> Vec<Message> {
        let parsed: Vec<ParsedCall> = calls
            .iter()
            .map(|c| {
                let args = if c.cut_off {
                    Err(CUT_OFF_ERROR.to_string())
                } else {
                    messages::parse_tool_arguments(&c.arguments)
                };
                (c.clone(), args)
            })
            .collect();
        let parallel = parsed.len() >= 2
            && parsed
                .iter()
                .all(|(c, a)| a.is_ok() && self.find_tool(&c.name).is_some_and(|t| t.read_only()));
        let cancel = st.cancel.clone();
        let results: Vec<String> = if parallel {
            let workers =
                self.setup.config.get_u64("agent.max_tool_workers").filter(|v| *v > 0).unwrap_or(8) as usize;
            let futs: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + '_>>> =
                parsed.iter().map(|(c, a)| Box::pin(self.run_one(c, a, &cancel)) as _).collect();
            futures::stream::iter(futs).buffered(workers.min(parsed.len())).collect().await
        } else {
            let mut out = Vec::with_capacity(parsed.len());
            for (c, a) in &parsed {
                out.push(self.run_one(c, a, &cancel).await);
            }
            out
        };
        // Pictures a call attached ride on its own message. Taken for every call, whatever
        // became of it (refused, skipped, interrupted), so none are left behind for later.
        parsed
            .into_iter()
            .zip(results)
            .map(|((c, _), r)| {
                let images = self.session_state.take_attached_images(&c.id);
                messages::tool_message(c.id, c.name, r, images)
            })
            .collect()
    }

    // ── finishing ────────────────────────────────────────────────────────────────────────

    /// Give every unanswered tool call `result`, so the stored transcript is always one a
    /// provider accepts on the next turn.
    fn close_open_tool_calls(&self, result: String) {
        let messages = self.messages();
        let mut answered: HashSet<String> =
            messages.iter().filter(|m| m.role == Role::Tool).filter_map(|m| m.tool_call_id.clone()).collect();
        for m in &messages {
            for c in &m.tool_calls {
                if answered.insert(c.id.clone()) {
                    // Pictures it attached before it was cut short are dropped: its result
                    // says it never finished.
                    drop(self.session_state.take_attached_images(&c.id));
                    self.append_message(Message::tool_result(c.id.clone(), c.name.clone(), result.clone()));
                }
            }
        }
    }

    async fn finalize_turn(&self, st: TurnState, user_text: &str) -> TurnReport {
        self.close_open_tool_calls(messages::interrupted_result());
        // A picture from work that outlived its call (a task left running in the background)
        // has no message to go on any more.
        self.session_state.drop_attached_images();
        // Edits to C-lite's own source that broke its build are put back (auto mode only).
        if self.depth == 0 {
            let ctx = self.tool_context("", &CancellationToken::new());
            if let Some(note) = clite_tools::self_heal::after_turn(&ctx).await {
                self.events().status(StatusKind::Warning, note.lines().next().unwrap_or("Self-heal"));
                self.queue_note(&note);
            }
        }
        // PCs taken over through RelayDesk are given back when the turn ends.
        #[cfg(feature = "relaydesk")]
        clite_relaydesk::end_of_turn(&self.session_id, &self.setup.config).await;
        let final_text = match st.final_response.clone() {
            Some(t) => t,
            None if st.error.is_some() && !st.interrupted => {
                if st.partial_text.is_empty() {
                    format!("The model call failed: {}", st.error.clone().unwrap_or_default())
                } else {
                    st.partial_text.clone()
                }
            }
            None => st.partial_text.clone(),
        };
        self.memory.after_turn(user_text, &final_text);
        crate::ext::fire(
            &self.setup.paths.home,
            "post_llm_call",
            vec![
                ("session_id", json!(self.session_id)),
                ("user_message", json!(user_text)),
                ("assistant_response", json!(final_text)),
                ("platform", json!(self.setup.platform)),
                ("model", json!(st.route.model)),
                ("completed", json!(st.completed)),
                ("interrupted", json!(st.interrupted)),
                ("api_calls", json!(st.api_calls)),
            ],
        )
        .await;
        if st.completed {
            self.maybe_generate_title(user_text).await;
        }
        let error = match st.exit_reason.as_str() {
            "refusal" | "empty_response" => None,
            _ => st.error.clone(),
        };
        TurnReport {
            final_text,
            completed: st.completed,
            interrupted: st.interrupted,
            error,
            exit_reason: st.exit_reason,
            usage: st.usage,
            iterations: st.iteration,
            api_calls: st.api_calls,
            cost_usd: st.cost_usd,
            calls: st.calls,
            unread: Vec::new(),
        }
    }

    /// After the first completed exchange: a title from the model (or the user's words).
    async fn maybe_generate_title(&self, user_text: &str) {
        if self.depth > 0 {
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            if s.title_requested || !s.title.is_empty() {
                return;
            }
            s.title_requested = true;
        }
        let user_text = crate::memory::strip_turn_context(user_text);
        let route = self.route();
        if route.api_mode == "mock" || !self.setup.config.get_bool("title.enabled", true) {
            self.title_untitled(&title::fallback_title(&user_text));
            return;
        }
        let Some(agent) = self.weak_self.upgrade() else { return };
        tokio::spawn(async move {
            let provider = agent.provider();
            let request = ChatRequest {
                model: agent.route().model,
                messages: vec![Message::user(title::title_prompt(&user_text))],
                tools: Vec::new(),
                params: RequestParams { max_tokens: Some(40), timeout_secs: 30.0, ..Default::default() },
            };
            let cancel = CancellationToken::new();
            let noop = |_c: StreamChunk| {};
            let raw =
                tokio::time::timeout(Duration::from_secs(30), provider.complete(&request, &noop, &cancel))
                    .await;
            let title = match raw {
                Ok(Ok(r)) => title::clean_title(r.content.as_deref().unwrap_or("")),
                _ => String::new(),
            };
            agent.title_untitled(&if title.is_empty() { title::fallback_title(&user_text) } else { title });
        });
    }

    /// Give the session `title` unless it has one: a /title sent meanwhile wins.
    fn title_untitled(&self, title: &str) {
        let _row = self.row();
        {
            let mut s = self.state.lock().unwrap();
            if !s.title.is_empty() {
                return;
            }
            s.title = title.to_string();
        }
        self.write_title(title);
        self.events().status(StatusKind::Title, title);
    }

    // ── compression ──────────────────────────────────────────────────────────────────────

    /// Shrink the transcript now (between turns: `Runtime::compress`). What was appended while
    /// the summariser ran is kept after the compressed history; when the transcript was
    /// rewritten meanwhile, nothing changes.
    pub async fn compress_now(
        &self,
        focus: Option<&str>,
        reason: &str,
        cancel: &CancellationToken,
    ) -> Compression {
        let (before, epoch) = {
            let s = self.state.lock().unwrap();
            (s.messages.clone(), s.epoch)
        };
        let events = self.events();
        events.status(StatusKind::Compressing, format!("compressing context ({reason})"));
        let settings = self.compress_settings();
        let provider = self.provider();
        let model = self.route().model;
        let summarize = |prompt: String| {
            let provider = provider.clone();
            let model = model.clone();
            let cancel = cancel.clone();
            async move {
                let request = ChatRequest {
                    model,
                    messages: vec![Message::user(prompt)],
                    tools: Vec::new(),
                    params: RequestParams { max_tokens: Some(4000), ..Default::default() },
                };
                let noop = |_c: StreamChunk| {};
                tokio::select! {
                    r = provider.complete(&request, &noop, &cancel) => match r {
                        Ok(resp) => Ok(resp.content.unwrap_or_default()),
                        Err(e) => Err(e.to_string()),
                    },
                    _ = cancel.cancelled() => Err("interrupted".to_string()),
                }
            }
        };
        let Some(mut after) = compress::compress(&before, &settings, focus, summarize).await else {
            events.status(StatusKind::Compressed, "nothing to compress yet");
            return Compression::Nothing;
        };
        if cancel.is_cancelled() {
            events.status(StatusKind::Compressed, "compression interrupted; nothing was changed");
            return Compression::Nothing;
        }
        let todo = self.todo_note();
        if !todo.is_empty()
            && let Some(m) = after.iter_mut().find(|m| messages::is_summary(m))
        {
            m.content = Some(format!("{}\n\n{todo}", m.text()));
        }
        for m in after.iter_mut() {
            m.provider_data = None; // the kept messages follow a different prefix now
        }
        let installed = {
            let mut s = self.state.lock().unwrap();
            if s.epoch != epoch || s.messages.len() < before.len() {
                None
            } else {
                let arrived = s.messages[before.len()..].to_vec();
                let mut rewritten = after.clone();
                rewritten.extend(arrived);
                s.messages = rewritten.clone();
                s.epoch += 1;
                s.last_prompt_tokens = 0;
                s.anchor_count = 0;
                s.compression_count += 1;
                Some((rewritten, s.session_ready))
            }
        };
        let Some((rewritten, ready)) = installed else {
            events.status(
                StatusKind::Compressed,
                "the conversation changed while compressing; nothing was changed",
            );
            return Compression::Conflict;
        };
        if ready
            && let Some(store) = &self.setup.store
            && let Err(e) = store.replace_messages(&self.session_id, &rewritten)
        {
            tracing::warn!("could not store the compressed transcript: {e}");
        }
        self.rebuild_system_prompt();
        // Observers only: the transcript is already rewritten. A memory plugin keeps what just
        // left the window; a metrics plugin counts compressions.
        let summary = rewritten
            .iter()
            .map(|m| m.text())
            .find(|t| t.contains(crate::compress::SUMMARY_PREFIX))
            .unwrap_or_default()
            .to_string();
        crate::ext::fire(
            &self.setup.paths.home,
            "on_compaction",
            vec![
                ("session_id", json!(self.session_id)),
                ("platform", json!(self.setup.platform)),
                ("reason", json!(reason)),
                ("messages_before", json!(before)),
                ("messages_after", json!(rewritten)),
                ("summary", json!(summary)),
            ],
        )
        .await;
        self.consolidate_memory(crate::consolidation::Trigger::Compaction);
        events.status(
            StatusKind::Compressed,
            format!("context compressed: {} messages -> {}", before.len(), after.len()),
        );
        Compression::Changed { before: before.len(), after: rewritten.len() }
    }

    fn todo_note(&self) -> String {
        clite_tools::todo_format_active(&self.session_state)
    }

    // ── delegation ───────────────────────────────────────────────────────────────────────

    /// A child agent: own history, depth + 1, restricted tools.
    pub(crate) fn spawn_child(
        &self,
        route: Route,
        provider: Arc<dyn Provider>,
        tools: Vec<Arc<dyn Tool>>,
        max_iterations: u32,
    ) -> Arc<Agent> {
        let mut setup = self.setup.clone();
        setup.tools = tools;
        setup.agent_tools = false;
        setup.memory = None;
        setup.max_turns = Some(max_iterations);
        let child = Self::build(setup, None, route, provider, self.depth + 1, Some(self.session_id.clone()));
        child.set_mode_cell(self.mode_cell());
        // A subagent's edits belong to the parent's checkpoint turn.
        if let Some(turn) = self.session_state.get(clite_tools::checkpoints::STATE_KEY) {
            child.session_state.set(clite_tools::checkpoints::STATE_KEY, turn);
        }
        child
    }
}

/// What the model reads at the start of every turn while plan mode is on.
pub const PLAN_MODE_NOTE: &str = "Plan mode is on. Do not change anything: no file edits, no commands \
that write, install, delete or push. Read and investigate as much as you need, then answer with a \
concrete step-by-step plan for the user to approve. The user switches the mode when they want the \
plan carried out.";

/// What the model reads when the user switched the mode.
fn mode_note(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Plan => PLAN_MODE_NOTE,
        PermissionMode::Normal => {
            "The user switched to normal mode: changes are allowed again; risky ones are asked about \
             unless approvals are off."
        }
        PermissionMode::AcceptEdits => {
            "The user switched to accept-edits mode: file edits in the workspace go ahead without asking."
        }
        PermissionMode::Auto => {
            "The user switched to auto mode: risky actions run without asking the user, or a reviewer \
             decides on them when approvals are on."
        }
        PermissionMode::Bypass => "The user switched to bypass mode: nothing is asked.",
    }
}

/// The tools plan mode keeps: those that only read, plus the ones that plan (todo), ask
/// (clarify), hand reading work to subagents (which inherit plan mode), the terminal, whose
/// commands the gate limits to reading ones, and the browser and the computer, whose clicks and
/// typing the gate refuses in plan mode (screenshots still work).
pub fn allowed_in_plan(tool: &dyn Tool) -> bool {
    tool.read_only()
        || matches!(
            tool.name(),
            "terminal"
                | "todo"
                | "clarify"
                | "delegate_task"
                | "session_search"
                | "memory"
                | "browser"
                | "computer"
        )
}

pub fn new_session_id() -> String {
    let now = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let short = uuid::Uuid::new_v4().simple().to_string();
    format!("{now}_{}", &short[..6])
}
