//! Long-term goals: what the user wants kept true or brought about, reviewed on their own
//! (port of `cron/goals.py`).
//!
//! A goal is not a task. "Keep every VPS healthy" has no last step. The user states a goal
//! once (`clite-rust goals add`, or in chat through the `agent_task` tool); every
//! `every_hours` the autonomous loop reviews it:
//!
//! * each review is an ordinary task of the autonomous queue (`source: goal`), queued by
//!   [`discover_goal_reviews`] on the loop's tick, whose prompt carries the goal, what earlier
//!   reviews found, and how to report: it looks at the current state with its tools, does what
//!   is needed now or queues `FOLLOWUP` tasks for bigger pieces, asks with `ESCALATE` when only
//!   the user can unblock it, and ends with `PROGRESS: <where it stands>` (and
//!   `GOAL_DONE: <why>` when a goal with an end is reached);
//! * the loop runs it like any other task (so `autonomy.enabled`, the guard and the unattended
//!   limits apply), and a verified answer's progress line is kept on the goal
//!   ([`report_review`]), so the next review starts from it.
//!
//! Goals are set by a person only: an unattended run cannot add, pause, finish or remove one.
//! Every change goes to the audit log with who made it.

use std::fmt;
use std::path::PathBuf;

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::guard::Guard;
use crate::tasks::{NewTask, OPEN_STATES, Task, TaskQueue};
use crate::write_json;

pub const ACTIVE: &str = "active";
pub const PAUSED: &str = "paused";
pub const DONE: &str = "done";
pub const MIN_EVERY_HOURS: f64 = 1.0;
pub const MAX_PROGRESS: usize = 20;

static PROGRESS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^\s*PROGRESS\s*:\s*(.+?)\s*$").unwrap());
static DONE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^\s*GOAL_DONE\s*:\s*(.+?)\s*$").unwrap());
static EVERY_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*(\d+(?:\.\d+)?)\s*([hdw]?)\s*$").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalError(pub String);

impl fmt::Display for GoalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GoalError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub at: f64,
    pub note: String,
}

fn every_default() -> f64 {
    24.0
}
fn active() -> String {
    ACTIVE.into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Goal {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "every_default")]
    pub every_hours: f64,
    #[serde(default = "active")]
    pub status: String,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub next_review_at: Option<f64>,
    #[serde(default)]
    pub last_review_at: Option<f64>,
    #[serde(default)]
    pub reviews: u64,
    #[serde(default)]
    pub progress: Vec<Progress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_note: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Goal {
    /// The last progress line, or what stands in for it.
    pub fn latest_progress(&self) -> String {
        if let Some(last) = self.progress.last() {
            return last.note.clone();
        }
        if self.reviews > 0 {
            format!("reviewed {}x, no PROGRESS line reported", self.reviews)
        } else {
            "no review yet".into()
        }
    }

    /// What the `agent_task` tool shows the model.
    pub fn public(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "status": self.status,
            "every_hours": self.every_hours,
            "reviews": self.reviews,
            "latest_progress": self.progress.last().map(|p| p.note.clone()),
        })
    }
}

/// Hours in `"6h"`, `"2d"`, `"1w"`, `"12"`.
pub fn parse_every(text: &str) -> Result<f64, GoalError> {
    let Some(caps) = EVERY_RE.captures(text) else {
        return Err(GoalError(format!("cannot read the interval {text:?}; use e.g. 6h, 1d or 1w")));
    };
    let n: f64 = caps[1].parse().map_err(|_| GoalError(format!("cannot read the interval {text:?}")))?;
    Ok(n * match &caps[2] {
        "d" => 24.0,
        "w" => 168.0,
        _ => 1.0,
    })
}

/// `6` for 6.0, `1.5` for 1.5 (Python's `:g`).
pub fn hours_text(hours: f64) -> String {
    if hours.fract() == 0.0 { format!("{}", hours as i64) } else { format!("{hours}") }
}

fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// The goals of one home, in `cron/autonomy/goals.json` (a plain list, as in Python).
#[derive(Debug, Clone)]
pub struct GoalStore {
    pub directory: PathBuf,
    pub path: PathBuf,
    guard: Guard,
}

impl GoalStore {
    pub fn new(guard: Guard) -> Self {
        let directory = guard.directory.clone();
        GoalStore { path: directory.join("goals.json"), directory, guard }
    }

    pub fn for_home(paths: &clite_core::Paths, config: &clite_core::Config) -> Self {
        GoalStore::new(Guard::for_home(paths, config))
    }

    fn raw(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(Value::is_object)
            .collect()
    }

    /// Every goal, or those with `status`.
    pub fn list(&self, status: Option<&str>) -> Vec<Goal> {
        self.raw()
            .iter()
            .filter_map(|v| serde_json::from_value::<Goal>(v.clone()).ok())
            .filter(|g| status.is_none_or(|s| g.status == s))
            .collect()
    }

    fn find_index(goals: &[Value], goal_id: &str) -> Result<usize, GoalError> {
        let id_of = |v: &Value| v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(i) = goals.iter().position(|g| id_of(g) == goal_id) {
            return Ok(i);
        }
        let hits: Vec<usize> = (0..goals.len())
            .filter(|&i| !goal_id.is_empty() && id_of(&goals[i]).starts_with(goal_id))
            .collect();
        match hits.as_slice() {
            [one] => Ok(*one),
            _ => Err(GoalError(format!("no goal {goal_id:?}"))),
        }
    }

    pub fn get(&self, goal_id: &str) -> Option<Goal> {
        let raw = self.raw();
        let i = Self::find_index(&raw, goal_id).ok()?;
        serde_json::from_value(raw[i].clone()).ok()
    }

    /// Read, change and write the list under the lock.
    fn with_locked<R>(
        &self,
        f: impl FnOnce(&mut Vec<Value>) -> Result<R, GoalError>,
    ) -> Result<R, GoalError> {
        let _lock = clite_state::FileLock::acquire(&self.directory.join(".goals.lock"))
            .map_err(|e| GoalError(format!("cannot lock the goal list: {e}")))?;
        let mut goals = self.raw();
        let result = f(&mut goals)?;
        write_json(&self.path, &Value::Array(goals))
            .map_err(|e| GoalError(format!("cannot save goals: {e}")))?;
        Ok(result)
    }

    fn decision(&self, event: &str, goal: &Goal, by: &str, now: f64, text: Option<&str>) {
        let mut data = json!({"goal": goal.id, "title": goal.title, "by": by});
        if let Some(text) = text {
            data["text"] = json!(clip(text, 300));
        }
        self.guard.audit(event, now, data);
    }

    pub fn add(
        &self,
        title: &str,
        description: &str,
        every_hours: f64,
        by: &str,
        now: f64,
    ) -> Result<Goal, GoalError> {
        let title = clip(&title.split_whitespace().collect::<Vec<_>>().join(" "), 200);
        if title.is_empty() {
            return Err(GoalError("a goal needs a title".into()));
        }
        let every = if every_hours > 0.0 { every_hours.max(MIN_EVERY_HOURS) } else { 24.0 };
        let goal = Goal {
            id: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            title,
            description: clip(description.trim(), 4000),
            every_hours: every,
            status: ACTIVE.into(),
            created_at: now,
            created_by: by.into(),
            next_review_at: Some(now), // the first review runs on the next tick
            last_review_at: None,
            reviews: 0,
            progress: Vec::new(),
            done_at: None,
            done_note: None,
            extra: Map::new(),
        };
        let stored = serde_json::to_value(&goal).expect("a goal serializes");
        self.with_locked(|goals| {
            goals.push(stored);
            Ok(())
        })?;
        self.decision("goal_add", &goal, by, now, None);
        Ok(goal)
    }

