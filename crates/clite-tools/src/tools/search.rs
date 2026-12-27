//! `search_files` (port of the search half of `builtin/file_tools.py`).
//!
//! The tree is walked in parallel with the `ignore` crate, configured like the Python search
//! (which runs ripgrep with `--hidden --no-ignore --follow`): hidden files are searched,
//! `.gitignore` is not applied, dependency and VCS directories are skipped. Results come back
//! in the Python walk's order (a directory's files before its subdirectories, both by name),
//! and content is matched on many threads at once.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::{CancellationToken, Config, Tool, ToolContext};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::env::resolve_path;
use crate::guard;
use crate::tools::file::{MAX_LINE_CHARS, display, read_text};
use crate::util::{self, arg_bool, arg_int, arg_nonempty, error};

pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    "dist",
    "build",
    ".tox",
    ".idea",
    ".next",
    "target",
    ".npm",
    ".bun",
    ".cache",
    "_cacache",
];
pub(crate) const MAX_SEARCH_FILE_BYTES: u64 = 2_000_000;
const SEARCH_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const SEARCH_DEADLINE_SECS: u64 = 30;
pub(crate) const SEARCH_MAX_FILES: usize = 20_000;
pub(crate) const WALK_MAX_DEPTH: usize = 40;
pub(crate) const LINE_CHECK_INTERVAL: usize = 256;
const BATCH: usize = 64;

pub struct SearchFilesTool;

#[async_trait]
impl Tool for SearchFilesTool {
    fn name(&self) -> &str {
        "search_files"
    }
    fn toolset(&self) -> &str {
        "file"
    }
    fn description(&self) -> &str {
        "Search the project. target='content' finds lines matching a regular expression and returns \
         `path:line: text`. target='files' lists files whose name matches a glob (e.g. '*.py'). \
         Version-control and dependency directories are skipped. Use this instead of grep, find or ls. \
         To find where something is defined or used, search for it here first and read only the lines \
         around each hit. Plain words and character classes run fastest on a large tree. Independent \
         searches and reads issued in one turn run in parallel."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regex for content search; glob for file search."},
                "target": {"type": "string", "enum": ["content", "files"], "description": "Default 'content'."},
                "path": {"type": "string", "description": "Directory or file to search (default: working directory)."},
                "file_glob": {"type": "string", "description": "Only search files whose name matches, e.g. '*.ts'."},
                "limit": {"type": "integer", "description": "Maximum results (default 50)."},
                "ignore_case": {"type": "boolean", "description": "Case-insensitive match (default false)."},
            },
            "required": ["pattern"],
        })
    }
    fn parameters_for(&self, config: &Config) -> Value {
        crate::tools::file::with_host(self.parameters(), config, "Search")
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let pattern = match args.get("pattern") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => return error("pattern is required"),
        };
        let target = arg_nonempty(&args, "target").unwrap_or_else(|| "content".into());
        match crate::tools::remote_files::files_for(ctx, &args) {
            Err(message) => return error(message),
            Ok(Some(environment)) => {
                return crate::tools::remote_files::search(&environment, &args, &pattern, &target, ctx).await;
            }
            Ok(None) => {}
        }
        let root = resolve_path(ctx, &arg_nonempty(&args, "path").unwrap_or_else(|| ".".into()));
        if let Err(message) = crate::environments::confine(ctx, &root) {
            return error(message);
        }
        let Ok(meta) = std::fs::metadata(&root) else {
            return error(format!("Path not found: {}", display(&root)));
        };
        let limit = match arg_int(&args, "limit") {
            Ok(v) => v.unwrap_or(50).clamp(1, 500) as usize,
            Err(()) => return error("limit must be an integer"),
        };
        let base = if meta.is_dir() {
            root.clone()
        } else {
            root.parent().map(Path::to_path_buf).unwrap_or_default()
        };
        let base_shown = display(&base);
        let cancel = ctx.cancel.clone();

        if target == "files" {
            let r = root.clone();
            let b = base.clone();
            let found =
                tokio::task::spawn_blocking(move || find_files(&r, &b, &pattern, limit, &cancel)).await;
            let (files, note) = match found {
                Ok(v) => v,
                Err(e) => return error(format!("search failed: {e}")),
            };
            let count = files.len();
            let mut payload =
                json!({"files": files, "count": count, "truncated": count >= limit, "root": base_shown});
            if !note.is_empty() {
                payload["note"] = json!(note);
            }
            return payload.to_string();
        }
        if target != "content" {
            return error("target must be 'content' or 'files'");
        }
        let ignore_case = arg_bool(&args, "ignore_case");
        let regex = match RegexBuilder::new(&pattern).case_insensitive(ignore_case).build() {
            Ok(r) => r,
            Err(e) => return error(format!("invalid regular expression: {e}")),
        };
        // Rules a file out with one pass over its whole text; multi-line so anchors still match
        // at line starts and ends.
        let prefilter = RegexBuilder::new(&pattern)
            .case_insensitive(ignore_case)
            .multi_line(true)
            .crlf(true)
            .build()
            .ok();
        let file_glob = arg_nonempty(&args, "file_glob");
        let ctx2 = ctx.clone();
        let r = root.clone();
        let b = base.clone();
        let found = tokio::task::spawn_blocking(move || {
            grep(&r, &b, &regex, prefilter.as_ref(), file_glob.as_deref(), limit, &ctx2)
        })
        .await;
        let (matches, files_with_matches, note) = match found {
            Ok(v) => v,
            Err(e) => return error(format!("search failed: {e}")),
        };
        let count = matches.len();
        let mut payload = json!({
            "matches": matches,
            "count": count,
            "files_with_matches": files_with_matches,
            "truncated": count >= limit,
            "root": base_shown,
        });
        if !note.is_empty() {
            payload["note"] = json!(note);
        }
        payload.to_string()
    }
}

