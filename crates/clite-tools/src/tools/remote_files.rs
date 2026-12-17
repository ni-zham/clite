//! The file tools over an SSH environment (the remote half of `builtin/file_tools.py`, where
//! every read and write goes through the session's environment).
//!
//! The tools decide what to read and write, validate it and pass it through the same gate as
//! on this machine; the environment only transports the bytes. `search_files` runs as one
//! remote program when the host has `python3`, and walks file by file otherwise. Changes are
//! checkpointed like local ones: the previous bytes are read over the connection first, and
//! `/rollback` puts them back on the host.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clite_core::ToolContext;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::environments::ssh::{SearchRequest, SshEnvironment, posix_join, posix_parent};
use crate::environments::{FileAccess, Remote};
use crate::patching::{PatchHunk, apply_replacement, find_tolerant_match};
use crate::tools::file::{DIFF_MAX_CHARS, MAX_LINE_CHARS, MAX_READ_BYTES, render_read, replace_text};
use crate::tools::search::{
    LINE_CHECK_INTERVAL, MAX_SEARCH_FILE_BYTES, SEARCH_DEADLINE_SECS, SEARCH_MAX_FILES, SKIP_DIRS,
    WALK_MAX_DEPTH, name_matcher,
};
use crate::util::{self, arg_bool, arg_int, arg_nonempty, error, error_with};
use crate::{checkpoints, guard};

/// `Ok(Some(env))` when the task's files live over SSH, `Ok(None)` when they are on this host.
pub(crate) fn ssh_files(ctx: &ToolContext) -> Result<Option<Arc<Remote>>, String> {
    match crate::environments::file_access(ctx)? {
        FileAccess::Ssh(env) => Ok(Some(env)),
        FileAccess::Host | FileAccess::Confined(_) => Ok(None),
    }
}

fn ssh(env: &Remote) -> &SshEnvironment {
    env.as_ssh().expect("an SSH environment")
}

