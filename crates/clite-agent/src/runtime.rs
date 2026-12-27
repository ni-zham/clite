//! `Runtime`: one conversation session, shared by the TUI and the CLI
//! (mirrors `clite/runtime/session.py` ChatSession + `runtime/slash.py`).
//!
//! All methods take `&self`: the runtime is shared as `Arc<Runtime>` between the UI task and
//! the task running a turn. Two things keep them apart:
//!
//! - `turn` is the turn in progress. Taking it makes the session busy at once; `interrupt` and
//!   `steer` reach the turn through it, from anywhere and at any time.
//! - `conversation` is held by whatever changes the conversation: a turn for as long as it runs,
//!   or a command between turns. So a `/new` or a `/compress` never works under a turn, and a
//!   turn that starts meanwhile waits for it and then sees the conversation it left behind.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use clite_core::{
    AgentEvent, Approver, Config, EventSink, Message, ModeCell, Paths, PermissionMode, StatusKind, Usage,
};
use clite_state::SessionInfo;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, AgentSetup, Compression, DefaultProviderSource, ProviderSource, TurnReport};
use crate::goal::{self, Goal, GoalLimits, Verdict};
use crate::memory::{FileMemory, MemoryApi};
use crate::messages::{is_internal, steer_note, user_visible_text};
use crate::store::Store;
use crate::turn::TurnControl;

/// How long a command waits for another one to be done with the conversation.
const COMMAND_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct RuntimeOptions {
    pub paths: Paths,
    pub config: Config,
    /// "tui", "cli", "batch" ...
    pub platform: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub toolsets: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
    /// The bypass start flag (`--dangerously-skip-approvals`, alias `--yolo`): start in bypass
    /// and let Shift+Tab reach it. The only way into bypass; hardline refusals still apply.
    pub yolo: bool,
    /// The mode to start in (`--permission-mode`); default: `approvals.mode` from the config.
    pub mode: Option<PermissionMode>,
    /// Resume this session id instead of starting a new one.
    pub resume: Option<String>,
    pub max_turns: Option<u32>,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    pub final_text: String,
    pub interrupted: bool,
    /// Set when the turn failed (provider error after retries ...); shown to the user.
    pub error: Option<String>,
    pub usage: Usage,
    pub iterations: u32,
    /// What the user added when the turn was already ending (see [`TurnReport::unread`]).
    pub unread: Vec<String>,
}

impl From<TurnReport> for TurnOutcome {
    fn from(report: TurnReport) -> Self {
        TurnOutcome {
            final_text: report.final_text,
            interrupted: report.interrupted,
            error: report.error,
            usage: report.usage,
            iterations: report.iterations,
            unread: report.unread,
        }
    }
}

/// Something the surface should do after a slash command.
#[derive(Debug, Clone, PartialEq)]
pub enum SlashAction {
    /// Send this text as a user message (e.g. /retry).
    Submit(String),
    /// A fresh session was started (refresh title / transcript).
    NewSession,
    /// Another session was loaded (redraw transcript from `history()`).
    Resumed,
    Quit,
    /// Copy this text to the clipboard.
    Clipboard(String),
    /// Interrupt the running turn.
    Stop,
    /// Queue this text to run after the current turn.
    Queue(String),
    /// Clear the screen / transcript view.
    Clear,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SlashResult {
    pub text: String,
    pub action: Option<SlashAction>,
    /// Structured data for pickers (`/model` list, `/sessions` list ...).
    pub data: Value,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SlashCommandInfo {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub args_hint: &'static str,
    pub help: &'static str,
    /// May run while a turn is running (read-only commands, /stop, /queue).
    pub busy_allowed: bool,
}

/// Context-window usage for the status bar.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub window_tokens: u64,
}

/// One todo item (the `todo` tool's list).
#[derive(Debug, Clone, PartialEq)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    /// pending | in_progress | completed | cancelled
    pub status: String,
}

/// The pieces a runtime is built from. `Runtime::new` resolves them from config;
/// `Runtime::with_parts` takes them as given (tests, embedding).
pub struct RuntimeParts {
    pub route: clite_providers::Route,
    pub provider: Arc<dyn clite_core::Provider>,
    pub source: Arc<dyn ProviderSource>,
    pub store: Option<Arc<dyn Store>>,
    pub memory: Option<Arc<dyn MemoryApi>>,
    pub tools: Vec<Arc<dyn clite_core::Tool>>,
}

