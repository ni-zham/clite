//! What makes a reconnect cheap (port of `rpc/replay.py`).
//!
//! [`EventLog`] numbers every event and keeps the last few per session, so a client that comes
//! back says how far it got and receives exactly what followed. The numbering is per process,
//! not per connection: a "last seq" means the same on both sides of a disconnect.
//!
//! [`DetachedSessions`] keeps the sessions of a connection that went away for a grace period,
//! so a running turn goes on and can be picked up again.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::session::RpcSession;

pub const DEFAULT_PER_SESSION: usize = 500;
pub const DEFAULT_SESSIONS: usize = 64;
pub const DEFAULT_GRACE: Duration = Duration::from_secs(120);
/// "Dropped up to N" notes kept, oldest forgotten first.
const DROPPED_NOTES: usize = 256;

/// The numbered, bounded record of sent events. Callers hold its lock across numbering,
/// remembering and writing (see `Hub::emit`), and across reading in `session.attach`, so an
/// event is never both delivered live and replayed.
#[derive(Debug)]
pub struct EventLog {
    pub per_session: usize,
    pub sessions: usize,
    seq: u64,
    /// Insertion order, for evicting the oldest session.
    order: VecDeque<String>,
    buffers: HashMap<String, VecDeque<Value>>,
    dropped: HashMap<String, u64>,
    dropped_order: VecDeque<String>,
}

impl Default for EventLog {
    fn default() -> Self {
        EventLog::new(DEFAULT_PER_SESSION, DEFAULT_SESSIONS)
    }
}

fn seq_of(event: &Value) -> u64 {
    event["seq"].as_u64().unwrap_or(0)
}

impl EventLog {
    pub fn new(per_session: usize, sessions: usize) -> Self {
        EventLog {
            per_session: per_session.max(1),
            sessions: sessions.max(1),
            seq: 0,
            order: VecDeque::new(),
            buffers: HashMap::new(),
            dropped: HashMap::new(),
            dropped_order: VecDeque::new(),
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.seq
    }

    pub fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// A new event's `params`, with the next number.
    pub fn number(&mut self, event_type: &str, session_id: &str, payload: Value) -> Value {
        json!({"type": event_type, "session_id": session_id, "payload": payload, "seq": self.next_seq()})
    }

    fn note_dropped(&mut self, session_id: &str, seq: u64) {
        if self.dropped.insert(session_id.to_string(), seq).is_none() {
            self.dropped_order.push_back(session_id.to_string());
        }
        while self.dropped_order.len() > DROPPED_NOTES {
            if let Some(stale) = self.dropped_order.pop_front() {
                self.dropped.remove(&stale);
            }
        }
    }

    /// Keep an event's `params` for a later replay. Connection events (no session) are not kept.
    pub fn remember(&mut self, event: &Value) {
        let session_id = event["session_id"].as_str().unwrap_or("").to_string();
        if session_id.is_empty() {
            return;
        }
        if !self.buffers.contains_key(&session_id) {
            if self.buffers.len() >= self.sessions {
                self.evict_oldest();
            }
            self.buffers.insert(session_id.clone(), VecDeque::new());
            self.order.push_back(session_id.clone());
        }
        let per_session = self.per_session;
        let buffer = self.buffers.get_mut(&session_id).unwrap();
        buffer.push_back(event.clone());
        let mut last_dropped = None;
        while buffer.len() > per_session {
            last_dropped = buffer.pop_front().map(|e| seq_of(&e));
        }
        if let Some(seq) = last_dropped {
            self.note_dropped(&session_id, seq);
        }
    }

    /// `(events after last_seq, complete)`; `complete` is false when there is a hole.
    pub fn missed(&self, session_id: &str, last_seq: u64) -> (Vec<Value>, bool) {
        if last_seq >= self.seq {
            return (Vec::new(), true);
        }
        let Some(buffer) = self.buffers.get(session_id) else {
            return (Vec::new(), false);
        };
        if last_seq < self.dropped.get(session_id).copied().unwrap_or(0) {
            return (Vec::new(), false);
        }
        (buffer.iter().filter(|e| seq_of(e) > last_seq).cloned().collect(), true)
    }

    pub fn forget(&mut self, session_id: &str) {
        self.buffers.remove(session_id);
        self.order.retain(|s| s != session_id);
    }

    fn evict_oldest(&mut self) {
        let Some(oldest) = self.order.pop_front() else { return };
        if let Some(buffer) = self.buffers.remove(&oldest)
            && let Some(last) = buffer.back()
        {
            let seq = seq_of(last);
            self.note_dropped(&oldest, seq);
        }
    }
}

/// Sessions of a closed connection, kept until their grace runs out.
pub struct DetachedSessions {
    grace: Mutex<Duration>,
    held: Mutex<HashMap<String, (Arc<RpcSession>, Instant)>>,
}

impl DetachedSessions {
    pub fn new(grace: Duration) -> Arc<Self> {
        Arc::new(DetachedSessions { grace: Mutex::new(grace), held: Mutex::new(HashMap::new()) })
    }

    pub fn grace(&self) -> Duration {
        *self.grace.lock().unwrap()
    }

    pub fn set_grace(&self, grace: Duration) {
        *self.grace.lock().unwrap() = grace;
    }

    /// Hold on to `session`. False when there is no grace and it should close now.
    pub fn detach(self: &Arc<Self>, session: Arc<RpcSession>) -> bool {
        let grace = self.grace();
        if grace.is_zero() {
            return false;
        }
        self.held.lock().unwrap().insert(session.id.clone(), (session, Instant::now() + grace));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let me = Arc::downgrade(self);
            runtime.spawn(async move {
                tokio::time::sleep(grace).await;
                if let Some(me) = me.upgrade() {
                    me.reap(Instant::now());
                }
            });
        }
        true
    }

    /// Take a session back, or None when it was never here or its grace ran out.
    pub fn adopt(&self, session_id: &str) -> Option<Arc<RpcSession>> {
        let (session, deadline) = self.held.lock().unwrap().remove(session_id)?;
        if Instant::now() >= deadline {
            session.close();
            return None;
        }
        Some(session)
    }

    /// Close whatever has waited past its grace. Returns how many.
    pub fn reap(&self, now: Instant) -> usize {
        let expired: Vec<Arc<RpcSession>> = {
            let mut held = self.held.lock().unwrap();
            let ids: Vec<String> =
                held.iter().filter(|(_, (_, d))| *d <= now).map(|(k, _)| k.clone()).collect();
            ids.iter().filter_map(|id| held.remove(id)).map(|(s, _)| s).collect()
        };
        for session in &expired {
            session.close();
        }
        expired.len()
    }

    /// Close a held session that has nothing to do, without waiting for its client. False when
    /// it is not held here, or at work.
    pub fn close_idle(&self, session_id: &str) -> bool {
        let session = {
            let mut held = self.held.lock().unwrap();
            if !held.get(session_id).is_some_and(|(s, _)| !s.busy()) {
                return false;
            }
            held.remove(session_id)
        };
        if let Some((session, _)) = &session {
            session.close();
        }
        session.is_some()
    }

    pub fn count(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    /// Close every held session (shutdown).
    pub fn close_all(&self) {
        let all: Vec<_> = self.held.lock().unwrap().drain().map(|(_, (s, _))| s).collect();
        for session in all {
            session.close();
        }
    }
}
