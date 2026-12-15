//! Edits to the user's config.yaml that keep it minimal: only the keys the user set are
//! written (the defaults stay implicit), unlike `Config::save`, which writes the full tree.

use std::path::Path;

use serde_yaml::{Mapping, Value};

/// The user's own settings (no defaults). A missing or empty file is an empty mapping.
pub fn read_user_config(path: &Path) -> anyhow::Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => {
            let value: Value = serde_yaml::from_str(&text)
                .map_err(|e| anyhow::anyhow!("{}: invalid YAML: {e}", path.display()))?;
            Ok(if value.is_null() { Value::Mapping(Mapping::new()) } else { value })
        }
        Ok(_) => Ok(Value::Mapping(Mapping::new())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Mapping(Mapping::new())),
        Err(e) => Err(anyhow::anyhow!("{}: {e}", path.display())),
    }
}

fn write_user_config(path: &Path, root: &Value) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_yaml::to_string(root)?;
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Set a dotted key in the user's config file.
pub fn set_config_value(path: &Path, dotpath: &str, value: Value) -> anyhow::Result<()> {
    let mut root = read_user_config(path)?;
    let parts: Vec<&str> = dotpath.split('.').filter(|p| !p.is_empty()).collect();
    anyhow::ensure!(!parts.is_empty(), "empty setting name");
    let mut cur = &mut root;
    for (i, part) in parts.iter().enumerate() {
        if !cur.is_mapping() {
            *cur = Value::Mapping(Mapping::new());
        }
        let map = cur.as_mapping_mut().expect("mapping");
        let key = Value::String(part.to_string());
        if i == parts.len() - 1 {
            map.insert(key, value);
            break;
        }
        cur = map.entry(key).or_insert_with(|| Value::Mapping(Mapping::new()));
    }
    write_user_config(path, &root)
}

/// Remove a dotted key from the user's config file (and the sections it leaves empty).
/// Returns whether it was set.
pub fn unset_config_value(path: &Path, dotpath: &str) -> anyhow::Result<bool> {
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
    let mut root = read_user_config(path)?;
    let parts: Vec<&str> = dotpath.split('.').filter(|p| !p.is_empty()).collect();
    let removed = remove(&mut root, &parts);
    if removed {
        write_user_config(path, &root)?;
    }
    Ok(removed)
}

/// A value typed on a command line: YAML scalars and lists (`true`, `0.7`, `[a, b]`), else
/// the text as given.
pub fn parse_cli_value(text: &str) -> Value {
    match serde_yaml::from_str::<Value>(text) {
        Ok(Value::Null) if !matches!(text.trim(), "null" | "~") => Value::String(text.to_string()),
        Ok(v) => v,
        Err(_) => Value::String(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_unset_keep_the_file_minimal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        set_config_value(&path, "model.default", Value::String("m1".into())).unwrap();
        set_config_value(&path, "compression.threshold", parse_cli_value("0.7")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("default: m1"));
        assert!(!text.contains("protect_last_n"), "defaults leaked into the file:\n{text}");
        let config = clite_core::Config::load(&path).unwrap();
        assert_eq!(config.get_f64("compression.threshold"), Some(0.7));
        assert!(unset_config_value(&path, "model.default").unwrap());
        assert!(!unset_config_value(&path, "model.default").unwrap());
        assert!(!std::fs::read_to_string(&path).unwrap().contains("model"), "empty section left behind");
        assert_eq!(parse_cli_value("true"), Value::Bool(true));
        assert_eq!(parse_cli_value("hello world"), Value::String("hello world".into()));
        assert_eq!(parse_cli_value(""), Value::String(String::new()));
    }
}
