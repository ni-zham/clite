//! Skill usage sidecar (port of `skills/usage.py`): who created a skill and how often it is
//! used.
//!
//! Kept in `<home>/skills/.usage.json`, outside every SKILL.md, so recording a view never
//! rewrites a skill file. The curator reads it to find agent-created skills nobody uses.

use std::path::PathBuf;

use clite_core::Paths;
use serde_json::{Map, Value, json};

pub fn usage_path(paths: &Paths) -> PathBuf {
    paths.skills_dir().join(".usage.json")
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Every skill's entry: `use_count`, `created_by`, `created_at`, `last_used_at`, and the
/// `successes` / `failures` of runs that used it.
pub fn load_usage(paths: &Paths) -> Map<String, Value> {
    std::fs::read_to_string(usage_path(paths))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

/// Change the file under its lock, which the autonomous loop takes too. Bookkeeping: a failure
/// is noted and never breaks a skill view.
fn change(paths: &Paths, change: impl FnOnce(&mut Map<String, Value>) -> bool) {
    let path = usage_path(paths);
    let lock = path.with_file_name(".usage.lock");
    if let Err(e) = clite_core::io::update_json(&path, &lock, |usage| ((), change(usage))) {
        tracing::debug!("skill usage was not recorded: {e}");
    }
}

fn update(paths: &Paths, name: &str, set: impl FnOnce(&mut Map<String, Value>)) {
    change(paths, |usage| {
        let new = || json!({"use_count": 0, "created_by": "user", "created_at": now(), "last_used_at": null});
        let entry = usage.entry(name.to_string()).or_insert_with(new);
        if !entry.is_object() {
            *entry = new();
        }
        if let Value::Object(map) = entry {
            set(map);
        }
        true
    })
}

fn count(map: &Map<String, Value>, key: &str) -> i64 {
    map.get(key).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0)
}

/// Record who made a skill: `user`, `agent`, or `hub:<source>`.
pub fn record_created(paths: &Paths, name: &str, origin: &str) {
    update(paths, name, |e| {
        e.insert("created_by".into(), json!(origin));
        e.insert("created_at".into(), json!(now()));
    });
}

/// Count one use of a skill (a view, or a `/skill` command).
pub fn record_use(paths: &Paths, name: &str) {
    update(paths, name, |e| {
        let used = count(e, "use_count") + 1;
        e.insert("use_count".into(), json!(used));
        e.insert("last_used_at".into(), json!(now()));
    });
}

/// Count whether a run that used this skill ended verified (`success`) or not.
pub fn record_outcome(paths: &Paths, name: &str, success: bool) {
    let key = if success { "successes" } else { "failures" };
    update(paths, name, |e| {
        let n = count(e, key) + 1;
        e.insert(key.into(), json!(n));
    });
}

/// Forget a skill's entry (it was removed).
pub fn forget(paths: &Paths, name: &str) {
    change(paths, |usage| usage.remove(name).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_and_outcomes_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        record_created(&paths, "demo", "agent");
        record_use(&paths, "demo");
        record_use(&paths, "demo");
        record_outcome(&paths, "demo", true);
        record_outcome(&paths, "demo", false);
        let usage = load_usage(&paths);
        let entry = usage["demo"].as_object().unwrap();
        assert_eq!(entry["use_count"], json!(2));
        assert_eq!(entry["created_by"], json!("agent"));
        assert_eq!(entry["successes"], json!(1));
        assert_eq!(entry["failures"], json!(1));
        assert!(entry["last_used_at"].as_f64().unwrap() > 0.0);
        forget(&paths, "demo");
        assert!(load_usage(&paths).is_empty());
    }
}
