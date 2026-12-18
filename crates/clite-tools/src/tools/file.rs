//! File tools: `read_file`, `write_file`, `patch` (port of `builtin/file_tools.py`).
//! `search_files` lives in `tools::search`.
//!
//! Relative paths resolve against the task's working directory, so they follow `cd` in the
//! terminal. Reads go through `gate::check_file_read`, writes through `gate::check_file_write`.

use std::io::Read;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use clite_core::{Tool, ToolContext};
use serde_json::{Value, json};

use crate::checkpoints;
use crate::env::resolve_path;
use crate::guard;
use crate::patching::{PatchHunk, apply_replacement, find_tolerant_match, parse_v4a_patch};
use crate::tools::remote_files;
use crate::util::{self, arg_bool, arg_int, arg_nonempty, error, error_with};

pub const DEFAULT_READ_LIMIT: i64 = 500;
pub const MAX_LINE_CHARS: usize = 2000;
/// A bigger file is read from its first slice only.
pub const MAX_READ_BYTES: u64 = 8_000_000;
const REDACTION_NOTE: &str =
    "Credentials in this text were replaced with [REDACTED]. Do not copy that marker into a patch or a file.";
pub(crate) const DIFF_MAX_CHARS: usize = 8000;

/// What a file read returns: the bytes decoded as UTF-8 (lossy), the file's size in bytes,
/// and whether a NUL byte appeared in the first 4 KiB.
pub(crate) struct FileRead {
    pub content: String,
    pub size: u64,
    pub binary: bool,
}

/// Read up to `max_bytes` without blocking on a file that never delivers data.
pub(crate) fn read_text(path: &Path, max_bytes: Option<u64>) -> std::io::Result<FileRead> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let size = file.metadata()?.len();
    let mut raw = Vec::new();
    match max_bytes {
        Some(max) => {
            file.take(max).read_to_end(&mut raw)?;
        }
        None => {
            let mut f = file;
            f.read_to_end(&mut raw)?;
        }
    }
    let binary = raw[..raw.len().min(4096)].contains(&0);
    Ok(FileRead { content: String::from_utf8_lossy(&raw).into_owned(), size, binary })
}

pub(crate) fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn similar_names(path: &Path) -> Vec<String> {
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let Ok(entries) = std::fs::read_dir(&parent) else { return Vec::new() };
    let siblings: Vec<String> =
        entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    util::close_matches(&name, &siblings, 3, 0.6).into_iter().map(|m| display(&parent.join(m))).collect()
}

// ── read_file ────────────────────────────────────────────────────────────────────────────

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn toolset(&self) -> &str {
        "file"
    }
    fn description(&self) -> &str {
        "Read a text file with line numbers (`LINE|content`). Large files are paged: pass offset \
         (1-based first line) and limit. The result says how many lines the file has and where to \
         continue. Use this instead of cat/head/tail. To look at a search_files hit, read the \
         lines around it (offset a few lines above the hit, limit about 60) rather than the whole file."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, absolute or relative to the working directory."},
                "offset": {"type": "integer", "description": "First line to return, 1-based (default 1)."},
                "limit": {"type": "integer", "description": format!("Maximum lines to return (default {DEFAULT_READ_LIMIT}).")},
            },
            "required": ["path"],
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let Some(raw) = arg_nonempty(&args, "path") else { return error("path is required") };
        match remote_files::ssh_files(ctx) {
            Err(message) => return error(message),
            Ok(Some(environment)) => return remote_files::read_file(&environment, &raw, &args, ctx).await,
            Ok(None) => {}
        }
        let path = resolve_path(ctx, &raw);
        if let Err(message) = crate::environments::confine(ctx, &path) {
            return error(message);
        }
        let shown = display(&path);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                return error_with(
                    format!("File not found: {shown}"),
                    json!({"suggestions": similar_names(&path)}),
                );
            }
        };
        if meta.is_dir() {
            return error(format!("{shown} is a directory. Use search_files(target='files') to list it."));
        }
        if !meta.is_file() {
            return error(format!(
                "{shown} is not a regular file (a device, pipe or socket) and cannot be read."
            ));
        }
        if let Err(reason) = guard::check_file_read(&path, ctx) {
            return error(guard::refusal("read", &path, &reason));
        }
        let (Ok(offset), Ok(limit)) = (arg_int(&args, "offset"), arg_int(&args, "limit")) else {
            return error("offset and limit must be integers");
        };
        let offset = offset.unwrap_or(1).max(1) as usize;
        let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).max(1) as usize;
        let p = path.clone();
        let read = match tokio::task::spawn_blocking(move || read_text(&p, Some(MAX_READ_BYTES))).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return error(format!("could not read {shown}: {e}")),
            Err(e) => return error(format!("could not read {shown}: {e}")),
        };
        if read.binary {
            return error(format!(
                "{shown} looks like a binary file ({} bytes) and cannot be read as text.",
                read.size
            ));
        }
        render_read(&shown, &read.content, offset, limit, ctx)
    }
}

