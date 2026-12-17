//! Reaching the Bot API when `api.telegram.org` cannot be dialled (port of the address
//! fallback in `platforms/telegram_network.py`).
//!
//! When the resolver, or a blackholed route, keeps a request from reaching the host name, the
//! same request is sent again to known IP literals of the Bot API while the `Host` header and
//! the TLS SNI stay `api.telegram.org`, so the certificate still matches (the `curl --resolve`
//! trick). The host name is always tried first, so a healthy network never pays for a lookup.
//! The addresses come from `fallback_ips` in the config (or the seed addresses), then from one
//! DNS-over-HTTPS lookup, cached for an hour. An address that answered is used first for the
//! next requests, as a pooled connection would be, until it fails to dial too.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

pub const TELEGRAM_API_HOST: &str = "api.telegram.org";
/// Last-resort Bot API endpoints (149.154.160.0/20), used when DoH is blocked as well.
pub const SEED_FALLBACK_IPS: [&str; 2] = ["149.154.166.110", "149.154.167.220"];
pub const FALLBACK_IPS_TTL: Duration = Duration::from_secs(3600);
/// Bounded so a blocked provider cannot delay a request for long.
pub const DOH_TIMEOUT: Duration = Duration::from_secs(4);

/// One DNS-over-HTTPS JSON endpoint: its URL and the `Accept` header it wants, if any.
#[derive(Debug, Clone, PartialEq)]
pub struct DohProvider {
    pub url: String,
    pub accept: Option<String>,
}

pub fn doh_providers() -> Vec<DohProvider> {
    vec![
        DohProvider { url: "https://dns.google/resolve".into(), accept: None },
        DohProvider {
            url: "https://cloudflare-dns.com/dns-query".into(),
            accept: Some("application/dns-json".into()),
        },
    ]
}

/// Only usable public IPv4 literals, in order, without duplicates.
pub fn normalize_fallback_ips<I, S>(values: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut kept: Vec<String> = Vec::new();
    for value in values {
        let raw = value.as_ref().trim();
        if raw.is_empty() {
            continue;
        }
        match raw.parse::<IpAddr>() {
            Err(_) => tracing::warn!("ignoring Telegram fallback address that is not an IP: {raw:?}"),
            Ok(IpAddr::V6(_)) => tracing::warn!("ignoring non-IPv4 Telegram fallback address: {raw}"),
            Ok(IpAddr::V4(address)) if internal(address) => {
                tracing::warn!("ignoring private/internal Telegram fallback address: {raw}")
            }
            Ok(IpAddr::V4(address)) => {
                let text = address.to_string();
                if !kept.contains(&text) {
                    kept.push(text);
                }
            }
        }
    }
    kept
}

fn internal(address: Ipv4Addr) -> bool {
    address.is_private() || address.is_loopback() || address.is_link_local() || address.is_unspecified()
}

/// Configured fallback addresses: a list, or one comma-separated string.
pub fn parse_fallback_ips(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => normalize_fallback_ips(text.split(',')),
        Some(Value::Array(items)) => normalize_fallback_ips(items.iter().map(crate::store::value_text)),
        _ => Vec::new(),
    }
}

