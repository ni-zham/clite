//! Skill usage sidecar (port of `skills/usage.py`): who created a skill and how often it is
//! used.
//!
//! Kept in `<home>/skills/.usage.json`, outside every SKILL.md, so recording a view never
//! rewrites a skill file. The curator reads it to find agent-created skills nobody uses.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clite_core::Paths;
use serde_json::{Map, Value, json};

/// Read-modify-write of one JSON file: serialised in this process and, with `flock`, across
/// processes, or two concurrent views lose one another's update.
static LOCK: Mutex<()> = Mutex::new(());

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

#[cfg(unix)]
fn flock(file: &File) {
    use std::os::unix::io::AsRawFd;
    // SAFETY: flock on a descriptor we own; released when the file is closed.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_EX);
    }
}

#[cfg(not(unix))]
fn flock(file: &File) {
    // Released when the file is closed, like flock.
    let _ = file.lock();
}

fn update(paths: &Paths, name: &str, change: impl FnOnce(&mut Map<String, Value>)) {
    let path = usage_path(paths);
    let Some(dir) = path.parent().map(Path::to_path_buf) else { return };
    let _process = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if std::fs::create_dir_all(&dir).is_err() {
        return; // bookkeeping must never break a skill view
    }
    let Ok(lock) = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(".usage.lock"))
    else {
        return;
    };
    flock(&lock);
    let mut usage = load_usage(paths);
    let entry = usage.entry(name.to_string()).or_insert_with(
        || json!({"use_count": 0, "created_by": "user", "created_at": now(), "last_used_at": null}),
    );
    if !entry.is_object() {
        *entry = json!({"use_count": 0, "created_by": "user", "created_at": now(), "last_used_at": null});
    }
    if let Value::Object(map) = entry {
        change(map);
    }
    if let Ok(text) = serde_json::to_string_pretty(&Value::Object(usage)) {
        let _ = clite_core::io::atomic_write(&path, text.as_bytes());
    }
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
    let path = usage_path(paths);
    let _process = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut usage = load_usage(paths);
    if usage.remove(name).is_some()
        && let Ok(text) = serde_json::to_string_pretty(&Value::Object(usage))
    {
        let _ = clite_core::io::atomic_write(&path, text.as_bytes());
    }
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
