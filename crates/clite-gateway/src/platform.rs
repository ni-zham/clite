//! What every chat platform implements (port of `platforms/base.py`). An adapter only moves
//! messages: who may talk, which session a message joins and what a button press may do is
//! the runner's business.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use clite_core::Config;
use tokio::sync::mpsc;

use crate::event::{Inbound, Keyboard, SendResult, SessionSource};
use crate::split::char_count;

/// Where an adapter puts what it receives.
pub type Inbox = mpsc::UnboundedSender<Inbound>;

/// Extra parts of a send.
#[derive(Debug, Clone, Default)]
pub struct SendOptions {
    pub reply_to: Option<String>,
    pub thread_id: Option<String>,
    pub buttons: Option<Keyboard>,
}

/// Builds an adapter from its config section (`gateway.platforms.<name>`).
pub type PlatformFactory =
    fn(&serde_json::Value, &Config, &clite_core::Paths) -> anyhow::Result<Arc<dyn Platform>>;

#[async_trait]
pub trait Platform: Send + Sync {
    fn name(&self) -> &str;
    /// The longest message the platform takes, in [`Platform::measure`] units.
    fn max_message_length(&self) -> usize;
    /// How the platform counts a message's length.
    fn measure(&self, text: &str) -> usize {
        char_count(text)
    }
    /// User ids from `allowed_users`.
    fn allowed_users(&self) -> HashSet<String>;

    /// Start receiving. Inbound updates go to `inbox` until [`Platform::disconnect`].
    async fn connect(self: Arc<Self>, inbox: Inbox) -> anyhow::Result<()>;
    async fn disconnect(&self);

    async fn send(&self, chat_id: &str, text: &str, options: SendOptions) -> SendResult;
    async fn send_typing(&self, _chat_id: &str, _thread_id: Option<&str>) {}

    fn can_edit(&self) -> bool {
        false
    }
    /// Rewrite a sent message. `false` when the platform refused (the caller sends anew).
    async fn edit(&self, _chat_id: &str, _message_id: &str, _text: &str) -> bool {
        false
    }
    /// Whether answers grow in place while they are written (`streaming: true`).
    fn streams_answers(&self) -> bool {
        false
    }
    /// Whether an answer in this chat can be shown as a native draft while it is written
    /// (Telegram's `sendMessageDraft`); the finished answer is then sent as one message.
    fn can_draft(&self, _chat_id: &str) -> bool {
        false
    }
    /// Show the answer so far as draft `draft_id` in `source`'s chat. `false` when the
    /// platform refused it: the caller streams by edits from then on. The draft's stop button
    /// interrupts the turn of `source`.
    async fn send_draft(&self, _source: &SessionSource, _draft_id: i64, _text: &str) -> bool {
        false
    }
    /// The draft is over: forget its stop button.
    fn end_draft(&self, _chat_id: &str, _draft_id: i64) {}
    fn can_send_buttons(&self) -> bool {
        false
    }
    /// The longest button label the platform takes, in UTF-8 bytes; `None` when it sets none.
    fn max_button_label_bytes(&self) -> Option<usize> {
        None
    }
    /// Rewrite a message and its buttons (an empty keyboard removes them).
    async fn edit_with_buttons(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _text: &str,
        _keyboard: Keyboard,
    ) -> bool {
        false
    }
    /// Hang buttons on a sent message without touching its text.
    async fn set_buttons(&self, _chat_id: &str, _message_id: &str, _keyboard: Keyboard) -> bool {
        false
    }
    /// Acknowledge a button press, where the platform wants that.
    async fn answer_callback(&self, _callback_id: &str, _text: &str) {}

    async fn send_file(
        &self,
        _chat_id: &str,
        _path: &str,
        _caption: &str,
        _thread_id: Option<&str>,
    ) -> SendResult {
        SendResult::failed(format!("{} cannot send files", self.name()))
    }
    /// Send an audio file as a playable voice message. A platform without one refuses, and
    /// the caller sends the file with [`Platform::send_file`] instead.
    async fn send_voice(&self, _chat_id: &str, _path: &str, _thread_id: Option<&str>) -> SendResult {
        SendResult::failed(format!("{} has no voice messages", self.name()))
    }
    /// Fetch an inbound file's bytes, at most `max_bytes`.
    async fn fetch_attachment(&self, _file_id: &str, _max_bytes: u64) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("{} cannot fetch files", self.name())
    }

    /// A webhook delivery for this platform: `(HTTP status, accepted)`. Only adapters that
    /// take pushed updates answer anything but 404.
    async fn handle_webhook(&self, _body: &[u8], _secret: Option<&str>) -> (u16, bool) {
        (404, false)
    }
    /// A webhook subscription check (WhatsApp's `GET` with `hub.challenge`): `(HTTP status,
    /// body)`. Only adapters whose platform verifies its webhook this way answer anything but 404.
    fn verify_webhook(&self, _query: &std::collections::HashMap<String, String>) -> (u16, String) {
        (404, String::new())
    }
}

/// `allowed_users` of a platform section, as text.
pub fn allowed_users_of(section: &serde_json::Value) -> HashSet<String> {
    section
        .get("allowed_users")
        .and_then(serde_json::Value::as_array)
        .map(|users| users.iter().map(crate::store::value_text).filter(|u| !u.is_empty()).collect())
        .unwrap_or_default()
}