/// `path` as shown to the model: relative to the search base.
fn shown(path: &Path, base: &Path) -> String {
    match path.strip_prefix(base) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().into_owned(),
        _ => display(path),
    }
}

/// Order of the Python walk: in each directory its files (by name), then its subdirectories.
fn walk_key(path: &Path, root: &Path) -> Vec<(u8, Vec<u8>)> {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<&std::ffi::OsStr> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n),
            _ => None,
        })
        .collect();
    let last = parts.len().saturating_sub(1);
    parts.iter().enumerate().map(|(i, p)| ((i != last) as u8, name_bytes(p))).collect()
}

/// A file name's raw bytes (on Windows, its UTF-8 form) for sorting.
fn name_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().as_bytes().to_vec()
    }
}

/// `fnmatch`-style matcher (a `*` matches `/` too; case-sensitive on POSIX).
pub(crate) fn name_matcher(pattern: &str) -> Box<dyn Fn(&str) -> bool + Send + Sync> {
    match globset::GlobBuilder::new(pattern).literal_separator(false).backslash_escape(true).build() {
        Ok(glob) => {
            let m = glob.compile_matcher();
            Box::new(move |name: &str| m.is_match(name))
        }
        Err(_) => {
            let p = pattern.to_string();
            Box::new(move |name: &str| name == p)
        }
    }
}

enum Stop {
    None,
    Cancelled,
    Deadline,
}

/// Every regular file under `root` (or `root` itself), in walk order. Stops early on cancel,
/// deadline, or once it holds more than the file cap.
fn collect_files(root: &Path, cancel: &CancellationToken, deadline: Instant) -> (Vec<PathBuf>, Stop) {
    if root.is_file() {
        return (vec![root.to_path_buf()], Stop::None);
    }
    let found: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let count = AtomicUsize::new(0);
    let stopped = Mutex::new(Stop::None);
    let quit = AtomicBool::new(false);
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .require_git(false)
        .follow_links(true)
        .max_depth(Some(WALK_MAX_DEPTH + 1))
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            !(is_dir && SKIP_DIRS.iter().any(|s| entry.file_name() == *s))
        })
        .build_parallel();
    walker.run(|| {
        let found = &found;
        let count = &count;
        let stopped = &stopped;
        let quit = &quit;
        Box::new(move |result| {
            if quit.load(AtomicOrdering::Relaxed) {
                return ignore::WalkState::Quit;
            }
            if cancel.is_cancelled() {
                *stopped.lock().unwrap() = Stop::Cancelled;
                quit.store(true, AtomicOrdering::Relaxed);
                return ignore::WalkState::Quit;
            }
            if Instant::now() > deadline {
                *stopped.lock().unwrap() = Stop::Deadline;
                quit.store(true, AtomicOrdering::Relaxed);
                return ignore::WalkState::Quit;
            }
            let Ok(entry) = result else { return ignore::WalkState::Continue };
            if entry.file_type().is_some_and(|t| t.is_file()) {
                found.lock().unwrap().push(entry.into_path());
                if count.fetch_add(1, AtomicOrdering::Relaxed) + 1 > SEARCH_MAX_FILES {
                    quit.store(true, AtomicOrdering::Relaxed);
                    return ignore::WalkState::Quit;
                }
            }
            ignore::WalkState::Continue
        })
    });
    let mut files = found.into_inner().unwrap();
    files.sort_by(|a, b| walk_key(a, root).cmp(&walk_key(b, root)).then(Ordering::Equal));
    let stop = stopped.into_inner().unwrap();
    (files, stop)
}

fn stop_note(stop: &Stop, scanned: usize) -> String {
    match stop {
        Stop::None => String::new(),
        Stop::Cancelled => format!("search cancelled (interrupted) after {scanned} files scanned"),
        Stop::Deadline => {
            format!("search stopped after {SEARCH_DEADLINE_SECS}s deadline ({scanned} files scanned)")
        }
    }
}

