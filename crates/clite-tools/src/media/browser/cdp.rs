//! A small Chrome DevTools Protocol client: one WebSocket to the browser, commands matched to
//! their replies by id, and events handed to whoever listens. What Playwright did for the
//! Python tool, reduced to the calls the `browser` tool makes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// One CDP event: its method, its params and the target session it came from.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

/// One frame from the browser: the reply to a command, or an event.
#[derive(Debug, Clone)]
pub enum Incoming {
    Reply { id: u64, outcome: Result<Value, String> },
    Event(CdpEvent),
}

/// Read one frame. `None` for anything that is neither a reply nor an event.
pub fn decode(text: &str) -> Option<Incoming> {
    let message: Value = serde_json::from_str(text).ok()?;
    if let Some(id) = message.get("id").and_then(Value::as_u64) {
        let outcome = match message.get("error") {
            Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("CDP error").to_string()),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        return Some(Incoming::Reply { id, outcome });
    }
    let method = message.get("method").and_then(Value::as_str)?;
    Some(Incoming::Event(CdpEvent {
        method: method.to_string(),
        params: message.get("params").cloned().unwrap_or(Value::Null),
        session_id: message.get("sessionId").and_then(Value::as_str).map(str::to_string),
    }))
}

/// Write one command, addressed to a target session when `session` is set.
pub fn encode(id: u64, session: Option<&str>, method: &str, params: Value) -> String {
    let mut message = json!({"id": id, "method": method, "params": params});
    if let Some(session) = session {
        message["sessionId"] = json!(session);
    }
    message.to_string()
}

type Waiters = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// A connection to a browser's DevTools endpoint (`ws://host:port/devtools/browser/<id>`).
pub struct CdpClient {
    next_id: AtomicU64,
    outgoing: mpsc::UnboundedSender<String>,
    waiters: Waiters,
    events: broadcast::Sender<CdpEvent>,
    closed: tokio_util::sync::CancellationToken,
}

impl CdpClient {
    pub async fn connect(endpoint: &str) -> Result<Arc<Self>, String> {
        let (socket, _) =
            tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(endpoint))
                .await
                .map_err(|_| format!("timed out connecting to {endpoint}"))?
                .map_err(|e| format!("cannot connect to the browser at {endpoint}: {e}"))?;
        let (mut sink, mut stream) = socket.split();
        let (outgoing, mut queue) = mpsc::unbounded_channel::<String>();
        let waiters: Waiters = Arc::new(Mutex::new(HashMap::new()));
        let (events, _) = broadcast::channel(256);
        let closed = tokio_util::sync::CancellationToken::new();
        let client = Arc::new(CdpClient {
            next_id: AtomicU64::new(0),
            outgoing,
            waiters: waiters.clone(),
            events: events.clone(),
            closed: closed.clone(),
        });
        {
            let closed = closed.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = closed.cancelled() => break,
                        text = queue.recv() => match text {
                            Some(text) => if sink.send(WsMessage::text(text)).await.is_err() { break },
                            None => break,
                        },
                    }
                }
                let _ = sink.close().await;
            });
        }
        tokio::spawn(async move {
            while let Some(Ok(frame)) = stream.next().await {
                let text = match frame {
                    WsMessage::Text(t) => t.to_string(),
                    WsMessage::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    WsMessage::Close(_) => break,
                    _ => continue,
                };
                match decode(&text) {
                    Some(Incoming::Reply { id, outcome }) => {
                        if let Some(tx) = waiters.lock().unwrap().remove(&id) {
                            let _ = tx.send(outcome);
                        }
                    }
                    Some(Incoming::Event(event)) => {
                        let _ = events.send(event);
                    }
                    None => {}
                }
            }
            closed.cancel();
            // Whoever still waits hears that the browser went away.
            waiters.lock().unwrap().clear();
        });
        Ok(client)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    /// Send a command (to a target session when `session` is set) and wait for its result.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.is_closed() {
            return Err("the browser connection is closed".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().unwrap().insert(id, tx);
        if self.outgoing.send(encode(id, session, method, params)).is_err() {
            self.waiters.lock().unwrap().remove(&id);
            return Err("the browser connection is closed".into());
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(outcome)) => outcome.map_err(|e| format!("{method}: {e}")),
            Ok(Err(_)) => Err("the browser connection closed".into()),
            Err(_) => {
                self.waiters.lock().unwrap().remove(&id);
                Err(format!("{method} timed out after {}s", timeout.as_secs_f64()))
            }
        }
    }

    /// Send a command without waiting for its reply.
    pub fn send(&self, session: Option<&str>, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.outgoing.send(encode(id, session, method, params));
    }

    pub fn close(&self) {
        self.closed.cancel();
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}
