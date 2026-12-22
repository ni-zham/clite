//! WhatsApp over the Cloud API (port of the bundled `whatsapp` plugin).
//!
//! ```yaml
//! gateway:
//!   platforms:
//!     whatsapp:
//!       enabled: true
//!       phone_number_id: "1234567890"   # the business number that sends the replies
//!       allowed_users: ["15550001111"]  # WhatsApp ids (phone numbers); others go through pairing
//!       request_timeout: 30             # seconds per Graph API call
//!       # base_url: https://graph.facebook.com   # another Graph API host, e.g. a local fake
//! ```
//!
//! `WHATSAPP_ACCESS_TOKEN`, `WHATSAPP_APP_SECRET` and `WHATSAPP_VERIFY_TOKEN` come from the
//! environment or `.env`. WhatsApp pushes messages to a webhook: point the app's callback URL at
//! `/api/webhooks/whatsapp` of `clite-rust serve --gateway`, with `server.webhooks_enabled: true`.
//! Meta's subscription check (a `GET` with `hub.verify_token`) is answered only for the verify
//! token, and every `POST` must carry
//! `X-Hub-Signature-256`, an HMAC of the body under the app secret; both are compared in constant
//! time and a bad signature is refused before the body is parsed.
//!
//! On top of the plugin, which took text only: images, documents, audio, voice notes, videos and
//! stickers arrive as attachments (fetched through the Graph API's media URL, only from Meta's
//! file host), `send_file` uploads a file and sends it, and buttons go out as interactive
//! messages: up to three as reply buttons, up to ten as a list. WhatsApp cannot edit a message,
//! so the `/model` and `/reasoning` pickers, which redraw in place, are answered in text, and a
//! press is acknowledged with a short reply instead of a toast.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use clite_core::{Config, Paths};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::event::{
    Attachment, CallbackEvent, ChatType, Inbound, Keyboard, MessageEvent, SendResult, SessionSource,
};
use crate::http::CallFailed;
use crate::platform::{Inbox, Platform, SendOptions, allowed_users_of};

pub const ACCESS_TOKEN_ENV: &str = "WHATSAPP_ACCESS_TOKEN";
pub const APP_SECRET_ENV: &str = "WHATSAPP_APP_SECRET";
pub const VERIFY_TOKEN_ENV: &str = "WHATSAPP_VERIFY_TOKEN";
pub const DEFAULT_BASE_URL: &str = "https://graph.facebook.com";
pub const API_VERSION: &str = "v21.0";
/// The header Meta signs each delivery in.
pub const SIGNATURE_HEADER: &str = "x-hub-signature-256";
/// A text message's body, in characters.
pub const MAX_MESSAGE_LENGTH: usize = 4096;
/// An interactive message's body, in characters.
pub const MAX_INTERACTIVE_BODY: usize = 1024;
pub const MAX_REPLY_BUTTONS: usize = 3;
pub const MAX_REPLY_BUTTON_TITLE: usize = 20;
pub const MAX_LIST_ROWS: usize = 10;
pub const MAX_LIST_ROW_TITLE: usize = 24;
pub const MAX_LIST_ROW_DESCRIPTION: usize = 72;
/// A list row's id; reply buttons take 256, so this fits both.
pub const MAX_BUTTON_ID: usize = 200;
pub const MAX_CAPTION_LENGTH: usize = 1024;
/// The host the Graph API's media URLs point at; the token is sent nowhere else.
pub const MEDIA_HOSTS: &[&str] = &["lookaside.fbsbx.com"];
/// Message ids remembered to drop Meta's redeliveries.
const RECENT_IDS: usize = 1024;

