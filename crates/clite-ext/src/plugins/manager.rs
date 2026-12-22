//! Plugin discovery, loading, enable/disable and install (port of `plugins/manager.py`).
//!
//! Sources, in the order they are scanned (a later one replaces an earlier plugin of the same
//! name):
//!
//! 1. user     `<home>/plugins/<name>/`
//! 2. project  `./.clite/plugins/<name>/` (only with `CLITE_ENABLE_PROJECT_PLUGINS=1`)
//!
//! Loading is opt-in: a plugin loads only when it is listed in `plugins.enabled`, and
//! `plugins.disabled` always wins.
//!
//! What a plugin contributes here: the shell hooks under `hooks:` in its `plugin.yaml` (the
//! same format as `hooks:` in `config.yaml`; a relative program path is resolved inside the
//! plugin; enabling the plugin is the consent, as it is for a plugin's code in C-lite) and its
//! `skills/` directory. C-lite's Python plugins run `register(ctx)`; this runtime does not run
//! Python, so a plugin that has only Python code is reported with that error rather than loaded.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use clite_core::hooks::{Hook, bus_for};
use clite_core::{Config, FileLock, NamedLocks, Paths};
use clite_cron::discovery::Discoverer;
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use super::manifest::{
    KIND_EXCLUSIVE, ManifestError, PluginManifest, RESERVED_DIRS, load_manifest, validate_plugin_name,
};
use super::shell_hooks::{self, SHELL_HOOKS_OWNER, ShellHook};
use crate::whole::remove_directory;

pub const SOURCE_USER: &str = "user";
pub const SOURCE_PROJECT: &str = "project";
pub const PROJECT_PLUGINS_ENV: &str = "CLITE_ENABLE_PROJECT_PLUGINS";
pub const PROJECT_DIRNAME: &str = ".clite";

#[derive(Debug, Clone, PartialEq)]
pub struct PluginInfo {
    pub manifest: PluginManifest,
    pub source: String,
    pub path: PathBuf,
    /// loaded | not_enabled | disabled | error
    pub status: String,
    pub error: String,
    /// What it added when loaded ("hook pre_tool_call: ./guard.sh", "skills: <dir>").
    pub added: Vec<String>,
}

impl PluginInfo {
    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    pub fn summary(&self) -> Value {
        json!({
            "name": self.name(),
            "version": self.manifest.version,
            "description": self.manifest.description,
            "kind": self.manifest.kind,
            "source": self.source,
            "status": self.status,
            "error": self.error,
            "path": self.path.to_string_lossy(),
        })
    }

    /// The shell hooks its manifest declares.
    pub fn hooks(&self) -> Vec<ShellHook> {
        match self.manifest.raw.get("hooks") {
            Some(section) => shell_hooks::parse_section(section, Some(&self.path)),
            None => Vec::new(),
        }
    }

    /// The commands its manifest declares under `discoverers:` (work for the autonomous loop).
    pub fn discoverers(&self) -> Vec<ShellHook> {
        super::discoverers::parse_discoverers(self.manifest.raw.get("discoverers"), &self.path)
    }

    /// Its `skills/` directory, when it has one.
    pub fn skills_dir(&self) -> Option<PathBuf> {
        let dir = self.path.join("skills");
        dir.is_dir().then_some(dir)
    }

    /// Whether it carries C-lite (Python) plugin code.
    pub fn has_python_code(&self) -> bool {
        self.path.join("__init__.py").is_file()
    }
}

struct HomeState {
    plugins: BTreeMap<String, PluginInfo>,
    pending_shell_hooks: Vec<ShellHook>,
}

static STATES: Lazy<Mutex<HashMap<PathBuf, HomeState>>> = Lazy::new(Default::default);

pub fn plugins_dir(paths: &Paths) -> PathBuf {
    paths.home.join("plugins")
}

fn project_plugins_enabled() -> bool {
    std::env::var(PROJECT_PLUGINS_ENV)
        .is_ok_and(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
}

fn scan_directory(root: &Path, source: &str, out: &mut BTreeMap<String, PluginInfo>) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    for dir in dirs {
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.starts_with('.') || name.starts_with('_') || RESERVED_DIRS.contains(&name.as_str()) {
            continue;
        }
        if !dir.join("plugin.yaml").is_file() {
            continue;
        }
        match load_manifest(&dir) {
            Ok(manifest) => {
                out.insert(
                    manifest.name.clone(),
                    PluginInfo {
                        manifest,
                        source: source.into(),
                        path: dir,
                        status: "not_enabled".into(),
                        error: String::new(),
                        added: Vec::new(),
                    },
                );
            }
            Err(e) => tracing::warn!("skipping plugin at {}: {e}", dir.display()),
        }
    }
}

