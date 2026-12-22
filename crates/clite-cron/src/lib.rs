//! Scheduled jobs and goals for clite-rust (port of C-lite's `cron/`).
//!
//! * [`schedule`]: `30m`, `every 2h`, `0 9 * * 1-5`, ISO timestamps, and the next run time;
//! * [`jobs`]: the job store, `<home>/cron/jobs.json`, in the Python build's format;
//! * [`history`]: what ran and the outputs waiting to be delivered again;
//! * [`scheduler`]: the tick that runs due jobs (through a [`scheduler::JobRunner`], so the
//!   agent stays outside this crate) and the background loop;
//! * [`goals`]: long-term goals reviewed on their own schedule;
//! * [`tasks`], [`autonomy`]: the autonomous task queue and the loop that runs it, with
//!   [`operator`] (who approves a run's risky operations), [`answers`] (the operator's
//!   buttons and replies), [`reports`], [`spending`], [`feedback`] and [`discovery`];
//! * [`tool`]: the `cronjob` and `agent_task` tools.
//!
//! Every function that depends on the time takes it as an argument, so tests are exact.

pub mod answers;
pub mod autonomy;
pub mod channels;
pub mod discovery;
pub mod effects;
pub mod feedback;
pub mod goals;
pub mod guard;
pub mod habits;
pub mod history;
pub mod ideas;
pub mod initiative;
pub mod integrity;
pub mod jobs;
pub mod learning;
pub mod memory;
pub mod metacog;
pub mod operator;
pub mod reports;
pub mod sandbox;
pub mod schedule;
pub mod scheduler;
pub mod settings;
pub mod skill_drafts;
pub mod spending;
pub mod task_prompt;
pub mod tasks;
#[cfg(test)]
pub(crate) mod testing;
pub mod tool;
pub mod verify;
pub mod wake;
pub mod watches;

use std::path::{Path, PathBuf};

use clite_core::Paths;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

pub use answers::Autonomy;
pub use autonomy::{AutonomyLoop, LoopContext, autonomy_tick};
pub use goals::{Goal, GoalError, GoalStore};
pub use history::CronHistory;
pub use jobs::{Job, JobError, JobStore, NewJob};
pub use schedule::{Schedule, ScheduleError, Zone, next_run, parse_schedule};
pub use scheduler::{Deliverer, JobRunner, RunRequest, RunResult, Scheduler, TickOptions, tick};

/// `<home>/cron`.
pub fn cron_dir(paths: &Paths) -> PathBuf {
    paths.home.join("cron")
}

/// Now, in Unix seconds.
pub fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// `YYYYmmdd-HHMMSS` in local time, as the Python build names output files.
pub fn local_stamp(ts: f64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
        .format("%Y%m%d-%H%M%S")
        .to_string()
}

/// `YYYY-mm-dd HH:MM` in local time, or `-`.
pub fn local_when(ts: Option<f64>) -> String {
    match ts {
        Some(t) if t > 0.0 => chrono::DateTime::from_timestamp(t as i64, 0)
            .unwrap_or_default()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        _ => "-".into(),
    }
}

// ── the loop's files ─────────────────────────────────────────────────────────────────────

/// Write JSON as the Python build does (`indent=2`, non-ASCII kept, trailing newline).
pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)? + "\n";
    clite_core::io::atomic_write(path, text.as_bytes())
}

/// Read one of the loop's JSON files. Without a file it is the default; so it is when the file
/// cannot be read, with a line in the log.
pub(crate) fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let read = clite_core::io::read_json(path).unwrap_or_else(|e| {
        tracing::warn!("cannot read {e}");
        None
    });
    read.unwrap_or_default()
}

/// Change one of the loop's JSON files, in the Python build's format. It is locked (`lock` is a
/// file beside it) from the read to the write, so that two processes do not lose each other's
/// changes, and it is written only when `change` changed it. A damaged file is kept aside before
/// another takes its place; one that cannot be read is left alone.
pub(crate) fn change<T, R>(path: &Path, lock: &str, change: impl FnOnce(&mut T) -> R) -> std::io::Result<R>
where
    T: DeserializeOwned + Serialize + Default + Clone + PartialEq,
{
    clite_core::io::update_json(path, &path.with_file_name(lock), |value: &mut T| {
        let before = value.clone();
        let result = change(value);
        let changed = *value != before;
        (result, changed)
    })
    .map_err(|e| std::io::Error::new(e.kind(), format!("cannot change {}: {e}", path.display())))
}

/// [`change`] for the loop's bookkeeping: work does not stop for it, so a failure is `None` and a
/// line in the log.
pub(crate) fn try_change<T, R>(path: &Path, lock: &str, f: impl FnOnce(&mut T) -> R) -> Option<R>
where
    T: DeserializeOwned + Serialize + Default + Clone + PartialEq,
{
    change(path, lock, f).inspect_err(|e| tracing::warn!("{e}")).ok()
}

/// What the list under `key` of such a file holds.
pub(crate) fn items<'a>(data: &'a Map<String, Value>, key: &str) -> &'a [Value] {
    data.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// The list under `key`, to change it. It is made when there is none, or something else.
pub(crate) fn list_mut<'a>(data: &'a mut Map<String, Value>, key: &str) -> &'a mut Vec<Value> {
    let slot = data.entry(key).or_insert(Value::Null);
    if !slot.is_array() {
        *slot = json!([]);
    }
    slot.as_array_mut().expect("made just now")
}

/// The object under `key`, to change it. It is made when there is none, or something else.
pub(crate) fn object_mut<'a>(data: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = data.entry(key).or_insert(Value::Null);
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("made just now")
}

/// Drop the oldest of `list` (they come first) until `most` are left.
pub(crate) fn keep_last(list: &mut Vec<Value>, most: usize) {
    list.drain(..list.len().saturating_sub(most));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_is_written_only_when_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.json");
        assert_eq!(change(&path, ".lock", |list: &mut Vec<Value>| list.len()).unwrap(), 0);
        assert_eq!(names(dir.path()), [".lock"], "nothing to write");
        change(&path, ".lock", |list: &mut Vec<Value>| list.push(json!("é"))).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[\n  \"é\"\n]\n");
        assert_eq!(load::<Vec<Value>>(&path), [json!("é")]);
    }

    #[test]
    fn a_damaged_file_is_never_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.json");
        std::fs::write(&path, "[1, 2").unwrap();
        // Reading leaves it alone, however often.
        for _ in 0..3 {
            assert!(load::<Vec<Value>>(&path).is_empty());
        }
        assert_eq!(names(dir.path()), ["list.json"]);
        try_change(&path, ".lock", |list: &mut Vec<Value>| list.push(json!(3))).unwrap();
        assert_eq!(load::<Vec<Value>>(&path), [json!(3)]);
        let kept = names(dir.path()).into_iter().find(|n| n.starts_with("list.json.corrupt-")).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join(kept)).unwrap(), "[1, 2");
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_taken_for_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.json");
        std::fs::create_dir(&path).unwrap(); // reading a directory fails for everyone, root too
        assert!(try_change(&path, ".lock", |list: &mut Vec<Value>| list.push(json!(1))).is_none());
        assert!(path.is_dir());
    }
}
