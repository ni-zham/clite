//! The composer's editing model: multi-line text with a caret, readline-style editing keys,
//! grapheme-safe moves. Pure; the App decides what Enter, Tab and the arrows at the edges do.

use unicode_segmentation::UnicodeSegmentation;

use crate::input::{Key, KeyCode};
use crate::text::width;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Composer {
    text: String,
    /// Byte offset into `text`, always on a grapheme boundary.
    caret: usize,
}

/// What an editing key did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    /// The text changed.
    Changed,
    /// Only the caret moved (or nothing happened).
    Moved,
}

impl Composer {
    pub fn new() -> Self {
        Composer::default()
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn caret(&self) -> usize {
        self.caret
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    /// Replace the whole draft; the caret goes to the end.
    pub fn set(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.caret = self.text.len();
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.caret = 0;
    }
    pub fn take(&mut self) -> String {
        self.caret = 0;
        std::mem::take(&mut self.text)
    }

    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.caret, s);
        self.caret += s.len();
    }

    fn prev_boundary(&self, at: usize) -> usize {
        self.text[..at].grapheme_indices(true).next_back().map(|(i, _)| i).unwrap_or(0)
    }
    fn next_boundary(&self, at: usize) -> usize {
        self.text[at..].graphemes(true).next().map(|g| at + g.len()).unwrap_or(at)
    }
    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }
    fn line_end(&self, at: usize) -> usize {
        self.text[at..].find('\n').map(|i| at + i).unwrap_or(self.text.len())
    }

    /// Start of the word left of `at` (readline meta-b): skip separators, then the word.
    fn word_left(&self, at: usize) -> usize {
        let before: Vec<(usize, char)> = self.text[..at].char_indices().collect();
        let mut i = before.len();
        while i > 0 && !is_word(before[i - 1].1) {
            i -= 1;
        }
        while i > 0 && is_word(before[i - 1].1) {
            i -= 1;
        }
        if i == before.len() { at } else { before[i].0 }
    }
    /// End of the word right of `at` (readline meta-f).
    fn word_right(&self, at: usize) -> usize {
        let mut pos = at;
        let mut chars = self.text[at..].char_indices().peekable();
        while let Some(&(_, c)) = chars.peek() {
            if is_word(c) {
                break;
            }
            pos = at + chars.next().map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
        }
        while let Some(&(_, c)) = chars.peek() {
            if !is_word(c) {
                break;
            }
            pos = at + chars.next().map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
        }
        pos
    }

    fn remove(&mut self, from: usize, to: usize) -> Edit {
        if from >= to {
            return Edit::Moved;
        }
        self.text.replace_range(from..to, "");
        self.caret = from;
        Edit::Changed
    }

    /// Ctrl+W: delete the run of non-space characters left of the caret.
    pub fn delete_unix_word(&mut self) -> Edit {
        let before = &self.text[..self.caret];
        let trimmed = before.trim_end_matches([' ', '\t']);
        let start = trimmed.rfind([' ', '\t', '\n']).map(|i| i + 1).unwrap_or(0);
        self.remove(start, self.caret)
    }

    /// Is the caret on the first / last line of the draft?
    pub fn on_first_line(&self) -> bool {
        !self.text[..self.caret].contains('\n')
    }
    pub fn on_last_line(&self) -> bool {
        !self.text[self.caret..].contains('\n')
    }

    /// Move the caret one line up or down, keeping its column where it can.
    pub fn move_vertical(&mut self, down: bool) -> bool {
        let start = self.line_start(self.caret);
        let col = width(&self.text[start..self.caret]);
        let target_start = if down {
            let end = self.line_end(self.caret);
            if end >= self.text.len() {
                return false;
            }
            end + 1
        } else {
            if start == 0 {
                return false;
            }
            self.line_start(start - 1)
        };
        let target_end = self.line_end(target_start);
        let mut pos = target_start;
        let mut w = 0;
        for (i, g) in self.text[target_start..target_end].grapheme_indices(true) {
            let gw = width(g);
            if w + gw > col {
                break;
            }
            w += gw;
            pos = target_start + i + g.len();
        }
        self.caret = pos;
        true
    }

    /// Apply an editing key. None: not an editing key (Enter, Tab, Up/Down, Esc, app chords).
    pub fn edit_key(&mut self, key: Key) -> Option<Edit> {
        let m = key.mods;
        let caret = self.caret;
        match key.code {
            KeyCode::Char(c) if m.ctrl && !m.alt => match c.to_ascii_lowercase() {
                'a' => self.caret = self.line_start(caret),
                'e' => self.caret = self.line_end(caret),
                'b' => self.caret = self.prev_boundary(caret),
                'f' => self.caret = self.next_boundary(caret),
                'w' => return Some(self.delete_unix_word()),
                'u' => {
                    let start = self.line_start(caret);
                    return Some(self.remove(start, caret));
                }
                'k' => {
                    let end = self.line_end(caret);
                    // At the end of a line Ctrl+K joins the next one, as readline does.
                    let end = if end == caret && end < self.text.len() { end + 1 } else { end };
                    return Some(self.remove(caret, end));
                }
                'h' => {
                    let from = self.prev_boundary(caret);
                    return Some(self.remove(from, caret));
                }
                _ => return None,
            },
            KeyCode::Char(c) if m.alt && !m.ctrl => match c {
                'b' => self.caret = self.word_left(caret),
                'f' => self.caret = self.word_right(caret),
                'd' => {
                    let end = self.word_right(caret);
                    return Some(self.remove(caret, end));
                }
                _ => return None,
            },
            KeyCode::Char(c) if !m.ctrl && !m.alt => {
                let mut buf = [0u8; 4];
                self.insert(c.encode_utf8(&mut buf));
                return Some(Edit::Changed);
            }
            KeyCode::Left if m.ctrl || m.alt => self.caret = self.word_left(caret),
            KeyCode::Right if m.ctrl || m.alt => self.caret = self.word_right(caret),
            KeyCode::Left => self.caret = self.prev_boundary(caret),
            KeyCode::Right => self.caret = self.next_boundary(caret),
            KeyCode::Home if m.ctrl => self.caret = 0,
            KeyCode::End if m.ctrl => self.caret = self.text.len(),
            KeyCode::Home => self.caret = self.line_start(caret),
            KeyCode::End => self.caret = self.line_end(caret),
            KeyCode::Backspace if m.alt || m.ctrl => {
                let from = self.word_left(caret);
                return Some(self.remove(from, caret));
            }
            KeyCode::Backspace => {
                let from = self.prev_boundary(caret);
                return Some(self.remove(from, caret));
            }
            KeyCode::Delete if m.alt || m.ctrl => {
                let end = self.word_right(caret);
                return Some(self.remove(caret, end));
            }
            KeyCode::Delete => {
                let end = self.next_boundary(caret);
                return Some(self.remove(caret, end));
            }
            _ => return None,
        }
        Some(Edit::Moved)
    }

    /// Delete the grapheme right of the caret (Ctrl+D on a draft).
    pub fn delete_forward(&mut self) -> Edit {
        let end = self.next_boundary(self.caret);
        self.remove(self.caret, end)
    }

    /// The draft laid out to `room` columns per row (rows break anywhere), and where the
    /// caret is: (row, column). A caret at the very end of a full row moves to the next row.
    pub fn layout(&self, room: usize) -> (Vec<String>, (usize, usize)) {
        let room = room.max(1);
        let mut rows: Vec<String> = Vec::new();
        let mut caret_pos = (0, 0);
        let mut offset = 0;
        for line in self.text.split('\n') {
            let mut row = String::new();
            let mut w = 0;
            for (i, g) in line.grapheme_indices(true) {
                let gw = width(g);
                if w + gw > room && w > 0 {
                    rows.push(std::mem::take(&mut row));
                    w = 0;
                }
                if offset + i == self.caret {
                    caret_pos = (rows.len(), w);
                }
                row.push_str(g);
                w += gw;
            }
            if offset + line.len() == self.caret {
                if w >= room {
                    rows.push(std::mem::take(&mut row));
                    w = 0;
                }
                caret_pos = (rows.len(), w);
            }
            rows.push(row);
            offset += line.len() + 1;
        }
        (rows, caret_pos)
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Input history in the shell-readline style: ↑ walks back through submitted lines, ↓ walks
/// forward and finally restores the draft that was there when ↑ was first pressed. Persisted
/// as JSON lines (each entry one JSON string), at most [`HISTORY_MAX`], no consecutive
/// duplicates. File errors are swallowed: a history that cannot be read or written must never
/// take the UI down.
#[derive(Debug, Default)]
pub struct InputHistory {
    entries: Vec<String>,
    file: Option<std::path::PathBuf>,
    index: Option<usize>,
    draft: String,
}

pub const HISTORY_MAX: usize = 500;

impl InputHistory {
    pub fn new(entries: Vec<String>) -> Self {
        let mut h = InputHistory { entries, ..Default::default() };
        h.trim();
        h
    }

    /// Load from `path` (missing or corrupt lines are skipped).
    pub fn load(path: &std::path::Path) -> Self {
        let mut h = InputHistory::new(read_entries(path).unwrap_or_default());
        h.file = Some(path.to_path_buf());
        h
    }

    fn trim(&mut self) {
        if self.entries.len() > HISTORY_MAX {
            let cut = self.entries.len() - HISTORY_MAX;
            self.entries.drain(..cut);
        }
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }
    pub fn browsing(&self) -> bool {
        self.index.is_some()
    }

    /// Store a submitted line: blank lines and a repeat of the last line are not stored.
    pub fn push(&mut self, text: &str) {
        self.reset();
        let t = text.trim();
        if t.is_empty() || self.entries.last().is_some_and(|l| l == t) {
            return;
        }
        self.entries.push(t.to_string());
        self.trim();
        if let Some(Err(e)) = self.file.as_deref().map(|path| add_entry(path, t)) {
            tracing::debug!("the input history was not written: {e}");
        }
    }

    /// ↑: the previous entry; the first press keeps `current` as the draft.
    pub fn up(&mut self, current: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        match self.index {
            None => {
                self.draft = current.to_string();
                self.index = Some(self.entries.len() - 1);
            }
            Some(0) => return None,
            Some(i) => self.index = Some(i - 1),
        }
        self.index.map(|i| self.entries[i].clone())
    }

    /// ↓: the next entry; past the newest, the saved draft.
    pub fn down(&mut self) -> Option<String> {
        let i = self.index? + 1;
        if i >= self.entries.len() {
            self.index = None;
            return Some(std::mem::take(&mut self.draft));
        }
        self.index = Some(i);
        Some(self.entries[i].clone())
    }

    /// Leave browsing: typing starts a fresh walk from the newest entry.
    pub fn reset(&mut self) {
        self.index = None;
        self.draft.clear();
    }
}

fn read_entries(path: &std::path::Path) -> std::io::Result<Vec<String>> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8_lossy(&data);
    Ok(text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect())
}

