//! What every chat platform implements (port of `platforms/base.py`). An adapter only moves
//! messages: who may talk, which session a message joins and what a button press may do is
//! the runner's business.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    /// Mark an inbound message with one emoji, the way a person reacts to it (`None` takes the
    /// mark off): how the gateway shows that a message was read and what became of it. `false`
    /// when the platform has no reactions or refused this one; nothing else depends on it.
    async fn react(&self, _chat_id: &str, _message_id: &str, _emoji: Option<&str>) -> bool {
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

/// How long [`send_patiently`] tries.
const PATIENCE: Duration = Duration::from_secs(120);

/// Send a message that must not get lost: while the platform asks to wait or cannot be reached,
/// it is tried again.
pub(crate) async fn send_patiently(
    adapter: &dyn Platform,
    chat_id: &str,
    text: &str,
    options: SendOptions,
) -> SendResult {
    let started = Instant::now();
    loop {
        let sent = adapter.send(chat_id, text, options.clone()).await;
        let Some(wait) = sent.retry_after.filter(|_| !sent.success) else { return sent };
        if started.elapsed() + wait > PATIENCE {
            return sent;
        }
        let why = sent.error.unwrap_or_default();
        tracing::info!("send to {}:{chat_id} again in {wait:?}: {why}", adapter.name());
        tokio::time::sleep(wait).await;
    }
}

/// How long an adapter waits before it connects again: longer each time, until a connection
/// holds for a while.
pub struct Backoff(Duration);

impl Backoff {
    const FIRST: Duration = Duration::from_secs(1);
    const LONGEST: Duration = Duration::from_secs(60);

    /// The wait after a connection that lasted this long.
    pub fn after(&mut self, lasted: Duration) -> Duration {
        if lasted >= Self::LONGEST {
            self.0 = Self::FIRST;
        }
        let wait = self.0;
        self.0 = (wait * 2).min(Self::LONGEST);
        wait
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff(Self::FIRST)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_grows_until_a_connection_holds() {
        let mut backoff = Backoff::default();
        let short = Duration::from_secs(3);
        let waits: Vec<u64> = (0..8).map(|_| backoff.after(short).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(backoff.after(Duration::from_secs(3600)).as_secs(), 1);
        assert_eq!(backoff.after(short).as_secs(), 2);
    }
}
