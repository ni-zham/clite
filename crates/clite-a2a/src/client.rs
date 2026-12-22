//! Talking to another agent: its card, `SendMessage`, `GetTask`, `CancelTask`.
//!
//! An agent may have several addresses (its WireGuard address first, its Tailscale name as a
//! fallback). A request goes to the address that worked last; when that one cannot be
//! reached the next is tried, so a dropped tunnel moves traffic to the other without anyone
//! doing anything. A refused token or a JSON-RPC error is an answer, not an unreachable
//! address, and is not retried elsewhere. Neither is a message that may have arrived although
//! no answer came: the agent could do the work twice. A peer reached `via` a hub is sent to the
//! hub, with the route extension naming the real target. The token never appears in an error or
//! log.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use clite_core::Paths;

use crate::config::{AgentsConfig, Peer};
use crate::trace::{ROUTE_EXTENSION, TRACE_EXTENSION, Trace};
use crate::types::{
    Message, PROTOCOL_VERSION, SendResult, Task, codes, legacy_method, rpc_request, task_from_value,
};

/// The largest reply body read.
pub const MAX_REPLY_BYTES: usize = 16 << 20;
/// A request gets a second more for each of these: files go through slow tunnels too.
const BYTES_PER_SECOND: usize = 128 << 10;

