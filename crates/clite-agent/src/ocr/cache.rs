//! What was read once is not read again: the text of a picture or a PDF page, kept under
//! `<home>/cache/ocr` by a hash of the bytes, the page and the engine that read it.

use std::path::{Path, PathBuf};

use clite_core::io::{atomic_write_private, private_dir};
use sha2::{Digest, Sha256};

/// Entries kept; the oldest go first once there are more.
const KEEP: usize = 2000;

pub struct Cache {
    dir: Option<PathBuf>,
}

impl Cache {
    /// `None`: caching is off (`ocr.cache: false`).
    pub fn new(home: &Path, enabled: bool) -> Self {
        Cache { dir: enabled.then(|| home.join("cache").join("ocr")) }
    }

    fn file(&self, key: &str) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(format!("{key}.txt")))
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.file(key)?).ok()?;
        (!text.trim().is_empty()).then_some(text)
    }

    pub fn put(&self, key: &str, text: &str) {
        let (Some(dir), Some(file)) = (self.dir.as_ref(), self.file(key)) else { return };
        // Whole or not at all: half a page would be taken for the page from then on.
        let _ = private_dir(dir).and_then(|()| atomic_write_private(&file, text.as_bytes()));
    }

    /// Drop the oldest entries past the limit.
    pub fn prune(&self) {
        let Some(dir) = &self.dir else { return };
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "txt"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        if files.len() <= KEEP {
            return;
        }
        files.sort();
        for (_, path) in files.iter().take(files.len() - KEEP) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The hash of a file's bytes, hex.
pub fn hash_bytes(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The cache key of one piece read by one engine.
pub fn key(source: &str, page: Option<u32>, engine: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    hasher.update(b"\0");
    hasher.update(page.map(|p| p.to_string()).unwrap_or_default().as_bytes());
    hasher.update(b"\0");
    hasher.update(engine.as_bytes());
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_and_finds_by_key() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path(), true);
        let k = key(&hash_bytes(b"picture"), Some(2), "model:x");
        assert_eq!(cache.get(&k), None);
        cache.put(&k, "hello");
        assert_eq!(cache.get(&k).as_deref(), Some("hello"));
        assert_ne!(k, key(&hash_bytes(b"picture"), Some(3), "model:x"));
        assert_ne!(k, key(&hash_bytes(b"picture"), Some(2), "tesseract:eng"));
        let off = Cache::new(dir.path(), false);
        assert_eq!(off.get(&k), None);
    }
}
