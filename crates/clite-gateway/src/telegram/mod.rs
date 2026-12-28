//! Telegram over the Bot API (port of `platforms/telegram.py`).
//!
//! ```yaml
//! gateway:
//!   platforms:
//!     telegram:
//!       enabled: true
//!       allowed_users: [123456789]   # Telegram user ids; others go through pairing
//!       streaming: false             # grow answers in place by edits
//!       draft_streaming: false       # in private chats, show the answer as a live draft
//!       fallback_ips: [149.154.166.110]  # used when api.telegram.org cannot be dialled
//!       webhook:                     # optional; without it the bot long-polls
//!         url: https://example.com/api/webhooks/telegram
//!         secret_env: CLITE_TELEGRAM_WEBHOOK_SECRET
//! ```
//!
//! The token is `TELEGRAM_BOT_TOKEN` in the environment or `.env`. `base_url` points the
//! adapter at another Bot API server (and is how the tests run it against a fake one).
//!
//! On top of the transport: a flood-control `429` is waited out and the same call repeated, a
//! `409 Conflict` on the long poll backs off instead of killing the bot, a MarkdownV2 text the
//! parser refuses goes out plain, and a redelivered update is dropped rather than answered twice.
//! When `api.telegram.org` cannot be dialled the same call goes to known addresses of the Bot
//! API ([`network`]). With `draft_streaming: true`, a private chat shows the answer as a native
//! draft (`sendMessageDraft`) while it is written, with a stop button that interrupts the turn;
//! a refused draft falls back to edits. Drafts are off unless asked for: once a bot drafts in a
//! chat, Telegram for Android lays that chat out for streaming, pinning the user's last message
//! to the top of the screen and keeping the rest empty for the answer, also after a short answer
//! has come. A reaction on a message goes to the runner, which reads
//! a thumbs up or down on one of C-lite's suggestions as feedback.

pub mod markdown;
pub mod network;
pub mod receipts;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use clite_core::{Config, Paths};
use futures::StreamExt;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use crate::event::{
    Attachment, CallbackEvent, ChatType, Inbound, Keyboard, MessageEvent, SendResult, SessionSource,
};
use crate::platform::{Inbox, Platform, SendOptions, allowed_users_of};
use crate::split::{fitting_prefix, utf16_len};
use receipts::UpdateReceipts;

pub const TOKEN_ENV: &str = "TELEGRAM_BOT_TOKEN";
pub const DEFAULT_BASE_URL: &str = "https://api.telegram.org";
pub const POLL_TIMEOUT_SECONDS: u64 = 25;
pub const DEFAULT_WEBHOOK_SECRET_ENV: &str = "CLITE_TELEGRAM_WEBHOOK_SECRET";
pub const ALLOWED_UPDATES: [&str; 4] =
    ["message", "callback_query", "message_reaction", "stopped_message_generation"];
pub const MAX_MESSAGE_LENGTH: usize = 4096;
pub const MAX_CAPTION_LENGTH: usize = 1024;
pub const MAX_BUTTON_LABEL_BYTES: usize = 64;
pub const MAX_CALLBACK_ANSWER: usize = 200;
pub const FLOOD_RETRY_LIMIT: u32 = 3;
pub const MAX_INLINE_FLOOD_WAIT_SECONDS: f64 = 5.0;
pub const DEFAULT_RETRY_AFTER_SECONDS: f64 = 1.0;
pub const MAX_BOT_COMMANDS: usize = 100;

/// Why a Bot API call failed.
#[derive(Debug, Clone, PartialEq)]
pub enum CallError {
    /// Rate limited for longer than is worth waiting inline, or too many times.
    Flood {
        method: String,
        wait: f64,
        attempts: u32,
    },
    /// Another `getUpdates` session holds this token.
    Conflict(String),
    /// No connection came about: the call never got there.
    Unreachable(String),
    Api(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Flood { method, wait, attempts } => {
                write!(f, "Telegram {method} is rate limited for {wait:.1}s (after {attempts} attempts)")
            }
            CallError::Conflict(d) => write!(f, "Telegram polling conflict: {d}"),
            CallError::Unreachable(d) | CallError::Api(d) => f.write_str(d),
        }
    }
}

impl From<CallError> for SendResult {
    fn from(error: CallError) -> Self {
        let wait = match &error {
            CallError::Flood { wait, .. } => Some(clite_core::seconds(*wait)),
            CallError::Unreachable(_) => Some(crate::http::UNREACHABLE_WAIT),
            CallError::Conflict(_) | CallError::Api(_) => None,
        };
        SendResult { retry_after: wait, ..SendResult::failed(error.to_string()) }
    }
}

static RETRY_AFTER: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)retry after (\d+(?:\.\d+)?)").unwrap());

/// Seconds the Bot API asks the caller to wait, or `None` when this is no flood refusal.
pub fn flood_retry_after(body: &Value) -> Option<f64> {
    let is_flood = body.get("error_code").and_then(Value::as_i64) == Some(429);
    if is_flood
        && let Some(wait) =
            body.pointer("/parameters/retry_after").and_then(Value::as_f64).filter(|w| *w > 0.0)
    {
        return Some(wait);
    }
    let description = body.get("description").and_then(Value::as_str).unwrap_or("");
    if let Some(c) = RETRY_AFTER.captures(description) {
        return c[1].parse::<f64>().ok().map(|w| w.max(0.0));
    }
    is_flood.then_some(DEFAULT_RETRY_AFTER_SECONDS)
}

