//! `web_fetch`: download a page and return readable text (port of `builtin/web.py`).
//!
//! Non-public addresses (loopback, private, link-local, ...) are refused unless
//! `web.allow_private_urls` is set: before the request, at connection time (a resolver that
//! refuses them, so a name that resolves differently the second time cannot slip through),
//! and on every redirect hop.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clite_core::{Tool, ToolContext};
use reqwest::Url;
use serde_json::{Value, json};

use crate::util::{self, arg_int, arg_str, error, error_with};

pub const MAX_DOWNLOAD_BYTES: usize = 3_000_000;
pub const DEFAULT_MAX_CHARS: i64 = 20_000;
const MAX_REDIRECTS: usize = 10;

// ── address checks ───────────────────────────────────────────────────────────────────────

fn v4_is_global(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 shared address space
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 benchmarking
        || o[0] >= 240) // reserved
}

fn v6_is_global(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return v4_is_global(v4);
    }
    let s = ip.segments();
    let in_2000 = (s[0] & 0xe000) == 0x2000; // 2000::/3 global unicast
    let documentation = s[0] == 0x2001 && s[1] == 0x0db8;
    let ietf = s[0] == 0x2001 && s[1] < 0x0200; // 2001::/23 IETF protocol assignments
    in_2000 && !documentation && !ietf
}

/// Whether `ip` is a public internet address.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_is_global(v4),
        IpAddr::V6(v6) => v6_is_global(v6),
    }
}

fn peer_reason(host: &str, ip: IpAddr) -> Option<String> {
    (!is_public(ip)).then(|| format!("{host} resolves to a non-public address ({ip})"))
}

/// Why `url` points somewhere a fetch must not reach, or `None`.
pub async fn private_address_reason(url: &Url) -> Option<String> {
    let Some(host) = url.host_str() else { return Some("the URL has no host".into()) };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return peer_reason(bare, ip);
    }
    match tokio::net::lookup_host((bare, url.port_or_known_default().unwrap_or(80))).await {
        Ok(addrs) => {
            for addr in addrs {
                if let Some(r) = peer_reason(bare, addr.ip()) {
                    return Some(r);
                }
            }
            None
        }
        Err(e) => Some(format!("could not resolve {bare}: {e}")),
    }
}

#[derive(Debug)]
struct NonPublicPeer(String);

impl std::fmt::Display for NonPublicPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NonPublicPeer {}

/// Resolves names for the connection and refuses any that leads to a non-public address.
struct PublicResolver;

impl reqwest::dns::Resolve for PublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            for addr in &addrs {
                if let Some(reason) = peer_reason(&host, addr.ip()) {
                    return Err(Box::new(NonPublicPeer(reason)) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn proxy_configured() -> bool {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

fn is_loopback_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => bare.eq_ignore_ascii_case("localhost") || bare.to_ascii_lowercase().ends_with(".localhost"),
    }
}

fn find_non_public(err: &(dyn std::error::Error + 'static)) -> Option<String> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(n) = e.downcast_ref::<NonPublicPeer>() {
            return Some(n.0.clone());
        }
        cur = e.source();
    }
    None
}

// ── HTML to text ─────────────────────────────────────────────────────────────────────────

const SKIP_TAGS: &[&str] = &["script", "style", "noscript", "svg", "template", "head"];
const BLOCK_TAGS: &[&str] = &[
    "p",
    "div",
    "br",
    "li",
    "tr",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "header",
    "footer",
    "pre",
    "blockquote",
    "table",
    "ul",
    "ol",
];

/// Decode HTML character references (`&amp;`, `&#39;`, `&#x27;`, the common named ones).
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let end = after
            .find(|c: char| c == ';' || c.is_whitespace() || c == '&' || c == '<')
            .unwrap_or(after.len());
        let name = &after[..end];
        let has_semi = after[end..].starts_with(';');
        let decoded: Option<String> = if let Some(num) = name.strip_prefix('#') {
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                num.parse::<u32>().ok()
            };
            code.map(|c| char::from_u32(c).unwrap_or('\u{fffd}').to_string())
        } else {
            named_entity(name).map(str::to_string)
        };
        match decoded {
            Some(d) if name.len() <= 32 => {
                out.push_str(&d);
                rest = &after[end + usize::from(has_semi)..];
            }
            _ => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn named_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "amp" | "AMP" => "&",
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201c}",
        "rdquo" => "\u{201d}",
        "laquo" => "«",
        "raquo" => "»",
        "bull" => "•",
        "middot" => "·",
        "deg" => "°",
        "times" => "×",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "sect" => "§",
        "para" => "¶",
        "larr" => "←",
        "rarr" => "→",
        "uarr" => "↑",
        "darr" => "↓",
        "shy" => "\u{ad}",
        "zwj" => "\u{200d}",
        "zwnj" => "\u{200c}",
        _ => return None,
    })
}