/// The `LINE|content` page of a read (shared by the local and remote reads).
pub(crate) fn render_read(shown: &str, text: &str, offset: usize, limit: usize, ctx: &ToolContext) -> String {
    let lines = util::splitlines(text);
    let budget = ctx.config.get_u64("file_read_max_chars").filter(|b| *b > 0).unwrap_or(100_000) as usize;
    let mut selected: Vec<String> = Vec::new();
    let mut used = 0usize;
    for (index, line) in lines.iter().enumerate().skip(offset - 1).take(limit) {
        let number = index + 1;
        let len = util::char_len(line);
        let rendered = if len > MAX_LINE_CHARS {
            format!("{number}|{} [line truncated, {len} chars]", util::take_chars(line, MAX_LINE_CHARS))
        } else {
            format!("{number}|{line}")
        };
        let rlen = util::char_len(&rendered);
        if used + rlen > budget && !selected.is_empty() {
            break;
        }
        selected.push(rendered);
        used += rlen + 1;
    }
    let last = offset + selected.len() - 1;
    let joined = selected.join("\n");
    let content = guard::redact(&joined);
    let mut payload = json!({"content": content, "path": shown, "total_lines": lines.len()});
    if content != joined {
        payload["note"] = json!(REDACTION_NOTE);
    }
    if last < lines.len() {
        payload["truncated"] = json!(true);
        payload["next_offset"] = json!(last + 1);
        payload["hint"] = json!(format!(
            "Showing lines {offset}-{last} of {}. Continue with offset={}.",
            lines.len(),
            last + 1
        ));
    }
    payload.to_string()
}

// ── write_file ───────────────────────────────────────────────────────────────────────────

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn toolset(&self) -> &str {
        "file"
    }
    fn description(&self) -> &str {
        "Create a file or replace its whole content. Parent directories are created. To change part \
         of an existing file use patch instead: it is cheaper and cannot drop the rest of the file."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, absolute or relative to the working directory."},
                "content": {"type": "string", "description": "The complete new content of the file."},
            },
            "required": ["path", "content"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let Some(raw) = arg_nonempty(&args, "path") else { return error("path is required") };
        let Some(Value::String(content)) = args.get("content") else {
            return error("content is required and must be a string");
        };
        match remote_files::ssh_files(ctx) {
            Err(message) => return error(message),
            Ok(Some(environment)) => return remote_files::write_file(&environment, &raw, content, ctx).await,
            Ok(None) => {}
        }
        let path = resolve_path(ctx, &raw);
        if let Err(message) = crate::environments::confine(ctx, &path) {
            return error(message);
        }
        let shown = display(&path);
        let decision = guard::check_file_write(&path, ctx).await;
        if !decision.approved {
            return error(guard::refusal("write", &path, &decision.reason));
        }
        let before = checkpoints::capture(&path);
        let existed = before.existed;
        if let Err(e) = clite_core::io::atomic_write(&path, content.as_bytes()) {
            return error(format!("could not write {shown}: {e}"));
        }
        let checkpointed = checkpoints::record(ctx, before, false);
        json!({"path": shown, "bytes_written": content.len(), "created": !existed, "checkpointed": checkpointed})
            .to_string()
    }
}

// ── patch ────────────────────────────────────────────────────────────────────────────────

pub struct PatchTool;

