//! One JSON-RPC connection (port of `rpc/server.py`). Transport-agnostic: the stdio loop and
//! the WebSocket handler read messages and hand them to [`RpcServer::handle_message`]; replies,
//! events and server requests go out through the [`Transport`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};

use clite_core::Config;

use crate::hub::{Hub, To};
use crate::peer::{Asked, ServerRequests};
use crate::protocol::{
    INVALID_REQUEST, METHOD_NAMES, METHOD_NOT_FOUND, PARSE_ERROR, PROTOCOL_VERSION, RpcError,
    SESSION_NOT_FOUND, response,
};
use crate::session::RpcSession;
use crate::transport::Transport;

/// Called with every answer a client gives to a server request (name, params, answer).
type AnswerHook = Box<dyn Fn(&str, &Value, Option<&Value>) + Send + Sync>;

/// What a client sends to a session one after the other takes effect in that order. These are
/// quick, or wait only after they have taken effect.
const IN_ORDER: &[&str] = &[
    "prompt.submit",
    "session.steer",
    "session.interrupt",
    "session.close",
    "slash.exec",
    "queue.remove",
    "queue.clear",
];

/// The answer to one request. It normally goes out when the method returns.
pub(crate) struct Reply {
    id: Value,
    sent: bool,
}

impl Reply {
    /// Answer now and not when the method returns: before anything else is told.
    pub(crate) fn now(&mut self, server: &RpcServer, result: Value) -> Value {
        if !std::mem::replace(&mut self.sent, true) {
            server.respond(self.id.clone(), Ok(result.clone()));
        }
        result
    }
}

pub struct RpcServer {
    hub: Arc<Hub>,
    transport: Arc<dyn Transport>,
    pub platform: String,
    sessions: Mutex<HashMap<String, Arc<RpcSession>>>,
    requests: ServerRequests,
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
            requests: ServerRequests::new("srq"),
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

    /// Where events for this client go.
    pub(crate) fn to(&self) -> To {
        if self.is_closed() { To::Log } else { To::Client(self.transport.clone()) }
    }

    pub(crate) fn write_event(&self, params: Value) {
        self.transport.write(json!({"jsonrpc": "2.0", "method": "event", "params": params}));
    }

    /// Ask the client about `session` and wait for its reply, at most `timeout`.
    pub(crate) async fn request_client(
        &self,
        session: &str,
        name: &str,
        params: &Value,
        timeout: Duration,
    ) -> Asked {
        let asked = self.requests.ask(self.transport.as_ref(), session, name, params, timeout).await;
        if let Asked::Answered(answer) = &asked
            && let Some(f) = self.on_answer.lock().unwrap().as_ref()
        {
            f(name, params, answer.as_ref());
        }
        asked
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
            self.requests.answer(&id, &map); // a reply to one of our requests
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
        let in_order = IN_ORDER.contains(&name.as_str());
        let call = async move {
            let mut reply = Reply { id, sent: false };
            let outcome = crate::methods::dispatch(&me, &name, params, &mut reply).await;
            if let Err(e) = &outcome
                && e.code == crate::protocol::INTERNAL_ERROR
            {
                tracing::error!("RPC handler {name} failed: {}", e.message);
            }
            if !reply.sent {
                me.respond(reply.id, outcome);
            }
        };
        if in_order {
            crate::peer::start(call);
        } else {
            tokio::spawn(call);
        }
    }

    /// Run one method and return its result (tests and embedders).
    pub async fn call(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        if !METHOD_NAMES.contains(&method) {
            return Err(RpcError::new(METHOD_NOT_FOUND, format!("unknown method: {method}")));
        }
        crate::methods::dispatch(self, method, params, &mut Reply { id: Value::Null, sent: false }).await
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

    /// Serve `session` on this connection. If the client has left meanwhile, the session is held
    /// for it like the others.
    pub fn add_session(&self, session: Arc<RpcSession>) {
        {
            let mut sessions = self.sessions.lock().unwrap();
            if !self.is_closed() {
                sessions.insert(session.id.clone(), session);
                return;
            }
        }
        if !self.hub.detached.detach(session.clone()) {
            session.close();
        }
    }

    pub fn remove_session(&self, session_id: &str) {
        let session = self.sessions.lock().unwrap().remove(session_id);
        if let Some(session) = session {
            session.close(); // it tells nothing from here on, so the log stays without it
        }
        self.hub.log.lock().unwrap().forget(session_id);
    }

    /// Let go of a session that another connection takes. Its open questions are asked there.
    pub(crate) fn release_session(&self, session_id: &str) {
        self.sessions.lock().unwrap().remove(session_id);
        self.requests.give_up(session_id);
    }

    // ── lifecycle ────────────────────────────────────────────────────────────────────────

    pub fn announce(&self) {
        let version = json!({"version": env!("CARGO_PKG_VERSION"), "protocol_version": PROTOCOL_VERSION});
        self.hub.emit(|| self.to(), "gateway.ready", "", version);
    }

    /// The connection is gone: hold its sessions for the grace period (a running turn goes on
    /// and can be picked up again), or close them when there is none.
    pub fn close(&self) {
        let homeless: Vec<_> = {
            // Under the log's lock no session is about to move to or from here.
            let _moving = self.hub.log.lock().unwrap();
            if self.closed.swap(true, Ordering::SeqCst) {
                return;
            }
            let mut sessions = self.sessions.lock().unwrap();
            sessions.drain().map(|(_, s)| s).filter(|s| !self.hub.detached.detach(s.clone())).collect()
        };
        for session in homeless {
            session.close();
        }
        self.requests.close();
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
