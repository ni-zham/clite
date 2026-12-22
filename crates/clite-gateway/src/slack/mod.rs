//! Slack adapter: Socket Mode for what comes in, the Web API for what goes out (port of
//! `platforms/slack.py`, with buttons, edits, files and Slack's own text format added).
//!
//! ```yaml
//! gateway:
//!   platforms:
//!     slack:
//!       enabled: true
//!       allowed_users: ["U12345678"]   # Slack member ids
//!       streaming: false
//! ```
//!
//! `.env` needs `SLACK_APP_TOKEN` (xapp-, with connections:write) and `SLACK_BOT_TOKEN` (xoxb-,
//! with chat:write, app_mentions:read, im:history, channels:history, files:read, files:write).
//! In a channel the bot answers only when mentioned, in a thread under that message; in a
//! direct message it answers everything. `base_url` points it at a test server.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::{Config, Paths};
use futures::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::event::{
    Attachment, CallbackEvent, ChatType, Inbound, Keyboard, MessageEvent, SendResult, SessionSource,
};
use crate::http::CallFailed;
use crate::platform::{Backoff, Inbox, Platform, SendOptions, allowed_users_of};
use crate::split::{char_count, split_message};

pub const APP_TOKEN_ENV: &str = "SLACK_APP_TOKEN";
pub const BOT_TOKEN_ENV: &str = "SLACK_BOT_TOKEN";
pub const DEFAULT_BASE_URL: &str = "https://slack.com/api";
pub const MAX_MESSAGE_LENGTH: usize = 4000;
/// A section block holds at most 3000 characters.
const MAX_SECTION: usize = 3000;
const MAX_LABEL: usize = 75;
const MAX_VALUE: usize = 2000;
const FILE_HOSTS: &[&str] = &["files.slack.com"];
pub const DEFAULT_UPLOAD_LIMIT: u64 = 50 * 1024 * 1024;
/// How many delivered messages are remembered against Slack's retries and double events.
const SEEN_CAPACITY: usize = 2000;
/// How many sent messages keep their text, so buttons can be hung on them later.
const SENT_CAPACITY: usize = 200;
/// How long opening a connection may take.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a connection is asked whether it is still there. One that says nothing for three
/// times as long is dead, even when nobody closed it (the network went away, the machine slept).
const PING_EVERY: Duration = Duration::from_secs(30);

