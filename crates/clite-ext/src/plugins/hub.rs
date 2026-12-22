//! The plugin hub (port of `plugins/hub.py`): where a plugin came from, how it is updated,
//! and where it is found.
//!
//! A source is a directory, a git URL (`<url>[#<dir>]`), `owner/repo/path[@ref]` on GitHub, or
//! a name from the catalog. Whatever the source, the files are fetched into memory, checked
//! and scanned (the same scan as a skill from outside, see [`crate::skills::scanner`]) before
//! anything is written.
//!
//! Rules kept from C-lite:
//!
//! * Installing never enables anything, and an update leaves the plugin **disabled** until
//!   the user enables it again: the new files have not been read yet.
//! * An update never writes over a plugin the user has edited unless they say so (`--force`).
//! * `pip_dependencies` are never installed for the user.
//!
//! And one of this runtime: a clite-rust plugin is hooks and skills only. A plugin that needs
//! C-lite's Python plugin API (an `__init__.py`, tools it registers in code, or pip
//! dependencies) is refused with a message that says so, rather than installed to do nothing.
//!
//! The catalog is one JSON file listing plugins by name (`plugins.hub.index`):
//!
//! ```json
//! {"version": 1, "plugins": [
//!   {"name": "audit-log", "description": "...", "version": "1.0.0", "kind": "standalone",
//!    "source": "git", "identifier": "https://example.test/plugins.git#audit-log", "hash": "sha256:..."}]}
//! ```
//!
//! Where each installed plugin came from is kept in `<home>/plugins/.hub/provenance.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clite_core::{Config, Paths};
use serde_json::{Map, Value, json};

use super::manager::{changing, plugins_dir, set_plugin_enabled, unload};
use super::manifest::{PluginManifest, RESERVED_DIRS, parse_manifest, validate_plugin_name};
use crate::skills::hub::{change_records, now, read_records};
use crate::skills::scanner::{ScanReport, scan_bundle};
use crate::skills::sources::{
    self, Bundle, Files, GitHub, SOURCE_GIT, SOURCE_GITHUB, SOURCE_LOCAL, bundle_digest, count_by_status,
    diff, dir_files, directory_digest,
};
use crate::whole::replace_directory;

pub const PROVENANCE_FILENAME: &str = "provenance.json";
pub const INDEX_FILENAME: &str = "plugins-index.json";
pub const INDEX_VERSION: i64 = 1;
const MANIFEST: &str = "plugin.yaml";

pub fn hub_dir(paths: &Paths) -> PathBuf {
    plugins_dir(paths).join(".hub")
}

pub fn provenance_path(paths: &Paths) -> PathBuf {
    hub_dir(paths).join(PROVENANCE_FILENAME)
}

/// Where each installed plugin came from, as recorded at install time.
pub fn installed_plugins(paths: &Paths) -> Map<String, Value> {
    read_records(&provenance_path(paths))
}

