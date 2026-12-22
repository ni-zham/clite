//! Where a skill or plugin comes from (port of the sources in `skills/hub.py` and the git
//! staging in `plugins/hub.py`).
//!
//! A source turns an identifier into a bundle of files: relative path -> bytes. Nothing from a
//! source is executed; installing writes the files after they were validated and scanned.
//!
//! * `local`   a directory on disk
//! * `github`  `owner/repo/path/to/dir[@ref]` through the GitHub contents API
//! * `git`     `<git url>[#<dir in the repo>]`, cloned with the `git` program (`--depth 1`)
//! * `bundled` a skill shipped inside the binary, by `<category>/<name>`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use clite_core::{Config, Paths};
use sha2::{Digest, Sha256};

pub const SOURCE_LOCAL: &str = "local";
pub const SOURCE_GITHUB: &str = "github";
pub const SOURCE_GIT: &str = "git";
pub const SOURCE_BUNDLED: &str = "bundled";
pub const MAX_BUNDLE_FILES: usize = 200;
pub const MAX_BUNDLE_BYTES: usize = 5_000_000;
pub const GITHUB_TOKEN_ENV: &str = "GITHUB_TOKEN";
pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";
/// Where GitHub serves file bytes for the contents API. The token goes to these and the API
/// host only.
const GITHUB_DOWNLOAD_HOSTS: &[&str] = &["raw.githubusercontent.com"];
/// Never part of a bundle besides hidden files: the byte caches Python writes next to scripts.
const IGNORED_PARTS: &[&str] = &["__pycache__"];

/// Files by path relative to the bundle's directory, `/`-separated.
pub type Files = BTreeMap<String, Vec<u8>>;

/// What a source handed over, before it is validated or written anywhere.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bundle {
    pub name: String,
    pub files: Files,
    pub source: String,
    pub identifier: String,
    /// The branch or tag asked for (git), "" for the default.
    pub git_ref: String,
    /// The commit a git source was at, when known.
    pub commit: String,
}

/// A stable digest of a bundle: paths and contents, order-independent (`bundle_digest`).
pub fn bundle_digest(files: &Files) -> String {
    let mut digest = Sha256::new();
    for (path, content) in files {
        digest.update(path.as_bytes());
        digest.update([0u8]);
        digest.update(Sha256::digest(content));
    }
    let hex: String = digest.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// A relative bundle path that cannot leave the directory it is written into.
pub fn safe_relative(path: &str) -> bool {
    let p = Path::new(path);
    !path.is_empty()
        && !p.is_absolute()
        && !path.starts_with('/')
        && !path.contains('\\')
        && p.components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// The files a directory holds, by relative path: hidden files, byte caches and symlinks are
/// left out. Refuses a directory with too many or too large files.
pub fn dir_files(directory: &Path) -> anyhow::Result<Files> {
    fn walk(root: &Path, dir: &Path, out: &mut Files, total: &mut usize) -> anyhow::Result<()> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("cannot read {}", dir.display()))?
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name.starts_with('.') || IGNORED_PARTS.contains(&name.as_str()) {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue; // a bundle cannot reach outside what it ships
            }
            if meta.is_dir() {
                walk(root, &path, out, total)?;
            } else if meta.is_file() {
                if out.len() >= MAX_BUNDLE_FILES {
                    bail!("more than {MAX_BUNDLE_FILES} files");
                }
                *total += meta.len() as usize;
                if *total > MAX_BUNDLE_BYTES {
                    bail!("larger than {MAX_BUNDLE_BYTES} bytes");
                }
                let relative = path.strip_prefix(root).unwrap_or(&path);
                let key: Vec<String> =
                    relative.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
                out.insert(key.join("/"), std::fs::read(&path)?);
            }
        }
        Ok(())
    }
    let mut files = Files::new();
    let mut total = 0;
    walk(directory, directory, &mut files, &mut total)?;
    Ok(files)
}

/// The digest of the files a directory holds now, as the lock would record them.
pub fn directory_digest(directory: &Path) -> String {
    bundle_digest(&dir_files(directory).unwrap_or_default())
}

/// Write `files` into `directory`, creating it. Every path is checked before the first write.
pub fn write_files(directory: &Path, files: &Files) -> anyhow::Result<()> {
    if let Some(bad) = files.keys().find(|p| !safe_relative(p)) {
        bail!("unsafe path in the bundle: {bad:?}");
    }
    for (relative, content) in files {
        let target = directory.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, content)?;
        if relative.split('/').next() == Some("scripts") || relative.ends_with(".sh") {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // A script keeps working after a round trip through a source that drops modes.
                if content.starts_with(b"#!") {
                    let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755));
                }
            }
        }
    }
    Ok(())
}