/// Every plugin found, before any is loaded.
pub fn discover(paths: &Paths, cwd: &Path) -> BTreeMap<String, PluginInfo> {
    let mut plugins = BTreeMap::new();
    scan_directory(&plugins_dir(paths), SOURCE_USER, &mut plugins);
    if project_plugins_enabled() {
        scan_directory(&cwd.join(PROJECT_DIRNAME).join("plugins"), SOURCE_PROJECT, &mut plugins);
    }
    plugins
}

fn gate(info: &PluginInfo, config: &Config) -> &'static str {
    if config.get_list("plugins.disabled").iter().any(|n| n == info.name()) {
        return "disabled";
    }
    if config.get_list("plugins.enabled").iter().any(|n| n == info.name()) {
        return "load";
    }
    "not_enabled"
}

/// What the loaded plugins and `config.yaml` have running in this process.
#[derive(Default)]
struct Running {
    hooks: Vec<Hook>,
    discoverers: Vec<(String, Discoverer)>,
}

/// Load `info`: what it brings goes into `running`, how it went into its status.
fn load(paths: &Paths, info: &mut PluginInfo, hook_limit: Option<Duration>, running: &mut Running) {
    let missing: Vec<String> =
        info.manifest.requires_env.iter().filter(|v| paths.secret(v).is_none()).cloned().collect();
    if !missing.is_empty() {
        info.status = "error".into();
        info.error = format!("missing environment variable(s): {}", missing.join(", "));
        return;
    }
    let hooks = info.hooks();
    let discoverers = info.discoverers();
    let skills = info.skills_dir();
    let page = !info.manifest.dashboard_page.is_empty();
    if hooks.is_empty() && discoverers.is_empty() && skills.is_none() && !page && info.has_python_code() {
        info.status = "error".into();
        info.error = "a Python plugin: its register(ctx) runs only in C-lite (Python); declare `hooks:` or \
                      `discoverers:` in plugin.yaml for this runtime"
            .into();
        return;
    }
    running.hooks.extend(shell_hooks::for_bus(info.name(), &hooks, hook_limit));
    info.added = hooks.iter().map(|h| format!("hook {}: {}", h.event, h.command)).collect();
    info.added.extend(discoverers.iter().map(|d| format!("discoverer: {}", d.command)));
    running.discoverers.extend(super::discoverers::source(paths, info.name(), discoverers));
    if let Some(dir) = skills {
        info.added.push(format!("skills: {}", dir.display()));
    }
    if page {
        info.added.push(format!("dashboard page: {}", info.manifest.dashboard_page));
    }
    info.status = "loaded".into();
    info.error = String::new();
}

/// One load of a home at a time: whoever comes second finds what the first one did.
static LOADING: NamedLocks<Mutex<()>> = NamedLocks::new();

/// Discover, then load every plugin the config enables, and register the approved shell hooks
/// from `config.yaml`. What an earlier load of this home registered is replaced in one step, so
/// a tool call made meanwhile still meets its guards.
pub fn load_all(paths: &Paths, config: &Config, cwd: &Path) -> Vec<PluginInfo> {
    let lock = LOADING.of(&paths.home.to_string_lossy());
    let _one = lock.lock().unwrap_or_else(PoisonError::into_inner);
    load_now(paths, config, cwd)
}

fn load_now(paths: &Paths, config: &Config, cwd: &Path) -> Vec<PluginInfo> {
    let timeout = config.get_f64("plugins.hook_callback_timeout").unwrap_or(30.0);
    let hook_limit = (timeout > 0.0).then(|| clite_core::seconds(timeout));
    let mut plugins = discover(paths, cwd);
    let mut running = Running::default();
    let mut active_categories: HashMap<String, String> = HashMap::new();
    for (name, info) in plugins.iter_mut() {
        match gate(info, config) {
            "load" => {
                let category = info.manifest.category.clone();
                if info.manifest.kind == KIND_EXCLUSIVE {
                    if let Some(active) = active_categories.get(&category) {
                        info.status = "error".into();
                        info.error = format!(
                            "another {KIND_EXCLUSIVE} plugin of category '{category}' is already active: {active}. \
                             Disable one of them."
                        );
                        continue;
                    }
                    active_categories.insert(category, name.clone());
                }
                load(paths, info, hook_limit, &mut running);
            }
            other => info.status = other.into(),
        }
    }
    let (approved, pending) = shell_hooks::by_approval(paths, config);
    running.hooks.extend(shell_hooks::for_bus(SHELL_HOOKS_OWNER, &approved, hook_limit));

    let list: Vec<PluginInfo> = plugins.values().cloned().collect();
    let mut states = STATES.lock().unwrap();
    let previous = states.get(&paths.home).map(|s| s.plugins.keys().cloned().collect()).unwrap_or_default();
    bus_for(&paths.home).set_timeout(hook_limit);
    run(paths, previous, running);
    states.insert(paths.home.clone(), HomeState { plugins, pending_shell_hooks: pending });
    list
}