/// The manifest inside a bundle's `plugin.yaml`.
pub fn bundle_manifest(files: &Files, fallback: &str) -> anyhow::Result<PluginManifest> {
    let Some(bytes) = files.get(MANIFEST) else { bail!("not a plugin: it has no plugin.yaml") };
    let yaml: serde_yaml::Value =
        serde_yaml::from_slice(bytes).map_err(|e| anyhow::anyhow!("plugin.yaml is not valid YAML: {e}"))?;
    let data = serde_json::to_value(yaml).unwrap_or(Value::Null);
    parse_manifest(&data, fallback).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Why this runtime cannot run a plugin, or None when its hooks and skills are all it needs.
pub fn python_only_reason(manifest: &PluginManifest, files: &Files) -> Option<String> {
    let mut needs = Vec::new();
    if files.contains_key("__init__.py") {
        needs.push("Python code (__init__.py)".to_string());
    }
    if !manifest.provides_tools.is_empty() {
        needs.push(format!("tools registered in Python ({})", manifest.provides_tools.join(", ")));
    }
    if !manifest.pip_dependencies.is_empty() {
        needs.push(format!("pip dependencies ({})", manifest.pip_dependencies.join(", ")));
    }
    (!needs.is_empty()).then(|| {
        format!(
            "{} needs C-lite's Python plugin API: {}. clite-rust plugins are hooks and skills only; \
             use this plugin with the Python C-lite",
            manifest.name,
            needs.join("; ")
        )
    })
}

/// A plugin source fetched into memory, not yet written anywhere.
#[derive(Debug, Clone)]
pub struct Staged {
    pub manifest: PluginManifest,
    pub bundle: Bundle,
    pub report: ScanReport,
}

/// What an update would do, worked out before anything is written.
#[derive(Debug, Clone)]
pub struct UpdatePlan {
    pub name: String,
    pub staged: Staged,
    /// path -> added | removed | changed
    pub changed: BTreeMap<String, String>,
    pub edited_locally: bool,
    /// The digest of the installed files the plan was made for.
    pub on_disk: String,
}

impl UpdatePlan {
    pub fn up_to_date(&self) -> bool {
        self.changed.is_empty()
    }

    pub fn summary(&self) -> String {
        if self.up_to_date() {
            return format!("{}: up to date", self.name);
        }
        let note = if self.edited_locally { " (edited locally)" } else { "" };
        format!("{}: {}{note}", self.name, count_by_status(&self.changed))
    }

    /// One line per changed file, so a user can see what an update brings.
    pub fn lines(&self) -> Vec<String> {
        self.changed.iter().map(|(path, status)| format!("  {status:<8} {path}")).collect()
    }
}

/// An index search: the entries found, and the catalogs that could not be read.
#[derive(Debug, Clone, Default)]
pub struct SearchResults {
    pub entries: Vec<Map<String, Value>>,
    pub problems: Vec<String>,
    pub locations: usize,
}

/// The plugin hub for one home.
pub struct PluginHub<'a> {
    pub paths: &'a Paths,
    pub config: &'a Config,
    pub github: GitHub,
}

impl<'a> PluginHub<'a> {
    pub fn new(paths: &'a Paths, config: &'a Config) -> Self {
        PluginHub { paths, config, github: GitHub::from_config(paths, config) }
    }

    fn scratch(&self) -> PathBuf {
        hub_dir(self.paths)
    }

    /// Fetch a source into memory: a directory, a git URL, `owner/repo/path[@ref]`, or a
    /// catalog name. Checks the manifest, the Python-only rule and runs the scan.
    pub async fn stage(&self, source: &str, git_ref: &str) -> anyhow::Result<Staged> {
        let source = source.trim();
        let bundle = if sources::looks_like_path(source) {
            sources::fetch_local(source, MANIFEST)?
        } else if sources::looks_like_git(source) {
            sources::fetch_git(source, git_ref, MANIFEST, &self.scratch()).await?
        } else if source.contains('/') {
            self.github.fetch(source, MANIFEST).await?
        } else {
            let Some(entry) = self.find_entry(source).await else {
                let known = self.search("", 10).await.entries;
                let names: Vec<&str> =
                    known.iter().filter_map(|e| e.get("name").and_then(Value::as_str)).collect();
                let hint = if names.is_empty() {
                    String::new()
                } else {
                    format!(" Known plugins: {}.", names.join(", "))
                };
                bail!("no plugin named {source:?} in the catalog.{hint}");
            };
            return self.stage_entry(&entry).await;
        };
        self.check(bundle)
    }

    /// Stage a catalog entry, checking the download against the hash the catalog promises.
    pub async fn stage_entry(&self, entry: &Map<String, Value>) -> anyhow::Result<Staged> {
        let text = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let name = text("name");
        let identifier = text("identifier");
        let bundle = match text("source").as_str() {
            "" | SOURCE_GITHUB => self.github.fetch(&identifier, MANIFEST).await?,
            SOURCE_LOCAL => sources::fetch_local(&identifier, MANIFEST)?,
            SOURCE_GIT => sources::fetch_git(&identifier, &text("ref"), MANIFEST, &self.scratch()).await?,
            other => bail!("{name}: the catalog names an unknown source {other:?}"),
        };
        let expected = text("hash");
        let actual = bundle_digest(&bundle.files);
        if !expected.is_empty() && expected != actual {
            bail!(
                "{name}: the download does not match the hash in the catalog (expected {expected}, got {actual})"
            );
        }
        self.check(bundle)
    }