#[async_trait]
impl Tool for PatchTool {
    fn name(&self) -> &str {
        "patch"
    }
    fn toolset(&self) -> &str {
        "file"
    }
    fn description(&self) -> &str {
        "Replace text in a file, or apply a multi-file V4A patch. In replace mode \
         (default), old_string must match exactly once (include enough surrounding lines \
         to make it unique) unless replace_all is true; a tolerant match chain (trailing \
         whitespace, indentation, smart quotes, blank lines) is tried when the exact text \
         is absent, each rung only accepted when the match is unique. In patch mode, the \
         patch argument holds V4A text (*** Update/Add/Delete File) touching several files, \
         applied atomically: all or nothing. Returns a diff of the change. Read the file \
         first so old_string is copied from its real content."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to edit (replace mode)."},
                "old_string": {"type": "string", "description": "Exact text to find (replace mode)."},
                "new_string": {"type": "string", "description": "Replacement text. Empty string deletes (replace mode)."},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false, replace mode)."},
                "mode": {
                    "type": "string",
                    "enum": ["replace", "patch"],
                    "description": "'replace' (default) edits one file with old_string/new_string. 'patch' applies the V4A text in the `patch` argument across several files atomically.",
                },
                "patch": {
                    "type": "string",
                    "description": "V4A patch text (patch mode only): *** Update/Add/Delete File headers, each followed by @@ context @@, - removed lines, + added lines, and ' ' context lines.",
                },
            },
            "required": ["path", "old_string", "new_string"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let mode = arg_nonempty(&args, "mode").unwrap_or_else(|| "replace".into());
        if mode == "patch" {
            return patch_mode(&args, ctx).await;
        }
        if mode != "replace" {
            return error(format!(
                "mode must be 'replace' or 'patch', got {}",
                crate::patching::py_repr(&mode)
            ));
        }
        let Some(raw) = arg_nonempty(&args, "path") else { return error("path is required") };
        let old = match args.get("old_string") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => return error("old_string is required and must not be empty"),
        };
        let Some(Value::String(new)) = args.get("new_string") else { return error("new_string is required") };
        if &old == new {
            return error("old_string and new_string are identical; nothing to change");
        }
        match remote_files::ssh_files(ctx) {
            Err(message) => return error(message),
            Ok(Some(environment)) => {
                let replace_all = arg_bool(&args, "replace_all");
                return remote_files::replace(&environment, &raw, &old, new, replace_all, ctx).await;
            }
            Ok(None) => {}
        }
        let path = resolve_path(ctx, &raw);
        if let Err(message) = crate::environments::confine(ctx, &path) {
            return error(message);
        }
        let shown = display(&path);
        let decision = guard::check_file_write(&path, ctx).await;
        if !decision.approved {
            return error(guard::refusal("edit", &path, &decision.reason));
        }
        if !path.is_file() {
            return error(format!("File not found: {shown}"));
        }
        let content = match read_text(&path, None) {
            Ok(r) => r.content,
            Err(e) => return error(format!("could not read {shown}: {e}")),
        };
        let (updated, replaced, level) =
            match replace_text(&content, &old, new, arg_bool(&args, "replace_all"), &shown) {
                Ok(v) => v,
                Err(message) => return message,
            };
        let before = checkpoints::capture(&path);
        if let Err(e) = clite_core::io::atomic_write(&path, updated.as_bytes()) {
            return error(format!("could not write {shown}: {e}"));
        }
        checkpoints::record(ctx, before, false);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let diff = util::unified_diff(&content, &updated, &name);
        json!({
            "path": shown,
            "replacements": replaced,
            "match_level": level,
            "diff": guard::redact(util::take_chars(&diff, DIFF_MAX_CHARS)),
        })
        .to_string()
    }
}

/// Replace `old` with `new` in `content` as replace mode does: exactly once, every occurrence
/// with `replace_all`, else through the tolerant match chain. `Err` holds the tool's error.
pub(crate) fn replace_text(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    shown: &str,
) -> Result<(String, usize, &'static str), String> {
    let count = content.matches(old).count();
    let replaced = if count == 1 {
        (content.replacen(old, new, 1), 1, "exact")
    } else if count > 1 {
        if !replace_all {
            return Err(error_with(
                format!(
                    "old_string matches {count} places. Add surrounding lines to make it unique, or set replace_all=true."
                ),
                json!({"path": shown, "matches": count}),
            ));
        }
        (content.replace(old, new), count, "exact")
    } else {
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
        (apply_replacement(content, span, new), 1, m.level)
    };
    Ok(replaced)
}

struct Applied {
    path: PathBuf,
    created: bool,
    before: Option<String>,
    diff: String,
}

