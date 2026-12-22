//! One change to the user's config.yaml, by dotted key (`/model --global`, `clite-rust config
//! set`, the clients). See [`clite_core::config::edit_user_settings`].

use std::path::Path;

use clite_core::config::{edit_user_settings, set_value, unset_value};
use serde_yaml::Value;

/// Set a dotted key in the user's config file.
pub fn set_config_value(path: &Path, dotpath: &str, value: Value) -> anyhow::Result<()> {
    set_config_values(path, [(dotpath, value)])
}

/// Set several keys that belong together (a provider and its model): in one write, so nobody
/// reads one without the other.
pub fn set_config_values<'a>(
    path: &Path,
    values: impl IntoIterator<Item = (&'a str, Value)>,
) -> anyhow::Result<()> {
    let values: Vec<_> = values.into_iter().collect();
    let named = |key: &str| key.split('.').any(|part| !part.is_empty());
    anyhow::ensure!(values.iter().all(|(key, _)| named(key)), "empty setting name");
    edit_user_settings(path, |root| {
        for (key, value) in values {
            set_value(root, key, value);
        }
    })
}

/// Remove a dotted key from the user's config file (and the sections it leaves empty).
/// Returns whether it was set.
pub fn unset_config_value(path: &Path, dotpath: &str) -> anyhow::Result<bool> {
    edit_user_settings(path, |root| unset_value(root, dotpath))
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
        assert!(set_config_value(&path, "..", Value::Bool(true)).is_err());
        assert_eq!(parse_cli_value("true"), Value::Bool(true));
        assert_eq!(parse_cli_value("hello world"), Value::String("hello world".into()));
        assert_eq!(parse_cli_value(""), Value::String(String::new()));
    }
}
