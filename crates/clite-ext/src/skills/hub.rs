//! Skill installation from outside sources (port of `skills/hub.py`).
//!
//! Installation is the same for every source: validate the SKILL.md, scan every file, then
//! write into the local tier (`<home>/skills`). Nothing from a source is executed.
//!
//! The index is one JSON file listing skills by name, with the source and hash of each. It is
//! what `skills search` reads, and what makes `install <name>` and `update` work without a
//! URL:
//!
//! ```json
//! {"version": 1, "skills": [
//!   {"name": "pdf-tools", "description": "...", "category": "tools",
//!    "source": "github", "identifier": "acme/skills/tools/pdf-tools",
//!    "version": "1.2.0", "hash": "sha256:..."}]}
//! ```
//!
//! Where a search looks: `skills.hub.index` (default: the index of the bundled skills), then
//! every tap (`skills tap add`). A tap is `owner/repo` on GitHub, a git URL (its
//! `skills-index.json` at the top), a path or a URL to an index file. In an index read from a
//! file, a `local` entry's relative identifier is relative to that file; in an index read from
//! a git tap, a `git` entry whose identifier starts with `#` names a directory of that repo.
//!
//! What was installed and from where is kept in `<home>/skills/.hub/lock.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clite_core::{Config, Paths};
use serde_json::{Map, Value, json};

use super::bundled;
use super::scanner::{ScanReport, scan_bundle};
use super::sources::{
    self, Bundle, Files, GitHub, SOURCE_BUNDLED, SOURCE_GIT, SOURCE_GITHUB, SOURCE_LOCAL, TempDir,
    bundle_digest, count_by_status, diff, dir_files, directory_digest, scratch_dir, write_files,
};

pub const INDEX_FILENAME: &str = "skills-index.json";
pub const INDEX_VERSION: i64 = 1;
/// The location string of the index built from the bundled skills.
pub const BUNDLED_INDEX: &str = "bundled";
const SKILL_FILE: &str = "SKILL.md";

/// A SKILL.md's frontmatter as a YAML mapping.
pub fn frontmatter(text: &str) -> Option<serde_yaml::Mapping> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    serde_yaml::from_str::<serde_yaml::Value>(&rest[..end]).ok()?.as_mapping().cloned()
}

fn skill_version(text: &str) -> String {
    match frontmatter(text).and_then(|m| m.get("version").cloned()) {
        Some(serde_yaml::Value::String(s)) => s,
        Some(serde_yaml::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// A skill or category name: lowercase letters, digits, `.`, `_` and `-`, at most 64.
pub fn validate_name(name: &str) -> anyhow::Result<()> {
    let mut chars = name.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
    if !first || !rest || name.len() > 64 {
        bail!("invalid name {name:?}: use lowercase letters, digits, '.', '_' and '-'");
    }
    Ok(())
}

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub(crate) fn read_json(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| if let Value::Object(m) = v { Some(m) } else { None })
        .unwrap_or_default()
}

pub(crate) fn write_json(path: &Path, value: &Value) -> anyhow::Result<()> {
    clite_core::io::atomic_write(path, serde_json::to_string_pretty(value)?.as_bytes())?;
    Ok(())
}

/// Refuse a symlink at every component from the skills root down to `path`, and a path that
/// is not inside the root.
pub fn safe_local_path(root: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| anyhow::anyhow!("{} is outside the local skills directory", path.display()))?;
    let mut current = root.to_path_buf();
    if current.is_symlink() {
        bail!("{} is a symlink; use a regular directory", current.display());
    }
    for part in relative.components() {
        match part {
            std::path::Component::Normal(p) => current.push(p),
            _ => bail!("{} is outside the local skills directory", path.display()),
        }
        if current.is_symlink() {
            bail!(
                "{} is a symlink; use a regular directory or file inside the local skill",
                current.display()
            );
        }
    }
    Ok(path.to_path_buf())
}

// ── the hub ──────────────────────────────────────────────────────────────────────────────

/// What `install` was asked to do.
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// `local`, `github`, `git` or `bundled`; picked from the identifier when empty.
    pub source: Option<String>,
    /// Install under `<home>/skills/<category>/<name>`.
    pub category: Option<String>,
    /// Replace an installed skill, and install a bundle the scan refused.
    pub force: bool,
    /// Branch or tag for a git source.
    pub git_ref: String,
}