fn rollback(applied: &[Applied]) {
    for entry in applied.iter().rev() {
        match &entry.before {
            None => {
                let _ = std::fs::remove_file(&entry.path);
            }
            Some(before) => {
                let _ = clite_core::io::atomic_write(&entry.path, before.as_bytes());
            }
        }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn apply_hunk(hunk: &PatchHunk, path: &Path) -> Result<Option<Applied>, String> {
    let existed = path.is_file();
    let before = if existed {
        Some(read_text(path, None).map_err(|e| format!("could not read {}: {e}", path.display()))?.content)
    } else {
        None
    };
    let write = |content: &str| {
        clite_core::io::atomic_write(path, content.as_bytes())
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    };
    match hunk.op.as_str() {
        "add" => {
            let mut content = hunk.added.join("\n");
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            write(&content)?;
            Ok(Some(Applied {
                path: path.to_path_buf(),
                created: !existed,
                diff: util::unified_diff("", &content, &file_name(path)),
                before,
            }))
        }
        "delete" => {
            if !existed {
                return Ok(None);
            }
            std::fs::remove_file(path).map_err(|e| format!("could not delete {}: {e}", path.display()))?;
            let diff = util::unified_diff(before.as_deref().unwrap_or(""), "", &file_name(path));
            Ok(Some(Applied { path: path.to_path_buf(), created: false, before, diff }))
        }
        _ => {
            let Some(content) = before.clone() else {
                return Err(format!("file not found: {}", path.display()));
            };
            if hunk.removed.is_empty() {
                return Err(format!(
                    "update hunk for {} has no removed lines; use *** Add File to create content",
                    path.display()
                ));
            }
            let old = format!("{}\n", hunk.removed.join("\n"));
            let new =
                if hunk.added.is_empty() { String::new() } else { format!("{}\n", hunk.added.join("\n")) };
            let m = find_tolerant_match(&content, &old);
            let Some(span) = m.span.filter(|_| m.found) else {
                let reason =
                    if m.matches == 0 { "not found".to_string() } else { format!("{} matches", m.matches) };
                return Err(format!("old_string {reason} in {}", path.display()));
            };
            let updated = apply_replacement(&content, span, &new);
            write(&updated)?;
            Ok(Some(Applied {
                path: path.to_path_buf(),
                created: false,
                diff: util::unified_diff(&content, &updated, &file_name(path)),
                before,
            }))
        }
    }
}

/// Apply a V4A multi-file patch atomically: every path is gated before any write, and a
/// failure after writes began restores what was written.
async fn patch_mode(args: &Value, ctx: &ToolContext) -> String {
    let text = match args.get("patch") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => return error("mode='patch' requires a non-empty `patch` argument with V4A text"),
    };
    let hunks = match parse_v4a_patch(&text) {
        Ok(h) => h,
        Err(e) => return error(e),
    };
    match remote_files::ssh_files(ctx) {
        Err(message) => return error(message),
        Ok(Some(environment)) => return remote_files::apply_patch(&environment, &hunks, ctx).await,
        Ok(None) => {}
    }
    let mut planned = Vec::new();
    for hunk in &hunks {
        let path = resolve_path(ctx, &hunk.path);
        if let Err(message) = crate::environments::confine(ctx, &path) {
            return error(message);
        }
        let decision = guard::check_file_write(&path, ctx).await;
        if !decision.approved {
            return error_with(
                guard::refusal("write", &path, &decision.reason),
                json!({"denied_path": display(&path)}),
            );
        }
        planned.push((hunk, path));
    }
    // The state before the patch, for /rollback (recorded only once the whole patch applied).
    let captured: Vec<checkpoints::Before> = planned.iter().map(|(_, p)| checkpoints::capture(p)).collect();
    let mut applied: Vec<Applied> = Vec::new();
    for (hunk, path) in planned {
        match apply_hunk(hunk, &path) {
            Ok(Some(entry)) => applied.push(entry),
            Ok(None) => {}
            Err(message) => {
                rollback(&applied);
                return error_with(message, json!({"rolled_back": true}));
            }
        }
    }
    for before in captured {
        if applied.iter().any(|e| e.path == before.path) {
            let deleted = !before.path.exists();
            checkpoints::record(ctx, before, deleted);
        }
    }
    let files: Vec<Value> = applied
        .iter()
        .map(|e| {
            json!({
                "path": display(&e.path),
                "created": e.created,
                "diff": guard::redact(util::take_chars(&e.diff, DIFF_MAX_CHARS)),
            })
        })
        .collect();
    let count = files.len();
    json!({"files": files, "count": count}).to_string()
}
