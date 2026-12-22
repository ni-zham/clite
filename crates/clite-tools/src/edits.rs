//! Changing files on this machine or on a remote host: what `write_file` and `patch` share.
//!
//! The edits of one machine go one after the other, each from its read to its write: subagents
//! work in parallel, and of two edits of one file at the same time the first would be lost. An
//! edit that has begun runs to its end even when the turn is stopped, and a patch is worked out
//! in memory before anything is written, so that either all of its files change or none does.

use std::path::Path;

use clite_core::{NamedLocks, ToolContext};
use serde_json::{Value, json};

use crate::checkpoints::{self, Before};
use crate::guard;
use crate::patching::{PatchHunk, apply_replacement, find_tolerant_match};
use crate::util::{self, error, error_with};

/// A larger file is not patched: it would be held in memory several times over.
const MAX_PATCH_BYTES: u64 = 32_000_000;
const DIFF_MAX_CHARS: usize = 8000;

/// The edits under way, by machine.
static EDITS: NamedLocks<tokio::sync::Mutex<()>> = NamedLocks::new();

/// Where files are. Everything here blocks.
pub(crate) trait Files: Send + Sync {
    /// The machine's name; empty for this one.
    fn machine(&self) -> &str;
    /// The file at `path` as it is now. One larger than `limit` comes without its content.
    fn look(&self, path: &Path, limit: u64) -> Result<Before, String>;
    /// Create the file or replace its content. Missing directories are made.
    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), String>;
    /// Remove the file. One that is already gone is no error, a directory is.
    fn remove(&self, path: &Path) -> Result<(), String>;
}

/// This machine.
pub(crate) struct Here;

impl Files for Here {
    fn machine(&self) -> &str {
        ""
    }

    fn look(&self, path: &Path, limit: u64) -> Result<Before, String> {
        let bytes = match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => return Err(e.to_string()),
            Ok(m) if m.is_dir() => return Err("it is a directory".into()),
            Ok(m) if !m.is_file() => return Err("it is not a regular file".into()),
            Ok(m) if m.len() > limit => Err(too_large(m.len(), limit)),
            Ok(_) => std::fs::read(path).map(Some).map_err(|e| e.to_string()),
        };
        Ok(Before { path: path.to_path_buf(), bytes, remote: None })
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        clite_core::io::atomic_write(path, bytes).map_err(|e| e.to_string())
    }

    fn remove(&self, path: &Path) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}

pub(crate) fn too_large(size: u64, limit: u64) -> String {
    format!("it has {size} bytes, more than the {limit} that are kept in memory")
}

/// Run `change` on `files` once the edits before it are done, off the async threads.
pub(crate) async fn edit(
    files: impl Files + 'static,
    ctx: &ToolContext,
    change: impl FnOnce(&dyn Files, &ToolContext) -> String + Send + 'static,
) -> String {
    let turn = EDITS.of(files.machine()).lock_owned().await;
    let ctx = ctx.clone();
    let done = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        change(&files, &ctx)
    });
    done.await.unwrap_or_else(|e| error(format!("the edit did not end properly: {e}")))
}

/// A file as it was, and as it is to be (`None`: no file).
struct Edit {
    before: Before,
    after: Option<Vec<u8>>,
}

/// Write every change or none: when one fails, those before it are put back. Says whether the
/// previous state of all files is kept for `/rollback`.
fn commit(files: &dyn Files, edits: Vec<Edit>, ctx: &ToolContext) -> Result<bool, String> {
    let put = |path: &Path, content: Option<&[u8]>| match content {
        Some(bytes) => {
            files.write(path, bytes).map_err(|e| format!("could not write {}: {e}", path.display()))
        }
        None => files.remove(path).map_err(|e| format!("could not delete {}: {e}", path.display())),
    };
    for (n, edit) in edits.iter().enumerate() {
        let Err(mut message) = put(&edit.before.path, edit.after.as_deref()) else { continue };
        for done in edits[..n].iter().rev() {
            let back = match &done.before.bytes {
                Ok(content) => put(&done.before.path, content.as_deref()),
                Err(unread) => Err(format!("{}: {unread}", done.before.path.display())),
            };
            if let Err(e) = back {
                message.push_str(&format!("; an earlier change of this patch stays: {e}"));
            }
        }
        return Err(message);
    }
    let mut kept = true;
    for edit in edits {
        kept &= checkpoints::record(ctx, edit.before, edit.after.is_none());
    }
    Ok(kept)
}

/// The text of a file that is to be edited. Other bytes than UTF-8 would not survive it.
fn text<'a>(bytes: &'a [u8], path: &Path) -> Result<&'a str, String> {
    std::str::from_utf8(bytes).map_err(|_| {
        format!(
            "{} is not UTF-8 text: patch would damage the rest of it. Change it with a command instead.",
            path.display()
        )
    })
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn diff(old: &str, new: &str, path: &Path) -> String {
    let diff = util::unified_diff(old, new, &file_name(path));
    guard::redact(util::take_chars(&diff, DIFF_MAX_CHARS))
}

pub(crate) fn write_file(files: &dyn Files, path: &Path, content: &str, ctx: &ToolContext) -> String {
    let before = match files.look(path, checkpoints::MAX_FILE_BYTES) {
        Ok(before) => before,
        Err(e) => return error(format!("could not write {}: {e}", path.display())),
    };
    let created = !before.existed();
    let edit = Edit { before, after: Some(content.as_bytes().to_vec()) };
    match commit(files, vec![edit], ctx) {
        Ok(kept) => json!({
            "path": path.to_string_lossy(),
            "bytes_written": content.len(),
            "created": created,
            "checkpointed": kept,
        })
        .to_string(),
        Err(message) => error(message),
    }
}

