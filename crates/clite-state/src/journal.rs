//! Durable session journal: an append-only log beside the SQLite store.
//!
//! The state database runs in WAL mode with `synchronous=NORMAL`, which is crash safe for
//! the process but can lose the last commits when the machine itself goes down. The journal
//! closes that gap: every write the agent makes to a session (new session, appended turns, a
//! rewritten transcript, title / model / flags) is first written here as one line and, when
//! `fsync` is on, flushed to disk before the database sees it. After a crash the journal is
//! replayed into the database with [`restore_into`].
//!
//! Layout: one file per session, `<home>/journal/<session id>.jsonl` (directory `0700`,
//! files `0600`). Each line is `<crc32 as 8 hex digits> <json record>`; the checksum covers
//! the JSON bytes exactly. A line cut short by a crash (no trailing newline) is a torn tail:
//! the reader ignores it and the next write cuts it off. A whole line with a bad checksum is
//! corruption: the reader stops there and reports it.
//!
//! Deleting a session deletes its journal. Files older than `journal.keep_days` are pruned.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use clite_core::{FileLock, Message};

use crate::SessionDb;

/// Record format version.
pub const VERSION: u32 = 1;
const EXT: &str = "jsonl";

/// One thing that happened to a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Event {
    Session { source: String, model: String, parent_id: Option<String> },
    Append { messages: Vec<Message> },
    Replace { messages: Vec<Message> },
    Title { title: String },
    Model { model: String },
    Hidden { hidden: bool },
    Pinned { pinned: bool },
    Archived { archived: bool },
}

/// One journal line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub v: u32,
    /// Position in this session's journal, from 1.
    pub seq: u64,
    /// Unix seconds.
    pub ts: f64,
    pub session: String,
    pub event: Event,
}

/// Where reading stopped early, if it did.
#[derive(Debug, Clone, PartialEq)]
pub enum Damage {
    /// The last line was cut short by a crash; harmless, it was never acknowledged.
    TornTail { line: usize },
    /// A complete line failed its checksum or did not parse; nothing after it was read.
    Corrupt { line: usize, reason: String },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadOutcome {
    pub records: Vec<Record>,
    pub damage: Option<Damage>,
}

/// A session rebuilt from its journal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Replayed {
    pub session: String,
    pub source: String,
    pub model: String,
    pub parent_id: Option<String>,
    pub title: Option<String>,
    pub hidden: Option<bool>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    /// The active transcript.
    pub messages: Vec<Message>,
    pub records: usize,
    pub damage: Option<Damage>,
}

/// What [`restore_into`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Restored {
    /// The session was missing from the database and was rebuilt.
    Created { messages: usize },
    /// The database lagged behind the journal; the missing messages were written.
    Updated { messages: usize },
    /// The database already matches.
    Unchanged,
    /// The database holds messages the journal does not; left alone (use `force`).
    Diverged,
    /// The journal holds no session record and nothing to restore.
    Empty,
}

/// The journal of every session under one directory.
pub struct Journal {
    dir: PathBuf,
    fsync: bool,
    /// Where this process left each journal it wrote to.
    ends: Mutex<HashMap<String, End>>,
}

/// The right to change the files: one writer at a time in this process and, by the lock file,
/// across processes. Always taken as one, so that no two threads hold a half each.
struct Writing<'a> {
    ends: MutexGuard<'a, HashMap<String, End>>,
    /// `None` on a filesystem without locks: the journal still works for the one process there.
    _lock: Option<FileLock>,
}

/// The end of a journal after our last write.
#[derive(Clone, Copy)]
struct End {
    /// Sequence number of the last record.
    seq: u64,
    /// Length of the file.
    len: u64,
}

