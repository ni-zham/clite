//! Streamable HTTP transport for the MCP client (port of `tools/mcp/http.py`).
//!
//! * the first `initialize` POST gets an `Mcp-Session-Id` response header, which every later
//!   request echoes back. A server that no longer knows it (it restarted, the session expired)
//!   says so with a 404, and a new session is started; at the end it is told with a DELETE;
//! * a POST whose body is a request returns either a plain `application/json` body or a
//!   `text/event-stream`, read event by event as it arrives: the server may send requests of
//!   its own (a ping, a sampling request) before the reply, and waits for their answers;
//! * a POST whose body is only a notification is answered with `202 Accepted` and no body.
//!
//! `${NAME}` (or `$NAME`) in a header value is read from the environment or `.env`, and the
//! resolved value is registered as a credential, so it is redacted from what the model reads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_core::{CancellationToken, Paths};
use clite_providers::sse::SseParser;
use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use super::MAX_MESSAGE_BYTES;
use super::client::{McpError, McpServer};
use super::connection::{Inbox, Reply};
use super::oauth::{self, OAuthSettings};

static REFERENCE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap());
pub const DEFAULT_HTTP_TIMEOUT_SECONDS: f64 = 60.0;

/// Whether `value` holds a `${NAME}` or `$NAME` reference that [`resolve_references`] expands.
pub fn value_has_reference(value: &str) -> bool {
    REFERENCE.is_match(value)
}

/// Expand `${NAME}` / `$NAME` references in `value` from the environment or `.env`. `field`
/// names where the value came from, for the error message (e.g. `header 'Authorization'`). A
/// missing variable is an error, not an empty value: a bare 401 or an unauthenticated call
/// would send the user hunting for the wrong problem. When `register`, each resolved value is
/// registered as a credential so it is redacted from what the model reads.
fn resolve_references(
    paths: &Paths,
    value: &str,
    field: &str,
    server: &str,
    register: bool,
) -> Result<String, McpError> {
    let mut missing: Vec<String> = Vec::new();
    let resolved = REFERENCE.replace_all(value, |caps: &regex::Captures| {
        let name = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or_default();
        match paths.secret(name) {
            Some(secret) => {
                if register {
                    clite_tools::gate::register_credential_value(&secret);
                }
                secret
            }
            None => {
                missing.push(name.to_string());
                String::new()
            }
        }
    });
    if !missing.is_empty() {
        return Err(McpError(format!(
            "mcp server '{server}': {field} references {}, which is not set in .env. \
             Add it to .env, or write the value literally.",
            missing.join(", ")
        )));
    }
    Ok(resolved.into_owned())
}

/// Expand `${NAME}` references in a header value. See [`resolve_references`].
pub fn resolve_header_value(
    paths: &Paths,
    value: &str,
    header: &str,
    server: &str,
    register: bool,
) -> Result<String, McpError> {
    resolve_references(paths, value, &format!("header '{header}'"), server, register)
}

/// Expand `${NAME}` references in a stdio server's `env` value. See [`resolve_references`].
pub fn resolve_env_value(
    paths: &Paths,
    value: &str,
    var: &str,
    server: &str,
    register: bool,
) -> Result<String, McpError> {
    resolve_references(paths, value, &format!("env var '{var}'"), server, register)
}

/// Request headers from `spec.headers`, with `.env` references resolved.
pub fn build_headers(
    paths: &Paths,
    spec: &Value,
    name: &str,
    register: bool,
) -> Result<Vec<(String, String)>, McpError> {
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json, text/event-stream".to_string()),
    ];
    if let Some(map) = spec.get("headers").and_then(Value::as_object) {
        for (header, value) in map {
            let text = super::py_str(value);
            headers.push((header.clone(), resolve_header_value(paths, &text, header, name, register)?));
        }
    }
    Ok(headers)
}