/// Whether this reply is a `409 Conflict` on the long poll.
pub fn is_conflict(body: &Value) -> bool {
    body.get("error_code").and_then(Value::as_i64) == Some(409)
        || body.get("description").and_then(Value::as_str).unwrap_or("").to_lowercase().contains("conflict")
}

/// Seconds before the `attempt`-th conflict retry (15s, 25s, 35s, ...): Telegram holds the old
/// long poll for about 30 seconds.
pub fn conflict_backoff(attempt: u32) -> f64 {
    5.0 + 10.0 * attempt.max(1) as f64
}

/// Seconds before the next poll after one that failed; `conflicts` counts them in a row.
fn poll_pause(error: &CallError, conflicts: u32) -> f64 {
    match error {
        CallError::Conflict(_) => conflict_backoff(conflicts),
        CallError::Flood { wait, .. } => wait.max(5.0),
        CallError::Unreachable(_) | CallError::Api(_) => 5.0,
    }
}

fn chat_type(kind: &str) -> ChatType {
    match kind {
        "private" => ChatType::Dm,
        "channel" => ChatType::Channel,
        _ => ChatType::Group,
    }
}

fn id_text(value: Option<&Value>) -> String {
    value.map(crate::store::value_text).unwrap_or_default()
}

fn person_name(person: &Value) -> String {
    let parts: Vec<&str> = ["first_name", "last_name"]
        .iter()
        .filter_map(|k| person.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        person.get("username").and_then(Value::as_str).unwrap_or("").to_string()
    } else {
        parts.join(" ")
    }
}

/// A message id as the Bot API wants it: a number where it is one.
fn id_value(id: &str) -> Value {
    id.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(id))
}

/// Cut a label to `max` bytes on a character boundary.
fn clip_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A keyboard as `inline_keyboard` rows.
pub fn keyboard_json(keyboard: &Keyboard) -> Value {
    Value::Array(
        keyboard
            .iter()
            .map(|row| {
                Value::Array(
                    row.iter()
                        .map(|b| {
                            let mut button = json!({"text": clip_bytes(&b.text, MAX_BUTTON_LABEL_BYTES)});
                            if let Some(copy) = &b.copy_text {
                                button["copy_text"] = json!({"text": copy});
                            } else {
                                button["callback_data"] = json!(b.data.clone().unwrap_or_default());
                            }
                            button
                        })
                        .collect(),
                )
            })
            .collect(),
    )
}

/// The slash commands offered in Telegram's command menu.
pub fn command_menu() -> Vec<Value> {
    let skip = ["quit", "clear", "image"];
    let mut menu = Vec::new();
    let mut seen = HashSet::new();
    let gateway = [
        ("approve", "Approve the command that is waiting"),
        ("deny", "Refuse the command that is waiting"),
        ("sethome", "Make this chat the home channel"),
        ("restart", "Restart the gateway"),
        ("diam", "Stop C-lite from starting conversations (for a while: /diam 3h)"),
        ("bicara", "Let C-lite start conversations again"),
    ];
    let commands = clite_agent::slash::COMMANDS
        .iter()
        .filter(|c| !skip.contains(&c.name))
        .map(|c| (c.name, c.help))
        .chain(gateway);
    for (name, help) in commands {
        let name = name.to_lowercase();
        let valid = !name.is_empty()
            && name.len() <= 32
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        if !valid || help.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        menu.push(json!({"command": name, "description": help.chars().take(256).collect::<String>()}));
        if menu.len() == MAX_BOT_COMMANDS {
            break;
        }
    }
    menu
}