impl Journal {
    pub fn open(dir: &Path, fsync: bool) -> Result<Journal> {
        create_private_dir(dir)?;
        Ok(Journal { dir: dir.to_path_buf(), fsync, ends: Mutex::new(HashMap::new()) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, session: &str) -> Result<PathBuf> {
        check_id(session)?;
        Ok(self.dir.join(format!("{session}.{EXT}")))
    }

    fn writing(&self) -> Writing<'_> {
        let ends = self.ends.lock().unwrap_or_else(|p| p.into_inner());
        Writing { ends, _lock: FileLock::acquire(&self.dir.join(".lock")).ok() }
    }

    /// Append one event, durably when `fsync` is on. Returns its sequence number.
    pub fn record(&self, session: &str, event: Event) -> Result<u64> {
        let path = self.path_for(session)?;
        let mut writing = self.writing();
        let mut file = open_append(&path)?;
        let len = file.metadata()?.len();
        let last = match writing.ends.remove(session) {
            Some(end) if end.len == len => end.seq,
            // The first write from this process, or not the file we left: another process wrote
            // to it, or our last write failed halfway. Cut a torn tail off and find the last seq.
            _ => {
                cut_torn_tail(&mut file)?;
                read_file(&path)?.records.last().map(|r| r.seq).unwrap_or(0)
            }
        };
        let seq = last + 1;
        let rec = Record { v: VERSION, seq, ts: now_secs(), session: session.to_string(), event };
        let json = serde_json::to_string(&rec)?;
        let line = format!("{:08x} {json}\n", crc32(json.as_bytes()));
        file.write_all(line.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
        if self.fsync {
            file.sync_data().with_context(|| format!("syncing {}", path.display()))?;
        }
        writing.ends.insert(session.to_string(), End { seq, len: file.metadata()?.len() });
        Ok(seq)
    }

    pub fn read(&self, session: &str) -> Result<ReadOutcome> {
        let path = self.path_for(session)?;
        if !path.exists() {
            return Ok(ReadOutcome::default());
        }
        read_file(&path)
    }

    pub fn replay(&self, session: &str) -> Result<Replayed> {
        let outcome = self.read(session)?;
        Ok(fold(session, outcome))
    }

    /// Session ids with a journal, sorted.
    pub fn sessions(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return Ok(out) };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some(EXT) {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && check_id(stem).is_ok()
            {
                out.push(stem.to_string());
            }
        }
        out.sort();
        Ok(out)
    }

    /// Remove a session's journal. True when there was one.
    pub fn remove(&self, session: &str) -> Result<bool> {
        self.remove_file(&mut self.writing(), session)
    }

    fn remove_file(&self, writing: &mut Writing<'_>, session: &str) -> Result<bool> {
        let path = self.path_for(session)?;
        writing.ends.remove(session);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }

    /// Remove journals not written to for more than `keep_days`. Returns how many went.
    /// `keep_days <= 0` keeps everything.
    pub fn prune(&self, keep_days: f64) -> usize {
        if keep_days <= 0.0 {
            return 0;
        }
        let cutoff = std::time::Duration::from_secs_f64(keep_days * 86_400.0);
        let now = std::time::SystemTime::now();
        let mut removed = 0;
        // No write between the look at a journal's age and its end.
        let mut writing = self.writing();
        for id in self.sessions().unwrap_or_default() {
            let Ok(path) = self.path_for(&id) else { continue };
            let old = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age > cutoff);
            if old && self.remove_file(&mut writing, &id).unwrap_or(false) {
                removed += 1;
            }
        }
        removed
    }
}

/// Fold records into the session they describe.
pub fn fold(session: &str, outcome: ReadOutcome) -> Replayed {
    let mut out = Replayed { session: session.to_string(), ..Default::default() };
    out.records = outcome.records.len();
    out.damage = outcome.damage;
    for rec in outcome.records {
        match rec.event {
            Event::Session { source, model, parent_id } => {
                if out.source.is_empty() && out.model.is_empty() {
                    out.source = source;
                    out.model = model;
                    out.parent_id = parent_id;
                }
            }
            Event::Append { messages } => out.messages.extend(messages),
            Event::Replace { messages } => out.messages = messages,
            Event::Title { title } => out.title = Some(title),
            Event::Model { model } => out.model = model,
            Event::Hidden { hidden } => out.hidden = Some(hidden),
            Event::Pinned { pinned } => out.pinned = Some(pinned),
            Event::Archived { archived } => out.archived = Some(archived),
        }
    }
    out
}