fn text_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Escape what Slack reads as markup: `&`, `<` and `>`.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Markdown as Slack's mrkdwn: `**bold**` to `*bold*`, `[text](url)` to `<url|text>`, a heading
/// to a bold line. Code spans and fences are the same in both and are left alone.
pub fn to_mrkdwn(text: &str) -> String {
    static BOLD: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\*\*(.+?)\*\*").unwrap());
    static LINK: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\((https?://[^\s)]+)\)").unwrap());
    static HEADING: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^#{1,6}\s+(.+?)\s*#*$").unwrap());
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.split('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push(escape(line));
            continue;
        }
        if in_fence {
            out.push(escape(line));
            continue;
        }
        // Code spans keep their text; only the parts between them are converted.
        let mut converted = String::new();
        for (index, part) in line.split('`').enumerate() {
            if index > 0 {
                converted.push('`');
            }
            if index % 2 == 1 {
                converted.push_str(&escape(part));
                continue;
            }
            let part = escape(part);
            let part = LINK.replace_all(&part, "<$2|$1>");
            let part = BOLD.replace_all(&part, "*$1*");
            converted.push_str(&part);
        }
        let converted = match HEADING.captures(&converted) {
            Some(c) => format!("*{}*", c[1].trim_matches('*')),
            None => converted,
        };
        out.push(converted);
    }
    out.join("\n")
}

/// The blocks of a message with buttons: its text in sections, then one actions block per row.
/// Copy buttons have no Slack form and are left out.
pub fn blocks_json(text: &str, keyboard: &Keyboard) -> Value {
    let mut blocks = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    for piece in chars.chunks(MAX_SECTION) {
        let piece: String = piece.iter().collect();
        if !piece.trim().is_empty() {
            blocks.push(json!({"type": "section", "text": {"type": "mrkdwn", "text": piece}}));
        }
    }
    for (r, row) in keyboard.iter().enumerate() {
        let elements: Vec<Value> = row
            .iter()
            .enumerate()
            .filter_map(|(b, button)| {
                let data =
                    button.data.as_deref().filter(|d| !d.is_empty() && d.chars().count() <= MAX_VALUE)?;
                let mut element = json!({
                    "type": "button",
                    "text": {"type": "plain_text", "text": clip(&button.text, MAX_LABEL)},
                    "action_id": format!("clite_{r}_{b}"),
                    "value": data,
                });
                if data.ends_with(":deny") {
                    element["style"] = json!("danger");
                }
                Some(element)
            })
            .collect();
        if !elements.is_empty() {
            blocks.push(json!({"type": "actions", "elements": elements}));
        }
    }
    Value::Array(blocks)
}

fn has_buttons(keyboard: &Keyboard) -> bool {
    keyboard.iter().flatten().any(|b| b.data.as_deref().is_some_and(|d| !d.is_empty()))
}

fn attachments_of(event: &Value) -> Vec<Attachment> {
    event
        .get("files")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|f| {
                    let url = f
                        .get("url_private_download")
                        .or_else(|| f.get("url_private"))
                        .and_then(Value::as_str)?;
                    let mime = f.get("mimetype").and_then(Value::as_str).unwrap_or("").to_string();
                    let voice = f.get("subtype").and_then(Value::as_str) == Some("slack_audio");
                    Some(Attachment {
                        kind: if voice { "voice".into() } else { crate::http::kind_of(&mime).into() },
                        file_id: url.to_string(),
                        file_name: f.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                        mime_type: mime,
                        size: f.get("size").and_then(Value::as_u64),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub struct SlackAdapter {
    app_token: String,
    bot_token: String,
    base_url: String,
    streaming: bool,
    upload_limit: u64,
    allowed: HashSet<String>,
    test_host: Option<String>,
    client: reqwest::Client,
    bot_user_id: RwLock<String>,
    seen: Mutex<VecDeque<String>>,
    sent: Mutex<VecDeque<(String, String)>>,
    inbox: Mutex<Option<Inbox>>,
    /// [`PING_EVERY`], shorter in tests.
    ping_every: Duration,
    stop: CancellationToken,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SlackAdapter {
    pub fn from_config(section: &Value, config: &Config, paths: &Paths) -> anyhow::Result<Arc<dyn Platform>> {
        Ok(Self::new(section, config, paths)?)
    }

    pub fn new(section: &Value, _config: &Config, paths: &Paths) -> anyhow::Result<Arc<SlackAdapter>> {
        let base_url = section
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(DEFAULT_BASE_URL)
            .to_string();
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|e| anyhow::anyhow!("slack base_url {base_url:?} is not a URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!("Slack base_url needs an http:// or https:// host");
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        Ok(Arc::new(SlackAdapter {
            app_token: paths.secret(APP_TOKEN_ENV).unwrap_or_default(),
            bot_token: paths.secret(BOT_TOKEN_ENV).unwrap_or_default(),
            test_host: crate::http::test_host(&base_url, DEFAULT_BASE_URL),
            base_url: base_url.trim_end_matches('/').to_string(),
            streaming: section.get("streaming").and_then(Value::as_bool).unwrap_or(false),
            upload_limit: section
                .get("max_upload_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_UPLOAD_LIMIT),
            allowed: allowed_users_of(section),
            client,
            bot_user_id: RwLock::new(String::new()),
            seen: Mutex::new(VecDeque::new()),
            sent: Mutex::new(VecDeque::new()),
            inbox: Mutex::new(None),
            ping_every: PING_EVERY,
            stop: CancellationToken::new(),
            task: Mutex::new(None),
        }))
    }

    fn scrub(&self, text: &str) -> String {
        let mut text = text.to_string();
        for token in [&self.app_token, &self.bot_token] {
            if !token.is_empty() {
                text = text.replace(token.as_str(), "***");
            }
        }
        clite_tools::gate::redact(&text)
    }

    /// One Web API call as JSON. A 429 is waited out (Retry-After) up to three times.
    async fn web(&self, method: &str, payload: &Value, app_token: bool) -> Result<Value, CallFailed> {
        let token = if app_token { &self.app_token } else { &self.bot_token };
        for _ in 0..4 {
            let response = self
                .client
                .post(format!("{}/{method}", self.base_url))
                .bearer_auth(token)
                .json(payload)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|e| {
                    let e = e.without_url();
                    CallFailed::network(&e, format!("Slack network error: {}", self.scrub(&e.to_string())))
                })?;
            if response.status().as_u16() == 429 {
                let wait = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(1.0)
                    .clamp(0.0, 60.0);
                tokio::time::sleep(clite_core::seconds(wait)).await;
                continue;
            }
            let status = response.status().as_u16();
            let body: Value = response.json().await.unwrap_or_else(|_| json!({}));
            if body.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(body);
            }
            let error = body
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or(format!("HTTP {status}"));
            return Err(self.scrub(&format!("Slack {method} failed: {error}")).into());
        }
        Err(format!("Slack kept rate-limiting {method}").into())
    }

    fn deliver(&self, inbound: Inbound) {
        if let Some(inbox) = self.inbox.lock().unwrap().as_ref() {
            let _ = inbox.send(inbound);
        }
    }

    /// `true` the first time a message (channel and timestamp) comes by. Slack sends a mention
    /// both as `message` and as `app_mention`, and retries what it thinks was missed.
    fn first_sight(&self, key: &str) -> bool {
        let mut seen = self.seen.lock().unwrap();
        if seen.iter().any(|k| k == key) {
            return false;
        }
        seen.push_back(key.to_string());
        while seen.len() > SEEN_CAPACITY {
            seen.pop_front();
        }
        true
    }

    fn remember_sent(&self, ts: &str, text: &str) {
        let mut sent = self.sent.lock().unwrap();
        sent.push_back((ts.to_string(), text.to_string()));
        while sent.len() > SENT_CAPACITY {
            sent.pop_front();
        }
    }

    fn sent_text(&self, ts: &str) -> Option<String> {
        self.sent.lock().unwrap().iter().rev().find(|(t, _)| t == ts).map(|(_, text)| text.clone())
    }

    /// An Events API event as a message, or `None` when the bot should stay quiet.
    pub fn message_event(&self, event: &Value) -> Option<MessageEvent> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "message" && kind != "app_mention" {
            return None;
        }
        let subtype = event.get("subtype").and_then(Value::as_str).unwrap_or("");
        if !subtype.is_empty() && subtype != "file_share" && subtype != "thread_broadcast" {
            return None;
        }
        let user = text_of(event.get("user"));
        let bot = self.bot_user_id.read().unwrap().clone();
        if user.is_empty() || user == bot || event.get("bot_id").is_some() {
            return None;
        }
        let channel = text_of(event.get("channel"));
        let ts = text_of(event.get("ts"));
        let mut text = event.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let direct =
            event.get("channel_type").and_then(Value::as_str) == Some("im") || channel.starts_with('D');
        let thread_ts = event.get("thread_ts").and_then(Value::as_str).map(str::to_string);
        let thread_id = if direct {
            thread_ts
        } else {
            let tag = format!("<@{bot}>");
            let mentioned = kind == "app_mention" || (!bot.is_empty() && text.contains(&tag));
            if !mentioned {
                return None;
            }
            if !bot.is_empty() {
                text = text.replace(&tag, "");
            }
            text = text.trim().to_string();
            Some(thread_ts.unwrap_or_else(|| ts.clone()))
        };
        if !self.first_sight(&format!("{channel}:{ts}")) {
            return None;
        }
        Some(MessageEvent {
            text: unescape(&text),
            source: SessionSource {
                platform: "slack".into(),
                chat_id: channel,
                user_id: user,
                user_name: String::new(),
                chat_type: if direct { ChatType::Dm } else { ChatType::Group },
                thread_id,
                chat_name: String::new(),
            },
            message_id: ts,
            reply_to: None,
            attachments: attachments_of(event),
        })
    }

    /// A `block_actions` payload: one press on one of our buttons.
    pub fn callback_event(&self, payload: &Value) -> Option<CallbackEvent> {
        if payload.get("type").and_then(Value::as_str) != Some("block_actions") {
            return None;
        }
        let action = payload.get("actions").and_then(Value::as_array).and_then(|a| a.first())?;
        let channel =
            text_of(payload.pointer("/channel/id").or_else(|| payload.pointer("/container/channel_id")));
        let user = text_of(payload.pointer("/user/id"));
        let message_ts =
            text_of(payload.pointer("/container/message_ts").or_else(|| payload.pointer("/message/ts")));
        let thread = payload
            .pointer("/container/thread_ts")
            .or_else(|| payload.pointer("/message/thread_ts"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let direct = channel.starts_with('D');
        Some(CallbackEvent {
            callback_id: format!("{channel}|{user}|{}", thread.clone().unwrap_or_default()),
            source: SessionSource {
                platform: "slack".into(),
                chat_id: channel,
                user_id: user,
                user_name: payload
                    .pointer("/user/username")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                chat_type: if direct { ChatType::Dm } else { ChatType::Group },
                thread_id: thread,
                chat_name: String::new(),
            },
            data: action.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
            message_id: message_ts,
        })
    }

    fn on_envelope(&self, envelope: &Value) {
        match envelope.get("type").and_then(Value::as_str) {
            Some("events_api") => {
                if let Some(event) = envelope.pointer("/payload/event").and_then(|e| self.message_event(e)) {
                    self.deliver(Inbound::Message(event));
                }
            }
            Some("interactive") => {
                if let Some(event) = envelope.get("payload").and_then(|p| self.callback_event(p)) {
                    self.deliver(Inbound::Callback(event));
                }
            }
            _ => {}
        }
    }

    /// One Socket Mode connection. `Ok(())` when Slack asked to reconnect or the adapter stops.
    async fn session(&self) -> anyhow::Result<()> {
        let opening = async {
            let opened = self.web("apps.connections.open", &json!({}), true).await?;
            let Some(url) = opened.get("url").and_then(Value::as_str) else {
                anyhow::bail!("Slack returned no Socket Mode address");
            };
            match tokio::time::timeout(OPEN_TIMEOUT, tokio_tungstenite::connect_async(url)).await {
                Ok(connected) => Ok(connected?.0),
                Err(_) => anyhow::bail!("Slack did not answer"),
            }
        };
        let Some(socket) = self.stop.run_until_cancelled(opening).await else { return Ok(()) };
        let (mut write, mut read) = socket?.split();
        tracing::info!("Slack Socket Mode connected");
        let mut ping = tokio::time::interval(self.ping_every);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                _ = self.stop.cancelled() => {
                    let _ = write.send(Message::Close(None)).await;
                    return Ok(());
                }
                _ = ping.tick() => {
                    if heard.elapsed() > self.ping_every * 3 {
                        anyhow::bail!("Slack went silent");
                    }
                    write.send(Message::Ping(Default::default())).await?;
                }
                frame = read.next() => {
                    heard = Instant::now();
                    let frame = match frame {
                        None => anyhow::bail!("Slack closed the Socket Mode connection"),
                        Some(frame) => frame?,
                    };
                    match frame {
                        Message::Text(text) => {
                            let Ok(envelope) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                            // Acknowledge first: Slack retries what is not acknowledged in time.
                            if let Some(id) = envelope.get("envelope_id").and_then(Value::as_str) {
                                write.send(Message::text(json!({"envelope_id": id}).to_string())).await?;
                            }
                            if envelope.get("type").and_then(Value::as_str) == Some("disconnect") {
                                return Ok(());
                            }
                            self.on_envelope(&envelope);
                        }
                        Message::Ping(data) => write.send(Message::Pong(data)).await?,
                        Message::Close(_) => anyhow::bail!("Slack closed the Socket Mode connection"),
                        _ => {}
                    }
                }
            }
        }
    }

    async fn run(self: Arc<Self>) {
        let mut backoff = Backoff::default();
        loop {
            let began = Instant::now();
            let why = match self.session().await {
                _ if self.stop.is_cancelled() => return,
                Ok(()) => "Slack asked for a new one".to_string(),
                Err(e) => self.scrub(&e.to_string()),
            };
            let wait = backoff.after(began.elapsed());
            tracing::warn!("the Slack connection ended ({why}); connecting again in {wait:?}");
            if self.stop.run_until_cancelled(tokio::time::sleep(wait)).await.is_none() {
                return;
            }
        }
    }

    async fn update(&self, chat_id: &str, ts: &str, text: &str, keyboard: Option<&Keyboard>) -> bool {
        let formatted = to_mrkdwn(&clip(text, MAX_MESSAGE_LENGTH));
        let mut payload = json!({"channel": chat_id, "ts": ts, "text": formatted});
        if let Some(keyboard) = keyboard {
            payload["blocks"] = blocks_json(&formatted, keyboard);
        }
        match self.web("chat.update", &payload, false).await {
            Ok(_) => {
                self.remember_sent(ts, text);
                true
            }
            Err(e) => {
                tracing::debug!("{e}");
                false
            }
        }
    }
}

/// Slack escapes `&`, `<` and `>` in what users type; the agent reads them plainly.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

#[async_trait]
impl Platform for SlackAdapter {
    fn name(&self) -> &str {
        "slack"
    }
    fn max_message_length(&self) -> usize {
        MAX_MESSAGE_LENGTH
    }
    /// Slack caps a button text at 75 characters; counting bytes stays within it.
    fn max_button_label_bytes(&self) -> Option<usize> {
        Some(75)
    }
    fn allowed_users(&self) -> HashSet<String> {
        self.allowed.clone()
    }

    async fn connect(self: Arc<Self>, inbox: Inbox) -> anyhow::Result<()> {
        if self.app_token.is_empty() {
            anyhow::bail!("the Slack adapter needs {APP_TOKEN_ENV} (xapp-) in .env");
        }
        if self.bot_token.is_empty() {
            anyhow::bail!("the Slack adapter needs {BOT_TOKEN_ENV} (xoxb-) in .env");
        }
        let me = self
            .web("auth.test", &json!({}), false)
            .await
            .map_err(|e| anyhow::anyhow!("could not sign in to Slack with the bot token: {e}"))?;
        *self.bot_user_id.write().unwrap() = text_of(me.get("user_id"));
        tracing::info!("connected to Slack as bot user {}", self.bot_user_id.read().unwrap());
        *self.inbox.lock().unwrap() = Some(inbox);
        let task = tokio::spawn(self.clone().run());
        *self.task.lock().unwrap() = Some(task);
        Ok(())
    }

    async fn disconnect(&self) {
        self.stop.cancel();
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
        *self.inbox.lock().unwrap() = None;
    }

    async fn send(&self, chat_id: &str, text: &str, options: SendOptions) -> SendResult {
        let thread = options.thread_id.clone();
        let chunks = split_message(text, MAX_MESSAGE_LENGTH, &|t: &str| char_count(t));
        let last = chunks.len().saturating_sub(1);
        let mut sent = String::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let formatted = to_mrkdwn(chunk);
            let mut payload = json!({"channel": chat_id, "text": formatted, "unfurl_links": false});
            if let Some(thread) = &thread {
                payload["thread_ts"] = json!(thread);
            }
            if index == last
                && let Some(keyboard) = options.buttons.as_ref().filter(|k| has_buttons(k))
            {
                payload["blocks"] = blocks_json(&formatted, keyboard);
            }
            match self.web("chat.postMessage", &payload, false).await {
                Ok(body) => {
                    sent = text_of(body.get("ts"));
                    self.remember_sent(&sent, chunk);
                }
                // Some of it is there: sending it all again would repeat that.
                Err(e) if index > 0 => return SendResult::failed(e.why),
                Err(e) => return e.into(),
            }
        }
        SendResult::ok(sent)
    }

    fn can_edit(&self) -> bool {
        true
    }
    async fn edit(&self, chat_id: &str, message_id: &str, text: &str) -> bool {
        self.update(chat_id, message_id, text, None).await
    }
    fn streams_answers(&self) -> bool {
        self.streaming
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
        self.update(chat_id, message_id, text, Some(&keyboard)).await
    }
    async fn set_buttons(&self, chat_id: &str, message_id: &str, keyboard: Keyboard) -> bool {
        if !has_buttons(&keyboard) {
            // Only copy buttons, which Slack has no form for.
            return true;
        }
        match self.sent_text(message_id) {
            Some(text) => self.update(chat_id, message_id, &text, Some(&keyboard)).await,
            None => false,
        }
    }
    async fn answer_callback(&self, callback_id: &str, text: &str) {
        let mut parts = callback_id.splitn(3, '|');
        let (Some(channel), Some(user)) = (parts.next(), parts.next()) else { return };
        if text.is_empty() || channel.is_empty() || user.is_empty() {
            return;
        }
        let mut payload = json!({"channel": channel, "user": user, "text": escape(text)});
        if let Some(thread) = parts.next().filter(|t| !t.is_empty()) {
            payload["thread_ts"] = json!(thread);
        }
        if let Err(e) = self.web("chat.postEphemeral", &payload, false).await {
            tracing::debug!("{e}");
        }
    }

    /// Slack's upload in three steps: ask for an upload address, send the bytes there, then
    /// share the file into the chat.
    async fn send_file(
        &self,
        chat_id: &str,
        path: &str,
        caption: &str,
        thread_id: Option<&str>,
    ) -> SendResult {
        let file = Path::new(path);
        let data = match tokio::fs::metadata(file).await {
            Ok(meta) if meta.len() > self.upload_limit => {
                return SendResult::failed(format!(
                    "the file is larger than the {} byte upload limit",
                    self.upload_limit
                ));
            }
            Ok(_) => match tokio::fs::read(file).await {
                Ok(data) => data,
                Err(_) => return SendResult::failed(format!("no file at {path}")),
            },
            Err(_) => return SendResult::failed(format!("no file at {path}")),
        };
        let name =
            file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let asked = self
            .client
            .post(format!("{}/files.getUploadURLExternal", self.base_url))
            .bearer_auth(&self.bot_token)
            .form(&[("filename", name.as_str()), ("length", &data.len().to_string())])
            .timeout(Duration::from_secs(30))
            .send()
            .await;
        let asked: Value = match asked {
            Ok(r) => r.json().await.unwrap_or(Value::Null),
            Err(e) => return SendResult::failed(self.scrub(&e.without_url().to_string())),
        };
        let (Some(upload_url), Some(file_id)) =
            (asked.get("upload_url").and_then(Value::as_str), asked.get("file_id").and_then(Value::as_str))
        else {
            let error = asked.get("error").and_then(Value::as_str).unwrap_or("no upload address");
            return SendResult::failed(self.scrub(&format!("Slack refused the upload: {error}")));
        };
        let uploaded = self
            .client
            .post(upload_url)
            .header("Content-Type", "application/octet-stream")
            .body(data)
            .timeout(Duration::from_secs(120))
            .send()
            .await;
        match uploaded {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => {
                return SendResult::failed(format!(
                    "Slack refused the file bytes (HTTP {})",
                    r.status().as_u16()
                ));
            }
            Err(e) => return SendResult::failed(self.scrub(&e.without_url().to_string())),
        }
        let mut payload = json!({"files": [{"id": file_id, "title": name}], "channel_id": chat_id});
        if !caption.is_empty() {
            payload["initial_comment"] = json!(clip(caption, MAX_MESSAGE_LENGTH));
        }
        if let Some(thread) = thread_id {
            payload["thread_ts"] = json!(thread);
        }
        match self.web("files.completeUploadExternal", &payload, false).await {
            Ok(_) => SendResult::ok(file_id.to_string()),
            Err(e) => e.into(),
        }
    }

    async fn fetch_attachment(&self, file_id: &str, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
        if !crate::http::file_url_allowed(file_id, FILE_HOSTS, self.test_host.as_deref()) {
            anyhow::bail!("the file link does not point at Slack's file server");
        }
        let response = self
            .client
            .get(file_id)
            .bearer_auth(&self.bot_token)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!("could not download the file: {}", self.scrub(&e.without_url().to_string()))
            })?;
        let html = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.starts_with("text/html"));
        if html {
            anyhow::bail!("Slack sent a web page instead of the file; the bot needs the files:read scope");
        }
        crate::http::read_limited(response, max_bytes)
            .await
            .map_err(|e| anyhow::anyhow!("could not download the file: {e}"))
    }
}

#[cfg(test)]
mod tests;
