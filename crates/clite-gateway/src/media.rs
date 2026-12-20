//! Inbound files (port of `media.py` and `attachments.py`). An inbound file is untrusted: its
//! name lies easily and a platform will hand over megabytes. So the size is checked before
//! anything is written, the kind is decided from the first bytes rather than the name, and
//! everything lands under `<home>/gateway/media/<session>`.
//!
//! An image becomes a picture the model sees, and a PDF goes the same way unless `ocr.mode` is
//! off; both are read before the model sees the message (`clite_agent::ocr`). Anything else is
//! announced as a path the model can read with its file tools; a voice message becomes the
//! words in it (`voice.rs`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clite_core::Paths;

use crate::event::{Attachment, MessageEvent};
use crate::runner::{GatewaySession, Runner};

pub const IMAGE: &str = "image";
pub const DOCUMENT: &str = "document";
pub const AUDIO: &str = "audio";
pub const VIDEO: &str = "video";
pub const OTHER: &str = "other";

const MAGIC: &[(&[u8], &str, &str)] = &[
    (b"\x89PNG\r\n\x1a\n", IMAGE, ".png"),
    (b"\xff\xd8\xff", IMAGE, ".jpg"),
    (b"GIF87a", IMAGE, ".gif"),
    (b"GIF89a", IMAGE, ".gif"),
    (b"%PDF-", DOCUMENT, ".pdf"),
    (b"PK\x03\x04", DOCUMENT, ".zip"),
    (b"\x1f\x8b", DOCUMENT, ".gz"),
    (b"OggS", AUDIO, ".ogg"),
    (b"ID3", AUDIO, ".mp3"),
    (b"\x1aE\xdf\xa3", VIDEO, ".webm"),
];
const MP3_SYNC: &[&[u8]] = &[b"\xff\xfb", b"\xff\xfa", b"\xff\xf3", b"\xff\xf2"];
const IMAGE_SUFFIXES: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];
const TEXT_SUFFIXES: &[&str] = &[".md", ".txt", ".json", ".csv", ".yaml", ".yml", ".py", ".log"];
const AUDIO_SUFFIXES: &[&str] = &[".mp3", ".m4a", ".wav", ".oga", ".opus", ".flac"];
pub const DEFAULT_MAX_BYTES: u64 = 5_000_000;

/// The directory that holds one session's inbound files.
pub fn media_dir(paths: &Paths, session_key: &str) -> PathBuf {
    let safe: String =
        session_key.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    paths.home.join("gateway").join("media").join(if safe.is_empty() { "session".into() } else { safe })
}

/// Remove a session's files.
pub fn cleanup_media(paths: &Paths, session_key: &str) {
    let _ = std::fs::remove_dir_all(media_dir(paths, session_key));
}

fn suffix_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

/// `(kind, extension)` from the file's first bytes, falling back to the name's suffix.
pub fn classify(data: &[u8], name: &str) -> (&'static str, String) {
    for (magic, kind, extension) in MAGIC {
        if data.starts_with(magic) {
            return (kind, extension.to_string());
        }
    }
    if data.len() >= 2 && MP3_SYNC.contains(&&data[..2]) {
        return (AUDIO, ".mp3".into());
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" {
        if &data[8..12] == b"WAVE" {
            return (AUDIO, ".wav".into());
        }
        if &data[8..12] == b"WEBP" {
            return (IMAGE, ".webp".into());
        }
    }
    let suffix = suffix_of(name);
    if IMAGE_SUFFIXES.contains(&suffix.as_str()) {
        return (IMAGE, suffix);
    }
    if TEXT_SUFFIXES.contains(&suffix.as_str()) {
        return (DOCUMENT, suffix);
    }
    if AUDIO_SUFFIXES.contains(&suffix.as_str()) {
        return (AUDIO, suffix);
    }
    if matches!(data.first(), Some(b'{') | Some(b'[')) {
        return (DOCUMENT, ".json".into());
    }
    (OTHER, if suffix.is_empty() { ".bin".into() } else { suffix })
}

/// A one-line description for the model, without a local path.
pub fn describe(attachment: &Attachment) -> String {
    let size = attachment.size.map(|s| format!("{s} bytes")).unwrap_or_else(|| "unknown size".into());
    let name = if attachment.file_name.is_empty() { "unnamed" } else { &attachment.file_name };
    format!("{}: {name} ({size})", if attachment.kind.is_empty() { DOCUMENT } else { &attachment.kind })
}