/// Write what the journal knows about `session` into the database.
///
/// Only fills gaps: when the database already holds the session, its transcript must be a
/// prefix of the journal's (the database lagged behind) or nothing is changed, unless `force`
/// is set. `replace_messages` keeps replaced rows searchable, so even a forced restore loses
/// nothing from the database.
pub fn restore_into(db: &SessionDb, journal: &Journal, session: &str, force: bool) -> Result<Restored> {
    let r = journal.replay(session)?;
    if r.records == 0 {
        return Ok(Restored::Empty);
    }
    let existed = db.session_exists(session)?;
    if !existed {
        let source = if r.source.is_empty() { "journal" } else { r.source.as_str() };
        db.create_session(session, source, &r.model, r.parent_id.as_deref())?;
    }
    let current = if existed { db.load_messages(session)? } else { Vec::new() };
    let outcome = if current == r.messages {
        Restored::Unchanged
    } else if current.len() < r.messages.len() && r.messages[..current.len()] == current[..] {
        db.append_messages(session, &r.messages[current.len()..])?;
        if existed {
            Restored::Updated { messages: r.messages.len() - current.len() }
        } else {
            Restored::Created { messages: r.messages.len() }
        }
    } else if force {
        db.replace_messages(session, &r.messages)?;
        Restored::Updated { messages: r.messages.len() }
    } else {
        return Ok(Restored::Diverged);
    };
    if !existed || force || outcome != Restored::Unchanged {
        if let Some(title) = &r.title {
            db.set_title(session, title)?;
        }
        if existed && !r.model.is_empty() {
            db.set_model(session, &r.model)?;
        }
        if let Some(h) = r.hidden {
            db.set_hidden(session, h)?;
        }
        if let Some(p) = r.pinned {
            db.set_pinned(session, p)?;
        }
        if let Some(a) = r.archived {
            db.set_archived(session, a)?;
        }
    }
    if !existed && matches!(outcome, Restored::Unchanged) {
        return Ok(Restored::Created { messages: 0 });
    }
    Ok(outcome)
}

// ── files ────────────────────────────────────────────────────────────────────────────────

fn read_file(path: &Path) -> Result<ReadOutcome> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .with_context(|| format!("reading {}", path.display()))?;
    let mut out = ReadOutcome::default();
    let mut rest: &[u8] = &bytes;
    let mut line_no = 0;
    while !rest.is_empty() {
        line_no += 1;
        let Some(end) = rest.iter().position(|b| *b == b'\n') else {
            out.damage = Some(Damage::TornTail { line: line_no });
            break;
        };
        let line = &rest[..end];
        rest = &rest[end + 1..];
        match parse_line(line) {
            Ok(rec) => out.records.push(rec),
            Err(reason) => {
                out.damage = Some(Damage::Corrupt { line: line_no, reason });
                break;
            }
        }
    }
    Ok(out)
}

fn parse_line(line: &[u8]) -> std::result::Result<Record, String> {
    if line.len() < 10 || line[8] != b' ' {
        return Err("malformed line".into());
    }
    let crc_text = std::str::from_utf8(&line[..8]).map_err(|_| "malformed checksum".to_string())?;
    let want = u32::from_str_radix(crc_text, 16).map_err(|_| "malformed checksum".to_string())?;
    let json = &line[9..];
    if crc32(json) != want {
        return Err("checksum mismatch".into());
    }
    let rec: Record = serde_json::from_slice(json).map_err(|e| format!("bad record: {e}"))?;
    if rec.v > VERSION {
        return Err(format!("record version {} is newer than {VERSION}", rec.v));
    }
    Ok(rec)
}

/// Drop anything after the last newline: a write the crash cut short.
fn cut_torn_tail(file: &mut File) -> Result<()> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(len - 1))?;
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    // Find the last newline, scanning back in blocks.
    let mut pos = len;
    let mut keep = 0;
    let mut buf = vec![0u8; 8192];
    while pos > 0 {
        let start = pos.saturating_sub(buf.len() as u64);
        let n = (pos - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..n])?;
        if let Some(i) = buf[..n].iter().rposition(|b| *b == b'\n') {
            keep = start + i as u64 + 1;
            break;
        }
        pos = start;
    }
    file.set_len(keep)?;
    file.sync_data()?;
    Ok(())
}

fn open_append(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).with_context(|| format!("opening {}", path.display()))
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn check_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 200
        && !id.starts_with('.')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !ok {
        bail!("not a journal session id: {id:?}");
    }
    Ok(())
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// CRC-32 (IEEE 802.3), the checksum zlib and gzip use.
pub fn crc32(bytes: &[u8]) -> u32 {
    static TABLE: once_cell::sync::Lazy<[u32; 256]> = once_cell::sync::Lazy::new(|| {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *slot = c;
        }
        table
    });
    let mut crc = !0u32;
    for b in bytes {
        crc = TABLE[((crc ^ *b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
