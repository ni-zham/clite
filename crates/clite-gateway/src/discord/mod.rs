//! Discord adapter: Gateway v10 over a WebSocket for what comes in, the REST API for what goes
//! out (port of `platforms/discord.py`, with buttons, edits and files added).
//!
//! ```yaml
//! gateway:
//!   platforms:
//!     discord:
//!       enabled: true
//!       allowed_users: ["123456789012345678"]   # Discord user ids
//!       streaming: false                          # grow answers in place
//! ```
//!
//! The bot token is `DISCORD_BOT_TOKEN` in `.env`. In the Developer Portal the bot needs the
//! Message Content intent. In a server it answers only when mentioned or replied to; in a
//! direct message it answers everything. `base_url` and `gateway_url` point it at test servers.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::{Config, Paths};
use futures::{SinkExt, StreamExt};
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

pub const TOKEN_ENV: &str = "DISCORD_BOT_TOKEN";
pub const DEFAULT_BASE_URL: &str = "https://discord.com/api/v10";
pub const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
pub const MAX_MESSAGE_LENGTH: usize = 2000;
/// GUILDS, GUILD_MESSAGES, DIRECT_MESSAGES and MESSAGE_CONTENT.
pub const INTENTS: u64 = 1 | 512 | 4096 | 32768;
/// What a bot may upload without a boosted server.
pub const DEFAULT_UPLOAD_LIMIT: u64 = 10 * 1024 * 1024;
const FILE_HOSTS: &[&str] = &["cdn.discordapp.com", "media.discordapp.net"];
/// How long opening a Gateway connection may take, up to Discord's HELLO.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// Discord's own limits: five rows of five buttons, an 80-character label, a 100-character id.
const MAX_ROWS: usize = 5;
const MAX_ROW_BUTTONS: usize = 5;
const MAX_LABEL: usize = 80;
const MAX_CUSTOM_ID: usize = 100;

/// Close codes after which reconnecting cannot help.
fn fatal_close(code: u16) -> Option<&'static str> {
    match code {
        4004 => Some("Discord refused the bot token (close 4004); check DISCORD_BOT_TOKEN"),
        4010 | 4011 => Some("Discord asked for sharding, which clite-rust does not do yet"),
        4012 => Some("Discord does not accept this Gateway version (close 4012)"),
        4013 => Some("Discord refused the intents (close 4013)"),
        4014 => Some(
            "Discord refused the Message Content intent (close 4014): turn it on for the bot in the Developer Portal",
        ),
        _ => None,
    }
}