    fn check(&self, bundle: Bundle) -> anyhow::Result<Staged> {
        if let Some(bad) = bundle.files.keys().find(|p| !sources::safe_relative(p)) {
            bail!("unsafe path in a plugin bundle: {bad:?}");
        }
        let manifest = bundle_manifest(&bundle.files, &bundle.name)?;
        if let Some(reason) = python_only_reason(&manifest, &bundle.files) {
            bail!("{reason}");
        }
        let report = scan_bundle(&bundle.files);
        Ok(Staged { manifest, bundle, report })
    }

    fn record(&self, staged: &Staged) -> anyhow::Result<()> {
        let b = &staged.bundle;
        let record = json!({
            "name": staged.manifest.name,
            "source": b.source,
            "identifier": b.identifier,
            "ref": b.git_ref,
            "commit": b.commit,
            "version": staged.manifest.version,
            "installed_at": now(),
            "hash": bundle_digest(&b.files),
        });
        change_records(&provenance_path(self.paths), |installed| {
            installed.insert(staged.manifest.name.clone(), record);
            true
        })?;
        Ok(())
    }

    /// Install into `<home>/plugins/<name>`, disabled. `on_report` sees the scan first and
    /// decides; a report with something to refuse is refused unless `force`.
    pub async fn install(
        &self,
        source: &str,
        force: bool,
        on_report: &mut dyn FnMut(&Staged) -> bool,
    ) -> anyhow::Result<(Staged, PathBuf)> {
        let staged = self.stage(source, "").await?;
        let name = validate_plugin_name(&staged.manifest.name).map_err(|e| anyhow::anyhow!("{e}"))?;
        if RESERVED_DIRS.contains(&name.as_str()) {
            bail!("{name:?} is a reserved directory name, not a plugin name");
        }
        if staged.report.blocked() && !force {
            bail!(
                "security scan flagged this plugin ({}). Review it, then install with --force.",
                staged.report.lines().join("; ")
            );
        }
        if !on_report(&staged) {
            bail!("{name} was not approved after the scan");
        }
        let _one = changing(self.paths)?;
        let target = plugins_dir(self.paths).join(&name);
        if target.exists() && !force {
            bail!("plugin {name:?} is already installed; use --force to replace it");
        }
        if target.is_symlink() {
            bail!("{} is a symlink; remove it first", target.display());
        }
        unload(self.paths, &name);
        replace_directory(&target, &staged.bundle.files)?;
        self.record(&staged)?;
        Ok((staged, target))
    }

    /// Forget where a removed plugin came from.
    pub fn forget(&self, name: &str) -> anyhow::Result<bool> {
        change_records(&provenance_path(self.paths), |installed| installed.remove(name).is_some())
    }

    /// Fetch the current version of an installed plugin and compare it with what is on disk.
    pub async fn plan_update(&self, name: &str) -> anyhow::Result<UpdatePlan> {
        let lock = installed_plugins(self.paths);
        let Some(Value::Object(record)) = lock.get(name) else {
            bail!("{name:?} was not installed from a source, so there is nothing to update");
        };
        let text = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let directory = plugins_dir(self.paths).join(name);
        if !directory.join(MANIFEST).is_file() {
            bail!("{name} is not installed at {}", directory.display());
        }
        let bundle = match text("source").as_str() {
            SOURCE_LOCAL => sources::fetch_local(&text("identifier"), MANIFEST)?,
            SOURCE_GIT => {
                sources::fetch_git(&text("identifier"), &text("ref"), MANIFEST, &self.scratch()).await?
            }
            SOURCE_GITHUB => self.github.fetch(&text("identifier"), MANIFEST).await?,
            other => bail!("{name}: unknown source {other:?} in the provenance record"),
        };
        let staged = self.check(bundle)?;
        if staged.manifest.name != name {
            bail!("the source now calls itself {:?}; expected {name:?}", staged.manifest.name);
        }
        let recorded = text("hash");
        let on_disk = directory_digest(&directory);
        Ok(UpdatePlan {
            name: name.to_string(),
            changed: diff(&dir_files(&directory)?, &staged.bundle.files),
            edited_locally: !recorded.is_empty() && on_disk != recorded,
            staged,
            on_disk,
        })
    }