#[derive(Debug, Clone, PartialEq)]
pub enum ClientError {
    /// No address answered (the reasons, one per address).
    Unreachable(String),
    /// The message was sent and no answer came: the agent may have it.
    NoAnswer(String),
    /// The agent refused the token.
    Auth(String),
    /// The agent answered with a JSON-RPC error.
    Rpc { code: i64, message: String },
    /// The agent answered something that is not A2A.
    Protocol(String),
    /// Not configured (unknown peer, missing token).
    Config(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Unreachable(m) => write!(f, "unreachable: {m}"),
            ClientError::NoAnswer(m) => {
                write!(f, "no answer came, so it is not known whether it got the message: {m}")
            }
            ClientError::Auth(m) => write!(f, "refused: {m}"),
            ClientError::Rpc { code, message } => write!(f, "error {code}: {message}"),
            ClientError::Protocol(m) => write!(f, "bad reply: {m}"),
            ClientError::Config(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ClientError {}

/// Which address of each agent answered last (by the address list's first entry).
static PREFERRED: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// How to reach one agent.
#[derive(Debug, Clone)]
pub struct Client {
    /// The agent the work is for.
    pub peer: String,
    /// The agent actually contacted (the peer itself, or its hub).
    pub contact: String,
    pub addresses: Vec<String>,
    token: Option<String>,
    pub timeout: Duration,
    /// Set when the work goes through a hub: the route target.
    pub route_target: Option<String>,
}

fn scrub(text: &str, token: Option<&str>) -> String {
    match token.filter(|t| !t.is_empty()) {
        Some(t) => text.replace(t, "[REDACTED]"),
        None => text.to_string(),
    }
}

impl Client {
    /// The client for `peer` from the config, with its token from `.env`. A peer `via` a hub
    /// is reached at the hub's addresses with the hub's token.
    pub fn for_peer(config: &AgentsConfig, paths: &Paths, peer: &str) -> Result<Client, ClientError> {
        let target = config
            .peers
            .get(peer)
            .ok_or_else(|| ClientError::Config(format!("unknown agent '{peer}' (not under agents.peers)")))?;
        let (contact, route_target): (&Peer, Option<String>) = match &target.via {
            Some(hub) => (
                config
                    .peers
                    .get(hub)
                    .ok_or_else(|| ClientError::Config(format!("hub '{hub}' is not configured")))?,
                Some(peer.to_string()),
            ),
            None => (target, None),
        };
        let token = paths.secret(&contact.token_env).filter(|t| !t.is_empty());
        Ok(Client {
            peer: peer.to_string(),
            contact: contact.name.clone(),
            addresses: contact.addresses.clone(),
            token,
            timeout: contact.timeout,
            route_target,
        })
    }

    /// A client for explicit addresses (tests, `agents ping <url>`).
    pub fn direct(peer: &str, addresses: Vec<String>, token: Option<String>, timeout: Duration) -> Client {
        Client { peer: peer.into(), contact: peer.into(), addresses, token, timeout, route_target: None }
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    fn http(&self) -> Result<reqwest::Client, ClientError> {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(self.timeout)
            // Ends before the whole request does: only then is it known that nothing was sent.
            .connect_timeout((self.timeout / 2).min(Duration::from_secs(10)))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("clite-rust/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ClientError::Config(format!("could not set up the HTTP client: {e}")))
    }

    /// The addresses in the order to try: the one that answered last first.
    fn ordered(&self) -> Vec<String> {
        let start = self
            .addresses
            .first()
            .and_then(|key| PREFERRED.lock().unwrap().get(key).copied())
            .filter(|i| *i < self.addresses.len())
            .unwrap_or(0);
        let mut out = self.addresses.clone();
        out.rotate_left(start);
        out
    }

    fn remember(&self, address: &str) {
        if let (Some(key), Some(i)) =
            (self.addresses.first(), self.addresses.iter().position(|a| a == address))
        {
            PREFERRED.lock().unwrap().insert(key.clone(), i);
        }
    }

    async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, PostError> {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| PostError::Lost(reason(&e)))? {
            if body.len() + chunk.len() > MAX_REPLY_BYTES {
                return Err(PostError::Protocol("reply too large".into()));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// GET the agent card from the first address that answers. Returns the card and the
    /// address it came from.
    pub async fn fetch_card(&self) -> Result<(Value, String), ClientError> {
        if self.addresses.is_empty() {
            return Err(ClientError::Config(format!("agent '{}' has no addresses", self.contact)));
        }
        let http = self.http()?;
        let mut reasons = Vec::new();
        for address in self.ordered() {
            for path in ["/.well-known/agent-card.json", "/.well-known/agent.json"] {
                match http.get(format!("{address}{path}")).send().await {
                    Err(e) => {
                        reasons.push(format!("{address}: {}", scrub(&reason(&e), self.token.as_deref())));
                        break;
                    }
                    Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => continue,
                    Ok(r) if !r.status().is_success() => {
                        reasons.push(format!("{address}: HTTP {}", r.status().as_u16()));
                        break;
                    }
                    Ok(r) => {
                        let body = match Self::read_body(r).await {
                            Ok(body) => body,
                            Err(PostError::Protocol(e)) => return Err(ClientError::Protocol(e)),
                            Err(e) => {
                                reasons.push(format!("{address}: {}", e.text(self.token.as_deref())));
                                break;
                            }
                        };
                        let card: Value = serde_json::from_slice(&body)
                            .map_err(|e| ClientError::Protocol(format!("the agent card is not JSON: {e}")))?;
                        self.remember(&address);
                        return Ok((card, address));
                    }
                }
            }
        }
        Err(ClientError::Unreachable(reasons.join("; ")))
    }

    async fn post(&self, http: &reqwest::Client, address: &str, body: &Value) -> Result<Value, PostError> {
        let body = body.to_string();
        let mut request = http
            .post(address)
            .timeout(self.timeout + Duration::from_secs((body.len() / BYTES_PER_SECOND) as u64))
            .header("A2A-Version", PROTOCOL_VERSION)
            .header("A2A-Extensions", TRACE_EXTENSION)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|e| match e.is_connect() || e.is_builder() {
            true => PostError::NotSent(reason(&e)),
            false => PostError::Lost(reason(&e)),
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(PostError::Auth(format!("HTTP {}", status.as_u16())));
        }
        let bytes = Self::read_body(response).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| PostError::Protocol(format!("HTTP {}: not JSON-RPC", status.as_u16())))
    }

    /// One JSON-RPC call. A method the agent does not know is retried under its 0.3 name. A call
    /// that may have arrived goes to the next address only when a second time does no harm.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        if self.addresses.is_empty() {
            return Err(ClientError::Config(format!("agent '{}' has no addresses", self.contact)));
        }
        let http = self.http()?;
        let id = json!(uuid::Uuid::new_v4().to_string());
        let mut reasons = Vec::new();
        for address in self.ordered() {
            let mut name = method.to_string();
            loop {
                let body = rpc_request(&id, &name, params.clone());
                match self.post(&http, &address, &body).await {
                    Err(PostError::Auth(e)) => {
                        return Err(ClientError::Auth(format!("{} refused the token ({e})", self.contact)));
                    }
                    Err(PostError::Protocol(e)) => return Err(ClientError::Protocol(e)),
                    Err(e @ PostError::Lost(_)) if method == "SendMessage" => {
                        let why = e.text(self.token.as_deref());
                        return Err(ClientError::NoAnswer(format!("{address}: {why}")));
                    }
                    Err(e) => {
                        reasons.push(format!("{address}: {}", e.text(self.token.as_deref())));
                        break;
                    }
                    Ok(reply) => {
                        self.remember(&address);
                        if let Some(error) = reply.get("error") {
                            let code = error.get("code").and_then(Value::as_i64).unwrap_or(codes::INTERNAL);
                            if code == codes::METHOD_NOT_FOUND
                                && let Some(legacy) = legacy_method(&name)
                            {
                                name = legacy.to_string();
                                continue;
                            }
                            // A plain text where the request never got as far as JSON-RPC (too many).
                            let message = error.as_str().or_else(|| error.get("message")?.as_str());
                            let message = message.unwrap_or("error");
                            return Err(ClientError::Rpc {
                                code,
                                message: scrub(message, self.token.as_deref()),
                            });
                        }
                        return reply.get("result").cloned().ok_or_else(|| {
                            ClientError::Protocol("a JSON-RPC reply without a result".into())
                        });
                    }
                }
            }
        }
        Err(ClientError::Unreachable(reasons.join("; ")))
    }

    /// Send a message. `return_immediately` asks for the task at once instead of waiting.
    pub async fn send_message(
        &self,
        mut message: Message,
        trace: &Trace,
        return_immediately: bool,
    ) -> Result<SendResult, ClientError> {
        {
            let metadata = message.metadata_mut();
            metadata.insert(TRACE_EXTENSION.into(), trace.to_value());
            if let Some(target) = &self.route_target {
                metadata.insert(ROUTE_EXTENSION.into(), json!({"target": target}));
            }
        }
        if !message.extensions.iter().any(|e| e == TRACE_EXTENSION) {
            message.extensions.push(TRACE_EXTENSION.into());
        }
        let params = json!({
            "message": message,
            "configuration": {
                "acceptedOutputModes": ["text/plain", "application/json"],
                "returnImmediately": return_immediately,
                "blocking": !return_immediately,
            },
        });
        let result = self.call("SendMessage", params).await?;
        SendResult::from_value(&result).map_err(ClientError::Protocol)
    }

    pub async fn get_task(&self, task_id: &str) -> Result<Task, ClientError> {
        let result = self.call("GetTask", json!({"id": task_id})).await?;
        task_from_value(&result).map_err(ClientError::Protocol)
    }

    pub async fn cancel_task(&self, task_id: &str) -> Result<Task, ClientError> {
        let result = self.call("CancelTask", json!({"id": task_id})).await?;
        task_from_value(&result).map_err(ClientError::Protocol)
    }
}

/// What went wrong with a request, down to its cause: the error itself only says that it failed.
fn reason(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(deeper) = cause.source() {
        cause = deeper;
    }
    if error.is_timeout() { format!("took too long ({cause})") } else { cause.to_string() }
}

/// Why one address gave no JSON-RPC reply.
enum PostError {
    /// The connection was not made: nothing was sent.
    NotSent(String),
    /// It broke, or took too long, after that.
    Lost(String),
    Auth(String),
    Protocol(String),
}

impl PostError {
    fn text(&self, token: Option<&str>) -> String {
        let (PostError::NotSent(e) | PostError::Lost(e) | PostError::Auth(e) | PostError::Protocol(e)) = self;
        scrub(e, token)
    }
}