fn find_files(
    root: &Path,
    base: &Path,
    pattern: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> (Vec<String>, String) {
    let deadline = Instant::now() + SEARCH_DEADLINE;
    let (files, stop) = collect_files(root, cancel, deadline);
    let matches_name = name_matcher(pattern);
    let mut out = Vec::new();
    let mut scanned = 0usize;
    for path in &files {
        if cancel.is_cancelled() {
            return (out, stop_note(&Stop::Cancelled, scanned));
        }
        if scanned >= SEARCH_MAX_FILES {
            return (out, format!("search stopped after examining {scanned} files (file-count cap)"));
        }
        if Instant::now() > deadline {
            return (out, stop_note(&Stop::Deadline, scanned));
        }
        scanned += 1;
        let rel = shown(path, base);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if matches_name(&name) || matches_name(&rel) {
            out.push(rel);
            if out.len() >= limit {
                return (out, String::new());
            }
        }
    }
    let note = stop_note(&stop, scanned);
    (out, note)
}

/// The text of a file the search may look into; `None` for one it skips.
fn searchable_text(path: &Path, ctx: &ToolContext) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_SEARCH_FILE_BYTES || guard::check_file_read(path, ctx).is_err() {
        return None;
    }
    let read = read_text(path, MAX_SEARCH_FILE_BYTES + 1).ok()?;
    (!read.binary).then_some(read.content)
}

enum FileHits {
    Skipped,
    Hits(Vec<(usize, String)>),
    Stopped(Stop, Vec<(usize, String)>),
}

fn grep_file(
    path: &Path,
    regex: &Regex,
    prefilter: Option<&Regex>,
    limit: usize,
    deadline: Instant,
    ctx: &ToolContext,
) -> FileHits {
    let Some(text) = searchable_text(path, ctx) else { return FileHits::Skipped };
    if let Some(pre) = prefilter
        && !pre.is_match(&text)
    {
        return FileHits::Hits(Vec::new());
    }
    let mut hits = Vec::new();
    for (index, line) in util::splitlines(&text).into_iter().enumerate() {
        let number = index + 1;
        if number % LINE_CHECK_INTERVAL == 0 {
            if ctx.cancel.is_cancelled() {
                return FileHits::Stopped(Stop::Cancelled, hits);
            }
            if Instant::now() > deadline {
                return FileHits::Stopped(Stop::Deadline, hits);
            }
        }
        if regex.is_match(util::take_chars(line, MAX_LINE_CHARS)) {
            hits.push((number, guard::redact(util::take_chars(line.trim(), 300))));
            if hits.len() >= limit {
                break;
            }
        }
    }
    FileHits::Hits(hits)
}

fn grep(
    root: &Path,
    base: &Path,
    regex: &Regex,
    prefilter: Option<&Regex>,
    file_glob: Option<&str>,
    limit: usize,
    ctx: &ToolContext,
) -> (Vec<String>, usize, String) {
    let deadline = Instant::now() + SEARCH_DEADLINE;
    let (files, stop) = collect_files(root, &ctx.cancel, deadline);
    let glob = file_glob.map(name_matcher);
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16);
    let mut results: Vec<String> = Vec::new();
    let mut files_with_matches = 0usize;
    let mut scanned = 0usize;

    let mut index = 0;
    while index < files.len() {
        if ctx.cancel.is_cancelled() {
            return (results, files_with_matches, stop_note(&Stop::Cancelled, scanned));
        }
        if Instant::now() > deadline {
            return (results, files_with_matches, stop_note(&Stop::Deadline, scanned));
        }
        if scanned >= SEARCH_MAX_FILES {
            return (
                results,
                files_with_matches,
                format!("search stopped after examining {scanned} files (file-count cap)"),
            );
        }
        let end = (index + BATCH).min(files.len()).min(index + SEARCH_MAX_FILES - scanned);
        let batch = &files[index..end];
        // Which files of the batch to read (the glob is checked against the name only).
        let wanted: Vec<bool> = batch
            .iter()
            .map(|p| {
                glob.as_ref()
                    .is_none_or(|g| g(&p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()))
            })
            .collect();
        let slots: Vec<Mutex<Option<FileHits>>> = batch.iter().map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..threads.min(batch.len()) {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, AtomicOrdering::Relaxed);
                        if i >= batch.len() {
                            break;
                        }
                        if !wanted[i] {
                            continue;
                        }
                        let hits = grep_file(&batch[i], regex, prefilter, limit, deadline, ctx);
                        *slots[i].lock().unwrap() = Some(hits);
                    }
                });
            }
        });
        for (offset, slot) in slots.into_iter().enumerate() {
            scanned += 1;
            let path = &batch[offset];
            let (hits, stopped) = match slot.into_inner().unwrap() {
                None | Some(FileHits::Skipped) => continue,
                Some(FileHits::Hits(h)) => (h, None),
                Some(FileHits::Stopped(s, h)) => (h, Some(s)),
            };
            if !hits.is_empty() {
                files_with_matches += 1;
            }
            let rel = shown(path, base);
            for (number, text) in hits {
                results.push(format!("{rel}:{number}: {text}"));
                if results.len() >= limit {
                    return (results, files_with_matches, String::new());
                }
            }
            if let Some(s) = stopped {
                return (results, files_with_matches, stop_note(&s, scanned));
            }
        }
        index = end;
    }
    let note = stop_note(&stop, scanned);
    (results, files_with_matches, note)
}
