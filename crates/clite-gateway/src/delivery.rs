//! What the gateway sends: answers, what the agent sends with its tools, and what scheduled jobs
//! deliver.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use clite_core::messaging::MessageGateway;
use serde_json::Value;

use crate::event::{Keyboard, SessionSource};
use crate::platform::{Platform, SendOptions, send_patiently};
use crate::runner::Runner;
use crate::split::split_message;

impl Runner {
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
            let sent = send_patiently(adapter.as_ref(), &source.chat_id, &chunk, options).await;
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
        match self.adapter(platform) {
            // The platform tries again; the gateway that starts next takes it.
            _ if self.is_stopped() => (503, false),
            Some(adapter) => adapter.handle_webhook(body, secret).await,
            None => (404, false),
        }
    }

    async fn webhook_verify(&self, platform: &str, query: &HashMap<String, String>) -> (u16, String) {
        match self.adapter(platform) {
            _ if self.is_stopped() => (503, String::new()),
            Some(adapter) => adapter.verify_webhook(query),
            None => (404, String::new()),
        }
    }
}