    fn change(
        &self,
        goal_id: &str,
        event: &str,
        by: &str,
        now: f64,
        f: impl FnOnce(&mut Goal),
    ) -> Result<Goal, GoalError> {
        let goal = self.with_locked(|goals| {
            let i = Self::find_index(goals, goal_id)?;
            let mut goal: Goal = serde_json::from_value(goals[i].clone())
                .map_err(|e| GoalError(format!("goal {goal_id:?} cannot be read: {e}")))?;
            f(&mut goal);
            goals[i] = serde_json::to_value(&goal).expect("a goal serializes");
            Ok(goal)
        })?;
        self.decision(event, &goal, by, now, None);
        Ok(goal)
    }

    pub fn pause(&self, goal_id: &str, by: &str, now: f64) -> Result<Goal, GoalError> {
        self.change(goal_id, "goal_pause", by, now, |g| g.status = PAUSED.into())
    }

    pub fn resume(&self, goal_id: &str, by: &str, now: f64) -> Result<Goal, GoalError> {
        self.change(goal_id, "goal_resume", by, now, |g| {
            g.status = ACTIVE.into();
            g.next_review_at = Some(now);
        })
    }

    pub fn finish(&self, goal_id: &str, note: &str, by: &str, now: f64) -> Result<Goal, GoalError> {
        self.change(goal_id, "goal_done", by, now, |g| {
            g.status = DONE.into();
            g.done_at = Some(now);
            g.done_note = Some(clip(note, 500));
        })
    }

    pub fn remove(&self, goal_id: &str, by: &str, now: f64) -> Result<Goal, GoalError> {
        let goal = self.with_locked(|goals| {
            let i = Self::find_index(goals, goal_id)?;
            let removed = goals.remove(i);
            serde_json::from_value::<Goal>(removed)
                .map_err(|e| GoalError(format!("goal cannot be read: {e}")))
        })?;
        self.decision("goal_remove", &goal, by, now, None);
        Ok(goal)
    }

    /// Active goals whose review is due.
    pub fn due(&self, now: f64) -> Vec<Goal> {
        self.list(Some(ACTIVE)).into_iter().filter(|g| g.next_review_at.unwrap_or(0.0) <= now).collect()
    }

    /// A review was queued: the next one is due `every_hours` from now.
    pub fn scheduled(&self, goal_id: &str, now: f64) -> Result<(), GoalError> {
        self.with_locked(|goals| {
            let i = Self::find_index(goals, goal_id)?;
            let every =
                goals[i].get("every_hours").and_then(Value::as_f64).filter(|h| *h > 0.0).unwrap_or(24.0);
            goals[i]["next_review_at"] = json!(now + every * 3600.0);
            Ok(())
        })
    }

    /// A review finished: keep its progress line; a `GOAL_DONE` report finishes the goal.
    pub fn reviewed(&self, goal_id: &str, progress: &str, done: &str, now: f64) -> Option<Goal> {
        let goal = self
            .with_locked(|goals| {
                let i = Self::find_index(goals, goal_id)?;
                let mut goal: Goal =
                    serde_json::from_value(goals[i].clone()).map_err(|e| GoalError(e.to_string()))?;
                goal.last_review_at = Some(now);
                goal.reviews += 1;
                if !progress.is_empty() {
                    goal.progress.push(Progress { at: now, note: clip(progress, 500) });
                    let excess = goal.progress.len().saturating_sub(MAX_PROGRESS);
                    goal.progress.drain(..excess);
                }
                if !done.is_empty() && goal.status == ACTIVE {
                    goal.status = DONE.into();
                    goal.done_at = Some(now);
                    goal.done_note = Some(clip(done, 500));
                }
                goals[i] = serde_json::to_value(&goal).expect("a goal serializes");
                Ok(goal)
            })
            .ok()?;
        if !done.is_empty() {
            self.decision("goal_done", &goal, "agent (GOAL_DONE)", now, Some(done));
        }
        Some(goal)
    }