/// `sha256=<hex>` of `body` under `secret`, as Meta signs a delivery.
pub fn signature(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    format!("sha256={}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Equal in constant time (any bytes; a length difference is simply unequal).
fn same(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// The first `max` characters of `text`.
fn clip_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// A Graph API id (phone number, media) is digits and a few marks; anything else never reaches
/// a URL path.
fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn text_of(value: Option<&Value>) -> String {
    value.map(crate::store::value_text).unwrap_or_default()
}

/// The MIME type a file is uploaded as: by extension, and text for any other UTF-8 file.
pub fn mime_for(name: &str, data: &[u8]) -> &'static str {
    let extension =
        Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    match extension.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "3gp" => "video/3gpp",
        "mp3" => "audio/mpeg",
        "ogg" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "amr" => "audio/amr",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ if std::str::from_utf8(data).is_ok() => "text/plain",
        _ => "application/octet-stream",
    }
}

/// The message type a file of `mime` goes out as. Images and videos show inline; everything
/// else is a document, which keeps its name and caption.
fn message_type(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" | "image/png" => "image",
        "video/mp4" | "video/3gpp" => "video",
        _ => "document",
    }
}

/// A file name for an inbound file that came without one.
fn default_name(kind: &str, mime: &str) -> String {
    let extension = match mime.split(';').next().unwrap_or("").trim() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/aac" => "aac",
        "audio/amr" => "amr",
        "video/mp4" => "mp4",
        "video/3gpp" => "3gp",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => "bin",
    };
    format!("{kind}.{extension}")
}

/// The callback buttons of `keyboard` (copy buttons have no WhatsApp form and are left out),
/// as `(id, label)`.
fn callback_buttons(keyboard: &Keyboard) -> Vec<(String, String)> {
    keyboard
        .iter()
        .flatten()
        .filter_map(|b| {
            b.data
                .clone()
                .filter(|d| !d.is_empty() && d.chars().count() <= MAX_BUTTON_ID)
                .map(|d| (d, b.text.clone()))
        })
        .collect()
}

/// The `interactive` object for `buttons` under `body`: reply buttons when there are at most
/// three with distinct short titles, a list for up to ten. `None` when there are none or too
/// many to show.
pub fn interactive(body: &str, buttons: &[(String, String)]) -> Option<Value> {
    if buttons.is_empty() || buttons.len() > MAX_LIST_ROWS {
        return None;
    }
    let titles: HashSet<&str> = buttons.iter().map(|(_, label)| label.as_str()).collect();
    let short = buttons.iter().all(|(_, label)| label.chars().count() <= MAX_REPLY_BUTTON_TITLE);
    if buttons.len() <= MAX_REPLY_BUTTONS && short && titles.len() == buttons.len() {
        let replies: Vec<Value> = buttons
            .iter()
            .map(|(id, label)| json!({"type": "reply", "reply": {"id": id, "title": label}}))
            .collect();
        return Some(json!({"type": "button", "body": {"text": body}, "action": {"buttons": replies}}));
    }
    let rows: Vec<Value> = buttons
        .iter()
        .map(|(id, label)| {
            let mut row = json!({"id": id, "title": clip_chars(label, MAX_LIST_ROW_TITLE)});
            if label.chars().count() > MAX_LIST_ROW_TITLE {
                row["description"] = json!(clip_chars(label, MAX_LIST_ROW_DESCRIPTION));
            }
            row
        })
        .collect();
    Some(json!({
        "type": "list",
        "body": {"text": body},
        "action": {"button": "Choose", "sections": [{"title": "Options", "rows": rows}]},
    }))
}

/// Split `text` for an interactive message: what goes out first as plain text, and the body
/// the buttons hang under (at most [`MAX_INTERACTIVE_BODY`] characters). A body that is too
/// long keeps its last paragraph under the buttons when that fits.
pub fn interactive_body(text: &str) -> (Option<String>, String) {
    let text = text.trim();
    if text.chars().count() <= MAX_INTERACTIVE_BODY && !text.is_empty() {
        return (None, text.to_string());
    }
    if let Some((head, tail)) = text.rsplit_once("\n\n")
        && !tail.trim().is_empty()
        && tail.trim().chars().count() <= MAX_INTERACTIVE_BODY
    {
        return (Some(head.trim_end().to_string()).filter(|h| !h.is_empty()), tail.trim().to_string());
    }
    (Some(text.to_string()).filter(|t| !t.is_empty()), "Choose an option.".to_string())
}

/// The ids of recently handled messages, oldest dropped first.
#[derive(Default)]
struct RecentIds {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl RecentIds {
    /// `true` the first time `id` is seen.
    fn insert(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return true;
        }
        if !self.set.insert(id.to_string()) {
            return false;
        }
        self.order.push_back(id.to_string());
        if self.order.len() > RECENT_IDS
            && let Some(old) = self.order.pop_front()
        {
            self.set.remove(&old);
        }
        true
    }
}

