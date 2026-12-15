//! One JSON-RPC connection (port of `rpc/server.py`). Transport-agnostic: the stdio loop and
//! the WebSocket handler read messages and hand them to [`RpcServer::handle_message`]; replies,
//! events and server requests go out through the [`Transport`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::oneshot;

use clite_core::Config;

use crate::hub::Hub;
use crate::protocol::{
    INVALID_REQUEST, METHOD_NAMES, METHOD_NOT_FOUND, PARSE_ERROR, PROTOCOL_VERSION, RpcError,
    SESSION_NOT_FOUND, response,
};
use crate::session::RpcSession;
use crate::transport::Transport;

/// Called with every answer a client gives to a server request (name, params, answer).
type AnswerHook = Box<dyn Fn(&str, &Value, Option<&Value>) + Send + Sync>;

pub struct RpcServer {
    hub: Arc<Hub>,
    transport: Arc<dyn Transport>,
    pub platform: String,
    sessions: Mutex<HashMap<String, Arc<RpcSession>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Option<Value>>>>,
    next_request: AtomicU64,
    closed: AtomicBool,
    /// Tells a caller what the client answered to a server request, for an audit trail.
    on_answer: Mutex<Option<AnswerHook>>,
    me: Weak<RpcServer>,
}

impl RpcServer {
    pub fn new(hub: Arc<Hub>, transport: Arc<dyn Transport>, platform: impl Into<String>) -> Arc<Self> {
        let platform = platform.into();
        Arc::new_cyclic(|me| RpcServer {
            hub,
            transport,
            platform,
            sessions: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            next_request: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            on_answer: Mutex::new(None),
            me: me.clone(),
        })
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    pub fn config(&self) -> Config {
        self.hub.factory.config()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn set_on_answer(&self, f: impl Fn(&str, &Value, Option<&Value>) + Send + Sync + 'static) {
        *self.on_answer.lock().unwrap() = Some(Box::new(f));
    }

    // ── outgoing ─────────────────────────────────────────────────────────────────────────

    pub fn emit(&self, event_type: &str, session_id: &str, payload: Value) {
        let transport = (!self.is_closed()).then_some(self.transport.as_ref());
        self.hub.emit(transport, event_type, session_id, payload);
    }

    /// Ask the client and wait for its reply. None on timeout, an error reply or disconnect.
    pub async fn request_client(&self, name: &str, params: Value, timeout: Duration) -> Option<Value> {
        if self.is_closed() {
            return None;
        }
        let id = format!("srq-{}", self.next_request.fetch_add(1, Ordering::SeqCst) + 1);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let sent =
            self.transport.write(json!({"jsonrpc": "2.0", "id": id, "method": name, "params": params}));
        let reply = if sent {
            tokio::time::timeout(timeout, rx).await.ok().and_then(Result::ok).flatten()
        } else {
            None
        };
        self.pending.lock().unwrap().remove(&id);
        if let Some(f) = self.on_answer.lock().unwrap().as_ref() {
            f(name, &params, reply.as_ref());
        }
        reply
    }

    fn respond(&self, id: Value, outcome: Result<Value, RpcError>) {
        if id.is_null() {
            return; // a notification gets no response
        }
        self.transport.write(response(id, outcome));
    }

    // ── incoming ─────────────────────────────────────────────────────────────────────────

    pub fn handle_line(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(message) => self.handle_message(message),
            Err(_) => self.respond(json!(""), Err(RpcError::new(PARSE_ERROR, "invalid JSON"))),
        }
    }

    /// Route one message. Requests run on their own task, so a slow one never holds up the
    /// reply to a server request the same client is about to send.
    pub fn handle_message(&self, message: Value) {
        let Value::Object(map) = message else {
            self.respond(json!(""), Err(RpcError::new(INVALID_REQUEST, "a request must be a JSON object")));
            return;
        };
        let id = map.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = map.get("method") else {
            // A reply to one of our server requests.
            let key = match &id {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if let Some(tx) = self.pending.lock().unwrap().remove(&key) {
                let result = if map.contains_key("error") { None } else { map.get("result").cloned() };
                let _ = tx.send(result);
            }
            return;
        };
        let name = method.as_str().unwrap_or("").to_string();
        if !METHOD_NAMES.contains(&name.as_str()) {
            self.respond(id, Err(RpcError::new(METHOD_NOT_FOUND, format!("unknown method: {name}"))));
            return;
        }
        let params = match map.get("params") {
            None | Some(Value::Null) => json!({}),
            Some(p) => p.clone(),
        };
        let Some(me) = self.me.upgrade() else { return };
        tokio::spawn(async move {
            let outcome = crate::methods::dispatch(&me, &name, params).await;
            if let Err(e) = &outcome
                && e.code == crate::protocol::INTERNAL_ERROR
            {
                tracing::error!("RPC handler {name} failed: {}", e.message);
            }
            me.respond(id, outcome);
        });
    }

    /// Run one method and return its result (tests and embedders).
    pub async fn call(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        if !METHOD_NAMES.contains(&method) {
            return Err(RpcError::new(METHOD_NOT_FOUND, format!("unknown method: {method}")));
        }
        crate::methods::dispatch(self, method, params).await
    }

    // ── sessions ─────────────────────────────────────────────────────────────────────────

    pub fn get_session(&self, session_id: &str) -> Result<Arc<RpcSession>, RpcError> {
        self.sessions.lock().unwrap().get(session_id).cloned().ok_or_else(|| {
            RpcError::new(SESSION_NOT_FOUND, format!("no session {session_id:?}; call session.create first"))
        })
    }

    pub fn sessions(&self) -> Vec<Arc<RpcSession>> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }

    pub fn add_session(&self, session: Arc<RpcSession>) {
        self.sessions.lock().unwrap().insert(session.id.clone(), session);
    }

    pub fn remove_session(&self, session_id: &str) {
        let session = self.sessions.lock().unwrap().remove(session_id);
        self.hub.log.lock().unwrap().forget(session_id);
        if let Some(session) = session {
            session.close();
        }
    }

    /// Bind a session kept from an earlier connection to this one.
    pub fn adopt_session(self: &Arc<Self>, session: Arc<RpcSession>) {
        session.rebind(self);
        self.add_session(session);
    }

    // ── lifecycle ────────────────────────────────────────────────────────────────────────

    pub fn announce(&self) {
        self.emit(
            "gateway.ready",
            "",
            json!({"version": env!("CARGO_PKG_VERSION"), "protocol_version": PROTOCOL_VERSION}),
        );
    }

    /// The connection is gone: hold its sessions for the grace period (a running turn goes on
    /// and can be picked up again), or close them when there is none.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let sessions: Vec<_> = self.sessions.lock().unwrap().drain().map(|(_, s)| s).collect();
        self.pending.lock().unwrap().clear(); // dropping the senders unblocks every waiter
        for session in sessions {
            if !self.hub.detached.detach(session.clone()) {
                session.close();
            }
        }
        self.transport.close();
    }

    /// Wait until no session runs a turn.
    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if !self.sessions().iter().any(|s| s.busy()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }
}