pub struct Runtime {
    pub(crate) options: RuntimeOptions,
    pub(crate) approver: Arc<dyn Approver>,
    pub(crate) config: RwLock<Config>,
    pub(crate) store: Option<Arc<dyn Store>>,
    pub(crate) memory: Option<Arc<dyn MemoryApi>>,
    pub(crate) source: Arc<dyn ProviderSource>,
    pub(crate) tools: Vec<Arc<dyn clite_core::Tool>>,
    /// The turn in progress.
    turn: Mutex<Option<Arc<TurnControl>>>,
    /// Held by a turn, or by a command that changes the conversation.
    conversation: tokio::sync::Mutex<()>,
    /// Replaced only while `conversation` is held.
    pub(crate) agent: RwLock<Arc<Agent>>,
    pub(crate) cwd: PathBuf,
    /// Pictures and PDFs for the next message.
    pub(crate) pending_images: Mutex<Vec<crate::ocr::PendingFile>>,
    pub(crate) tool_progress: Mutex<Option<String>>,
    /// The live permission mode, shared with every agent of this runtime.
    pub(crate) mode: Arc<ModeCell>,
    /// The `/goal` in progress, if any.
    pub(crate) goal: Mutex<Option<Goal>>,
    /// The [`clite_core::config::providers_generation`] the config's `providers` were read at.
    pub(crate) providers_seen: std::sync::atomic::AtomicU64,
}

/// A turn that is about to run. The session is busy from the moment it has one, and
/// `interrupt` and `steer` reach it; dropping it makes room for the next.
pub struct Turn {
    runtime: Arc<Runtime>,
    control: Arc<TurnControl>,
}

impl Turn {
    /// Run it to completion, streaming events to `events` (see [`Runtime::run_turn_report`]).
    pub async fn run(self, input: String, events: EventSink) -> TurnReport {
        let runtime = &self.runtime;
        // A command that is still changing the conversation finishes first.
        let held = match runtime.conversation.try_lock() {
            Ok(held) => Some(held),
            Err(_) => tokio::select! {
                biased;
                _ = self.control.cancel().cancelled() => None,
                held = runtime.conversation.lock() => Some(held),
            },
        };
        let agent = runtime.agent();
        let mut report = match held {
            Some(_) => runtime.work(&agent, input, &events, &self.control).await,
            None => {
                // Stopped before it could begin. What the user wrote goes with the next message.
                if !input.trim().is_empty() {
                    agent.queue_note(&steer_note(input.trim()));
                }
                TurnReport::interrupted()
            }
        };
        let unread = self.end();
        if report.interrupted {
            // Whoever stops a turn does not want another one: it goes with the next message.
            unread.iter().for_each(|text| agent.queue_note(&steer_note(text)));
        } else {
            report.unread = unread;
        }
        report
    }

    /// It is over and nothing reaches it any more. Returns what the user added that the model
    /// did not read.
    fn end(&self) -> Vec<String> {
        let mut turn = self.runtime.turn.lock().unwrap();
        if turn.as_ref().is_some_and(|t| Arc::ptr_eq(t, &self.control)) {
            *turn = None;
        }
        self.control.take_steers()
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.end();
    }
}

fn profile_name(paths: &Paths) -> String {
    let root = Paths::default_root();
    match paths.home.strip_prefix(root.join("profiles")) {
        Ok(rest) => rest.to_string_lossy().to_string(),
        Err(_) => "default".to_string(),
    }
}

impl Runtime {
    pub async fn new(options: RuntimeOptions, approver: Arc<dyn Approver>) -> anyhow::Result<Arc<Self>> {
        let paths = options.paths.clone();
        paths.ensure()?;
        let mut config = options.config.clone();
        if let Some(toolsets) = &options.toolsets {
            config.set(
                "toolsets",
                serde_yaml::Value::Sequence(
                    toolsets.iter().map(|t| serde_yaml::Value::String(t.clone())).collect(),
                ),
            );
        }
        let route = clite_providers::resolve_route(
            &paths,
            &config,
            options.provider.as_deref(),
            options.model.as_deref(),
        )?;
        let provider = clite_providers::build_provider(&paths, &config, &route)?;
        let store: Arc<dyn Store> = Arc::new(clite_state::SessionDb::open(&paths.state_db())?);
        let store = crate::store::journaled(store, &paths, &config);
        let memory: Option<Arc<dyn MemoryApi>> = if config.get_bool("memory.memory_enabled", true)
            || config.get_bool("memory.user_profile_enabled", true)
        {
            Some(Arc::new(FileMemory::open(
                &paths.memories_dir(),
                config.get_u64("memory.memory_char_limit").unwrap_or(2200) as usize,
                config.get_u64("memory.user_char_limit").unwrap_or(1375) as usize,
            )))
        } else {
            None
        };
        clite_tools::checkpoints::prune(
            &paths,
            config.get_f64("sessions.retention_days").unwrap_or(90.0),
            config.get_u64("checkpoints.max_bytes").unwrap_or(100_000_000),
        );
        let plugin_cwd = options.cwd.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
        let mut all_tools = clite_tools::builtin_tools();
        all_tools.extend(clite_ext::skills::manage::tools());
        all_tools.extend(crate::ext::prepare(&paths, &mut config, &plugin_cwd).await);
        let tools = clite_tools::enabled_tools(&config, &all_tools);
        let source: Arc<dyn ProviderSource> =
            Arc::new(DefaultProviderSource { paths: paths.clone(), config: Arc::new(config.clone()) });
        let mut options = options;
        options.config = config;
        Self::with_parts(
            options,
            approver,
            RuntimeParts { route, provider, source, store: Some(store), memory, tools },
        )
    }