/// Write one file into the session's media directory; `(path, kind)`.
pub fn store(
    paths: &Paths,
    session_key: &str,
    attachment: &Attachment,
    data: &[u8],
    max_bytes: u64,
) -> Result<(PathBuf, &'static str), String> {
    if data.is_empty() {
        return Err(format!("{} is empty", describe(attachment)));
    }
    if data.len() as u64 > max_bytes {
        return Err(format!("{} is larger than the {max_bytes} byte limit", describe(attachment)));
    }
    let (kind, extension) = classify(data, &attachment.file_name);
    let directory = media_dir(paths, session_key);
    std::fs::create_dir_all(&directory).map_err(|e| format!("cannot create the media directory: {e}"))?;
    let count = std::fs::read_dir(&directory).map(|d| d.count()).unwrap_or(0);
    // The sender's name, made safe, so the model can call the file by it.
    let stem: String = Path::new(&attachment.file_name)
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_alphanumeric() || "-_".contains(c) { c } else { '_' })
        .take(60)
        .collect();
    let stem = stem.trim_matches('_');
    let name = if stem.is_empty() {
        format!("attachment-{}{extension}", count + 1)
    } else {
        format!("attachment-{}-{stem}{extension}", count + 1)
    };
    let path = directory.join(name);
    std::fs::write(&path, data).map_err(|e| format!("cannot save {}: {e}", describe(attachment)))?;
    Ok((path, kind))
}

/// Store a message's files: the pictures and PDFs for the turn, notes on the rest, and the
/// transcripts of the voice messages.
pub async fn collect_attachments(
    runner: &Runner,
    session: &Arc<GatewaySession>,
    event: &MessageEvent,
) -> (Vec<PathBuf>, String, String) {
    if event.attachments.is_empty() {
        return (Vec::new(), String::new(), String::new());
    }
    let config = runner.config();
    let max_bytes =
        runner.config().get_u64("attachments.max_bytes").filter(|m| *m > 0).unwrap_or(DEFAULT_MAX_BYTES);
    let adapter = runner.adapter(&event.source.platform);
    let pdfs_ride = clite_agent::ocr::Mode::parse(&config.get_str("ocr.mode")) != clite_agent::ocr::Mode::Off;
    let mut images = Vec::new();
    let mut notes = Vec::new();
    let mut spoken = Vec::new();
    for attachment in &event.attachments {
        if attachment.size.is_some_and(|s| s > max_bytes) {
            let why = format!("{} is larger than the {max_bytes} byte limit", describe(attachment));
            runner.reply(&event.source, &format!("I could not take that file: {why}"), None, None).await;
            continue;
        }
        let fetched = match &adapter {
            Some(adapter) => {
                adapter.fetch_attachment(&attachment.file_id, max_bytes).await.map_err(|e| format!("{e:#}"))
            }
            None => Err(format!("{} cannot be downloaded: the platform is gone", describe(attachment))),
        };
        let stored =
            fetched.and_then(|data| store(&runner.paths, &session.key, attachment, &data, max_bytes));
        match stored {
            Err(why) => {
                runner.reply(&event.source, &format!("I could not take that file: {why}"), None, None).await;
            }
            Ok((path, IMAGE)) => images.push(path),
            Ok((path, DOCUMENT)) if pdfs_ride && clite_agent::ocr::pdf::looks_like_pdf(&path) => {
                images.push(path)
            }
            Ok((path, AUDIO)) => {
                let (words, note) = crate::voice::transcribe(&config, &runner.paths, attachment, &path).await;
                if words.is_empty() {
                    notes.push(note);
                } else {
                    spoken.push(words);
                }
            }
            Ok((path, _)) => notes.push(format!(
                "The user attached {}, saved at {}. Read it with the file tools if it is relevant.",
                describe(attachment),
                path.display()
            )),
        }
    }
    (images, notes.join("\n"), spoken.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_trusts_bytes_over_names() {
        assert_eq!(classify(b"\x89PNG\r\n\x1a\nxxxx", "report.pdf").0, IMAGE);
        assert_eq!(classify(b"%PDF-1.7", "photo.png").0, DOCUMENT);
        assert_eq!(classify(b"hello", "notes.md"), (DOCUMENT, ".md".into()));
        assert_eq!(classify(b"\x00\x01", "blob"), (OTHER, ".bin".into()));
        assert_eq!(classify(b"RIFF\0\0\0\0WEBPVP8 ", "x"), (IMAGE, ".webp".into()));
    }

    #[test]
    fn media_dir_is_sanitized() {
        let paths = Paths::at("/h");
        assert_eq!(
            media_dir(&paths, "agent:main:telegram:dm:1/../x"),
            PathBuf::from("/h/gateway/media/agent_main_telegram_dm_1_.._x")
        );
    }
}