pub struct WhatsAppAdapter {
    access_token: String,
    app_secret: String,
    verify_token: String,
    base_url: String,
    test_host: Option<String>,
    phone_number_id: String,
    timeout: Duration,
    allowed: HashSet<String>,
    client: reqwest::Client,
    inbox: Mutex<Option<Inbox>>,
    recent: Mutex<RecentIds>,
}

impl WhatsAppAdapter {
    /// Build the adapter from `gateway.platforms.whatsapp` (the factory the gateway registers).
    pub fn from_config(section: &Value, config: &Config, paths: &Paths) -> anyhow::Result<Arc<dyn Platform>> {
        Ok(Self::new(section, config, paths)?)
    }

    pub fn new(section: &Value, _config: &Config, paths: &Paths) -> anyhow::Result<Arc<WhatsAppAdapter>> {
        let base_url = section
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/')
            .to_string();
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|e| anyhow::anyhow!("whatsapp base_url {base_url:?} is not a URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!("WhatsApp base_url needs an http:// or https:// host");
        }
        let phone_number_id = text_of(section.get("phone_number_id")).trim().to_string();
        if !phone_number_id.is_empty() && !plain_id(&phone_number_id) {
            anyhow::bail!("whatsapp phone_number_id {phone_number_id:?} is not a Graph API id");
        }
        let timeout = section
            .get("request_timeout")
            .and_then(Value::as_f64)
            .filter(|t| *t > 0.0)
            .map(clite_core::seconds)
            .unwrap_or(Duration::from_secs(30));
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Arc::new(WhatsAppAdapter {
            access_token: paths.secret(ACCESS_TOKEN_ENV).unwrap_or_default(),
            app_secret: paths.secret(APP_SECRET_ENV).unwrap_or_default(),
            verify_token: paths.secret(VERIFY_TOKEN_ENV).unwrap_or_default(),
            test_host: crate::http::test_host(&base_url, DEFAULT_BASE_URL),
            base_url,
            phone_number_id,
            timeout,
            allowed: allowed_users_of(section),
            client,
            inbox: Mutex::new(None),
            recent: Mutex::new(RecentIds::default()),
        }))
    }

    /// Secrets must never reach a log or an error message.
    fn scrub(&self, text: &str) -> String {
        let mut text = text.to_string();
        for secret in [&self.access_token, &self.app_secret, &self.verify_token] {
            if !secret.is_empty() {
                text = text.replace(secret.as_str(), "***");
            }
        }
        clite_tools::gate::redact(&text)
    }

    fn api(&self, path: &str) -> String {
        format!("{}/{API_VERSION}/{path}", self.base_url)
    }

    /// The Graph API's answer as JSON, or why the call failed.
    async fn read(
        &self,
        what: &str,
        response: Result<reqwest::Response, reqwest::Error>,
    ) -> Result<Value, CallFailed> {
        let response = response.map_err(|e| {
            let e = e.without_url();
            CallFailed::network(&e, format!("WhatsApp {what} failed: {}", self.scrub(&e.to_string())))
        })?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status.is_success() && body.get("error").is_none() {
            return Ok(body);
        }
        let detail = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        Err(format!("WhatsApp {what} failed: {}", self.scrub(&detail)).into())
    }

    /// Send one message object (`to`, `messaging_product` and the reply context are added).
    async fn post_message(&self, chat_id: &str, mut message: Value, reply_to: Option<&str>) -> SendResult {
        if self.phone_number_id.is_empty() {
            return SendResult::failed("whatsapp requires phone_number_id");
        }
        message["messaging_product"] = json!("whatsapp");
        message["recipient_type"] = json!("individual");
        message["to"] = json!(chat_id);
        if let Some(reply_to) = reply_to.filter(|r| !r.is_empty()) {
            message["context"] = json!({"message_id": reply_to});
        }
        let response = self
            .client
            .post(self.api(&format!("{}/messages", self.phone_number_id)))
            .bearer_auth(&self.access_token)
            .timeout(self.timeout)
            .json(&message)
            .send()
            .await;
        match self.read("send", response).await {
            Ok(body) => SendResult::ok(text_of(body.pointer("/messages/0/id"))),
            Err(e) => e.into(),
        }
    }

    /// Hand `inbound` to the runner. False when there is none (any more).
    fn deliver(&self, inbound: Inbound) -> bool {
        self.inbox.lock().unwrap().as_ref().is_some_and(|inbox| inbox.send(inbound).is_ok())
    }

    /// The messages of a webhook body, each with the number it was sent to and the senders'
    /// profile names.
    fn messages(payload: &Value) -> Vec<(String, HashMap<String, String>, Value)> {
        let mut found = Vec::new();
        for entry in payload.get("entry").and_then(Value::as_array).into_iter().flatten() {
            for change in entry.get("changes").and_then(Value::as_array).into_iter().flatten() {
                if change.get("field").and_then(Value::as_str) != Some("messages") {
                    continue;
                }
                let Some(value) = change.get("value").filter(|v| v.is_object()) else { continue };
                let names: HashMap<String, String> = value
                    .get("contacts")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|c| (text_of(c.get("wa_id")), text_of(c.pointer("/profile/name"))))
                    .collect();
                let phone_number_id = text_of(value.pointer("/metadata/phone_number_id"));
                for message in value.get("messages").and_then(Value::as_array).into_iter().flatten() {
                    if message.is_object() {
                        found.push((phone_number_id.clone(), names.clone(), message.clone()));
                    }
                }
            }
        }
        found
    }

    /// One WhatsApp message as what the runner takes; `None` for what the agent should not see
    /// (statuses, reactions, locations, another number's messages, redeliveries).
    pub fn to_inbound(
        &self,
        phone_number_id: &str,
        names: &HashMap<String, String>,
        message: &Value,
    ) -> Option<Inbound> {
        let sender = text_of(message.get("from"));
        if phone_number_id.is_empty() || sender.is_empty() {
            return None;
        }
        if !self.phone_number_id.is_empty() && phone_number_id != self.phone_number_id {
            return None; // a delivery for another number of the same app
        }
        let message_id = text_of(message.get("id"));
        let name = names.get(&sender).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| sender.clone());
        let source = SessionSource {
            platform: "whatsapp".into(),
            chat_id: sender.clone(),
            user_id: sender.clone(),
            user_name: name.clone(),
            chat_type: ChatType::Dm,
            thread_id: None,
            chat_name: name,
        };
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
        let text: String;
        let mut attachments = Vec::new();
        match kind {
            "text" => text = text_of(message.pointer("/text/body")),
            "image" | "video" | "audio" | "document" | "sticker" => {
                let media = message.get(kind)?;
                let file_id = text_of(media.get("id"));
                if !plain_id(&file_id) {
                    return None;
                }
                let mime = text_of(media.get("mime_type"));
                let kind = match kind {
                    "audio" if media.get("voice").and_then(Value::as_bool) == Some(true) => "voice",
                    "sticker" => "image",
                    other => other,
                };
                let file_name = text_of(media.get("filename"));
                text = text_of(media.get("caption"));
                attachments.push(Attachment {
                    kind: kind.into(),
                    file_id,
                    file_name: if file_name.is_empty() { default_name(kind, &mime) } else { file_name },
                    mime_type: mime,
                    size: media.get("file_size").and_then(Value::as_u64),
                });
            }
            "interactive" => {
                let reply = message
                    .pointer("/interactive/button_reply")
                    .or_else(|| message.pointer("/interactive/list_reply"))?;
                let data = text_of(reply.get("id"));
                if crate::controls::is_runner_callback(&data) {
                    if !self.recent.lock().unwrap().insert(&message_id) {
                        return None;
                    }
                    return Some(Inbound::Callback(CallbackEvent {
                        source,
                        // The sender rides along so a press can be answered in the chat.
                        callback_id: format!("{sender}|{message_id}"),
                        data,
                        message_id: text_of(message.pointer("/context/id")),
                    }));
                }
                text = text_of(reply.get("title"));
            }
            // A template's quick-reply button.
            "button" => text = text_of(message.pointer("/button/text")),
            _ => return None,
        }
        let text = text.trim().to_string();
        if text.is_empty() && attachments.is_empty() {
            return None;
        }
        if !self.recent.lock().unwrap().insert(&message_id) {
            tracing::info!("WhatsApp redelivered message {message_id}; skipping it");
            return None;
        }
        Some(Inbound::Message(MessageEvent { text, source, message_id, reply_to: None, attachments }))
    }
}

