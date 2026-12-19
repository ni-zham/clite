//! The policy layer between chat platforms and the agent (port of `runner.py` and
//! `questions.py`). For every inbound message, in this order:
//!
//! 1. authorization: the platform's `allowed_users`, `gateway.allow_all_users`, paired users;
//!    an unknown user in a direct chat is offered a pairing code, anywhere else ignored;
//! 2. the message is routed to its session (see [`build_session_key`]);
//! 3. if that session waits for an answer (an approval or a question), the message is it;
//! 4. a slash command runs; anything else becomes the next turn, under the busy policy.
//!
//! Each session handles its messages in order on a task of its own, and runs its turns on
//! another, so a long turn in one chat never holds up another chat, and an approval can be
//! answered while the turn that asked waits.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{Local, TimeZone, Timelike};
use clite_agent::messages::STEER_PREFIX;
use clite_agent::{Runtime, SlashAction};
use clite_core::messaging::{MessageGateway, SessionOrigin};
use clite_core::{
    AgentEvent, ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice, Config, EventSink, Paths,
    StatusKind,
};
use clite_rpc::hub::{RuntimeFactory, SessionSpec};
use serde_json::Value;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::controls::{
    APPROVAL_PREFIX, CLARIFY_PREFIX, MODEL_PICKER_PREFIX, REASONING_PICKER_PREFIX, approval_keyboard,
    clarify_keyboard, clarify_pick, clarify_text, copy_keyboard, is_operator_callback,
};
use crate::event::{CallbackEvent, ChatType, Inbound, Keyboard, MessageEvent, SessionSource};
use crate::live::{
    DEFAULT_MIN_EDIT_INTERVAL, DEFAULT_MIN_FIRST_SHOW, Progress, Stream, start_typing, tool_line,
    tool_message,
};
use crate::platform::{Inbox, Platform, SendOptions};
use crate::split::split_message;
use crate::store::{HomeChannels, PairingStore, SessionMap, build_session_key};

/// Approval words a chat may answer with.
fn approval_word(word: &str) -> Option<ApprovalChoice> {
    match word {
        "approve" | "yes" | "y" | "ok" | "once" => Some(ApprovalChoice::Once),
        "session" => Some(ApprovalChoice::Session),
        "always" => Some(ApprovalChoice::Always),
        "deny" | "no" | "n" => Some(ApprovalChoice::Deny),
        _ => None,
    }
}

/// The approval choice a message names, if it names one (`/approve session`, `yes.`, ...).
pub fn parse_approval(text: &str) -> Option<ApprovalChoice> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.trim_start_matches('/').split_whitespace().collect();
    let word = match words.as_slice() {
        ["approve", second, ..] => *second,
        [first, ..] => *first,
        [] => "",
    };
    approval_word(word.trim_end_matches(['.', ',', ';', ':', '!', '?']))
}

/// What a line that arrives during a turn does (`display.busy_input_mode`, `queue` unless
/// another mode is chosen).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyMode {
    Interrupt,
    Queue,
    Steer,
    Reject,
}

impl BusyMode {
    pub fn from_config(config: &Config) -> Self {
        match config.get_str("display.busy_input_mode").trim().to_ascii_lowercase().as_str() {
            "queue" => BusyMode::Queue,
            "steer" => BusyMode::Steer,
            "reject" => BusyMode::Reject,
            "interrupt" => BusyMode::Interrupt,
            _ => BusyMode::Queue,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingKind {
    Approval(Vec<ApprovalChoice>),
    Clarify(Vec<ClarifyChoice>),
}

/// A question a turn waits on; the next message from the chat (or a button press) answers it.
struct Pending {
    id: u64,
    kind: PendingKind,
    tx: Option<oneshot::Sender<String>>,
}

/// An approval prompt or a clarify question with buttons, bound to the one pending question
/// that sent it.
#[derive(Debug, Clone)]
struct Prompt {
    session_key: String,
    source: SessionSource,
    pending_id: u64,
    message_id: String,
    /// What the message says, to rewrite it with its buttons kept.
    text: String,
}

/// Where a clarify answer came from, for the line the question is closed with.
fn clarify_closing(question: &str, answer: Option<&str>) -> String {
    match answer {
        Some(a) => format!("{}\n\nAnswer: {}", question.trim(), a.trim()),
        None => format!("{}\n\nNo answer.", question.trim()),
    }
}

#[derive(Debug, Clone)]
struct Turn {
    text: String,
    reply_to: Option<String>,
    images: Vec<PathBuf>,
    /// The turn came from a voice message; whether to answer in voice is a policy.
    voice: bool,
}

/// One conversation: a chat (or a person in a group thread) and the agent serving it.
pub struct GatewaySession {
    pub key: String,
    pub source: SessionSource,
    runtime: RwLock<Arc<Runtime>>,
    pending: Mutex<Option<Pending>>,
    queue: Mutex<VecDeque<Turn>>,
    /// The text of the turn running now, for the answer to a message queued behind it.
    current: Mutex<String>,
    running: AtomicBool,
    wake: Notify,
    messages: mpsc::UnboundedSender<MessageEvent>,
    last_used: Mutex<Instant>,
    closed: CancellationToken,
}

impl GatewaySession {
    pub fn runtime(&self) -> Arc<Runtime> {
        self.runtime.read().unwrap().clone()
    }
    /// A turn is running or waiting.
    pub fn busy(&self) -> bool {
        self.running.load(Ordering::SeqCst)
            || !self.queue.lock().unwrap().is_empty()
            || self.runtime().is_busy()
    }
    fn has_pending(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }
}

/// Asks a chat on behalf of a turn.
struct GatewayApprover {
    runner: Weak<Runner>,
    key: String,
}

#[async_trait]
impl Approver for GatewayApprover {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        match self.runner.upgrade() {
            Some(runner) => runner.ask_approval(&self.key, request).await,
            None => ApprovalChoice::Deny,
        }
    }
    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        self.runner.upgrade()?.ask_clarify(&self.key, question, choices).await
    }
}

/// What the gateway needs from outside: how to build an agent, and where the home is.
pub struct RunnerOptions {
    pub paths: Paths,
    pub factory: Arc<dyn RuntimeFactory>,
}

pub struct Runner {
    me: Weak<Runner>,
    pub paths: Paths,
    factory: Arc<dyn RuntimeFactory>,
    config: RwLock<Config>,
    adapters: RwLock<BTreeMap<String, Arc<dyn Platform>>>,
    sessions: tokio::sync::Mutex<HashMap<String, Arc<GatewaySession>>>,
    pub session_map: SessionMap,
    pub home_channels: HomeChannels,
    pub pairing: PairingStore,
    prompts: Mutex<HashMap<String, Prompt>>,
    /// The open `/model` and `/reasoning` pickers (see [`crate::pickers`]).
    pub(crate) pickers: crate::pickers::Pickers,
    next_pending: AtomicU64,
    accepting: AtomicBool,
    running: AtomicBool,
    inbox: Inbox,
    inbox_rx: Mutex<Option<mpsc::UnboundedReceiver<Inbound>>>,
    /// Signalled by `/restart`: whoever runs the gateway restarts it.
    pub restart: Notify,
    stopped: CancellationToken,
}

/// Who answered, for the audit log: `name (platform:user id)`.
fn operator_name(source: &SessionSource) -> String {
    let who =
        [&source.user_name, &source.user_id].into_iter().find(|s| !s.is_empty()).map_or("operator", |s| s);
    if source.user_id.is_empty() {
        format!("{who} ({})", source.platform)
    } else {
        format!("{who} ({}:{})", source.platform, source.user_id)
    }
}

/// `/diam [duration]`: C-lite starts no conversation for that long, or until `/bicara`.
fn silence_initiative(paths: &Paths, args: &str, now: f64) -> String {
    let state = clite_cron::initiative::InitiativeState::for_home(paths);
    if args.trim().is_empty() {
        state.silence(None);
        return "Oke, aku tidak akan memulai percakapan sampai kamu kirim /bicara.".into();
    }
    match clite_cron::initiative::parse_duration(args).filter(|s| *s > 0.0) {
        None => "Durasinya tidak terbaca. Contoh: /diam 30m, /diam 3h, /diam 2d.".into(),
        Some(seconds) => {
            let until = now + seconds;
            state.silence(Some(until));
            let when = chrono::DateTime::from_timestamp(until as i64, 0)
                .unwrap_or_default()
                .with_timezone(&chrono::Local)
                .format("%d %b %H:%M");
            format!("Oke, aku diam sampai {when}.")
        }
    }
}

fn now_seconds() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

impl Runner {
    pub fn new(options: RunnerOptions) -> Arc<Runner> {
        let config = options.factory.config();
        let home = options.paths.home.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new_cyclic(|me| Runner {
            me: me.clone(),
            paths: options.paths,
            factory: options.factory,
            config: RwLock::new(config),
            adapters: RwLock::new(BTreeMap::new()),
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            session_map: SessionMap::new(&home),
            home_channels: HomeChannels::new(&home),
            pairing: PairingStore::new(&home),
            prompts: Mutex::new(HashMap::new()),
            pickers: crate::pickers::Pickers::default(),
            next_pending: AtomicU64::new(1),
            accepting: AtomicBool::new(true),
            running: AtomicBool::new(false),
            inbox: tx,
            inbox_rx: Mutex::new(Some(rx)),
            restart: Notify::new(),
            stopped: CancellationToken::new(),
        })
    }

    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }
    /// Read the config again (a change made with `config set` shows on the next message).
    pub fn reload_config(&self) {
        *self.config.write().unwrap() = self.factory.config();
    }
    pub fn adapter(&self, platform: &str) -> Option<Arc<dyn Platform>> {
        self.adapters.read().unwrap().get(platform).cloned()
    }
    pub fn platforms(&self) -> Vec<String> {
        self.adapters.read().unwrap().keys().cloned().collect()
    }
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    // ── lifecycle ────────────────────────────────────────────────────────────────────────

