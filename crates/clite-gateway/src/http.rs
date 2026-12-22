//! HTTP pieces the adapters share: a multipart body, a size-capped download, which host a
//! platform's file links may point at, and why a call failed.

use std::time::Duration;

use futures::StreamExt;

use crate::event::SendResult;

/// When to try again after no connection came about.
pub const UNREACHABLE_WAIT: Duration = Duration::from_secs(5);

/// Why a call to a platform's API failed.
#[derive(Debug, Clone)]
pub struct CallFailed {
    pub why: String,
    /// See [`SendResult::retry_after`].
    pub retry_after: Option<Duration>,
}

impl CallFailed {
    /// The request did not get an answer; `why` says so without secrets. Only when there was no
    /// connection at all is it certain that the platform did not get it.
    pub fn network(error: &reqwest::Error, why: String) -> Self {
        CallFailed { why, retry_after: error.is_connect().then_some(UNREACHABLE_WAIT) }
    }
}

impl From<String> for CallFailed {
    fn from(why: String) -> Self {
        CallFailed { why, retry_after: None }
    }
}

impl std::fmt::Display for CallFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for CallFailed {}

impl From<CallFailed> for SendResult {
    fn from(failed: CallFailed) -> Self {
        SendResult { retry_after: failed.retry_after, ..SendResult::failed(failed.why) }
    }
}

/// A `multipart/form-data` body with text `fields` and one file. Returns `(boundary, body)`.
pub fn multipart(
    fields: &[(&str, String)],
    file_field: &str,
    file_name: &str,
    data: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("----clite{}", crate::token(12));
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    let safe_name: String =
        file_name.chars().map(|c| if c == '"' || c == '\r' || c == '\n' { '_' } else { c }).collect();
    body.extend(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{safe_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(data);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

/// Read a response body, refusing it once it passes `max_bytes`.
pub async fn read_limited(response: reqwest::Response, max_bytes: u64) -> Result<Vec<u8>, String> {
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    if response.content_length().is_some_and(|n| n > max_bytes) {
        return Err(format!("the file is larger than the {max_bytes} byte limit"));
    }
    let mut data = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.without_url().to_string())?;
        data.extend_from_slice(&chunk);
        if data.len() as u64 > max_bytes {
            return Err(format!("the file is larger than the {max_bytes} byte limit"));
        }
    }
    Ok(data)
}

/// Whether `url` is an https link on one of `hosts` (or any scheme on `test_host`, the host of
/// a base URL a test pointed the adapter at). File links come inside platform events, so the
/// adapter only follows them to the platform's own file hosts.
pub fn file_url_allowed(url: &str, hosts: &[&str], test_host: Option<&str>) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    let Some(host) = parsed.host_str() else { return false };
    if test_host.is_some_and(|t| t == host) {
        return matches!(parsed.scheme(), "http" | "https");
    }
    parsed.scheme() == "https" && hosts.contains(&host)
}

/// "image", "voice", "audio", "video" or "document" from a MIME type.
pub fn kind_of(mime: &str) -> &'static str {
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("image/") {
        "image"
    } else if mime.starts_with("audio/") {
        "audio"
    } else if mime.starts_with("video/") {
        "video"
    } else {
        "document"
    }
}

/// The host of `base_url` when it is not the platform's own, so tests can serve files.
pub fn test_host(base_url: &str, default_base: &str) -> Option<String> {
    if base_url.trim_end_matches('/') == default_base.trim_end_matches('/') {
        return None;
    }
    reqwest::Url::parse(base_url).ok().and_then(|u| u.host_str().map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_links_stay_on_the_platform() {
        let hosts = ["cdn.discordapp.com"];
        assert!(file_url_allowed("https://cdn.discordapp.com/a/b.png", &hosts, None));
        assert!(!file_url_allowed("http://cdn.discordapp.com/a/b.png", &hosts, None));
        assert!(!file_url_allowed("https://cdn.discordapp.com.evil.test/a", &hosts, None));
        assert!(!file_url_allowed("https://169.254.169.254/latest", &hosts, None));
        assert!(file_url_allowed("http://127.0.0.1:9/f", &hosts, Some("127.0.0.1")));
        assert_eq!(kind_of("IMAGE/png"), "image");
        assert_eq!(kind_of("application/pdf"), "document");
        assert_eq!(test_host("https://discord.com/api/v10/", "https://discord.com/api/v10"), None);
    }
}