#[derive(Debug, Clone)]
pub struct Installed {
    pub name: String,
    pub path: PathBuf,
    pub source: String,
    pub report: ScanReport,
}

/// An index search: the entries found, and the indexes that could not be read.
#[derive(Debug, Clone, Default)]
pub struct SearchResults {
    pub entries: Vec<Map<String, Value>>,
    pub problems: Vec<String>,
    pub locations: usize,
}

/// What an update would do, worked out before anything is written.
#[derive(Debug, Clone)]
pub struct UpdatePlan {
    pub name: String,
    pub directory: PathBuf,
    pub bundle: Bundle,
    /// path -> added | removed | changed
    pub changed: BTreeMap<String, String>,
    pub edited_locally: bool,
    pub report: ScanReport,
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
}

/// The skills hub for one home.
pub struct SkillHub<'a> {
    pub paths: &'a Paths,
    pub config: &'a Config,
    pub cwd: PathBuf,
    pub github: GitHub,
}

impl<'a> SkillHub<'a> {
    pub fn new(paths: &'a Paths, config: &'a Config, cwd: &Path) -> Self {
        SkillHub { paths, config, cwd: cwd.to_path_buf(), github: GitHub::from_config(paths, config) }
    }

    fn root(&self) -> PathBuf {
        self.paths.skills_dir()
    }

    fn hub_dir(&self) -> PathBuf {
        self.root().join(".hub")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.hub_dir().join("lock.json")
    }

    pub fn taps_path(&self) -> PathBuf {
        self.hub_dir().join("taps.json")
    }

    /// Where each skill installed from a hub came from, by name.
    pub fn installed(&self) -> Map<String, Value> {
        read_json(&self.lock_path())
    }

    fn find_skill(&self, name: &str) -> Option<clite_tools::tools::skills::Skill> {
        clite_tools::tools::skills::discover_skills(&self.cwd, self.paths, self.config, true, true)
            .into_iter()
            .find(|s| s.name == name)
    }

    /// Fetch a bundle from a source; `entry_dir` resolves a relative local identifier.
    async fn fetch(&self, source: &str, identifier: &str, git_ref: &str) -> anyhow::Result<Bundle> {
        match source {
            SOURCE_LOCAL => sources::fetch_local(identifier, SKILL_FILE),
            SOURCE_GITHUB => self.github.fetch(identifier, SKILL_FILE).await,
            SOURCE_GIT => sources::fetch_git(identifier, git_ref, SKILL_FILE, &self.hub_dir()).await,
            SOURCE_BUNDLED => bundled::fetch(identifier),
            other => bail!("unknown skill source {other:?}; known: bundled, git, github, local"),
        }
    }

