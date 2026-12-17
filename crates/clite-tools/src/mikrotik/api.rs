//! The RouterOS API client (TCP 8728, TLS 8729).
//!
//! One connection per tool call: connect, `/login` with name and password (the plain login of
//! RouterOS 6.43 and later), send the command with a tag, collect `!re` rows until `!done`.
//! A `!trap` is the router's error; `!fatal` ends the session.
//!
//! A router before 6.43 answers the plain login with a challenge (`!done =ret=<hex>`) instead
//! of logging in. The client then sends the documented challenge response: `/login =name=<user>
//! =response=00<hex md5 of a zero byte, the password and the challenge's bytes>`.

use std::time::Duration;

use md5::{Digest, Md5};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use super::codec::{self, Reply, ReplyKind};
use super::config::{RouterConfig, Transport};
use super::{Outcome, RouterError, tls};

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub struct Connection {
    stream: Box<dyn Stream>,
    next_tag: u64,
}

/// Open a TCP (and for api-ssl, TLS) connection to `router`.
pub async fn connect(router: &RouterConfig, timeout: Duration) -> Result<Connection, RouterError> {
    let address = router.address();
    let tcp = tokio::time::timeout(timeout, TcpStream::connect(&address))
        .await
        .map_err(|_| RouterError::new(format!("connecting to {address} timed out")))?
        .map_err(|e| RouterError::new(format!("could not connect to {address}: {e}")))?;
    let _ = tcp.set_nodelay(true);
    let stream: Box<dyn Stream> = match router.transport {
        Transport::ApiSsl => {
            let config = tls::client_config(router).map_err(RouterError::new)?;
            let name = tls::server_name(router).map_err(RouterError::new)?;
            let connector = tokio_rustls::TlsConnector::from(config);
            let tls = tokio::time::timeout(timeout, connector.connect(name, tcp))
                .await
                .map_err(|_| RouterError::new(format!("the TLS handshake with {address} timed out")))?
                .map_err(|e| RouterError::new(format!("the TLS handshake with {address} failed: {e}")))?;
            Box::new(tls)
        }
        _ => Box::new(tcp),
    };
    Ok(Connection { stream, next_tag: 1 })
}

fn trap_message(reply: &Reply) -> String {
    let message = reply.attr("message").unwrap_or("").trim();
    let message = if message.is_empty() { "the router refused the command" } else { message };
    match reply.attr("category") {
        Some(category) if !category.is_empty() => format!("{message} (category {category})"),
        _ => message.to_string(),
    }
}

fn fatal_message(reply: &Reply) -> String {
    let reason = reply.extra.join(" ");
    if reason.trim().is_empty() { "the router ended the session".into() } else { reason }
}

impl Connection {
    async fn send(&mut self, words: &[String]) -> Result<(), RouterError> {
        codec::write_sentence(&mut self.stream, words)
            .await
            .map_err(|e| RouterError::new(format!("could not send to the router: {e}")))
    }

    async fn receive(&mut self) -> Result<Reply, RouterError> {
        match codec::read_sentence(&mut self.stream).await {
            Ok(words) => Ok(codec::parse_reply(&words)),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(RouterError::new("the router closed the connection"))
            }
            Err(e) => Err(RouterError::new(format!("could not read the router's reply: {e}"))),
        }
    }

    /// Log in with name and password, answering the challenge of a router before 6.43.
    pub async fn login(&mut self, user: &str, password: &str) -> Result<(), RouterError> {
        let words = vec!["/login".to_string(), format!("=name={user}"), format!("=password={password}")];
        let Some(challenge) = self.login_exchange(&words).await? else { return Ok(()) };
        let Some(response) = challenge_response(password, &challenge) else {
            return Err(RouterError::new(
                "login failed: the router sent a login challenge that is not valid hex",
            ));
        };
        let words = vec!["/login".to_string(), format!("=name={user}"), format!("=response={response}")];
        match self.login_exchange(&words).await? {
            None => Ok(()),
            Some(_) => {
                Err(RouterError::new("login failed: the router did not accept the challenge response"))
            }
        }
    }

    /// Send one `/login` sentence: `Ok(None)` when logged in, `Ok(Some(challenge))` when the
    /// router answered with the challenge of RouterOS before 6.43.
    async fn login_exchange(&mut self, words: &[String]) -> Result<Option<String>, RouterError> {
        self.send(words).await?;
        let mut failure: Option<String> = None;
        loop {
            let reply = self.receive().await?;
            match reply.kind {
                ReplyKind::Trap => failure = Some(trap_message(&reply)),
                ReplyKind::Fatal => {
                    return Err(RouterError::new(format!("login failed: {}", fatal_message(&reply))));
                }
                ReplyKind::Done => {
                    if let Some(message) = failure {
                        return Err(RouterError::new(format!("login failed: {message}")));
                    }
                    return Ok(reply.attr("ret").map(String::from));
                }
                _ => {}
            }
        }
    }

    /// Run one command (its words, without a tag) and collect the reply. Rows past `max_rows`
    /// are counted but not kept; the command is cancelled after `max_rows * 10` rows (a
    /// command that streams).
    pub async fn run(&mut self, words: Vec<String>, max_rows: usize) -> Result<Outcome, RouterError> {
        let tag = self.next_tag.to_string();
        self.next_tag += 1;
        let mut sentence = words;
        sentence.push(format!(".tag={tag}"));
        self.send(&sentence).await?;
        let mut outcome = Outcome::default();
        let mut cancelled = false;
        let hard_cap = max_rows.saturating_mul(10).max(1000);
        loop {
            let reply = self.receive().await?;
            if reply.kind == ReplyKind::Fatal {
                return Err(RouterError::new(format!(
                    "the router ended the session: {}",
                    fatal_message(&reply)
                )));
            }
            if reply.tag.as_deref().is_some_and(|t| t != tag) {
                continue;
            }
            match reply.kind {
                ReplyKind::Re => {
                    outcome.total += 1;
                    if outcome.rows.len() < max_rows {
                        outcome.rows.push(reply.attrs);
                    } else {
                        outcome.truncated = true;
                    }
                    if outcome.total >= hard_cap && !cancelled {
                        cancelled = true;
                        self.send(&["/cancel".to_string(), format!("=tag={tag}")]).await?;
                    }
                }
                ReplyKind::Trap => {
                    // The trap that answers our own /cancel is not an error.
                    if !(cancelled && reply.attr("category") == Some("2")) {
                        outcome.trap = Some(trap_message(&reply));
                    }
                }
                ReplyKind::Done => {
                    outcome.ret = reply.attr("ret").map(String::from);
                    return Ok(outcome);
                }
                _ => {}
            }
        }
    }
}

/// The answer to the login challenge of RouterOS before 6.43: `00` followed by the hex MD5 of a
/// zero byte, the password and the challenge (given as hex). `None` when the challenge is not
/// hex.
pub fn challenge_response(password: &str, challenge_hex: &str) -> Option<String> {
    let challenge = challenge_hex.trim();
    if challenge.is_empty() || !challenge.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Vec<u8> = (0..challenge.len())
        .step_by(2)
        .map(|i| challenge.get(i..i + 2).and_then(|pair| u8::from_str_radix(pair, 16).ok()))
        .collect::<Option<_>>()?;
    let mut md5 = Md5::new();
    md5.update([0u8]);
    md5.update(password.as_bytes());
    md5.update(&bytes);
    let digest = md5.finalize();
    Some(format!("00{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}
