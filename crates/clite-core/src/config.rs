//! Configuration: built-in defaults deep-merged with `<home>/config.yaml`.
//!
//! Values are kept as a YAML tree so unknown keys survive a save; typed reads go through
//! `get_*` with dotted paths ("compression.threshold").

use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};

pub const DEFAULTS_YAML: &str = include_str!("defaults.yaml");

#[derive(Debug, Clone)]
pub struct Config {
    root: Value,
    /// Where it was loaded from / will be saved to.
    pub path: Option<PathBuf>,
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

impl Config {
    /// Load `path` over the defaults. A missing file gives the defaults.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let mut root = defaults();
        match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => {
                let user: Value = serde_yaml::from_str(&text)
                    .map_err(|e| anyhow::anyhow!("{}: invalid YAML: {e}", path.display()))?;
                if !user.is_null() {
                    deep_merge(&mut root, user);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow::anyhow!("{}: {e}", path.display())),
        }
        Ok(Config { root, path: Some(path.to_path_buf()) })
    }

    /// Build from a YAML string over the defaults (tests).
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
        let mut cur = &self.root;
        for part in dotpath.split('.') {
            cur = cur.as_mapping()?.get(Value::String(part.to_string()))?;
        }
        Some(cur)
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

    /// Set a dotted path, creating mappings on the way.
    pub fn set(&mut self, dotpath: &str, value: Value) {
        let parts: Vec<&str> = dotpath.split('.').collect();
        let mut cur = &mut self.root;
        for (i, part) in parts.iter().enumerate() {
            if !cur.is_mapping() {
                *cur = Value::Mapping(Mapping::new());
            }
            let map = cur.as_mapping_mut().unwrap();
            let key = Value::String(part.to_string());
            if i == parts.len() - 1 {
                map.insert(key, value);
                return;
            }
            if !map.contains_key(&key) {
                map.insert(key.clone(), Value::Mapping(Mapping::new()));
            }
            cur = map.get_mut(&key).unwrap();
        }
    }

    /// Write the full tree to `self.path` atomically (temp file + rename).
    pub fn save(&self) -> anyhow::Result<()> {
        let path = self.path.as_ref().ok_or_else(|| anyhow::anyhow!("config has no path"))?;
        let text = serde_yaml::to_string(&self.root)?;
        crate::io::atomic_write(path, text.as_bytes())?;
        Ok(())
    }

    /// Read-modify-write of the file on disk (keeps other writers' changes), then reload.
    pub fn update_file(path: &Path, f: impl FnOnce(&mut Config)) -> anyhow::Result<Config> {
        let mut c = Config::load(path)?;
        f(&mut c);
        c.save()?;
        Ok(c)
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
    fn set_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yaml");
        let c = Config::update_file(&p, |c| c.set("model.default", Value::String("m".into()))).unwrap();
        assert_eq!(c.get_str("model.default"), "m");
        let again = Config::load(&p).unwrap();
        assert_eq!(again.get_str("model.default"), "m");
    }
}