/// Let `running` take the place of what the plugins named in `previous`, those it names itself
/// and `config.yaml` have registered.
fn run(paths: &Paths, previous: Vec<String>, running: Running) {
    let sources: Vec<String> =
        previous.iter().map(|p| super::discoverers::registered_name(paths, p)).collect();
    clite_cron::discovery::replace_discoverers(&sources, running.discoverers);
    let mut owners = previous;
    owners.extend(running.hooks.iter().map(|h| h.plugin.clone()));
    owners.push(SHELL_HOOKS_OWNER.to_string());
    bus_for(&paths.home).replace(&owners, running.hooks);
}

/// Load once per home and process.
pub fn ensure_loaded(paths: &Paths, config: &Config, cwd: &Path) {
    let loaded = || STATES.lock().unwrap().contains_key(&paths.home);
    if loaded() {
        return;
    }
    let lock = LOADING.of(&paths.home.to_string_lossy());
    let _one = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if !loaded() {
        load_now(paths, config, cwd);
    }
}

/// Stop what a loaded plugin has running: its files are about to be replaced or removed, and
/// nobody has agreed to the new ones.
pub(crate) fn unload(paths: &Paths, name: &str) {
    let mut states = STATES.lock().unwrap();
    if let Some(info) = states.get_mut(&paths.home).and_then(|s| s.plugins.get_mut(name)) {
        info.status = "not_enabled".into();
        info.added.clear();
    }
    bus_for(&paths.home).unregister_plugin(name);
    clite_cron::discovery::unregister_discoverer(&super::discoverers::registered_name(paths, name));
}

/// Held while the installed plugins (`<home>/plugins`) are changed, across processes.
pub(crate) fn changing(paths: &Paths) -> std::io::Result<FileLock> {
    FileLock::acquire(&super::hub::hub_dir(paths).join(".lock"))
}

/// The plugins of this home as last loaded (discovered now when nothing was loaded).
pub fn list_plugins(paths: &Paths, cwd: &Path) -> Vec<PluginInfo> {
    if let Some(state) = STATES.lock().unwrap().get(&paths.home) {
        return state.plugins.values().cloned().collect();
    }
    discover(paths, cwd).into_values().collect()
}

/// Configured shell hooks still waiting for `hooks approve` at the last load.
pub fn pending_shell_hooks(paths: &Paths) -> Vec<ShellHook> {
    STATES.lock().unwrap().get(&paths.home).map(|s| s.pending_shell_hooks.clone()).unwrap_or_default()
}

/// The `skills/` directories of the loaded plugins, for the skill roots.
pub fn plugin_skill_dirs(paths: &Paths) -> Vec<PathBuf> {
    STATES
        .lock()
        .unwrap()
        .get(&paths.home)
        .map(|s| {
            s.plugins.values().filter(|p| p.status == "loaded").filter_map(PluginInfo::skills_dir).collect()
        })
        .unwrap_or_default()
}

/// Forget what was loaded for this home (tests).
pub fn reset(paths: &Paths) {
    if let Some(state) = STATES.lock().unwrap().remove(&paths.home) {
        run(paths, state.plugins.into_keys().collect(), Running::default());
    }
}

// ── enable / disable / install ───────────────────────────────────────────────────────────

/// Record the user's choice in config.yaml (`plugins.enabled` / `plugins.disabled`).
pub fn set_plugin_enabled(paths: &Paths, name: &str, enabled: bool) -> anyhow::Result<()> {
    Config::update_file(&paths.config_file(), |c| {
        let mut on: Vec<String> = c.get_list("plugins.enabled").into_iter().filter(|n| n != name).collect();
        let mut off: Vec<String> = c.get_list("plugins.disabled").into_iter().filter(|n| n != name).collect();
        if enabled {
            on.push(name.to_string())
        } else {
            off.push(name.to_string())
        }
        let seq = |v: Vec<String>| {
            serde_yaml::Value::Sequence(v.into_iter().map(serde_yaml::Value::String).collect())
        };
        c.set("plugins.enabled", seq(on));
        c.set("plugins.disabled", seq(off));
    })?;
    Ok(())
}

