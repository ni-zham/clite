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
    /// A platform's pushed update reaching the server (`/api/webhooks/<platform>`):
    /// `(HTTP status, accepted)`. 404 when no connected adapter takes it.
    async fn webhook(&self, _platform: &str, _body: &[u8], _secret: Option<&str>) -> (u16, bool) {
        (404, false)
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
    *active_cell().write().unwrap() = gateway;
    if active_cell().read().unwrap().is_none() {
        origins().lock().unwrap().clear();
    }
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