    /// Build from explicit parts.
    pub fn with_parts(
        options: RuntimeOptions,
        approver: Arc<dyn Approver>,
        parts: RuntimeParts,
    ) -> anyhow::Result<Arc<Self>> {
        let config = options.config.clone();
        let cwd = options
            .cwd
            .clone()
            .or_else(|| Some(config.get_str("terminal.cwd")).filter(|c| !c.is_empty()).map(PathBuf::from))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let session_id = match &options.resume {
            Some(needle) => {
                let store =
                    parts.store.as_ref().ok_or_else(|| anyhow::anyhow!("no session store to resume from"))?;
                match store.resolve_session(needle)? {
                    Some(id) => Some(id),
                    None => anyhow::bail!("no session matches {needle:?}; see `clite-rust sessions list`"),
                }
            }
            None => None,
        };
        let mode = Arc::new(start_mode(&options, &config));
        let runtime = Runtime {
            approver: approver.clone(),
            config: RwLock::new(config),
            store: parts.store,
            memory: parts.memory,
            source: parts.source,
            tools: parts.tools,
            turn: Mutex::new(None),
            conversation: tokio::sync::Mutex::new(()),
            agent: RwLock::new(placeholder_agent()),
            cwd,
            pending_images: Mutex::new(Vec::new()),
            tool_progress: Mutex::new(None),
            mode,
            goal: Mutex::new(None),
            providers_seen: std::sync::atomic::AtomicU64::new(clite_core::config::providers_generation()),
            options,
        };
        let agent = runtime.make_agent(session_id, parts.route, parts.provider);
        *runtime.agent.write().unwrap() = agent;
        let runtime = Arc::new(runtime);
        crate::sampling::register(&runtime);
        Ok(runtime)
    }

    pub(crate) fn setup(&self) -> AgentSetup {
        self.refresh_providers();
        AgentSetup {
            paths: self.options.paths.clone(),
            config: Arc::new(self.config.read().unwrap().clone()),
            platform: self.options.platform.clone(),
            cwd: self.cwd.clone(),
            approver: self.approver.clone(),
            source: self.source.clone(),
            store: self.store.clone(),
            memory: self.memory.clone(),
            tools: self.tools.clone(),
            agent_tools: true,
            max_turns: self.options.max_turns,
            profile_name: profile_name(&self.options.paths),
        }
    }

    pub(crate) fn make_agent(
        &self,
        session_id: Option<String>,
        route: clite_providers::Route,
        provider: Arc<dyn clite_core::Provider>,
    ) -> Arc<Agent> {
        let agent = Agent::new(self.setup(), session_id, route, provider);
        agent.set_mode_cell(self.mode.clone());
        agent
    }

    /// Replace the conversation (keeping the model, the mode and the reasoning effort). The
    /// caller holds it.
    pub(crate) fn replace_agent(&self, session_id: Option<String>) -> Arc<Agent> {
        let old = self.agent();
        // Background subagents of the old conversation would report into a session that is gone.
        old.stop_background();
        let reason = if session_id.is_none() { "new_session" } else { "resumed_other" };
        crate::ext::fire_detached(
            &self.options.paths.home,
            "on_session_end",
            vec![
                ("session_id", serde_json::json!(old.session_id)),
                ("platform", serde_json::json!(self.options.platform)),
                ("reason", serde_json::json!(reason)),
                ("message_count", serde_json::json!(old.message_count())),
            ],
        );
        let agent = self.make_agent(session_id, old.route(), old.provider());
        agent.set_reasoning_effort(&old.reasoning_effort());
        *self.agent.write().unwrap() = agent.clone();
        agent
    }

    /// The agent of the current conversation.
    pub fn agent(&self) -> Arc<Agent> {
        self.agent.read().unwrap().clone()
    }

    /// The session store, when there is one.
    pub fn store(&self) -> Option<Arc<dyn Store>> {
        self.store.clone()
    }

