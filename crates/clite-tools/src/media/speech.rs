//! Voice in both directions (port of `tools/speech.py`, `tools/builtin/speech.py` and the
//! bundled `speech-openai` plugin).
//!
//! Speech to text: `openai-transcribe` (OpenAI, Groq or a compatible endpoint, multipart
//! upload to `/audio/transcriptions` with `response_format=text`) and `gemini-transcribe`
//! (`generateContent` with the audio inline). Text to speech: `openai-speech` (`/audio/speech`,
//! JSON in, mp3 out). Each side is offered only when a provider has its key, so
//! `text_to_speech` is never advertised on a machine that cannot speak and a voice note is never
//! promised a transcript nothing will write.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use clite_core::{Config, Tool, ToolContext};
use serde_json::{Value, json};

use super::{SecretFn, client, failure, multipart, paths_for, slug};
use crate::util::{arg_nonempty, error};

pub const COMPATIBLE_API_KEY_ENVS: &[&str] = &["OPENAI_API_KEY", "GROQ_API_KEY", "CUSTOM_API_KEY"];
pub const GEMINI_API_KEY_ENVS: &[&str] = &["GEMINI_API_KEY", "GOOGLE_API_KEY"];

pub const TRANSCRIPTIONS_URL: &str = "https://api.openai.com/v1/audio/transcriptions";
pub const GROQ_TRANSCRIPTIONS_URL: &str = "https://api.groq.com/openai/v1/audio/transcriptions";
pub const SPEECH_URL: &str = "https://api.openai.com/v1/audio/speech";
pub const GEMINI_GENERATE_CONTENT_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent";
const CUSTOM_DEFAULT_BASE: &str = "https://api.openai.com/v1";

pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "whisper-1";
pub const DEFAULT_GROQ_TRANSCRIPTION_MODEL: &str = "whisper-large-v3";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-2.0-flash";
pub const DEFAULT_SPEECH_MODEL: &str = "gpt-4o-mini-tts";
pub const DEFAULT_VOICE: &str = "alloy";
/// What the speech API accepts for `speed`; outside it a request is refused, not rounded.
pub const SPEED_RANGE: (f64, f64) = (0.25, 4.0);
/// Where spoken files land, relative to the session's working directory.
pub const DEFAULT_OUTPUT_DIR: &str = "spoken";
const USER_AGENT: &str = "clite (+text_to_speech, transcription; openai)";

pub const TRANSCRIPTION_PROVIDERS: &[&str] = &["gemini-transcribe", "openai-transcribe"];
pub const SPEECH_PROVIDERS: &[&str] = &["openai-speech"];

// ── what the configuration says ─────────────────────────────────────────────────────────

/// `speech.transcription.model` and `.language`; empty when unset (the provider's default).
pub fn transcription_settings(config: &Config) -> (String, String) {
    (config.get_str("speech.transcription.model"), config.get_str("speech.transcription.language"))
}

/// `speech.speech.voice` and `.model`; empty when unset.
pub fn speech_settings(config: &Config) -> (String, String) {
    (config.get_str("speech.speech.voice"), config.get_str("speech.speech.model"))
}

/// The ceilings one voice message is held to. Zero means no ceiling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub max_seconds: f64,
    pub max_bytes: f64,
    pub max_chars: f64,
}

pub fn speech_limits(config: &Config) -> Limits {
    let number = |key: &str, default: f64| match config.get(key) {
        None => default,
        Some(v) => v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0.0),
    };
    Limits {
        max_seconds: number("speech.max_seconds", 300.0),
        max_bytes: number("speech.max_bytes", 10_000_000.0),
        max_chars: number("speech.max_chars", 4000.0),
    }
}

/// Whether this platform's answer to a voice message is spoken back (`speech.reply_with_voice`).
pub fn speaks_on(config: &Config, platform: &str) -> bool {
    config.get_list("speech.reply_with_voice").iter().any(|p| p == platform)
}

// ── how long a recording is ─────────────────────────────────────────────────────────────

/// How long the audio at `path` plays, from its own header; `None` when the container does not
/// say. Only WAV and Ogg Opus (what Telegram sends) are read.
pub fn audio_seconds(path: &Path) -> Option<f64> {
    let data = std::fs::read(path).ok()?;
    audio_seconds_of(&data)
}

