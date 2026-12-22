//! Hop counting against loops, as an A2A extension carried in message metadata.
//!
//! A2A has no hop count of its own. Every message C-lite sends carries, under the extension's
//! URI in `metadata`, where the work started (`trace_id`), how many agents it has passed
//! (`hop`), the most it may pass (`max_hops`), which agents it passed (`path`) and an optional
//! deadline. A receiver refuses a task that is out of hops, that comes back to an agent
//! already on its path, or that is past its deadline. Agents that do not know the extension
//! just pass the metadata on or drop it; the connector's own per-agent limits still apply.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;

/// The extension's URI (in the agent card, the `A2A-Extensions` header and `metadata`).
pub const TRACE_EXTENSION: &str = "https://github.com/ni-zham/clite/ext/trace/v1";
/// Routing through a hub: `{"target": "<agent>"}` under this URI asks the hub to pass the
/// message on to that agent; no target lets the hub choose.
pub const ROUTE_EXTENSION: &str = "https://github.com/ni-zham/clite/ext/route/v1";

/// The longest path that is kept.
const MOST_NAMES: usize = 64;

/// A word from another agent as one line of at most `most` characters.
pub(crate) fn one_line(text: &str, most: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(most).collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    pub trace_id: String,
    pub hop: u32,
    pub max_hops: u32,
    #[serde(default)]
    pub path: Vec<String>,
    /// RFC 3339; past it, the work is no longer wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
}

impl Trace {
    /// The trace of work that starts here.
    pub fn origin(self_id: &str, max_hops: u32) -> Trace {
        Trace {
            trace_id: uuid::Uuid::new_v4().to_string(),
            hop: 0,
            max_hops,
            path: vec![self_id.to_string()],
            deadline: None,
        }
    }

    /// The trace a message arrives with, or a fresh one naming `sender` when it has none.
    pub fn from_metadata(metadata: Option<&Value>, sender: &str, local_max: u32) -> Trace {
        metadata
            .and_then(|m| m.get(TRACE_EXTENSION))
            .and_then(|t| serde_json::from_value::<Trace>(t.clone()).ok())
            .map(|mut t| {
                t.max_hops = t.max_hops.min(local_max).max(1);
                // Names of agents nobody here knows: they stand in prompts and logs.
                t.path.truncate(MOST_NAMES);
                t.path = t.path.iter().map(|name| one_line(name, 80)).collect();
                t.trace_id = one_line(&t.trace_id, 80);
                t
            })
            .unwrap_or_else(|| Trace {
                trace_id: uuid::Uuid::new_v4().to_string(),
                hop: 1,
                max_hops: local_max,
                path: vec![sender.to_string()],
                deadline: None,
            })
    }

    /// Whether `self_id` may take this work on. Err names why not.
    pub fn admit(&self, self_id: &str) -> Result<(), String> {
        if self.hop >= self.max_hops {
            return Err(format!("out of hops ({} of {})", self.hop, self.max_hops));
        }
        if self.path.iter().any(|p| p == self_id) {
            return Err(format!("loop: this work already passed {self_id} ({})", self.path.join(" -> ")));
        }
        if let Some(deadline) = &self.deadline
            && let Ok(at) = chrono::DateTime::parse_from_rfc3339(deadline)
            && at < chrono::Utc::now()
        {
            return Err(format!("past its deadline ({deadline})"));
        }
        Ok(())
    }

    /// The trace to send on when `self_id` passes the work to another agent.
    pub fn next(&self, self_id: &str) -> Trace {
        let mut next = self.clone();
        next.hop += 1;
        if next.path.last().map(String::as_str) != Some(self_id) {
            next.path.push(self_id.to_string());
        }
        next
    }

    /// Hops left after the next one.
    pub fn remaining(&self) -> u32 {
        self.max_hops.saturating_sub(self.hop + 1)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

// ── which session works for which incoming task ──────────────────────────────────────────

/// The incoming task a running session serves, so the `a2a_send` tool in that session can count
/// the hop (and refuse when the policy forbids passing work on).
#[derive(Debug, Clone)]
pub struct SessionLink {
    pub trace: Trace,
    pub may_forward: bool,
    pub peer: String,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, SessionLink>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// A session is linked to its task until this is dropped.
#[derive(Debug)]
#[must_use = "the link ends when this is dropped"]
pub struct Linked(String);

impl Drop for Linked {
    fn drop(&mut self) {
        SESSIONS.lock().unwrap().remove(&self.0);
    }
}

pub fn link_session(session_id: &str, link: SessionLink) -> Linked {
    SESSIONS.lock().unwrap().insert(session_id.to_string(), link);
    Linked(session_id.to_string())
}

/// The session `child` works for `parent`: what holds for the parent's task holds for it too.
pub fn share_link(parent: &str, child: &str) -> Option<Linked> {
    session_link(parent).map(|link| link_session(child, link))
}

pub fn session_link(session_id: &str) -> Option<SessionLink> {
    SESSIONS.lock().unwrap().get(session_id).cloned()
}
