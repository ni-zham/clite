//! Where the protected things live, and the path guards of the file tools (port of
//! `tools/file_safety.py`, adapted to clite-rust).
//!
//! The agent must not be able to edit its own credentials or settings: a prompt-injected page
//! that talks the model into `write_file ~/.clite-rust/.env`, or into adding itself to the
//! command allowlist, would otherwise escalate without ever touching the terminal gate.
//!
//! Every home of the agent counts: clite-rust's active home, its default root (and each
//! profile's), and the Python C-lite home it reads secrets from. C-lite's own code is never
//! written by the agent, in any mode: the running clite-rust executable, the clite-rust source
//! tree it was built from, anything under a C-lite checkout that holds `clite-rust/Cargo.toml`,
//! and an installed Python C-lite found on `PATH`.
//!
//! Reading is guarded more narrowly: only files whose whole purpose is to hold credentials.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use clite_core::ToolContext;
use clite_core::paths::{HOME_DIRNAME, HOME_ENV, LEGACY_HOME_DIRNAME, LEGACY_HOME_ENV, Paths};

use super::shell::normpath;

/// Files in each of the agent's homes that hold its credentials and its policy, as paths inside
/// that home. The command gate guards the same list.
pub const PROTECTED_PATHS: &[&str] = &[
    ".env",
    "config.yaml",
    "auth.json",
    "mcp-auth.json",
    "tokens.json",
    "shell-hooks-allowlist.json",
    "gateway/pairing.json",
    // Who may send work, and the work a restart goes on with, under the sender's policy.
    "a2a/tokens.json",
    "a2a/tasks",
    "cron/scripts",
    "integrity.json",
    "cron/autonomy/STOP",
];
/// The subset that holds secrets. config.yaml references secrets by name only.
const CREDENTIAL_PATHS: &[&str] = &[".env", "auth.json", "mcp-auth.json", "tokens.json"];
/// Written only by clite-rust itself: the session database (a file tool writing it would
/// corrupt or forge history). Reading stays open, as in the Python gate.
const WRITE_ONLY_BY_AGENT: &[&str] = &["state.db", "state.db-wal", "state.db-shm", "state.db-journal"];
const HOME_RELATIVE_DENY: &[&str] =
    &[".ssh", ".gnupg", ".aws", ".kube", ".docker/config.json", ".netrc", ".npmrc", ".pypirc"];
const SYSTEM_PREFIXES: &[&str] = &["/etc", "/boot", "/usr", "/bin", "/sbin", "/lib", "/sys", "/proc", "/dev"];

/// The words that name the Python C-lite and clite-rust on a command line.
const OWN_NAMES: &[&str] = &["clite", "c-lite", "clite-rust"];

/// What the gate protects, worked out once per check from the tool context.
pub struct Scope {
    /// The user's home directory as `_path_text` writes it (`/home/me`).
    pub user_home: Option<String>,
    pub user_home_path: Option<PathBuf>,
    /// Every agent home: active, default root, legacy.
    pub homes: Vec<PathBuf>,
    /// Where profiles live: `<root>/profiles` of each root.
    pub profiles_roots: Vec<PathBuf>,
    /// Directory names of the homes inside the user's home (`.clite-rust`, `.clite`).
    pub home_dirnames: Vec<String>,
    /// Variables that name a home, and the home each names.
    pub home_envs: Vec<(String, PathBuf)>,
    /// Names the agent's own command line runs under.
    pub own_names: Vec<String>,
    /// C-lite's code (absolute, normalised; configured and resolved spellings).
    pub core_roots: Vec<PathBuf>,
    /// Files that guard the code: the seal and the stop switch of every home.
    pub guard_files: Vec<PathBuf>,
    /// Look for a C-lite checkout above a path on disk (off in hermetic tests).
    pub detect_checkouts: bool,
    /// Auto mode with a person there and self-heal on: the file tools may edit C-lite's source
    /// (every edit is checkpointed, and [`crate::self_heal`] puts it back when the code no
    /// longer builds). The running program, the guard files and shell writes into the source
    /// stay refused.
    pub source_edits: bool,
    checkout_cache: Mutex<HashMap<String, bool>>,
}

impl Scope {
    /// The scope of a tool call.
    pub fn from_ctx(ctx: &ToolContext) -> Scope {
        let legacy = ctx.paths.legacy_home.clone().or_else(default_legacy_home);
        let mut scope = Scope::new(
            dirs::home_dir(),
            ctx.paths.home.clone(),
            vec![ctx.paths.home.clone(), Paths::default_root()],
            legacy,
            static_core_roots().to_vec(),
        );
        scope.detect_checkouts = true;
        scope.source_edits = crate::self_heal::source_edits_allowed(ctx);
        scope
    }