pub fn audio_seconds_of(data: &[u8]) -> Option<f64> {
    if data.starts_with(b"RIFF") {
        return wav_seconds(data);
    }
    if data.starts_with(b"OggS") {
        return opus_seconds(data);
    }
    None
}

fn le_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn wav_seconds(data: &[u8]) -> Option<f64> {
    if data.get(8..12)? != b"WAVE" {
        return None;
    }
    let mut at = 12;
    let mut byte_rate = None;
    let mut block_align = 0u16;
    while at + 8 <= data.len() {
        let id = &data[at..at + 4];
        let size = le_u32(data, at + 4)? as usize;
        let body = at + 8;
        if id == b"fmt " {
            byte_rate = le_u32(data, body + 8);
            block_align = u16::from_le_bytes(data.get(body + 12..body + 14)?.try_into().ok()?);
        } else if id == b"data" {
            let rate = byte_rate.filter(|r| *r > 0)?;
            let available = data.len().saturating_sub(body);
            let mut bytes = size.min(available);
            if block_align > 0 {
                bytes -= bytes % block_align as usize;
            }
            return Some(bytes as f64 / rate as f64);
        }
        at = body + size + (size & 1);
    }
    None
}

const OPUS_GRANULE_HZ: f64 = 48_000.0;
const NO_GRANULE: u64 = u64::MAX;
const OGG_TAIL_BYTES: usize = 64 * 1024;

/// Duration from the last Ogg page's granule position, for Opus only. A page claim has to hold
/// up: the segment table must describe exactly the bytes to the end it is read from.
fn opus_seconds(data: &[u8]) -> Option<f64> {
    let head = &data[..data.len().min(64)];
    if !head.windows(8).any(|w| w == b"OpusHead") {
        return None;
    }
    let tail = &data[data.len() - data.len().min(OGG_TAIL_BYTES)..];
    let mut end = tail.len();
    for _ in 0..4 {
        let (granule, start) = page_ending_at(tail, end)?;
        if granule != NO_GRANULE {
            return (granule != 0).then(|| granule as f64 / OPUS_GRANULE_HZ);
        }
        end = start;
    }
    None
}

fn page_ending_at(tail: &[u8], end: usize) -> Option<(u64, usize)> {
    let mut search = end;
    loop {
        let index = tail[..search].windows(4).rposition(|w| w == b"OggS")?;
        if index + 27 > end {
            search = index;
            continue;
        }
        search = index;
        if tail[index + 4] != 0 {
            continue;
        }
        let segments = tail[index + 26] as usize;
        let table = index + 27;
        if table + segments > end {
            continue;
        }
        let body: usize = tail[table..table + segments].iter().map(|b| *b as usize).sum();
        if table + segments + body != end {
            continue;
        }
        let granule = u64::from_le_bytes(tail[index + 6..index + 14].try_into().ok()?);
        return Some((granule, index));
    }
}

// ── providers ────────────────────────────────────────────────────────────────────────────

fn first_secret(secret: SecretFn, names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| secret(n).filter(|v| !v.trim().is_empty()))
}

fn base_url(config: &Config, key: &str) -> String {
    config.get_str(key).trim().trim_end_matches('/').to_string()
}

/// A speech-to-text backend.
#[derive(Debug, Clone, PartialEq)]
pub enum Transcriber {
    /// `/audio/transcriptions` of OpenAI, Groq or a compatible server.
    OpenAi { url: String, key: String, default_model: String },
    /// Gemini `generateContent`; `url` holds `{model}` and still needs the key.
    Gemini { url: String, key: String, default_model: String },
}

impl Transcriber {
    pub fn name(&self) -> &'static str {
        match self {
            Transcriber::OpenAi { .. } => "openai-transcribe",
            Transcriber::Gemini { .. } => "gemini-transcribe",
        }
    }
}