pub struct TelegramAdapter {
    token: String,
    base_url: String,
    poll_timeout: u64,
    streaming: bool,
    draft_streaming: bool,
    /// Drafts being streamed now: (chat, draft id) -> the chat whose turn their stop button ends.
    drafts: Mutex<HashMap<(String, i64), SessionSource>>,
    /// The Bot API refused `sendMessageDraft` as unknown: edits from now on.
    drafts_unsupported: AtomicBool,
    network: network::Fallback,
    allowed: HashSet<String>,
    home: PathBuf,
    webhook_url: String,
    webhook_secret_env: String,
    drop_pending_updates: bool,
    paths: Paths,
    client: reqwest::Client,
    bot_username: RwLock<String>,
    bot_id: RwLock<String>,
    receipts: Mutex<UpdateReceipts>,
    /// Chats that refused a reaction (the chat allows none, or not these): not asked again.
    no_reactions: Mutex<HashSet<String>>,
    offset: AtomicI64,
    webhook_secret: RwLock<Option<String>>,
    webhook_mode: AtomicBool,
    inbox: Mutex<Option<Inbox>>,
    stop: CancellationToken,
    poller: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl TelegramAdapter {
    /// Build the adapter from `gateway.platforms.telegram` (the factory the gateway registers).
    pub fn from_config(section: &Value, config: &Config, paths: &Paths) -> anyhow::Result<Arc<dyn Platform>> {
        Ok(Self::new(section, config, paths)?)
    }

    pub fn new(section: &Value, config: &Config, paths: &Paths) -> anyhow::Result<Arc<TelegramAdapter>> {
        let text = |key: &str| section.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let webhook = section.get("webhook").cloned().unwrap_or(Value::Null);
        let hook = |key: &str| {
            webhook
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| config.get_str(&format!("telegram.webhook.{key}")))
        };
        let base_url =
            Some(text("base_url")).filter(|b| !b.is_empty()).unwrap_or_else(|| DEFAULT_BASE_URL.into());
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|e| anyhow::anyhow!("telegram base_url {base_url:?} is not a URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!("Telegram base_url needs an http:// or https:// host");
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        Ok(Arc::new(TelegramAdapter {
            token: paths.secret(TOKEN_ENV).unwrap_or_default(),
            base_url: base_url.trim_end_matches('/').to_string(),
            poll_timeout: section.get("poll_timeout").and_then(Value::as_u64).unwrap_or(POLL_TIMEOUT_SECONDS),
            streaming: section.get("streaming").and_then(Value::as_bool).unwrap_or(false),
            draft_streaming: section.get("draft_streaming").and_then(Value::as_bool).unwrap_or(false),
            drafts: Mutex::new(HashMap::new()),
            drafts_unsupported: AtomicBool::new(false),
            network: network::Fallback::for_base_url(&parsed, section.get("fallback_ips")),
            allowed: allowed_users_of(section),
            home: paths.home.clone(),
            webhook_url: hook("url"),
            webhook_secret_env: Some(hook("secret_env"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_WEBHOOK_SECRET_ENV.into()),
            drop_pending_updates: webhook
                .get("drop_pending_updates")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| config.get_bool("telegram.webhook.drop_pending_updates", false)),
            paths: paths.clone(),
            client,
            bot_username: RwLock::new(String::new()),
            bot_id: RwLock::new(String::new()),
            receipts: Mutex::new(UpdateReceipts::new(&paths.home)),
            no_reactions: Mutex::default(),
            offset: AtomicI64::new(0),
            webhook_secret: RwLock::new(None),
            webhook_mode: AtomicBool::new(false),
            inbox: Mutex::new(None),
            stop: CancellationToken::new(),
            poller: Mutex::new(None),
        }))
    }

    pub fn bot_username(&self) -> String {
        self.bot_username.read().unwrap().clone()
    }
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The token must never reach a log or an error message.
    fn scrub(&self, text: &str) -> String {
        let text = if self.token.is_empty() { text.to_string() } else { text.replace(&self.token, "***") };
        clite_tools::gate::redact(&text)
    }

    async fn post(&self, method: &str, payload: &Value, timeout: Duration) -> Result<Value, CallError> {
        let url = format!("{}/bot{}/{method}", self.base_url, self.token);
        let response = self
            .network
            .send(&self.client, |client| client.post(&url).timeout(timeout).json(payload))
            .await
            .map_err(|e| {
                let kind = if e.is_connect() { CallError::Unreachable } else { CallError::Api };
                kind(format!("Telegram {method} failed: {}", self.scrub(&e.without_url().to_string())))
            })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|e| {
            CallError::Api(format!("Telegram {method} failed: {}", self.scrub(&e.without_url().to_string())))
        })?;
        Ok(serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"ok": false, "description": format!("HTTP {}", status.as_u16())})))
    }

    /// One Bot API call, as its `result`. A flood refusal is waited out and the same call
    /// repeated a bounded number of times; `flood_retry = false` is for cosmetic calls.
    pub async fn call(
        &self,
        method: &str,
        payload: Value,
        timeout: Duration,
        flood_retry: bool,
    ) -> Result<Value, CallError> {
        let mut attempts = 0;
        loop {
            let body = self.post(method, &payload, timeout).await?;
            if body.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(body.get("result").cloned().unwrap_or(Value::Null));
            }
            let description =
                self.scrub(body.get("description").and_then(Value::as_str).unwrap_or("unknown error"));
            if method == "getUpdates" && is_conflict(&body) {
                return Err(CallError::Conflict(description));
            }
            let Some(wait) = flood_retry_after(&body) else {
                return Err(CallError::Api(format!("Telegram {method} failed: {description}")));
            };
            attempts += 1;
            if !flood_retry
                || attempts > FLOOD_RETRY_LIMIT
                || wait > MAX_INLINE_FLOOD_WAIT_SECONDS
                || self.stop.is_cancelled()
            {
                return Err(CallError::Flood { method: method.into(), wait, attempts });
            }
            tracing::warn!("Telegram {method} is rate limited; retrying the same call in {wait:.1}s");
            tokio::select! {
                _ = tokio::time::sleep(clite_core::seconds(wait)) => {}
                _ = self.stop.cancelled() => return Err(CallError::Flood { method: method.into(), wait, attempts }),
            }
        }
    }

    async fn call_short(&self, method: &str, payload: Value) -> Result<Value, CallError> {
        self.call(method, payload, Duration::from_secs(30), true).await
    }

    /// Send with MarkdownV2, falling back to plain text when the parser refuses it.
    async fn send_formatted(&self, method: &str, mut payload: Value, text: &str) -> Result<Value, CallError> {
        payload["text"] = json!(markdown::format(text));
        payload["parse_mode"] = json!("MarkdownV2");
        match self.call_short(method, payload.clone()).await {
            Err(CallError::Api(e)) if markdown::is_parse_error(&e) => {
                payload.as_object_mut().unwrap().remove("parse_mode");
                payload["text"] = json!(text);
                self.call_short(method, payload).await
            }
            other => other,
        }
    }

    async fn edit_payload(&self, payload: Value, text: &str) -> bool {
        match self.send_formatted("editMessageText", payload, text).await {
            Ok(_) => true,
            Err(CallError::Api(e)) if e.contains("message is not modified") => true,
            Err(CallError::Flood { wait, .. }) => {
                tracing::warn!(
                    "telegram edit is rate limited for {wait:.1}s; the rest goes as a new message"
                );
                false
            }
            Err(e) => {
                tracing::debug!("telegram edit failed: {e}");
                false
            }
        }
    }

    /// Hand `inbound` to the runner. False when there is none (any more).
    fn deliver(&self, inbound: Inbound) -> bool {
        self.inbox.lock().unwrap().as_ref().is_some_and(|inbox| inbox.send(inbound).is_ok())
    }

    /// Handle one update, once: an unconfirmed one comes again, and over a webhook two copies of
    /// it may come at the same time. False when nobody took it, so it should come again.
    pub async fn handle_update(&self, update: &Value) -> bool {
        let Some(update_id) = update.get("update_id").and_then(Value::as_i64) else { return true };
        self.offset.fetch_max(update_id + 1, Ordering::SeqCst);
        let bot_id = self.bot_id.read().unwrap().clone();
        if !self.receipts.lock().unwrap().claim(&bot_id, update_id) {
            tracing::info!("Telegram redelivered update {update_id}, which was already handled; skipping it");
            return true;
        }
        let taken = if let Some(callback) = update.get("callback_query") {
            self.handle_callback(callback).await
        } else if let Some(reaction) = update.get("message_reaction") {
            reaction_inbound(reaction).is_none_or(|inbound| self.deliver(inbound))
        } else if let Some(stopped) = update.get("stopped_message_generation") {
            self.generation_stopped(stopped)
        } else {
            self.to_event(update).is_none_or(|event| self.deliver(Inbound::Message(event)))
        };
        if !taken {
            self.receipts.lock().unwrap().release(&bot_id, update_id);
        }
        taken
    }

    /// The user pressed a draft's stop button (`stopped_message_generation`). The update carries
    /// no sender, so only a draft this adapter is streaming now can be stopped: its id ties it
    /// to the turn that showed the button.
    fn generation_stopped(&self, stopped: &Value) -> bool {
        let chat_id = id_text(stopped.pointer("/chat/id"));
        let Some(draft_id) = stopped.get("draft_id").and_then(Value::as_i64) else { return true };
        let source = self.drafts.lock().unwrap().remove(&(chat_id.clone(), draft_id));
        source.is_none_or(|source| {
            tracing::info!("telegram: the user stopped the answer being written in {chat_id}");
            self.deliver(Inbound::Stop { source })
        })
    }

    async fn handle_callback(&self, callback: &Value) -> bool {
        let callback_id = id_text(callback.get("id"));
        let data = callback.get("data").and_then(Value::as_str).unwrap_or("").to_string();
        if !crate::controls::is_runner_callback(&data) {
            self.answer_callback(&callback_id, "Unsupported action.").await;
            return true;
        }
        let message = callback.get("message").cloned().unwrap_or(Value::Null);
        let (Some(chat), Some(sender)) = (message.get("chat"), callback.get("from")) else {
            self.answer_callback(&callback_id, "Invalid selection.").await;
            return true;
        };
        let source = SessionSource {
            platform: "telegram".into(),
            chat_id: id_text(chat.get("id")),
            user_id: id_text(sender.get("id")),
            user_name: person_name(sender),
            chat_type: chat_type(chat.get("type").and_then(Value::as_str).unwrap_or("")),
            thread_id: message
                .get("message_thread_id")
                .map(crate::store::value_text)
                .filter(|t| !t.is_empty()),
            chat_name: chat.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
        };
        let message_id = id_text(message.get("message_id"));
        self.deliver(Inbound::Callback(CallbackEvent { source, callback_id, data, message_id }))
    }

    /// A Bot API update as a message; `None` for updates the agent should not see.
    pub fn to_event(&self, update: &Value) -> Option<MessageEvent> {
        let message = update.get("message")?;
        let chat = message.get("chat")?;
        let sender = message.get("from").cloned().unwrap_or(Value::Null);
        if sender.get("is_bot").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let mut text = message
            .get("text")
            .or_else(|| message.get("caption"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let attachments = attachments_of(message);
        if text.is_empty() && attachments.is_empty() {
            return None;
        }
        let kind = chat_type(chat.get("type").and_then(Value::as_str).unwrap_or(""));
        let username = self.bot_username();
        if text.starts_with('/') {
            let (command, rest) = text.split_once(' ').unwrap_or((&text, ""));
            let (name, target) = command.split_once('@').unwrap_or((command, ""));
            if !target.is_empty() && !username.is_empty() && target != username {
                return None; // a command addressed to another bot
            }
            text = format!("{name} {rest}").trim().to_string();
        } else if kind != ChatType::Dm {
            let mention = if username.is_empty() { String::new() } else { format!("@{username}") };
            let replied_to_bot = !username.is_empty()
                && message.pointer("/reply_to_message/from/username").and_then(Value::as_str)
                    == Some(username.as_str());
            if !mention.is_empty() && text.contains(&mention) {
                text = text.replace(&mention, "").trim().to_string();
            } else if !replied_to_bot {
                return None; // ordinary group chatter is not for the agent
            }
        }
        let message_id = id_text(message.get("message_id"));
        Some(MessageEvent {
            text,
            source: SessionSource {
                platform: "telegram".into(),
                chat_id: id_text(chat.get("id")),
                user_id: id_text(sender.get("id")),
                user_name: person_name(&sender),
                chat_type: kind,
                thread_id: message
                    .get("message_thread_id")
                    .map(crate::store::value_text)
                    .filter(|t| !t.is_empty()),
                chat_name: chat.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
            },
            reply_to: Some(message_id.clone()).filter(|m| !m.is_empty()),
            message_id,
            attachments,
        })
    }

    async fn poll(self: Arc<Self>) {
        let mut conflicts = 0;
        while !self.stop.is_cancelled() {
            let payload = json!({
                "offset": self.offset.load(Ordering::SeqCst),
                "timeout": self.poll_timeout,
                "allowed_updates": ALLOWED_UPDATES,
            });
            let result = tokio::select! {
                _ = self.stop.cancelled() => return,
                r = self.call("getUpdates", payload, Duration::from_secs(self.poll_timeout + 10), true) => r,
            };
            let error = match result {
                Ok(updates) => {
                    conflicts = 0;
                    for update in updates.as_array().into_iter().flatten() {
                        self.handle_update(update).await;
                    }
                    self.receipts.lock().unwrap().flush();
                    continue;
                }
                Err(error) => error,
            };
            if matches!(error, CallError::Conflict(_)) {
                conflicts += 1;
                tracing::warn!("another getUpdates session holds the Telegram token ({conflicts} in a row)");
            }
            let wait = poll_pause(&error, conflicts);
            tracing::warn!("Telegram polling failed; again in {wait:.0}s: {error}");
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = tokio::time::sleep(clite_core::seconds(wait)) => {}
            }
        }
    }

    async fn identify(&self) -> anyhow::Result<()> {
        let me = self.call_short("getMe", json!({})).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        *self.bot_username.write().unwrap() =
            me.get("username").and_then(Value::as_str).unwrap_or("").to_string();
        let bot_id = id_text(me.get("id"));
        self.receipts.lock().unwrap().load(&bot_id);
        *self.bot_id.write().unwrap() = bot_id;
        Ok(())
    }

    async fn connect_webhook(&self) -> anyhow::Result<()> {
        // A webhook without a secret takes forged updates from anyone who finds the url
        // (GHSA-3vpc-7q5r-276h), so it is refused before anything is registered.
        let Some(secret) = self.paths.secret(&self.webhook_secret_env) else {
            anyhow::bail!(
                "telegram.webhook.url is set but {} is not; a webhook without a secret token accepts forged updates (GHSA-3vpc-7q5r-276h)",
                self.webhook_secret_env
            );
        };
        self.identify().await?;
        // Known first: updates may come before Telegram has answered this call.
        *self.webhook_secret.write().unwrap() = Some(secret.clone());
        self.call_short(
            "setWebhook",
            json!({
                "url": self.webhook_url,
                "secret_token": secret,
                "drop_pending_updates": self.drop_pending_updates,
                "allowed_updates": ALLOWED_UPDATES,
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        self.webhook_mode.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn multipart(
        &self,
        fields: &[(&str, String)],
        file_field: &str,
        file_name: &str,
        data: &[u8],
    ) -> (String, Vec<u8>) {
        crate::http::multipart(fields, file_field, file_name, data)
    }
}

impl TelegramAdapter {
    /// One multipart upload (`sendDocument`, `sendVoice`, `sendAudio`).
    #[allow(clippy::too_many_arguments)]
    async fn upload(
        &self,
        method: &str,
        field: &str,
        name: &str,
        chat_id: &str,
        target: &Path,
        caption: &str,
        thread_id: Option<&str>,
        duration: Option<u64>,
    ) -> SendResult {
        let data = match tokio::fs::read(target).await {
            Ok(data) => data,
            Err(_) => return SendResult::failed(format!("no file at {}", target.display())),
        };
        let mut fields = vec![("chat_id", chat_id.to_string())];
        if !caption.is_empty() {
            let chars: Vec<char> = caption.chars().collect();
            let fit = fitting_prefix(&chars, MAX_CAPTION_LENGTH, &|t: &str| utf16_len(t));
            fields.push(("caption", chars[..fit].iter().collect()));
        }
        if let Some(thread) = thread_id {
            fields.push(("message_thread_id", thread.to_string()));
        }
        if let Some(seconds) = duration {
            fields.push(("duration", seconds.to_string()));
        }
        let (boundary, body) = self.multipart(&fields, field, name, &data);
        let url = format!("{}/bot{}/{method}", self.base_url, self.token);
        let response = self
            .network
            .send(&self.client, |client| {
                client
                    .post(&url)
                    .timeout(Duration::from_secs(120))
                    .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                    .body(body.clone())
            })
            .await;
        let parsed = match response {
            Ok(r) => r.json::<Value>().await.map_err(|e| self.scrub(&e.without_url().to_string())),
            Err(e) => Err(self.scrub(&e.without_url().to_string())),
        };
        match parsed {
            Ok(body) if body.get("ok").and_then(Value::as_bool) == Some(true) => {
                SendResult::ok(id_text(body.pointer("/result/message_id")))
            }
            Ok(body) => SendResult::failed(
                self.scrub(body.get("description").and_then(Value::as_str).unwrap_or("upload refused")),
            ),
            Err(e) => SendResult::failed(e),
        }
    }
}

/// A reaction on a message (`message_reaction`) for the runner; `None` for a bot's reaction,
/// an anonymous one, or one taken back (it says nothing new).
pub fn reaction_inbound(reaction: &Value) -> Option<Inbound> {
    let chat = reaction.get("chat").filter(|c| c.is_object())?;
    let user = reaction.get("user").filter(|u| u.is_object())?;
    if user.get("is_bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let emojis: Vec<String> = reaction
        .get("new_reaction")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("emoji"))
        .filter_map(|item| item.get("emoji").and_then(Value::as_str))
        .filter(|emoji| !emoji.is_empty())
        .map(str::to_string)
        .collect();
    if emojis.is_empty() {
        return None;
    }
    let source = SessionSource {
        platform: "telegram".into(),
        chat_id: id_text(chat.get("id")),
        user_id: id_text(user.get("id")),
        user_name: person_name(user),
        chat_type: chat_type(chat.get("type").and_then(Value::as_str).unwrap_or("")),
        thread_id: None,
        chat_name: chat.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
    };
    Some(Inbound::Reaction { source, message_id: id_text(reaction.get("message_id")), emojis })
}

fn attachments_of(message: &Value) -> Vec<Attachment> {
    let size = |v: &Value| v.get("file_size").and_then(Value::as_u64);
    let file_id = |v: &Value| id_text(v.get("file_id"));
    let mut found = Vec::new();
    if let Some(largest) = message.get("photo").and_then(Value::as_array).and_then(|p| {
        p.iter().max_by_key(|s| {
            s.get("file_size").or_else(|| s.get("width")).and_then(Value::as_u64).unwrap_or(0)
        })
    }) {
        found.push(Attachment {
            kind: "image".into(),
            file_id: file_id(largest),
            file_name: "photo.jpg".into(),
            size: size(largest),
            ..Attachment::default()
        });
    }
    if let Some(document) = message.get("document") {
        found.push(Attachment {
            kind: "document".into(),
            file_id: file_id(document),
            file_name: document.get("file_name").and_then(Value::as_str).unwrap_or("document").into(),
            mime_type: document.get("mime_type").and_then(Value::as_str).unwrap_or("").into(),
            size: size(document),
        });
    }
    for (key, kind, default) in
        [("voice", "voice", "voice.ogg"), ("audio", "audio", ""), ("video", "video", "")]
    {
        if let Some(entry) = message.get(key) {
            let name =
                entry.get("file_name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_string);
            found.push(Attachment {
                kind: kind.into(),
                file_id: file_id(entry),
                file_name: name.unwrap_or_else(|| {
                    if default.is_empty() { format!("{key}.bin") } else { default.into() }
                }),
                mime_type: entry.get("mime_type").and_then(Value::as_str).unwrap_or("").into(),
                size: size(entry),
            });
        }
    }
    found
}

#[async_trait]
impl Platform for TelegramAdapter {
    fn name(&self) -> &str {
        "telegram"
    }
    fn max_message_length(&self) -> usize {
        MAX_MESSAGE_LENGTH
    }
    /// The Bot API caps inline button text at 64 bytes; counting bytes stays within it.
    fn max_button_label_bytes(&self) -> Option<usize> {
        Some(64)
    }
    /// UTF-16 code units, the unit the Bot API counts its 4096 limit in.
    fn measure(&self, text: &str) -> usize {
        utf16_len(text)
    }
    fn allowed_users(&self) -> HashSet<String> {
        self.allowed.clone()
    }

    async fn connect(self: Arc<Self>, inbox: Inbox) -> anyhow::Result<()> {
        if self.token.is_empty() {
            anyhow::bail!("{TOKEN_ENV} is not set; add it to .env");
        }
        *self.inbox.lock().unwrap() = Some(inbox);
        if !self.webhook_url.is_empty() {
            return self.connect_webhook().await;
        }
        self.identify().await?;
        // A cosmetic call: a refused menu never blocks the chat.
        if let Err(e) = self
            .call("setMyCommands", json!({"commands": command_menu()}), Duration::from_secs(15), false)
            .await
        {
            tracing::warn!("Telegram command menu registration failed: {e}");
        }
        let task = tokio::spawn(self.clone().poll());
        *self.poller.lock().unwrap() = Some(task);
        Ok(())
    }

    async fn disconnect(&self) {
        self.stop.cancel();
        let task = self.poller.lock().unwrap().take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(self.poll_timeout + 5), task).await;
        }
        if self.webhook_mode.swap(false, Ordering::SeqCst)
            && let Err(e) = self.post("deleteWebhook", &json!({}), Duration::from_secs(15)).await
        {
            tracing::warn!("could not remove the Telegram webhook: {e}");
        }
        self.receipts.lock().unwrap().flush();
        *self.inbox.lock().unwrap() = None;
    }

    async fn send(&self, chat_id: &str, text: &str, options: SendOptions) -> SendResult {
        let mut payload = json!({"chat_id": id_value(chat_id)});
        if let Some(reply_to) = options.reply_to.as_deref().and_then(|r| r.parse::<i64>().ok()) {
            payload["reply_parameters"] =
                json!({"message_id": reply_to, "allow_sending_without_reply": true});
        }
        if let Some(thread) = options.thread_id.as_deref().and_then(|t| t.parse::<i64>().ok()) {
            payload["message_thread_id"] = json!(thread);
        }
        if let Some(buttons) = options.buttons.as_ref().filter(|b| !b.is_empty()) {
            payload["reply_markup"] = json!({"inline_keyboard": keyboard_json(buttons)});
        }
        match self.send_formatted("sendMessage", payload, text).await {
            Ok(result) => SendResult::ok(id_text(result.get("message_id"))),
            Err(e) => e.into(),
        }
    }

    async fn send_typing(&self, chat_id: &str, thread_id: Option<&str>) {
        let mut payload = json!({"chat_id": id_value(chat_id), "action": "typing"});
        if let Some(thread) = thread_id.and_then(|t| t.parse::<i64>().ok()) {
            payload["message_thread_id"] = json!(thread);
        }
        let _ = self.call("sendChatAction", payload, Duration::from_secs(10), false).await;
    }

    fn can_edit(&self) -> bool {
        true
    }
    async fn edit(&self, chat_id: &str, message_id: &str, text: &str) -> bool {
        self.edit_payload(json!({"chat_id": id_value(chat_id), "message_id": id_value(message_id)}), text)
            .await
    }
    fn streams_answers(&self) -> bool {
        self.streaming
    }
    /// Drafts work in private chats only, whose id is the user's and so positive, and only with
    /// `draft_streaming: true` (otherwise `streaming` decides about edits).
    fn can_draft(&self, chat_id: &str) -> bool {
        self.draft_streaming
            && !self.drafts_unsupported.load(Ordering::SeqCst)
            && chat_id.parse::<i64>().is_ok_and(|id| id > 0)
    }

    async fn send_draft(&self, source: &SessionSource, draft_id: i64, text: &str) -> bool {
        let Ok(chat) = source.chat_id.parse::<i64>() else { return false };
        let mut payload = json!({
            "chat_id": chat,
            "draft_id": draft_id,
            "text": markdown::format(text),
            "parse_mode": "MarkdownV2",
            "can_stop": true,
            "keep_on_stop": true,
        });
        if let Some(thread) = source.thread_id.as_deref().and_then(|t| t.parse::<i64>().ok()) {
            payload["message_thread_id"] = json!(thread);
        }
        self.drafts.lock().unwrap().insert((source.chat_id.clone(), draft_id), source.clone());
        let timeout = Duration::from_secs(10);
        let mut outcome = self.call("sendMessageDraft", payload.clone(), timeout, false).await;
        if let Err(CallError::Api(e)) = &outcome
            && markdown::is_parse_error(e)
        {
            payload.as_object_mut().unwrap().remove("parse_mode");
            payload["text"] = json!(text);
            outcome = self.call("sendMessageDraft", payload, timeout, false).await;
        }
        match outcome {
            Ok(_) => true,
            // Over the draft rate limit: the rest grows by edits.
            Err(CallError::Flood { .. }) => false,
            Err(e) => {
                let error = e.to_string();
                if error.trim_end().ends_with(": Not Found") {
                    // A Bot API without drafts: stop trying.
                    self.drafts_unsupported.store(true, Ordering::SeqCst);
                }
                tracing::info!("telegram draft refused ({error}); streaming by edits instead");
                self.end_draft(&source.chat_id, draft_id);
                false
            }
        }
    }

    fn end_draft(&self, chat_id: &str, draft_id: i64) {
        self.drafts.lock().unwrap().remove(&(chat_id.to_string(), draft_id));
    }

    fn can_send_buttons(&self) -> bool {
        true
    }
    async fn edit_with_buttons(
        &self,
        chat_id: &str,
        message_id: &str,
        text: &str,
        keyboard: Keyboard,
    ) -> bool {
        let payload = json!({
            "chat_id": id_value(chat_id),
            "message_id": id_value(message_id),
            "reply_markup": {"inline_keyboard": keyboard_json(&keyboard)},
        });
        self.edit_payload(payload, text).await
    }
    async fn set_buttons(&self, chat_id: &str, message_id: &str, keyboard: Keyboard) -> bool {
        let payload = json!({
            "chat_id": id_value(chat_id),
            "message_id": id_value(message_id),
            "reply_markup": {"inline_keyboard": keyboard_json(&keyboard)},
        });
        self.call("editMessageReplyMarkup", payload, Duration::from_secs(15), true).await.is_ok()
    }
    /// `setMessageReaction`. A chat that refuses is left alone from then on; one that could not
    /// be reached is tried again next time.
    async fn react(&self, chat_id: &str, message_id: &str, emoji: Option<&str>) -> bool {
        let Ok(message) = message_id.parse::<i64>() else { return false };
        if self.no_reactions.lock().unwrap().contains(chat_id) {
            return false;
        }
        let reaction: Vec<Value> = emoji.into_iter().map(|e| json!({"type": "emoji", "emoji": e})).collect();
        let payload = json!({"chat_id": id_value(chat_id), "message_id": message, "reaction": reaction});
        match self.call("setMessageReaction", payload, Duration::from_secs(10), false).await {
            Ok(_) => true,
            Err(CallError::Api(e)) => {
                tracing::info!(
                    "Telegram refused a read receipt in chat {chat_id}; not trying there again: {e}"
                );
                self.no_reactions.lock().unwrap().insert(chat_id.to_string());
                false
            }
            Err(e) => {
                tracing::debug!("Telegram read receipt not set: {e}");
                false
            }
        }
    }
    async fn answer_callback(&self, callback_id: &str, text: &str) {
        if callback_id.is_empty() {
            return;
        }
        let mut payload = json!({"callback_query_id": callback_id});
        if !text.is_empty() {
            payload["text"] = json!(text.chars().take(MAX_CALLBACK_ANSWER).collect::<String>());
        }
        let _ = self.call("answerCallbackQuery", payload, Duration::from_secs(10), false).await;
    }

    async fn send_file(
        &self,
        chat_id: &str,
        path: &str,
        caption: &str,
        thread_id: Option<&str>,
    ) -> SendResult {
        let target = Path::new(path);
        let name =
            target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        self.upload("sendDocument", "document", &name, chat_id, target, caption, thread_id, None).await
    }

    /// `.ogg`/`.opus` goes as a voice bubble, `.mp3`/`.m4a` as audio; with ffmpeg on PATH any
    /// other format is transcoded to Ogg/Opus first. The clip's length is sent when it can be
    /// read, since Telegram shows `0:00` otherwise.
    async fn send_voice(&self, chat_id: &str, path: &str, thread_id: Option<&str>) -> SendResult {
        let mut target = PathBuf::from(path);
        if !target.is_file() {
            return SendResult::failed(format!("no file at {path}"));
        }
        let mut transcoded = None;
        if !crate::voice::VOICE_EXTENSIONS.contains(&crate::voice::extension_of(&target).as_str())
            && let Some(ogg) = crate::voice::transcode_to_ogg_opus(&target).await
        {
            target = ogg.clone();
            transcoded = Some(ogg);
        }
        let duration = crate::voice::duration_seconds(&target);
        let extension = crate::voice::extension_of(&target);
        let result = if crate::voice::VOICE_EXTENSIONS.contains(&extension.as_str()) {
            self.upload("sendVoice", "voice", "voice.ogg", chat_id, &target, "", thread_id, duration).await
        } else if crate::voice::AUDIO_EXTENSIONS.contains(&extension.as_str()) {
            let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            self.upload("sendAudio", "audio", &name, chat_id, &target, "", thread_id, duration).await
        } else {
            let shown =
                if extension.is_empty() { "that format".to_string() } else { format!(".{extension}") };
            SendResult::failed(format!("Telegram cannot play {shown} as voice or audio"))
        };
        if let Some(temp) = transcoded {
            let _ = std::fs::remove_file(temp);
        }
        result
    }

    async fn fetch_attachment(&self, file_id: &str, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
        if file_id.is_empty() {
            anyhow::bail!("the file has no id to download");
        }
        let info = self
            .call_short("getFile", json!({"file_id": file_id}))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if info.get("file_size").and_then(Value::as_u64).is_some_and(|s| s > max_bytes) {
            anyhow::bail!("the file is larger than the {max_bytes} byte limit");
        }
        let Some(file_path) = info.get("file_path").and_then(Value::as_str).filter(|p| !p.is_empty()) else {
            anyhow::bail!("Telegram did not return a path for the file");
        };
        let url = format!("{}/file/bot{}/{file_path}", self.base_url, self.token);
        let response = self
            .network
            .send(&self.client, |client| client.get(&url).timeout(Duration::from_secs(60)))
            .await
            .map_err(|e| {
                anyhow::anyhow!("could not download the file: {}", self.scrub(&e.without_url().to_string()))
            })?;
        if !response.status().is_success() {
            anyhow::bail!("could not download the file: HTTP {}", response.status().as_u16());
        }
        let mut data = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                anyhow::anyhow!("could not download the file: {}", self.scrub(&e.without_url().to_string()))
            })?;
            data.extend_from_slice(&chunk);
            if data.len() as u64 > max_bytes {
                anyhow::bail!("the file is larger than the {max_bytes} byte limit");
            }
        }
        Ok(data)
    }

    /// One webhook POST. The secret Telegram echoes back is compared in constant time and a
    /// mismatch refused before the body is parsed; a valid update runs off the HTTP request.
    async fn handle_webhook(&self, body: &[u8], secret: Option<&str>) -> (u16, bool) {
        let expected = self.webhook_secret.read().unwrap().clone();
        let Some(expected) = expected else { return (403, false) };
        let given = secret.unwrap_or("");
        if !bool::from(given.as_bytes().ct_eq(expected.as_bytes())) {
            return (403, false);
        }
        let Ok(update) = serde_json::from_slice::<Value>(body) else { return (400, false) };
        if !update.is_object() {
            return (400, false);
        }
        let taken = self.handle_update(&update).await;
        self.receipts.lock().unwrap().flush();
        if taken { (200, true) } else { (503, false) }
    }
}

#[cfg(test)]
mod tests;