pub(crate) fn replace(
    files: &dyn Files,
    path: &Path,
    old: &str,
    new: &str,
    replace_all: bool,
    ctx: &ToolContext,
) -> String {
    let shown = path.to_string_lossy();
    let unread = |e: &String| error(format!("could not read {shown}: {e}"));
    let before = match files.look(path, MAX_PATCH_BYTES) {
        Ok(before) => before,
        Err(e) => return unread(&e),
    };
    let content = match &before.bytes {
        Ok(Some(bytes)) => match text(bytes, path) {
            Ok(content) => content,
            Err(message) => return error(message),
        },
        Ok(None) => return error(format!("File not found: {shown}")),
        Err(e) => return unread(e),
    };
    let (updated, replaced, level) = match replace_text(content, old, new, replace_all, &shown) {
        Ok(v) => v,
        Err(message) => return message,
    };
    let answer = json!({
        "path": shown,
        "replacements": replaced,
        "match_level": level,
        "diff": diff(content, &updated, path),
    });
    match commit(files, vec![Edit { before, after: Some(updated.into_bytes()) }], ctx) {
        Ok(_) => answer.to_string(),
        Err(message) => error(message),
    }
}

/// Replace `old` with `new` in `content` as replace mode does: exactly once, every occurrence
/// with `replace_all`, else through the tolerant match chain. `Err` holds the tool's error.
fn replace_text(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    shown: &str,
) -> Result<(String, usize, &'static str), String> {
    let count = content.matches(old).count();
    if count == 1 {
        return Ok((content.replacen(old, new, 1), 1, "exact"));
    }
    if count > 1 {
        if !replace_all {
            return Err(error_with(
                format!(
                    "old_string matches {count} places. Add surrounding lines to make it unique, or set replace_all=true."
                ),
                json!({"path": shown, "matches": count}),
            ));
        }
        return Ok((content.replace(old, new), count, "exact"));
    }
    let m = find_tolerant_match(content, old);
    let Some(span) = m.span.filter(|_| m.found) else {
        let reason = if m.matches == 0 {
            "was not found".to_string()
        } else {
            format!("matches {} places", m.matches)
        };
        return Err(error_with(
            format!(
                "old_string {reason}. Read the file again and copy the text exactly, including indentation."
            ),
            json!({"path": shown, "matches": m.matches}),
        ));
    };
    Ok((apply_replacement(content, span, new), 1, m.level))
}

/// Apply a parsed V4A patch: all of its blocks or none.
pub(crate) fn patch(
    files: &dyn Files,
    blocks: &[(PatchHunk, std::path::PathBuf)],
    ctx: &ToolContext,
) -> String {
    let failed = |message: String| error_with(message, json!({"rolled_back": true}));
    let mut edits: Vec<Edit> = Vec::new();
    let mut changes = Vec::new();
    for (block, path) in blocks {
        let at = match edits.iter().position(|e| &e.before.path == path) {
            Some(at) => at,
            None => {
                let before = files.look(path, MAX_PATCH_BYTES);
                let (before, after) = match before.and_then(|b| Ok((b.bytes.clone()?, b))) {
                    Ok((bytes, before)) => (before, bytes),
                    Err(e) => return failed(format!("could not read {}: {e}", path.display())),
                };
                edits.push(Edit { before, after });
                edits.len() - 1
            }
        };
        match apply_block(block, path, &mut edits[at].after) {
            Ok(change) => changes.extend(change),
            Err(message) => return failed(message),
        }
    }
    // One block can undo another.
    edits.retain(|e| e.before.bytes.as_ref().ok() != Some(&e.after));
    match commit(files, edits, ctx) {
        Ok(_) => {
            let count = changes.len();
            json!({"files": changes, "count": count}).to_string()
        }
        Err(message) => failed(message),
    }
}

/// What one block of a patch makes of the file, which is `now` (`None`: there is none), and
/// what the answer says about it; nothing when there was nothing to delete.
fn apply_block(block: &PatchHunk, path: &Path, now: &mut Option<Vec<u8>>) -> Result<Option<Value>, String> {
    let shown = path.display();
    let change = |created: bool, old: &str, new: &str| {
        Some(json!({"path": path.to_string_lossy(), "created": created, "diff": diff(old, new, path)}))
    };
    match block.op.as_str() {
        "add" => {
            let mut content = block.added.join("\n");
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            let change = change(now.is_none(), "", &content);
            *now = Some(content.into_bytes());
            Ok(change)
        }
        "delete" => Ok(now.take().and_then(|old| change(false, &String::from_utf8_lossy(&old), ""))),
        _ => {
            let Some(bytes) = now.as_deref() else { return Err(format!("file not found: {shown}")) };
            let content = text(bytes, path)?;
            if block.removed.is_empty() {
                return Err(format!(
                    "update hunk for {shown} has no removed lines; use *** Add File to create content"
                ));
            }
            let old = format!("{}\n", block.removed.join("\n"));
            let new =
                if block.added.is_empty() { String::new() } else { format!("{}\n", block.added.join("\n")) };
            let m = find_tolerant_match(content, &old);
            let Some(span) = m.span.filter(|_| m.found) else {
                let reason =
                    if m.matches == 0 { "not found".to_string() } else { format!("{} matches", m.matches) };
                return Err(format!("old_string {reason} in {shown}"));
            };
            let updated = apply_replacement(content, span, &new);
            let change = change(false, content, &updated);
            *now = Some(updated.into_bytes());
            Ok(change)
        }
    }
}
