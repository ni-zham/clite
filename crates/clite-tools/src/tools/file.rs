//! File tools: `read_file`, `write_file`, `patch` (port of `builtin/file_tools.py`).
//! `search_files` lives in `tools::search`.
//!
//! Relative paths resolve against the task's working directory, so they follow `cd` in the
//! terminal. Reads go through `gate::check_file_read`, writes through `gate::check_file_write`.
//! What a change does to the files, here or on a remote host, is in `crate::edits`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use clite_core::{Tool, ToolContext};
use serde_json::{Value, json};

use crate::edits;
use crate::env::resolve_path;
use crate::environments::Remote;
use crate::guard;
use crate::patching::parse_v4a_patch;
use crate::tools::remote_files;
use crate::util::{self, arg_bool, arg_int, arg_nonempty, error, error_with};

pub const DEFAULT_READ_LIMIT: i64 = 500;
pub const MAX_LINE_CHARS: usize = 2000;
/// A bigger file is read from its first slice only.
pub const MAX_READ_BYTES: u64 = 8_000_000;
const REDACTION_NOTE: &str =
    "Credentials in this text were replaced with [REDACTED]. Do not copy that marker into a patch or a file.";

/// What a file read returns: the bytes decoded as UTF-8 (lossy), the file's size in bytes,
/// and whether a NUL byte appeared in the first 4 KiB.
pub(crate) struct FileRead {
    pub content: String,
    pub size: u64,
    pub binary: bool,
}

impl FileRead {
    /// `raw` is the file's beginning, or all of it.
    pub fn of(raw: &[u8], size: u64) -> FileRead {
        let binary = raw[..raw.len().min(4096)].contains(&0);
        FileRead { content: String::from_utf8_lossy(raw).into_owned(), size, binary }
    }
}

/// The first `max_bytes` of a file and its size, without blocking on one that never delivers data.
pub(crate) fn read_start(path: &Path, max_bytes: u64) -> std::io::Result<(Vec<u8>, u64)> {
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
    file.take(max_bytes).read_to_end(&mut raw)?;
    Ok((raw, size))
}

/// Read up to `max_bytes` of a text.
pub(crate) fn read_text(path: &Path, max_bytes: u64) -> std::io::Result<FileRead> {
    let (raw, size) = read_start(path, max_bytes)?;
    Ok(FileRead::of(&raw, size))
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
        let read = match tokio::task::spawn_blocking(move || read_text(&p, MAX_READ_BYTES)).await {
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

/// Where the task's files are.
enum Place {
    Here,
    Host(Arc<Remote>),
}

impl Place {
    fn of(ctx: &ToolContext) -> Result<Place, String> {
        Ok(remote_files::ssh_files(ctx)?.map_or(Place::Here, Place::Host))
    }

    /// What `raw` names there.
    fn path(&self, raw: &str, ctx: &ToolContext) -> Result<PathBuf, String> {
        match self {
            Place::Here => {
                let path = resolve_path(ctx, raw);
                crate::environments::confine(ctx, &path)?;
                Ok(path)
            }
            Place::Host(env) => Ok(PathBuf::from(remote_files::ssh(env).resolve_path(raw))),
        }
    }

    /// Change files there (see [`edits::edit`]).
    async fn edit(
        &self,
        ctx: &ToolContext,
        change: impl FnOnce(&dyn edits::Files, &ToolContext) -> String + Send + 'static,
    ) -> String {
        match self {
            Place::Here => edits::edit(edits::Here, ctx, change).await,
            Place::Host(env) => edits::edit(remote_files::ssh(env).clone(), ctx, change).await,
        }
    }
}

/// Where a tool's `path` is, once the gate lets it be changed; else the tool's error.
async fn writable(raw: &str, action: &str, ctx: &ToolContext) -> Result<(Place, PathBuf), String> {
    let place = Place::of(ctx).map_err(error)?;
    let path = place.path(raw, ctx).map_err(error)?;
    let decision = guard::check_file_write(&path, ctx).await;
    if !decision.approved {
        return Err(error(guard::refusal(action, &path, &decision.reason)));
    }
    Ok((place, path))
}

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
        let content = content.clone();
        match writable(&raw, "write", ctx).await {
            Ok((place, path)) => {
                place.edit(ctx, move |files, ctx| edits::write_file(files, &path, &content, ctx)).await
            }
            Err(refused) => refused,
        }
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
        let (new, replace_all) = (new.clone(), arg_bool(&args, "replace_all"));
        match writable(&raw, "edit", ctx).await {
            Ok((place, path)) => {
                place
                    .edit(ctx, move |files, ctx| edits::replace(files, &path, &old, &new, replace_all, ctx))
                    .await
            }
            Err(refused) => refused,
        }
    }
}

/// Apply a V4A multi-file patch: every path is gated before any write.
async fn patch_mode(args: &Value, ctx: &ToolContext) -> String {
    let text = match args.get("patch") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => return error("mode='patch' requires a non-empty `patch` argument with V4A text"),
    };
    let hunks = match parse_v4a_patch(&text) {
        Ok(h) => h,
        Err(e) => return error(e),
    };
    let place = match Place::of(ctx) {
        Ok(place) => place,
        Err(message) => return error(message),
    };
    let mut planned = Vec::new();
    for hunk in hunks {
        let path = match place.path(&hunk.path, ctx) {
            Ok(path) => path,
            Err(message) => return error(message),
        };
        let decision = guard::check_file_write(&path, ctx).await;
        if !decision.approved {
            return error_with(
                guard::refusal("write", &path, &decision.reason),
                json!({"denied_path": display(&path)}),
            );
        }
        planned.push((hunk, path));
    }
    place.edit(ctx, move |files, ctx| edits::patch(files, &planned, ctx)).await
}