/// Why a message did not get through.
#[derive(Debug)]
pub(super) enum Failure {
    /// The server no longer knows the session and did not look at the message: it can be sent
    /// again over a new connection.
    SessionLost(McpError),
    Other(McpError),
}

impl From<McpError> for Failure {
    fn from(error: McpError) -> Self {
        Failure::Other(error)
    }
}

impl From<Failure> for McpError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::SessionLost(error) | Failure::Other(error) => error,
        }
    }
}

/// JSON-RPC over one Streamable HTTP endpoint.
pub(super) struct HttpTransport {
    name: String,
    spec: Value,
    paths: Paths,
    url: String,
    timeout: Duration,
    client: reqwest::Client,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    session_lost: AtomicBool,
    reachable: AtomicBool,
    /// The session was ended at the server.
    pub gone: CancellationToken,
}

impl HttpTransport {
    pub fn new(server: &McpServer) -> Result<Self, McpError> {
        let name = &server.name;
        let url = server.spec.get("url").map(super::py_str).unwrap_or_default();
        let url = url.trim_end_matches('/').to_string();
        if url.is_empty() {
            return Err(McpError(format!("mcp server '{name}' has a url/command entry that is empty")));
        }
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| McpError(format!("mcp server '{name}': could not build an HTTP client: {e}")))?;
        Ok(HttpTransport {
            name: name.clone(),
            spec: server.spec.clone(),
            paths: server.paths().clone(),
            url,
            timeout: server.timeout,
            client,
            session_id: Mutex::new(None),
            protocol_version: Mutex::new(None),
            session_lost: AtomicBool::new(false),
            reachable: AtomicBool::new(true),
            gone: CancellationToken::new(),
        })
    }

    /// Whether the server said it no longer knows the session.
    pub fn session_lost(&self) -> bool {
        self.session_lost.load(Ordering::SeqCst)
    }

    /// Whether it answered the last time.
    pub fn is_reachable(&self) -> bool {
        self.reachable.load(Ordering::SeqCst)
    }

    pub fn agreed_on(&self, protocol_version: String) {
        *self.protocol_version.lock().unwrap() = Some(protocol_version);
    }

    /// Post one message, and hand on every message the reply carries: a JSON body, or each
    /// event of a `text/event-stream` as it arrives. A notification's 202 carries none. It is
    /// given up when the connection ends.
    pub fn post(
        self: Arc<Self>,
        message: Value,
        inbox: Arc<Inbox>,
    ) -> BoxFuture<'static, Result<(), Failure>> {
        Box::pin(async move {
            match inbox.closed.run_until_cancelled(self.exchange(&message, &inbox)).await {
                Some(outcome) => outcome,
                None => Err(McpError(format!("mcp server '{}' is not connected", self.name)).into()),
            }
        })
    }

    async fn exchange(self: &Arc<Self>, message: &Value, inbox: &Arc<Inbox>) -> Result<(), Failure> {
        let name = &self.name;
        let mut response = self.send(message).await?;
        let session = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok());
        if let Some(id) = session.filter(|id| !id.is_empty()) {
            *self.session_id.lock().unwrap() = Some(id.to_string());
        }
        let status = response.status();
        if status.as_u16() == 202 {
            return Ok(());
        }
        let (http, sender) = (self.clone(), inbox.clone());
        let reply = Arc::new(Reply {
            send: Box::new(move |answer| {
                tokio::spawn(http.clone().post(answer, sender.clone()));
            }),
            request: message.get("id").and_then(Value::as_i64),
        });
        let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok());
        if status.is_success() && content_type.is_some_and(|t| t.contains("text/event-stream")) {
            return Ok(self.read_stream(&mut response, inbox, &reply).await?);
        }
        let mut body = Vec::new();
        let read = async {
            while let Some(chunk) = response.chunk().await.map_err(|e| self.unreachable(e))? {
                if body.len() + chunk.len() > MAX_MESSAGE_BYTES {
                    return Err(self.too_long());
                }
                body.extend_from_slice(&chunk);
            }
            Ok(())
        };
        tokio::time::timeout(self.timeout, read).await.unwrap_or_else(|_| Err(self.no_answer()))?;
        let body = String::from_utf8_lossy(&body);
        let body = body.trim();
        if !status.is_success() {
            let hint = if body.is_empty() { String::new() } else { format!(": {}", clip(body, 300)) };
            let code = status.as_u16();
            return Err(McpError(match code {
                401 | 403 => format!(
                    "mcp server '{name}' rejected the request ({code}){hint}. Check the headers and the token in .env."
                ),
                _ => format!("mcp server '{name}' returned HTTP {code}{hint}"),
            })
            .into());
        }
        match serde_json::from_str::<Value>(body) {
            Ok(Value::Array(batch)) => {
                batch.into_iter().filter(Value::is_object).for_each(|m| inbox.receive(m, &reply));
            }
            Ok(message) if message.is_object() => inbox.receive(message, &reply),
            Ok(_) => {}
            Err(_) if body.is_empty() => {}
            Err(_) => {
                return Err(McpError(format!(
                    "mcp server '{name}' sent a non-JSON reply: {}",
                    clip(body, 200)
                ))
                .into());
            }
        }
        Ok(())
    }

    /// Send one message, with a login where there is one; the head of the reply.
    async fn send(&self, message: &Value) -> Result<reqwest::Response, Failure> {
        let name = &self.name;
        // An OAuth login (`clite-rust mcp login`) supplies the bearer token, unless the config
        // sends its own Authorization header or switched OAuth off.
        let use_oauth =
            !OAuthSettings::from_spec(&self.spec).disabled && !oauth::has_own_authorization(&self.spec);
        let mut token =
            if use_oauth { oauth::bearer(&self.paths, &self.spec, name, &self.url).await } else { None };
        let mut refreshed = false;
        loop {
            let session = self.session_id.lock().unwrap().clone();
            let request = self.request(reqwest::Method::POST, session.as_deref(), token.as_deref())?;
            let mut response = match tokio::time::timeout(self.timeout, request.json(message).send()).await {
                Ok(Ok(response)) => response,
                Ok(Err(e)) => return Err(self.unreachable(e).into()),
                Err(_) => return Err(self.no_answer().into()),
            };
            // An answer of any status means the endpoint is up.
            self.reachable.store(true, Ordering::SeqCst);
            match response.status().as_u16() {
                401 if use_oauth => {
                    let asks_for_bearer = response
                        .headers()
                        .get_all("www-authenticate")
                        .iter()
                        .filter_map(|v| v.to_str().ok())
                        .any(|v| v.trim().to_ascii_lowercase().starts_with("bearer"));
                    match (&token, refreshed) {
                        // The token was refused: refresh it once and try again.
                        (Some(old), false) => {
                            token = Some(
                                oauth::refresh(&self.paths, &self.spec, name, &self.url, Some(old)).await?,
                            );
                            refreshed = true;
                        }
                        (None, _) if asks_for_bearer => {
                            return Err(McpError(format!(
                                "mcp server '{name}' needs a login (OAuth): run `clite-rust mcp login {name}`"
                            ))
                            .into());
                        }
                        _ => return Ok(response),
                    }
                }
                // How a server says that it ended the session; some say it with a 400.
                code @ (400 | 404) if session.is_some() => {
                    let body = tokio::time::timeout(self.timeout, response.chunk()).await;
                    let body = body.ok().and_then(Result::ok).flatten().unwrap_or_default();
                    let body = String::from_utf8_lossy(&body);
                    let error = McpError(format!(
                        "mcp server '{name}' returned HTTP {code}: {}",
                        clip(body.trim(), 300)
                    ));
                    if code == 400 && !body.to_lowercase().contains("session") {
                        return Err(error.into());
                    }
                    self.session_lost.store(true, Ordering::SeqCst);
                    return Err(Failure::SessionLost(error));
                }
                _ => return Ok(response),
            }
        }
    }

    fn request(
        &self,
        method: reqwest::Method,
        session: Option<&str>,
        token: Option<&str>,
    ) -> Result<reqwest::RequestBuilder, McpError> {
        let mut request = self.client.request(method, &self.url);
        for (header, value) in build_headers(&self.paths, &self.spec, &self.name, true)? {
            request = request.header(header, value);
        }
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(id) = session {
            request = request.header("mcp-session-id", id);
        }
        if let Some(version) = self.protocol_version.lock().unwrap().as_deref() {
            request = request.header("mcp-protocol-version", version);
        }
        Ok(request)
    }

    /// Read an event stream to its end, handing on each event as it completes. A silence
    /// longer than the timeout ends it, unless the server waits for a sampling answer of ours.
    async fn read_stream(
        &self,
        response: &mut reqwest::Response,
        inbox: &Arc<Inbox>,
        reply: &Arc<Reply>,
    ) -> Result<(), McpError> {
        let mut parser = SseParser::new();
        // What came since the last event that was complete, and whether there was one.
        let (mut held, mut answered) = (0, false);
        loop {
            let chunk = match tokio::time::timeout(self.timeout, response.chunk()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(e)) => {
                    let error = self.unreachable(e);
                    self.reachable.store(answered, Ordering::SeqCst);
                    return Err(error);
                }
                Err(_) if inbox.sampling() => continue,
                Err(_) => {
                    let seconds = self.timeout.as_secs_f64();
                    return Err(McpError(format!(
                        "mcp server '{}' sent nothing for {seconds:.0}s",
                        self.name
                    )));
                }
            };
            let events = match &chunk {
                Some(bytes) => parser.push(bytes),
                None => parser.finish(),
            };
            held = if events.is_empty() { held + chunk.as_ref().map_or(0, |c| c.len()) } else { 0 };
            if held > MAX_MESSAGE_BYTES {
                return Err(self.too_long());
            }
            answered |= !events.is_empty();
            for event in events {
                let data = event.data.trim();
                match serde_json::from_str::<Value>(data) {
                    Ok(message) if message.is_object() => inbox.receive(message, reply),
                    Ok(_) => {}
                    Err(_) if data.is_empty() => {}
                    Err(_) => {
                        let data = clip(data, 200);
                        return Err(McpError(format!(
                            "mcp server '{}' sent a non-JSON event: {data}",
                            self.name
                        )));
                    }
                }
            }
            if chunk.is_none() {
                return Ok(());
            }
        }
    }

    fn unreachable(&self, error: reqwest::Error) -> McpError {
        self.reachable.store(false, Ordering::SeqCst);
        McpError(format!("mcp server '{}' is unreachable: {error}", self.name))
    }

    fn no_answer(&self) -> McpError {
        self.reachable.store(false, Ordering::SeqCst);
        let seconds = self.timeout.as_secs_f64();
        McpError(format!("mcp server '{}' is unreachable: no answer within {seconds:.0}s", self.name))
    }

    fn too_long(&self) -> McpError {
        McpError(format!("mcp server '{}' sent a message that is too long", self.name))
    }

    /// Tell the server that the session is over, so it need not keep it until it expires.
    pub fn end_session(self: &Arc<Self>) {
        let gone = self.gone.clone().drop_guard();
        let session = self.session_id.lock().unwrap().take();
        let Some(session) = session.filter(|_| !self.session_lost()) else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let http = self.clone();
        runtime.spawn(async move {
            let _gone = gone;
            let goodbye = async {
                let own = oauth::has_own_authorization(&http.spec);
                let login = !own && !OAuthSettings::from_spec(&http.spec).disabled;
                let token = if login {
                    oauth::bearer(&http.paths, &http.spec, &http.name, &http.url).await
                } else {
                    None
                };
                if let Ok(request) = http.request(reqwest::Method::DELETE, Some(&session), token.as_deref()) {
                    let _ = request.send().await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(2), goodbye).await;
        });
    }
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