#[async_trait]
impl Platform for WhatsAppAdapter {
    fn name(&self) -> &str {
        "whatsapp"
    }
    fn max_message_length(&self) -> usize {
        MAX_MESSAGE_LENGTH
    }
    fn allowed_users(&self) -> HashSet<String> {
        self.allowed.clone()
    }
    /// A list row's title; reply-button titles (20) are checked when the message is built.
    fn max_button_label_bytes(&self) -> Option<usize> {
        Some(MAX_LIST_ROW_TITLE)
    }

    async fn connect(self: Arc<Self>, inbox: Inbox) -> anyhow::Result<()> {
        for (key, value) in [
            (ACCESS_TOKEN_ENV, &self.access_token),
            (APP_SECRET_ENV, &self.app_secret),
            (VERIFY_TOKEN_ENV, &self.verify_token),
        ] {
            if value.is_empty() {
                anyhow::bail!("{key} is not set; add it to .env");
            }
        }
        if self.phone_number_id.is_empty() {
            tracing::warn!("gateway.platforms.whatsapp.phone_number_id is not set; replies cannot be sent");
        }
        *self.inbox.lock().unwrap() = Some(inbox);
        Ok(())
    }

    async fn disconnect(&self) {
        *self.inbox.lock().unwrap() = None;
    }