    /// All slash commands, for /help and the TUI picker.
    pub fn slash_commands() -> &'static [SlashCommandInfo] {
        crate::slash::COMMANDS
    }
    pub fn session_id(&self) -> String {
        self.agent().session_id.clone()
    }
    pub fn title(&self) -> String {
        self.agent().title()
    }
    pub fn model(&self) -> String {
        self.agent().route().model
    }
    pub fn provider(&self) -> String {
        self.agent().route().provider
    }
    pub fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
    pub fn paths(&self) -> Paths {
        self.options.paths.clone()
    }
    pub fn platform(&self) -> String {
        self.options.platform.clone()
    }
    /// Whether a turn runs.
    pub fn is_busy(&self) -> bool {
        self.turn.lock().unwrap().is_some()
    }
    /// Whether nothing is asked (bypass mode, from the start flag).
    pub fn yolo(&self) -> bool {
        self.mode() == PermissionMode::Bypass
    }
    /// The permission mode in force.
    pub fn mode(&self) -> PermissionMode {
        self.mode.get()
    }
    /// Whether the session was started with the bypass flag.
    pub fn bypass_allowed(&self) -> bool {
        self.mode.bypass_allowed()
    }
    /// Switch to `mode`. Bypass is refused unless the session started with the bypass flag.
    /// A running turn tells the model about the change before its next call.
    pub fn set_mode(&self, mode: PermissionMode) -> Result<PermissionMode, String> {
        if self.mode.set(mode) { Ok(mode) } else { Err(BYPASS_NEEDS_FLAG.to_string()) }
    }
    /// A line for the user on switching to `mode`, when the config keeps it from acting as
    /// expected: auto mode asks only about destructive actions, unless `approvals.ask: all` or
    /// `approvals.edits: all` (set by the user; never written by C-lite) asks about more.
    pub fn mode_hint(&self, mode: PermissionMode) -> Option<String> {
        mode_hint(&self.config(), mode)
    }
    /// Step to the next mode (Shift+Tab) and return it.
    pub fn cycle_mode(&self) -> PermissionMode {
        self.mode.cycle()
    }
    /// How much tool progress the surface should show (`display.tool_progress`, or `/verbose`).
    pub fn tool_progress(&self) -> String {
        if let Some(level) = self.tool_progress.lock().unwrap().clone() {
            return level;
        }
        let level = self.config.read().unwrap().get_str("display.tool_progress");
        if level.is_empty() { "all".into() } else { level }
    }

    /// Take the next turn now, to run it in a moment: from here on an [`interrupt`](Self::interrupt)
    /// finds it. Fails while one runs.
    pub fn begin_turn(self: &Arc<Self>) -> anyhow::Result<Turn> {
        let mut turn = self.turn.lock().unwrap();
        anyhow::ensure!(turn.is_none(), "a turn is already running for this session; interrupt it or wait");
        let control = TurnControl::new();
        *turn = Some(control.clone());
        Ok(Turn { runtime: self.clone(), control })
    }

    /// Run one user turn to completion, streaming events to `events`.
    /// Errors only for misuse (already busy); model/tool failures come back in `TurnOutcome.error`.
    pub async fn run_turn(self: &Arc<Self>, input: String, events: EventSink) -> anyhow::Result<TurnOutcome> {
        Ok(self.run_turn_report(input, events).await?.into())
    }

    /// `run_turn` with the full report (whether the turn completed, why it ended). While a
    /// `/goal` is set, the turn goes on until the goal is met, needs the user, runs out of budget
    /// or is stopped; the report then sums every turn and carries the last answer.
    pub async fn run_turn_report(
        self: &Arc<Self>,
        input: String,
        events: EventSink,
    ) -> anyhow::Result<TurnReport> {
        Ok(self.begin_turn()?.run(input, events).await)
    }

    /// The work of a turn, which has the conversation to itself.
    async fn work(
        &self,
        agent: &Arc<Agent>,
        input: String,
        events: &EventSink,
        turn: &Arc<TurnControl>,
    ) -> TurnReport {
        let target = {
            let mut goal = self.goal.lock().unwrap();
            goal.as_mut().map(|g| {
                // The user's message answers what the goal was waiting on.
                g.blocked = None;
                g.target.clone()
            })
        };
        let files = std::mem::take(&mut *self.pending_images.lock().unwrap());
        // The attachments are read first (automatic OCR), so the text rides on the message.
        let prepared = if files.is_empty() {
            crate::ocr::Prepared::default()
        } else {
            crate::ocr::prepare(agent, files, events, turn.cancel()).await
        };
        let mut message = Message::user(crate::messages::append_text(&input, &prepared.text));
        if prepared.interrupted {
            // The model has not seen the message, but the user has sent it.
            agent.append_closed(message);
            let mut report = TurnReport::interrupted();
            prepared.spent.add_to(&mut report);
            return report;
        }
        let images = prepared.parts;
        if let Some(target) = &target {
            let note = crate::memory::wrap_mode_context(&goal::goal_note(target));
            message.content = Some(crate::messages::append_text(message.text(), &note));
        }
        if !images.is_empty() {
            let mut parts = vec![serde_json::json!({"type": "text", "text": message.text()})];
            parts.extend(images);
            message.parts = Some(parts);
        }
        let mut report = agent.run_turn(message, events.clone(), turn.clone()).await;
        prepared.spent.add_to(&mut report);
        match target {
            Some(_) => self.drive_goal(agent, report, events, turn).await,
            None => report,
        }
    }

    /// Tell the running turn something from the user, which the model reads before its next
    /// call. `false` when no turn runs or it is being stopped: send it as a message then.
    pub fn steer(&self, text: &str) -> bool {
        let turn = self.turn.lock().unwrap();
        match turn.as_ref() {
            Some(turn) if !turn.cancel().is_cancelled() => {
                turn.steer(text);
                true
            }
            _ => false,
        }
    }

    // ── between turns ────────────────────────────────────────────────────────────────────

    /// The conversation, for a command that changes it. It does not wait for a turn (`None`
    /// at once), only a moment for another command.
    pub(crate) async fn hold_conversation(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if self.is_busy() {
            return None;
        }
        tokio::time::timeout(COMMAND_WAIT, self.conversation.lock()).await.ok()
    }

    /// Summarise older turns to free context. `Busy` while something else has the conversation.
    pub async fn compress(&self, focus: Option<&str>) -> Compression {
        let Ok(_held) = self.conversation.try_lock() else { return Compression::Busy };
        self.agent().compress_now(focus, "manual", &CancellationToken::new()).await
    }

    /// Add a message only while nothing else works on the conversation (`false` otherwise):
    /// during a turn it would land in the middle of it. For a conversation the agent starts
    /// itself.
    pub fn append_between_turns(&self, message: Message) -> bool {
        let Ok(_held) = self.conversation.try_lock() else { return false };
        self.agent().append_closed(message);
        true
    }

    /// Take back an assistant message added between turns that could not be delivered: only
    /// when it is still the last message and no turn runs.
    pub fn retract_last_assistant(&self, content: &str) -> bool {
        let Ok(_held) = self.conversation.try_lock() else { return false };
        self.agent().retract_last_assistant(content)
    }

    // ── goals ────────────────────────────────────────────────────────────────────────────

    /// The goal loop: check the turn that just ran, and run the next one until the goal ends.
    async fn drive_goal(
        &self,
        agent: &Arc<Agent>,
        first: TurnReport,
        events: &EventSink,
        turn: &Arc<TurnControl>,
    ) -> TurnReport {
        let limits = GoalLimits::from_config(&self.config());
        let mut total = first.clone();
        let mut last = first;
        let say = |text: String| events.emit(AgentEvent::Status { kind: StatusKind::Goal, text });
        loop {
            let (target, steps, tokens) = {
                let mut slot = self.goal.lock().unwrap();
                let Some(goal) = slot.as_mut() else {
                    // `/goal stop` while the turn ran: it already told the user.
                    return total;
                };
                goal.steps += 1;
                goal.usage.add(&last.usage);
                (goal.target.clone(), goal.steps, goal.usage.total_tokens())
            };
            if last.interrupted || turn.cancel().is_cancelled() {
                total.interrupted = true;
                self.end_goal();
                say(format!("Goal stopped after {steps} turn{}.", plural(steps)));
                return total;
            }
            if let Some(error) = &last.error {
                self.end_goal();
                say(format!("Goal stopped: the turn failed ({}).", crate::messages::clip(error, 200)));
                return total;
            }
            let work = goal::work_summary(&last.calls);
            let verdict = goal::check(agent, &target, &work, &last.final_text, turn.cancel()).await;
            if turn.cancel().is_cancelled() {
                self.end_goal();
                total.interrupted = true;
                say(format!("Goal stopped after {steps} turn{}.", plural(steps)));
                return total;
            }
            let missing = match verdict {
                Err(why) => {
                    self.end_goal();
                    say(format!(
                        "Goal stopped: {why}. Send /goal {} to try again.",
                        crate::messages::clip(&target, 80)
                    ));
                    return total;
                }
                Ok((verdict, usage)) => {
                    total.usage.add(&usage);
                    if let Some(goal) = self.goal.lock().unwrap().as_mut() {
                        goal.usage.add(&usage);
                    }
                    match verdict {
                        Verdict::Done(why) => {
                            self.end_goal();
                            say(format!("Goal met after {steps} turn{}: {}", plural(steps), reason(&why)));
                            return total;
                        }
                        Verdict::Blocked(question) => {
                            if let Some(goal) = self.goal.lock().unwrap().as_mut() {
                                goal.blocked = Some(question.clone());
                            }
                            say(format!(
                                "Goal waiting on you: {}. Reply to go on, or /goal stop.",
                                reason(&question)
                            ));
                            return total;
                        }
                        Verdict::Continue(missing) => missing,
                    }
                }
            };
            if let Some(goal) = self.goal.lock().unwrap().as_mut() {
                goal.missing = missing.clone();
            }
            if steps >= limits.max_turns {
                self.end_goal();
                say(format!(
                    "Goal stopped at the turn limit ({steps}, goal.max_turns). Still missing: {}",
                    reason(&missing)
                ));
                return total;
            }
            if limits.max_tokens > 0 && tokens >= limits.max_tokens {
                self.end_goal();
                say(format!(
                    "Goal stopped at the token limit ({tokens} of {}, goal.max_tokens). Still missing: {}",
                    limits.max_tokens,
                    reason(&missing)
                ));
                return total;
            }
            say(format!("Goal turn {steps} of {}: still missing {}", limits.max_turns, reason(&missing)));
            let note = goal::continue_message(&target, &missing, steps, limits.max_turns);
            let message = crate::messages::internal_user_message(note);
            last = agent.run_turn(message, events.clone(), turn.clone()).await;
            total.final_text = last.final_text.clone();
            total.completed = last.completed;
            total.interrupted = last.interrupted;
            total.error = last.error.clone();
            total.exit_reason = last.exit_reason.clone();
            total.usage.add(&last.usage);
            if let Some(c) = last.cost_usd {
                total.cost_usd = Some(total.cost_usd.unwrap_or(0.0) + c);
            }
            total.iterations += last.iterations;
            total.api_calls += last.api_calls;
            total.calls.extend(last.calls.iter().cloned());
        }
    }

    /// Set a goal; the next turn starts working toward it. Replaces any goal in progress.
    pub fn set_goal(&self, target: &str) {
        *self.goal.lock().unwrap() = Some(Goal::new(target));
    }

    /// The goal in progress, if any.
    pub fn goal(&self) -> Option<Goal> {
        self.goal.lock().unwrap().clone()
    }

    /// Drop the goal (a running goal turn finishes, and no more follow).
    pub fn end_goal(&self) -> Option<Goal> {
        self.goal.lock().unwrap().take()
    }

    /// Stop the running turn, and the background subagents of its conversation (no-op when
    /// idle).
    pub fn interrupt(&self) {
        let turn = self.turn.lock().unwrap();
        if let Some(turn) = turn.as_ref() {
            turn.cancel().cancel();
            self.agent().stop_background();
        }
    }

    /// Do `work`, a turn of this runtime; `stop` interrupts it.
    pub async fn stopped_by<T>(&self, stop: &CancellationToken, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        tokio::select! {
            biased;
            done = &mut work => return done,
            _ = stop.cancelled() => self.interrupt(),
        }
        work.await
    }

    /// Stop the turn that runs, if one does, and wait until it has stored how far it came. False
    /// when it does not end.
    pub async fn stop_turn(&self) -> bool {
        self.interrupt();
        crate::turn::wait_until(crate::queue::TURN_END, || !self.is_busy()).await
    }

    /// Run a slash command line ("/model gpt-4o"). Commands not `busy_allowed` refuse while busy
    /// with `is_error` and a plain sentence.
    pub async fn slash(&self, line: &str) -> SlashResult {
        crate::slash::dispatch(self, line).await
    }

    /// The visible transcript (no system prompt, no notes the agent wrote to itself).
    pub fn history(&self) -> Vec<Message> {
        self.agent()
            .messages()
            .into_iter()
            .filter(|m| m.role != clite_core::Role::System && !is_internal(m))
            .map(|mut m| {
                if m.role == clite_core::Role::User {
                    m.content = Some(user_visible_text(&m));
                }
                m
            })
            .collect()
    }
    pub fn usage(&self) -> Usage {
        self.agent().usage()
    }
    /// Estimated cost of the session so far (None: nothing could be priced).
    pub fn cost_usd(&self) -> Option<f64> {
        self.agent().cost_usd()
    }
    /// Models this session called that have no price, so `cost_usd` is without them.
    pub fn unpriced_models(&self) -> Vec<String> {
        self.agent().unpriced_models()
    }
    /// Model calls over the life of the session.
    pub fn api_call_total(&self) -> u64 {
        self.agent().api_call_total()
    }
    pub fn context_usage(&self) -> ContextUsage {
        let agent = self.agent();
        let used = match agent.last_prompt_tokens() {
            0 if agent.message_count() == 0 => 0,
            0 => agent.estimated_prompt_tokens(),
            n => n,
        };
        ContextUsage { used_tokens: used, window_tokens: agent.context_length() }
    }
    pub fn todos(&self) -> Vec<TodoItem> {
        crate::deps::todo_items(&self.agent().session_state)
            .into_iter()
            .map(|(id, content, status)| TodoItem { id, content, status })
            .collect()
    }
    pub fn recent_sessions(&self, limit: usize) -> Vec<SessionInfo> {
        self.store.as_ref().and_then(|s| s.list_sessions(limit, false).ok()).unwrap_or_default()
    }
    /// Models of the current provider, as the `/model` picker offers them.
    pub fn available_models(&self) -> Vec<String> {
        let route = self.agent().route();
        let mut models = crate::deps::list_models(&self.options.paths, &self.config(), &route.provider);
        if !route.model.is_empty() && !models.contains(&route.model) {
            models.insert(0, route.model.clone());
        }
        models
    }

    /// What the `/model` picker offers, provider by provider: the current one first, then every
    /// other provider that is ready to use (added in config.yaml with its key, or bundled with
    /// its key set). A model of another provider is switched to with `/model provider:model`.
    pub fn model_groups(&self) -> Vec<ModelGroup> {
        let route = self.agent().route();
        let config = self.config();
        let display = |name: &str| {
            clite_providers::get_profile(name, &config)
                .map(|p| p.display_name)
                .unwrap_or_else(|| name.to_string())
        };
        let mut groups = vec![ModelGroup {
            display_name: display(&route.provider),
            name: route.provider.clone(),
            models: self.available_models(),
        }];
        for (name, models) in other_ready_providers(&self.options.paths, &config, &route.provider) {
            groups.push(ModelGroup { display_name: display(&name), name, models });
        }
        groups
    }
    pub fn config(&self) -> Config {
        self.refresh_providers();
        self.config.read().unwrap().clone()
    }

    /// Take the `providers` section of config.yaml again when a tool changed it on disk
    /// (`provider_add`), so the picker and `/model provider:model` know the new provider
    /// without a restart. The rest of the in-memory config stays as it is.
    pub(crate) fn refresh_providers(&self) {
        use std::sync::atomic::Ordering;
        let now = clite_core::config::providers_generation();
        if self.providers_seen.swap(now, Ordering::SeqCst) == now {
            return;
        }
        let Ok(saved) = Config::load(&self.options.paths.config_file()) else { return };
        if let Some(providers) = saved.get("providers").cloned() {
            self.config.write().unwrap().set("providers", providers);
        }
    }

    /// Attach a picture or a PDF to the next message. Returns a short description. Both are
    /// read before the main model sees the message when OCR is on (see `ocr`).
    pub fn queue_image(&self, path: &str) -> anyhow::Result<String> {
        let full = {
            let p = PathBuf::from(shell_expand(path));
            if p.is_absolute() { p } else { self.cwd.join(p) }
        };
        let config = self.config();
        let max_count = config.get_u64("attachments.max_images").filter(|v| *v > 0).unwrap_or(8) as usize;
        let limits = config.attachment_limits();
        let mut pending = self.pending_images.lock().unwrap();
        if pending.len() >= max_count {
            anyhow::bail!("at most {max_count} files per message");
        }
        let file = if crate::ocr::pdf::looks_like_pdf(&full) {
            let limit = limits.pdf_bytes;
            let size = std::fs::metadata(&full)?.len();
            if size > limit {
                anyhow::bail!("{} is {size} bytes; the limit for a PDF is {limit}", full.display());
            }
            crate::ocr::PendingFile { path: full.clone(), kind: crate::ocr::FileKind::Pdf, part: None }
        } else {
            let part = load_image_part(&full, limits.bytes)?;
            crate::ocr::PendingFile {
                path: full.clone(),
                kind: crate::ocr::FileKind::Image,
                part: Some(part),
            }
        };
        pending.push(file);
        Ok(format!(
            "Attached {} ({} file{} waiting)",
            full.file_name().and_then(|n| n.to_str()).unwrap_or("image"),
            pending.len(),
            if pending.len() == 1 { "" } else { "s" }
        ))
    }

    /// How many pictures and PDFs wait for the next message.
    pub fn pending_image_count(&self) -> usize {
        self.pending_images.lock().unwrap().len()
    }
}

