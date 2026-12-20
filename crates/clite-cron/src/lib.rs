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

/// Write JSON as the Python build does (`indent=2`, non-ASCII kept, trailing newline).
pub(crate) fn write_json(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    text.push('\n');
    clite_core::io::atomic_write(path, text.as_bytes())
}
