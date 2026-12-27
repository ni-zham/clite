//! WinRM: programs on a Windows machine over WS-Management (MS-WSMV remote shell), with no
//! client program and no Python: [`soap`] builds the messages, [`ntlm`] authenticates, this
//! module carries them over HTTP.
//!
//! Two ways in, both keeping the password and the traffic off the wire in clear:
//!
//! - `https` (the default, port 5986): TLS carries the messages; NTLMv2 (or Basic) authenticates
//!   the connection, and NTLM is bound to the TLS channel (Extended Protection) unless
//!   `channel_binding: false`. A self-signed host certificate is trusted through `ca_cert` or
//!   pinned by its SHA-256 (`cert_sha256`).
//! - `http` (port 5985): every message is sealed and signed with the NTLM session
//!   (`multipart/encrypted`, as Windows itself does). Basic is refused here.
//!
//! Kerberos and CredSSP are not supported. One shell is opened per environment and reused for
//! each command; it is deleted when the environment is released.
//!
//! Requests go over one connection at a time ([`http`]): NTLM authenticates the connection,
//! so a pool that opened a second one would lose it. They run on one small runtime of their
//! own ([`RUNTIME`]), so the authenticated connection outlives the caller's runtime and blocking callers (the file changes in
//! `crate::edits`) can wait on it from any thread.

pub mod http;
pub mod ntlm;
pub mod soap;

use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clite_core::CancellationToken;
use once_cell::sync::Lazy;

use super::credentials::Secret;

/// The runtime every WinRM request runs on.
static RUNTIME: Lazy<tokio::runtime::Runtime> = Lazy::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("clite-winrm")
        .enable_all()
        .build()
        .expect("the WinRM runtime")
});

/// Run `future` on the WinRM runtime and wait for it (async callers).
pub async fn on_runtime<T: Send + 'static>(
    future: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, String> {
    RUNTIME.spawn(future).await.map_err(|e| format!("WinRM task failed: {e}"))
}

/// Run `future` on the WinRM runtime and block until it ends (blocking callers).
pub fn block_on_runtime<T: Send + 'static>(
    future: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, String> {
    let handle = RUNTIME.spawn(future);
    futures::executor::block_on(handle).map_err(|e| format!("WinRM task failed: {e}"))
}

const SOAP_CONTENT_TYPE: &str = "application/soap+xml;charset=UTF-8";
const ENCRYPTED_PROTOCOL: &str = "application/HTTP-SPNEGO-session-encrypted";
const BOUNDARY: &str = "Encrypted Boundary";
/// How long one Receive may wait on the host before it answers "nothing yet".
const OPERATION_TIMEOUT_SECS: u64 = 20;
/// Raw stdin bytes per Send (well inside the default 150 KB envelope once base64-encoded).
const STDIN_CHUNK: usize = 64 * 1024;

/// How the client proves who it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Ntlm,
    Basic,
}

/// Where and as whom a WinRM client connects.
#[derive(Debug, Clone)]
pub struct WinRmSettings {
    /// The inventory name, for messages.
    pub name: String,
    pub address: String,
    pub port: u16,
    pub https: bool,
    pub auth: Auth,
    /// `DOMAIN\user`, `user@domain` or `user`.
    pub login: String,
    /// A PEM file of certificates to trust for this host (empty: the system roots).
    pub ca_cert: String,
    /// The SHA-256 of the host's own certificate, trusted instead of a chain.
    pub cert_sha256: String,
    pub channel_binding: bool,
}

impl WinRmSettings {
    /// `https://address:5986/wsman`; an IPv6 address in brackets.
    pub fn endpoint(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        let host = if self.address.contains(':') && !self.address.starts_with('[') {
            format!("[{}]", self.address)
        } else {
            self.address.clone()
        };
        format!("{scheme}://{host}:{}/wsman", self.port)
    }

    /// Whether every message is sealed by NTLM (plain HTTP).
    fn sealed(&self) -> bool {
        !self.https && self.auth == Auth::Ntlm
    }
}

/// What a program printed and how it ended.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i32,
    /// More was printed than `max_output` bytes; the rest was dropped.
    pub truncated: bool,
}

/// Why a program did not run to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    TimedOut,
    Interrupted,
    Failed(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::TimedOut => f.write_str("timed out"),
            RunError::Interrupted => f.write_str("interrupted"),
            RunError::Failed(message) => f.write_str(message),
        }
    }
}

/// The connection's state: the NTLM session of the authenticated connection and the shell.
struct State {
    http: http::Http,
    /// The connection (by [`http::Http::generation`]) the NTLM handshake was done on.
    authenticated_on: Option<u64>,
    session: Option<ntlm::NtlmSession>,
    shell_id: Option<String>,
}

