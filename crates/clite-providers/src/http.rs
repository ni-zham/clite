//! The HTTP seam for model calls: one POST, then a server-sent-event stream, abortable at
//! any moment through the turn's `CancellationToken`, and abandoned after `timeout` seconds
//! without a byte (mirrors `clite/providers/http.py`).
//!
//! Proxies come from the environment (`HTTPS_PROXY`, `NO_PROXY`), as reqwest does by default,
//! except for a loopback endpoint (Ollama, vLLM, LM Studio), which is never reached through
//! one. `SSL_CERT_FILE`, when set, adds its certificates to the trusted roots.

use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;

use clite_core::{CancellationToken, ChunkFn, NormalizedResponse, ProviderError, StreamChunk};

use crate::errors::{connection_error, http_error, parse_json, retry_after};
use crate::sse::SseParser;

pub const USER_AGENT: &str = concat!("clite-rust/", env!("CARGO_PKG_VERSION"));
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_TIMEOUT_SECS: f64 = 600.0;

/// One request, already shaped for the wire.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// Replace (or add) one header.
pub fn set_header(request: &mut HttpRequest, name: &str, value: &str) {
    request.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    request.headers.push((name.to_string(), value.to_string()));
}

/// Turns one wire protocol's events into a normalised response.
pub trait Accumulator: Send {
    /// Consume one SSE event. `Ok(false)` when the stream is finished.
    fn feed(&mut self, event: &str, data: &str, on_chunk: ChunkFn<'_>) -> Result<bool, ProviderError>;
    /// The stream is over (cleanly or not): the response, or why there is none.
    fn finish(&mut self, ended_cleanly: bool) -> Result<NormalizedResponse, ProviderError>;
    /// The server answered with one JSON document instead of a stream.
    fn parse_whole(
        &mut self,
        payload: &Value,
        on_chunk: ChunkFn<'_>,
    ) -> Result<NormalizedResponse, ProviderError>;
}

pub fn is_loopback(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    let Some(host) = u.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A client for one endpoint.
pub fn build_client(base_url: &str) -> Result<reqwest::Client, ProviderError> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        // A redirect would carry the key to another origin: refused, as the Python client does.
        .redirect(reqwest::redirect::Policy::none());
    if is_loopback(base_url) {
        builder = builder.no_proxy();
    }
    if let Ok(path) = std::env::var("SSL_CERT_FILE")
        && !path.trim().is_empty()
    {
        match std::fs::read(path.trim()) {
            Ok(pem) => match reqwest::Certificate::from_pem_bundle(&pem) {
                Ok(certs) => {
                    for cert in certs {
                        builder = builder.add_root_certificate(cert);
                    }
                }
                Err(e) => tracing::warn!("SSL_CERT_FILE {path}: {e}"),
            },
            Err(e) => tracing::warn!("SSL_CERT_FILE {path}: {e}"),
        }
    }
    builder.build().map_err(|e| ProviderError::Config(format!("HTTP client: {e}")))
}

fn timeout_of(secs: f64) -> Duration {
    let secs = if secs.is_finite() && secs > 0.0 { secs } else { DEFAULT_TIMEOUT_SECS };
    Duration::from_secs_f64(secs.min(86_400.0))
}

fn silence(secs: Duration) -> ProviderError {
    ProviderError::Connection(format!("no data from the provider for {:.0} seconds", secs.as_secs_f64()))
}

/// Await `fut`, unless the turn is cancelled or `limit` passes first.
async fn guarded<T>(
    fut: impl std::future::Future<Output = T>,
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<T, ProviderError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ProviderError::Cancelled),
        r = tokio::time::timeout(limit, fut) => r.map_err(|_| silence(limit)),
    }
}

