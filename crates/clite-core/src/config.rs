//! Configuration: built-in defaults deep-merged with `<home>/config.yaml`.
//!
//! Values are kept as a YAML tree, so unknown keys survive a change; typed reads go through
//! `get_*` with dotted paths ("compression.threshold").
//!
//! The file holds what the user set and nothing else: the defaults stay in the program, where a
//! new version can change them. Every change to it goes through [`edit_user_settings`].

use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};

use crate::lock::FileLock;

pub const DEFAULTS_YAML: &str = include_str!("defaults.yaml");

/// For tests of what the gate asks: `yaml` (a config.yaml text) with the settings that were the
/// built-in ones before approvals were turned off by default (`approvals.mode: normal`,
/// `approvals.ask: destructive`), each added only when `yaml` does not set it. Out of the box
/// C-lite starts in auto mode and asks about nothing (`approvals.ask: none`).
pub fn with_questions_on(yaml: &str) -> String {
    let mut root: Value = serde_yaml::from_str(yaml).unwrap_or(Value::Null);
    if !root.is_mapping() {
        root = Value::Mapping(Mapping::new());
    }
    let Value::Mapping(top) = &mut root else { unreachable!() };
    let approvals = top.entry(Value::from("approvals")).or_insert_with(|| Value::Mapping(Mapping::new()));
    if !approvals.is_mapping() {
        *approvals = Value::Mapping(Mapping::new());
    }
    let Value::Mapping(approvals) = approvals else { unreachable!() };
    for (key, value) in [("mode", "normal"), ("ask", "destructive")] {
        approvals.entry(Value::from(key)).or_insert_with(|| Value::from(value));
    }
    serde_yaml::to_string(&root).unwrap_or_else(|_| yaml.to_string())
}

#[derive(Debug, Clone)]
pub struct Config {
    root: Value,
    /// Where it was loaded from / will be saved to.
    pub path: Option<PathBuf>,
}

/// How large a file attached to a message may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentLimits {
    /// `attachments.max_bytes`: a picture, or any file a chat platform brings.
    pub bytes: u64,
    /// `attachments.max_pdf_bytes`: a PDF, which is read page by page and not sent whole.
    pub pdf_bytes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config { root: defaults(), path: None }
    }
}

fn defaults() -> Value {
    serde_yaml::from_str(DEFAULTS_YAML).expect("defaults.yaml is valid")
}

/// Merge `over` into `base`: mappings recurse, anything else replaces.
pub fn deep_merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(existing) if existing.is_mapping() && v.is_mapping() => deep_merge(existing, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

// ── the user's file ──────────────────────────────────────────────────────────────────────

fn parts(dotpath: &str) -> Vec<&str> {
    dotpath.split('.').filter(|p| !p.is_empty()).collect()
}

/// The value at a dotted path of `root`.
pub fn value_at<'a>(root: &'a Value, dotpath: &str) -> Option<&'a Value> {
    dotpath.split('.').try_fold(root, |node, part| node.as_mapping()?.get(part))
}

/// Set a dotted path of `root`, creating the sections on the way.
pub fn set_value(root: &mut Value, dotpath: &str, value: Value) {
    let mut node = root;
    for part in parts(dotpath) {
        if !node.is_mapping() {
            *node = Value::Mapping(Mapping::new());
        }
        let map = node.as_mapping_mut().expect("a mapping");
        node = map.entry(Value::String(part.to_string())).or_insert(Value::Null);
    }
    *node = value;
}

/// Remove a dotted path of `root` and the sections that leaves empty. Whether it was set.
pub fn unset_value(root: &mut Value, dotpath: &str) -> bool {
    fn remove(node: &mut Value, parts: &[&str]) -> bool {
        let Some(map) = node.as_mapping_mut() else { return false };
        match parts {
            [] => false,
            [last] => map.remove(*last).is_some(),
            [head, rest @ ..] => {
                let Some(child) = map.get_mut(*head) else { return false };
                let removed = remove(child, rest);
                if removed && child.as_mapping().is_some_and(|m| m.is_empty()) {
                    map.remove(*head);
                }
                removed
            }
        }
    }
    remove(root, &parts(dotpath))
}

