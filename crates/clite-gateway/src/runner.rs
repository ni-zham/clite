//! The policy layer between chat platforms and the agent (port of `runner.py`). For every
//! inbound message, in this order:
//!
//! 1. authorization: the platform's `allowed_users`, `gateway.allow_all_users`, paired users;
//!    an unknown user in a direct chat is offered a pairing code, anywhere else ignored;
//! 2. the gateway's own commands (`/sethome`, `/restart`, ...);
//! 3. if the chat's session waits for an answer (an approval or a question), the message is it;
//! 4. a slash command runs; anything else becomes the next turn, under the busy policy.
//!
//! The messages of one chat are handled one after the other, in a lane of their own, and its
//! turns run beside that (see [`crate::session`]): a long turn in one chat never holds up
//! another chat, and an approval can be answered while the turn that asked waits.
//!
//! No message is lost when the gateway stops: what it can not answer any more is kept in a file
//! ([`crate::store::HeldMessages`]) for the one that starts next. Whoever sent `/restart` hears
//! from that one that it is back; when that does not come, the restart went wrong.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak};
use std::time::{Duration, SystemTime};

use chrono::{Local, TimeZone, Timelike};
use clite_agent::slash::{resolve, split_command};
use clite_agent::{Begun, BusyMode, Next, SlashAction, Submitted, TURN_END};
use clite_core::busy_ack::{AckSettings, compose, seed};
use clite_core::messaging::{MessageGateway, SessionOrigin};
use clite_core::{Config, EventSink, Paths};
use clite_rpc::hub::{RuntimeFactory, SessionSpec};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::controls::copy_keyboard;
use crate::event::{CallbackEvent, ChatType, Inbound, MessageEvent, SessionSource};
use crate::lanes::Lanes;
use crate::live::{TurnView, Typing};
use crate::media::Files;
use crate::platform::{Inbox, Platform};
use crate::questions::{Answer, GatewayApprover, Prompt};
use crate::read_marks::Mark;
use crate::service::Service;
use crate::session::{GatewaySession, Turn, unread_turns};
use crate::store::{HeldMessages, HomeChannels, PairingStore, SessionMap, build_session_key};

/// What a chat is told whose message has to wait for the next start.
const KEPT: &str = "I am about to stop. Your message is kept, and I will answer it when I am back.";

/// What whoever sent `/restart` hears when the gateway is back.
const BACK: &str = "♻ The gateway is back.";

/// How long a restart takes at most when nothing has to finish first.
const RESTART_TIME: Duration = Duration::from_secs(60);

/// How often old inbound files are looked for.
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);

/// What the gateway needs from outside: how to build an agent, and where the home is.
pub struct RunnerOptions {
    pub paths: Paths,
    pub factory: Arc<dyn RuntimeFactory>,
}

#[derive(Default)]
struct Live {
    sessions: HashMap<String, Arc<GatewaySession>>,
    /// The gateway is about to stop: no turn begins any more, what comes in is kept.
    draining: bool,
    /// The chats that know.
    told: HashSet<String>,
}

pub struct Runner {
    me: Weak<Runner>,
    pub paths: Paths,
    factory: Arc<dyn RuntimeFactory>,
    config: RwLock<Config>,
    /// What the config file looked like when it was read.
    config_seen: Mutex<Option<(SystemTime, u64)>>,
    adapters: RwLock<BTreeMap<String, Arc<dyn Platform>>>,
    live: Mutex<Live>,
    /// The messages to handle, by session key. Whoever starts or closes a session has its lane.
    messages: Lanes<MessageEvent>,
    /// The button presses to handle, by chat: a slow message does not hold them up.
    presses: Lanes<CallbackEvent>,
    held: HeldMessages,
    restarts: HeldMessages,
    pub session_map: SessionMap,
    pub home_channels: HomeChannels,
    pub pairing: PairingStore,
    /// The questions sent with buttons (see [`crate::questions`]).
    pub(crate) prompts: Mutex<HashMap<String, Prompt>>,
    /// The open `/model` and `/reasoning` pickers (see [`crate::pickers`]).
    pub(crate) pickers: crate::pickers::Pickers,
    questions: AtomicU64,
    running: AtomicBool,
    inbox: Inbox,
    inbox_rx: Mutex<Option<mpsc::UnboundedReceiver<Inbound>>>,
    /// Signalled by `/restart`: whoever runs the gateway restarts it.
    pub restart: Notify,
    /// Who that is, when anybody does.
    pub(crate) service: OnceLock<Service>,
    stopped: CancellationToken,
    /// Everything that goes on beside the caller, for [`Runner::stop`] to wait for.
    pub(crate) tasks: TaskTracker,
    /// The read receipts on messages (see [`crate::read_marks`]).
    pub(crate) marks: crate::read_marks::Marks,
}