#[derive(Default)]
struct Resume {
    session_id: Option<String>,
    seq: Option<i64>,
    url: Option<String>,
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How a Gateway connection ended.
enum Outcome {
    Stopped,
    /// Discord wants a new one.
    Again,
    Fatal(String),
}

pub struct DiscordAdapter {
    token: String,
    base_url: String,
    gateway_url: String,
    streaming: bool,
    upload_limit: u64,
    allowed: HashSet<String>,
    test_host: Option<String>,
    client: reqwest::Client,
    bot_id: RwLock<String>,
    resume: Mutex<Resume>,
    inbox: Mutex<Option<Inbox>>,
    stop: CancellationToken,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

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

/// Buttons as message components. Copy buttons have no Discord form and are left out.
pub fn components_json(keyboard: &Keyboard) -> Value {
    let rows: Vec<Value> = keyboard
        .iter()
        .map(|row| {
            row.iter()
                .filter_map(|button| {
                    let data = button.data.as_deref()?;
                    if data.is_empty() || data.len() > MAX_CUSTOM_ID {
                        return None;
                    }
                    let style = if data.ends_with(":deny") { 4 } else { 2 };
                    Some(json!({"type": 2, "style": style, "label": clip(&button.text, MAX_LABEL), "custom_id": data}))
                })
                .take(MAX_ROW_BUTTONS)
                .collect::<Vec<_>>()
        })
        .filter(|row| !row.is_empty())
        .take(MAX_ROWS)
        .map(|row| json!({"type": 1, "components": row}))
        .collect();
    Value::Array(rows)
}

/// The mention forms of the bot in message text.
fn mention_forms(bot_id: &str) -> [String; 2] {
    [format!("<@{bot_id}>"), format!("<@!{bot_id}>")]
}

fn attachments_of(message: &Value) -> Vec<Attachment> {
    let voice = message.get("flags").and_then(Value::as_u64).is_some_and(|f| f & 8192 != 0);
    message
        .get("attachments")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|a| {
                    let url = a.get("url").and_then(Value::as_str)?;
                    let mime = a.get("content_type").and_then(Value::as_str).unwrap_or("").to_string();
                    let kind = if voice { "voice" } else { crate::http::kind_of(&mime) };
                    Some(Attachment {
                        kind: kind.into(),
                        file_id: url.to_string(),
                        file_name: a.get("filename").and_then(Value::as_str).unwrap_or("").to_string(),
                        mime_type: mime,
                        size: a.get("size").and_then(Value::as_u64),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

impl DiscordAdapter {
    pub fn from_config(section: &Value, config: &Config, paths: &Paths) -> anyhow::Result<Arc<dyn Platform>> {
        Ok(Self::new(section, config, paths)?)
    }

    pub fn new(section: &Value, _config: &Config, paths: &Paths) -> anyhow::Result<Arc<DiscordAdapter>> {
        let text = |key: &str| section.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let base_url =
            Some(text("base_url")).filter(|b| !b.is_empty()).unwrap_or_else(|| DEFAULT_BASE_URL.into());
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|e| anyhow::anyhow!("discord base_url {base_url:?} is not a URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!("Discord base_url needs an http:// or https:// host");
        }
        let gateway_url =
            Some(text("gateway_url")).filter(|g| !g.is_empty()).unwrap_or_else(|| DEFAULT_GATEWAY_URL.into());
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        Ok(Arc::new(DiscordAdapter {
            token: paths.secret(TOKEN_ENV).unwrap_or_default(),
            test_host: crate::http::test_host(&base_url, DEFAULT_BASE_URL),
            base_url: base_url.trim_end_matches('/').to_string(),
            gateway_url,
            streaming: section.get("streaming").and_then(Value::as_bool).unwrap_or(false),
            upload_limit: section
                .get("max_upload_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_UPLOAD_LIMIT),
            allowed: allowed_users_of(section),
            client,
            bot_id: RwLock::new(String::new()),
            resume: Mutex::new(Resume::default()),
            inbox: Mutex::new(None),
            stop: CancellationToken::new(),
            task: Mutex::new(None),
        }))
    }

    fn scrub(&self, text: &str) -> String {
        let text = if self.token.is_empty() { text.to_string() } else { text.replace(&self.token, "***") };
        clite_tools::gate::redact(&text)
    }

    fn user_agent() -> String {
        format!("DiscordBot (https://github.com/ni-zham/clite, {})", clite_core::VERSION)
    }

    /// One REST call; a 429 is waited out up to three times.
    async fn rest(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        body: Option<&Value>,
    ) -> Result<Value, CallFailed> {
        for _ in 0..4 {
            let mut request = self
                .client
                .request(method.clone(), format!("{}{endpoint}", self.base_url))
                .header("Authorization", format!("Bot {}", self.token))
                .header("User-Agent", Self::user_agent())
                .timeout(Duration::from_secs(30));
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request.send().await.map_err(|e| {
                let e = e.without_url();
                CallFailed::network(&e, format!("Discord network error: {}", self.scrub(&e.to_string())))
            })?;
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
            if status == 429 {
                let wait = parsed.get("retry_after").and_then(Value::as_f64).unwrap_or(1.0).clamp(0.0, 60.0);
                tokio::time::sleep(clite_core::seconds(wait)).await;
                continue;
            }
            if (200..300).contains(&status) {
                return Ok(parsed);
            }
            let message = parsed.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(self.scrub(&format!("Discord API error {status}: {message}")).into());
        }
        Err("Discord kept rate-limiting the request".to_string().into())
    }

    fn deliver(&self, inbound: Inbound) {
        if let Some(inbox) = self.inbox.lock().unwrap().as_ref() {
            let _ = inbox.send(inbound);
        }
    }

    /// A `MESSAGE_CREATE` as an event, or `None` when the bot should stay quiet.
    pub fn message_event(&self, data: &Value) -> Option<MessageEvent> {
        let author = data.get("author")?;
        let author_id = text_of(author.get("id"));
        let bot_id = self.bot_id.read().unwrap().clone();
        if author_id.is_empty()
            || author_id == bot_id
            || author.get("bot").and_then(Value::as_bool).unwrap_or(false)
            || data.get("webhook_id").is_some()
        {
            return None;
        }
        let mut content = data.get("content").and_then(Value::as_str).unwrap_or("").to_string();
        let in_server = data.get("guild_id").is_some_and(|g| !g.is_null());
        if in_server {
            let mentioned =
                !bot_id.is_empty() && mention_forms(&bot_id).iter().any(|m| content.contains(m.as_str()));
            let replied_to_bot = data
                .pointer("/referenced_message/author/id")
                .is_some_and(|id| !bot_id.is_empty() && text_of(Some(id)) == bot_id);
            if !(mentioned || replied_to_bot) {
                return None;
            }
            for form in mention_forms(&bot_id) {
                content = content.replace(&form, "");
            }
            content = content.trim().to_string();
        }
        let user_name = author
            .get("global_name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .or_else(|| author.get("username").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        Some(MessageEvent {
            text: content,
            source: SessionSource {
                platform: "discord".into(),
                chat_id: text_of(data.get("channel_id")),
                user_id: author_id,
                user_name,
                chat_type: if in_server { ChatType::Group } else { ChatType::Dm },
                thread_id: None,
                chat_name: String::new(),
            },
            message_id: text_of(data.get("id")),
            reply_to: None,
            attachments: attachments_of(data),
        })
    }

    /// A button press (`INTERACTION_CREATE` of a message component). Discord wants an answer
    /// within three seconds, so the press is acknowledged here and the runner's words follow
    /// as a message only the presser sees.
    async fn on_interaction(&self, data: &Value) {
        if data.get("type").and_then(Value::as_u64) != Some(3) {
            return;
        }
        let id = text_of(data.get("id"));
        let token = text_of(data.get("token"));
        if let Err(e) = self
            .rest(
                reqwest::Method::POST,
                &format!("/interactions/{id}/{token}/callback"),
                Some(&json!({"type": 6})),
            )
            .await
        {
            tracing::warn!("could not acknowledge a Discord button press: {e}");
        }
        let user = data.pointer("/member/user").or_else(|| data.get("user")).cloned().unwrap_or(Value::Null);
        let in_server = data.get("guild_id").is_some_and(|g| !g.is_null());
        let event = CallbackEvent {
            source: SessionSource {
                platform: "discord".into(),
                chat_id: text_of(data.get("channel_id")),
                user_id: text_of(user.get("id")),
                user_name: user.get("username").and_then(Value::as_str).unwrap_or("").to_string(),
                chat_type: if in_server { ChatType::Group } else { ChatType::Dm },
                thread_id: None,
                chat_name: String::new(),
            },
            callback_id: format!("{}:{token}", text_of(data.get("application_id"))),
            data: data.pointer("/data/custom_id").and_then(Value::as_str).unwrap_or("").to_string(),
            message_id: text_of(data.pointer("/message/id")),
        };
        self.deliver(Inbound::Callback(event));
    }

    fn dispatch(self: &Arc<Self>, kind: &str, data: &Value) {
        match kind {
            "READY" => {
                let mut resume = self.resume.lock().unwrap();
                resume.session_id = data.get("session_id").and_then(Value::as_str).map(str::to_string);
                resume.url = data.get("resume_gateway_url").and_then(Value::as_str).map(str::to_string);
                if let Some(id) = data.pointer("/user/id") {
                    *self.bot_id.write().unwrap() = text_of(Some(id));
                }
                tracing::info!("Discord gateway ready");
            }
            "MESSAGE_CREATE" => {
                if let Some(event) = self.message_event(data) {
                    self.deliver(Inbound::Message(event));
                }
            }
            // Beside the connection: its heartbeats do not wait for a slow acknowledgement.
            "INTERACTION_CREATE" => {
                let (me, data) = (self.clone(), data.clone());
                tokio::spawn(async move { me.on_interaction(&data).await });
            }
            _ => {}
        }
    }

    fn heartbeat(&self) -> Message {
        let seq = self.resume.lock().unwrap().seq;
        Message::text(json!({"op": 1, "d": seq}).to_string())
    }

    /// Open a Gateway connection, up to HELLO. Returns it and how often it wants a heartbeat.
    async fn open(&self) -> anyhow::Result<(Socket, Duration)> {
        let url = {
            let resume = self.resume.lock().unwrap();
            match (&resume.session_id, &resume.url) {
                (Some(_), Some(url)) => format!("{}/?v=10&encoding=json", url.trim_end_matches('/')),
                _ => self.gateway_url.clone(),
            }
        };
        let opening = async {
            let (mut socket, _) = tokio_tungstenite::connect_async(&url).await?;
            let hello = socket
                .next()
                .await
                .ok_or_else(|| anyhow::anyhow!("the Discord gateway closed before HELLO"))??;
            let hello: Value = serde_json::from_str(hello.to_text().unwrap_or(""))?;
            let every =
                hello.pointer("/d/heartbeat_interval").and_then(Value::as_u64).unwrap_or(41_250).max(1000);
            anyhow::Ok((socket, Duration::from_millis(every)))
        };
        let opened = match tokio::time::timeout(OPEN_TIMEOUT, opening).await {
            Ok(opened) => opened,
            Err(_) => Err(anyhow::anyhow!("the Discord gateway did not answer")),
        };
        if opened.is_err() {
            // The address to resume at is gone, or was: the session can go on over the usual one.
            self.resume.lock().unwrap().url = None;
        }
        opened
    }

    /// One Gateway connection, until it ends.
    async fn session(self: &Arc<Self>) -> anyhow::Result<Outcome> {
        let Some(opened) = self.stop.run_until_cancelled(self.open()).await else {
            return Ok(Outcome::Stopped);
        };
        let (socket, interval) = opened?;
        let (mut write, mut read) = socket.split();
        let opening = {
            let resume = self.resume.lock().unwrap();
            match (&resume.session_id, resume.seq) {
                (Some(session_id), Some(seq)) => {
                    json!({"op": 6, "d": {"token": self.token, "session_id": session_id, "seq": seq}})
                }
                _ => json!({"op": 2, "d": {
                    "token": self.token,
                    "intents": INTENTS,
                    "properties": {"os": std::env::consts::OS, "browser": "clite-rust", "device": "clite-rust"},
                }}),
            }
        };
        write.send(Message::text(opening.to_string())).await?;
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        // After a pause (a machine that slept) the acknowledgement needs its time again.
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut acked = true;
        loop {
            tokio::select! {
                _ = self.stop.cancelled() => {
                    let _ = write.send(Message::Close(None)).await;
                    return Ok(Outcome::Stopped);
                }
                _ = ticker.tick() => {
                    if !acked {
                        anyhow::bail!("Discord missed a heartbeat acknowledgement");
                    }
                    acked = false;
                    write.send(self.heartbeat()).await?;
                }
                frame = read.next() => {
                    let frame = match frame {
                        None => anyhow::bail!("the Discord gateway closed the connection"),
                        Some(frame) => frame?,
                    };
                    match frame {
                        Message::Close(close) => {
                            let code = close.as_ref().map(|c| u16::from(c.code)).unwrap_or(1000);
                            if let Some(why) = fatal_close(code) {
                                return Ok(Outcome::Fatal(why.into()));
                            }
                            if matches!(code, 4007 | 4009) {
                                *self.resume.lock().unwrap() = Resume::default();
                            }
                            anyhow::bail!("the Discord gateway closed the connection ({code})");
                        }
                        Message::Text(text) => {
                            let Ok(payload) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                            if let Some(seq) = payload.get("s").and_then(Value::as_i64) {
                                self.resume.lock().unwrap().seq = Some(seq);
                            }
                            match payload.get("op").and_then(Value::as_u64) {
                                Some(0) => {
                                    let kind = payload.get("t").and_then(Value::as_str).unwrap_or("");
                                    self.dispatch(kind, payload.get("d").unwrap_or(&Value::Null));
                                }
                                Some(1) => write.send(self.heartbeat()).await?,
                                Some(7) => return Ok(Outcome::Again),
                                Some(9) => {
                                    if !payload.get("d").and_then(Value::as_bool).unwrap_or(false) {
                                        *self.resume.lock().unwrap() = Resume::default();
                                    }
                                    return Ok(Outcome::Again);
                                }
                                Some(11) => acked = true,
                                _ => {}
                            }
                        }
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
                Ok(Outcome::Stopped) => return,
                Ok(Outcome::Fatal(why)) => {
                    tracing::error!("Discord stopped: {why}");
                    return;
                }
                Ok(Outcome::Again) => "Discord asked for a new one".to_string(),
                Err(e) => self.scrub(&e.to_string()),
            };
            let wait = backoff.after(began.elapsed());
            tracing::warn!("the Discord gateway connection ended ({why}); connecting again in {wait:?}");
            if self.stop.run_until_cancelled(tokio::time::sleep(wait)).await.is_none() {
                return;
            }
        }
    }

    async fn patch(&self, chat_id: &str, message_id: &str, body: Value) -> bool {
        match self
            .rest(reqwest::Method::PATCH, &format!("/channels/{chat_id}/messages/{message_id}"), Some(&body))
            .await
        {
            Ok(_) => true,
            Err(e) => {
                tracing::debug!("Discord edit refused: {e}");
                false
            }
        }
    }
}

#[async_trait]
impl Platform for DiscordAdapter {
    fn name(&self) -> &str {
        "discord"
    }
    fn max_message_length(&self) -> usize {
        MAX_MESSAGE_LENGTH
    }
    /// Discord caps a button label at 80 characters; counting bytes stays within it.
    fn max_button_label_bytes(&self) -> Option<usize> {
        Some(80)
    }
    fn allowed_users(&self) -> HashSet<String> {
        self.allowed.clone()
    }

    async fn connect(self: Arc<Self>, inbox: Inbox) -> anyhow::Result<()> {
        if self.token.is_empty() {
            anyhow::bail!("the Discord adapter needs {TOKEN_ENV} in .env");
        }
        let me = self
            .rest(reqwest::Method::GET, "/users/@me", None)
            .await
            .map_err(|e| anyhow::anyhow!("could not sign in to Discord with the token: {e}"))?;
        *self.bot_id.write().unwrap() = text_of(me.get("id"));
        tracing::info!(
            "connected to Discord as {} ({})",
            me.get("username").and_then(serde_json::Value::as_str).unwrap_or(""),
            self.bot_id.read().unwrap()
        );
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
        let target = options.thread_id.as_deref().unwrap_or(chat_id).to_string();
        let chunks = split_message(text, MAX_MESSAGE_LENGTH, &|t: &str| char_count(t));
        let components = options
            .buttons
            .as_ref()
            .map(components_json)
            .filter(|c| c.as_array().is_some_and(|a| !a.is_empty()));
        let last = chunks.len().saturating_sub(1);
        let mut sent = String::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let mut payload = json!({"content": chunk, "allowed_mentions": {"parse": []}});
            if index == 0
                && let Some(reply_to) = options.reply_to.as_deref().filter(|r| !r.is_empty())
            {
                payload["message_reference"] = json!({"message_id": reply_to, "fail_if_not_exists": false});
            }
            if index == last
                && let Some(components) = &components
            {
                payload["components"] = components.clone();
            }
            match self
                .rest(reqwest::Method::POST, &format!("/channels/{target}/messages"), Some(&payload))
                .await
            {
                Ok(message) => sent = text_of(message.get("id")),
                // Some of it is there: sending it all again would repeat that.
                Err(e) if index > 0 => return SendResult::failed(e.why),
                Err(e) => return e.into(),
            }
        }
        SendResult::ok(sent)
    }

    async fn send_typing(&self, chat_id: &str, thread_id: Option<&str>) {
        let target = thread_id.unwrap_or(chat_id);
        if let Err(e) = self.rest(reqwest::Method::POST, &format!("/channels/{target}/typing"), None).await {
            tracing::debug!("Discord typing indicator failed: {e}");
        }
    }

    fn can_edit(&self) -> bool {
        true
    }
    async fn edit(&self, chat_id: &str, message_id: &str, text: &str) -> bool {
        self.patch(chat_id, message_id, json!({"content": clip(text, MAX_MESSAGE_LENGTH)})).await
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
        let body =
            json!({"content": clip(text, MAX_MESSAGE_LENGTH), "components": components_json(&keyboard)});
        self.patch(chat_id, message_id, body).await
    }
    async fn set_buttons(&self, chat_id: &str, message_id: &str, keyboard: Keyboard) -> bool {
        let components = components_json(&keyboard);
        if components.as_array().is_some_and(|a| a.is_empty()) {
            // Only copy buttons, which Discord has no form for.
            return true;
        }
        self.patch(chat_id, message_id, json!({"components": components})).await
    }
    async fn answer_callback(&self, callback_id: &str, text: &str) {
        let Some((application, token)) = callback_id.split_once(':') else { return };
        if text.is_empty() || application.is_empty() || token.is_empty() {
            return;
        }
        let body = json!({"content": clip(text, MAX_MESSAGE_LENGTH), "flags": 64, "allowed_mentions": {"parse": []}});
        if let Err(e) =
            self.rest(reqwest::Method::POST, &format!("/webhooks/{application}/{token}"), Some(&body)).await
        {
            tracing::debug!("Discord button answer failed: {e}");
        }
    }

    async fn send_file(
        &self,
        chat_id: &str,
        path: &str,
        caption: &str,
        thread_id: Option<&str>,
    ) -> SendResult {
        let target = thread_id.unwrap_or(chat_id);
        let file = Path::new(path);
        match tokio::fs::metadata(file).await {
            Ok(meta) if meta.len() > self.upload_limit => {
                return SendResult::failed(format!(
                    "the file is larger than Discord's {} byte upload limit",
                    self.upload_limit
                ));
            }
            Ok(_) => {}
            Err(_) => return SendResult::failed(format!("no file at {path}")),
        }
        let data = match tokio::fs::read(file).await {
            Ok(data) => data,
            Err(_) => return SendResult::failed(format!("no file at {path}")),
        };
        let name =
            file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let payload = json!({
            "content": clip(caption, MAX_MESSAGE_LENGTH),
            "allowed_mentions": {"parse": []},
            "attachments": [{"id": 0, "filename": name}],
        });
        let (boundary, body) =
            crate::http::multipart(&[("payload_json", payload.to_string())], "files[0]", &name, &data);
        let response = self
            .client
            .post(format!("{}/channels/{target}/messages", self.base_url))
            .header("Authorization", format!("Bot {}", self.token))
            .header("User-Agent", Self::user_agent())
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .timeout(Duration::from_secs(120))
            .body(body)
            .send()
            .await;
        match response {
            Ok(r) if r.status().is_success() => {
                let message: Value = r.json().await.unwrap_or(Value::Null);
                SendResult::ok(text_of(message.get("id")))
            }
            Ok(r) => {
                let status = r.status().as_u16();
                let message: Value = r.json().await.unwrap_or(Value::Null);
                SendResult::failed(self.scrub(&format!(
                    "Discord refused the upload ({status}): {}",
                    message.get("message").and_then(Value::as_str).unwrap_or("")
                )))
            }
            Err(e) => SendResult::failed(self.scrub(&e.without_url().to_string())),
        }
    }

    async fn fetch_attachment(&self, file_id: &str, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
        if !crate::http::file_url_allowed(file_id, FILE_HOSTS, self.test_host.as_deref()) {
            anyhow::bail!("the file link does not point at Discord's file servers");
        }
        let response = self
            .client
            .get(file_id)
            .header("User-Agent", Self::user_agent())
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("could not download the file: {}", e.without_url()))?;
        crate::http::read_limited(response, max_bytes)
            .await
            .map_err(|e| anyhow::anyhow!("could not download the file: {e}"))
    }
}

#[cfg(test)]
mod tests;
