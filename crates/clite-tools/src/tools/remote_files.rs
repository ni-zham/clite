//! The file tools on another machine: `read_file` and `search_files` over SSH (the remote
//! half of `builtin/file_tools.py`), and the few operations `write_file` and `patch` need
//! there; what a change does to the files is `crate::edits`, as on this machine.
//!
//! The files are remote when the call's `host` argument names a machine of the `hosts`
//! inventory, or when the task runs on the SSH backend ([`files_for`]). The tools decide what
//! to read and pass it through the same gate as on this machine; the environment only
//! transports the bytes. `search_files` runs as one remote program when the host has
//! `python3`, and walks file by file otherwise.
//!
//! Every entry point takes a [`Remote`] and picks the machine's file view, [`Fs`]: SSH to a
//! POSIX machine (`sh` scripts, with the whole search on its `python3` when it has one) or a
//! Windows machine (PowerShell scripts over WinRM or SSH, the tree listed in one call and
//! searched here). Reading and searching are the same code for both.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clite_core::ToolContext;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::edits;
use crate::environments::ssh::{
    DirEntry, FileInfo, SearchReply, SearchRequest, SshEnvironment, posix_join, posix_parent,
};
use crate::environments::windows::{self, WindowsEnvironment};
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

/// Where a file tool's call works: the machine its `host` argument names (an unknown name is
/// the error listing the known ones), else the task's own environment as [`ssh_files`] sees
/// it. `Ok(None)`: this machine.
pub(crate) fn files_for(ctx: &ToolContext, args: &Value) -> Result<Option<Arc<Remote>>, String> {
    match named_host(args) {
        Some(name) => crate::environments::host_environment(ctx, &name).map(Some),
        None => ssh_files(ctx),
    }
}

/// The inventory machine the call's `host` argument names, if any.
pub(crate) fn named_host(args: &Value) -> Option<String> {
    arg_nonempty(args, "host")
}

fn unsupported(env: &Remote) -> String {
    format!("the file tools cannot work in the {} environment", env.name())
}

// ── dispatch ─────────────────────────────────────────────────────────────────────────────