    /// Store what a review said about its goal.
    pub fn report_review(&self, goal_id: &str, text: &str, now: f64) -> Option<Goal> {
        let last = |re: &Regex| re.captures_iter(text).last().map(|c| c[1].to_string()).unwrap_or_default();
        self.reviewed(goal_id, &last(&PROGRESS_RE), &last(&DONE_RE), now)
    }
}

/// The prompt of a goal's review run.
pub fn review_prompt(goal: &Goal) -> String {
    let mut lines = vec![
        format!("Review the long-term goal {}: {}", goal.id, goal.title),
        String::new(),
        if goal.description.is_empty() {
            "(no further description)".into()
        } else {
            goal.description.clone()
        },
        String::new(),
    ];
    if goal.progress.is_empty() {
        lines.push("This is the first review.".into());
    } else {
        lines.push("What earlier reviews found (oldest first):".into());
        let start = goal.progress.len().saturating_sub(5);
        for entry in &goal.progress[start..] {
            let day = chrono::DateTime::from_timestamp(entry.at as i64, 0)
                .unwrap_or_default()
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d");
            lines.push(format!("- {day}: {}", entry.note));
        }
    }
    lines.push(String::new());
    lines.push(
        "Look at the current state with your tools rather than assuming it. Do what is needed now; queue \
         bigger pieces as FOLLOWUP tasks. If only the user can unblock it, ESCALATE with the exact question. \
         End your answer with one line `PROGRESS: <where the goal stands now and what the next review should \
         look at>`. Only if the goal has an end and it is reached, add `GOAL_DONE: <why>`."
            .into(),
    );
    lines.join("\n")
}

/// Queue a review for each active goal that is due and has none still open; returns how many
/// were queued. Finding work is always allowed: running it is the loop's (and the guard's) call.
pub fn discover_goal_reviews(queue: &TaskQueue, goals: &GoalStore, now: f64) -> usize {
    let open_reviews: std::collections::HashSet<String> = queue
        .list(None)
        .iter()
        .filter(|t| {
            crate::tasks::text(t, "source") == "goal" && OPEN_STATES.contains(&crate::tasks::status(t))
        })
        .map(goal_of)
        .collect();
    let mut made = 0;
    for goal in goals.list(Some(ACTIVE)) {
        let due_at = goal.next_review_at.unwrap_or(0.0);
        if open_reviews.contains(&goal.id) || due_at > now {
            continue;
        }
        let key_at = if goal.next_review_at.is_some_and(|at| at != 0.0) { due_at } else { now };
        let new = NewTask {
            title: format!("Goal review: {}", clip(&goal.title, 80)),
            source: "goal".into(),
            dedupe_key: Some(format!("goal:{}:{}", goal.id, key_at as i64)),
            reason: format!("long-term goal {}, reviewed every {} h", goal.id, hours_text(goal.every_hours)),
            goal: goal.id.clone(),
            ..NewTask::new(review_prompt(&goal))
        };
        match queue.add(new, now) {
            Ok(task) => {
                if let Err(e) = goals.scheduled(&goal.id, now) {
                    tracing::info!("goal {} changed while its review was queued: {e}", goal.id);
                }
                made += usize::from(task.is_some());
            }
            Err(e) => tracing::warn!("the review of goal {} was not queued: {e}", goal.id),
        }
    }
    made
}

/// The goal a review task belongs to (also read from its dedupe key, for older tasks).
pub fn goal_of(task: &Task) -> String {
    let goal = crate::tasks::text(task, "goal");
    if !goal.is_empty() {
        return goal;
    }
    let key = crate::tasks::text(task, "dedupe_key");
    if crate::tasks::text(task, "source") == "goal"
        && let Some(rest) = key.strip_prefix("goal:")
    {
        return rest.split(':').next().unwrap_or("").to_string();
    }
    String::new()
}