    /// Put the fetched version in place, then leave the plugin disabled. Returns whether
    /// anything was written.
    pub fn apply_update(&self, plan: &UpdatePlan, force: bool) -> anyhow::Result<bool> {
        if plan.up_to_date() {
            return Ok(false);
        }
        if plan.staged.report.blocked() && !force {
            bail!(
                "security scan flagged the new version of {} ({}); review it, then update with --force",
                plan.name,
                plan.staged.report.lines().join("; ")
            );
        }
        if plan.edited_locally && !force {
            bail!(
                "{} was edited since it was installed; update it with --force to replace your changes, or \
                 copy them aside first",
                plan.name
            );
        }
        let _one = changing(self.paths)?;
        let directory = plugins_dir(self.paths).join(&plan.name);
        if directory_digest(&directory) != plan.on_disk {
            bail!("{} was changed since the update was worked out; run the update again", plan.name);
        }
        // An updated plugin never comes back on by itself: the new files have not been read yet.
        // Off first, so that it is off whatever happens next.
        set_plugin_enabled(self.paths, &plan.name, false)?;
        unload(self.paths, &plan.name);
        replace_directory(&directory, &plan.staged.bundle.files)
            .with_context(|| format!("{} is as it was, but disabled now", plan.name))?;
        self.record(&plan.staged)?;
        Ok(true)
    }

    // ── the catalog ──────────────────────────────────────────────────────────────────────

    /// Where a search looks: `plugins.hub.index`. clite-rust ships no plugins, so there is
    /// no bundled catalog.
    pub fn index_locations(&self) -> Vec<String> {
        let configured = self.config.get_str("plugins.hub.index").trim().to_string();
        if configured.is_empty() { Vec::new() } else { vec![configured] }
    }

    /// Load one catalog from a path, a `file:` URL, or an http(s) URL. A relative `local`
    /// identifier in a catalog file is relative to that file.
    pub async fn read_index(&self, location: &str) -> anyhow::Result<Value> {
        let unreadable =
            |e: &dyn std::fmt::Display| anyhow::anyhow!("cannot read the plugin catalog at {location}: {e}");
        let (text, base) = if location.starts_with("http://") || location.starts_with("https://") {
            (sources::read_url(location, &self.github).await.map_err(|e| unreadable(&e))?, None)
        } else {
            let path = match location.strip_prefix("file://").or_else(|| location.strip_prefix("file:")) {
                Some(p) => PathBuf::from(p),
                None => PathBuf::from(location),
            };
            (
                std::fs::read_to_string(&path).map_err(|e| unreadable(&e))?,
                path.parent().map(Path::to_path_buf),
            )
        };
        let mut data: Value =
            serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{location} is not valid JSON: {e}"))?;
        let Some(entries) = data.get_mut("plugins").and_then(Value::as_array_mut) else {
            bail!("{location} is not a plugin catalog (it needs a 'plugins' list)");
        };
        if let Some(base) = base {
            for entry in entries.iter_mut().filter_map(Value::as_object_mut) {
                let local = entry.get("source").and_then(Value::as_str) == Some(SOURCE_LOCAL);
                let identifier =
                    entry.get("identifier").and_then(Value::as_str).unwrap_or_default().to_string();
                if local
                    && !identifier.is_empty()
                    && !Path::new(&identifier).is_absolute()
                    && !identifier.starts_with('~')
                {
                    entry.insert("identifier".into(), json!(base.join(identifier).to_string_lossy()));
                }
            }
        }
        Ok(data)
    }