    fn pick_source(identifier: &str) -> &'static str {
        if sources::looks_like_path(identifier) {
            SOURCE_LOCAL
        } else if sources::looks_like_git(identifier) {
            SOURCE_GIT
        } else {
            SOURCE_GITHUB
        }
    }

    /// Fetch the skill an index entry names, and check the hash the index promises.
    async fn fetch_entry(&self, entry: &Map<String, Value>) -> anyhow::Result<Bundle> {
        let text = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let name = text("name");
        let source = Some(text("source")).filter(|s| !s.is_empty()).unwrap_or_else(|| SOURCE_GITHUB.into());
        let bundle = self
            .fetch(&source, &text("identifier"), &text("ref"))
            .await
            .map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
        let expected = text("hash");
        let actual = bundle_digest(&bundle.files);
        if !expected.is_empty() && expected != actual {
            bail!(
                "{name}: the download does not match the hash in the index (expected {expected}, got {actual})"
            );
        }
        Ok(bundle)
    }

    /// Fetch, validate, scan and install a skill into the local tier.
    ///
    /// `identifier` is a path, an `owner/repo/path[@ref]`, a git URL (`url#dir`), or a bare name
    /// from the index. `on_report` sees the scan of the whole bundle before anything is written
    /// and decides whether to go on. A report with something to refuse is refused even when
    /// `on_report` says yes, unless `force` says the user has read it and wants it anyway.
    pub async fn install(
        &self,
        identifier: &str,
        options: &InstallOptions,
        on_report: &mut dyn FnMut(&ScanReport) -> bool,
    ) -> anyhow::Result<Installed> {
        if let Some(category) = options.category.as_deref().filter(|c| !c.is_empty()) {
            validate_name(category).map_err(|e| anyhow::anyhow!("invalid skill category: {e}"))?;
        }
        let identifier = identifier.trim();
        let bundle = if options.source.is_none() && looks_like_a_name(identifier) {
            let Some(entry) = self.find_entry(identifier).await else {
                let known = self.search("", 10).await.entries;
                let names: Vec<&str> =
                    known.iter().filter_map(|e| e.get("name").and_then(Value::as_str)).collect();
                let hint = if names.is_empty() {
                    String::new()
                } else {
                    format!(" Known skills: {}.", names.join(", "))
                };
                bail!("no skill named {identifier:?} in the index.{hint}");
            };
            self.fetch_entry(&entry).await?
        } else {
            let source = options.source.clone().unwrap_or_else(|| Self::pick_source(identifier).to_string());
            self.fetch(&source, identifier, &options.git_ref).await?
        };
        self.install_bundle(bundle, options, on_report)
    }

    fn install_bundle(
        &self,
        bundle: Bundle,
        options: &InstallOptions,
        on_report: &mut dyn FnMut(&ScanReport) -> bool,
    ) -> anyhow::Result<Installed> {
        let total: usize = bundle.files.values().map(Vec::len).sum();
        if total > sources::MAX_BUNDLE_BYTES {
            bail!("skill is larger than {} bytes", sources::MAX_BUNDLE_BYTES);
        }
        if let Some(bad) = bundle.files.keys().find(|p| !sources::safe_relative(p)) {
            bail!("unsafe path in skill bundle: {bad:?}");
        }
        let text = bundle
            .files
            .get(SKILL_FILE)
            .map(|b| String::from_utf8(b.clone()))
            .ok_or_else(|| anyhow::anyhow!("not a valid skill: it has no SKILL.md"))?
            .map_err(|_| anyhow::anyhow!("not a valid skill: SKILL.md is not UTF-8"))?;
        let (name, ..) = clite_tools::tools::skills::parse_skill(&text, None)
            .map_err(|e| anyhow::anyhow!("not a valid skill: {e}"))?;

        let report = scan_bundle(&bundle.files);
        if report.blocked() && !options.force {
            bail!(
                "security scan flagged this skill ({}). Review it, then install with --force.",
                report.lines().join("; ")
            );
        }
        if !on_report(&report) {
            bail!("{name} was not approved after the scan");
        }
        let existing = self.find_skill(&name);
        if existing.as_ref().is_some_and(|s| s.tier == "local") && !options.force {
            bail!("skill {name:?} is already installed; use --force to replace it");
        }
        let root = self.root();
        let directory = match options.category.as_deref().filter(|c| !c.is_empty()) {
            Some(category) => root.join(category).join(&name),
            None => root.join(&name),
        };
        safe_local_path(&root, &directory)?;
        replace_directory(&directory, &bundle.files)?;
        // A forced reinstall elsewhere (another category) leaves no second copy behind.
        if let Some(old) = existing.filter(|s| s.tier == "local" && s.directory != directory)
            && safe_local_path(&root, &old.directory).is_ok()
        {
            let _ = std::fs::remove_dir_all(&old.directory);
        }
        let mut lock = self.installed();
        let relative = directory.strip_prefix(&root).unwrap_or(&directory).to_string_lossy().into_owned();
        lock.insert(
            name.clone(),
            json!({
                "source": bundle.source,
                "identifier": bundle.identifier,
                "ref": bundle.git_ref,
                "commit": bundle.commit,
                "installed_at": now(),
                "version": skill_version(&text),
                "hash": bundle_digest(&bundle.files),
                "path": relative,
            }),
        );
        write_json(&self.lock_path(), &Value::Object(lock))?;
        clite_tools::tools::skill_usage::record_created(self.paths, &name, &format!("hub:{}", bundle.source));
        Ok(Installed { name, path: directory, source: bundle.source, report })
    }

    /// Delete a local skill (only the local tier is writable) and its lock entry, and tell
    /// `on_skill_lifecycle` listeners (as `skills remove` does in the Python build).
    pub fn remove(&self, name: &str) -> anyhow::Result<PathBuf> {
        let Some(skill) = self.find_skill(name) else {
            bail!("skill {name:?} does not exist");
        };
        if skill.tier != "local" {
            bail!(
                "skill {name:?} comes from the {} tier and cannot be removed; add it to skills.disabled in \
                 config.yaml to hide it",
                skill.tier
            );
        }
        safe_local_path(&self.root(), &skill.directory)?;
        std::fs::remove_dir_all(&skill.directory)
            .with_context(|| format!("could not remove {}", skill.directory.display()))?;
        let mut lock = self.installed();
        if lock.remove(name).is_some() {
            write_json(&self.lock_path(), &Value::Object(lock))?;
        }
        clite_core::hooks::invoke_hook(
            &self.paths.home,
            "on_skill_lifecycle",
            clite_core::hooks::hook_args([
                ("action", serde_json::json!("delete")),
                ("skill_name", serde_json::json!(name)),
                ("origin", serde_json::json!("user")),
            ]),
        );
        Ok(skill.directory)
    }

    // ── updates ──────────────────────────────────────────────────────────────────────────

    fn installed_dir(&self, name: &str, record: &Map<String, Value>) -> PathBuf {
        let root = self.root();
        if let Some(rel) = record.get("path").and_then(Value::as_str).filter(|p| sources::safe_relative(p))
            && root.join(rel).is_dir()
        {
            return root.join(rel);
        }
        if root.join(name).is_dir() {
            return root.join(name);
        }
        self.find_skill(name).map(|s| s.directory).unwrap_or_else(|| root.join(name))
    }

    /// Fetch the current version of an installed skill and compare it with what is on disk.
    pub async fn plan_update(&self, name: &str) -> anyhow::Result<UpdatePlan> {
        let lock = self.installed();
        let Some(Value::Object(record)) = lock.get(name) else {
            bail!("{name:?} was not installed from a hub; there is nothing to update");
        };
        let text = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let directory = self.installed_dir(name, record);
        if !directory.join(SKILL_FILE).is_file() {
            bail!("{name} is not installed at {}", directory.display());
        }
        let bundle = self.fetch(&text("source"), &text("identifier"), &text("ref")).await?;
        let report = scan_bundle(&bundle.files);
        let local = dir_files(&directory)?;
        let recorded = text("hash");
        let edited_locally = !recorded.is_empty() && directory_digest(&directory) != recorded;
        Ok(UpdatePlan {
            name: name.to_string(),
            changed: diff(&local, &bundle.files),
            directory,
            bundle,
            edited_locally,
            report,
        })
    }

    /// Write the fetched bundle over the installed skill. Refuses a flagged bundle, and a local
    /// copy that is not what the hub installed, unless `force`. Edits are never merged.
    /// Returns whether anything was written.
    pub fn apply_update(&self, plan: &UpdatePlan, force: bool) -> anyhow::Result<bool> {
        if plan.report.blocked() && !force {
            bail!(
                "security scan flagged {} ({}); review it, then update with --force",
                plan.name,
                plan.report.lines().join("; ")
            );
        }
        if plan.edited_locally && !force {
            bail!(
                "{} was edited since it was installed; update it with --force to replace your changes, or \
                 copy them aside first",
                plan.name
            );
        }
        if plan.up_to_date() {
            return Ok(false);
        }
        safe_local_path(&self.root(), &plan.directory)?;
        replace_directory(&plan.directory, &plan.bundle.files)?;
        let mut lock = self.installed();
        let mut record = lock.get(&plan.name).and_then(Value::as_object).cloned().unwrap_or_default();
        let text =
            String::from_utf8_lossy(plan.bundle.files.get(SKILL_FILE).map(Vec::as_slice).unwrap_or_default())
                .into_owned();
        record.insert("source".into(), json!(plan.bundle.source));
        record.insert("identifier".into(), json!(plan.bundle.identifier));
        record.insert("installed_at".into(), json!(now()));
        record.insert("version".into(), json!(skill_version(&text)));
        record.insert("hash".into(), json!(bundle_digest(&plan.bundle.files)));
        if !plan.bundle.commit.is_empty() {
            record.insert("commit".into(), json!(plan.bundle.commit));
        }
        lock.insert(plan.name.clone(), Value::Object(record));
        write_json(&self.lock_path(), &Value::Object(lock))?;
        Ok(true)
    }

    // ── taps and the index ───────────────────────────────────────────────────────────────

    /// The extra indexes the user added, in the order they were added.
    pub fn taps(&self) -> Vec<(String, String)> {
        read_json(&self.taps_path())
            .get("taps")
            .and_then(Value::as_array)
            .map(|taps| {
                taps.iter()
                    .filter_map(|t| {
                        Some((t.get("name")?.as_str()?.to_string(), t.get("index")?.as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn write_taps(&self, taps: &[(String, String)]) -> anyhow::Result<()> {
        let list: Vec<Value> = taps.iter().map(|(n, i)| json!({"name": n, "index": i})).collect();
        write_json(&self.taps_path(), &json!({"taps": list}))
    }

    /// Add an index: `owner/repo` on GitHub, a git URL, a path, or a URL to an index file.
    pub fn add_tap(&self, spec: &str) -> anyhow::Result<(String, String)> {
        let spec = spec.trim();
        if spec.is_empty() {
            bail!("a tap needs an owner/repo, a git URL, a path, or a URL");
        }
        let (name, location) = if looks_like_a_repo(spec) {
            (spec.to_string(), format!("https://raw.githubusercontent.com/{spec}/HEAD/{INDEX_FILENAME}"))
        } else if sources::looks_like_git(spec) && !spec.ends_with(".json") {
            let name =
                spec.trim_end_matches('/').rsplit(['/', ':']).next().unwrap_or(spec).trim_end_matches(".git");
            (name.to_string(), format!("git+{spec}"))
        } else if spec.starts_with("http://") || spec.starts_with("https://") || spec.starts_with("file:") {
            let path = reqwest::Url::parse(spec).map(|u| u.path().to_string()).unwrap_or_default();
            let name =
                path.trim_end_matches('/').rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or(spec);
            (name.to_string(), spec.to_string())
        } else {
            let path = PathBuf::from(spec);
            let path = path.canonicalize().unwrap_or(path);
            let name =
                path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| spec.into());
            (name, path.to_string_lossy().into_owned())
        };
        let mut taps: Vec<(String, String)> = self.taps().into_iter().filter(|(n, _)| *n != name).collect();
        taps.push((name.clone(), location.clone()));
        self.write_taps(&taps)?;
        Ok((name, location))
    }

    pub fn remove_tap(&self, name: &str) -> anyhow::Result<bool> {
        let taps = self.taps();
        let kept: Vec<(String, String)> = taps.iter().filter(|(n, _)| n != name).cloned().collect();
        if kept.len() == taps.len() {
            return Ok(false);
        }
        self.write_taps(&kept)?;
        Ok(true)
    }

    /// Where a search looks, in order: the configured index (or the bundled one), then every tap.
    pub fn index_locations(&self) -> Vec<String> {
        let configured = self.config.get_str("skills.hub.index").trim().to_string();
        let first = if configured.is_empty() { BUNDLED_INDEX.to_string() } else { configured };
        let mut out = vec![first.clone()];
        for (_, location) in self.taps() {
            if !out.contains(&location) {
                out.push(location);
            }
        }
        out
    }

    /// Load one index: `bundled`, a path, a `file:` URL, an http(s) URL or `git+<url>`.
    pub async fn read_index(&self, location: &str) -> anyhow::Result<Value> {
        let unreadable =
            |e: &dyn std::fmt::Display| anyhow::anyhow!("cannot read the skill index at {location}: {e}");
        let (text, base): (String, Option<IndexBase>) = if location == BUNDLED_INDEX {
            return Ok(bundled::index());
        } else if location.starts_with("http://") || location.starts_with("https://") {
            (sources::read_url(location, &self.github).await.map_err(|e| unreadable(&e))?, None)
        } else if let Some(url) = location.strip_prefix("git+") {
            let temp = TempDir(scratch_dir(&self.hub_dir(), "tap").map_err(|e| unreadable(&e))?);
            let checkout = temp.0.join("repo");
            sources::git_clone(url, "", &checkout).await.map_err(|e| unreadable(&e))?;
            let text = std::fs::read_to_string(checkout.join(INDEX_FILENAME)).map_err(|e| unreadable(&e))?;
            (text, Some(IndexBase::Git(url.to_string())))
        } else {
            let path = match location.strip_prefix("file://").or_else(|| location.strip_prefix("file:")) {
                Some(p) => PathBuf::from(p),
                None => PathBuf::from(location),
            };
            let text = std::fs::read_to_string(&path).map_err(|e| unreadable(&e))?;
            (text, path.parent().map(|p| IndexBase::Dir(p.to_path_buf())))
        };
        let mut data: Value =
            serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{location} is not valid JSON: {e}"))?;
        let Some(entries) = data.get_mut("skills").and_then(Value::as_array_mut) else {
            bail!("{location} is not a skill index (it needs a 'skills' list)");
        };
        if let Some(base) = base {
            entries.iter_mut().for_each(|e| base.resolve(e));
        }
        Ok(data)
    }

    /// Every indexed skill whose name, description or category contains `query`. One
    /// unreachable tap does not hide the rest: its problem is reported instead.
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
            for entry in data["skills"].as_array().into_iter().flatten() {
                let Some(map) = entry.as_object() else { continue };
                let Some(name) = map.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else {
                    continue;
                };
                let haystack = ["name", "description", "category"]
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

    /// The index entry for exactly this name, from the first index that has one.
    pub async fn find_entry(&self, name: &str) -> Option<Map<String, Value>> {
        let wanted = name.trim().to_lowercase();
        for location in self.index_locations() {
            let Ok(data) = self.read_index(&location).await else { continue };
            for entry in data["skills"].as_array().into_iter().flatten() {
                if let Some(map) = entry.as_object()
                    && map.get("name").and_then(Value::as_str).is_some_and(|n| n.to_lowercase() == wanted)
                {
                    let mut with_index = map.clone();
                    with_index.insert("index".into(), json!(location));
                    return Some(with_index);
                }
            }
        }
        None
    }
}

/// What a relative identifier in an index is relative to.
enum IndexBase {
    Dir(PathBuf),
    Git(String),
}

impl IndexBase {
    fn resolve(&self, entry: &mut Value) {
        let Some(map) = entry.as_object_mut() else { return };
        let source = map.get("source").and_then(Value::as_str).unwrap_or_default().to_string();
        let identifier = map.get("identifier").and_then(Value::as_str).unwrap_or_default().to_string();
        let resolved = match self {
            IndexBase::Dir(dir) if source == SOURCE_LOCAL && !identifier.is_empty() => {
                let path = Path::new(&identifier);
                if path.is_absolute() || identifier.starts_with('~') {
                    return;
                }
                dir.join(path).to_string_lossy().into_owned()
            }
            IndexBase::Git(url) if source == SOURCE_GIT && identifier.starts_with('#') => {
                format!("{url}{identifier}")
            }
            _ => return,
        };
        map.insert("identifier".into(), json!(resolved));
    }
}

/// A bare skill name, as opposed to a path, an `owner/repo/path` or a URL.
pub fn looks_like_a_name(identifier: &str) -> bool {
    !identifier.trim().contains('/') && !identifier.contains(':') && !Path::new(identifier).exists()
}

fn looks_like_a_repo(spec: &str) -> bool {
    !spec.contains("://")
        && !spec.starts_with('.')
        && !spec.starts_with('/')
        && !spec.starts_with('~')
        && !spec.ends_with(".json")
        && !spec.ends_with(".git")
        && !Path::new(spec).exists()
        && spec.trim_matches('/').split('/').count() == 2
}

/// Put `files` at `directory`, replacing what is there: staged next to it, then swapped, so a
/// failure leaves the old copy in place.
pub(crate) fn replace_directory(directory: &Path, files: &Files) -> anyhow::Result<()> {
    let parent = directory.parent().context("a skill directory has a parent")?;
    std::fs::create_dir_all(parent)?;
    let name = directory.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = TempDir(scratch_dir(parent, &format!("{name}.update"))?);
    let staged = temp.0.join("next");
    write_files(&staged, files)?;
    let previous = temp.0.join("previous");
    let had_previous = directory.exists();
    if had_previous {
        std::fs::rename(directory, &previous)?;
    }
    if let Err(e) = std::fs::rename(&staged, directory) {
        if had_previous {
            std::fs::rename(&previous, directory).with_context(|| {
                format!("could not restore the skill; its previous files are at {}", previous.display())
            })?;
        }
        return Err(e.into());
    }
    Ok(())
}

/// Build an index document from a directory tree of skills, one SKILL.md per skill
/// (`scripts/build_skills_index.py`). `identifier_prefix` turns a skill's relative directory
/// into its identifier (`owner/repo/path` for github, `#path` for a git tap); empty means the
/// directory itself.
pub fn build_index(root: &Path, source: &str, identifier_prefix: &str) -> anyhow::Result<Value> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            let hidden = child.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if hidden || child.is_symlink() {
                continue;
            }
            if child.is_dir() {
                walk(&child, out);
            } else if child.file_name().is_some_and(|n| n == SKILL_FILE) {
                out.push(child.parent().unwrap().to_path_buf());
            }
        }
    }
    let mut dirs = Vec::new();
    if root.join(SKILL_FILE).is_file() {
        dirs.push(root.to_path_buf());
    }
    walk(root, &mut dirs);
    dirs.dedup();
    let mut entries = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for directory in dirs {
        let files = dir_files(&directory)?;
        let text = String::from_utf8_lossy(files.get(SKILL_FILE).map(Vec::as_slice).unwrap_or_default())
            .into_owned();
        let (name, description, category, ..) = clite_tools::tools::skills::parse_skill(&text, None)
            .map_err(|e| anyhow::anyhow!("{}: not a valid skill: {e}", directory.display()))?;
        let relative: Vec<String> = directory
            .strip_prefix(root)
            .unwrap_or(&directory)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let relative = relative.join("/");
        let identifier = if identifier_prefix.is_empty() {
            if source == SOURCE_LOCAL { relative.clone() } else { directory.to_string_lossy().into_owned() }
        } else if identifier_prefix == "#" {
            format!("#{relative}")
        } else {
            format!("{}/{relative}", identifier_prefix.trim_end_matches('/'))
        };
        let folder = if relative.contains('/') { relative.split('/').next().unwrap_or("") } else { "" };
        names.push(name.clone());
        entries.push(json!({
            "name": name,
            "description": description,
            "category": if category.is_empty() { folder.to_string() } else { category },
            "source": source,
            "identifier": identifier,
            "version": skill_version(&text),
            "hash": bundle_digest(&files),
        }));
    }
    let mut sorted = names.clone();
    sorted.sort();
    let duplicated: Vec<&String> = sorted.windows(2).filter(|w| w[0] == w[1]).map(|w| &w[0]).collect();
    if !duplicated.is_empty() {
        bail!(
            "the index would have duplicate names: {}",
            duplicated.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    Ok(json!({"version": INDEX_VERSION, "skills": entries}))
}