fn openai_transcriber(config: &Config, secret: SecretFn) -> Option<Transcriber> {
    let own_base = base_url(config, "speech.transcription.base_url");
    let make = |url: String, key: String, model: &str| Transcriber::OpenAi {
        url,
        key,
        default_model: model.to_string(),
    };
    if !own_base.is_empty() {
        let key = first_secret(secret, COMPATIBLE_API_KEY_ENVS)?;
        return Some(make(own_base, key, DEFAULT_TRANSCRIPTION_MODEL));
    }
    if let Some(key) = secret("OPENAI_API_KEY").filter(|k| !k.is_empty()) {
        return Some(make(TRANSCRIPTIONS_URL.into(), key, DEFAULT_TRANSCRIPTION_MODEL));
    }
    if let Some(key) = secret("GROQ_API_KEY").filter(|k| !k.is_empty()) {
        return Some(make(GROQ_TRANSCRIPTIONS_URL.into(), key, DEFAULT_GROQ_TRANSCRIPTION_MODEL));
    }
    let key = secret("CUSTOM_API_KEY").filter(|k| !k.is_empty())?;
    let base =
        secret("CUSTOM_BASE_URL").filter(|b| !b.is_empty()).unwrap_or_else(|| CUSTOM_DEFAULT_BASE.into());
    Some(make(
        format!("{}/audio/transcriptions", base.trim_end_matches('/')),
        key,
        DEFAULT_TRANSCRIPTION_MODEL,
    ))
}

fn gemini_transcriber(config: &Config, secret: SecretFn) -> Option<Transcriber> {
    let key = first_secret(secret, GEMINI_API_KEY_ENVS)?;
    let base = base_url(config, "speech.transcription.gemini_base_url");
    let url = if base.is_empty() {
        GEMINI_GENERATE_CONTENT_URL.to_string()
    } else if base.contains("{model}") {
        base
    } else {
        format!("{base}/v1beta/models/{{model}}:generateContent")
    };
    Some(Transcriber::Gemini { url, key, default_model: DEFAULT_GEMINI_MODEL.into() })
}

/// The configured speech-to-text backend: `speech.transcription.provider` first, then the
/// others in name order; one without its key is skipped.
pub fn transcriber(config: &Config, secret: SecretFn) -> Option<Transcriber> {
    let preferred = config.get_str("speech.transcription.provider");
    let preferred = preferred.trim();
    let mut order: Vec<&str> = Vec::new();
    if TRANSCRIPTION_PROVIDERS.contains(&preferred) {
        order.push(preferred);
    }
    order.extend(TRANSCRIPTION_PROVIDERS.iter().filter(|n| **n != preferred));
    order.into_iter().find_map(|name| match name {
        "openai-transcribe" => openai_transcriber(config, secret),
        _ => gemini_transcriber(config, secret),
    })
}

fn audio_mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "mp3" | "mpga" => "audio/mpeg",
        "m4a" | "mp4" => "audio/mp4",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

impl Transcriber {
    /// The words in the audio at `path`. An empty string is a valid answer for silence.
    pub async fn transcribe(&self, path: &Path, model: &str, language: &str) -> Result<String, String> {
        let audio = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("audio").to_string();
        let http = client(Duration::from_secs(300), USER_AGENT)?;
        match self {
            Transcriber::OpenAi { url, key, default_model } => {
                let model = if model.is_empty() { default_model.as_str() } else { model };
                let mut fields = vec![("model", model.to_string()), ("response_format", "text".to_string())];
                if !language.is_empty() {
                    fields.push(("language", language.to_string()));
                }
                let mime = audio_mime(path);
                let (boundary, body) = multipart(&fields, "file", &name, mime, &audio);
                let response = http
                    .post(url)
                    .bearer_auth(key)
                    .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| format!("OpenAI transcription failed: {e}"))?;
                if !response.status().is_success() {
                    return Err(format!("OpenAI transcription failed: {}", failure(response).await));
                }
                let text = response.text().await.map_err(|e| e.to_string())?;
                let text = text.trim();
                if text.starts_with('{')
                    && let Ok(v) = serde_json::from_str::<Value>(text)
                {
                    return Ok(v.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string());
                }
                Ok(text.to_string())
            }
            Transcriber::Gemini { url, key, default_model } => {
                let model = if model.is_empty() { default_model.as_str() } else { model };
                let mut prompt = "Generate a transcript of the speech.".to_string();
                if !language.is_empty() {
                    prompt.push_str(&format!(" The language is {language}."));
                }
                let payload = json!({"contents": [{"parts": [
                    {"inlineData": {
                        "mimeType": match audio_mime(path) { "application/octet-stream" => "audio/ogg", m => m },
                        "data": base64::engine::general_purpose::STANDARD.encode(&audio),
                    }},
                    {"text": prompt},
                ]}]});
                let endpoint = url.replace("{model}", model);
                let sep = if endpoint.contains('?') { '&' } else { '?' };
                let response = http
                    .post(format!("{endpoint}{sep}key={}", percent(key)))
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| {
                        format!("Gemini transcription failed: {}", strip_key(&e.to_string(), key))
                    })?;
                if !response.status().is_success() {
                    return Err(format!("Gemini transcription failed: {}", failure(response).await));
                }
                let body: Value = response
                    .json()
                    .await
                    .map_err(|e| format!("Gemini returned unexpected response format: {e}"))?;
                let parts = body.pointer("/candidates/0/content/parts").and_then(Value::as_array);
                Ok(parts
                    .map(|p| {
                        p.iter().filter_map(|x| x.get("text").and_then(Value::as_str)).collect::<String>()
                    })
                    .unwrap_or_default()
                    .trim()
                    .to_string())
            }
        }
    }
}