/// The A-record addresses in one DoH answer.
pub fn answer_ips(payload: &Value) -> Vec<String> {
    payload
        .get("Answer")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|answer| answer.get("type").and_then(Value::as_i64) == Some(1))
        .filter_map(|answer| answer.get("data").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// Look `api.telegram.org` up over DoH; the seed addresses when every provider fails.
pub async fn discover_fallback_ips(client: &reqwest::Client, providers: &[DohProvider]) -> Vec<String> {
    let mut found = Vec::new();
    for provider in providers {
        let mut request = client
            .get(&provider.url)
            .query(&[("name", TELEGRAM_API_HOST), ("type", "A")])
            .timeout(DOH_TIMEOUT);
        if let Some(accept) = &provider.accept {
            request = request.header("Accept", accept);
        }
        let answer = match request.send().await {
            Ok(response) => response.json::<Value>().await.ok(),
            Err(e) => {
                tracing::debug!("DoH query to {} failed: {}", provider.url, e.without_url());
                None
            }
        };
        found.extend(answer.as_ref().map(answer_ips).unwrap_or_default());
    }
    let usable = normalize_fallback_ips(found);
    if usable.is_empty() {
        tracing::info!("DoH discovery found no usable address; using the seed addresses");
        return SEED_FALLBACK_IPS.iter().map(|s| s.to_string()).collect();
    }
    usable
}

/// The address cascade for one adapter. `host` is empty when the base URL is not the public
/// Bot API over https (a local Bot API server or a test fake), and then nothing is retried.
pub struct Fallback {
    host: String,
    configured: Mutex<Vec<String>>,
    providers: Vec<DohProvider>,
    discovered: Mutex<Option<(Instant, Vec<String>)>>,
    pinned: Mutex<HashMap<String, reqwest::Client>>,
    working: Mutex<Option<String>>,
    /// Lets a test dial loopback literals; never set from config.
    allow_internal: bool,
}

impl Fallback {
    /// The cascade for `base_url`, with the addresses from `fallback_ips`.
    pub fn for_base_url(base_url: &reqwest::Url, configured: Option<&Value>) -> Self {
        let applies = base_url.scheme() == "https" && base_url.host_str() == Some(TELEGRAM_API_HOST);
        let mut addresses = parse_fallback_ips(configured);
        if addresses.is_empty() {
            addresses = SEED_FALLBACK_IPS.iter().map(|s| s.to_string()).collect();
        }
        Fallback::new(if applies { TELEGRAM_API_HOST } else { "" }, addresses, doh_providers())
    }

    pub fn new(host: &str, configured: Vec<String>, providers: Vec<DohProvider>) -> Self {
        Fallback {
            host: host.to_string(),
            configured: Mutex::new(configured),
            providers,
            discovered: Mutex::new(None),
            pinned: Mutex::new(HashMap::new()),
            working: Mutex::new(None),
            allow_internal: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn allowing_internal(mut self) -> Self {
        self.allow_internal = true;
        self
    }

    pub fn enabled(&self) -> bool {
        !self.host.is_empty()
    }

    /// The address that answered last, if the host name failed before.
    pub fn working_address(&self) -> Option<String> {
        self.working.lock().unwrap().clone()
    }

    /// A client that dials `address` for the Bot API host and keeps the host name for
    /// `Host` and SNI. It goes straight to the address, never through a proxy.
    fn client_for(&self, address: &str) -> Option<reqwest::Client> {
        let ip: Ipv4Addr = address.parse().ok()?;
        if internal(ip) && !self.allow_internal {
            return None;
        }
        let mut pinned = self.pinned.lock().unwrap();
        if let Some(client) = pinned.get(address) {
            return Some(client.clone());
        }
        // Port 0: the port in the request URL is used.
        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve(&self.host, SocketAddr::new(IpAddr::V4(ip), 0))
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .ok()?;
        pinned.insert(address.to_string(), client.clone());
        Some(client)
    }

    /// What DoH names, looked up at most once an hour. Only a usable answer is cached: a
    /// resolver that was down for a moment must not count as a dead end for the next hour.
    async fn discovered(&self, client: &reqwest::Client) -> Vec<String> {
        if let Some((at, found)) = self.discovered.lock().unwrap().as_ref()
            && at.elapsed() < FALLBACK_IPS_TTL
        {
            return found.clone();
        }
        let found = discover_fallback_ips(client, &self.providers).await;
        let seeds: Vec<String> = SEED_FALLBACK_IPS.iter().map(|s| s.to_string()).collect();
        if !found.is_empty() && found != seeds {
            *self.configured.lock().unwrap() = found.clone();
            *self.discovered.lock().unwrap() = Some((Instant::now(), found.clone()));
        }
        found
    }

    /// Send one request built by `build`: the address that answered last, or the host name,
    /// then, only when it could not be dialled, every known address in order.
    pub async fn send<F>(
        &self,
        primary: &reqwest::Client,
        build: F,
    ) -> Result<reqwest::Response, reqwest::Error>
    where
        F: Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    {
        if !self.enabled() {
            return build(primary).send().await;
        }
        let sticky = self.working_address();
        if let Some(address) = &sticky
            && let Some(client) = self.client_for(address)
        {
            match build(&client).send().await {
                Err(e) if e.is_connect() => *self.working.lock().unwrap() = None,
                other => return other,
            }
        }
        let first = build(primary).send().await;
        let mut last = match first {
            Err(e) if e.is_connect() => e,
            other => return other,
        };
        tracing::warn!("cannot dial {}; trying its known addresses", self.host);
        let mut tried: Vec<String> = sticky.into_iter().collect();
        let configured = self.configured.lock().unwrap().clone();
        for round in 0..2 {
            let addresses = if round == 0 { configured.clone() } else { self.discovered(primary).await };
            for address in addresses {
                if tried.contains(&address) {
                    continue;
                }
                tried.push(address.clone());
                let Some(client) = self.client_for(&address) else { continue };
                match build(&client).send().await {
                    Err(e) if e.is_connect() => last = e,
                    other => {
                        if other.is_ok() {
                            tracing::info!("reached {} through {address}", self.host);
                            *self.working.lock().unwrap() = Some(address);
                        }
                        return other;
                    }
                }
            }
        }
        Err(last)
    }
}