    async fn send(&self, chat_id: &str, text: &str, options: SendOptions) -> SendResult {
        let buttons = options.buttons.as_ref().map(callback_buttons).unwrap_or_default();
        let reply_to = options.reply_to.as_deref();
        if buttons.is_empty() {
            return self
                .post_message(chat_id, json!({"type": "text", "text": {"body": text}}), reply_to)
                .await;
        }
        let (before, body) = interactive_body(text);
        let Some(interactive) = interactive(&body, &buttons) else {
            tracing::warn!(
                "WhatsApp shows at most {MAX_LIST_ROWS} choices; sending the text without buttons"
            );
            return self
                .post_message(chat_id, json!({"type": "text", "text": {"body": text}}), reply_to)
                .await;
        };
        let mut context = reply_to;
        if let Some(before) = before {
            let sent =
                self.post_message(chat_id, json!({"type": "text", "text": {"body": before}}), context).await;
            if !sent.success {
                return sent;
            }
            context = None;
        }
        // The buttons' message is the one a press refers back to.
        self.post_message(chat_id, json!({"type": "interactive", "interactive": interactive}), context).await
    }

    fn can_send_buttons(&self) -> bool {
        true
    }

    /// WhatsApp has no toast: a press is answered with a short reply to it.
    async fn answer_callback(&self, callback_id: &str, text: &str) {
        let Some((chat_id, message_id)) = callback_id.split_once('|') else { return };
        if text.is_empty() || chat_id.is_empty() {
            return;
        }
        let sent = self
            .post_message(chat_id, json!({"type": "text", "text": {"body": text}}), Some(message_id))
            .await;
        if !sent.success {
            tracing::debug!("could not answer a WhatsApp button press: {}", sent.error.unwrap_or_default());
        }
    }