    /// Every cataloged plugin whose name, description, kind or category contains `query`.
    pub async fn search(&self, query: &str, limit: usize) -> SearchResults {
        let needle = query.trim().to_lowercase();
        let mut found: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        let mut problems = Vec::new();
        let locations = self.index_locations();
        for location in &locations {
            let data = match self.read_index(location).await {
                Ok(d) => d,
                Err(e) => {
                    problems.push(e.to_string());
                    continue;
                }
            };
            for map in data["plugins"].as_array().into_iter().flatten().filter_map(Value::as_object) {
                let Some(name) = map.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else {
                    continue;
                };
                let haystack = ["name", "description", "kind", "category"]
                    .iter()
                    .map(|k| map.get(*k).and_then(Value::as_str).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase();
                if haystack.contains(&needle) && !found.contains_key(name) {
                    let mut with_index = map.clone();
                    with_index.insert("index".into(), json!(location));
                    found.insert(name.to_string(), with_index);
                }
            }
        }
        let mut ranked: Vec<Map<String, Value>> = found.into_values().collect();
        ranked.sort_by_key(|e| {
            let name = e.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            (!name.to_lowercase().starts_with(&needle), name)
        });
        ranked.truncate(limit.max(1));
        SearchResults { entries: ranked, problems, locations: locations.len() }
    }

    /// The catalog entry for exactly this name, from the first catalog that has one.
    pub async fn find_entry(&self, name: &str) -> Option<Map<String, Value>> {
        let wanted = name.trim().to_lowercase();
        for location in self.index_locations() {
            let Ok(data) = self.read_index(&location).await else { continue };
            for map in data["plugins"].as_array().into_iter().flatten().filter_map(Value::as_object) {
                if map.get("name").and_then(Value::as_str).is_some_and(|n| n.to_lowercase() == wanted) {
                    let mut with_index = map.clone();
                    with_index.insert("index".into(), json!(location));
                    return Some(with_index);
                }
            }
        }
        None
    }
}

/// Build a catalog document from a directory tree, one `plugin.yaml` per plugin
/// (`scripts/build_plugins_index.py`).
pub fn build_index(root: &Path, source: &str, identifier_prefix: &str) -> anyhow::Result<Value> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            let name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name.starts_with('.') || child.is_symlink() || RESERVED_DIRS.contains(&name.as_str()) {
                continue;
            }
            if child.is_dir() {
                if child.join(MANIFEST).is_file() {
                    out.push(child.clone());
                }
                walk(&child, out);
            }
        }
    }
    let mut dirs = Vec::new();
    if root.join(MANIFEST).is_file() {
        dirs.push(root.to_path_buf());
    }
    walk(root, &mut dirs);
    let mut entries = Vec::new();
    let mut names = Vec::new();
    for directory in dirs {
        let files = dir_files(&directory)?;
        let fallback = directory.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let manifest = bundle_manifest(&files, &fallback)
            .map_err(|e| anyhow::anyhow!("{}: {e}", directory.display()))?;
        let relative: Vec<String> = directory
            .strip_prefix(root)
            .unwrap_or(&directory)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let relative = relative.join("/");
        let identifier = if identifier_prefix.is_empty() {
            directory.to_string_lossy().into_owned()
        } else if identifier_prefix.ends_with('#') {
            format!("{identifier_prefix}{relative}")
        } else {
            format!("{}/{relative}", identifier_prefix.trim_end_matches('/'))
        };
        names.push(manifest.name.clone());
        entries.push(json!({
            "name": manifest.name,
            "description": manifest.description,
            "version": manifest.version,
            "kind": manifest.kind,
            "source": source,
            "identifier": identifier,
            "hash": bundle_digest(&files),
        }));
    }
    let mut sorted = names.clone();
    sorted.sort();
    let mut duplicated: Vec<String> =
        sorted.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0].clone()).collect();
    duplicated.dedup();
    if !duplicated.is_empty() {
        bail!("the catalog would have duplicate names: {}", duplicated.join(", "));
    }
    Ok(json!({"version": INDEX_VERSION, "plugins": entries}))
}