/// Store what a verified review task said about its goal.
pub fn report_review(goals: &GoalStore, task: &Task, text: &str, now: f64) -> Option<Goal> {
    let goal_id = goal_of(task);
    if goal_id.is_empty() {
        return None;
    }
    goals.report_review(&goal_id, text, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Limits;

    fn store() -> (tempfile::TempDir, GoalStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = GoalStore::new(Guard::new(dir.path().join("autonomy"), Limits::default()));
        (dir, s)
    }

    #[test]
    fn every_parsing() {
        assert_eq!(parse_every("6h").unwrap(), 6.0);
        assert_eq!(parse_every("2d").unwrap(), 48.0);
        assert_eq!(parse_every(" 1w ").unwrap(), 168.0);
        assert_eq!(parse_every("12").unwrap(), 12.0);
        assert_eq!(parse_every("1.5h").unwrap(), 1.5);
        assert!(parse_every("daily").is_err());
        assert_eq!(hours_text(24.0), "24");
        assert_eq!(hours_text(1.5), "1.5");
    }

    #[test]
    fn lifecycle_with_audit() {
        let (_d, s) = store();
        let g = s.add("  Keep   every VPS healthy ", "all hosts answer ping", 0.5, "cli", 100.0).unwrap();
        assert_eq!(
            (g.title.as_str(), g.every_hours, g.next_review_at),
            ("Keep every VPS healthy", 1.0, Some(100.0))
        );
        assert!(s.add(" ", "", 24.0, "cli", 0.0).is_err());
        assert_eq!(s.due(100.0).len(), 1);
        assert_eq!(s.pause(&g.id[..4], "cli", 101.0).unwrap().status, PAUSED);
        assert!(s.due(1e12).is_empty());
        let resumed = s.resume(&g.id, "cli", 200.0).unwrap();
        assert_eq!((resumed.status.as_str(), resumed.next_review_at), (ACTIVE, Some(200.0)));
        let done = s.finish(&g.id, "met", "cli", 300.0).unwrap();
        assert_eq!((done.status.as_str(), done.done_note.as_deref()), (DONE, Some("met")));
        assert!(s.pause("nope", "cli", 0.0).unwrap_err().0.contains("no goal"));
        s.remove(&g.id, "cli", 400.0).unwrap();
        assert!(s.list(None).is_empty());
        let log = std::fs::read_to_string(s.directory.join("audit.jsonl")).unwrap();
        let events: Vec<String> = log
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(events, vec!["goal_add", "goal_pause", "goal_resume", "goal_done", "goal_remove"]);
        assert!(Guard::new(s.directory.clone(), Limits::default()).verify_audit().0);
    }

    #[test]
    fn reviews_keep_progress_and_finish_goals() {
        let (_d, s) = store();
        let g = s.add("Ship staging", "", 6.0, "cli", 0.0).unwrap();
        assert!(review_prompt(&g).contains("This is the first review."));
        s.scheduled(&g.id, 10.0).unwrap();
        assert_eq!(s.get(&g.id).unwrap().next_review_at, Some(10.0 + 6.0 * 3600.0));
        let after = s.report_review(&g.id, "Checked.\nPROGRESS: half the checklist passes\n", 20.0).unwrap();
        assert_eq!((after.reviews, after.latest_progress()), (1, "half the checklist passes".to_string()));
        assert!(review_prompt(&after).contains("half the checklist passes"));
        let done =
            s.report_review(&g.id, "PROGRESS: all green\nGOAL_DONE: every check passes", 30.0).unwrap();
        assert_eq!((done.status.as_str(), done.done_note.as_deref()), (DONE, Some("every check passes")));
        for n in 0..25 {
            s.reviewed(&g.id, &format!("note {n}"), "", 40.0);
        }
        assert_eq!(s.get(&g.id).unwrap().progress.len(), MAX_PROGRESS);
        let silent = s.add("Other", "", 1.0, "cli", 0.0).unwrap();
        assert_eq!(
            s.report_review(&silent.id, "no line", 1.0).unwrap().latest_progress(),
            "reviewed 1x, no PROGRESS line reported"
        );
    }
}