/// Send `request` and return the response once its status is known to be a success.
async fn send(
    client: &reqwest::Client,
    method: reqwest::Method,
    request: &HttpRequest,
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }
    let mut builder = client.request(method.clone(), &request.url);
    for (k, v) in &request.headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    if method == reqwest::Method::POST {
        let body = serde_json::to_vec(&request.body).map_err(|e| ProviderError::Config(e.to_string()))?;
        builder = builder.header("Content-Type", "application/json").body(body);
    }
    let response = guarded(builder.send(), limit, cancel).await?.map_err(|e| connection_error(&e))?;
    let status = response.status().as_u16();
    if status >= 400 {
        let headers = response.headers().clone();
        let lookup = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let wait = retry_after(lookup);
        let text = guarded(response.text(), limit, cancel).await?.unwrap_or_default();
        return Err(http_error(status, &text, wait));
    }
    if (300..400).contains(&status) {
        let location =
            response.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        return Err(ProviderError::Http {
            status,
            message: format!("unexpected redirect to {location}"),
            retryable: false,
            retry_after: None,
        });
    }
    Ok(response)
}

/// POST and stream the answer through `acc`.
pub async fn stream(
    client: &reqwest::Client,
    request: &HttpRequest,
    timeout_secs: f64,
    cancel: &CancellationToken,
    acc: &mut dyn Accumulator,
    on_chunk: ChunkFn<'_>,
) -> Result<NormalizedResponse, ProviderError> {
    let limit = timeout_of(timeout_secs);
    let response = send(client, reqwest::Method::POST, request, limit, cancel).await?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("application/json") {
        // A server that ignores `stream: true` answers with one document.
        let text = guarded(response.text(), limit, cancel).await?.map_err(|e| connection_error(&e))?;
        on_chunk(StreamChunk::ResponseStart);
        let payload = parse_json(&text).ok_or_else(|| {
            ProviderError::BadResponse(format!("response is not JSON: {}", truncate(&text, 200)))
        })?;
        if payload.get("error").is_some_and(|e| !e.is_null()) {
            return Err(http_error(500, &text, None));
        }
        return acc.parse_whole(&payload, on_chunk);
    }
    let mut body = response.bytes_stream();
    let mut parser = SseParser::new();
    let mut started = false;
    loop {
        let next = guarded(body.next(), limit, cancel).await?;
        let events = match next {
            None => {
                let events = parser.finish();
                for event in events {
                    if !acc.feed(&event.event, &event.data, on_chunk)? {
                        return acc.finish(true);
                    }
                }
                return acc.finish(false);
            }
            Some(Err(e)) => {
                if cancel.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                return Err(connection_error(&e));
            }
            Some(Ok(bytes)) => {
                if !started && !bytes.is_empty() {
                    started = true;
                    on_chunk(StreamChunk::ResponseStart);
                }
                parser.push(&bytes)
            }
        };
        for event in events {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            if !acc.feed(&event.event, &event.data, on_chunk)? {
                return acc.finish(true);
            }
        }
    }
}

/// GET a JSON document (model listings).
pub async fn get_json(
    client: &reqwest::Client,
    request: &HttpRequest,
    timeout_secs: f64,
    cancel: &CancellationToken,
) -> Result<Value, ProviderError> {
    let limit = timeout_of(timeout_secs);
    let response = send(client, reqwest::Method::GET, request, limit, cancel).await?;
    let text = guarded(response.text(), limit, cancel).await?.map_err(|e| connection_error(&e))?;
    parse_json(&text)
        .ok_or_else(|| ProviderError::BadResponse(format!("response is not JSON: {}", truncate(&text, 200))))
}

/// POST a JSON body and read one JSON document back (embeddings).
pub async fn post_json(
    client: &reqwest::Client,
    request: &HttpRequest,
    timeout_secs: f64,
    cancel: &CancellationToken,
) -> Result<Value, ProviderError> {
    let limit = timeout_of(timeout_secs);
    let response = send(client, reqwest::Method::POST, request, limit, cancel).await?;
    let text = guarded(response.text(), limit, cancel).await?.map_err(|e| connection_error(&e))?;
    parse_json(&text)
        .ok_or_else(|| ProviderError::BadResponse(format!("response is not JSON: {}", truncate(&text, 200))))
}

pub fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
