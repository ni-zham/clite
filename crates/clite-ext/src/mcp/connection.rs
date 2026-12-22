//! One connection to an MCP server: what is asked and answered over it.
//!
//! A server that has to be started again gets a new connection, so nothing of the old one (a
//! late reply, the end of its output) reaches those who wait on the new one.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clite_core::CancellationToken;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::client::{McpError, McpServer};
use super::http::{Failure, HttpTransport};
use super::py_str;
use super::sampling::{self, Caller, SamplingSettings};
use super::stdio::StdioTransport;

/// The way back to the server for the messages it sends.
pub(super) struct Reply {
    /// Sends it an answer without waiting for anything.
    pub send: Box<dyn Fn(Value) + Send + Sync>,
    /// The request of ours whose reply carries its messages (over HTTP).
    pub request: Option<i64>,
}

/// What comes in over a connection, shared with the tasks that read it.
pub(super) struct Inbox {
    pub name: String,
    home: PathBuf,
    /// Our requests the server has not answered yet.
    pending: Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    /// The server announced another tool list. A running session keeps the tools it was built
    /// with; the next one reads them again.
    pub tools_changed: AtomicBool,
    /// Ends the connection and everything done for it.
    pub closed: CancellationToken,
    sampling: SamplingSettings,
    /// How many of the server's requests to our model were taken on this connection.
    sampling_used: AtomicU32,
    /// Those being answered now, by the server's id for them.
    sampling_now: Mutex<HashMap<String, CancellationToken>>,
    sampling_last: Mutex<Option<Instant>>,
    /// The sessions whose calls the server is working on, oldest first: what it asks our model
    /// meanwhile, it asks for one of them.
    callers: Mutex<Vec<(i64, Caller)>>,
}

impl Inbox {
    fn new(server: &McpServer) -> Arc<Self> {
        Arc::new(Inbox {
            name: server.name.clone(),
            home: server.home().to_path_buf(),
            pending: Mutex::default(),
            tools_changed: AtomicBool::new(false),
            closed: CancellationToken::new(),
            sampling: server.sampling_settings().clone(),
            sampling_used: AtomicU32::new(0),
            sampling_now: Mutex::default(),
            sampling_last: Mutex::new(None),
            callers: Mutex::default(),
        })
    }

    /// The connection is over: whoever waits for an answer learns it now.
    pub fn end(&self) {
        self.closed.cancel();
        self.pending.lock().unwrap().clear();
    }