    async fn send_file(
        &self,
        chat_id: &str,
        path: &str,
        caption: &str,
        _thread_id: Option<&str>,
    ) -> SendResult {
        if self.phone_number_id.is_empty() {
            return SendResult::failed("whatsapp requires phone_number_id");
        }
        let target = Path::new(path);
        let data = match tokio::fs::read(target).await {
            Ok(data) => data,
            Err(_) => return SendResult::failed(format!("no file at {path}")),
        };
        let name =
            target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let mime = mime_for(&name, &data);
        let (boundary, body) =
            multipart(&[("messaging_product", "whatsapp"), ("type", mime)], &name, mime, &data);
        let response = self
            .client
            .post(self.api(&format!("{}/media", self.phone_number_id)))
            .bearer_auth(&self.access_token)
            .timeout(Duration::from_secs(120).max(self.timeout))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await;
        let media_id = match self.read("upload", response).await {
            Ok(body) => text_of(body.get("id")),
            Err(e) => return e.into(),
        };
        if media_id.is_empty() {
            return SendResult::failed("WhatsApp upload returned no media id");
        }
        let kind = message_type(mime);
        let mut media = json!({"id": media_id});
        if !caption.is_empty() {
            media["caption"] = json!(clip_chars(caption, MAX_CAPTION_LENGTH));
        }
        if kind == "document" {
            media["filename"] = json!(name);
        }
        let mut message = json!({"type": kind});
        message[kind] = media;
        self.post_message(chat_id, message, None).await
    }

    async fn fetch_attachment(&self, file_id: &str, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
        if !plain_id(file_id) {
            anyhow::bail!("the file has no id to download");
        }
        let response = self
            .client
            .get(self.api(file_id))
            .bearer_auth(&self.access_token)
            .timeout(self.timeout)
            .send()
            .await;
        let info = self.read("media lookup", response).await.map_err(|e| anyhow::anyhow!(e))?;
        if info.get("file_size").and_then(Value::as_u64).is_some_and(|s| s > max_bytes) {
            anyhow::bail!("the file is larger than the {max_bytes} byte limit");
        }
        let url = text_of(info.get("url"));
        if !crate::http::file_url_allowed(&url, MEDIA_HOSTS, self.test_host.as_deref()) {
            anyhow::bail!("WhatsApp returned a media URL outside its file host");
        }
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.access_token)
            .timeout(Duration::from_secs(60).max(self.timeout))
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!("could not download the file: {}", self.scrub(&e.without_url().to_string()))
            })?;
        crate::http::read_limited(response, max_bytes)
            .await
            .map_err(|e| anyhow::anyhow!("could not download the file: {}", self.scrub(&e)))
    }

    /// One signed delivery. The signature is checked in constant time before the body is
    /// parsed; one bad message never rejects the rest of the batch.
    async fn handle_webhook(&self, body: &[u8], signature_header: Option<&str>) -> (u16, bool) {
        if self.app_secret.is_empty()
            || !same(signature_header.unwrap_or(""), &signature(&self.app_secret, body))
        {
            return (401, false);
        }
        let Ok(payload) = serde_json::from_slice::<Value>(body) else { return (400, false) };
        if payload.get("object").and_then(Value::as_str) != Some("whatsapp_business_account") {
            return (400, false);
        }
        // With nobody to take the messages Meta keeps them and delivers them again.
        if self.inbox.lock().unwrap().is_none() {
            return (503, false);
        }
        let mut taken = true;
        for (phone_number_id, names, message) in Self::messages(&payload) {
            if let Some(inbound) = self.to_inbound(&phone_number_id, &names, &message) {
                taken &= self.deliver(inbound);
            }
        }
        if taken { (200, true) } else { (503, false) }
    }

    /// Meta's subscription check: the challenge comes back only for this adapter's verify
    /// token, compared in constant time.
    fn verify_webhook(&self, query: &HashMap<String, String>) -> (u16, String) {
        let given = query.get("hub.verify_token").map(String::as_str).unwrap_or("");
        if query.get("hub.mode").map(String::as_str) == Some("subscribe")
            && !self.verify_token.is_empty()
            && same(given, &self.verify_token)
        {
            return (200, query.get("hub.challenge").cloned().unwrap_or_default());
        }
        (403, String::new())
    }
}

/// A `multipart/form-data` body with text `fields` and one file sent as `mime` (the Graph API
/// checks the part's type against the `type` field). Returns `(boundary, body)`.
fn multipart(fields: &[(&str, &str)], file_name: &str, mime: &str, data: &[u8]) -> (String, Vec<u8>) {
    let boundary = format!("----clite{}", crate::token(12));
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    let safe_name: String =
        file_name.chars().map(|c| if c == '"' || c == '\r' || c == '\n' { '_' } else { c }).collect();
    body.extend(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(data);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

#[cfg(test)]
mod tests;