/// Add a line to the file. The other windows of this home add theirs to the same one.
fn add_entry(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let _lock = clite_core::FileLock::acquire(&path.with_file_name(format!(".{name}.lock")))?;
    let mut entries = read_entries(path)?;
    entries.push(text.to_string());
    let from = entries.len().saturating_sub(HISTORY_MAX);
    let mut out = String::new();
    for entry in &entries[from..] {
        out.push_str(&serde_json::to_string(entry)?);
        out.push('\n');
    }
    clite_core::io::atomic_write_private(path, out.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Mods;

    fn typed(s: &str) -> Composer {
        let mut c = Composer::new();
        c.set(s);
        c
    }

    #[test]
    fn insert_at_caret_and_move() {
        let mut c = typed("helo");
        c.edit_key(Key::plain(KeyCode::Left));
        c.edit_key(Key::ch('l'));
        assert_eq!(c.text(), "hello");
        c.edit_key(Key::ctrl('a'));
        assert_eq!(c.caret(), 0);
        c.edit_key(Key::ctrl('e'));
        assert_eq!(c.caret(), 5);
    }

    #[test]
    fn graphemes_are_never_cut() {
        let mut c = typed("a👨‍👩‍👧b");
        c.edit_key(Key::plain(KeyCode::Left));
        c.edit_key(Key::plain(KeyCode::Backspace));
        assert_eq!(c.text(), "ab");
    }

    #[test]
    fn word_editing() {
        let mut c = typed("git commit --amend");
        assert_eq!(c.edit_key(Key::ctrl('w')), Some(Edit::Changed));
        assert_eq!(c.text(), "git commit ");
        c.edit_key(Key::new(KeyCode::Backspace, Mods::ALT));
        assert_eq!(c.text(), "git ");
        c.edit_key(Key::ctrl('u'));
        assert_eq!(c.text(), "");
        let mut c = typed("one two");
        c.edit_key(Key::alt('b'));
        assert_eq!(c.caret(), 4);
        c.edit_key(Key::ctrl('k'));
        assert_eq!(c.text(), "one ");
    }

    #[test]
    fn multiline_vertical_moves() {
        let mut c = typed("first line\nsecond");
        assert!(!c.on_first_line());
        assert!(c.move_vertical(false));
        assert!(c.on_first_line());
        assert_eq!(&c.text()[..c.caret()], "first ");
        assert!(!c.move_vertical(false));
        assert!(c.move_vertical(true));
        assert_eq!(c.caret(), c.text().len());
    }

    #[test]
    fn home_end_work_per_line() {
        let mut c = typed("ab\ncd");
        c.edit_key(Key::plain(KeyCode::Home));
        assert_eq!(c.caret(), 3);
        c.edit_key(Key::new(KeyCode::Home, Mods::CTRL));
        assert_eq!(c.caret(), 0);
        c.edit_key(Key::plain(KeyCode::End));
        assert_eq!(c.caret(), 2);
    }

    #[test]
    fn ctrl_chords_the_app_owns_are_not_edits() {
        let mut c = typed("x");
        assert_eq!(c.edit_key(Key::ctrl('c')), None);
        assert_eq!(c.edit_key(Key::ctrl('d')), None);
        assert_eq!(c.edit_key(Key::plain(KeyCode::Enter)), None);
        assert_eq!(c.edit_key(Key::plain(KeyCode::Up)), None);
    }

    #[test]
    fn layout_wraps_and_places_the_caret() {
        let c = typed("abcdef\ngh");
        let (rows, caret) = c.layout(4);
        assert_eq!(rows, vec!["abcd", "ef", "gh"]);
        assert_eq!(caret, (2, 2));
        let mut c = typed("abcd");
        let (rows, caret) = c.layout(4);
        assert_eq!(rows, vec!["abcd", ""]);
        assert_eq!(caret, (1, 0));
        c.edit_key(Key::plain(KeyCode::Home));
        assert_eq!(c.layout(4).1, (0, 0));
    }

    #[test]
    fn history_walk_restores_the_draft() {
        let mut h = InputHistory::new(vec!["one".into(), "two".into()]);
        assert_eq!(h.up("draft").as_deref(), Some("two"));
        assert_eq!(h.up("two").as_deref(), Some("one"));
        assert_eq!(h.up("one"), None);
        assert_eq!(h.down().as_deref(), Some("two"));
        assert_eq!(h.down().as_deref(), Some("draft"));
        assert_eq!(h.down(), None);
    }

    #[test]
    fn history_skips_blanks_and_repeats_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tui_history");
        let mut h = InputHistory::load(&path);
        h.push("hello");
        h.push("hello");
        h.push("   ");
        h.push("multi\nline");
        assert_eq!(h.entries(), &["hello".to_string(), "multi\nline".to_string()]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "one JSON string per line: {text}");
        let again = InputHistory::load(&path);
        assert_eq!(again.entries(), h.entries());
    }

    #[test]
    fn history_is_capped() {
        let mut h = InputHistory::new((0..HISTORY_MAX + 20).map(|i| i.to_string()).collect());
        assert_eq!(h.entries().len(), HISTORY_MAX);
        h.push("new");
        assert_eq!(h.entries().len(), HISTORY_MAX);
        assert_eq!(h.entries().last().map(String::as_str), Some("new"));
    }

    #[test]
    fn two_windows_keep_each_others_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let (mut one, mut two) = (InputHistory::load(&path), InputHistory::load(&path));
        one.push("from one");
        two.push("from two");
        one.push("one again");
        assert_eq!(InputHistory::load(&path).entries(), ["from one", "from two", "one again"]);
        // Each window walks through its own lines only.
        assert_eq!(one.entries(), ["from one", "one again"]);
    }

    #[test]
    fn corrupt_history_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h");
        std::fs::write(&path, "\"ok\"\nnot json\n42\n\"fine\"\n").unwrap();
        assert_eq!(InputHistory::load(&path).entries(), &["ok".to_string(), "fine".to_string()]);
    }
}
