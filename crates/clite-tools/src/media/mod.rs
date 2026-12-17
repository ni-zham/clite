//! Media: speech (text to speech, speech to text), image generation and the browser's
//! CDP client. Ports of `tools/speech.py`, `tools/image_gen.py`, `tools/builtin/speech.py`,
//! `tools/builtin/image_gen.py`, `tools/builtin/browser.py` and the bundled `speech-openai` and
//! `image-gen-openai` backends.
//!
//! The Python backends are plugins that register providers by name; here the same named
//! providers are built in and chosen the same way (`speech.transcription.provider`,
//! `speech.speech.provider`, `image.provider`, else the first one whose key is set, in name
//! order). Every endpoint can be pointed elsewhere with a `base_url` setting, which is also how
//! the tests reach their local fakes.

pub mod browser;
pub mod image;
pub mod speech;
pub mod vision;

use std::time::Duration;

use clite_core::{Config, Paths};

/// How a provider looks up a key: the process environment, then the home's `.env` files.
pub type SecretFn<'a> = &'a (dyn Fn(&str) -> Option<String> + Send + Sync);

/// The paths a config belongs to: its own home when loaded from one, else the default home.
pub(crate) fn paths_for(config: &Config) -> Paths {
    let default = Paths::resolve(None);
    match config.path.as_ref().and_then(|p| p.parent()) {
        Some(home) => Paths { home: home.to_path_buf(), legacy_home: default.legacy_home },
        None => default,
    }
}

/// `--boundary` multipart body with plain fields first, then one file.
pub(crate) fn multipart(
    fields: &[(&str, String)],
    file_field: &str,
    file_name: &str,
    content_type: &str,
    data: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("----clite-media-{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(data.len() + 512);
    for (name, value) in fields {
        body.extend(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    let safe: String =
        file_name.chars().map(|c| if c == '"' || c == '\r' || c == '\n' { '_' } else { c }).collect();
    body.extend(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{safe}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(data);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

pub(crate) fn client(timeout: Duration, agent: &str) -> Result<reqwest::Client, String> {
    reqwest::Client::builder().timeout(timeout).user_agent(agent).build().map_err(|e| e.to_string())
}

/// The API's own error text (`{"error": {"message": ...}}`), else the HTTP status.
pub(crate) async fn failure(response: reqwest::Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.pointer("/error/message").and_then(|m| m.as_str()).map(str::to_string))
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()))
}

/// A lowercase slug of at most 60 characters (`_slug` in the Python tools).
pub(crate) fn slug(text: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in text.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let cleaned: String = out.trim_matches('-').chars().take(60).collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() { fallback.to_string() } else { cleaned }
}

#[cfg(test)]
mod tests;