    /// Connect one adapter. A failure is reported and leaves the other platforms running.
    pub async fn add_platform(&self, adapter: Arc<dyn Platform>) -> anyhow::Result<()> {
        let name = adapter.name().to_string();
        adapter.clone().connect(self.inbox.clone()).await?;
        self.adapters.write().unwrap().insert(name, adapter);
        Ok(())
    }

    /// Start handling what the adapters receive, and offer `send_message`/`send_file`.
    pub fn start(&self) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.accepting.store(true, Ordering::SeqCst);
        if let Some(me) = self.me.upgrade() {
            clite_core::messaging::set_active(Some(me.clone() as Arc<dyn MessageGateway>));
            if let Some(mut rx) = self.inbox_rx.lock().unwrap().take() {
                let stopped = self.stopped.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = stopped.cancelled() => return,
                            item = rx.recv() => match item {
                                Some(inbound) => me.handle(inbound).await,
                                None => return,
                            }
                        }
                    }
                });
            }
        }
    }

    /// Stop taking new messages while running turns finish.
    pub fn begin_drain(&self) {
        self.accepting.store(false, Ordering::SeqCst);
    }

    pub async fn has_active_turns(&self) -> bool {
        self.sessions.lock().await.values().any(|s| s.busy())
    }

    /// Tell chats whose turns outlived the shutdown deadline.
    pub async fn notify_interrupted(&self) {
        let busy: Vec<SessionSource> =
            self.sessions.lock().await.values().filter(|s| s.busy()).map(|s| s.source.clone()).collect();
        for source in busy {
            self.reply(&source, "The gateway is stopping; this turn was interrupted.", None, None).await;
        }
    }

    pub async fn stop(&self) {
        self.accepting.store(false, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        clite_core::messaging::set_active(None);
        self.stopped.cancel();
        let sessions: Vec<Arc<GatewaySession>> = self.sessions.lock().await.drain().map(|(_, s)| s).collect();
        for session in sessions {
            self.close_session(&session);
        }
        let adapters: Vec<Arc<dyn Platform>> =
            std::mem::take(&mut *self.adapters.write().unwrap()).into_values().collect();
        for adapter in adapters {
            adapter.disconnect().await;
        }
    }

    fn close_session(&self, session: &GatewaySession) {
        if let Some(mut pending) = session.pending.lock().unwrap().take()
            && let Some(tx) = pending.tx.take()
        {
            let _ = tx.send(String::new());
        }
        session.queue.lock().unwrap().clear();
        session.runtime().interrupt();
        session.closed.cancel();
        clite_core::messaging::clear_origin(&session.runtime().session_id());
        crate::media::cleanup_media(&self.paths, &session.key); // the files belong to this conversation only
    }

    // ── sending ──────────────────────────────────────────────────────────────────────────

    /// Send `text` to `source`, split at the platform's limit; buttons go on the first chunk.
    /// Returns the id of the first message, or `None` when nothing could be sent.
    pub async fn reply(
        &self,
        source: &SessionSource,
        text: &str,
        reply_to: Option<String>,
        buttons: Option<Keyboard>,
    ) -> Option<String> {
        let adapter = self.adapter(&source.platform)?;
        if text.trim().is_empty() {
            return Some(String::new());
        }
        let measure = |t: &str| adapter.measure(t);
        let mut first = None;
        for (index, chunk) in
            split_message(text, adapter.max_message_length(), &measure).into_iter().enumerate()
        {
            let options = SendOptions {
                reply_to: if index == 0 { reply_to.clone() } else { None },
                thread_id: source.thread_id.clone(),
                buttons: if index == 0 { buttons.clone() } else { None },
            };
            let sent = adapter.send(&source.chat_id, &chunk, options).await;
            if !sent.success {
                tracing::warn!(
                    "send to {}:{} failed: {}",
                    source.platform,
                    source.chat_id,
                    sent.error.unwrap_or_default()
                );
                return first;
            }
            first = first.or(Some(sent.message_id.unwrap_or_default()));
        }
        first
    }

    /// The chats the agent may send to: its own, each home channel, and `gateway.send_targets`.
    fn allowed_targets(&self, origin: Option<&Value>) -> Vec<String> {
        let config = self.config();
        let mut allowed = Vec::new();
        if let Some(origin) = origin {
            let platform = origin.get("platform").and_then(Value::as_str).unwrap_or("");
            let chat = origin.get("chat_id").map(crate::store::value_text).unwrap_or_default();
            if !platform.is_empty() && !chat.is_empty() {
                allowed.push(format!("{platform}:{chat}"));
            }
        }
        for platform in self.platforms() {
            if let Some(home) = self.home_channels.get(&platform, &config) {
                allowed.push(format!("{platform}:{home}"));
            }
        }
        allowed.extend(
            config
                .get_list("gateway.send_targets")
                .into_iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
        );
        allowed
    }

    /// The adapter and chat `target` names, once the agent may send there.
    fn destination(
        &self,
        target: &str,
        origin: Option<&Value>,
    ) -> Result<(Arc<dyn Platform>, String, String), String> {
        let raw = target.trim();
        if raw.is_empty() {
            return Err("a target is required: a platform name or 'platform:chat id'".into());
        }
        let config = self.config();
        let (platform, chat) = match raw.split_once(':') {
            Some((p, c)) => (p.trim().to_string(), c.trim().to_string()),
            None => (raw.to_string(), self.home_channels.get(raw, &config).unwrap_or_default()),
        };
        if platform.is_empty() || chat.is_empty() {
            return Err(format!(
                "target {target:?} has no chat id and no home channel is set; use 'platform:chat id' or run /sethome in that chat first"
            ));
        }
        let Some(adapter) = self.adapter(&platform) else {
            return Err(format!(
                "platform {platform:?} is not connected; connect it in gateway.platforms first"
            ));
        };
        let destination = format!("{platform}:{chat}");
        if !self.allowed_targets(origin).contains(&destination) {
            return Err(format!(
                "destination {destination:?} is not allowed; add it to gateway.send_targets or run /sethome in that chat"
            ));
        }
        Ok((adapter, platform, chat))
    }

    /// Deliver a scheduled job's output: to `origin`, `platform:chat`, or a home channel.
    pub async fn deliver(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
    ) -> Result<(), String> {
        self.deliver_with_buttons(target, origin, label, text, None).await
    }

    /// [`Runner::deliver`] with inline buttons under the message (the autonomous loop's
    /// operator buttons).
    pub async fn deliver_with_buttons(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
        buttons: Option<Keyboard>,
    ) -> Result<(), String> {
        self.deliver_message(target, origin, label, text, buttons).await.map(|_| ())
    }

    /// [`Runner::deliver_with_buttons`] for a suggestion: the message sent is linked to
    /// `feedback_ref`, so a reaction to it in the operator chat is an answer to it.
    pub async fn deliver_with_feedback(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
        buttons: Option<Keyboard>,
        feedback_ref: &str,
    ) -> Result<(), String> {
        let (source, message_id) = self.deliver_message(target, origin, label, text, buttons).await?;
        self.link_feedback(feedback_ref, &source, &message_id);
        Ok(())
    }

    /// A reaction to `message_id` in `source`'s chat is an answer to the suggestion
    /// `feedback_ref` (`clite_cron::feedback`).
    fn link_feedback(&self, feedback_ref: &str, source: &SessionSource, message_id: &str) {
        if feedback_ref.is_empty() || message_id.is_empty() {
            return;
        }
        let home = clite_cron::Autonomy::for_home(&self.paths, &self.config());
        home.feedback.link_message(feedback_ref, &source.platform, &source.chat_id, message_id);
    }

    /// Deliver a job's message; where it went and the id of its first message.
    async fn deliver_message(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
        buttons: Option<Keyboard>,
    ) -> Result<(SessionSource, String), String> {
        let config = self.config();
        let (platform, chat, thread) = if target == "origin" {
            let o = origin.cloned().unwrap_or(Value::Null);
            (
                o.get("platform").and_then(Value::as_str).unwrap_or("").to_string(),
                o.get("chat_id").map(crate::store::value_text).unwrap_or_default(),
                o.get("thread_id").and_then(Value::as_str).map(str::to_string),
            )
        } else if let Some((p, c)) = target.split_once(':') {
            (p.to_string(), c.to_string(), None)
        } else {
            let p = target.trim().to_string();
            let Some(home) = self.home_channels.get(&p, &config) else {
                return Err(format!("no home channel configured for {p:?}; run /sethome in the chat first"));
            };
            (p, home, None)
        };
        if platform.is_empty() || chat.is_empty() || self.adapter(&platform).is_none() {
            return Err(format!(
                "cannot deliver to {target:?}: the platform is not connected or the chat is unknown"
            ));
        }
        let source = SessionSource {
            platform: platform.clone(),
            chat_id: chat.clone(),
            thread_id: thread,
            ..SessionSource::default()
        };
        match self.reply(&source, &format!("[{label}]\n{text}"), None, buttons).await {
            Some(message_id) => Ok((source, message_id)),
            None => Err(format!("the message to {platform}:{chat} could not be sent")),
        }
    }

    // ── conversations C-lite starts ──────────────────────────────────────────────────────

    /// Where the operator talks to the agent: `autonomy.escalate_to` (`platform:chat` or a
    /// platform's home channel; empty or `cli` means the first connected platform's home
    /// channel), reusing that chat's stored source when there is one.
    pub fn operator_source(&self) -> Option<SessionSource> {
        let config = self.config();
        let target = config.get_str("autonomy.escalate_to").trim().to_string();
        let (mut platform, mut chat_id) = match target.split_once(':') {
            Some((p, c)) => (p.trim().to_string(), c.trim().to_string()),
            None => (target.clone(), String::new()),
        };
        if platform.is_empty() || platform == "cli" {
            platform = self.platforms().into_iter().next().unwrap_or_default();
            chat_id.clear();
        }
        if chat_id.is_empty() {
            chat_id = self.home_channels.get(&platform, &config).unwrap_or_default();
        }
        if platform.is_empty() || chat_id.is_empty() {
            return None;
        }
        for entry in self.session_map.entries() {
            let Some(stored) = entry.get("source") else { continue };
            if stored.get("platform").and_then(Value::as_str) == Some(platform.as_str())
                && stored.get("chat_id").map(crate::store::value_text).as_deref() == Some(chat_id.as_str())
                && let Ok(source) = serde_json::from_value::<SessionSource>(stored.clone())
            {
                return Some(source);
            }
        }
        let direct = !chat_id.starts_with('-'); // Telegram groups have negative ids
        Some(SessionSource {
            platform,
            user_id: if direct { chat_id.clone() } else { String::new() },
            chat_type: if direct { ChatType::Dm } else { ChatType::Group },
            chat_id,
            ..SessionSource::default()
        })
    }

    /// Start a conversation in the operator's chat (port of `runner.py` `post_initiative`):
    /// the message joins that chat's session as the assistant's, so the user's reply
    /// continues from it. `false` when there is no operator chat, its platform is not
    /// connected, a turn is running there, or it could not be sent. With `feedback_ref` the
    /// message offers "never suggest this again" and is linked for reactions.
    pub async fn post_initiative(&self, text: &str, feedback_ref: &str) -> bool {
        let Some(source) = self.operator_source() else { return false };
        if self.adapter(&source.platform).is_none() {
            return false;
        }
        let session = match self.session_for(&source).await {
            Ok(session) => session,
            Err(e) => {
                tracing::warn!("the operator's conversation could not start: {e:#}");
                return false;
            }
        };
        if session.busy() || session.has_pending() {
            return false;
        }
        // Added under the agent's turn flag: a check for "busy" alone leaves a gap in which the
        // user's message starts a turn, and the question would land in the middle of it.
        let agent = session.runtime().agent();
        if !agent.append_between_turns(clite_core::Message::assistant(text)) {
            return false;
        }
        let buttons = (!feedback_ref.is_empty()).then(|| {
            crate::controls::keyboard_from_json(&serde_json::json!([clite_cron::feedback::never_button(
                feedback_ref
            )]))
        });
        let Some(message_id) = self.reply(&session.source, text, None, buttons).await else {
            // Never arrived: take it out of the transcript, and do not count it as asked.
            agent.retract_last_assistant(text);
            return false;
        };
        self.link_feedback(feedback_ref, &session.source, &message_id);
        true
    }

    // ── authorization ────────────────────────────────────────────────────────────────────

    /// Whether `source` is the chat the autonomous loop talks to (`autonomy.escalate_to`; a
    /// bare platform means that platform's home channel, and any chat when none is set).
    pub fn is_operator_chat(&self, source: &SessionSource) -> bool {
        let config = self.config();
        let target = config.get_str("autonomy.escalate_to");
        let (platform, chat_id) = target.split_once(':').unwrap_or((target.as_str(), ""));
        if chat_id.is_empty() {
            let platform = if platform.is_empty() { source.platform.as_str() } else { platform };
            return self.home_channels.get(platform, &config).is_none_or(|home| home == source.chat_id);
        }
        platform == source.platform && chat_id == source.chat_id
    }

    pub fn is_authorized(&self, source: &SessionSource) -> bool {
        if let Some(adapter) = self.adapter(&source.platform)
            && !source.user_id.is_empty()
            && adapter.allowed_users().contains(&source.user_id)
        {
            return true;
        }
        if self.config().get_bool("gateway.allow_all_users", false) {
            return true;
        }
        self.pairing.is_approved(&source.platform, &source.user_id)
    }

    async fn handle_unauthorized(&self, source: &SessionSource) {
        if source.chat_type != ChatType::Dm {
            return; // never answer strangers in a group
        }
        let Some(code) =
            self.pairing.request_code(&source.platform, &source.user_id, &source.user_name, None)
        else {
            return; // rate limited: stay silent rather than become a spam relay
        };
        let text = format!(
            "I do not know you yet. Ask the owner of this agent to approve you with:\n\nclite-rust gateway pair approve {} {code}\n\nThe code is valid for one hour.",
            source.platform
        );
        self.reply(source, &text, None, None).await;
    }

    // ── sessions ─────────────────────────────────────────────────────────────────────────

    fn should_reset(&self, entry: Option<&Value>, now: f64) -> bool {
        let Some(last) =
            entry.and_then(|e| e.get("last_activity")).and_then(Value::as_f64).filter(|l| *l > 0.0)
        else {
            return false;
        };
        let config = self.config();
        match config.get_str("gateway.session_reset.mode").to_ascii_lowercase().as_str() {
            "idle" => {
                let minutes = config.get_f64("gateway.session_reset.idle_minutes").unwrap_or(120.0);
                now - last >= minutes * 60.0
            }
            "daily" => {
                let hour = config.get_u64("gateway.session_reset.daily_hour").unwrap_or(4).min(23) as u32;
                daily_reset_due(last, now, hour)
            }
            _ => false,
        }
    }

    async fn evict_idle(&self, sessions: &mut HashMap<String, Arc<GatewaySession>>) {
        let ttl = self.config().get_f64("gateway.agent_cache_ttl_seconds").unwrap_or(3600.0);
        if ttl <= 0.0 {
            return;
        }
        let stale: Vec<String> = sessions
            .iter()
            .filter(|(_, s)| {
                s.last_used.lock().unwrap().elapsed().as_secs_f64() > ttl && !s.busy() && !s.has_pending()
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale {
            // The conversation is not lost: the next message resumes it from the database.
            if let Some(session) = sessions.remove(&key) {
                self.close_session(&session);
            }
        }
    }

    fn register_origin(&self, session: &GatewaySession) {
        let media = crate::media::media_dir(&self.paths, &session.key);
        clite_core::messaging::set_origin(
            &session.runtime().session_id(),
            SessionOrigin {
                origin: session.source.to_value(),
                session_key: session.key.clone(),
                media_dir: Some(media),
            },
        );
    }

    /// The session a message from `source` belongs to, resumed or started as needed.
    pub async fn session_for(&self, source: &SessionSource) -> anyhow::Result<Arc<GatewaySession>> {
        let config = self.config();
        let key = build_session_key(source, config.get_bool("gateway.group_sessions_per_user", true));
        let now = now_seconds();
        let mut sessions = self.sessions.lock().await;
        self.evict_idle(&mut sessions).await;
        let entry = self.session_map.entry(&key);
        if self.should_reset(entry.as_ref(), now) {
            if let Some(old) = sessions.remove(&key) {
                self.close_session(&old);
            }
            self.session_map.reset(&key);
            self.reply(
                source,
                "[Starting a new conversation per session reset policy. Use /resume to return to the previous session.]",
                None,
                None,
            )
            .await;
        }
        if let Some(session) = sessions.get(&key) {
            *session.last_used.lock().unwrap() = Instant::now();
            self.session_map.touch(&key, Some(now));
            return Ok(session.clone());
        }
        let resume = self.session_map.get(&key).filter(|id| {
            clite_state::SessionDb::open(&self.paths.state_db())
                .ok()
                .and_then(|db| db.session_exists(id).ok())
                .unwrap_or(false)
        });
        let spec = SessionSpec { platform: source.platform.clone(), resume, ..SessionSpec::default() };
        let approver = Arc::new(GatewayApprover { runner: self.me.clone(), key: key.clone() });
        let runtime = self.factory.create(&spec, approver).await?;
        let (tx, rx) = mpsc::unbounded_channel();
        let session = Arc::new(GatewaySession {
            key: key.clone(),
            source: source.clone(),
            runtime: RwLock::new(runtime.clone()),
            pending: Mutex::new(None),
            queue: Mutex::new(VecDeque::new()),
            current: Mutex::new(String::new()),
            running: AtomicBool::new(false),
            wake: Notify::new(),
            messages: tx,
            last_used: Mutex::new(Instant::now()),
            closed: CancellationToken::new(),
        });
        sessions.insert(key.clone(), session.clone());
        drop(sessions);
        self.session_map.set(&key, &runtime.session_id(), source, Some(now));
        self.register_origin(&session);
        if let Some(me) = self.me.upgrade() {
            tokio::spawn(me.clone().session_messages(session.clone(), rx));
            tokio::spawn(me.turn_worker(session.clone()));
        }
        Ok(session)
    }

    // ── dispatch ─────────────────────────────────────────────────────────────────────────

    async fn handle(self: &Arc<Self>, inbound: Inbound) {
        match inbound {
            Inbound::Message(event) => self.dispatch(event).await,
            Inbound::Callback(event) => self.handle_callback(event).await,
            Inbound::Stop { source } => {
                let key = build_session_key(
                    &source,
                    self.config().get_bool("gateway.group_sessions_per_user", true),
                );
                if let Some(session) = self.sessions.lock().await.get(&key) {
                    session.runtime().interrupt();
                }
            }
            Inbound::Reaction { source, message_id, emojis } => {
                self.handle_reaction(&source, &message_id, &emojis);
            }
        }
    }

    /// A reaction in the operator chat on one of C-lite's own suggestions: a thumbs up or down
    /// tells it whether more like that is wanted. Anyone else's reaction is ignored.
    pub fn handle_reaction(
        &self,
        source: &SessionSource,
        message_id: &str,
        emojis: &[String],
    ) -> Option<&'static str> {
        if !self.is_authorized(source) || !self.is_operator_chat(source) {
            return None;
        }
        let config = self.config();
        let autonomy = clite_cron::Autonomy::for_home(&self.paths, &config);
        let emojis: Vec<&str> = emojis.iter().map(String::as_str).collect();
        let now = now_seconds();
        autonomy.feedback.react(
            &source.platform,
            &source.chat_id,
            message_id,
            &emojis,
            &operator_name(source),
            now,
        )
    }

    /// The message text after plugins had their say (`pre_gateway_dispatch`): `None` when one
    /// dropped it (`{"action": "skip"}`), the new text when one rewrote it
    /// (`{"action": "rewrite", "text": ...}`).
    async fn apply_dispatch_hooks(&self, event: &MessageEvent) -> Option<String> {
        let mut text = event.text.trim().to_string();
        let home = &self.paths.home;
        if !clite_core::hooks::has_hook(home, "pre_gateway_dispatch") {
            return Some(text);
        }
        let described = serde_json::json!({
            "text": event.text,
            "source": event.source,
            "message_id": event.message_id,
            "reply_to": event.reply_to,
            "attachments": event.attachments,
        });
        let call = clite_core::hooks::hook_args([("event", described)]);
        for directive in clite_core::hooks::invoke_hook_async(home, "pre_gateway_dispatch", call).await {
            match directive.get("action").and_then(Value::as_str) {
                Some("skip") => return None,
                Some("rewrite") => {
                    text = directive.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                }
                _ => {}
            }
        }
        Some(text)
    }

    /// Handle one inbound message: authorize it, then hand it to its session in order.
    pub async fn dispatch(self: &Arc<Self>, event: MessageEvent) {
        if !self.accepting.load(Ordering::SeqCst) {
            return;
        }
        let Some(text) = self.apply_dispatch_hooks(&event).await else { return };
        if text.is_empty() && event.attachments.is_empty() {
            return;
        }
        if !self.is_authorized(&event.source) {
            self.handle_unauthorized(&event.source).await;
            return;
        }
        // The operator answering an approval request, a proposal or an escalated task
        // ("ya a1b2c3", "ya <task id>", "#<task id> <answer>"), in the operator chat only.
        // Matched only against requests that exist; anything else is an ordinary message.
        if self.is_operator_chat(&event.source) {
            let now = now_seconds();
            clite_cron::initiative::InitiativeState::for_home(&self.paths).note_user_message(now);
            let home = clite_cron::Autonomy::for_home(&self.paths, &self.config());
            if let Some(answered) = home.handle_operator_message(&text, &operator_name(&event.source), now) {
                self.reply(&event.source, &answered, None, None).await;
                return;
            }
        }
        match self.session_for(&event.source).await {
            Ok(session) => {
                let _ = session.messages.send(MessageEvent { text, ..event });
            }
            Err(e) => {
                tracing::error!("gateway session could not start: {e:#}");
                self.reply(&event.source, &format!("Error: {e:#}"), None, None).await;
            }
        }
    }

    /// A session's messages, one at a time and in order.
    async fn session_messages(
        self: Arc<Self>,
        session: Arc<GatewaySession>,
        mut rx: mpsc::UnboundedReceiver<MessageEvent>,
    ) {
        loop {
            let event = tokio::select! {
                _ = session.closed.cancelled() => return,
                event = rx.recv() => match event { Some(e) => e, None => return },
            };
            self.handle_session_message(&session, event).await;
        }
    }

    async fn handle_session_message(&self, session: &Arc<GatewaySession>, event: MessageEvent) {
        let text = event.text.clone();
        if session.has_pending() && self.answer_pending(session, &text).await {
            return;
        }
        let reply_to =
            event.reply_to.clone().or_else(|| Some(event.message_id.clone()).filter(|m| !m.is_empty()));
        let (name, _args) = clite_agent::slash::split_command(&text);
        let mut text = text;
        if !name.is_empty() {
            match self.run_command(session, &event, &text, reply_to.clone()).await {
                Some(submitted) => text = submitted,
                None => return,
            }
        }
        let (images, notes, transcript) = crate::media::collect_attachments(self, session, &event).await;
        if !transcript.is_empty() {
            text = if text.is_empty() { transcript.clone() } else { format!("{text}\n\n{transcript}") };
        }
        if !notes.is_empty() {
            text = if text.is_empty() { notes } else { format!("{text}\n\n{notes}") };
        }
        if text.trim().is_empty() && images.is_empty() {
            return;
        }
        self.submit(session, Turn { text, reply_to, images, voice: !transcript.is_empty() }).await;
    }

    /// Run a slash command. Returns the text to run as a turn, or `None` when it was answered.
    async fn run_command(
        &self,
        session: &Arc<GatewaySession>,
        event: &MessageEvent,
        text: &str,
        reply_to: Option<String>,
    ) -> Option<String> {
        let (name, args) = clite_agent::slash::split_command(text);
        let source = &event.source;
        match name.as_str() {
            "approve" | "deny" => {
                self.reply(source, "Nothing is waiting for approval.", reply_to, None).await;
                return None;
            }
            "sethome" => {
                self.home_channels.set(&source.platform, &source.chat_id);
                self.reply(
                    source,
                    &format!("Set this chat as the home channel for {}.", source.platform),
                    reply_to,
                    None,
                )
                .await;
                return None;
            }
            "restart" => {
                self.reply(source, "Restarting gateway…", reply_to, None).await;
                self.restart.notify_waiters();
                return None;
            }
            "diam" | "quiet" => {
                self.reply(source, &silence_initiative(&self.paths, &args, now_seconds()), reply_to, None)
                    .await;
                return None;
            }
            "bicara" | "talk" => {
                clite_cron::initiative::InitiativeState::for_home(&self.paths).resume();
                let text =
                    "Oke, aku boleh memulai percakapan lagi (paling banyak sesuai initiative.max_per_day).";
                self.reply(source, text, reply_to, None).await;
                return None;
            }
            _ => {}
        }
        let info = clite_agent::slash::resolve(&name);
        let runtime = session.runtime();
        if session.busy() {
            if info.is_some_and(|i| i.name == "new") {
                session.queue.lock().unwrap().clear();
                runtime.interrupt();
                self.reply(source, "Stopping running turn and resetting session…", None, None).await;
                // Wait for the turn to let go before the session is replaced.
                for _ in 0..100 {
                    if !session.busy() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            } else if !info.is_some_and(|i| i.busy_allowed) {
                self.reply(
                    source,
                    &format!("/{name} has to wait: I am still working. Send /stop to interrupt."),
                    reply_to,
                    None,
                )
                .await;
                return None;
            }
        }
        // An argument-less /model or /reasoning gets buttons where the platform shows them.
        if args.trim().is_empty() && !session.busy() {
            let offered = match info.map(|i| i.name) {
                Some("model") => self.offer_model_picker(session).await,
                Some("reasoning") => self.offer_reasoning_picker(session).await,
                _ => false,
            };
            if offered {
                return None;
            }
        }
        let before = runtime.session_id();
        let result = runtime.slash(text).await;
        let after = runtime.session_id();
        if before != after {
            clite_core::messaging::clear_origin(&before);
            self.session_map.set(&session.key, &after, source, None);
            self.register_origin(session);
        }
        match result.action {
            Some(SlashAction::Submit(submitted)) => return Some(submitted),
            Some(SlashAction::Queue(queued)) => {
                self.submit_with(
                    session,
                    Turn { text: queued, reply_to: None, images: Vec::new(), voice: false },
                    BusyMode::Queue,
                )
                .await;
            }
            Some(SlashAction::Stop) => {
                session.queue.lock().unwrap().clear();
                runtime.interrupt();
            }
            Some(SlashAction::Quit) => {
                self.reply(
                    source,
                    "There is nothing to quit here; send /new for a fresh conversation.",
                    reply_to,
                    None,
                )
                .await;
                return None;
            }
            _ => {}
        }
        let shown = if result.text.trim().is_empty() { "Done.".to_string() } else { result.text };
        self.reply(source, &shown, reply_to, None).await;
        None
    }

    async fn submit(&self, session: &Arc<GatewaySession>, turn: Turn) {
        let mode = BusyMode::from_config(&self.config());
        self.submit_with(session, turn, mode).await;
    }

    async fn submit_with(&self, session: &Arc<GatewaySession>, turn: Turn, mode: BusyMode) {
        if session.busy() {
            match mode {
                BusyMode::Steer => {
                    session.runtime().agent().queue_note(&format!("{STEER_PREFIX}{}]", turn.text.trim()));
                    return;
                }
                BusyMode::Reject => {
                    self.reply(
                        &session.source,
                        "I am still working on the last message. Send /stop to interrupt.",
                        turn.reply_to,
                        None,
                    )
                    .await;
                    return;
                }
                BusyMode::Queue => {
                    // Say at once that it landed and will be done after the current work.
                    let ack = {
                        let waiting = session.queue.lock().unwrap().len();
                        let current = session.current.lock().unwrap().clone();
                        let settings = clite_core::busy_ack::AckSettings::from_config(&self.config());
                        clite_core::busy_ack::compose(
                            &settings,
                            &current,
                            &turn.text,
                            waiting,
                            clite_core::busy_ack::seed(),
                        )
                    };
                    let reply_to = turn.reply_to.clone();
                    session.queue.lock().unwrap().push_back(turn);
                    session.wake.notify_one();
                    if let Some(ack) = ack {
                        self.reply(&session.source, &ack, reply_to, None).await;
                    }
                    return;
                }
                BusyMode::Interrupt => {
                    session.queue.lock().unwrap().push_back(turn);
                    session.runtime().interrupt();
                }
            }
        } else {
            session.queue.lock().unwrap().push_back(turn);
        }
        session.wake.notify_one();
    }

    /// Runs a session's turns. In interrupt mode the lines that piled up are one thought and
    /// run as one message; in queue mode they run one by one.
    async fn turn_worker(self: Arc<Self>, session: Arc<GatewaySession>) {
        loop {
            let next = {
                let mut queue = session.queue.lock().unwrap();
                if queue.is_empty() {
                    None
                } else {
                    session.running.store(true, Ordering::SeqCst);
                    if BusyMode::from_config(&self.config()) == BusyMode::Interrupt && queue.len() > 1 {
                        let turns: Vec<Turn> = queue.drain(..).collect();
                        let last = turns.last().cloned().unwrap();
                        let voice = turns.iter().any(|t| t.voice);
                        Some(Turn {
                            voice,
                            text: turns.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join("\n\n"),
                            reply_to: last.reply_to,
                            images: turns.into_iter().flat_map(|t| t.images).collect(),
                        })
                    } else {
                        queue.pop_front()
                    }
                }
            };
            match next {
                Some(turn) => {
                    *session.current.lock().unwrap() = turn.text.clone();
                    self.run_turn(&session, turn).await;
                    session.running.store(false, Ordering::SeqCst);
                    *session.last_used.lock().unwrap() = Instant::now();
                }
                None => {
                    tokio::select! {
                        _ = session.closed.cancelled() => return,
                        _ = session.wake.notified() => {}
                    }
                }
            }
        }
    }

    async fn run_turn(&self, session: &Arc<GatewaySession>, turn: Turn) {
        let source = session.source.clone();
        let Some(adapter) = self.adapter(&source.platform) else { return };
        let runtime = session.runtime();
        for image in &turn.images {
            if let Err(e) = runtime.queue_image(&image.to_string_lossy()) {
                self.reply(&source, &format!("[could not attach {}: {e:#}]", image.display()), None, None)
                    .await;
            }
        }
        let config = self.config();
        let typing = start_typing(adapter.clone(), source.chat_id.clone(), source.thread_id.clone());
        let level = runtime.tool_progress();
        let can_edit = adapter.can_edit();
        // A native draft where the platform has one (Telegram private chats), else edits when
        // `streaming` is on.
        let drafting = can_edit && adapter.can_draft(&source.chat_id);
        let streaming = can_edit && adapter.streams_answers();
        let min_interval =
            config.get_f64("display.stream_min_edit_interval").unwrap_or(DEFAULT_MIN_EDIT_INTERVAL);
        let min_first = config
            .get_u64("display.stream_min_first_show")
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_MIN_FIRST_SHOW);

        let (sink, mut events) = EventSink::channel();
        let (done_tx, done_rx) = oneshot::channel::<Option<Stream>>();
        let turn_done = CancellationToken::new();
        let watcher = {
            let turn_done = turn_done.clone();
            let adapter = adapter.clone();
            let source = source.clone();
            let reply_to = turn.reply_to.clone();
            let level = level.clone();
            let this = self.me.clone();
            tokio::spawn(async move {
                let mut progress = Progress::new(adapter.clone(), source.clone());
                let mut stream = if drafting {
                    Some(Stream::drafting(adapter.clone(), source.clone(), reply_to, min_interval, min_first))
                } else {
                    streaming.then(|| {
                        Stream::new(adapter.clone(), source.clone(), reply_to, min_interval, min_first)
                    })
                };
                let mut seen = std::collections::HashSet::new();
                let mut ending = false;
                loop {
                    // Once the turn returned, take what is already queued and stop: a sink
                    // clone kept elsewhere must not hold the answer back.
                    let event = if ending {
                        match events.try_recv() {
                            Ok(event) => event,
                            Err(_) => break,
                        }
                    } else {
                        tokio::select! {
                            biased;
                            event = events.recv() => match event { Some(e) => e, None => break },
                            _ = turn_done.cancelled() => { ending = true; continue; }
                        }
                    };
                    match event {
                        AgentEvent::Delta { text } => {
                            if let Some(s) = stream.as_mut() {
                                s.push(&text).await;
                            }
                        }
                        AgentEvent::ToolStart { name, args, .. } if level == "message" => {
                            if let Some(runner) = this.upgrade() {
                                runner.reply(&source, &tool_message(&name, &args), None, None).await;
                            }
                        }
                        AgentEvent::ToolComplete { name, args, result, seconds, .. } if can_edit => {
                            let show = match level.as_str() {
                                "off" | "message" => false,
                                "new" => seen.insert(name.clone()),
                                _ => true,
                            };
                            if show {
                                progress.note(&tool_line(&name, &args, &result, seconds)).await;
                            }
                        }
                        AgentEvent::Status { kind: StatusKind::Fallback | StatusKind::Compressed, text } => {
                            if let Some(runner) = this.upgrade() {
                                runner.reply(&source, &format!("[{text}]"), None, None).await;
                            }
                        }
                        _ => {}
                    }
                }
                let _ = done_tx.send(stream);
            })
        };
        let result = runtime.run_turn_report(turn.text.clone(), sink).await;
        turn_done.cancel();
        let stream = done_rx.await.ok().flatten();
        let _ = watcher.await;
        match result {
            Err(e) => {
                typing.cancel();
                self.reply(&source, &format!("Something went wrong: {e:#}"), turn.reply_to.clone(), None)
                    .await;
            }
            Ok(report) => {
                if report.interrupted {
                    typing.cancel();
                    if let Some(mut s) = stream {
                        s.finish(None).await;
                    }
                    return; // the user moved on; whatever interrupted this turn runs next
                }
                let answer = match (&report.error, report.final_text.trim().is_empty()) {
                    (Some(error), true) => format!("Something went wrong: {error}"),
                    (_, true) => "(no response)".to_string(),
                    _ => report.final_text.clone(),
                };
                let buttons = copy_keyboard(&answer);
                let first_id = match stream {
                    Some(mut s) => {
                        let id = s.finish(Some(&answer)).await;
                        typing.cancel();
                        if let Some(id) =
                            id.as_ref().filter(|_| !buttons.is_empty() && adapter.can_send_buttons())
                        {
                            adapter.set_buttons(&source.chat_id, id, buttons.clone()).await;
                        }
                        id
                    }
                    None => {
                        let markup = (!buttons.is_empty() && adapter.can_send_buttons()).then_some(buttons);
                        let id = self.reply(&source, &answer, turn.reply_to.clone(), markup).await;
                        typing.cancel();
                        id
                    }
                };
                let _ = first_id;
                if report.error.is_none() {
                    crate::voice::speak_reply(
                        &config,
                        &self.paths,
                        &adapter,
                        &source,
                        &session.key,
                        &report.final_text,
                        turn.voice,
                    )
                    .await;
                }
            }
        }
        typing.cancel();
    }

    // ── questions a turn waits on ────────────────────────────────────────────────────────

    pub(crate) async fn current_session(&self, key: &str) -> Option<Arc<GatewaySession>> {
        self.sessions.lock().await.get(key).cloned()
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs_f64(
            self.config().get_f64("approvals.timeout").filter(|t| *t > 0.0).unwrap_or(300.0),
        )
    }

    async fn wait_answer(&self, session: &GatewaySession, rx: oneshot::Receiver<String>) -> Option<String> {
        tokio::select! {
            answer = rx => answer.ok().filter(|a| !a.is_empty()),
            _ = tokio::time::sleep(self.timeout()) => None,
            _ = session.closed.cancelled() => None,
        }
    }

    fn set_pending(&self, session: &GatewaySession, kind: PendingKind) -> (u64, oneshot::Receiver<String>) {
        let id = self.next_pending.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        *session.pending.lock().unwrap() = Some(Pending { id, kind, tx: Some(tx) });
        (id, rx)
    }

    fn clear_pending(&self, session: &GatewaySession, id: u64) {
        let mut pending = session.pending.lock().unwrap();
        if pending.as_ref().is_some_and(|p| p.id == id) {
            *pending = None;
        }
    }

    /// Ask whether a command may run and wait; silence is a no.
    async fn ask_approval(&self, key: &str, request: ApprovalRequest) -> ApprovalChoice {
        let Some(session) = self.current_session(key).await else { return ApprovalChoice::Deny };
        let offered: Vec<ApprovalChoice> =
            if request.choices.is_empty() { ApprovalChoice::ALL.to_vec() } else { request.choices.clone() };
        let (id, rx) = self.set_pending(&session, PendingKind::Approval(offered.clone()));
        let words: Vec<&str> = offered.iter().map(|c| c.as_str()).collect();
        let source = session.source.clone();
        let body = format!(
            "This command needs your approval ({}):\n\n```\n{}\n```",
            request.description, request.command
        );
        let mut prompt_key = None;
        if let Some(adapter) = self.adapter(&source.platform).filter(|a| a.can_send_buttons()) {
            let pkey = crate::token(8);
            let options = SendOptions {
                reply_to: None,
                thread_id: source.thread_id.clone(),
                buttons: Some(approval_keyboard(&pkey, &words)),
            };
            let sent = adapter
                .send(&source.chat_id, &format!("{body}\n\nChoose an approval option."), options)
                .await;
            if let (true, Some(message_id)) = (sent.success, sent.message_id.clone()) {
                let still = session.pending.lock().unwrap().as_ref().is_some_and(|p| p.id == id);
                if still {
                    self.prompts.lock().unwrap().insert(
                        pkey.clone(),
                        Prompt {
                            session_key: key.to_string(),
                            source: source.clone(),
                            pending_id: id,
                            message_id,
                            text: String::new(),
                        },
                    );
                    prompt_key = Some(pkey);
                } else {
                    adapter
                        .edit_with_buttons(&source.chat_id, &message_id, "Approval: expired.", Vec::new())
                        .await;
                }
            }
        }
        if prompt_key.is_none() {
            let answers = approval_answers(&offered);
            self.reply(&source, &format!("{body}\n\nReply {answers}."), None, None).await;
        }
        let answer = self.wait_answer(&session, rx).await;
        self.clear_pending(&session, id);
        let choice = answer.as_deref().and_then(ApprovalChoice::parse).unwrap_or(ApprovalChoice::Deny);
        // A remembering answer where nothing can be remembered counts as once.
        let choice = if offered.contains(&choice) { choice } else { ApprovalChoice::Once };
        if let Some(pkey) = prompt_key {
            self.close_prompt(
                &pkey,
                &format!("Approval: {}.", if answer.is_some() { choice.as_str() } else { "denied" }),
            )
            .await;
        }
        choice
    }

    /// Ask a question and wait; `None` when no answer comes. Where the platform has buttons the
    /// choices are buttons, with one more for typing an answer of one's own; elsewhere they are
    /// numbered. A typed message answers either way.
    async fn ask_clarify(&self, key: &str, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        let session = self.current_session(key).await?;
        let (id, rx) = self.set_pending(&session, PendingKind::Clarify(choices.clone()));
        let source = session.source.clone();
        let mut prompt_key = None;
        let buttons = (!choices.is_empty()).then(|| self.adapter(&source.platform)).flatten();
        if let Some(adapter) = buttons.filter(|a| a.can_send_buttons()) {
            let pkey = crate::token(8);
            let options = SendOptions {
                reply_to: None,
                thread_id: source.thread_id.clone(),
                buttons: Some(clarify_keyboard(&pkey, &choices, adapter.max_button_label_bytes())),
            };
            let text = clarify_text(&question, &choices, true);
            let sent = adapter.send(&source.chat_id, &text, options).await;
            if let (true, Some(message_id)) = (sent.success, sent.message_id.clone()) {
                let still = session.pending.lock().unwrap().as_ref().is_some_and(|p| p.id == id);
                if still {
                    self.prompts.lock().unwrap().insert(
                        pkey.clone(),
                        Prompt {
                            session_key: key.to_string(),
                            source: source.clone(),
                            pending_id: id,
                            message_id,
                            text,
                        },
                    );
                    prompt_key = Some(pkey);
                } else {
                    adapter
                        .edit_with_buttons(
                            &source.chat_id,
                            &message_id,
                            &clarify_closing(&question, None),
                            Vec::new(),
                        )
                        .await;
                }
            }
        }
        if prompt_key.is_none() {
            self.reply(&source, &clarify_text(&question, &choices, false), None, None).await;
        }
        let answer = self.wait_answer(&session, rx).await;
        self.clear_pending(&session, id);
        if let Some(pkey) = prompt_key {
            self.close_prompt(&pkey, &clarify_closing(&question, answer.as_deref())).await;
        }
        answer
    }

    /// Answer the session's pending question with `text`; `true` when the message was used.
    async fn answer_pending(&self, session: &GatewaySession, text: &str) -> bool {
        let reply = {
            let mut guard = session.pending.lock().unwrap();
            let Some(pending) = guard.as_mut() else { return false };
            match &pending.kind {
                PendingKind::Approval(offered) => match parse_approval(text) {
                    Some(choice) => {
                        if let Some(tx) = pending.tx.take() {
                            let _ = tx.send(choice.as_str().to_string());
                        }
                        None
                    }
                    None => Some(format!("Please answer {}.", approval_answers(offered))),
                },
                PendingKind::Clarify(choices) => {
                    let answer = match ClarifyChoice::pick(choices, text) {
                        Some(c) => c.label.clone(),
                        None => text.to_string(),
                    };
                    if let Some(tx) = pending.tx.take() {
                        let _ = tx.send(answer);
                    }
                    None
                }
            }
        };
        if let Some(reply) = reply {
            self.reply(&session.source, &reply, None, None).await;
        }
        true
    }

    async fn close_prompt(&self, key: &str, text: &str) {
        let Some(prompt) = self.prompts.lock().unwrap().remove(key) else { return };
        if let Some(adapter) = self.adapter(&prompt.source.platform) {
            adapter.edit_with_buttons(&prompt.source.chat_id, &prompt.message_id, text, Vec::new()).await;
        }
    }

    /// A button press: an approval prompt, a picker, or an operator button of the autonomous
    /// loop. Anything else is answered as unsupported.
    async fn handle_callback(&self, event: CallbackEvent) {
        if is_operator_callback(&event.data) {
            self.operator_callback(&event).await;
            return;
        }
        if event.data.starts_with(&format!("{MODEL_PICKER_PREFIX}:")) {
            self.model_picker_callback(&event).await;
            return;
        }
        if event.data.starts_with(&format!("{REASONING_PICKER_PREFIX}:")) {
            self.reasoning_picker_callback(&event).await;
            return;
        }
        if event.data.starts_with(&format!("{CLARIFY_PREFIX}:")) {
            self.clarify_callback(&event).await;
            return;
        }
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        if !event.data.starts_with(&format!("{APPROVAL_PREFIX}:")) {
            adapter.answer_callback(&event.callback_id, "Unsupported action.").await;
            return;
        }
        let parts: Vec<&str> = event.data.splitn(3, ':').collect();
        let choice = parts.get(2).and_then(|c| approval_word(c));
        let (Some(key), Some(choice)) = (parts.get(1), choice) else {
            adapter.answer_callback(&event.callback_id, "Invalid approval selection.").await;
            return;
        };
        if !self.is_authorized(&event.source) {
            adapter.answer_callback(&event.callback_id, "You are not authorized.").await;
            return;
        }
        let prompt = self.prompts.lock().unwrap().get(*key).cloned();
        let session = match &prompt {
            Some(p) => self.current_session(&p.session_key).await,
            None => None,
        };
        let accepted = match (&prompt, &session) {
            (Some(p), Some(s))
                if p.message_id == event.message_id
                    && p.source.platform == event.source.platform
                    && p.source.chat_id == event.source.chat_id
                    && p.source.thread_id == event.source.thread_id
                    && p.source.user_id == event.source.user_id =>
            {
                let mut guard = s.pending.lock().unwrap();
                match guard.as_mut() {
                    Some(pending) if pending.id == p.pending_id => match pending.tx.take() {
                        Some(tx) => tx.send(choice.as_str().to_string()).is_ok(),
                        None => false,
                    },
                    _ => false,
                }
            }
            _ => false,
        };
        if !accepted {
            adapter.answer_callback(&event.callback_id, "This approval has expired.").await;
            return;
        }
        self.close_prompt(key, &format!("Approval: {}.", choice.as_str())).await;
        adapter.answer_callback(&event.callback_id, "Approval recorded.").await;
    }

    /// The prompt `key` names, when `event` is a press on it by the person it asked, with the
    /// question it is bound to still waiting; and that session.
    async fn pressed_prompt(
        &self,
        key: &str,
        event: &CallbackEvent,
    ) -> Option<(Prompt, Arc<GatewaySession>)> {
        let prompt = self.prompts.lock().unwrap().get(key).cloned()?;
        let same = prompt.message_id == event.message_id
            && prompt.source.platform == event.source.platform
            && prompt.source.chat_id == event.source.chat_id
            && prompt.source.thread_id == event.source.thread_id
            && prompt.source.user_id == event.source.user_id;
        if !same {
            return None;
        }
        let session = self.current_session(&prompt.session_key).await?;
        let waiting = session
            .pending
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| p.id == prompt.pending_id && p.tx.is_some());
        waiting.then_some((prompt, session))
    }

    /// A press on a clarify question: a choice answers it; "type my own answer" leaves it
    /// waiting for the person's next message.
    async fn clarify_callback(&self, event: &CallbackEvent) {
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        let parts: Vec<&str> = event.data.splitn(3, ':').collect();
        let (Some(key), Some(word)) = (parts.get(1), parts.get(2)) else {
            adapter.answer_callback(&event.callback_id, "Invalid answer.").await;
            return;
        };
        if !self.is_authorized(&event.source) {
            adapter.answer_callback(&event.callback_id, "You are not authorized.").await;
            return;
        }
        let Some((prompt, session)) = self.pressed_prompt(key, event).await else {
            adapter.answer_callback(&event.callback_id, "This question has expired.").await;
            return;
        };
        let pick = {
            let guard = session.pending.lock().unwrap();
            match guard.as_ref().map(|p| &p.kind) {
                Some(PendingKind::Clarify(choices)) => clarify_pick(word, choices),
                _ => None,
            }
        };
        match pick {
            Some(Some(label)) => {
                let sent = {
                    let mut guard = session.pending.lock().unwrap();
                    match guard.as_mut() {
                        Some(p) if p.id == prompt.pending_id => {
                            p.tx.take().is_some_and(|tx| tx.send(label).is_ok())
                        }
                        _ => false,
                    }
                };
                let toast = if sent { "Answer sent." } else { "This question has expired." };
                adapter.answer_callback(&event.callback_id, toast).await;
            }
            Some(None) => {
                let note = "Type your answer as a message.";
                adapter.answer_callback(&event.callback_id, note).await;
                if prompt.text.ends_with(note) {
                    return; // already said
                }
                let text = format!("{}\n\n{note}", prompt.text);
                if let Some(p) = self.prompts.lock().unwrap().get_mut(*key) {
                    p.text = text.clone();
                }
                let choices = match session.pending.lock().unwrap().as_ref().map(|p| &p.kind) {
                    Some(PendingKind::Clarify(choices)) => choices.clone(),
                    _ => Vec::new(),
                };
                // Keep the buttons: the person may still change their mind.
                let keyboard = clarify_keyboard(key, &choices, adapter.max_button_label_bytes());
                let edited = adapter.can_edit()
                    && adapter
                        .edit_with_buttons(&prompt.source.chat_id, &prompt.message_id, &text, keyboard)
                        .await;
                if !edited {
                    self.reply(&prompt.source, note, None, None).await;
                }
            }
            None => adapter.answer_callback(&event.callback_id, "Invalid answer.").await,
        }
    }

    /// An operator's button on an autonomous-loop approval, escalated question, proposal or
    /// suggestion (port of `runner.py` `handle_operator_callback`). Only an authorized user may
    /// press it, and only in the operator chat; the answer is recorded through
    /// [`clite_cron::Autonomy::answer_button`] and the buttons are removed, so a second press,
    /// by anyone, changes nothing.
    async fn operator_callback(&self, event: &CallbackEvent) {
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        if !self.is_authorized(&event.source) || !self.is_operator_chat(&event.source) {
            adapter.answer_callback(&event.callback_id, "You are not the operator of this agent.").await;
            return;
        }
        let home = clite_cron::Autonomy::for_home(&self.paths, &self.config());
        let Some((toast, text)) =
            home.answer_button(&event.data, &operator_name(&event.source), now_seconds())
        else {
            adapter.answer_callback(&event.callback_id, "Unsupported action.").await;
            return;
        };
        adapter.answer_callback(&event.callback_id, &toast).await;
        if !event.message_id.is_empty() {
            adapter.edit_with_buttons(&event.source.chat_id, &event.message_id, &text, Vec::new()).await;
        }
    }

    /// The live sessions, for status pages and tests.
    pub async fn session_keys(&self) -> Vec<String> {
        self.sessions.lock().await.keys().cloned().collect()
    }
}