fn plural(n: u32) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// A checker's reason for a notice, or a plain word when it gave none.
fn reason(text: &str) -> String {
    let text = text.trim().trim_end_matches('.');
    if text.is_empty() { "no details given".to_string() } else { crate::messages::clip(text, 240) }
}

fn shell_expand(path: &str) -> String {
    let path = path.trim().trim_matches('"').trim_matches('\'');
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    path.to_string()
}

/// An image file as an OpenAI-style `image_url` content part with a data URL.
pub fn load_image_part(path: &std::path::Path, max_bytes: u64) -> anyhow::Result<Value> {
    use base64::Engine;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => anyhow::bail!("not an image (png, jpg, gif or webp) or a PDF: {}", path.display()),
    };
    let meta = std::fs::metadata(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    if meta.len() > max_bytes {
        anyhow::bail!("{} is {} bytes; the limit is {max_bytes}", path.display(), meta.len());
    }
    let bytes = std::fs::read(path)?;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(serde_json::json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}}))
}

/// An agent that is replaced before anyone sees it (lets `with_parts` build the runtime
/// before its first real agent).
fn placeholder_agent() -> Arc<Agent> {
    use clite_core::{ChatRequest, ChunkFn, NormalizedResponse, Provider, ProviderError, async_trait};
    struct Nothing;
    #[async_trait]
    impl Provider for Nothing {
        fn name(&self) -> &str {
            "none"
        }
        async fn complete(
            &self,
            _r: &ChatRequest,
            _c: ChunkFn<'_>,
            _x: &tokio_util::sync::CancellationToken,
        ) -> Result<NormalizedResponse, ProviderError> {
            Err(ProviderError::Config("no provider".into()))
        }
    }
    struct NoSource;
    impl ProviderSource for NoSource {
        fn build(&self, _route: &clite_providers::Route) -> anyhow::Result<Arc<dyn clite_core::Provider>> {
            anyhow::bail!("no provider")
        }
        fn fallbacks(&self) -> Vec<clite_providers::Route> {
            Vec::new()
        }
    }
    let setup = AgentSetup {
        paths: Paths::at(std::env::temp_dir()),
        config: Arc::new(Config::default()),
        platform: "none".into(),
        cwd: PathBuf::from("."),
        approver: Arc::new(clite_core::approval::DenyAll),
        source: Arc::new(NoSource),
        store: None,
        memory: None,
        tools: Vec::new(),
        agent_tools: false,
        max_turns: None,
        profile_name: String::new(),
    };
    let route = clite_providers::Route {
        provider: "none".into(),
        model: String::new(),
        base_url: String::new(),
        api_mode: "mock".into(),
    };
    Agent::new(setup, Some("placeholder".into()), route, Arc::new(Nothing))
}