fn percent(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A reqwest error prints the URL, and the Gemini URL carries the key.
fn strip_key(text: &str, key: &str) -> String {
    if key.is_empty() {
        text.to_string()
    } else {
        text.replace(&percent(key), "[REDACTED]").replace(key, "[REDACTED]")
    }
}

/// A text-to-speech backend: `/audio/speech` of OpenAI or a compatible server.
#[derive(Debug, Clone, PartialEq)]
pub struct Speaker {
    pub url: String,
    pub key: String,
    pub default_model: String,
}

impl Speaker {
    pub fn name(&self) -> &'static str {
        "openai-speech"
    }
    /// The container the provider writes, which decides the file's extension.
    pub fn output_format(&self) -> &'static str {
        "mp3"
    }

    /// Write `text` as audio to `path`. The parent directory exists.
    pub async fn synthesize(
        &self,
        text: &str,
        path: &Path,
        voice: &str,
        model: &str,
        speed: f64,
    ) -> Result<PathBuf, String> {
        let (low, high) = SPEED_RANGE;
        if speed != 0.0 && !(low..=high).contains(&speed) {
            return Err(format!("OpenAI accepts speed between {low} and {high}, not {speed}"));
        }
        let mut payload = json!({
            "model": if model.is_empty() { self.default_model.as_str() } else { model },
            "input": text,
            "voice": if voice.is_empty() { DEFAULT_VOICE } else { voice },
            "response_format": self.output_format(),
        });
        if speed != 0.0 {
            payload["speed"] = json!(speed);
        }
        let http = client(Duration::from_secs(120), USER_AGENT)?;
        let response = http
            .post(&self.url)
            .bearer_auth(&self.key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("OpenAI speech synthesis failed: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("OpenAI speech synthesis failed: {}", failure(response).await));
        }
        let audio = response.bytes().await.map_err(|e| e.to_string())?;
        if audio.is_empty() {
            return Err("OpenAI returned no audio".into());
        }
        std::fs::write(path, &audio).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(path.to_path_buf())
    }
}

