//! Voice in a chat (port of `gateway/voice.py` and `platforms/telegram_voice.py`): the words in
//! a voice message, and a spoken copy of the answer to one.
//!
//! The providers come from `clite_tools::media::speech`. Neither direction can fail a turn: a
//! voice message that cannot be transcribed becomes a note to the model, and a spoken answer
//! that cannot be made or sent is dropped, since the text answer is already in the chat.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clite_core::{Config, Paths};
use clite_tools::media::speech;

use crate::event::{Attachment, SendResult, SessionSource};
use crate::media::{describe, media_dir};
use crate::platform::Platform;

/// What `sendVoice` plays as a round voice bubble, and what `sendAudio` accepts.
pub const VOICE_EXTENSIONS: &[&str] = &["ogg", "opus"];
pub const AUDIO_EXTENSIONS: &[&str] = &["mp3", "m4a"];
const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(60);

/// The words in one voice message, or the note explaining why there are none.
///
/// Without a provider, over the length or size ceiling, or with a provider that errors, the
/// model still gets the file and the user is told what happened.
pub async fn transcribe(
    config: &Config,
    paths: &Paths,
    attachment: &Attachment,
    stored: &Path,
) -> (String, String) {
    let limits = speech::speech_limits(config);
    let size = match std::fs::metadata(stored) {
        Ok(m) => m.len() as f64,
        Err(e) => return (String::new(), format!("{} could not be read back: {e}", describe(attachment))),
    };
    if limits.max_bytes > 0.0 && size > limits.max_bytes {
        return (
            String::new(),
            format!(
                "{} is larger than the {} byte limit for transcription, so it was not transcribed; it is saved at {}.",
                describe(attachment),
                thousands(limits.max_bytes),
                stored.display()
            ),
        );
    }
    let seconds = speech::audio_seconds(stored);
    if let Some(seconds) = seconds.filter(|s| limits.max_seconds > 0.0 && *s > limits.max_seconds) {
        return (
            String::new(),
            format!(
                "The user sent a voice message of {seconds:.0} seconds, longer than the {:.0} second limit, so it was \
                 not transcribed; it is saved at {}.",
                limits.max_seconds,
                stored.display()
            ),
        );
    }
    let Some(provider) = speech::transcriber_for(config, paths) else {
        return (
            String::new(),
            format!(
                "The user attached {}, saved at {}. No speech-to-text provider is configured, so it was not \
                 transcribed; read it with the file tools if it is relevant.",
                describe(attachment),
                stored.display()
            ),
        );
    };
    let (model, language) = speech::transcription_settings(config);
    match provider.transcribe(stored, &model, &language).await {
        Err(e) => {
            tracing::warn!("transcription failed for {}", stored.display());
            (
                String::new(),
                format!(
                    "The user's voice message could not be transcribed ({}); it is saved at {}.",
                    clite_tools::gate::redact(&e),
                    stored.display()
                ),
            )
        }
        Ok(words) if words.trim().is_empty() => (
            String::new(),
            format!(
                "The user's voice message held no speech that could be transcribed; it is saved at {}.",
                stored.display()
            ),
        ),
        Ok(words) => (words.trim().to_string(), String::new()),
    }
}

fn thousands(value: f64) -> String {
    let digits = format!("{:.0}", value);
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Answer a voice message with a voice message, on the platforms that asked for that
/// (`speech.reply_with_voice`). A long answer is left as text rather than spoken in part.
/// Returns where the spoken copy went, for the tests; `None` when nothing was sent.
pub async fn speak_reply(
    config: &Config,
    paths: &Paths,
    adapter: &Arc<dyn Platform>,
    source: &SessionSource,
    session_key: &str,
    text: &str,
    voice: bool,
) -> Option<SendResult> {
    if !voice || text.trim().is_empty() || !speech::speaks_on(config, &source.platform) {
        return None;
    }
    let provider = speech::speaker_for(config, paths)?;
    let max_chars = speech::speech_limits(config).max_chars;
    let length = text.chars().count();
    if max_chars > 0.0 && length as f64 > max_chars {
        tracing::info!("session {session_key}: a {length} character answer is too long to speak");
        return None;
    }
    let (voice_id, model) = speech::speech_settings(config);
    let directory = media_dir(paths, session_key).join("spoken");
    let stamp = chrono::Utc::now().timestamp_millis();
    let target = directory.join(format!("reply-{stamp}.{}", provider.output_format()));
    if let Err(e) = std::fs::create_dir_all(&directory) {
        tracing::warn!("session {session_key}: could not speak the reply: {e}");
        return None;
    }
    if let Err(e) = provider.synthesize(text, &target, &voice_id, &model, 0.0).await {
        tracing::warn!("session {session_key}: could not speak the reply: {}", clite_tools::gate::redact(&e));
        drop_file(&target);
        return None;
    }
    let sent = deliver_voice(adapter.as_ref(), source, &target).await;
    if !sent.success {
        tracing::warn!(
            "session {session_key}: {} refused the spoken reply: {}",
            source.platform,
            sent.error.as_deref().unwrap_or("no reason given")
        );
        drop_file(&target);
    }
    Some(sent)
}

/// Hand the spoken file to the platform, as a voice message where it has one, else as a file.
async fn deliver_voice(adapter: &dyn Platform, source: &SessionSource, target: &Path) -> SendResult {
    let path = target.to_string_lossy();
    let thread = source.thread_id.as_deref();
    let spoken = adapter.send_voice(&source.chat_id, &path, thread).await;
    if spoken.success {
        return spoken;
    }
    tracing::info!(
        "{} will not take {} as a voice message ({}); sending it as a file",
        source.platform,
        target.display(),
        spoken.error.as_deref().unwrap_or("no reason given")
    );
    adapter.send_file(&source.chat_id, &path, "", thread).await
}

fn drop_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Whole positive seconds, or `None` when the length is unusable.
pub fn duration_seconds(path: &Path) -> Option<u64> {
    let seconds = speech::audio_seconds(path)?.round();
    (seconds >= 1.0).then_some(seconds as u64)
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

/// A temporary Ogg/Opus beside `source`, or `None` when ffmpeg is missing or cannot make one.
/// The caller owns the returned file and removes it.
pub async fn transcode_to_ogg_opus(source: &Path) -> Option<PathBuf> {
    let ffmpeg = find_program("ffmpeg")?;
    let parent = source.parent().unwrap_or(Path::new("."));
    let target = parent.join(format!(".voice-{}.ogg", uuid::Uuid::new_v4().simple()));
    let run = tokio::process::Command::new(ffmpeg)
        .arg("-y")
        .arg("-i")
        .arg(source)
        .args(["-vn", "-c:a", "libopus"])
        .arg(&target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    let ok = matches!(tokio::time::timeout(TRANSCODE_TIMEOUT, run).await, Ok(Ok(status)) if status.success());
    if ok && std::fs::metadata(&target).map(|m| m.len() > 0).unwrap_or(false) {
        return Some(target);
    }
    tracing::warn!("ffmpeg could not transcode {}; sending the file by its own format", source.display());
    drop_file(&target);
    None
}

/// Lowercase extension without the dot.
pub fn extension_of(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests;