impl State {
    /// Forget the connection and its NTLM session (after an abandoned or failed request).
    fn reset(&mut self) {
        self.http.reset();
        self.authenticated_on = None;
        self.session = None;
    }
}

/// A client for one host: one HTTP connection, one remote shell.
pub struct WinRmClient {
    settings: WinRmSettings,
    password: Secret,
    state: tokio::sync::Mutex<State>,
}

impl std::fmt::Debug for WinRmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinRmClient").field("endpoint", &self.settings.endpoint()).finish_non_exhaustive()
    }
}

impl WinRmClient {
    /// A client; nothing is sent until the first command.
    pub fn new(settings: WinRmSettings, password: Secret) -> Result<WinRmClient, String> {
        if settings.auth == Auth::Basic && !settings.https {
            return Err(format!(
                "host {}: Basic authentication over plain http would send the password unencrypted",
                settings.name
            ));
        }
        let trust = http::Trust { ca_file: settings.ca_cert.clone(), sha256: settings.cert_sha256.clone() };
        let http = http::Http::new(&settings.address, settings.port, settings.https.then_some(&trust))
            .map_err(|e| format!("host {}: {e}", settings.name))?;
        let state = State { http, authenticated_on: None, session: None, shell_id: None };
        Ok(WinRmClient { settings, password, state: tokio::sync::Mutex::new(state) })
    }

    pub fn settings(&self) -> &WinRmSettings {
        &self.settings
    }