fn file_name(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

async fn similar_names(env: &SshEnvironment, path: &str) -> Vec<String> {
    let parent = posix_parent(path);
    let Ok(entries) = env.list_dir(&parent).await else { return Vec::new() };
    let siblings: Vec<String> = entries.into_iter().map(|e| e.name).collect();
    util::close_matches(&file_name(path), &siblings, 3, 0.6)
        .into_iter()
        .map(|m| posix_join(&parent, &m))
        .collect()
}

// ── read_file ────────────────────────────────────────────────────────────────────────────

pub(crate) async fn read_file(env: &Remote, raw: &str, args: &Value, ctx: &ToolContext) -> String {
    let env = ssh(env);
    let path = env.resolve_path(raw);
    let info = env.stat(&path).await;
    if !info.exists {
        return error_with(
            format!("File not found: {path}"),
            json!({"suggestions": similar_names(env, &path).await}),
        );
    }
    if info.is_dir {
        return error(format!("{path} is a directory. Use search_files(target='files') to list it."));
    }
    if !info.is_file {
        return error(format!("{path} is not a regular file (a device, pipe or socket) and cannot be read."));
    }
    if let Err(reason) = guard::check_file_read(Path::new(&path), ctx) {
        return error(guard::refusal("read", Path::new(&path), &reason));
    }
    let (Ok(offset), Ok(limit)) = (arg_int(args, "offset"), arg_int(args, "limit")) else {
        return error("offset and limit must be integers");
    };
    let offset = offset.unwrap_or(1).max(1) as usize;
    let limit = limit.unwrap_or(crate::tools::file::DEFAULT_READ_LIMIT).max(1) as usize;
    let read = match env.read_file(&path, Some(MAX_READ_BYTES)).await {
        Ok(r) => r,
        Err(e) => return error(format!("could not read {path}: {e}")),
    };
    if read.binary {
        return error(format!(
            "{path} looks like a binary file ({} bytes) and cannot be read as text.",
            read.size
        ));
    }
    render_read(&path, &read.content, offset, limit, ctx)
}

// ── write_file ───────────────────────────────────────────────────────────────────────────

pub(crate) async fn write_file(env: &Remote, raw: &str, content: &str, ctx: &ToolContext) -> String {
    let env = ssh(env);
    let path = env.resolve_path(raw);
    let decision = guard::check_file_write(Path::new(&path), ctx).await;
    if !decision.approved {
        return error(guard::refusal("write", Path::new(&path), &decision.reason));
    }
    let before = checkpoints::capture_remote(env, &path).await;
    let existed = before.existed;
    if let Err(e) = env.write_file(&path, content).await {
        return error(format!("could not write {path}: {e}"));
    }
    let checkpointed = checkpoints::record(ctx, before, false);
    json!({"path": path, "bytes_written": content.len(), "created": !existed, "checkpointed": checkpointed})
        .to_string()
}

// ── patch ────────────────────────────────────────────────────────────────────────────────

pub(crate) async fn replace(
    env: &Remote,
    raw: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    ctx: &ToolContext,
) -> String {
    let env = ssh(env);
    let path = env.resolve_path(raw);
    let decision = guard::check_file_write(Path::new(&path), ctx).await;
    if !decision.approved {
        return error(guard::refusal("edit", Path::new(&path), &decision.reason));
    }
    if !env.stat(&path).await.is_file {
        return error(format!("File not found: {path}"));
    }
    let content = match env.read_file(&path, None).await {
        Ok(r) => r.content,
        Err(e) => return error(format!("could not read {path}: {e}")),
    };
    let (updated, replaced, level) = match replace_text(&content, old, new, replace_all, &path) {
        Ok(v) => v,
        Err(message) => return message,
    };
    let before = checkpoints::capture_remote(env, &path).await;
    if let Err(e) = env.write_file(&path, &updated).await {
        return error(format!("could not write {path}: {e}"));
    }
    checkpoints::record(ctx, before, false);
    let diff = util::unified_diff(&content, &updated, &file_name(&path));
    json!({
        "path": path,
        "replacements": replaced,
        "match_level": level,
        "diff": guard::redact(util::take_chars(&diff, DIFF_MAX_CHARS)),
    })
    .to_string()
}

struct Applied {
    path: String,
    created: bool,
    before: Option<String>,
    diff: String,
}

async fn apply_hunk(env: &SshEnvironment, hunk: &PatchHunk, path: &str) -> Result<Option<Applied>, String> {
    let existed = env.stat(path).await.is_file;
    let before = if existed {
        Some(env.read_file(path, None).await.map_err(|e| format!("could not read {path}: {e}"))?.content)
    } else {
        None
    };
    let name = file_name(path);
    match hunk.op.as_str() {
        "add" => {
            let mut content = hunk.added.join("\n");
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            env.write_file(path, &content).await.map_err(|e| format!("could not write {path}: {e}"))?;
            Ok(Some(Applied {
                path: path.to_string(),
                created: !existed,
                diff: util::unified_diff("", &content, &name),
                before,
            }))
        }
        "delete" => {
            if !existed {
                return Ok(None);
            }
            env.remove_file(path).await?;
            let diff = util::unified_diff(before.as_deref().unwrap_or(""), "", &name);
            Ok(Some(Applied { path: path.to_string(), created: false, before, diff }))
        }
        _ => {
            let Some(content) = before.clone() else { return Err(format!("file not found: {path}")) };
            if hunk.removed.is_empty() {
                return Err(format!(
                    "update hunk for {path} has no removed lines; use *** Add File to create content"
                ));
            }
            let old = format!("{}\n", hunk.removed.join("\n"));
            let new =
                if hunk.added.is_empty() { String::new() } else { format!("{}\n", hunk.added.join("\n")) };
            let m = find_tolerant_match(&content, &old);
            let Some(span) = m.span.filter(|_| m.found) else {
                let reason =
                    if m.matches == 0 { "not found".to_string() } else { format!("{} matches", m.matches) };
                return Err(format!("old_string {reason} in {path}"));
            };
            let updated = apply_replacement(&content, span, &new);
            env.write_file(path, &updated).await.map_err(|e| format!("could not write {path}: {e}"))?;
            Ok(Some(Applied {
                path: path.to_string(),
                created: false,
                diff: util::unified_diff(&content, &updated, &name),
                before,
            }))
        }
    }
}

/// Apply a parsed V4A patch on the remote host: every path is gated before any write, and a
/// failure after writes began restores what was written.
pub(crate) async fn apply_patch(env: &Remote, hunks: &[PatchHunk], ctx: &ToolContext) -> String {
    let env = ssh(env);
    let mut planned = Vec::new();
    for hunk in hunks {
        let path = env.resolve_path(&hunk.path);
        let decision = guard::check_file_write(Path::new(&path), ctx).await;
        if !decision.approved {
            return error_with(
                guard::refusal("write", Path::new(&path), &decision.reason),
                json!({"denied_path": path}),
            );
        }
        planned.push((hunk, path));
    }
    // The state before the patch, for /rollback (recorded only once the whole patch applied).
    let mut captured = Vec::new();
    for (_, path) in &planned {
        captured.push(checkpoints::capture_remote(env, path).await);
    }
    let mut applied: Vec<Applied> = Vec::new();
    for (hunk, path) in planned {
        match apply_hunk(env, hunk, &path).await {
            Ok(Some(entry)) => applied.push(entry),
            Ok(None) => {}
            Err(message) => {
                for entry in applied.iter().rev() {
                    let _ = match &entry.before {
                        None => env.remove_file(&entry.path).await,
                        Some(before) => env.write_file(&entry.path, before).await,
                    };
                }
                return error_with(message, json!({"rolled_back": true}));
            }
        }
    }
    for before in captured {
        let path = before.path.to_string_lossy().into_owned();
        if applied.iter().any(|e| e.path == path) {
            let deleted = !env.stat(&path).await.exists;
            checkpoints::record(ctx, before, deleted);
        }
    }
    let files: Vec<Value> = applied
        .iter()
        .map(|e| {
            json!({
                "path": e.path,
                "created": e.created,
                "diff": guard::redact(util::take_chars(&e.diff, DIFF_MAX_CHARS)),
            })
        })
        .collect();
    let count = files.len();
    json!({"files": files, "count": count}).to_string()
}

// ── search_files ─────────────────────────────────────────────────────────────────────────

fn sorted_skip_dirs() -> Vec<String> {
    let mut dirs: Vec<String> = SKIP_DIRS.iter().map(|s| s.to_string()).collect();
    dirs.sort();
    dirs
}

/// The walk of the remote tree, file by file (when the host cannot run the search itself):
/// a directory's files by name, then its subdirectories.
async fn walk(env: &SshEnvironment, root: &str, deadline: Instant) -> Vec<String> {
    if env.stat(root).await.is_file {
        return vec![root.to_string()];
    }
    let mut files = Vec::new();
    let mut stack: Vec<(String, usize)> = vec![(root.to_string(), 0)];
    while let Some((directory, depth)) = stack.pop() {
        if Instant::now() > deadline || files.len() > SEARCH_MAX_FILES {
            break;
        }
        let Ok(mut entries) = env.list_dir(&directory).await else { continue };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let mut subdirs = Vec::new();
        for entry in entries {
            if entry.is_dir {
                if SKIP_DIRS.contains(&entry.name.as_str()) || depth >= WALK_MAX_DEPTH {
                    continue;
                }
                // The depth bound also ends a symlink loop.
                subdirs.push(posix_join(&directory, &entry.name));
            } else if entry.is_file {
                files.push(posix_join(&directory, &entry.name));
            }
        }
        stack.extend(subdirs.into_iter().rev().map(|c| (c, depth + 1)));
    }
    files
}

async fn searchable_text(env: &SshEnvironment, path: &str, ctx: &ToolContext) -> Option<String> {
    if env.stat(path).await.size > MAX_SEARCH_FILE_BYTES
        || guard::check_file_read(Path::new(path), ctx).is_err()
    {
        return None;
    }
    let read = env.read_file(path, Some(MAX_SEARCH_FILE_BYTES + 1)).await.ok()?;
    (!read.binary).then_some(read.content)
}

pub(crate) async fn search(
    env: &Remote,
    args: &Value,
    pattern: &str,
    target: &str,
    ctx: &ToolContext,
) -> String {
    let env = ssh(env);
    let root = env.resolve_path(&arg_nonempty(args, "path").unwrap_or_else(|| ".".into()));
    let info = env.stat(&root).await;
    if !info.exists {
        return error(format!("Path not found: {root}"));
    }
    let limit = match arg_int(args, "limit") {
        Ok(v) => v.unwrap_or(50).clamp(1, 500) as usize,
        Err(()) => return error("limit must be an integer"),
    };
    let base = if info.is_dir { root.clone() } else { posix_parent(&root) };
    let prefix = format!("{}/", base.trim_end_matches('/'));
    let display = |path: &str| path.strip_prefix(&prefix).unwrap_or(path).to_string();
    let ignore_case = arg_bool(args, "ignore_case");
    let file_glob = arg_nonempty(args, "file_glob");
    let request = SearchRequest {
        target: target.to_string(),
        root: root.clone(),
        base: base.clone(),
        pattern: pattern.to_string(),
        limit,
        ignore_case,
        file_glob: if target == "content" { file_glob.clone().unwrap_or_default() } else { String::new() },
        skip_dirs: sorted_skip_dirs(),
        max_depth: WALK_MAX_DEPTH,
        max_file_bytes: MAX_SEARCH_FILE_BYTES,
        max_line_chars: MAX_LINE_CHARS,
        line_check_interval: LINE_CHECK_INTERVAL,
        deadline_secs: SEARCH_DEADLINE_SECS,
        max_files: SEARCH_MAX_FILES,
    };
    let deadline = Instant::now() + Duration::from_secs(SEARCH_DEADLINE_SECS);

    if target == "files" {
        let (files, note) = match env.search(&request, &ctx.cancel).await {
            Some(reply) if !reply.error.is_empty() => return error(reply.error),
            Some(reply) => (reply.files.iter().map(|p| display(p)).collect::<Vec<_>>(), reply.note),
            None => {
                let matches = name_matcher(pattern);
                let mut out = Vec::new();
                for path in walk(env, &root, deadline).await {
                    let shown = display(&path);
                    if matches(&file_name(&path)) || matches(&shown) {
                        out.push(shown);
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
                (out, String::new())
            }
        };
        let count = files.len();
        let mut payload = json!({"files": files, "count": count, "truncated": count >= limit, "root": base});
        if !note.is_empty() {
            payload["note"] = json!(note);
        }
        return payload.to_string();
    }
    if target != "content" {
        return error("target must be 'content' or 'files'");
    }
    let regex: Regex = match RegexBuilder::new(pattern).case_insensitive(ignore_case).build() {
        Ok(r) => r,
        Err(e) => return error(format!("invalid regular expression: {e}")),
    };
    let mut results: Vec<String> = Vec::new();
    let mut with_matches: HashSet<String> = HashSet::new();
    let note = match env.search(&request, &ctx.cancel).await {
        Some(reply) if !reply.error.is_empty() => return error(reply.error),
        Some(reply) => {
            // Lines of files the tools may not read are dropped; credentials in the rest redacted.
            for (path, number, text) in &reply.matches {
                if !with_matches.contains(path) && guard::check_file_read(Path::new(path), ctx).is_err() {
                    continue;
                }
                with_matches.insert(path.clone());
                results.push(format!("{}:{number}: {}", display(path), guard::redact(text)));
            }
            reply.note
        }
        None => {
            let glob = file_glob.as_deref().map(name_matcher);
            'files: for path in walk(env, &root, deadline).await {
                if ctx.cancel.is_cancelled() || Instant::now() > deadline {
                    break;
                }
                if glob.as_ref().is_some_and(|g| !g(&file_name(&path))) {
                    continue;
                }
                let Some(text) = searchable_text(env, &path, ctx).await else { continue };
                for (index, line) in util::splitlines(&text).into_iter().enumerate() {
                    if regex.is_match(util::take_chars(line, MAX_LINE_CHARS)) {
                        with_matches.insert(path.clone());
                        results.push(format!(
                            "{}:{}: {}",
                            display(&path),
                            index + 1,
                            guard::redact(util::take_chars(line.trim(), 300))
                        ));
                        if results.len() >= limit {
                            break 'files;
                        }
                    }
                }
            }
            String::new()
        }
    };
    let count = results.len();
    let mut payload = json!({
        "matches": results,
        "count": count,
        "files_with_matches": with_matches.len(),
        "truncated": count >= limit,
        "root": base,
    });
    if !note.is_empty() {
        payload["note"] = json!(note);
    }
    payload.to_string()
}