    /// The server is gone. What it said before is read first; then the connection is over.
    pub async fn end_soon(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(1), self.closed.cancelled()).await;
        self.end();
    }

    /// Whether the server waits for an answer of ours: it is not late then (the user may be
    /// reading an approval card).
    pub fn sampling(&self) -> bool {
        !self.sampling_now.lock().unwrap().is_empty()
    }

    /// Whether it does, or did within `window`.
    fn sampling_within(&self, window: Duration) -> bool {
        self.sampling() || self.sampling_last.lock().unwrap().is_some_and(|at| at.elapsed() < window)
    }

    /// A message from the server: an answer, a request, or a notification.
    pub fn receive(self: &Arc<Self>, message: Value, reply: &Arc<Reply>) {
        if message.get("method").is_some() {
            return self.receive_call(&message, reply);
        }
        let Some(id) = message.get("id").and_then(Value::as_i64) else { return };
        let waiter = self.pending.lock().unwrap().remove(&id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(message);
        }
    }

    fn receive_call(self: &Arc<Self>, message: &Value, reply: &Arc<Reply>) {
        let method = message.get("method").map(py_str).unwrap_or_default();
        let Some(id) = message.get("id").cloned() else {
            match method.as_str() {
                "notifications/tools/list_changed" => {
                    self.tools_changed.store(true, Ordering::SeqCst);
                    tracing::info!(
                        "mcp server {} changed its tool list; it applies to the next session",
                        self.name
                    );
                }
                "notifications/cancelled" => {
                    let id = message.pointer("/params/requestId").map(Value::to_string).unwrap_or_default();
                    if let Some(answering) = self.sampling_now.lock().unwrap().get(&id) {
                        answering.cancel();
                    }
                }
                _ => {}
            }
            return;
        };
        match method.as_str() {
            "ping" => (reply.send)(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
            "sampling/createMessage" if self.sampling.enabled => {
                self.answer_sampling(id, message.get("params").cloned().unwrap_or_else(|| json!({})), reply);
            }
            // sampling, roots, elicitation: capabilities this client did not announce
            _ => (reply.send)(error(id, -32601, format!("{method} is not supported by this client"))),
        }
    }

    /// Answer a sampling request in the background: the model call (and the user's approval)
    /// must not hold up the reader, which also carries the answers we wait for. It ends with
    /// the connection, or when the server takes the request back.
    fn answer_sampling(self: &Arc<Self>, id: Value, params: Value, reply: &Arc<Reply>) {
        if self.sampling_used.fetch_add(1, Ordering::SeqCst) >= self.sampling.max_requests {
            let most = self.sampling.max_requests;
            let text = format!("this client answers at most {most} sampling requests per connection");
            return (reply.send)(error(id, sampling::INTERNAL_ERROR, text));
        }
        let cancel = self.closed.child_token();
        let key = id.to_string();
        self.sampling_now.lock().unwrap().insert(key.clone(), cancel.clone());
        let caller = {
            let callers = self.callers.lock().unwrap();
            let exact = callers.iter().find(|(request, _)| Some(*request) == reply.request);
            exact.or(callers.last()).map(|(_, caller)| caller.clone())
        };
        let (inbox, reply) = (self.clone(), reply.clone());
        tokio::spawn(async move {
            let asked = sampling::create_message(
                &inbox.home,
                &inbox.name,
                &inbox.sampling,
                caller.as_deref(),
                &params,
                &cancel,
            );
            let outcome = cancel.run_until_cancelled(asked).await;
            *inbox.sampling_last.lock().unwrap() = Some(Instant::now());
            match outcome {
                Some(Ok(result)) => (reply.send)(json!({"jsonrpc": "2.0", "id": id, "result": result})),
                Some(Err((code, message))) => {
                    tracing::info!("mcp server {}: sampling request refused: {message}", inbox.name);
                    (reply.send)(error(id, code, message));
                }
                // Taken back: the server does not want an answer any more.
                None => {}
            }
            inbox.sampling_now.lock().unwrap().remove(&key);
        });
    }
}

fn error(id: Value, code: i64, message: String) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

enum Transport {
    Stdio(StdioTransport),
    Http(Arc<HttpTransport>),
}

pub(super) struct Connection {
    pub inbox: Arc<Inbox>,
    transport: Transport,
    next_id: AtomicI64,
}

impl Connection {
    /// Start the server's process, or get ready to post to its URL.
    pub fn open(server: &McpServer) -> Result<Self, McpError> {
        let inbox = Inbox::new(server);
        let transport = if server.is_http() {
            Transport::Http(Arc::new(HttpTransport::new(server)?))
        } else {
            Transport::Stdio(StdioTransport::start(server, &inbox)?)
        };
        Ok(Connection { inbox, transport, next_id: AtomicI64::new(0) })
    }

    /// One request; the message that answers it. When nobody waits for the answer any more (it
    /// took too long, or the turn was stopped) the server is told so.
    pub async fn request(
        &self,
        method: &str,
        params: &Value,
        wait: Duration,
        caller: Option<Caller>,
    ) -> Result<Value, Failure> {
        let inbox = &self.inbox;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, mut answer) = oneshot::channel();
        inbox.pending.lock().unwrap().insert(id, tx);
        if let Some(caller) = caller {
            inbox.callers.lock().unwrap().push((id, caller));
        }
        let mut asked = Asked { connection: self, id, method, exchange: None };
        // The connection may have ended before the request was on the list.
        if inbox.closed.is_cancelled() {
            inbox.pending.lock().unwrap().remove(&id);
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        match &self.transport {
            Transport::Stdio(stdio) => stdio.send(&message),
            Transport::Http(http) => {
                asked.exchange = Some(tokio::spawn(http.clone().post(message, inbox.clone())));
            }
        }
        loop {
            tokio::select! {
                biased;
                answer = &mut answer => return match answer {
                    Ok(message) => Ok(message),
                    Err(_) => Err(self.ended().await.into()),
                },
                outcome = finished(&mut asked.exchange) => {
                    // Everything the reply carried was handed on before this.
                    if let Ok(message) = answer.try_recv() {
                        return Ok(message);
                    }
                    inbox.pending.lock().unwrap().remove(&id);
                    outcome?;
                    let name = &inbox.name;
                    return Err(McpError(format!("mcp server '{name}' ended its reply to {method} without an answer")).into());
                }
                () = tokio::time::sleep(wait) => {
                    if inbox.sampling_within(wait) {
                        continue; // it waits for an answer of ours: keep waiting too
                    }
                    return Err(McpError(format!(
                        "mcp server '{}' did not answer {method} within {:.0}s",
                        inbox.name,
                        wait.as_secs_f64()
                    ))
                    .into());
                }
            }
        }
    }