pub(crate) fn now_seconds() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// Holds a chat's lane; what came in meanwhile is handled afterwards.
pub(crate) struct Occupied<'a> {
    runner: &'a Runner,
    key: String,
}

impl Drop for Occupied<'_> {
    fn drop(&mut self) {
        if let Some(event) = self.runner.messages.next(&self.key) {
            self.runner.work_off(&self.key, event);
        }
    }
}

impl Runner {
    pub fn new(options: RunnerOptions) -> Arc<Runner> {
        let seen = stamp(&options.paths);
        let config = options.factory.config();
        let home = options.paths.home.clone();
        let (inbox, rx) = mpsc::unbounded_channel();
        Arc::new_cyclic(|me| Runner {
            me: me.clone(),
            paths: options.paths,
            factory: options.factory,
            config: RwLock::new(config),
            config_seen: Mutex::new(seen),
            adapters: RwLock::default(),
            live: Mutex::default(),
            messages: Lanes::default(),
            presses: Lanes::default(),
            held: HeldMessages::new(&home),
            restarts: HeldMessages::restarts(&home),
            session_map: SessionMap::new(&home),
            home_channels: HomeChannels::new(&home),
            pairing: PairingStore::new(&home),
            prompts: Mutex::default(),
            pickers: crate::pickers::Pickers::default(),
            questions: AtomicU64::new(1),
            running: AtomicBool::new(false),
            inbox,
            inbox_rx: Mutex::new(Some(rx)),
            restart: Notify::new(),
            service: OnceLock::new(),
            stopped: CancellationToken::new(),
            tasks: TaskTracker::new(),
            marks: crate::read_marks::Marks::default(),
        })
    }

    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    /// Read the config again when its file changed: what `config set` changes counts from the
    /// next message on. A file that cannot be read changes nothing.
    fn refresh_config(&self) {
        let now = stamp(&self.paths);
        let mut seen = self.config_seen.lock().unwrap();
        if *seen == now {
            return;
        }
        *seen = now;
        match Config::load(&self.paths.config_file()) {
            Ok(config) => *self.config.write().unwrap() = config,
            Err(e) => tracing::warn!("the changed config is not used: {e:#}"),
        }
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
    pub(crate) fn next_question(&self) -> u64 {
        self.questions.fetch_add(1, Ordering::Relaxed)
    }
    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|p| p.into_inner())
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
        let Some(me) = self.me.upgrade() else { return };
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        clite_core::messaging::set_active(Some(me.clone() as Arc<dyn MessageGateway>));
        if let Some(rx) = self.inbox_rx.lock().unwrap().take() {
            self.tasks.spawn(me.clone().receive(rx));
        }
        self.tasks.spawn(me.prune_media());
    }

    /// Take in what the adapters receive until the gateway stops, after what the last one kept.
    async fn receive(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<Inbound>) {
        let platforms = self.platforms();
        let mut told = HashSet::new();
        for asked in self.restarts.take(&platforms) {
            if told.insert(self.session_key(&asked.source)) {
                let me = self.clone();
                self.tasks.spawn(async move { me.reply(&asked.source, BACK, None, None).await });
            }
        }
        for event in self.held.take(&platforms) {
            self.dispatch(event);
        }
        loop {
            tokio::select! {
                biased;
                _ = self.stopped.cancelled() => break,
                inbound = rx.recv() => match inbound {
                    Some(inbound) => self.take_in(inbound),
                    None => break,
                },
            }
        }
        // What still comes in is for `stop`.
        *self.inbox_rx.lock().unwrap() = Some(rx);
    }

    async fn prune_media(self: Arc<Self>) {
        loop {
            let paths = self.paths.clone();
            let _ = tokio::task::spawn_blocking(move || crate::media::prune(&paths)).await;
            tokio::select! {
                _ = self.stopped.cancelled() => return,
                _ = tokio::time::sleep(PRUNE_EVERY) => {}
            }
        }
    }

    /// Begin to stop: the turns that run may finish, nothing new begins. What waits, and what
    /// comes in from now on, is kept for the next start.
    pub fn begin_drain(&self) {
        let waited: Vec<Turn> = {
            let mut live = self.live();
            live.draining = true;
            live.sessions.values().flat_map(|s| s.queue.clear()).collect()
        };
        self.held.add(waited.into_iter().flat_map(|turn| turn.events).collect());
    }

    fn draining(&self) -> bool {
        self.live().draining
    }
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.is_cancelled()
    }

    fn sessions(&self) -> Vec<Arc<GatewaySession>> {
        self.live().sessions.values().cloned().collect()
    }

    pub async fn has_active_turns(&self) -> bool {
        self.sessions().iter().any(|s| s.busy())
    }

    /// Tell chats whose turns outlived the shutdown deadline.
    pub async fn notify_interrupted(&self) {
        let busy = self.sessions().into_iter().filter(|s| s.busy());
        let told = busy.map(|session| async move {
            let text = "The gateway is stopping; this turn was interrupted.";
            self.reply(&session.source(), text, None, None).await;
        });
        let _ = tokio::time::timeout(TURN_END, futures::future::join_all(told)).await;
    }

    pub async fn stop(&self) {
        self.begin_drain();
        self.running.store(false, Ordering::SeqCst);
        clite_core::messaging::set_active(None);
        self.stopped.cancel();
        let sessions = std::mem::take(&mut self.live().sessions);
        for session in sessions.into_values() {
            self.held.add(session.close());
        }
        // The turns are stopped and store what they have; the lanes give back their messages.
        self.tasks.close();
        if tokio::time::timeout(TURN_END, self.tasks.wait()).await.is_err() {
            tracing::warn!("a turn did not end; the gateway stops without it");
        }
        let adapters = std::mem::take(&mut *self.adapters.write().unwrap());
        futures::future::join_all(adapters.values().map(|a| a.disconnect())).await;
        let mut left = self.messages.take_all();
        if let Some(rx) = self.inbox_rx.lock().unwrap().as_mut() {
            while let Ok(inbound) = rx.try_recv() {
                if let Inbound::Message(event) = inbound {
                    left.push(event);
                }
            }
        }
        self.held.add(left);
    }

    // ── authorization ────────────────────────────────────────────────────────────────────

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

    fn session_key(&self, source: &SessionSource) -> String {
        build_session_key(
            source,
            self.config.read().unwrap().get_bool("gateway.group_sessions_per_user", true),
        )
    }

    pub(crate) fn session(&self, key: &str) -> Option<Arc<GatewaySession>> {
        self.live().sessions.get(key).cloned()
    }

    /// The live sessions, for status pages and tests.
    pub async fn session_keys(&self) -> Vec<String> {
        self.live().sessions.keys().cloned().collect()
    }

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

    /// Close the sessions nothing has happened in for a while. Their conversations are not lost:
    /// the next message resumes one from the database. `own` is the caller's; those of other
    /// lanes that are worked on are in somebody's hands.
    fn evict_idle(&self, own: &str) {
        let ttl = self.config().get_f64("gateway.agent_cache_ttl_seconds").unwrap_or(3600.0);
        if ttl <= 0.0 {
            return;
        }
        let mut live = self.live();
        live.sessions.retain(|key, session| {
            let stale = session.idle_for().as_secs_f64() > ttl
                && !session.in_use()
                && (key == own || !self.messages.active(key));
            if stale {
                self.close_session(session);
            }
            !stale
        });
    }

    /// Close a session, in the same step as it is taken out of the live ones: its conversation
    /// may go on in a new one right after.
    fn close_session(&self, session: &GatewaySession) {
        session.close();
        clite_core::messaging::clear_origin(&session.runtime().session_id());
    }

    fn register_origin(&self, session: &GatewaySession) {
        let media = crate::media::media_dir(&self.paths, &session.key);
        clite_core::messaging::set_origin(
            &session.runtime().session_id(),
            SessionOrigin {
                origin: session.source().to_value(),
                session_key: session.key.clone(),
                media_dir: Some(media),
            },
        );
    }

    /// Whether the conversation `id` can be resumed. Not knowing is no reason to give it up.
    fn stored(&self, id: &str) -> bool {
        let exists =
            clite_state::SessionDb::open(&self.paths.state_db()).and_then(|db| db.session_exists(id));
        exists.unwrap_or_else(|e| {
            tracing::warn!("could not look for the conversation {id}: {e:#}");
            true
        })
    }

    /// The session a message from `source` belongs to, resumed or started as needed.
    pub async fn session_for(&self, source: &SessionSource) -> anyhow::Result<Arc<GatewaySession>> {
        let key = self.session_key(source);
        let now = now_seconds();
        self.evict_idle(&key);
        let current = self.session(&key);
        let in_use = current.as_ref().is_some_and(|s| s.in_use());
        if !in_use && self.should_reset(self.session_map.entry(&key).as_ref(), now) {
            if current.is_some()
                && let Some(old) = self.live().sessions.remove(&key)
            {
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
        } else if let Some(session) = current {
            session.touch();
            self.session_map.touch(&key, Some(now));
            return Ok(session);
        }
        let resume = self.session_map.get(&key).filter(|id| self.stored(id));
        let spec = SessionSpec { platform: source.platform.clone(), resume, ..SessionSpec::default() };
        let approver = Arc::new(GatewayApprover { runner: self.me.clone(), session: OnceLock::new() });
        let runtime = self.factory.create(&spec, approver.clone()).await?;
        let session = Arc::new(GatewaySession::new(&key, source.clone(), runtime));
        let _ = approver.session.set(Arc::downgrade(&session));
        {
            let mut live = self.live();
            if self.stopped.is_cancelled() {
                anyhow::bail!("the gateway is stopping");
            }
            live.sessions.insert(key.clone(), session.clone());
        }
        self.session_map.set(&key, &session.runtime().session_id(), source, Some(now));
        self.register_origin(&session);
        Ok(session)
    }

    // ── what comes in ────────────────────────────────────────────────────────────────────

    fn take_in(&self, inbound: Inbound) {
        match inbound {
            Inbound::Message(event) => self.dispatch(event),
            Inbound::Callback(event) => {
                let key = format!("{}:{}", event.source.platform, event.source.chat_id);
                if let (Some(event), Some(me)) = (self.presses.enter(&key, event), self.me.upgrade()) {
                    self.tasks.spawn(me.handle_presses(key, event));
                }
            }
            Inbound::Stop { source } => {
                if let Some(session) = self.session(&self.session_key(&source)) {
                    session.queue.interrupt();
                }
            }
            Inbound::Reaction { source, message_id, emojis } => {
                self.handle_reaction(&source, &message_id, &emojis);
            }
        }
    }

    /// Take in one message. Those of one chat are handled in order, one at a time.
    pub fn dispatch(&self, event: MessageEvent) {
        let key = self.session_key(&event.source);
        if let Some(event) = self.messages.enter(&key, event) {
            self.work_off(&key, event);
        }
    }

    /// Take the lane of a chat, to say something in it. `None` while a message is handled there.
    pub(crate) fn occupy(&self, source: &SessionSource) -> Option<Occupied<'_>> {
        let key = self.session_key(source);
        self.messages.occupy(&key).then(|| Occupied { runner: self, key })
    }

    /// Handle the messages of a lane, from `first` on.
    fn work_off(&self, key: &str, first: MessageEvent) {
        let (Some(me), Ok(runtime)) = (self.me.upgrade(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        self.tasks.spawn_on(me.handle_messages(key.to_string(), first), &runtime);
    }

    async fn handle_messages(self: Arc<Self>, key: String, first: MessageEvent) {
        let mut next = Some(first);
        while let Some(event) = next {
            let mut slot = Some(event);
            tokio::select! {
                biased;
                _ = self.stopped.cancelled() => {
                    if let Some(event) = slot {
                        self.messages.put_back(&key, event);
                    }
                    return;
                }
                _ = self.handle_message(&key, &mut slot) => {}
            }
            next = self.messages.next(&key);
        }
    }

    async fn handle_presses(self: Arc<Self>, key: String, first: CallbackEvent) {
        let mut next = Some(first);
        while let Some(event) = next {
            self.refresh_config();
            tokio::select! {
                biased;
                _ = self.stopped.cancelled() => return,
                _ = self.handle_callback(event) => {}
            }
            next = self.presses.next(&key);
        }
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
        let described = serde_json::to_value(event).unwrap_or(Value::Null);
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

    /// Handle the message in `slot`. It is taken out of there as soon as handling it again would
    /// do something twice; the gateway may stop at any `await`, and what is still in the slot
    /// then is handled after the next start.
    async fn handle_message(&self, key: &str, slot: &mut Option<MessageEvent>) {
        self.refresh_config();
        let Some(event) = slot.clone() else { return };
        let source = &event.source;
        let text = self.apply_dispatch_hooks(&event).await;
        let Some(text) = text.filter(|t| !t.is_empty() || !event.attachments.is_empty()) else {
            slot.take();
            return;
        };
        if !self.is_authorized(source) {
            slot.take();
            return self.handle_unauthorized(source).await;
        }
        if let Some(answered) = self.answer_operator(&text, source) {
            slot.take();
            self.reply(source, &answered, None, None).await;
            return;
        }
        let reply_to =
            event.reply_to.clone().or_else(|| Some(event.message_id.clone()).filter(|m| !m.is_empty()));
        let (name, args) = split_command(&text);
        if name == "restart" {
            self.restarts.add(slot.take().into_iter().collect());
            // It restarts also when this does not get through.
            let notice = self.restart_notice();
            let _ = tokio::time::timeout(TURN_END, self.reply(source, &notice, reply_to, None)).await;
            self.restart.notify_one();
            return;
        }
        if let Some(answered) = self.own_command(&name, &args, source) {
            slot.take();
            self.reply(source, &answered, reply_to, None).await;
            return;
        }

        // A question that waits: this is the answer, unless it is a command.
        let command = resolve(&name).map(|c| c.name);
        let mut files = None;
        if command.is_none()
            && let Some(session) = self.session(key)
        {
            let mut said = text.clone();
            if session.questions.open() && !event.attachments.is_empty() {
                let sent = Files::of(self, key, &event).await;
                said = sent.as_words(&text);
                files = Some(sent);
            }
            match session.questions.answer_with(&said) {
                Answer::NotAsked => {}
                Answer::Taken => {
                    slot.take();
                    return;
                }
                Answer::Unclear(what) => {
                    slot.take();
                    self.reply(source, &what, None, None).await;
                    return;
                }
            }
        }
        if matches!(name.as_str(), "approve" | "deny") {
            slot.take();
            self.reply(source, "Nothing is waiting for approval.", reply_to, None).await;
            return;
        }
        if command == Some("stop") {
            slot.take();
            let session = self.session(key).filter(|s| s.busy());
            session.iter().for_each(|s| s.queue.stop());
            let done = if session.is_some() { "Stopping…" } else { "Nothing is running." };
            self.reply(source, done, reply_to, None).await;
            return;
        }
        if self.draining() {
            return self.keep(slot.take().into_iter().collect()).await;
        }

        let session = match self.session_for(source).await {
            Ok(session) => session,
            Err(e) => {
                slot.take();
                tracing::error!("gateway session could not start: {e:#}");
                self.reply(source, &format!("Error: {e:#}"), None, None).await;
                return;
            }
        };
        let mut text = text;
        if !name.is_empty() {
            let event = slot.take();
            let Some(submitted) = self.run_command(&session, source, &text, reply_to.clone()).await else {
                return;
            };
            *slot = event.map(|event| MessageEvent { text: submitted.clone(), ..event });
            text = submitted;
        }
        let files = match files {
            Some(files) => files,
            None => Files::of(self, key, &event).await,
        };
        let turn = Turn {
            text: files.with_text(&text),
            source: source.clone(),
            reply_to,
            voice: files.spoken(),
            images: files.pictures,
            events: slot.take().into_iter().collect(),
        };
        if !turn.text.trim().is_empty() || !turn.images.is_empty() {
            self.submit(&session, turn, BusyMode::from_config(&self.config()), None).await;
        }
    }

    /// Keep messages for the next start, and say so once per chat.
    async fn keep(&self, events: Vec<MessageEvent>) {
        let Some(source) = events.first().map(|e| e.source.clone()) else { return };
        self.held.add(events);
        if self.live().told.insert(self.session_key(&source)) {
            self.reply(&source, KEPT, None, None).await;
        }
    }

    // ── commands ─────────────────────────────────────────────────────────────────────────

    /// What `/restart` answers: how long it takes, and what to do when it goes wrong.
    fn restart_notice(&self) -> String {
        let mut notice = String::from("♻ Restarting gateway.");
        let Some(service) = self.service.get() else { return notice };
        let mut wait = RESTART_TIME;
        if self.sessions().iter().any(|s| s.busy()) {
            wait += service.drain;
            let drain = service.drain.as_secs();
            notice.push_str(&format!(" What is running gets up to {drain} seconds to finish."));
        }
        notice.push_str(&format!(
            " If you are not notified within {} seconds, restart it from the console with: `{}`",
            wait.as_secs(),
            service.console
        ));
        notice
    }

    /// Run one of the gateway's own commands, which need no agent. `None` when `name` is none.
    fn own_command(&self, name: &str, args: &str, source: &SessionSource) -> Option<String> {
        Some(match name {
            "sethome" => {
                self.home_channels.set(&source.platform, &source.chat_id);
                format!("Set this chat as the home channel for {}.", source.platform)
            }
            "diam" | "quiet" => crate::operator::silence_initiative(&self.paths, args, now_seconds()),
            "bicara" | "talk" => crate::operator::end_silence(&self.paths),
            _ => return None,
        })
    }

    /// Run a slash command of the agent's. Returns the text to run as a turn, or `None` when it
    /// was answered.
    async fn run_command(
        &self,
        session: &Arc<GatewaySession>,
        source: &SessionSource,
        text: &str,
        reply_to: Option<String>,
    ) -> Option<String> {
        let (name, args) = split_command(text);
        let info = resolve(&name);
        if session.busy() {
            if info.is_some_and(|i| i.name == "new") {
                session.queue.stop();
                self.reply(source, "Stopping running turn and resetting session…", None, None).await;
                session.queue.ended(TURN_END).await;
            } else if !info.is_some_and(|i| i.busy_allowed) {
                let wait = format!("/{name} has to wait: I am still working. Send /stop to interrupt.");
                self.reply(source, &wait, reply_to, None).await;
                return None;
            }
        }
        // An argument-less /model or /reasoning gets buttons where the platform shows them.
        if args.trim().is_empty() && !session.busy() {
            let offered = match info.map(|i| i.name) {
                Some("model") => self.offer_model_picker(session, source).await,
                Some("reasoning") => self.offer_reasoning_picker(session, source).await,
                _ => false,
            };
            if offered {
                return None;
            }
        }
        let runtime = session.runtime();
        let before = runtime.session_id();
        let result = runtime.slash(text).await;
        let after = runtime.session_id();
        if before != after {
            clite_core::messaging::clear_origin(&before);
            self.session_map.set(&session.key, &after, source, None);
            self.register_origin(session);
        }
        let shown = match result.action {
            Some(SlashAction::Submit(submitted)) => return Some(submitted),
            Some(SlashAction::Queue(queued)) => {
                let turn = Turn { reply_to, ..Turn::line(queued, source.clone()) };
                self.submit(session, turn, BusyMode::Queue, Some(result.text)).await;
                return None;
            }
            Some(SlashAction::Quit) => {
                "There is nothing to quit here; send /new for a fresh conversation.".into()
            }
            _ if result.text.trim().is_empty() => "Done.".into(),
            _ => result.text,
        };
        self.reply(source, &shown, reply_to, None).await;
        None
    }

    // ── turns ────────────────────────────────────────────────────────────────────────────

    /// Hand the session its next turn; `mode` says what it does while one runs, `ack` what to
    /// answer when it has to wait (else the usual acknowledgement).
    async fn submit(&self, session: &Arc<GatewaySession>, turn: Turn, mode: BusyMode, ack: Option<String>) {
        let (text, source, reply_to) = (turn.text.clone(), turn.source.clone(), turn.reply_to.clone());
        let events = turn.events.clone();
        let submitted = {
            // A drain that begins now finds the turn in the queue, or it does not get there.
            let live = self.live();
            if live.draining {
                Err(turn)
            } else {
                // A line the running turn reads is noted before it can be read, so the end of
                // that turn finds it.
                let mut steered = session.steered.lock().unwrap_or_else(|p| p.into_inner());
                let copy = (mode == BusyMode::Steer).then(|| turn.clone());
                let submitted = session.queue.submit(turn, mode);
                if let (Submitted::Steered, Some(copy)) = (&submitted, copy) {
                    steered.push(copy);
                }
                Ok(submitted)
            }
        };
        match submitted {
            Err(turn) => self.keep(turn.events).await,
            Ok(Submitted::Started(next)) => {
                if let Some(me) = self.me.upgrade() {
                    self.tasks.spawn(me.work(session.clone(), next));
                }
            }
            Ok(Submitted::Queued { running, ahead }) => {
                self.mark(&events, Mark::Seen).await;
                if mode != BusyMode::Interrupt {
                    // Say at once that it landed and will be done after the current work.
                    let settings = AckSettings::from_config(&self.config());
                    let ack = ack.or_else(|| compose(&settings, &running, &text, ahead, seed()));
                    if let Some(ack) = ack {
                        self.reply(&source, &ack, reply_to, None).await;
                    }
                }
            }
            Ok(Submitted::Steered) => self.mark(&events, Mark::Working).await,
            Ok(Submitted::Rejected(_)) => {
                let text = "I am still working on the last message. Send /stop to interrupt.";
                self.reply(&source, text, reply_to, None).await;
            }
        }
    }

    /// Run the session's turns, from `next` until none waits.
    async fn work(self: Arc<Self>, session: Arc<GatewaySession>, mut next: Next<Turn>) {
        loop {
            let Next { line, turn } = next;
            let source = line.source.clone();
            let events = line.events.clone();
            self.mark(&events, Mark::Working).await;
            let (unread, outcome) = self.run_turn(&session, line, turn).await;
            self.session_map.touch(&session.key, None);
            let steered = std::mem::take(&mut *session.steered.lock().unwrap_or_else(|p| p.into_inner()));
            let (unread, read) = unread_turns(unread, steered, &source);
            let read: Vec<MessageEvent> = read.into_iter().flat_map(|turn| turn.events).collect();
            self.mark(&[events, read].concat(), outcome).await;
            match self.following(&session, unread) {
                Some(following) => next = following,
                None => return,
            }
        }
    }

    /// The turn of `session` is over; the one that follows. In interrupt mode the lines that
    /// piled up are one thought and run as one message; otherwise they run one by one.
    fn following(&self, session: &GatewaySession, unread: Vec<Turn>) -> Option<Next<Turn>> {
        let joined = BusyMode::from_config(&self.config()) == BusyMode::Interrupt;
        let late = {
            let live = self.live();
            if !live.draining {
                return match joined {
                    true => session.queue.finish_joined(unread, Turn::join),
                    false => session.queue.finish(unread),
                };
            }
            session.queue.finish(Vec::new());
            unread
        };
        self.held.add(late.into_iter().flat_map(|turn| turn.events).collect());
        None
    }

    /// Run one turn and show it in its chat. Returns what the user added and it did not read,
    /// and how the turn ended.
    async fn run_turn(&self, session: &GatewaySession, line: Turn, turn: Begun) -> (Vec<String>, Mark) {
        let source = line.source;
        if session.move_to(&source) {
            self.register_origin(session);
        }
        let (Some(adapter), Some(me)) = (self.adapter(&source.platform), self.me.upgrade()) else {
            return (Vec::new(), Mark::Cleared);
        };
        let runtime = session.runtime();
        for image in &line.images {
            if let Err(e) = runtime.queue_image(&image.to_string_lossy()) {
                let text = format!("[could not attach {}: {e:#}]", image.display());
                self.reply(&source, &text, None, None).await;
            }
        }
        let config = self.config();
        let typing = Typing::start(adapter.clone(), &source);
        let view =
            TurnView::new(me, adapter.clone(), &source, line.reply_to.clone(), runtime.tool_progress());
        let (sink, events) = EventSink::channel();
        let over = CancellationToken::new();
        let view = tokio::spawn(view.follow(events, over.clone()));
        let result = turn.run(line.text, sink).await;
        over.cancel();
        let stream = view.await.ok().flatten();
        typing.end().await;
        let mut report = match result {
            Ok(report) => report,
            Err(e) => {
                self.reply(&source, &format!("Something went wrong: {e:#}"), line.reply_to, None).await;
                return (Vec::new(), Mark::Failed);
            }
        };
        if report.interrupted {
            if let Some(mut stream) = stream {
                stream.finish(None).await;
            }
            return (Vec::new(), Mark::Cleared); // the user moved on; whatever interrupted this turn runs next
        }
        // A model call that failed still leaves a text to show (what was written, or the error).
        let outcome = if report.error.is_some() && !report.completed { Mark::Failed } else { Mark::Done };
        let answer = match (&report.error, report.final_text.trim().is_empty()) {
            (Some(error), true) => format!("Something went wrong: {error}"),
            (_, true) => "(no response)".to_string(),
            _ => report.final_text.clone(),
        };
        let buttons = Some(copy_keyboard(&answer)).filter(|b| !b.is_empty() && adapter.can_send_buttons());
        match stream {
            Some(mut stream) => {
                let id = stream.finish(Some(&answer)).await;
                if let (Some(id), Some(buttons)) = (id, buttons) {
                    adapter.set_buttons(&source.chat_id, &id, buttons).await;
                }
            }
            None => {
                self.reply(&source, &answer, line.reply_to, buttons).await;
            }
        }
        if report.error.is_none() {
            crate::voice::speak_reply(
                &config,
                &self.paths,
                &adapter,
                &source,
                &session.key,
                &report.final_text,
                line.voice,
            )
            .await;
        }
        (std::mem::take(&mut report.unread), outcome)
    }
}

/// What tells one version of the config file from the next.
fn stamp(paths: &Paths) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(paths.config_file()).ok()?;
    Some((meta.modified().ok()?, meta.len()))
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