/// `path -> added | removed | changed`, for what an update would do.
pub fn diff(local: &Files, incoming: &Files) -> BTreeMap<String, String> {
    let mut changed = BTreeMap::new();
    for path in local.keys().chain(incoming.keys()) {
        let status = match (local.get(path), incoming.get(path)) {
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            (Some(a), Some(b)) if a != b => "changed",
            _ => continue,
        };
        changed.insert(path.clone(), status.to_string());
    }
    changed
}

/// "2 added, 1 changed" for a diff.
pub fn count_by_status(changed: &BTreeMap<String, String>) -> String {
    ["added", "removed", "changed"]
        .iter()
        .filter_map(|status| {
            let n = changed.values().filter(|s| s == status).count();
            (n > 0).then(|| format!("{n} {status}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A fresh directory under `base` for a download or a swap; the caller removes it.
pub fn scratch_dir(base: &Path, label: &str) -> anyhow::Result<PathBuf> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    std::fs::create_dir_all(base)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!(".{label}-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Removes a directory when dropped.
pub struct TempDir(pub PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ── local ────────────────────────────────────────────────────────────────────────────────

fn expand_home(identifier: &str) -> PathBuf {
    if let Some(rest) = identifier.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(identifier)
}

/// A local directory as a bundle; `marker` is the file it must hold (`SKILL.md`, `plugin.yaml`).
pub fn fetch_local(identifier: &str, marker: &str) -> anyhow::Result<Bundle> {
    let directory = expand_home(identifier);
    let directory = directory.canonicalize().unwrap_or(directory);
    if !directory.join(marker).is_file() {
        bail!("{} has no {marker}", directory.display());
    }
    let files = dir_files(&directory)?;
    let name = directory.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Bundle {
        name,
        files,
        source: SOURCE_LOCAL.into(),
        identifier: directory.to_string_lossy().into_owned(),
        ..Default::default()
    })
}

/// A path the user means as a directory, rather than a name or a repository path.
pub fn looks_like_path(identifier: &str) -> bool {
    identifier.starts_with("./")
        || identifier.starts_with('/')
        || identifier.starts_with('~')
        || identifier.starts_with("..")
        || expand_home(identifier).is_dir()
}

/// A git URL: `https://...`, `ssh://...`, `git@host:...`, `file://...`, or anything ending in `.git`.
pub fn looks_like_git(identifier: &str) -> bool {
    let url = identifier.split('#').next().unwrap_or(identifier);
    url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("ssh://")
        || url.starts_with("git@")
        || url.starts_with("file://")
        || url.ends_with(".git")
}

// ── git ──────────────────────────────────────────────────────────────────────────────────

fn git_ok(url: &str) -> anyhow::Result<()> {
    if url.is_empty() || url.starts_with('-') || url.contains(char::is_whitespace) {
        bail!("not a git URL: {url:?}");
    }
    if url.starts_with("ext::") || url.contains("::") {
        bail!("git transport helpers ({url}) are not allowed");
    }
    Ok(())
}

/// How long a clone may take.
const CLONE_LIMIT: Duration = Duration::from_secs(300);

/// The commit a checkout sits at, or "" when it is not a git checkout.
pub async fn git_commit(directory: &Path) -> String {
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(directory).args(["rev-parse", "HEAD"]);
    match clite_core::process::run_async(command, None, Duration::from_secs(20)).await {
        Ok(done) if done.success() => String::from_utf8_lossy(&done.stdout).trim().to_string(),
        _ => String::new(),
    }
}

/// `git clone --depth 1 [--branch ref] <url> <dest>`; returns the commit. `.git` is removed.
pub async fn git_clone(url: &str, git_ref: &str, dest: &Path) -> anyhow::Result<String> {
    git_ok(url)?;
    if git_ref.starts_with('-') {
        bail!("not a git ref: {git_ref:?}");
    }
    let mut command = std::process::Command::new("git");
    command
        .args(["-c", "protocol.ext.allow=never", "clone", "--quiet", "--depth", "1"])
        .env("GIT_TERMINAL_PROMPT", "0");
    if !git_ref.is_empty() {
        command.args(["--branch", git_ref]);
    }
    command.arg("--").arg(url).arg(dest);
    let done = clite_core::process::run_async(command, None, CLONE_LIMIT).await;
    let done = done.context("could not run git (is it installed?)")?;
    if done.status.is_none() {
        bail!("git clone took longer than {}s", CLONE_LIMIT.as_secs());
    }
    if !done.success() {
        let stderr: String = String::from_utf8_lossy(&done.stderr).trim().chars().take(300).collect();
        bail!("git clone failed: {stderr}");
    }
    let commit = git_commit(dest).await;
    let _ = std::fs::remove_dir_all(dest.join(".git"));
    Ok(commit)
}

/// `<url>[#<dir>]` split into the URL and the directory inside the repository.
pub fn split_git_identifier(identifier: &str) -> (String, String) {
    match identifier.rsplit_once('#') {
        Some((url, dir)) => (url.to_string(), dir.trim_matches('/').to_string()),
        None => (identifier.to_string(), String::new()),
    }
}

/// Clone `<url>[#<dir>]` into a scratch directory under `scratch` and read `<dir>`.
pub async fn fetch_git(
    identifier: &str,
    git_ref: &str,
    marker: &str,
    scratch: &Path,
) -> anyhow::Result<Bundle> {
    let (url, sub) = split_git_identifier(identifier);
    if !sub.is_empty() && !safe_relative(&sub) {
        bail!("unsafe directory in {identifier:?}");
    }
    let temp = TempDir(scratch_dir(scratch, "clone")?);
    let checkout = temp.0.join("repo");
    let commit = git_clone(&url, git_ref, &checkout).await?;
    let directory = if sub.is_empty() { checkout.clone() } else { checkout.join(&sub) };
    if !directory.join(marker).is_file() {
        bail!("{identifier} has no {marker}");
    }
    let files = dir_files(&directory)?;
    let name = if sub.is_empty() {
        url.trim_end_matches('/').rsplit(['/', ':']).next().unwrap_or("").trim_end_matches(".git").to_string()
    } else {
        sub.rsplit('/').next().unwrap_or("").to_string()
    };
    Ok(Bundle {
        name,
        files,
        source: SOURCE_GIT.into(),
        identifier: identifier.to_string(),
        git_ref: git_ref.to_string(),
        commit,
    })
}

// ── github ───────────────────────────────────────────────────────────────────────────────

/// The GitHub contents API. `GITHUB_TOKEN` is sent only to the API host and GitHub's
/// download host.
#[derive(Debug, Clone)]
pub struct GitHub {
    pub api: String,
    token: Option<String>,
    token_hosts: Vec<String>,
}

fn netloc(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => String::new(),
        },
        Err(_) => String::new(),
    }
}

/// Percent-encode a URL path, keeping `/` (`urllib.parse.quote`).
pub fn quote(text: &str, safe: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || "_.-~".contains(c) || safe.contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn user_agent() -> String {
    format!("clite-rust/{}", clite_core::VERSION)
}

impl GitHub {
    pub fn new(api: &str, token: Option<String>) -> Self {
        let api = api.trim_end_matches('/').to_string();
        let mut token_hosts = vec![netloc(&api)];
        token_hosts.extend(GITHUB_DOWNLOAD_HOSTS.iter().map(|h| h.to_string()));
        GitHub { api, token, token_hosts }
    }

    /// `skills.hub.github_api` (default the public API) and `GITHUB_TOKEN` from `.env`.
    pub fn from_config(paths: &Paths, config: &Config) -> Self {
        let api = config.get_str("skills.hub.github_api");
        let api = if api.trim().is_empty() { DEFAULT_GITHUB_API.to_string() } else { api };
        GitHub::new(&api, paths.secret(GITHUB_TOKEN_ENV))
    }

    async fn open(&self, url: &str, accept: &str, limit: usize) -> anyhow::Result<Vec<u8>> {
        let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
        let mut request = client.get(url).header("User-Agent", user_agent()).header("Accept", accept);
        if let Some(token) = &self.token
            && self.token_hosts.contains(&netloc(url))
        {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = request.send().await.map_err(|e| anyhow::anyhow!("GitHub request failed: {e}"))?;
        let status = response.status().as_u16();
        if status >= 400 {
            let remaining = response.headers().get("X-RateLimit-Remaining").and_then(|v| v.to_str().ok());
            let has_token = self.token.is_some();
            if (status == 403 || status == 429) && remaining == Some("0") {
                let hint = if has_token {
                    String::new()
                } else {
                    format!(" Set {GITHUB_TOKEN_ENV} in .env for 5000 requests an hour instead of 60.")
                };
                bail!("GitHub rate limit reached; it resets within the hour.{hint}");
            }
            if status == 404 {
                let hint = if has_token {
                    String::new()
                } else {
                    format!(" If the repository is private, set {GITHUB_TOKEN_ENV} in .env.")
                };
                bail!("not found on GitHub (check owner, repository, path and ref).{hint}");
            }
            if status == 401 {
                bail!("GitHub refused {GITHUB_TOKEN_ENV}: it is invalid or expired");
            }
            bail!("GitHub request failed: HTTP {status}");
        }
        read_limited(response, limit).await
    }

    /// Download the directory `owner/repo/path[@ref]` names: `(name, files)`, no format check.
    pub async fn fetch_tree(&self, identifier: &str) -> anyhow::Result<(String, Files)> {
        let identifier = identifier.trim();
        let (spec, git_ref) = identifier.split_once('@').unwrap_or((identifier, ""));
        let parts: Vec<&str> = spec.trim_matches('/').split('/').collect();
        if parts.len() < 3 || parts.iter().any(|p| p.is_empty()) {
            bail!("a GitHub identifier looks like owner/repo/path/to/dir (optionally @branch-or-tag)");
        }
        let (owner, repo, path) = (parts[0], parts[1], parts[2..].join("/"));
        let query = if git_ref.is_empty() { String::new() } else { format!("?ref={}", quote(git_ref, "")) };
        let mut files = Files::new();
        let mut total = 0usize;
        let mut pending = vec![(path.clone(), String::new())];
        while let Some((remote, prefix)) = pending.pop() {
            let url = format!("{}/repos/{owner}/{repo}/contents/{}{query}", self.api, quote(&remote, "/"));
            let body = self.open(&url, "application/vnd.github+json", MAX_BUNDLE_BYTES).await?;
            let listing: serde_json::Value = serde_json::from_slice(&body)
                .map_err(|e| anyhow::anyhow!("GitHub sent a response that is not JSON: {e}"))?;
            let Some(entries) = listing.as_array() else {
                bail!("{identifier} is not a directory in {owner}/{repo}");
            };
            for entry in entries {
                if files.len() >= MAX_BUNDLE_FILES {
                    bail!("more than {MAX_BUNDLE_FILES} files");
                }
                let name = entry["name"].as_str().unwrap_or_default();
                if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                    continue;
                }
                match entry["type"].as_str() {
                    Some("dir") => {
                        let sub = entry["path"].as_str().unwrap_or_default().to_string();
                        pending.push((sub, format!("{prefix}{name}/")));
                    }
                    Some("file") => {
                        let Some(download) = entry["download_url"].as_str() else { continue };
                        // The listed size first, so an oversized bundle is refused before downloading.
                        total += entry["size"].as_u64().unwrap_or(0) as usize;
                        if total > MAX_BUNDLE_BYTES {
                            bail!("larger than {MAX_BUNDLE_BYTES} bytes");
                        }
                        let content =
                            self.open(download, "application/octet-stream", MAX_BUNDLE_BYTES).await?;
                        files.insert(format!("{prefix}{name}"), content);
                    }
                    _ => {}
                }
            }
        }
        let name = parts.last().copied().unwrap_or_default().to_string();
        Ok((name, files))
    }

    pub async fn fetch(&self, identifier: &str, marker: &str) -> anyhow::Result<Bundle> {
        let (name, files) = self.fetch_tree(identifier).await?;
        if !files.contains_key(marker) {
            bail!("{identifier} has no {marker}");
        }
        Ok(Bundle {
            name,
            files,
            source: SOURCE_GITHUB.into(),
            identifier: identifier.into(),
            ..Default::default()
        })
    }
}

/// The body of a response, refusing one larger than `limit` bytes.
pub(crate) async fn read_limited(response: reqwest::Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    use futures::StreamExt;
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("download failed: {e}"))?;
        body.extend_from_slice(&chunk);
        if body.len() > limit {
            bail!("larger than {limit} bytes");
        }
    }
    Ok(body)
}

/// GET a small text document (an index) over http(s).
pub async fn read_url(url: &str, github: &GitHub) -> anyhow::Result<String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
    let mut request = client.get(url).header("User-Agent", user_agent()).header("Accept", "application/json");
    if let Some(token) = &github.token
        && GITHUB_DOWNLOAD_HOSTS.contains(&netloc(url).as_str())
    {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = request.send().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    if !response.status().is_success() {
        bail!("HTTP {}", response.status().as_u16());
    }
    let body = read_limited(response, MAX_BUNDLE_BYTES).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}