    pub async fn notify(&self, method: &str) -> Result<(), Failure> {
        let message = json!({"jsonrpc": "2.0", "method": method});
        match &self.transport {
            Transport::Stdio(stdio) => {
                stdio.send(&message);
                Ok(())
            }
            Transport::Http(http) => http.clone().post(message, self.inbox.clone()).await,
        }
    }

    /// Why the server does not answer any more.
    async fn ended(&self) -> McpError {
        let how = match &self.transport {
            Transport::Stdio(stdio) => format!("exited{}", stdio.last_words().await),
            Transport::Http(_) => "is not connected".to_string(),
        };
        McpError(format!("mcp server '{}' {how}", self.inbox.name))
    }

    /// Whether requests can go out over it.
    pub fn is_usable(&self) -> bool {
        !self.inbox.closed.is_cancelled()
            && match &self.transport {
                Transport::Stdio(_) => true,
                Transport::Http(http) => !http.session_lost(),
            }
    }

    /// Whether it is usable and answered when it was last asked.
    pub fn is_alive(&self) -> bool {
        self.is_usable()
            && match &self.transport {
                Transport::Stdio(_) => true,
                Transport::Http(http) => http.is_reachable(),
            }
    }

    pub fn agreed_on(&self, protocol_version: String) {
        if let Transport::Http(http) = &self.transport {
            http.agreed_on(protocol_version);
        }
    }

    /// End it. A server process gets a moment to finish by itself.
    pub fn close(&self) {
        if self.inbox.closed.is_cancelled() {
            return;
        }
        self.inbox.end();
        if let Transport::Http(http) = &self.transport {
            http.end_session();
        }
    }

    /// Wait until a closed connection is gone, with its process.
    pub async fn gone(&self) {
        match &self.transport {
            Transport::Stdio(stdio) => stdio.gone.cancelled().await,
            Transport::Http(http) => http.gone.cancelled().await,
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}

/// How an HTTP exchange ended; never, when there is none.
async fn finished(exchange: &mut Option<JoinHandle<Result<(), Failure>>>) -> Result<(), Failure> {
    match exchange {
        Some(exchange) => exchange.await.unwrap_or_else(|e| Err(McpError(e.to_string()).into())),
        None => std::future::pending().await,
    }
}

/// A request that is out. Dropped with its answer still to come, it is taken back.
struct Asked<'a> {
    connection: &'a Connection,
    id: i64,
    method: &'a str,
    /// The HTTP exchange that carries it. Once the answer is here it goes on by itself: the
    /// server may have more to say, and the connection is good for another request at its end.
    exchange: Option<JoinHandle<Result<(), Failure>>>,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        let inbox = &self.connection.inbox;
        inbox.callers.lock().unwrap().retain(|(id, _)| *id != self.id);
        if inbox.pending.lock().unwrap().remove(&self.id).is_none() {
            return;
        }
        if let Some(exchange) = &self.exchange {
            exchange.abort();
        }
        if self.method == "initialize" {
            return; // may not be taken back; the connection is given up with it
        }
        let message = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": self.id, "reason": "the client no longer waits for it"},
        });
        match &self.connection.transport {
            Transport::Stdio(stdio) => stdio.send(&message),
            Transport::Http(http) => {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(http.clone().post(message, inbox.clone()));
                }
            }
        }
    }
}
