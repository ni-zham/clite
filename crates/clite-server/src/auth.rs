//! Credential and browser-origin checks (port of `server/auth.py`).

use axum::http::HeaderMap;

const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    LOOPBACK_HOSTS.contains(&host.as_str())
}

/// `(host, port)` of a Host header or an origin. The host is lower-case and an IPv6 literal
/// loses its brackets; `("", None)` when there is nothing usable.
pub fn authority(value: &str) -> (String, Option<u16>) {
    let value = value.trim();
    let rest = match value.find("://") {
        Some(i) => &value[i + 3..],
        None => value.strip_prefix("//").unwrap_or(value),
    };
    let rest = rest.split(['/', '?', '#']).next().unwrap_or("");
    let rest = rest.rsplit('@').next().unwrap_or("");
    if rest.is_empty() {
        return (String::new(), None);
    }
    if let Some(inner) = rest.strip_prefix('[') {
        let Some(end) = inner.find(']') else { return (String::new(), None) };
        let host = inner[..end].to_ascii_lowercase();
        let after = &inner[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => match p.parse::<u16>() {
                Ok(port) => Some(port),
                Err(_) => return (String::new(), None),
            },
            None if after.is_empty() => None,
            None => return (String::new(), None),
        };
        return (host, port);
    }
    match rest.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => match port.parse::<u16>() {
            Ok(p) => (host.to_ascii_lowercase(), Some(p)),
            Err(_) => (String::new(), None),
        },
        // Several colons with no brackets: not a valid authority.
        Some(_) => (String::new(), None),
        None => (rest.to_ascii_lowercase(), None),
    }
}

fn header(headers: &HeaderMap, name: &str) -> String {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

/// The token a request presented: `Authorization: Bearer`, `X-Clite-Token` or `?token=`.
pub fn presented_token(headers: &HeaderMap, query_token: Option<&str>) -> String {
    let auth = header(headers, "authorization");
    if auth.len() > 7 && auth[..7].eq_ignore_ascii_case("bearer ") {
        return auth[7..].trim().to_string();
    }
    let named = header(headers, "x-clite-token");
    if !named.is_empty() {
        return named;
    }
    query_token.unwrap_or("").to_string()
}

/// With the server bound to loopback, only requests addressed to a loopback name count.
///
/// A browser told that `evil.example` now resolves to 127.0.0.1 still sends
/// `Host: evil.example`; refusing that name is what makes DNS rebinding useless. A server the
/// user bound to another address answers the names in `server.allowed_hosts`, the bind
/// address itself and loopback, and nothing else.
pub fn host_allowed(headers: &HeaderMap, bind_host: &str, allowed_hosts: &[String]) -> bool {
    let hosts: Vec<String> =
        headers.get_all("host").iter().map(|v| authority(&String::from_utf8_lossy(v.as_bytes())).0).collect();
    // Two Host headers is a smuggling attempt, not a client.
    let [host] = hosts.as_slice() else { return false };
    if is_loopback(bind_host) {
        return is_loopback(host);
    }
    let bind = bind_host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    is_loopback(host)
        || *host == bind
        || allowed_hosts.iter().map(|h| h.trim().to_ascii_lowercase()).any(|h| !h.is_empty() && h == *host)
}

/// Reject cross-site WebSocket connections from a browser.
///
/// A page on another origin can open a socket to localhost; the token already stops it and
/// this is the second lock. Only the dashboard's own origin passes: the host and port the
/// request was addressed to (`localhost` and `127.0.0.1` count as one host). Non-browser
/// clients send no Origin at all.
pub fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin") else { return true };
    let origin = String::from_utf8_lossy(origin.as_bytes());
    let (origin_host, origin_port) = authority(&origin);
    let (host, port) = authority(&header(headers, "host"));
    if origin_host.is_empty() || origin_port != port {
        return false;
    }
    origin_host == host || (is_loopback(&origin_host) && is_loopback(&host))
}
