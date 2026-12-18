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
use std::sync::Mutex;
use std::time::Duration;

use clite_core::hooks::bus_for;
use clite_core::{Config, Paths};
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use super::manifest::{
    KIND_EXCLUSIVE, ManifestError, PluginManifest, RESERVED_DIRS, load_manifest, validate_plugin_name,
};
use super::shell_hooks::{self, ShellHook};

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

#[derive(Default)]
struct HomeState {
    plugins: BTreeMap<String, PluginInfo>,
    pending_shell_hooks: Vec<ShellHook>,
    loaded: bool,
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

/// What loading `info` adds: its hooks registered on the bus. Sets its status.
fn load(paths: &Paths, info: &mut PluginInfo) {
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
    shell_hooks::register_hooks(paths, info.name(), &hooks);
    info.added = hooks.iter().map(|h| format!("hook {}: {}", h.event, h.command)).collect();
    info.added.extend(discoverers.iter().map(|d| format!("discoverer: {}", d.command)));
    super::discoverers::register(paths, info.name(), discoverers);
    if let Some(dir) = skills {
        info.added.push(format!("skills: {}", dir.display()));
    }
    if page {
        info.added.push(format!("dashboard page: {}", info.manifest.dashboard_page));
    }
    info.status = "loaded".into();
    info.error = String::new();
}

/// Discover, then load every plugin the config enables, and register the approved shell hooks
/// from `config.yaml`. Idempotent: earlier registrations of this home are replaced.
pub fn load_all(paths: &Paths, config: &Config, cwd: &Path) -> Vec<PluginInfo> {
    let bus = bus_for(&paths.home);
    let timeout = config.get_f64("plugins.hook_callback_timeout").unwrap_or(30.0);
    bus.set_timeout((timeout > 0.0).then(|| Duration::from_secs_f64(timeout)));
    let mut plugins = discover(paths, cwd);
    let previous: Vec<String> = STATES
        .lock()
        .unwrap()
        .get(&paths.home)
        .map(|s| s.plugins.keys().cloned().collect())
        .unwrap_or_default();
    for name in previous {
        bus.unregister_plugin(&name);
        super::discoverers::unregister(paths, &name);
    }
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
                load(paths, info);
            }
            other => info.status = other.into(),
        }
    }
    let (_, pending) = shell_hooks::register_shell_hooks(paths, config);
    let list: Vec<PluginInfo> = plugins.values().cloned().collect();
    STATES
        .lock()
        .unwrap()
        .insert(paths.home.clone(), HomeState { plugins, pending_shell_hooks: pending, loaded: true });
    list
}

/// Load once per home and process.
pub fn ensure_loaded(paths: &Paths, config: &Config, cwd: &Path) {
    let loaded = STATES.lock().unwrap().get(&paths.home).is_some_and(|s| s.loaded);
    if !loaded {
        load_all(paths, config, cwd);
    }
}

/// The plugins of this home as last loaded (discovered now when nothing was loaded).
pub fn list_plugins(paths: &Paths, cwd: &Path) -> Vec<PluginInfo> {
    if let Some(state) = STATES.lock().unwrap().get(&paths.home).filter(|s| s.loaded) {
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

/// Forget what was loaded for this home (tests, `/reload`).
pub fn reset(paths: &Paths) {
    if let Some(state) = STATES.lock().unwrap().remove(&paths.home) {
        let bus = bus_for(&paths.home);
        for name in state.plugins.keys() {
            bus.unregister_plugin(name);
            super::discoverers::unregister(paths, name);
        }
        bus.unregister_plugin(shell_hooks::SHELL_HOOKS_OWNER);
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

pub(crate) fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let kind = entry.file_type()?;
        let target = to.join(&name);
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
        // Symlinks are not followed: a plugin cannot reach outside what it ships.
    }
    Ok(())
}

/// Install a plugin from a local directory into `<home>/plugins/<name>`. Installing does not
/// enable it. A git URL or a catalog name needs the hub, which this runtime does not have yet.
pub fn install_plugin(paths: &Paths, source: &str, force: bool) -> anyhow::Result<PluginInfo> {
    let dir = PathBuf::from(source);
    if !dir.is_dir() {
        anyhow::bail!(
            "'{source}' is not a plugin directory. Installing from a git URL or the catalog is not \
             available in clite-rust yet: clone it yourself and install the directory."
        );
    }
    let manifest = load_manifest(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    let root = plugins_dir(paths);
    std::fs::create_dir_all(&root)?;
    let target = root.join(&manifest.name);
    if target.exists() {
        if !force {
            anyhow::bail!("plugin '{}' is already installed; use --force to replace it", manifest.name);
        }
        std::fs::remove_dir_all(&target)?;
    }
    copy_dir(&dir, &target)?;
    Ok(PluginInfo {
        manifest,
        source: SOURCE_USER.into(),
        path: target,
        status: "not_enabled".into(),
        error: String::new(),
        added: Vec::new(),
    })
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
    bus_for(&paths.home).unregister_plugin(&name);
    std::fs::remove_dir_all(&target).is_ok()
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