/// What the user's file at `path` says, without the defaults. A missing or empty file is an
/// empty mapping.
pub fn read_user_settings(path: &Path) -> anyhow::Result<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(anyhow::anyhow!("{}: {e}", path.display())),
    };
    let value: Value = match text.trim() {
        "" => Value::Null,
        _ => serde_yaml::from_str(&text)
            .map_err(|e| anyhow::anyhow!("{}: invalid YAML: {e}", path.display()))?,
    };
    match value {
        Value::Null => Ok(Value::Mapping(Mapping::new())),
        Value::Mapping(_) => Ok(value),
        _ => anyhow::bail!("{}: expected settings (`name: value`)", path.display()),
    }
}

/// Bumped each time a tool writes the model providers into the user's config.yaml
/// (`provider_add`), so a running session sees them without a restart: see
/// [`providers_generation`].
static PROVIDERS_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Say that the `providers` (and `model`) sections of config.yaml changed on disk.
pub fn note_providers_changed() {
    PROVIDERS_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// How many times [`note_providers_changed`] was called in this process.
pub fn providers_generation() -> u64 {
    PROVIDERS_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

/// Change the user's file at `path`: `change` gets what it says (no defaults), and what it made
/// of that is written back. The file is locked from the read to the write, also against other
/// processes, so of two changes made at the same time neither is lost.
pub fn edit_user_settings<R>(path: &Path, change: impl FnOnce(&mut Value) -> R) -> anyhow::Result<R> {
    let _lock = lock_settings(path)?;
    let before = read_user_settings(path)?;
    let mut root = before.clone();
    let result = change(&mut root);
    if root != before {
        crate::io::atomic_write(path, serde_yaml::to_string(&root)?.as_bytes())
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    }
    Ok(result)
}

/// Replace the user's file at `path` with `text` as it stands (comments kept), under the same
/// lock as [`edit_user_settings`]. `text` must read as settings, or nothing is written.
pub fn replace_user_settings_text(path: &Path, text: &str) -> anyhow::Result<()> {
    let value: Value = match text.trim() {
        "" => Value::Null,
        _ => serde_yaml::from_str(text).map_err(|e| anyhow::anyhow!("invalid YAML: {e}"))?,
    };
    anyhow::ensure!(matches!(value, Value::Null | Value::Mapping(_)), "expected settings (`name: value`)");
    let _lock = lock_settings(path)?;
    crate::io::atomic_write_private(path, text.as_bytes())
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    note_providers_changed();
    Ok(())
}

fn lock_settings(path: &Path) -> anyhow::Result<FileLock> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("config.yaml");
    let lock = path.with_file_name(format!(".{name}.lock"));
    FileLock::acquire(&lock).map_err(|e| anyhow::anyhow!("{}: {e}", lock.display()))
}

/// Carry into `target` what differs between `before` and `after`.
fn carry_changes(target: &mut Value, before: &Value, after: &Value) {
    let (Some(old), Some(new)) = (before.as_mapping(), after.as_mapping()) else {
        if before != after {
            *target = after.clone();
        }
        return;
    };
    if !target.is_mapping() {
        *target = Value::Mapping(Mapping::new());
    }
    let map = target.as_mapping_mut().expect("a mapping");
    for (key, value) in new {
        match old.get(key) {
            Some(was) if was == value => {}
            Some(was) if was.is_mapping() && value.is_mapping() => {
                carry_changes(map.entry(key.clone()).or_insert(Value::Null), was, value);
            }
            _ => {
                map.insert(key.clone(), value.clone());
            }
        }
    }
    for key in old.keys().filter(|key| !new.contains_key(key)) {
        map.remove(key);
    }
}

impl Config {
    /// Load `path` over the defaults. A missing file gives the defaults.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        Ok(Config::over(read_user_settings(path)?, path))
    }

    fn over(user: Value, path: &Path) -> Self {
        let mut root = defaults();
        deep_merge(&mut root, user);
        Config { root, path: Some(path.to_path_buf()) }
    }

    /// Build from a YAML string over the defaults (tests).
    /// For tests of what the gate asks: [`Config::from_yaml`] of [`with_questions_on`]`(text)`.
    pub fn from_yaml_asking(text: &str) -> anyhow::Result<Self> {
        Config::from_yaml(&with_questions_on(text))
    }

    pub fn from_yaml(text: &str) -> anyhow::Result<Self> {
        let mut root = defaults();
        let user: Value = serde_yaml::from_str(text)?;
        if !user.is_null() {
            deep_merge(&mut root, user);
        }
        Ok(Config { root, path: None })
    }

    pub fn root(&self) -> &Value {
        &self.root
    }

    pub fn get(&self, dotpath: &str) -> Option<&Value> {
        value_at(&self.root, dotpath)
    }

    pub fn get_str(&self, dotpath: &str) -> String {
        match self.get(dotpath) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        }
    }
    pub fn get_bool(&self, dotpath: &str, default: bool) -> bool {
        match self.get(dotpath) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => matches!(s.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1"),
            _ => default,
        }
    }
    pub fn get_f64(&self, dotpath: &str) -> Option<f64> {
        match self.get(dotpath) {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.parse().ok(),
            _ => None,
        }
    }
    pub fn attachment_limits(&self) -> AttachmentLimits {
        let positive = |key, default| self.get_u64(key).filter(|v| *v > 0).unwrap_or(default);
        AttachmentLimits {
            bytes: positive("attachments.max_bytes", 5_000_000),
            pdf_bytes: positive("attachments.max_pdf_bytes", 20_000_000),
        }
    }
    pub fn get_u64(&self, dotpath: &str) -> Option<u64> {
        self.get_f64(dotpath).filter(|v| *v >= 0.0).map(|v| v as u64)
    }
    pub fn get_list(&self, dotpath: &str) -> Vec<String> {
        match self.get(dotpath) {
            Some(Value::Sequence(s)) => s
                .iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
    /// The value as JSON (for tools that want structured data).
    pub fn get_json(&self, dotpath: &str) -> Option<serde_json::Value> {
        self.get(dotpath).and_then(|v| serde_json::to_value(v).ok())
    }

    /// Set a dotted path, creating mappings on the way. In memory only: see
    /// [`Config::update_file`] for the file.
    pub fn set(&mut self, dotpath: &str, value: Value) {
        set_value(&mut self.root, dotpath, value);
    }

    /// Change the file at `path` through its configuration: `change` sees and sets values with
    /// the defaults in place, and only what it changed goes into the user's file. Returns the
    /// configuration after the change.
    pub fn update_file(path: &Path, change: impl FnOnce(&mut Config)) -> anyhow::Result<Config> {
        edit_user_settings(path, |user| {
            let mut config = Config::over(user.clone(), path);
            let before = config.root.clone();
            change(&mut config);
            carry_changes(user, &before, &config.root);
            config
        })
    }
}

/// The stamp that marks [`migrate_busy_input_mode`] as done for a home.
pub const BUSY_MODE_STAMP: &str = ".migrations/busy_input_mode_queue";

/// Once per home: a config file that still says `display.busy_input_mode: interrupt` (the old
/// default of the Python build, carried over in copied configs) is switched to `queue`, so a
/// message sent while the agent works waits its turn and is answered, instead of cutting the
/// running one short. Only that line changes (comments and the rest stay as written), and a
/// stamp in the home makes sure it happens once: set `interrupt` again later and it stays.
/// Returns whether the file was changed.
pub fn migrate_busy_input_mode(home: &Path, config_file: &Path) -> bool {
    let stamp = home.join(BUSY_MODE_STAMP);
    if stamp.exists() {
        return false;
    }
    // Not while another process changes the file, or does this same step.
    let Ok(_lock) = lock_settings(config_file) else { return false };
    if stamp.exists() {
        return false;
    }
    let mark = || {
        if let Some(dir) = stamp.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&stamp, "display.busy_input_mode: interrupt was switched to queue once\n");
    };
    let Ok(text) = std::fs::read_to_string(config_file) else {
        mark();
        return false;
    };
    // Only a busy_input_mode that is indented (under `display:`) and says interrupt.
    let mut changed = false;
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            let indent = &line[..line.len() - trimmed.len()];
            let Some(rest) = trimmed.strip_prefix("busy_input_mode:") else { return line.to_string() };
            let value = rest.split('#').next().unwrap_or("").trim().trim_matches(['"', '\'']);
            if indent.is_empty() || !value.eq_ignore_ascii_case("interrupt") {
                return line.to_string();
            }
            changed = true;
            format!(
                "{indent}busy_input_mode: queue   # was interrupt; set it again to interrupt the running turn"
            )
        })
        .collect();
    if changed {
        let mut out = lines.join("\n");
        if text.ends_with('\n') {
            out.push('\n');
        }
        // Only when the result still reads as YAML with the new value: never break a config.
        let ok = serde_yaml::from_str::<Value>(&out).ok().is_some_and(|v| {
            v.get("display").and_then(|d| d.get("busy_input_mode")).and_then(Value::as_str) == Some("queue")
        });
        if !ok || crate::io::atomic_write(config_file, out.as_bytes()).is_err() {
            return false;
        }
    }
    mark();
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_interrupt_setting_is_switched_to_queue_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, "# mine\ndisplay:\n  streaming: true\n  busy_input_mode: \"interrupt\"  # old\nmodel:\n  default: x\n").unwrap();
        assert!(migrate_busy_input_mode(dir.path(), &file));
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
        assert!(text.contains("  busy_input_mode: queue"), "{text}");
        assert_eq!(Config::load(&file).unwrap().get_str("display.busy_input_mode"), "queue");
        assert_eq!(Config::load(&file).unwrap().get_str("model.default"), "x");
        // Chosen again later: it stays.
        std::fs::write(&file, "display:\n  busy_input_mode: interrupt\n").unwrap();
        assert!(!migrate_busy_input_mode(dir.path(), &file));
        assert_eq!(Config::load(&file).unwrap().get_str("display.busy_input_mode"), "interrupt");
    }

    #[test]
    fn a_config_without_it_is_left_alone_and_marked() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, "display:\n  busy_input_mode: steer\n").unwrap();
        assert!(!migrate_busy_input_mode(dir.path(), &file));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "display:\n  busy_input_mode: steer\n");
        assert!(dir.path().join(BUSY_MODE_STAMP).exists());
        assert_eq!(Config::from_yaml("").unwrap().get_str("display.busy_input_mode"), "queue");
    }
    #[test]
    fn defaults_and_merge() {
        let c = Config::from_yaml("compression:\n  threshold: 0.7\nmodel:\n  default: gpt-x\n").unwrap();
        assert_eq!(c.get_f64("compression.threshold"), Some(0.7));
        assert!(c.get_bool("compression.enabled", false));
        assert_eq!(c.get_str("model.default"), "gpt-x");
        assert_eq!(c.get_u64("compression.protect_last_n"), Some(20));
    }
    #[test]
    fn an_update_writes_what_it_changed_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yaml");
        let read = || read_user_settings(&p).unwrap();
        let c = Config::update_file(&p, |c| c.set("model.default", Value::String("m".into()))).unwrap();
        assert_eq!(c.get_str("model.default"), "m");
        assert_eq!(c.get_u64("compression.protect_last_n"), Some(20), "the defaults are in place");
        assert_eq!(Config::load(&p).unwrap().get_str("model.default"), "m");
        assert_eq!(read(), serde_yaml::from_str::<Value>("model:\n  default: m\n").unwrap());

        // A setting of the user's stays; an entry taken out of a section goes.
        std::fs::write(&p, "mine: 1\nmcp_servers:\n  a: {command: x}\n  b: {command: y}\n").unwrap();
        Config::update_file(&p, |c| {
            let mut servers = c.get("mcp_servers").and_then(Value::as_mapping).cloned().unwrap();
            servers.remove("a");
            servers.insert("c".into(), Value::Bool(true));
            c.set("mcp_servers", Value::Mapping(servers));
        })
        .unwrap();
        let expected = "mine: 1\nmcp_servers:\n  b: {command: y}\n  c: true\n";
        assert_eq!(read(), serde_yaml::from_str::<Value>(expected).unwrap());

        // A file that cannot be read as settings is an error, never something to overwrite.
        std::fs::write(&p, "- a list\n").unwrap();
        assert!(Config::update_file(&p, |c| c.set("x", Value::Null)).is_err());
        assert!(Config::load(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "- a list\n");
    }

    #[test]
    fn changes_made_at_the_same_time_all_stay() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yaml");
        std::thread::scope(|scope| {
            for n in 0..8 {
                let p = &p;
                scope.spawn(move || {
                    for i in 0..10 {
                        let key = format!("section.k{n}_{i}");
                        if n % 2 == 0 {
                            edit_user_settings(p, |root| set_value(root, &key, Value::Bool(true))).unwrap();
                        } else {
                            Config::update_file(p, |c| c.set(&key, Value::Bool(true))).unwrap();
                        }
                    }
                });
            }
        });
        let kept = read_user_settings(&p).unwrap();
        assert_eq!(kept["section"].as_mapping().unwrap().len(), 80);
    }
}
