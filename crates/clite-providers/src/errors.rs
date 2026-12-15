//! API error classification (mirrors `clite/providers/errors.py` and `http.ProviderHTTPError`).
//!
//! Every failed HTTP response, and every error event inside a stream, becomes one
//! [`ProviderError`]: `ContextTooLong` when the prompt does not fit (the loop compresses),
//! otherwise `Http` with `retryable` decided here, so the loop never inspects strings.

use clite_core::ProviderError;
use serde_json::Value;

const CONTEXT_PHRASES: &[&str] = &[
    "context length",
    "context_length",
    "maximum context",
    "context window",
    "too many tokens",
    "prompt is too long",
    "reduce the length",
    "exceeds the model",
    "input is too long",
    "token limit",
    "max_tokens_exceeded",
    "maximum number of tokens",
];
const BILLING_PHRASES: &[&str] = &[
    "insufficient credit",
    "insufficient_quota",
    "billing",
    "payment required",
    "out of credits",
    "credit balance",
    "quota exceeded",
    "exceeded your current quota",
];
const OVERLOAD_PHRASES: &[&str] = &["overloaded", "over capacity", "temporarily unavailable"];

fn has(text: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|p| text.contains(p))
}

/// The human message of an error body (`error.message`, `error.type`, `message`, or the body).
pub fn error_message(body: &str) -> (String, String, String) {
    let payload: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let error = payload.get("error");
    let (message, kind, code) = match error {
        Some(Value::Object(e)) => {
            let s = |k: &str| match e.get(k) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let msg = if !s("message").is_empty() {
                s("message")
            } else if !s("type").is_empty() {
                s("type")
            } else {
                body.to_string()
            };
            let kind = if !s("type").is_empty() { s("type") } else { s("code") };
            (msg, kind, s("code"))
        }
        Some(Value::String(s)) => (s.clone(), String::new(), String::new()),
        _ => (
            payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| body.to_string()),
            String::new(),
            String::new(),
        ),
    };
    (message, kind, code)
}

/// `Retry-After-Ms` / `Retry-After` (seconds) from response headers.
pub fn retry_after(lookup: impl Fn(&str) -> Option<String>) -> Option<f64> {
    if let Some(ms) = lookup("retry-after-ms").and_then(|v| v.trim().parse::<f64>().ok()) {
        return Some(ms / 1000.0);
    }
    lookup("retry-after").and_then(|v| v.trim().parse::<f64>().ok())
}

/// Classify one failed response.
pub fn http_error(status: u16, body: &str, retry_after: Option<f64>) -> ProviderError {
    let (message, kind, code) = error_message(body);
    let text = format!("{message} {kind} {code}").to_lowercase();
    let message = if message.trim().is_empty() { format!("HTTP {status}") } else { message };
    let http =
        |retryable: bool| ProviderError::Http { status, message: message.clone(), retryable, retry_after };
    // Symbolic codes first: they also occur inside successful responses and SSE error events.
    match code.as_str() {
        "invalid_encrypted_content" | "invalid_api_key" | "authentication_error" => return http(false),
        "rate_limit_exceeded" | "rate_limit_error" | "server_error" => return http(true),
        _ => {}
    }
    if (has(&text, CONTEXT_PHRASES) && matches!(status, 400 | 413 | 422 | 429)) || status == 413 {
        return ProviderError::ContextTooLong(message);
    }
    if status == 402 || has(&text, BILLING_PHRASES) {
        return http(false);
    }
    if matches!(status, 401 | 403 | 404) {
        return http(false);
    }
    if matches!(status, 408 | 425 | 429 | 529) || has(&text, OVERLOAD_PHRASES) || status >= 500 {
        return http(true);
    }
    http(false)
}