    /// A scope from explicit parts (tests, and [`Scope::from_ctx`]).
    pub fn new(
        user_home: Option<PathBuf>,
        active_home: PathBuf,
        rust_homes: Vec<PathBuf>,
        legacy_home: Option<PathBuf>,
        core_roots: Vec<PathBuf>,
    ) -> Scope {
        let mut homes: Vec<PathBuf> = Vec::new();
        let push = |homes: &mut Vec<PathBuf>, p: PathBuf| {
            let p = lexical(&p);
            if !homes.contains(&p) {
                homes.push(p);
            }
        };
        for h in rust_homes {
            push(&mut homes, h);
        }
        if let Some(l) = &legacy_home {
            push(&mut homes, l.clone());
        }
        let mut profiles_roots = vec![lexical(&Paths::default_root()).join("profiles")];
        if let Some(l) = &legacy_home {
            profiles_roots.push(lexical(l).join("profiles"));
        }
        let mut home_envs = vec![(HOME_ENV.to_string(), active_home.clone())];
        if let Some(l) = &legacy_home {
            home_envs.push((LEGACY_HOME_ENV.to_string(), l.clone()));
        }
        let mut guard_files = Vec::new();
        for home in &homes {
            guard_files.push(home.join("integrity.json"));
            guard_files.push(home.join("cron").join("autonomy").join("STOP"));
        }
        let mut own_names: Vec<String> = OWN_NAMES.iter().map(|s| s.to_string()).collect();
        let program = clite_core::process::own_program();
        if let Some(name) = program.ok().and_then(|p| p.file_name().map(|n| n.to_owned())) {
            let name = name.to_string_lossy().to_lowercase();
            // A test harness binary is not a name the model would type; keep real ones only.
            if name.starts_with("clite") && !own_names.contains(&name) {
                own_names.push(name);
            }
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in core_roots {
            for p in [lexical(&root), resolve(&root)] {
                if !roots.contains(&p) {
                    roots.push(p);
                }
            }
        }
        Scope {
            user_home: user_home.as_ref().map(|h| path_text(&h.to_string_lossy())),
            user_home_path: user_home,
            homes,
            profiles_roots,
            home_dirnames: vec![HOME_DIRNAME.to_string(), LEGACY_HOME_DIRNAME.to_string()],
            home_envs,
            own_names,
            core_roots: roots,
            guard_files,
            detect_checkouts: false,
            source_edits: false,
            checkout_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Every home, configured and resolved (symlinks followed).
    pub fn home_variants(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for home in &self.homes {
            for p in [home.clone(), resolve(home)] {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }

    /// The code and guard paths as text, for matching inside a command.
    pub fn core_texts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in self.core_roots.iter().chain(self.guard_files.iter()) {
            let t = path_text(&p.to_string_lossy());
            if t != "/" && !out.contains(&t) {
                out.push(t);
            }
        }
        out
    }

    /// Whether the absolute, normalised `path` is inside C-lite's code or is a guard file.
    pub fn in_core(&self, path: Option<&str>) -> bool {
        let Some(path) = path else { return false };
        if self.core_texts().iter().any(|root| path == root || path.starts_with(&format!("{root}/"))) {
            return true;
        }
        self.detect_checkouts && self.checkout_above(path).is_some()
    }

    /// A C-lite checkout that holds `path`: a directory containing `clite-rust/Cargo.toml`
    /// (the repository holding both C-lite versions), or a clite-rust workspace itself.
    pub fn checkout_above(&self, path: &str) -> Option<String> {
        let mut current = normpath(path);
        if !current.starts_with('/') {
            return None;
        }
        loop {
            let cached = self.checkout_cache.lock().ok().and_then(|c| c.get(&current).copied());
            let is_checkout = match cached {
                Some(v) => v,
                None => {
                    let v = self.is_checkout(&current);
                    if let Ok(mut c) = self.checkout_cache.lock() {
                        c.insert(current.clone(), v);
                    }
                    v
                }
            };
            if is_checkout {
                return Some(current);
            }
            match current.rfind('/') {
                Some(0) if current.len() > 1 => current = "/".into(),
                Some(i) if i > 0 => current.truncate(i),
                _ => return None,
            }
        }
    }

    fn is_checkout(&self, dir: &str) -> bool {
        if dir == "/" || self.user_home.as_deref() == Some(dir) {
            return false;
        }
        let d = Path::new(dir);
        let repository = d.join("clite-rust").join("Cargo.toml").is_file()
            && (d.join("pyproject.toml").is_file()
                || d.join("src").join("clite").is_dir()
                || d.join(".git").exists());
        repository || is_rust_workspace(d)
    }
}

fn is_rust_workspace(d: &Path) -> bool {
    d.join("Cargo.toml").is_file()
        && d.join("crates").join("clite-core").join("Cargo.toml").is_file()
        && d.join("crates").join("clite-tools").join("Cargo.toml").is_file()
}

fn default_legacy_home() -> Option<PathBuf> {
    match std::env::var(LEGACY_HOME_ENV) {
        Ok(v) if !v.trim().is_empty() => Some(expand_user(v.trim())),
        _ => dirs::home_dir().map(|h| h.join(LEGACY_HOME_DIRNAME)),
    }
}

/// Where C-lite's own code is, found once per process.
fn static_core_roots() -> &'static [PathBuf] {
    static ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut add = |p: PathBuf| {
            if !roots.contains(&p) {
                roots.push(p);
            }
        };
        let mut workspaces: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = clite_core::process::own_program() {
            add(exe.clone());
            if let Ok(real) = std::fs::canonicalize(&exe) {
                add(real.clone());
                for dir in real.ancestors().skip(1) {
                    if is_rust_workspace(dir) {
                        workspaces.push(dir.to_path_buf());
                        break;
                    }
                }
            }
        }
        // The workspace this crate was built from, when it is still there.
        let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        if let Ok(built) = std::fs::canonicalize(built)
            && is_rust_workspace(&built)
            && !workspaces.contains(&built)
        {
            workspaces.push(built);
        }
        for workspace in workspaces {
            if let Some(parent) = workspace.parent() {
                let repository = parent.join("clite-rust").join("Cargo.toml").is_file()
                    && (parent.join("pyproject.toml").is_file() || parent.join("src").join("clite").is_dir());
                if repository {
                    add(parent.to_path_buf());
                }
            }
            add(workspace);
        }
        for p in python_clite_roots() {
            add(p);
        }
        roots
    })
}

/// An installed Python C-lite: the `clite` on `PATH`, the virtual environment it runs from,
/// and the source checkout beside that environment.
fn python_clite_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(path) = std::env::var_os("PATH") else { return out };
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("clite");
        if !candidate.is_file() {
            continue;
        }
        let Ok(real) = std::fs::canonicalize(&candidate) else { continue };
        // Only a Python entry point: its venv holds the package.
        let Some(bin) = real.parent() else { continue };
        let Some(venv) = bin.parent() else { continue };
        if !venv.join("pyvenv.cfg").is_file() {
            continue;
        }
        out.push(real.clone());
        if let Ok(lib) = std::fs::read_dir(venv.join("lib")) {
            for entry in lib.flatten() {
                let package = entry.path().join("site-packages").join("clite");
                if package.is_dir() {
                    out.push(package);
                }
            }
        }
        if let Some(checkout) = venv.parent()
            && checkout.join("pyproject.toml").is_file()
            && checkout.join("src").join("clite").is_dir()
        {
            out.push(checkout.to_path_buf());
        }
    }
    out
}

