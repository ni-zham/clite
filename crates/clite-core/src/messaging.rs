//! The bridge between tools and a running messaging gateway (`send_message`, `send_file`).
//!
//! The gateway registers itself here while it runs, and tells which chat each of its sessions
//! came from. The tools look both up by the calling session's id, so they work only in a
//! process where a gateway is running, and only for destinations the gateway allows.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use async_trait::async_trait;
use serde_json::Value;

/// What the gateway offers the messaging tools.
#[async_trait]
pub trait MessageGateway: Send + Sync {
    /// Send `text` to `target` (a platform name or `platform:chat id`). Returns where it went.
    async fn send_to(&self, target: &str, text: &str, origin: Option<&Value>) -> Result<String, String>;
    /// Send a local file to `target`, under the same destination rules.
    async fn send_file_to(
        &self,
        target: &str,
        path: &str,
        caption: &str,
        origin: Option<&Value>,
    ) -> Result<String, String>;
    /// Deliver a scheduled job's output to `target` (`origin`, `platform:chat id` or a
    /// platform's home channel), labelled with the job's name. The target was checked when the
    /// job was made, so the gateway's send rules for the agent do not apply here.
    async fn deliver_job(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
    ) -> Result<(), String> {
        let target = if target == "origin" {
            let o = origin.cloned().unwrap_or(Value::Null);
            let platform = o.get("platform").and_then(Value::as_str).unwrap_or("");
            let chat = o.get("chat_id").map(|c| c.as_str().map(str::to_string).unwrap_or(c.to_string()));
            format!("{platform}:{}", chat.unwrap_or_default())
        } else {
            target.to_string()
        };
        self.send_to(&target, &format!("[{label}]\n{text}"), origin).await.map(|_| ())
    }
    /// [`MessageGateway::deliver_job`] with inline buttons under the message: `buttons` is a
    /// list of rows, each a list of `{"text", "callback_data"}`. A gateway that cannot draw
    /// buttons sends the text alone.
    async fn deliver_job_with_buttons(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
        buttons: &Value,
    ) -> Result<(), String> {
        let _ = buttons;
        self.deliver_job(target, origin, label, text).await
    }
    /// [`MessageGateway::deliver_job_with_buttons`] for a suggestion: the message sent is
    /// linked to `feedback_ref` (the autonomous loop's feedback memory), so a reaction to it is
    /// an answer to that suggestion. A gateway that cannot link messages just delivers.
    async fn deliver_job_with_feedback(
        &self,
        target: &str,
        origin: Option<&Value>,
        label: &str,
        text: &str,
        buttons: Option<&Value>,
        feedback_ref: &str,
    ) -> Result<(), String> {
        let _ = feedback_ref;
        match buttons {
            Some(buttons) => self.deliver_job_with_buttons(target, origin, label, text, buttons).await,
            None => self.deliver_job(target, origin, label, text).await,
        }
    }
    /// Start a conversation in the operator's chat (`autonomy.escalate_to`, or a platform's
    /// home channel): `text` joins that chat's session as the assistant's message, so the
    /// user's reply continues from it. With `feedback_ref` the message offers "never suggest
    /// this again" and a reaction to it is an answer. `false` when there is no operator chat,
    /// its platform is not connected, a turn is running there, or the message did not go out.
    async fn post_initiative(&self, text: &str, feedback_ref: &str) -> bool {
        let _ = (text, feedback_ref);
        false
    }
    /// A platform's pushed update reaching the server (`/api/webhooks/<platform>`):
    /// `(HTTP status, accepted)`. 404 when no connected adapter takes it.
    async fn webhook(&self, _platform: &str, _body: &[u8], _secret: Option<&str>) -> (u16, bool) {
        (404, false)
    }
    /// A platform's subscription check (WhatsApp's `GET` with `hub.challenge`), given the query
    /// parameters: `(HTTP status, body to answer with)`. 404 when no connected adapter takes it.
    async fn webhook_verify(&self, _platform: &str, _query: &HashMap<String, String>) -> (u16, String) {
        (404, String::new())
    }
}

/// Where a gateway session came from: its chat (`origin`) and its media directory.
#[derive(Debug, Clone, Default)]
pub struct SessionOrigin {
    pub origin: Value,
    pub session_key: String,
    pub media_dir: Option<std::path::PathBuf>,
}

fn active_cell() -> &'static RwLock<Option<Arc<dyn MessageGateway>>> {
    static CELL: OnceLock<RwLock<Option<Arc<dyn MessageGateway>>>> = OnceLock::new();
    CELL.get_or_init(|| RwLock::new(None))
}

fn origins() -> &'static Mutex<HashMap<String, SessionOrigin>> {
    static CELL: OnceLock<Mutex<HashMap<String, SessionOrigin>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the running gateway (`None` when it stops).
pub fn set_active(gateway: Option<Arc<dyn MessageGateway>>) {
    let mut active = active_cell().write().unwrap();
    // Still under the lock: a gateway that registers next does not lose the chats it adds.
    if gateway.is_none() {
        origins().lock().unwrap().clear();
    }
    *active = gateway;
}

/// The running gateway in this process, if any.
pub fn active() -> Option<Arc<dyn MessageGateway>> {
    active_cell().read().unwrap().clone()
}

/// Remember which chat the session `session_id` belongs to.
pub fn set_origin(session_id: &str, origin: SessionOrigin) {
    origins().lock().unwrap().insert(session_id.to_string(), origin);
}

/// Forget a session's chat (it was closed or replaced).
pub fn clear_origin(session_id: &str) {
    origins().lock().unwrap().remove(session_id);
}

/// The chat the session `session_id` belongs to, if a gateway started it.
pub fn origin_of(session_id: &str) -> Option<SessionOrigin> {
    origins().lock().unwrap().get(session_id).cloned()
}