/// Replace lone UTF-16 surrogate escapes (`\ud83d` without its pair) in JSON text with
/// `�`, so a half emoji from a split frame is repaired instead of losing the chunk.
pub fn repair_lone_surrogates(json_text: &str) -> String {
    let bytes = json_text.as_bytes();
    let mut out = String::with_capacity(json_text.len());
    let hex_at = |i: usize| -> Option<u16> {
        if i + 6 <= bytes.len() && bytes[i] == b'\\' && bytes[i + 1] == b'u' {
            u16::from_str_radix(std::str::from_utf8(&bytes[i + 2..i + 6]).ok()?, 16).ok()
        } else {
            None
        }
    };
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if let Some(unit) = hex_at(i) {
                if (0xD800..0xDC00).contains(&unit) {
                    if hex_at(i + 6).is_some_and(|lo| (0xDC00..0xE000).contains(&lo)) {
                        i += 12;
                        continue;
                    }
                    out.push_str(&json_text[last..i]);
                    out.push_str("\\ufffd");
                    i += 6;
                    last = i;
                    continue;
                }
                if (0xDC00..0xE000).contains(&unit) {
                    out.push_str(&json_text[last..i]);
                    out.push_str("\\ufffd");
                    i += 6;
                    last = i;
                    continue;
                }
                i += 6;
                continue;
            }
            i += 2; // any other escape: skip the escaped character
            continue;
        }
        i += 1;
    }
    out.push_str(&json_text[last.min(json_text.len())..]);
    out
}

/// Parse an SSE data payload as JSON, repairing lone surrogates when that is what failed.
pub fn parse_json(data: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(data) {
        Ok(v) => Some(v),
        Err(_) if data.contains("\\u") => serde_json::from_str(&repair_lone_surrogates(data)).ok(),
        Err(_) => None,
    }
}

/// A `reqwest` failure as a provider error.
pub fn connection_error(e: &reqwest::Error) -> ProviderError {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        text.push_str(": ");
        text.push_str(&s.to_string());
        source = s.source();
    }
    ProviderError::Connection(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(msg: &str) -> String {
        json!({"error": {"message": msg, "type": ""}}).to_string()
    }

    fn retryable(e: &ProviderError) -> Option<bool> {
        match e {
            ProviderError::Http { retryable, .. } => Some(*retryable),
            _ => None,
        }
    }

    #[test]
    fn classification_follows_the_python_table() {
        assert_eq!(retryable(&http_error(401, &body("invalid api key"), None)), Some(false));
        assert_eq!(retryable(&http_error(402, &body("payment required"), None)), Some(false));
        assert_eq!(retryable(&http_error(429, &body("You exceeded your current quota"), None)), Some(false));
        assert_eq!(retryable(&http_error(429, &body("slow down"), None)), Some(true));
        assert_eq!(retryable(&http_error(529, &body("Overloaded"), None)), Some(true));
        assert_eq!(retryable(&http_error(503, &body("bad gateway"), None)), Some(true));
        assert_eq!(retryable(&http_error(404, &body("not found"), None)), Some(false));
        assert_eq!(
            retryable(&http_error(400, &body("tool_result block must follow tool_use"), None)),
            Some(false)
        );
        assert!(matches!(
            http_error(400, &body("This model's maximum context length is 8192 tokens"), None),
            ProviderError::ContextTooLong(m) if m.contains("8192")
        ));
        assert!(matches!(
            http_error(400, &body("prompt is too long: 250000 tokens > 200000"), None),
            ProviderError::ContextTooLong(_)
        ));
        assert!(matches!(
            http_error(413, &body("request entity too large"), None),
            ProviderError::ContextTooLong(_)
        ));
        let code = json!({"error": {"message": "x", "code": "rate_limit_exceeded"}}).to_string();
        assert_eq!(retryable(&http_error(400, &code, None)), Some(true));
    }

    #[test]
    fn non_json_bodies_and_retry_after() {
        match http_error(502, "<html>Bad Gateway</html>", Some(2.5)) {
            ProviderError::Http { status, message, retryable, retry_after } => {
                assert_eq!((status, retryable, retry_after), (502, true, Some(2.5)));
                assert!(message.contains("Bad Gateway"));
            }
            other => panic!("{other:?}"),
        }
        let headers = |k: &str| match k {
            "retry-after-ms" => Some("1500".to_string()),
            _ => Some("9".to_string()),
        };
        assert_eq!(retry_after(headers), Some(1.5));
        assert_eq!(retry_after(|k| (k == "retry-after").then(|| "7".to_string())), Some(7.0));
        assert_eq!(retry_after(|_| None), None);
        assert!(
            matches!(http_error(500, "", None), ProviderError::Http { message, .. } if message == "HTTP 500")
        );
    }

    #[test]
    fn lone_surrogates_are_repaired() {
        let text = r#"{"a": "hi \ud83d there", "b": "😀", "c": "\\ud83d"}"#;
        let v = parse_json(text).unwrap();
        assert_eq!(v["a"], "hi \u{fffd} there");
        assert_eq!(v["b"], "\u{1F600}");
        assert_eq!(v["c"], "\\ud83d");
    }
}