/// What `/mode bypass` and `/yolo` answer: bypass is a start flag only.
pub const BYPASS_NEEDS_FLAG: &str = "Bypass (nothing asked) can only be turned on at start: run clite-rust \
with --dangerously-skip-approvals. Use Shift+Tab or /mode to switch between normal, accept-edits, plan \
and auto.";

/// The mode a runtime starts in: the flags first, then `approvals.mode` (old names map on; `off`
/// no longer turns approvals off).
fn start_mode(options: &RuntimeOptions, config: &Config) -> ModeCell {
    if options.yolo {
        return ModeCell::new(PermissionMode::Bypass, true);
    }
    let mode = options.mode.unwrap_or_else(|| {
        let setting = config.get_str("approvals.mode");
        let setting = setting.trim();
        if matches!(setting.to_ascii_lowercase().as_str(), "off" | "yolo" | "false" | "bypass") {
            tracing::warn!(
                "approvals.mode: {setting} no longer turns approvals off; starting in normal mode. \
                 Bypass needs the --dangerously-skip-approvals flag."
            );
        }
        PermissionMode::from_setting(setting)
    });
    ModeCell::new(mode, false)
}

/// The providers other than `current` that can be used now, with their models: those added in
/// config.yaml (with their key, if they take one) and the bundled ones whose key is set.
pub(crate) fn other_ready_providers(
    paths: &Paths,
    config: &Config,
    current: &str,
) -> Vec<(String, Vec<String>)> {
    clite_providers::list_profiles(config)
        .into_iter()
        .filter(|p| p.name != current && p.api_mode != clite_providers::API_MODE_MOCK)
        .filter(|p| (p.from_config || !p.auth_none) && p.is_configured(paths))
        .map(|p| {
            let models = crate::deps::list_models(paths, config, &p.name);
            (p.name, models)
        })
        .filter(|(_, models)| !models.is_empty())
        .collect()
}

/// One provider's models in the `/model` picker ([`Runtime::model_groups`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelGroup {
    pub name: String,
    pub display_name: String,
    pub models: Vec<String>,
}

/// See [`Runtime::mode_hint`].
pub fn mode_hint(config: &Config, mode: PermissionMode) -> Option<String> {
    if mode != PermissionMode::Auto {
        return None;
    }
    let all = |key: &str| config.get_str(key).trim().eq_ignore_ascii_case("all");
    let keys: Vec<&str> = ["approvals.ask", "approvals.edits"].into_iter().filter(|k| all(k)).collect();
    if keys.is_empty() {
        return None;
    }
    Some(format!(
        "config.yaml sets {} to all, so auto mode still asks about every change, not only destructive ones. \
         Remove it to ask only about destructive actions.",
        keys.join(" and ")
    ))
}