    fn header(&self) -> soap::Header<'_> {
        soap::Header {
            endpoint: "",
            message_id: soap::new_message_id(),
            operation_timeout_secs: OPERATION_TIMEOUT_SECS,
            max_envelope_size: soap::DEFAULT_MAX_ENVELOPE_SIZE,
            locale: "en-US",
        }
    }

    /// Run `program` with `arguments` in the host's shell, feeding it `stdin`, until it ends,
    /// `timeout` passes or `cancel` fires (then the program is stopped there).
    pub async fn run(
        &self,
        program: &str,
        arguments: &[String],
        stdin: Option<Vec<u8>>,
        timeout: Duration,
        max_output: usize,
        cancel: &CancellationToken,
    ) -> Result<Output, RunError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().await;
        let endpoint = self.settings.endpoint();
        let header = || soap::Header { endpoint: &endpoint, ..self.header() };

        // The shell, reused; a shell the host forgot is opened again once.
        let mut command_id = None;
        for attempt in 0..2 {
            let shell_id = match state.shell_id.clone() {
                Some(id) => id,
                None => {
                    let xml =
                        self.call(&mut state, &soap::create_shell(&header(), None, 65001, Some(1800))).await;
                    let id = soap::parse_shell_id(&xml.map_err(RunError::Failed)?)
                        .map_err(|f| RunError::Failed(f.to_string()))?;
                    state.shell_id = Some(id.clone());
                    id
                }
            };
            let message = soap::command(&header(), &shell_id, program, arguments, stdin.is_none());
            match self.call(&mut state, &message).await.map(|xml| soap::parse_command_id(&xml)) {
                Ok(Ok(id)) => {
                    command_id = Some((shell_id, id));
                    break;
                }
                Ok(Err(fault)) if attempt == 0 && shell_gone(&fault.message) => state.shell_id = None,
                Ok(Err(fault)) => return Err(RunError::Failed(fault.to_string())),
                Err(message) if attempt == 0 && shell_gone(&message) => state.shell_id = None,
                Err(message) => return Err(RunError::Failed(message)),
            }
        }
        let Some((shell_id, command_id)) = command_id else {
            return Err(RunError::Failed("the host did not start the command".into()));
        };

        if let Some(data) = stdin {
            let chunks: Vec<&[u8]> =
                if data.is_empty() { vec![&[][..]] } else { data.chunks(STDIN_CHUNK).collect() };
            let last = chunks.len() - 1;
            for (i, chunk) in chunks.into_iter().enumerate() {
                let message = soap::send(&header(), &shell_id, &command_id, chunk, i == last);
                let xml = self.call(&mut state, &message).await.map_err(RunError::Failed)?;
                soap::check(&xml).map_err(|f| RunError::Failed(f.to_string()))?;
            }
        }

        let mut output = Output::default();
        let ended = loop {
            let message = soap::receive(&header(), &shell_id, &command_id);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let answer = tokio::select! {
                biased;
                _ = cancel.cancelled() => break Err(RunError::Interrupted),
                _ = tokio::time::sleep(remaining) => break Err(RunError::TimedOut),
                answer = self.call(&mut state, &message) => answer,
            };
            let xml = match answer {
                Ok(xml) => xml,
                Err(message) => break Err(RunError::Failed(message)),
            };
            match soap::parse_receive(&xml) {
                Ok(received) => {
                    for (into, bytes) in
                        [(&mut output.stdout, received.stdout), (&mut output.stderr, received.stderr)]
                    {
                        let room = max_output.saturating_sub(into.len());
                        if bytes.len() > room {
                            output.truncated = true;
                        }
                        into.extend_from_slice(&bytes[..bytes.len().min(room)]);
                    }
                    if received.done {
                        output.exit_code = received.exit_code.unwrap_or(0);
                        break Ok(());
                    }
                }
                Err(fault) if fault.is_operation_timeout() => {}
                Err(fault) => break Err(RunError::Failed(fault.to_string())),
            }
        };
        if ended.is_err() {
            // An abandoned request leaves the connection (and a sealed session's counters)
            // unusable: start again on a fresh one, then stop the program.
            state.reset();
            let signal = soap::signal(&header(), &shell_id, &command_id, soap::Signal::CtrlC);
            let _ = self.call(&mut state, &signal).await;
        }
        let terminate = soap::signal(&header(), &shell_id, &command_id, soap::Signal::Terminate);
        let _ = self.call(&mut state, &terminate).await;
        ended.map(|()| output)
    }

    /// Delete the shell (the host would after its idle timeout anyway).
    pub async fn close(&self) {
        let mut state = self.state.lock().await;
        if let Some(shell_id) = state.shell_id.take() {
            let endpoint = self.settings.endpoint();
            let header = soap::Header { endpoint: &endpoint, ..self.header() };
            let _ = self.call(&mut state, &soap::delete_shell(&header, &shell_id)).await;
        }
    }

    /// Post one message and return the host's answer (a SOAP fault is an `Ok` answer; the
    /// caller's parser reports it). A refused authentication is retried once on a fresh
    /// handshake, and a new connection gets one first.
    async fn call(&self, state: &mut State, xml: &str) -> Result<String, String> {
        let mut last = String::new();
        for _ in 0..2 {
            if self.settings.auth == Auth::Ntlm {
                state.http.ensure_connected().await.map_err(|e| self.unreachable(&e))?;
                if state.authenticated_on != Some(state.http.generation()) {
                    self.handshake(state).await?;
                }
            }
            match self.post(state, xml).await {
                Ok((401, _)) => {
                    state.authenticated_on = None;
                    state.session = None;
                    last = format!(
                        "host {} refused the credentials of {} (HTTP 401)",
                        self.settings.name, self.settings.login
                    );
                    if self.settings.auth == Auth::Basic {
                        return Err(last);
                    }
                }
                Ok((status, body)) if (200..300).contains(&status) || status == 500 => return Ok(body),
                Ok((status, body)) => {
                    return Err(match soap::check(&body) {
                        Err(fault) => fault.to_string(),
                        Ok(()) => format!("host {} answered HTTP {status}", self.settings.name),
                    });
                }
                Err(e) => {
                    state.reset();
                    return Err(e);
                }
            }
        }
        Err(last)
    }

    fn unreachable(&self, error: &str) -> String {
        format!("could not reach {} at {}: {error}", self.settings.name, self.settings.endpoint())
    }

    fn timeout() -> Duration {
        Duration::from_secs(OPERATION_TIMEOUT_SECS + 30)
    }

    /// One POST of `xml` (sealed when the session seals), with the decoded answer.
    async fn post(&self, state: &mut State, xml: &str) -> Result<(u16, String), String> {
        let mut headers: Vec<(&str, String)> = Vec::new();
        let body = if self.settings.sealed() {
            let session = state.session.as_mut().ok_or("no NTLM session to seal the message with")?;
            headers.push((
                "Content-Type",
                format!("multipart/encrypted;protocol=\"{ENCRYPTED_PROTOCOL}\";boundary=\"{BOUNDARY}\""),
            ));
            seal(session, xml.as_bytes())
        } else {
            headers.push(("Content-Type", SOAP_CONTENT_TYPE.to_string()));
            xml.as_bytes().to_vec()
        };
        if self.settings.auth == Auth::Basic {
            let token = BASE64.encode(format!("{}:{}", self.settings.login, self.password.expose()));
            headers.push(("Authorization", format!("Basic {token}")));
        }
        let response = state
            .http
            .post("/wsman", &headers, &body, Self::timeout())
            .await
            .map_err(|e| self.unreachable(&e))?;
        let sealed_answer = response
            .header("content-type")
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("multipart/encrypted"));
        let text = if sealed_answer {
            let session = state.session.as_mut().ok_or("a sealed answer without an NTLM session")?;
            unseal(session, &response.body)?
        } else {
            response.body
        };
        Ok((response.status, String::from_utf8_lossy(&text).into_owned()))
    }

    /// The NTLM handshake on the connection the next messages use: NEGOTIATE, the host's
    /// CHALLENGE, AUTHENTICATE (empty bodies, as Windows clients do), all on one connection.
    async fn handshake(&self, state: &mut State) -> Result<(), String> {
        state.http.ensure_connected().await.map_err(|e| self.unreachable(&e))?;
        let generation = state.http.generation();
        let credentials =
            ntlm::Credentials::from_login(&self.settings.login, self.password.expose().to_string());
        let binding = (self.settings.https && self.settings.channel_binding)
            .then(|| state.http.peer_certificate().map(ntlm::tls_server_end_point))
            .flatten();
        let mut client = ntlm::NtlmClient::new(credentials, binding);
        let negotiate = client.negotiate();
        let headers = |token: &[u8]| {
            vec![
                ("Content-Type", SOAP_CONTENT_TYPE.to_string()),
                ("Authorization", format!("Negotiate {}", BASE64.encode(token))),
            ]
        };
        let first = state
            .http
            .post("/wsman", &headers(&negotiate), &[], Self::timeout())
            .await
            .map_err(|e| self.unreachable(&e))?;
        let challenge = challenge_from(first.headers_named("www-authenticate")).ok_or_else(|| {
            format!(
                "host {} did not offer NTLM (HTTP {}); check that the WinRM listener allows Negotiate \
                 authentication",
                self.settings.name, first.status
            )
        })?;
        if state.http.generation() != generation {
            state.reset();
            return Err(format!(
                "host {} closed the connection during the NTLM handshake",
                self.settings.name
            ));
        }
        let (authenticate, session) = client.authenticate(&challenge)?;
        let second = state
            .http
            .post("/wsman", &headers(&authenticate), &[], Self::timeout())
            .await
            .map_err(|e| self.unreachable(&e))?;
        if second.status == 401 || state.http.generation() != generation {
            state.reset();
            return Err(format!(
                "host {} refused the credentials of {} (wrong password, or the account may not use WinRM)",
                self.settings.name, self.settings.login
            ));
        }
        state.authenticated_on = Some(generation);
        state.session = Some(session);
        Ok(())
    }
}