/// `~` and `~/...` expanded with the user's home.
pub fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(h) = dirs::home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(path)
}

/// `path` made absolute and normalised without touching the disk.
pub fn lexical(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    PathBuf::from(normpath(&absolute.to_string_lossy()))
}

/// `Path.resolve(strict=False)`: absolute, normalised, with the symlinks of the part that
/// exists followed.
pub fn resolve(path: &Path) -> PathBuf {
    let absolute = lexical(path);
    let mut existing = absolute.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match existing.file_name() {
            Some(name) => {
                rest.push(name.to_owned());
                existing.pop();
            }
            None => return absolute,
        }
    }
}

/// `_path_text`: backslashes as slashes, `C:/` as `/c:`, normalised.
pub fn path_text(path: &str) -> String {
    let mut path = path.replace('\\', "/");
    let b = path.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/' {
        path = format!("/{}", path.to_lowercase());
    }
    normpath(&path)
}

/// Whether the resolved `target` lies inside the working directory `cwd`.
pub(crate) fn inside_workspace(target: &Path, cwd: &Path) -> bool {
    is_within(target, cwd)
}

fn is_within(path: &Path, parent: &Path) -> bool {
    path.starts_with(resolve(parent)) || path.starts_with(lexical(parent))
}

fn relative_parts(path: &Path, parent: &Path) -> Option<Vec<String>> {
    let rel = path.strip_prefix(resolve(parent)).or_else(|_| path.strip_prefix(lexical(parent))).ok()?;
    Some(
        rel.components()
            .filter_map(|c| match c {
                Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect(),
    )
}

pub(crate) fn resolve_target(path: &Path, cwd: &Path) -> PathBuf {
    let expanded = expand_user(&path.to_string_lossy());
    let absolute = if expanded.is_absolute() { expanded } else { cwd.join(expanded) };
    resolve(&absolute)
}

/// The source tree of C-lite's code that holds `target` (a workspace or checkout directory, not
/// the program file), or `None`.
pub fn source_root(target: &Path, scope: &Scope) -> Option<PathBuf> {
    for root in &scope.core_roots {
        if root.is_dir() && relative_parts(target, root).is_some() {
            return Some(root.clone());
        }
    }
    if scope.detect_checkouts {
        return scope.checkout_above(&target.to_string_lossy()).map(PathBuf::from);
    }
    None
}

/// `path` inside C-lite's own code, as the root's name plus the path in it.
pub fn core_path(target: &Path, scope: &Scope) -> Option<String> {
    if scope.source_edits && source_root(target, scope).is_some() && !is_build_output(target) {
        // Its source, in auto mode: checkpointed and healed (see [`Scope::source_edits`]).
        return None;
    }
    for root in &scope.core_roots {
        if let Some(parts) = relative_parts(target, root) {
            let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            return Some(if parts.is_empty() { name } else { format!("{name}/{}", parts.join("/")) });
        }
    }
    let text = target.to_string_lossy();
    if scope.detect_checkouts
        && let Some(checkout) = scope.checkout_above(&text)
    {
        let rel = text.strip_prefix(&checkout).unwrap_or("").trim_start_matches('/');
        let name =
            Path::new(&checkout).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Some(if rel.is_empty() { name } else { format!("{name}/{rel}") });
    }
    None
}

/// Inside a `target/` build directory: where the running program is built, never edited.
fn is_build_output(target: &Path) -> bool {
    target.components().any(|c| c.as_os_str() == "target")
}

/// Which protected file `target` is, as its path inside the home it belongs to.
pub fn protected_path(target: &Path, scope: &Scope) -> Option<String> {
    protected_in(target, scope, PROTECTED_PATHS)
}

fn protected_in(target: &Path, scope: &Scope, list: &[&str]) -> Option<String> {
    let mut inside: Vec<Vec<String>> = Vec::new();
    for home in &scope.homes {
        if let Some(parts) = relative_parts(target, home) {
            if parts.len() >= 3 && parts[0].to_lowercase() == "profiles" {
                inside.push(parts[2..].to_vec());
            }
            inside.push(parts);
        }
    }
    for root in &scope.profiles_roots {
        if let Some(parts) = relative_parts(target, root) {
            inside.push(parts.into_iter().skip(1).collect());
        }
    }
    let names: Vec<String> = inside.iter().map(|p| p.join("/").to_lowercase()).collect();
    list.iter()
        .find(|name| {
            let name = name.to_lowercase();
            names.iter().any(|v| *v == name || v.starts_with(&format!("{name}/")))
        })
        .map(|s| s.to_string())
}

/// Why `path` (relative to `cwd`) may not be written, or `None`.
pub fn write_denied_reason(path: &Path, cwd: &Path, scope: &Scope) -> Option<String> {
    let target = resolve_target(path, cwd);
    if let Some(core) = core_path(&target, scope) {
        return Some(format!(
            "{core} is C-lite's own code; outside auto mode it is not changed from inside the agent (in auto mode \
             the file tools may edit its source, and self-heal puts the edits back if the code stops building). A \
             model provider, its models and its API key are settings, not code: add them with the provider_add tool"
        ));
    }
    if let Some(name) = protected_path(&target, scope) {
        return Some(format!(
            "{name} holds this agent's own credentials or settings, which the file tools do not write. To add a \
             model provider or its API key (the /model picker), use the provider_add tool; any other setting is \
             changed with a terminal command, which auto mode runs without asking"
        ));
    }
    if let Some(name) = protected_in(&target, scope, WRITE_ONLY_BY_AGENT) {
        return Some(format!("{name} is this agent's session database; only the agent itself writes it"));
    }
    if let Some(home) = &scope.user_home_path {
        for relative in HOME_RELATIVE_DENY {
            if is_within(&target, &home.join(relative)) {
                return Some(format!("~/{relative} holds credentials"));
            }
        }
    }
    if cfg!(unix) {
        for prefix in SYSTEM_PREFIXES {
            if is_within(&target, Path::new(prefix)) {
                return Some(format!("{prefix} is a system directory"));
            }
        }
    }
    None
}

/// Why `path` (relative to `cwd`) may not be read by the file tools, or `None`.
pub fn read_denied_reason(path: &Path, cwd: &Path, scope: &Scope) -> Option<String> {
    let target = resolve_target(path, cwd);
    if let Some(name) = protected_path(&target, scope)
        && CREDENTIAL_PATHS.contains(&name.as_str())
    {
        return Some(format!("{name} holds this agent's credentials"));
    }
    if let Some(home) = &scope.user_home_path {
        for relative in HOME_RELATIVE_DENY {
            if is_within(&target, &home.join(relative)) {
                return Some(format!("~/{relative} holds credentials"));
            }
        }
    }
    None
}