struct Extractor {
    parts: String,
    title: String,
    skip_depth: usize,
    in_title: bool,
    href: Option<String>,
}

impl Extractor {
    fn start(&mut self, tag: &str, attrs: &str) {
        if tag == "title" {
            self.in_title = true;
        } else if SKIP_TAGS.contains(&tag) {
            self.skip_depth += 1;
        } else if BLOCK_TAGS.contains(&tag) {
            self.parts.push('\n');
        }
        if tag == "a" {
            self.href = attr_value(attrs, "href");
        }
    }
    fn end(&mut self, tag: &str) {
        if tag == "title" {
            self.in_title = false;
        } else if SKIP_TAGS.contains(&tag) && self.skip_depth > 0 {
            self.skip_depth -= 1;
        } else if BLOCK_TAGS.contains(&tag) {
            self.parts.push('\n');
        }
        if tag == "a"
            && let Some(href) = self.href.take()
            && (href.starts_with("http://") || href.starts_with("https://"))
        {
            self.parts.push_str(&format!(" ({href})"));
        }
    }
    fn data(&mut self, text: &str) {
        let text = decode_entities(text);
        if self.in_title {
            self.title.push_str(&text);
        } else if self.skip_depth == 0 {
            self.parts.push_str(&text);
        }
    }
}

fn attr_value(attrs: &str, wanted: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = attrs[start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = None;
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vs = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                value = Some(&attrs[vs..i]);
                i += 1;
            } else {
                let vs = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = Some(&attrs[vs..i]);
            }
        }
        if name == wanted {
            return value.map(decode_entities);
        }
        if start == i {
            i += 1;
        }
    }
    None
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// `(title, text)`: scripts and styles dropped, links kept as `text (url)`, whitespace collapsed.
pub fn html_to_text(html: &str) -> (String, String) {
    let mut ex =
        Extractor { parts: String::new(), title: String::new(), skip_depth: 0, in_title: false, href: None };
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        ex.data(&rest[..lt]);
        let tail = &rest[lt..];
        if let Some(comment) = tail.strip_prefix("<!--") {
            rest = match comment.find("-->") {
                Some(e) => &comment[e + 3..],
                None => "",
            };
            continue;
        }
        if tail.starts_with("<!") || tail.starts_with("<?") {
            rest = match tail.find('>') {
                Some(e) => &tail[e + 1..],
                None => "",
            };
            continue;
        }
        let closing = tail.starts_with("</");
        let name_start = if closing { 2 } else { 1 };
        let name_len = tail[name_start..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == ':'))
            .unwrap_or(tail.len() - name_start);
        if name_len == 0 || !tail[name_start..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            // A stray '<' is text.
            ex.data("<");
            rest = &tail[1..];
            continue;
        }
        let tag = tail[name_start..name_start + name_len].to_ascii_lowercase();
        let Some(gt) = tail.find('>') else {
            rest = "";
            break;
        };
        let inner = &tail[name_start + name_len..gt];
        rest = &tail[gt + 1..];
        if closing {
            ex.end(&tag);
            continue;
        }
        let self_closing = inner.trim_end().ends_with('/');
        ex.start(&tag, inner);
        if self_closing {
            ex.end(&tag);
            continue;
        }
        if tag == "script" || tag == "style" {
            // Raw text up to the closing tag.
            let close = format!("</{tag}");
            match find_ci(rest, &close) {
                Some(pos) => {
                    ex.data(&rest[..pos]);
                    let after = &rest[pos..];
                    rest = match after.find('>') {
                        Some(e) => &after[e + 1..],
                        None => "",
                    };
                    ex.end(&tag);
                }
                None => {
                    ex.data(rest);
                    rest = "";
                }
            }
        }
    }
    ex.data(rest);
    let mut collapsed: Vec<String> = Vec::new();
    for line in util::splitlines(&ex.parts) {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !line.is_empty() || collapsed.last().is_some_and(|l| !l.is_empty()) {
            collapsed.push(line);
        }
    }
    (ex.title.trim().to_string(), collapsed.join("\n").trim().to_string())
}

fn decode_body(raw: &[u8], charset: &str) -> String {
    match charset.to_ascii_lowercase().as_str() {
        "iso-8859-1" | "latin-1" | "latin1" | "windows-1252" | "cp1252" | "us-ascii" | "ascii" => {
            raw.iter().map(|&b| b as char).collect()
        }
        _ => String::from_utf8_lossy(raw).into_owned(),
    }
}

// ── the tool ─────────────────────────────────────────────────────────────────────────────