fn approval_answers(offered: &[ApprovalChoice]) -> String {
    let mut answers = vec!["/approve (once)".to_string()];
    if offered.contains(&ApprovalChoice::Session) {
        answers.push("/approve session".into());
    }
    if offered.contains(&ApprovalChoice::Always) {
        answers.push("/approve always".into());
    }
    answers.push("/deny".into());
    let last = answers.pop().unwrap();
    format!("{}, or {last}", answers.join(", "))
}

/// Whether a daily reset at `hour` (local time) fell between `last` and `now`.
pub fn daily_reset_due(last: f64, now: f64, hour: u32) -> bool {
    let to_local = |t: f64| Local.timestamp_millis_opt((t * 1000.0) as i64).single();
    let (Some(last), Some(now)) = (to_local(last), to_local(now)) else { return false };
    let Some(cutoff_today) =
        now.with_hour(hour).and_then(|d| d.with_minute(0)).and_then(|d| d.with_second(0))
    else {
        return false;
    };
    let cutoff = if now >= cutoff_today { cutoff_today } else { cutoff_today - chrono::Duration::days(1) };
    last < cutoff
}

#[async_trait]
impl MessageGateway for Runner {
    async fn send_to(&self, target: &str, text: &str, origin: Option<&Value>) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("the message text is empty; nothing was sent".into());
        }
        let (_adapter, platform, chat) = self.destination(target, origin)?;
        let source =
            SessionSource { platform: platform.clone(), chat_id: chat.clone(), ..SessionSource::default() };
        match self.reply(&source, text, None, None).await {
            Some(_) => Ok(format!("{platform}:{chat}")),
            None => Err(format!("the message to {platform}:{chat} could not be sent")),
        }
    }

    async fn send_file_to(
        &self,
        target: &str,
        path: &str,
        caption: &str,
        origin: Option<&Value>,
    ) -> Result<String, String> {
        let (adapter, platform, chat) = self.destination(target, origin)?;
        let sent = adapter.send_file(&chat, path, caption, None).await;
        if !sent.success {
            return Err(format!(
                "could not send {path}: {}",
                sent.error.unwrap_or_else(|| "the platform refused it".into())
            ));
        }
        Ok(format!("{platform}:{chat}"))
    }

    async fn deliver_job(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
    ) -> Result<(), String> {
        Runner::deliver(self, target, origin, label, text).await
    }

    async fn deliver_job_with_buttons(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
        buttons: &Value,
    ) -> Result<(), String> {
        let keyboard = crate::controls::keyboard_from_json(buttons);
        let keyboard = (!keyboard.is_empty()).then_some(keyboard);
        self.deliver_with_buttons(target, origin, label, text, keyboard).await
    }

    async fn deliver_job_with_feedback(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
        buttons: Option<&Value>,
        feedback_ref: &str,
    ) -> Result<(), String> {
        let keyboard = buttons.map(crate::controls::keyboard_from_json).filter(|k| !k.is_empty());
        self.deliver_with_feedback(target, origin, label, text, keyboard, feedback_ref).await
    }

    async fn post_initiative(&self, text: &str, feedback_ref: &str) -> bool {
        Runner::post_initiative(self, text, feedback_ref).await
    }

    async fn webhook(&self, platform: &str, body: &[u8], secret: Option<&str>) -> (u16, bool) {
        if !self.accepting.load(Ordering::SeqCst) {
            return (503, false);
        }
        match self.adapter(platform) {
            Some(adapter) => adapter.handle_webhook(body, secret).await,
            None => (404, false),
        }
    }

    async fn webhook_verify(&self, platform: &str, query: &HashMap<String, String>) -> (u16, String) {
        if !self.accepting.load(Ordering::SeqCst) {
            return (503, String::new());
        }
        match self.adapter(platform) {
            Some(adapter) => adapter.verify_webhook(query),
            None => (404, String::new()),
        }
    }
}