/// The configured text-to-speech backend, or `None` when nothing can speak here.
pub fn speaker(config: &Config, secret: SecretFn) -> Option<Speaker> {
    let preferred = config.get_str("speech.speech.provider");
    let preferred = preferred.trim();
    if !preferred.is_empty() && !SPEECH_PROVIDERS.contains(&preferred) {
        // An unknown name falls through to the providers there are, as in Python.
        tracing::debug!("speech.speech.provider {preferred:?} is not a known provider");
    }
    let own_base = base_url(config, "speech.speech.base_url");
    let make = |url: String, key: String| Speaker { url, key, default_model: DEFAULT_SPEECH_MODEL.into() };
    if !own_base.is_empty() {
        return first_secret(secret, COMPATIBLE_API_KEY_ENVS).map(|k| make(own_base, k));
    }
    if let Some(key) = secret("OPENAI_API_KEY").filter(|k| !k.is_empty()) {
        return Some(make(SPEECH_URL.into(), key));
    }
    if let Some(key) = secret("CUSTOM_API_KEY").filter(|k| !k.is_empty()) {
        let base =
            secret("CUSTOM_BASE_URL").filter(|b| !b.is_empty()).unwrap_or_else(|| CUSTOM_DEFAULT_BASE.into());
        return Some(make(format!("{}/audio/speech", base.trim_end_matches('/')), key));
    }
    secret("GROQ_API_KEY").filter(|k| !k.is_empty()).map(|k| make(SPEECH_URL.into(), k))
}

/// [`transcriber`] with the keys of `paths`.
pub fn transcriber_for(config: &Config, paths: &clite_core::Paths) -> Option<Transcriber> {
    let lookup = |k: &str| paths.secret(k);
    transcriber(config, &lookup)
}

/// [`speaker`] with the keys of `paths`.
pub fn speaker_for(config: &Config, paths: &clite_core::Paths) -> Option<Speaker> {
    let lookup = |k: &str| paths.secret(k);
    speaker(config, &lookup)
}

// ── the tool ─────────────────────────────────────────────────────────────────────────────

pub struct TextToSpeechTool;

#[async_trait]
impl Tool for TextToSpeechTool {
    fn name(&self) -> &str {
        "text_to_speech"
    }
    fn toolset(&self) -> &str {
        "messaging"
    }
    fn description(&self) -> &str {
        "Turn text into an audio file with the configured speech provider and return the path. \
         Send the file to the user with send_file. Use it when the user asks to hear something, \
         or when a reply is meant to be listened to rather than read."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "What should be said."},
                "voice": {"type": "string", "description": "Voice id; omit to use the configured default."},
                "output_name": {
                    "type": "string",
                    "description": "Base file name without extension; defaults to a slug of the text.",
                },
            },
            "required": ["text"],
        })
    }
    fn is_available(&self, config: &Config) -> bool {
        speaker_for(config, &paths_for(config)).is_some()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let text = arg_nonempty(&args, "text").unwrap_or_default().trim().to_string();
        if text.is_empty() {
            return error("text is required; say what should be spoken");
        }
        let max_chars = speech_limits(&ctx.config).max_chars as usize;
        let length = text.chars().count();
        if max_chars > 0 && length > max_chars {
            return error(format!("text is {length} characters; keep it under {max_chars}"));
        }
        let Some(provider) = speaker_for(&ctx.config, &ctx.paths) else {
            return error(
                "no speech provider is configured; set OPENAI_API_KEY (or a compatible key) in .env \
                 or set speech.speech.provider in config.yaml",
            );
        };
        let (default_voice, model) = speech_settings(&ctx.config);
        let voice = arg_nonempty(&args, "voice").unwrap_or(default_voice);
        let name = arg_nonempty(&args, "output_name").map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        let stem = slug(&name.unwrap_or_else(|| slug(&text, "speech")), "speech");
        let target = ctx.cwd.join(DEFAULT_OUTPUT_DIR).join(format!("{stem}.{}", provider.output_format()));
        let decision = crate::guard::check_file_write(&target, ctx).await;
        if !decision.approved {
            return error(crate::guard::refusal("write", &target, &decision.reason));
        }
        if let Some(parent) = target.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return error(format!("could not create {}: {e}", parent.display()));
        }
        let written = match provider.synthesize(&text, &target, &voice, &model, 0.0).await {
            Ok(p) => p,
            Err(e) => return error(format!("speech synthesis failed: {}", crate::guard::redact(&e))),
        };
        let bytes = match std::fs::metadata(&written) {
            Ok(m) => m.len(),
            Err(e) => {
                return error(format!(
                    "the provider reported {} but it cannot be read: {e}",
                    written.display()
                ));
            }
        };
        json!({
            "provider": provider.name(),
            "path": written.display().to_string(),
            "bytes": bytes,
            "hint": "Send it to the user with send_file.",
        })
        .to_string()
    }
}