pub struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }
    fn toolset(&self) -> &str {
        "web"
    }
    fn description(&self) -> &str {
        "Fetch a URL and return its text content (HTML is converted to plain text with links kept as \
         `text (url)`). Use it to read documentation, articles or raw files. Only http and https."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "The http(s) URL to fetch."},
                "max_chars": {"type": "integer", "description": format!("Maximum characters to return (default {DEFAULT_MAX_CHARS}).")},
                "offset": {"type": "integer", "description": "Character offset to continue a truncated page (default 0)."},
            },
            "required": ["url"],
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let raw_url = arg_str(&args, "url").unwrap_or_default().trim().to_string();
        let url = match Url::parse(&raw_url) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => u,
            _ => return error("url must start with http:// or https://"),
        };
        let allow_private = ctx.config.get_bool("web.allow_private_urls", false);
        if !allow_private && let Some(reason) = private_address_reason(&url).await {
            return error(format!("Refused: {reason}."));
        }
        let (Ok(max_chars), Ok(offset)) = (arg_int(&args, "max_chars"), arg_int(&args, "offset")) else {
            return error("max_chars and offset must be integers");
        };
        let max_chars = max_chars.unwrap_or(DEFAULT_MAX_CHARS).max(500) as usize;
        let offset = offset.unwrap_or(0).max(0) as usize;
        let timeout = ctx.config.get_u64("web.timeout").filter(|t| *t > 0).unwrap_or(30);
        let proxied = proxy_configured();

        let mut current = url.clone();
        let mut hops = 0;
        let response = loop {
            let mut builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(timeout))
                .user_agent(format!("clite-rust/{} (+web_fetch)", clite_core::VERSION));
            if is_loopback_host(&current) {
                builder = builder.no_proxy();
            }
            if !allow_private && (!proxied || is_loopback_host(&current)) {
                builder = builder.dns_resolver(Arc::new(PublicResolver));
            }
            let client = match builder.build() {
                Ok(c) => c,
                Err(e) => return error(format!("could not fetch {raw_url}: {e}")),
            };
            let sent = client
                .get(current.clone())
                .header("Accept", "text/html,text/plain,application/json,*/*;q=0.5")
                .send()
                .await;
            let resp = match sent {
                Ok(r) => r,
                Err(e) => {
                    if let Some(reason) = find_non_public(&e) {
                        return error_with(format!("Refused: {reason}."), json!({"url": raw_url}));
                    }
                    return error(format!("could not fetch {raw_url}: {e}"));
                }
            };
            if resp.status().is_redirection()
                && let Some(location) =
                    resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok())
            {
                let next = match current.join(location) {
                    Ok(u) => u,
                    Err(e) => return error(format!("could not fetch {raw_url}: bad redirect: {e}")),
                };
                if !matches!(next.scheme(), "http" | "https") {
                    return error_with(
                        format!(
                            "Refused: the page redirects to {next}, and only http and https are followed."
                        ),
                        json!({"url": raw_url}),
                    );
                }
                if !allow_private && let Some(reason) = private_address_reason(&next).await {
                    return error_with(
                        format!("Refused: the page redirects to {next}, and {reason}."),
                        json!({"url": raw_url}),
                    );
                }
                hops += 1;
                if hops > MAX_REDIRECTS {
                    return error(format!("could not fetch {raw_url}: too many redirects"));
                }
                current = next;
                continue;
            }
            break resp;
        };
        let status = response.status();
        if !status.is_success() {
            return error_with(
                format!("HTTP {} {}", status.as_u16(), status.canonical_reason().unwrap_or(""))
                    .trim_end()
                    .to_string(),
                json!({"url": raw_url}),
            );
        }
        let final_url = response.url().to_string();
        let header = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/plain")
            .to_string();
        let mut parts = header.split(';');
        let content_type = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let content_type = if content_type.is_empty() { "text/plain".to_string() } else { content_type };
        let charset = parts
            .filter_map(|p| p.trim().strip_prefix("charset=").map(|c| c.trim_matches('"').to_string()))
            .next()
            .unwrap_or_else(|| "utf-8".into());

        let mut raw: Vec<u8> = Vec::new();
        let mut response = response;
        let mut oversized = false;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    raw.extend_from_slice(&chunk);
                    if raw.len() > MAX_DOWNLOAD_BYTES {
                        oversized = true;
                        raw.truncate(MAX_DOWNLOAD_BYTES);
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => return error(format!("could not fetch {raw_url}: {e}")),
            }
        }
        let mut body = decode_body(&raw, &charset);
        let mut title = String::new();
        if content_type == "text/html" || content_type == "application/xhtml+xml" {
            (title, body) = html_to_text(&body);
        } else if !(content_type.starts_with("text/")
            || content_type == "application/json"
            || content_type == "application/xml")
        {
            return error_with(
                format!("unsupported content type {content_type}; web_fetch reads text only"),
                json!({"url": final_url}),
            );
        }
        let total = util::char_len(&body);
        let chunk = util::char_slice(&body, offset, max_chars);
        let chunk_len = util::char_len(chunk);
        let mut payload = json!({"url": final_url, "title": title, "content": chunk, "total_chars": total});
        if offset + max_chars < total || oversized {
            payload["truncated"] = json!(true);
            payload["next_offset"] = json!(offset + chunk_len);
        }
        payload.to_string()
    }
}