/// Whether a fault says the shell no longer exists (the host restarted, or it idled out).
fn shell_gone(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("shell") && (lower.contains("not found") || lower.contains("does not exist"))
        || lower.contains("2150858843")
}

/// The CHALLENGE_MESSAGE in a `WWW-Authenticate: Negotiate <base64>` (or `NTLM`) header.
fn challenge_from<'a>(mut values: impl Iterator<Item = &'a str>) -> Option<Vec<u8>> {
    values.find_map(|v| {
        let (scheme, token) = v.trim().split_once(' ')?;
        let scheme = scheme.to_ascii_lowercase();
        (scheme == "negotiate" || scheme == "ntlm").then(|| BASE64.decode(token.trim()).ok()).flatten()
    })
}

/// `xml` sealed into the `multipart/encrypted` body WinRM expects over plain HTTP.
pub fn seal(session: &mut ntlm::NtlmSession, xml: &[u8]) -> Vec<u8> {
    let (sealed, signature) = session.wrap(xml);
    let mut body = Vec::with_capacity(sealed.len() + 256);
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(format!("\tContent-Type: {ENCRYPTED_PROTOCOL}\r\n").as_bytes());
    body.extend_from_slice(
        format!("\tOriginalContent: type={SOAP_CONTENT_TYPE};Length={}\r\n", xml.len()).as_bytes(),
    );
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(b"\tContent-Type: application/octet-stream\r\n");
    body.extend_from_slice(&(signature.len() as u32).to_le_bytes());
    body.extend_from_slice(&signature);
    body.extend_from_slice(&sealed);
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// The message inside a `multipart/encrypted` body, unsealed and checked.
pub fn unseal(session: &mut ntlm::NtlmSession, body: &[u8]) -> Result<Vec<u8>, String> {
    let bad = || "the host's sealed answer is malformed".to_string();
    let marker = b"\tContent-Type: application/octet-stream\r\n";
    let start = find(body, marker).ok_or_else(bad)? + marker.len();
    let rest = &body[start..];
    let end = find(rest, format!("--{BOUNDARY}").as_bytes()).ok_or_else(bad)?;
    let part = &rest[..end];
    if part.len() < 4 {
        return Err(bad());
    }
    let length = u32::from_le_bytes([part[0], part[1], part[2], part[3]]) as usize;
    let signature = part.get(4..4 + length).ok_or_else(bad)?;
    let sealed = &part[4 + length..];
    let message = session.unwrap(sealed, signature)?;
    // The declared length, when given, must match what arrived.
    let header = String::from_utf8_lossy(&body[..start]);
    if let Some(declared) = header
        .split("Length=")
        .nth(1)
        .and_then(|t| t.split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse::<usize>().ok()))
        && declared != message.len()
    {
        return Err("the host's sealed answer did not arrive whole".into());
    }
    Ok(message)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
mod tests;