/// Remove a plugin installed under `<home>/plugins`, and only there. A symlinked plugin
/// directory is refused rather than followed.
pub fn remove_plugin(paths: &Paths, name: &str) -> bool {
    let Ok(name) = validate_plugin_name(name) else { return false };
    let root = plugins_dir(paths);
    let target = root.join(&name);
    let Ok(meta) = std::fs::symlink_metadata(&target) else { return false };
    if !meta.is_dir() || !target.join("plugin.yaml").is_file() {
        return false;
    }
    match (target.canonicalize(), root.canonicalize()) {
        (Ok(t), Ok(r)) if t.parent() == Some(r.as_path()) => {}
        _ => return false,
    }
    let Ok(_one) = changing(paths) else { return false };
    unload(paths, &name);
    remove_directory(&target).is_ok()
}

const HOOK_SCRIPT: &str = r#"#!/bin/sh
# A pre_tool_call hook: the event arrives as one JSON object on stdin.
# Print {"decision": "block", "reason": "..."} to refuse the call, or nothing to allow it.
payload=$(cat)
case "$payload" in
  *'"rm -rf /'*) echo '{"decision": "block", "reason": "refusing to delete the root directory"}' ;;
esac
exit 0
"#;

/// Start a plugin from a small working one: `plugin.yaml` with one hook and its script.
pub fn new_plugin(
    paths: &Paths,
    name: &str,
    description: &str,
    dir: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let name = validate_plugin_name(name).map_err(|e| anyhow::anyhow!("{e}"))?;
    let root = dir.map(Path::to_path_buf).unwrap_or_else(|| plugins_dir(paths));
    let target = root.join(&name);
    if target.exists() {
        anyhow::bail!("{} already exists", target.display());
    }
    std::fs::create_dir_all(&target)?;
    let description =
        if description.is_empty() { format!("The {name} plugin") } else { description.to_string() };
    let manifest = format!(
        "name: {name}\nversion: 0.1.0\ndescription: {}\nkind: standalone\nmanifest_version: 1\n\
         provides_hooks: [pre_tool_call]\nhooks:\n  pre_tool_call:\n    - command: ./hooks/guard.sh\n      \
         matcher: terminal\n      timeout: 10\n",
        serde_json::to_string(&description)?
    );
    std::fs::write(target.join("plugin.yaml"), manifest)?;
    std::fs::create_dir_all(target.join("hooks"))?;
    let script = target.join("hooks").join("guard.sh");
    std::fs::write(&script, HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(target)
}

/// What `plugins check` reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CheckReport {
    pub path: PathBuf,
    pub manifest: Option<PluginManifest>,
    pub added: Vec<String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl CheckReport {
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Read a plugin the way loading would, registering nothing.
pub fn check_plugin(dir: &Path) -> CheckReport {
    let mut report = CheckReport { path: dir.to_path_buf(), ..Default::default() };
    let manifest = match load_manifest(dir) {
        Ok(m) => m,
        Err(ManifestError(e)) => {
            report.errors.push(e);
            return report;
        }
    };
    let declared = manifest.raw.get("hooks").cloned().unwrap_or(Value::Null);
    let declared_count: usize =
        declared.as_object().map(|m| m.values().map(|v| v.as_array().map_or(1, Vec::len)).sum()).unwrap_or(0);
    let hooks = shell_hooks::parse_section(&declared, Some(dir));
    if hooks.len() < declared_count {
        report.errors.push(format!(
            "{} of {declared_count} hook entries are not valid (unknown event, no command, or a bad matcher)",
            declared_count - hooks.len()
        ));
    }
    for hook in &hooks {
        report.added.push(format!("hook {}: {}", hook.event, hook.command));
        if let Ok(argv) = shell_words::split(&hook.command)
            && let Some(program) = argv.first()
            && program.contains('/')
            && !program.starts_with('~')
        {
            let path =
                if Path::new(program).is_absolute() { PathBuf::from(program) } else { dir.join(program) };
            if !path.is_file() {
                report.errors.push(format!("hook command {program} does not exist"));
            }
        }
        if !manifest.provides_hooks.is_empty() && !manifest.provides_hooks.contains(&hook.event) {
            report.warnings.push(format!("{} is not listed in provides_hooks", hook.event));
        }
    }
    if dir.join("skills").is_dir() {
        report.added.push(format!("skills: {}", dir.join("skills").display()));
    }
    if dir.join("__init__.py").is_file() {
        report.warnings.push("its Python code (register(ctx)) runs only in C-lite (Python)".into());
    }
    if !manifest.provides_tools.is_empty() {
        report.warnings.push(format!(
            "provides_tools ({}) need Python code; this runtime adds no tools from a plugin",
            manifest.provides_tools.join(", ")
        ));
    }
    report.manifest = Some(manifest);
    report
}
