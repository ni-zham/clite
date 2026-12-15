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

#[cfg(test)]
mod tests {
    use super::*;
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
