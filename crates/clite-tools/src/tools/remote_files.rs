//! `read_file` and `search_files` over an SSH environment (the remote half of
//! `builtin/file_tools.py`); what changes files there is `crate::edits`, as on this machine.
//!
//! The tools decide what to read and pass it through the same gate as on this machine; the
//! environment only transports the bytes. `search_files` runs as one remote program when the
//! host has `python3`, and walks file by file otherwise.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clite_core::ToolContext;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::environments::ssh::{SearchRequest, SshEnvironment, posix_join, posix_parent};
use crate::environments::{FileAccess, Remote};
use crate::guard;
use crate::tools::file::{MAX_LINE_CHARS, MAX_READ_BYTES, render_read};
use crate::tools::search::{
    LINE_CHECK_INTERVAL, MAX_SEARCH_FILE_BYTES, SEARCH_DEADLINE_SECS, SEARCH_MAX_FILES, SKIP_DIRS,
    WALK_MAX_DEPTH, name_matcher,
};
use crate::util::{self, arg_bool, arg_int, arg_nonempty, error, error_with};

/// `Ok(Some(env))` when the task's files live over SSH, `Ok(None)` when they are on this host.
pub(crate) fn ssh_files(ctx: &ToolContext) -> Result<Option<Arc<Remote>>, String> {
    match crate::environments::file_access(ctx)? {
        FileAccess::Ssh(env) => Ok(Some(env)),
        FileAccess::Host | FileAccess::Confined(_) => Ok(None),
    }
}

pub(crate) fn ssh(env: &Remote) -> &SshEnvironment {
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
    let info = match env.stat(&path).await {
        Ok(info) => info,
        Err(e) => return error(format!("could not read {path}: {e}")),
    };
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
    let read = match env.read_file(&path, MAX_READ_BYTES).await {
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

// ── search_files ─────────────────────────────────────────────────────────────────────────

fn sorted_skip_dirs() -> Vec<String> {
    let mut dirs: Vec<String> = SKIP_DIRS.iter().map(|s| s.to_string()).collect();
    dirs.sort();
    dirs
}

/// The walk of the remote tree, file by file (when the host cannot run the search itself):
/// a directory's files by name, then its subdirectories.
async fn walk(env: &SshEnvironment, root: &str, is_file: bool, deadline: Instant) -> Vec<String> {
    if is_file {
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
    guard::check_file_read(Path::new(path), ctx).ok()?;
    let read = env.read_file(path, MAX_SEARCH_FILE_BYTES).await.ok()?;
    (!read.binary && read.size <= MAX_SEARCH_FILE_BYTES).then_some(read.content)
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
    let info = match env.stat(&root).await {
        Ok(info) if !info.exists => return error(format!("Path not found: {root}")),
        Ok(info) => info,
        Err(e) => return error(format!("could not search {root}: {e}")),
    };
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
                for path in walk(env, &root, info.is_file, deadline).await {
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
            'files: for path in walk(env, &root, info.is_file, deadline).await {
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