/// A remote machine's files, as the read and search code sees them.
#[derive(Clone, Copy)]
pub(crate) enum Fs<'a> {
    Ssh(&'a SshEnvironment),
    Windows(&'a WindowsEnvironment),
}

impl<'a> Fs<'a> {
    pub(crate) fn of(env: &'a Remote) -> Result<Fs<'a>, String> {
        match env {
            Remote::Ssh(ssh) => Ok(Fs::Ssh(ssh)),
            Remote::Windows(w) => Ok(Fs::Windows(w)),
            Remote::Docker(_) => Err(unsupported(env)),
        }
    }

    fn resolve_path(self, raw: &str) -> String {
        match self {
            Fs::Ssh(e) => e.resolve_path(raw),
            Fs::Windows(e) => e.resolve_path(raw),
        }
    }

    async fn stat(self, path: &str) -> Result<FileInfo, String> {
        match self {
            Fs::Ssh(e) => e.stat(path).await,
            Fs::Windows(e) => e.stat(path).await,
        }
    }

    async fn read_file(self, path: &str, max: u64) -> Result<crate::tools::file::FileRead, String> {
        match self {
            Fs::Ssh(e) => e.read_file(path, max).await,
            Fs::Windows(e) => e.read_file(path, max).await,
        }
    }

    async fn list_dir(self, path: &str) -> Result<Vec<DirEntry>, String> {
        match self {
            Fs::Ssh(e) => e.list_dir(path).await,
            Fs::Windows(e) => e.list_dir(path).await,
        }
    }

    /// The whole search in one remote call; `None`: walk and search here.
    async fn search(
        self,
        request: &SearchRequest,
        cancel: &clite_core::CancellationToken,
    ) -> Option<SearchReply> {
        match self {
            Fs::Ssh(e) => e.search(request, cancel).await,
            Fs::Windows(_) => None,
        }
    }

    fn join(self, base: &str, name: &str) -> String {
        match self {
            Fs::Ssh(_) => posix_join(base, name),
            Fs::Windows(_) => windows::join(base, name),
        }
    }

    fn parent(self, path: &str) -> String {
        match self {
            Fs::Ssh(_) => posix_parent(path),
            Fs::Windows(_) => windows::parent(path),
        }
    }

    fn file_name(self, path: &str) -> String {
        match self {
            Fs::Ssh(_) => file_name(path),
            Fs::Windows(_) => windows::file_name(path),
        }
    }

    /// The prefix a path under `base` starts with.
    fn under(self, base: &str) -> String {
        match self {
            Fs::Ssh(_) => format!("{}/", base.trim_end_matches('/')),
            Fs::Windows(_) => format!("{}\\", base.trim_end_matches(['\\', '/'])),
        }
    }
}

/// What `raw` names on that machine (relative paths against its working directory).
pub(crate) fn resolve(env: &Remote, raw: &str) -> Result<String, String> {
    Fs::of(env).map(|fs| fs.resolve_path(raw))
}

/// What `path` is on that machine.
pub(crate) async fn stat(env: &Remote, path: &str) -> Result<FileInfo, String> {
    Fs::of(env)?.stat(path).await
}

/// Change files on that machine (see [`edits::edit`]).
pub(crate) async fn edit(
    env: &Remote,
    ctx: &ToolContext,
    change: impl FnOnce(&dyn edits::Files, &ToolContext) -> String + Send + 'static,
) -> String {
    match env {
        Remote::Ssh(ssh) => edits::edit(ssh.clone(), ctx, change).await,
        Remote::Windows(w) => edits::edit(w.clone(), ctx, change).await,
        Remote::Docker(_) => error(unsupported(env)),
    }
}

/// `read_file` on that machine.
pub(crate) async fn read_file(env: &Remote, raw: &str, args: &Value, ctx: &ToolContext) -> String {
    match Fs::of(env) {
        Ok(fs) => read_on(fs, raw, args, ctx).await,
        Err(message) => error(message),
    }
}

/// `search_files` on that machine.
pub(crate) async fn search(
    env: &Remote,
    args: &Value,
    pattern: &str,
    target: &str,
    ctx: &ToolContext,
) -> String {
    match Fs::of(env) {
        Ok(fs) => search_on(fs, args, pattern, target, ctx).await,
        Err(message) => error(message),
    }
}

// ── reading and searching ────────────────────────────────────────────────────────────────

fn file_name(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

async fn similar_names(env: Fs<'_>, path: &str) -> Vec<String> {
    let parent = env.parent(path);
    let Ok(entries) = env.list_dir(&parent).await else { return Vec::new() };
    let siblings: Vec<String> = entries.into_iter().map(|e| e.name).collect();
    util::close_matches(&env.file_name(path), &siblings, 3, 0.6)
        .into_iter()
        .map(|m| env.join(&parent, &m))
        .collect()
}

// ── read_file ────────────────────────────────────────────────────────────────────────────

async fn read_on(env: Fs<'_>, raw: &str, args: &Value, ctx: &ToolContext) -> String {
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
async fn walk(env: Fs<'_>, root: &str, is_file: bool, deadline: Instant) -> Vec<String> {
    if is_file {
        return vec![root.to_string()];
    }
    if let Fs::Windows(w) = env {
        // One call lists the whole tree; a listing that fails finds nothing, as below.
        return w.walk(root, &sorted_skip_dirs(), WALK_MAX_DEPTH, SEARCH_MAX_FILES).await.unwrap_or_default();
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
                subdirs.push(env.join(&directory, &entry.name));
            } else if entry.is_file {
                files.push(env.join(&directory, &entry.name));
            }
        }
        stack.extend(subdirs.into_iter().rev().map(|c| (c, depth + 1)));
    }
    files
}

async fn searchable_text(env: Fs<'_>, path: &str, ctx: &ToolContext) -> Option<String> {
    guard::check_file_read(Path::new(path), ctx).ok()?;
    let read = env.read_file(path, MAX_SEARCH_FILE_BYTES).await.ok()?;
    (!read.binary && read.size <= MAX_SEARCH_FILE_BYTES).then_some(read.content)
}

async fn search_on(env: Fs<'_>, args: &Value, pattern: &str, target: &str, ctx: &ToolContext) -> String {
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
    let base = if info.is_dir { root.clone() } else { env.parent(&root) };
    let prefix = env.under(&base);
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
                    if matches(&env.file_name(&path)) || matches(&shown) {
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
                if glob.as_ref().is_some_and(|g| !g(&env.file_name(&path))) {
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
