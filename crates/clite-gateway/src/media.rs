//! Inbound files (port of `media.py` and `attachments.py`). An inbound file is untrusted: its
//! name lies easily and a platform will hand over megabytes. So the size is checked before
//! anything is written, the kind is decided from the first bytes rather than the name, and
//! everything lands under `<home>/gateway/media/<session>`, where it stays for a week: the
//! conversation goes on after a restart, and may still name it.
//!
//! An image becomes a picture the model sees, and a PDF goes the same way unless `ocr.mode` is
//! off; both are read before the model sees the message (`clite_agent::ocr`). Anything else is
//! announced as a path the model can read with its file tools; a voice message becomes the
//! words in it (`voice.rs`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clite_core::Paths;

use crate::event::{Attachment, MessageEvent};
use crate::runner::Runner;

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

/// How long a file is kept.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

fn media_root(paths: &Paths) -> PathBuf {
    paths.home.join("gateway").join("media")
}

/// The directory that holds one session's inbound files.
pub fn media_dir(paths: &Paths, session_key: &str) -> PathBuf {
    let safe: String =
        session_key.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    media_root(paths).join(if safe.is_empty() { "session".into() } else { safe })
}

/// Remove the files that are older than a week, and the directories that leaves empty.
pub(crate) fn prune(paths: &Paths) {
    prune_dir(&media_root(paths));
}

fn prune_dir(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            prune_dir(&entry.path());
            let _ = std::fs::remove_dir(entry.path()); // only when nothing is left in it
        } else if meta.modified().is_ok_and(|at| at.elapsed().is_ok_and(|age| age > KEEP)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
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
    clite_core::io::private_dir(&directory).map_err(|e| format!("cannot create the media directory: {e}"))?;
    // The sender's name, made safe, so the model can call the file by it.
    let stem: String = Path::new(&attachment.file_name)
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_alphanumeric() || "-_".contains(c) { c } else { '_' })
        .take(60)
        .collect();
    let stem = match stem.trim_matches('_') {
        "" => String::new(),
        stem => format!("-{stem}"),
    };
    let failed = |e: std::io::Error| format!("cannot save {}: {e}", describe(attachment));
    let (mut file, path) = numbered(&directory, &format!("{stem}{extension}")).map_err(failed)?;
    if let Err(e) = file.write_all(data) {
        let _ = std::fs::remove_file(&path);
        return Err(failed(e));
    }
    Ok((path, kind))
}

/// A new file `attachment-<n><rest>`, numbered after the ones that are there. It never takes the
/// place of another one: an earlier message may name that.
fn numbered(directory: &Path, rest: &str) -> std::io::Result<(std::fs::File, PathBuf)> {
    let number = |name: &str| name.strip_prefix("attachment-")?.split(['-', '.']).next()?.parse::<u64>().ok();
    let names = std::fs::read_dir(directory)?.flatten().map(|e| e.file_name());
    let mut n = names.filter_map(|name| number(&name.to_string_lossy())).max().unwrap_or(0);
    loop {
        n += 1;
        let path = directory.join(format!("attachment-{n}{rest}"));
        match std::fs::File::create_new(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// The files of a message, stored.
#[derive(Default)]
pub(crate) struct Files {
    /// The pictures and PDFs the model gets to see.
    pub pictures: Vec<PathBuf>,
    /// A line for the model on each of the others.
    notes: Vec<String>,
    /// The words in the voice messages.
    words: Vec<String>,
}

impl Files {
    /// Fetch and store the files of `event`; the chat is told of one that cannot be taken.
    pub async fn of(runner: &Runner, session_key: &str, event: &MessageEvent) -> Files {
        let mut files = Files::default();
        if event.attachments.is_empty() {
            return files;
        }
        let config = runner.config();
        let max_bytes = config.attachment_limits().bytes;
        let ocr = clite_agent::ocr::Mode::parse(&config.get_str("ocr.mode"));
        let pdfs_ride = ocr != clite_agent::ocr::Mode::Off;
        for attachment in &event.attachments {
            let (path, kind) = match fetch(runner, session_key, event, attachment, max_bytes).await {
                Ok(stored) => stored,
                Err(why) => {
                    let text = format!("I could not take that file: {why}");
                    runner.reply(&event.source, &text, None, None).await;
                    continue;
                }
            };
            match kind {
                IMAGE => files.pictures.push(path),
                DOCUMENT if pdfs_ride && clite_agent::ocr::pdf::looks_like_pdf(&path) => {
                    files.pictures.push(path)
                }
                AUDIO => {
                    let (words, note) =
                        crate::voice::transcribe(&config, &runner.paths, attachment, &path).await;
                    if words.is_empty() { files.notes.push(note) } else { files.words.push(words) }
                }
                _ => files.notes.push(saved_at(&describe(attachment), &path)),
            }
        }
        files
    }

    /// Whether words were spoken.
    pub fn spoken(&self) -> bool {
        !self.words.is_empty()
    }

    /// The message: what was written, what was said, and the notes on the files.
    pub fn with_text(&self, text: &str) -> String {
        let (words, notes) = (self.words.join("\n\n"), self.notes.join("\n"));
        [text, &words, &notes].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n")
    }

    /// All of it as text, where a picture cannot go along.
    pub fn as_words(&self, text: &str) -> String {
        let name = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let pictures = self.pictures.iter().map(|path| saved_at(&name(path), path));
        let parts = std::iter::once(self.with_text(text)).filter(|t| !t.is_empty()).chain(pictures);
        parts.collect::<Vec<_>>().join("\n\n")
    }
}

fn saved_at(what: &str, path: &Path) -> String {
    format!(
        "The user attached {what}, saved at {}. Read it with the file tools if it is relevant.",
        path.display()
    )
}

/// Fetch one file from the platform and store it.
async fn fetch(
    runner: &Runner,
    session_key: &str,
    event: &MessageEvent,
    attachment: &Attachment,
    max_bytes: u64,
) -> Result<(PathBuf, &'static str), String> {
    if attachment.size.is_some_and(|s| s > max_bytes) {
        return Err(format!("{} is larger than the {max_bytes} byte limit", describe(attachment)));
    }
    let Some(adapter) = runner.adapter(&event.source.platform) else {
        return Err(format!("{} cannot be downloaded: the platform is gone", describe(attachment)));
    };
    let data = adapter.fetch_attachment(&attachment.file_id, max_bytes).await;
    store(&runner.paths, session_key, attachment, &data.map_err(|e| format!("{e:#}"))?, max_bytes)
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

    #[test]
    fn a_new_file_never_takes_the_place_of_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let send = |name: &str, data: &[u8]| {
            let file = Attachment { file_name: name.into(), ..Attachment::default() };
            store(&paths, "chat", &file, data, 100).unwrap().0
        };
        let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
        let first = send("notes.md", b"one");
        let second = send("notes.md", b"two");
        assert_eq!(
            (name(&first), name(&second)),
            ("attachment-1-notes.md".into(), "attachment-2-notes.md".into())
        );
        // One of them went; the number of the one that stayed is not given again.
        std::fs::remove_file(&first).unwrap();
        assert_eq!(name(&send("notes.md", b"three")), "attachment-3-notes.md");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        assert_eq!(name(&send("", b"%PDF-1.7")), "attachment-4.pdf");
    }

    #[test]
    fn files_are_removed_after_a_week() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let spoken = media_dir(&paths, "old").join("spoken");
        std::fs::create_dir_all(&spoken).unwrap();
        std::fs::create_dir_all(media_dir(&paths, "new")).unwrap();
        let (old, new) = (spoken.join("reply-1.mp3"), media_dir(&paths, "new").join("attachment-1.png"));
        let written = |path: &Path, days: u64| {
            let at = std::time::SystemTime::now() - Duration::from_secs(days * 24 * 3600);
            std::fs::File::create(path).unwrap().set_modified(at).unwrap();
        };
        written(&old, 8);
        written(&new, 6);
        prune(&paths);
        assert!(new.exists() && !media_dir(&paths, "old").exists());
    }
}
