//! The autonomous task queue (port of `cron/tasks.py`): work clite found, was given, or gave
//! itself.
//!
//! A cron job is a *schedule*; a task is a *unit of work* with a lifecycle:
//!
//! ```text
//! pending ──claim──▶ running ──complete──▶ done
//!    ▲                  │
//!    │ retry (backoff)  ├──fail──▶ pending (attempts left) ─┐
//!    │                  │                                   │ attempts exhausted
//!    │                  └──escalate──▶ escalated ◀──────────┘
//!    └────────── reply (a human answered) ◀──┘
//! (any open state) ──cancel──▶ cancelled
//! ```
//!
//! The queue lives in `<home>/cron/autonomy/tasks.json` (`{"tasks": [...]}`), in the Python
//! build's format: tasks are kept as JSON objects, so fields this build does not know survive a
//! round trip. Every read-modify-write holds an OS file lock; `claim` hands a task to exactly
//! one worker with a lease, and every transition out of `running` is fenced on that lease, so a
//! worker that stalled past its lease cannot overwrite the result of the one that took over.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

use clite_core::signals::{SignalKind, emit};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub type Task = Map<String, Value>;

pub const PENDING: &str = "pending";
pub const RUNNING: &str = "running";
pub const DONE: &str = "done";
pub const FAILED: &str = "failed";
pub const ESCALATED: &str = "escalated";
pub const CANCELLED: &str = "cancelled";
/// A planned task waiting for its sub-tasks.
pub const WAITING: &str = "waiting";
/// Work clite suggests on its own: never claimed until a person approves it.
pub const PROPOSED: &str = "proposed";
pub const OPEN_STATES: &[&str] = &[PENDING, RUNNING, ESCALATED, WAITING];
pub const FINAL_STATES: &[&str] = &[DONE, FAILED, CANCELLED];

pub const PRIORITIES: &[(&str, i64)] = &[("low", 0), ("normal", 1), ("high", 2), ("urgent", 3)];
pub const MAX_REPLANS: i64 = 2;
pub const MAX_PROMPT_CHARS: usize = 20_000;
pub const MAX_TITLE_CHARS: usize = 120;
pub const MAX_ATTEMPT_LOG: usize = 5;
pub const KEEP_FINISHED: usize = 300;
pub const AGING_SECONDS: f64 = 3600.0;
pub const MAX_AGING_LEVELS: f64 = 2.0;
const MAX_EFFECTS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskError(pub String);

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TaskError {}

fn err<T>(message: impl Into<String>) -> Result<T, TaskError> {
    Err(TaskError(message.into()))
}

// ── field helpers (tasks are JSON objects, as in Python) ─────────────────────────────────

pub fn text(task: &Task, key: &str) -> String {
    match task.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

pub fn num(task: &Task, key: &str) -> f64 {
    match task.get(key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => 0.0,
    }
}

pub fn int(task: &Task, key: &str) -> i64 {
    num(task, key) as i64
}

pub fn int_or(task: &Task, key: &str, default: i64) -> i64 {
    if task.get(key).is_none_or(Value::is_null) { default } else { int(task, key) }
}

pub fn status(task: &Task) -> &str {
    task.get("status").and_then(Value::as_str).unwrap_or("?")
}

pub fn id(task: &Task) -> &str {
    task.get("id").and_then(Value::as_str).unwrap_or("")
}

fn strings(task: &Task, key: &str) -> Vec<String> {
    task.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect())
        .unwrap_or_default()
}

pub fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

pub fn priority_name(level: i64) -> &'static str {
    PRIORITIES.iter().find(|(_, v)| *v == level).map(|(n, _)| *n).unwrap_or("normal")
}

/// `low|normal|high|urgent` or `0`-`3`; empty is `normal`.
pub fn parse_priority(value: &Value) -> Result<i64, TaskError> {
    let names = || PRIORITIES.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ");
    match value {
        Value::Null => Ok(1),
        Value::Bool(_) => err(format!("priority must be one of {} (got {value})", names())),
        Value::Number(n) => Ok(n.as_i64().unwrap_or(1).clamp(0, 3)),
        Value::String(s) => {
            let name = s.trim().to_ascii_lowercase();
            if name.is_empty() {
                return Ok(1);
            }
            if name.chars().all(|c| c.is_ascii_digit()) {
                return Ok(name.parse::<i64>().unwrap_or(3).clamp(0, 3));
            }
            PRIORITIES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| *v)
                .ok_or_else(|| TaskError(format!("priority must be one of {} (got {s:?})", names())))
        }
        other => err(format!("priority must be one of {} (got {other})", names())),
    }
}

/// The prompt and title of a new task, refused when empty, too long or flagged by the scan.
pub fn check_text(prompt: &str, title: &str) -> Result<(String, String), TaskError> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return err("a task needs a prompt: what the agent should do");
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return err(format!("the prompt is longer than {MAX_PROMPT_CHARS} characters"));
    }
    let threats = clite_state::threats::scan_text(&format!("{prompt}\n{title}"));
    if !threats.is_empty() {
        // A task runs unattended with the agent's tools: same bar as a cron prompt.
        return err(format!(
            "the task was rejected by the security scan ({})",
            clite_state::threats::describe(&threats)
        ));
    }
    let base = if title.trim().is_empty() { prompt.lines().next().unwrap_or("") } else { title };
    let title = clip(&base.split_whitespace().collect::<Vec<_>>().join(" "), MAX_TITLE_CHARS);
    Ok((prompt.to_string(), title))
}

/// Priority plus aging, so a low task that has waited long enough still gets its turn.
pub fn effective_priority(task: &Task, now: f64) -> f64 {
    let since = match num(task, "enqueued_at") {
        t if t > 0.0 => t,
        _ => match num(task, "created_at") {
            t if t > 0.0 => t,
            _ => now,
        },
    };
    let waited = (now - since).max(0.0);
    int_or(task, "priority", 1) as f64 + MAX_AGING_LEVELS.min(waited / AGING_SECONDS)
}

/// Exponential backoff for the retry after `attempt` failed attempts.
pub fn backoff_seconds(attempt: i64, base: f64, cap: f64) -> f64 {
    cap.min(base * 2f64.powi((attempt - 1).max(0) as i32))
}

/// How the escalation of a task that was given up starts; anything else is a question.
const GIVEN_UP: &[&str] =
    &["failed after", "the task kept stalling", "the plan failed after", "Gave up after"];

/// Whether an escalated task ran out of attempts (rather than asked something).
pub fn given_up(task: &Task) -> bool {
    status(task) == ESCALATED && {
        let why = text(task, "escalation");
        GIVEN_UP.iter().any(|start| why.starts_with(start))
    }
}

/// When a task that waits for a person began to.
pub fn escalated_at(task: &Task) -> f64 {
    let at = num(task, "escalated_at");
    if at > 0.0 {
        return at;
    }
    let history = task.get("history").and_then(Value::as_array).into_iter().flatten();
    history
        .rev()
        .find(|e| e.get("event").and_then(Value::as_str) == Some("escalated"))
        .and_then(|e| e.get("at").and_then(Value::as_f64))
        .unwrap_or(0.0)
}

/// A prerequisite that will not finish: failed, cancelled, or escalated after its attempts ran
/// out (a question may still be answered, so it is waited on).
fn will_not_finish(task: &Task) -> bool {
    matches!(status(task), FAILED | CANCELLED) || given_up(task)
}

fn finished(task: &Task) -> bool {
    FINAL_STATES.contains(&status(task))
}

/// How many of `tasks` are neither finished nor a mere proposal.
pub fn open_tasks(tasks: &[Task]) -> usize {
    tasks.iter().filter(|t| OPEN_STATES.contains(&status(t))).count()
}

/// Whether the task is a step of a plan.
fn planned(task: &Task) -> bool {
    task.get("planned").and_then(Value::as_bool).unwrap_or(false)
}

fn locked_resources(tasks: &[Task], now: f64) -> HashSet<String> {
    tasks
        .iter()
        .filter(|t| status(t) == RUNNING && num(t, "lease_until") > now)
        .flat_map(|t| strings(t, "resources"))
        .collect()
}

fn note(task: &mut Task, when: f64, event: &str, detail: &str) {
    let history = task.entry("history").or_insert_with(|| json!([]));
    if !history.is_array() {
        *history = json!([]);
    }
    let list = history.as_array_mut().unwrap();
    list.push(json!({"at": when, "event": event, "detail": detail}));
    let excess = list.len().saturating_sub(20);
    list.drain(..excess);
}

fn set(task: &mut Task, pairs: Value) {
    if let Value::Object(map) = pairs {
        for (k, v) in map {
            task.insert(k, v);
        }
    }
}

/// End a task that is not needed any more. A worker that still runs it finds out when it next
/// renews its lease; its result is discarded.
fn cancel(task: &mut Task, now: f64, why: &str) {
    set(task, json!({"status": CANCELLED, "lease_owner": null, "lease_until": null, "finished_at": now}));
    note(task, now, "cancelled", &clip(why, 200));
}

/// Leave a task that ran out of attempts to a person. Not a question: it has no time by which an
/// answer is expected, and no default from an earlier question may answer it.
fn give_up(task: &mut Task, now: f64, escalation: &str, detail: &str) {
    set(
        task,
        json!({"status": ESCALATED, "escalation": escalation, "escalation_default": "",
               "escalated_at": null, "lease_owner": null, "lease_until": null}),
    );
    note(task, now, "escalated", &clip(detail, 300));
}

/// Drop the oldest finished tasks past [`KEEP_FINISHED`], but none an open one still needs: what
/// it depends on, and the sub-tasks of a plan that is still going.
fn prune(tasks: &mut Vec<Task>) {
    let excess = tasks.iter().filter(|t| finished(t)).count().saturating_sub(KEEP_FINISHED);
    if excess == 0 {
        return;
    }
    let open: Vec<&Task> = tasks.iter().filter(|t| !finished(t)).collect();
    let parents: HashSet<&str> = open.iter().map(|t| id(t)).collect();
    let needed: HashSet<String> = open.iter().flat_map(|t| strings(t, "depends_on")).collect();
    let mut old: Vec<(f64, String)> = tasks
        .iter()
        .filter(|t| finished(t) && !needed.contains(id(t)))
        .filter(|t| !(planned(t) && parents.contains(text(t, "parent_id").as_str())))
        .map(|t| (num(t, "finished_at"), id(t).to_string()))
        .collect();
    old.sort_by(|a, b| a.0.total_cmp(&b.0));
    let drop: HashSet<String> = old.into_iter().take(excess).map(|(_, id)| id).collect();
    tasks.retain(|t| !drop.contains(id(t)));
}

/// What a new task carries besides its prompt (`TaskQueue::add`'s keyword arguments).
#[derive(Debug, Clone)]
pub struct NewTask {
    pub prompt: String,
    pub title: String,
    pub priority: Value,
    pub source: String,
    pub dedupe_key: Option<String>,
    pub parent_id: Option<String>,
    pub max_attempts: i64,
    pub verify: Value,
    pub deliver: Option<String>,
    pub origin: Option<Value>,
    pub toolsets: Option<Vec<String>>,
    pub not_before: Option<f64>,
    pub max_open: Option<usize>,
    /// At most this many open tasks that agents queued ([`by_agent`]).
    pub max_by_agents: Option<usize>,
    pub max_depth: Option<i64>,
    pub depends_on: Vec<String>,
    pub plan: bool,
    pub proposed: bool,
    pub reason: String,
    pub goal: String,
    pub resources: Vec<String>,
}

impl Default for NewTask {
    fn default() -> Self {
        NewTask {
            prompt: String::new(),
            title: String::new(),
            priority: json!("normal"),
            source: "user".into(),
            dedupe_key: None,
            parent_id: None,
            max_attempts: 3,
            verify: json!({}),
            deliver: None,
            origin: None,
            toolsets: None,
            not_before: None,
            max_open: None,
            max_by_agents: None,
            max_depth: None,
            depends_on: Vec::new(),
            plan: false,
            proposed: false,
            reason: String::new(),
            goal: String::new(),
            resources: Vec::new(),
        }
    }
}

impl NewTask {
    pub fn new(prompt: impl Into<String>) -> Self {
        NewTask { prompt: prompt.into(), ..NewTask::default() }
    }

    /// What is wrong with the task itself, whatever the queue holds.
    pub fn check(&self) -> Result<(), TaskError> {
        check_text(&self.prompt, &self.title)?;
        parse_priority(&self.priority).map(drop)
    }
}

/// Whether an agent queued the task (its `agent_task` tool, or a follow-up of a run).
fn by_agent(task: &Task) -> bool {
    let source = text(task, "source");
    source.starts_with("agent") || source.starts_with("followup:")
}

/// One step of a plan: `key` is local to the plan; `depends_on` names other keys.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    pub key: String,
    pub title: String,
    pub prompt: String,
    pub depends_on: Vec<String>,
}

/// `tasks.json`.
#[derive(Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    tasks: Vec<Value>,
}

impl Stored {
    fn tasks(&self) -> Vec<Task> {
        let tasks = self.tasks.iter().filter_map(Value::as_object);
        tasks.filter(|t| !id(t).is_empty()).cloned().collect()
    }
}

/// The queue of one home: `<home>/cron/autonomy/tasks.json`.
#[derive(Debug, Clone)]
pub struct TaskQueue {
    pub directory: PathBuf,
    pub path: PathBuf,
}

impl TaskQueue {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        let directory = directory.into();
        TaskQueue { path: directory.join("tasks.json"), directory }
    }

    pub fn for_home(paths: &clite_core::Paths) -> Self {
        TaskQueue::new(crate::cron_dir(paths).join("autonomy"))
    }

    // ── storage ──────────────────────────────────────────────────────────────────────────

    /// Read, change and write the queue under its lock (never nest another file lock inside).
    /// Nothing is written when `change` failed or changed nothing. A task that now waits for a
    /// person is news for whoever listens ([`SignalKind::TaskChanged`]).
    fn transaction<R>(
        &self,
        change: impl FnOnce(&mut Vec<Task>) -> Result<R, TaskError>,
    ) -> Result<R, TaskError> {
        let mut parked = Vec::new();
        let lock = self.directory.join(".tasks.lock");
        let result = clite_core::io::update_json(&self.path, &lock, |stored: &mut Stored| {
            let before = stored.tasks();
            let mut tasks = before.clone();
            let result = change(&mut tasks);
            if result.is_err() || tasks == before {
                return (result, false);
            }
            let for_a_person = |t: &&Task| matches!(status(t), ESCALATED | PROPOSED);
            let waited: HashSet<&str> = before.iter().filter(for_a_person).map(id).collect();
            let waits = tasks.iter().filter(for_a_person).map(id);
            parked = waits.filter(|i| !waited.contains(i)).map(str::to_string).collect();
            prune(&mut tasks);
            stored.tasks = tasks.into_iter().map(Value::Object).collect();
            (result, true)
        });
        let result = result.map_err(|e| {
            TaskError(format!("the task queue {} cannot be changed: {e}", self.path.display()))
        })?;
        for task in parked {
            emit(SignalKind::TaskChanged, task);
        }
        result
    }

    /// A transition `worker` makes in a task it holds: `None` when it does not hold it any more,
    /// or when the queue could not be written (the lease then runs out and the task runs again).
    fn transition<R>(&self, task_id: &str, worker: &str, change: impl FnOnce(&mut Task) -> R) -> Option<R> {
        self.transaction(|tasks| Ok(Self::owned(tasks, task_id, worker).map(|i| change(&mut tasks[i]))))
            .unwrap_or_else(|e| {
                tracing::warn!("task {task_id}: its state was not saved: {e}");
                None
            })
    }

    fn find(tasks: &[Task], task_id: &str) -> Result<usize, TaskError> {
        if let Some(i) = tasks.iter().position(|t| id(t) == task_id) {
            return Ok(i);
        }
        let hits: Vec<usize> =
            (0..tasks.len()).filter(|&i| !task_id.is_empty() && id(&tasks[i]).starts_with(task_id)).collect();
        match hits.as_slice() {
            [one] => Ok(*one),
            [] => err(format!("no task with id {task_id:?}")),
            _ => err(format!("task id {task_id:?} is ambiguous")),
        }
    }

    /// The task when `worker` still holds its lease; `None` (and a log line) otherwise.
    fn owned(tasks: &[Task], task_id: &str, worker: &str) -> Option<usize> {
        let i = Self::find(tasks, task_id).ok()?;
        let task = &tasks[i];
        if status(task) != RUNNING || task.get("lease_owner").and_then(Value::as_str) != Some(worker) {
            tracing::warn!(
                "task {task_id}: stale result from {worker} ignored (status {}, owner {})",
                status(task),
                text(task, "lease_owner")
            );
            return None;
        }
        Some(i)
    }

    // ── queries ──────────────────────────────────────────────────────────────────────────

    pub fn list(&self, wanted: Option<&str>) -> Vec<Task> {
        let mut tasks = crate::load::<Stored>(&self.path).tasks();
        tasks.retain(|t| wanted.is_none_or(|s| status(t) == s));
        tasks
    }

    pub fn get(&self, task_id: &str) -> Option<Task> {
        let mut tasks = self.list(None);
        Self::find(&tasks, task_id).ok().map(|i| tasks.swap_remove(i))
    }

    pub fn counts(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for task in self.list(None) {
            *counts.entry(status(&task).to_string()).or_insert(0) += 1;
        }
        counts
    }

    // ── creation ─────────────────────────────────────────────────────────────────────────

    /// Queue a task. `Ok(None)` when `dedupe_key` is already known. The dedupe check and the
    /// insert happen in one locked transaction, so two discoverers racing on the same finding
    /// create exactly one task.
    pub fn add(&self, new: NewTask, now: f64) -> Result<Option<Task>, TaskError> {
        let (prompt, title) = check_text(&new.prompt, &new.title)?;
        let level = parse_priority(&new.priority)?;
        let attempts = new.max_attempts.clamp(1, 10);
        self.transaction(|tasks| {
            if let Some(key) = &new.dedupe_key
                && tasks.iter().any(|t| t.get("dedupe_key").and_then(Value::as_str) == Some(key.as_str()))
            {
                return Ok(None);
            }
            let mut depth = 0;
            if let Some(parent_id) = &new.parent_id {
                depth = tasks.iter().find(|t| id(t) == parent_id).map_or(1, |p| int(p, "depth") + 1);
                if let Some(max) = new.max_depth
                    && depth > max
                {
                    return err(format!("follow-up chain is deeper than {max}; not queued"));
                }
            }
            if new.proposed {
                let limit = new.max_open.filter(|n| *n > 0).unwrap_or(20);
                let waiting = tasks.iter().filter(|t| status(t) == PROPOSED).count();
                if waiting >= limit {
                    return err(format!("{waiting} proposals are already waiting for a decision"));
                }
            } else if let Some(max) = new.max_open {
                let open = open_tasks(tasks);
                if open >= max {
                    return err(format!("the queue already holds {open} open tasks (limit {max})"));
                }
            }
            if let Some(max) = new.max_by_agents
                && tasks.iter().filter(|t| by_agent(t) && OPEN_STATES.contains(&status(t))).count() >= max
            {
                return err(format!("open task limit reached ({max}); cancel or wait for existing tasks"));
            }
            let resources: BTreeSet<String> =
                new.resources.iter().map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
            let task = json!({
                "id": new_id(),
                "title": title,
                "prompt": prompt,
                "priority": level,
                "status": if new.proposed { PROPOSED } else { PENDING },
                "reason": clip(&new.reason, 500),
                "source": new.source,
                "goal": if new.goal.is_empty() { Value::Null } else { json!(new.goal) },
                "resources": resources.into_iter().collect::<Vec<_>>(),
                "dedupe_key": new.dedupe_key,
                "parent_id": new.parent_id,
                "depth": depth,
                "attempts": 0,
                "max_attempts": attempts,
                "verify": if new.verify.is_object() { new.verify.clone() } else { json!({}) },
                "deliver": new.deliver,
                "origin": new.origin,
                "toolsets": new.toolsets,
                "created_at": now,
                "enqueued_at": now,
                "next_attempt_at": new.not_before.unwrap_or(now),
                "lease_owner": null,
                "lease_until": null,
                "feedback": null,
                "human_reply": null,
                "escalation": null,
                "result": null,
                "verification": null,
                "error": null,
                "finished_at": null,
                "depends_on": new.depends_on,
                "plan": new.plan,
                "phase": if new.plan { "plan" } else { "work" },
                "replans": 0,
                "history": [],
            });
            let Value::Object(task) = task else { unreachable!() };
            tasks.push(task.clone());
            Ok(Some(task))
        })
    }

    // ── claiming (the scheduler side) ────────────────────────────────────────────────────

    /// Atomically take the most urgent ready task for `worker`; `None` when idle. A running
    /// task whose lease expired is taken back here, and the lost run counts as an attempt.
    pub fn claim(&self, worker: &str, lease_seconds: f64, now: f64) -> Result<Option<Task>, TaskError> {
        self.transaction(|tasks| {
            settle(tasks, now);
            let first = ready(tasks, now).first().copied();
            Ok(first.map(|i| lease(&mut tasks[i], worker, lease_seconds, now)))
        })
    }

    /// The most urgent ready tasks, at most `limit`: for whoever runs them one after another and
    /// takes each with [`TaskQueue::claim_one`] when its turn comes. Taken all at once, the lease
    /// of the last would run out while it waits.
    pub fn next(&self, limit: usize, now: f64) -> Result<Vec<String>, TaskError> {
        self.transaction(|tasks| {
            settle(tasks, now);
            Ok(ready(tasks, now).into_iter().take(limit).map(|i| id(&tasks[i]).to_string()).collect())
        })
    }

    /// [`TaskQueue::claim`] for this one task; `None` when it is not ready any more.
    pub fn claim_one(
        &self,
        task_id: &str,
        worker: &str,
        lease_seconds: f64,
        now: f64,
    ) -> Result<Option<Task>, TaskError> {
        self.transaction(|tasks| {
            let found = ready(tasks, now).into_iter().find(|&i| id(&tasks[i]) == task_id);
            Ok(found.map(|i| lease(&mut tasks[i], worker, lease_seconds, now)))
        })
    }

    /// Turn a planning run's steps into sub-tasks and park the parent until they finish.
    pub fn wait_for_plan(
        &self,
        task_id: &str,
        worker: &str,
        steps: &[PlanStep],
        now: f64,
    ) -> Result<Option<Vec<Task>>, TaskError> {
        let mut checked = Vec::new();
        for step in steps {
            let prompt = if step.prompt.trim().is_empty() { &step.title } else { &step.prompt };
            checked.push(check_text(prompt, &step.title)?);
        }
        self.transaction(|tasks| {
            let Some(pi) = Self::owned(tasks, task_id, worker) else { return Ok(None) };
            let ids: HashMap<String, String> = steps.iter().map(|s| (s.key.clone(), new_id())).collect();
            let parent = tasks[pi].clone();
            let mut created = Vec::new();
            for (step, (prompt, title)) in steps.iter().zip(checked) {
                let child = json!({
                    "dedupe_key": null, "lease_owner": null, "lease_until": null, "feedback": null,
                    "human_reply": null, "escalation": null, "result": null, "verification": null,
                    "error": null, "finished_at": null,
                    "id": ids[&step.key],
                    "title": title,
                    "prompt": prompt,
                    "priority": int_or(&parent, "priority", 1),
                    "status": PENDING,
                    "source": format!("plan:{}", id(&parent)),
                    "parent_id": id(&parent),
                    "planned": true,
                    // Which plan of the parent this step belongs to: a re-plan's steps are not
                    // judged by the failed steps of the plan before.
                    "plan_round": int(&parent, "replans"),
                    "depth": int(&parent, "depth") + 1,
                    "attempts": 0,
                    "max_attempts": int_or(&parent, "max_attempts", 3),
                    "verify": {},
                    "deliver": null,
                    "origin": parent.get("origin").cloned().unwrap_or(Value::Null),
                    "toolsets": parent.get("toolsets").cloned().unwrap_or(Value::Null),
                    "created_at": now,
                    "enqueued_at": now,
                    "next_attempt_at": now,
                    "depends_on": step.depends_on.iter().filter_map(|d| ids.get(d).cloned()).collect::<Vec<_>>(),
                    "plan": false,
                    "phase": "work",
                    "replans": 0,
                    "history": [],
                });
                let Value::Object(child) = child else { unreachable!() };
                tasks.push(child.clone());
                created.push(child);
            }
            let parent = &mut tasks[pi];
            set(parent, json!({"status": WAITING, "lease_owner": null, "lease_until": null, "feedback": null}));
            note(parent, now, "planned", &format!("{} sub-tasks", created.len()));
            Ok(Some(created))
        })
    }

    /// Store run metadata (an assessment, a phase, a model rung) on a task this worker holds.
    pub fn annotate(&self, task_id: &str, worker: &str, fields: Value) -> bool {
        self.transition(task_id, worker, |task| set(task, fields)).is_some()
    }

    /// Note an outward action a run of the task just completed. It is noted also when the run has
    /// lost its lease meanwhile: what was sent was sent, and the next run must know.
    pub fn record_effect(&self, task_id: &str, key: &str, entry: Value) -> bool {
        self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            let effects = tasks[i].entry("effects").or_insert_with(|| json!({}));
            if !effects.is_object() {
                *effects = json!({});
            }
            let map = effects.as_object_mut().unwrap();
            map.insert(key.to_string(), entry);
            if map.len() > MAX_EFFECTS {
                let mut keys: Vec<(String, f64)> = map
                    .iter()
                    .map(|(k, v)| (k.clone(), v.get("at").and_then(Value::as_f64).unwrap_or(0.0)))
                    .collect();
                keys.sort_by(|a, b| a.1.total_cmp(&b.1));
                for (old, _) in keys.into_iter().take(map.len() - MAX_EFFECTS) {
                    map.remove(&old);
                }
            }
            Ok(())
        })
        .inspect_err(|e| tracing::warn!("task {task_id}: an action it did was not noted: {e}"))
        .is_ok()
    }

    /// Hand a running task back without counting the attempt (a stop, not a failure).
    pub fn release(&self, task_id: &str, worker: &str, reason: &str, now: f64) -> Option<Task> {
        self.transition(task_id, worker, |task| {
            let attempts = (int_or(task, "attempts", 1) - 1).max(0);
            set(
                task,
                json!({"status": PENDING, "lease_owner": null, "lease_until": null,
                       "attempts": attempts, "next_attempt_at": now}),
            );
            note(task, now, "released", &clip(reason, 200));
            task.clone()
        })
    }

    /// Extend the lease while the worker is still making progress; `false` when it is not the
    /// worker's any more. Asked often, it is written only once a quarter of the lease is gone. An
    /// error means that nobody knows: the lease still stands as it was.
    pub fn renew(
        &self,
        task_id: &str,
        worker: &str,
        lease_seconds: f64,
        now: f64,
    ) -> Result<bool, TaskError> {
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(false) };
            if num(&tasks[i], "lease_until") < now + lease_seconds * 0.75 {
                tasks[i].insert("lease_until".into(), json!(now + lease_seconds));
            }
            Ok(true)
        })
    }

    pub fn complete(
        &self,
        task_id: &str,
        worker: &str,
        result: &str,
        verification: Value,
        session_id: Option<&str>,
        now: f64,
    ) -> Option<Task> {
        self.transition(task_id, worker, |task| {
            set(
                task,
                json!({"status": DONE, "result": clip(result, 20_000), "verification": verification,
                       "session_id": session_id, "lease_owner": null, "lease_until": null,
                       "finished_at": now, "error": null}),
            );
            note(task, now, "done", "");
            task.clone()
        })
    }

    /// Record a failed attempt: retry with backoff, or escalate when attempts are spent.
    /// `attempt_note` (what the attempt tried and how it ended) goes into a short log the next
    /// attempt's prompt shows, so a retry tries something different.
    pub fn fail(&self, task_id: &str, worker: &str, failure: Failure, now: f64) -> Option<Task> {
        self.transition(task_id, worker, |task| {
            let attempts = int(task, "attempts");
            if let Some(attempt_note) = failure.attempt_note.as_deref().filter(|n| !n.is_empty()) {
                let log = task.entry("attempt_log").or_insert_with(|| json!([]));
                if !log.is_array() {
                    *log = json!([]);
                }
                let list = log.as_array_mut().unwrap();
                list.push(json!({"attempt": attempts, "note": clip(attempt_note, 600)}));
                let excess = list.len().saturating_sub(MAX_ATTEMPT_LOG);
                list.drain(..excess);
            }
            set(
                task,
                json!({"error": clip(&failure.error, 2000), "feedback": failure.feedback,
                       "verification": failure.verification, "lease_owner": null, "lease_until": null}),
            );
            if attempts < int_or(task, "max_attempts", 1) {
                let at = now + backoff_seconds(attempts, failure.retry_base, failure.retry_cap);
                set(task, json!({"status": PENDING, "next_attempt_at": at}));
                note(task, now, "retry", &clip(&failure.error, 300));
            } else {
                let escalation = format!("failed after {attempts} attempt(s): {}", clip(&failure.error, 500));
                give_up(task, now, &escalation, &failure.error);
            }
            task.clone()
        })
    }

    /// The agent asked for a person: park the task until someone replies. `default` is what
    /// the agent will do when nobody answers in time; empty means it waits.
    pub fn escalate(
        &self,
        task_id: &str,
        worker: &str,
        question: &str,
        result: &str,
        default: &str,
        now: f64,
    ) -> Option<Task> {
        self.transition(task_id, worker, |task| {
            let result = if result.is_empty() {
                task.get("result").cloned().unwrap_or(Value::Null)
            } else {
                json!(clip(result, 20_000))
            };
            set(
                task,
                json!({"status": ESCALATED, "escalation": clip(question, 2000),
                       "escalation_default": clip(default, 1000), "escalated_at": now,
                       "escalation_reminded": false, "result": result,
                       "lease_owner": null, "lease_until": null}),
            );
            note(task, now, "escalated", &clip(question, 300));
            task.clone()
        })
    }

    // ── the human side ───────────────────────────────────────────────────────────────────

    /// A person answered an escalation: the task goes back to the queue with the answer.
    pub fn reply(&self, task_id: &str, answer: &str, now: f64) -> Result<Task, TaskError> {
        let answer = answer.trim();
        if answer.is_empty() {
            return err("a reply needs text");
        }
        let threats = clite_state::threats::scan_text(answer);
        if !threats.is_empty() {
            return err(format!(
                "the reply was rejected by the security scan ({})",
                clite_state::threats::describe(&threats)
            ));
        }
        self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            let task = &mut tasks[i];
            if !matches!(status(task), ESCALATED | FAILED) {
                return err(format!("task {} is {}, not waiting for a reply", id(task), status(task)));
            }
            set(
                task,
                json!({"status": PENDING, "human_reply": clip(answer, 4000), "attempts": 0,
                       "next_attempt_at": now, "enqueued_at": now, "error": null,
                       "escalated_at": null, "escalation_reminded": false,
                       "escalation_notified_at": null}),
            );
            note(task, now, "reply", &clip(answer, 300));
            Ok(task.clone())
        })
    }

    /// A person accepted a proposal: it becomes ordinary queued work.
    pub fn approve(&self, task_id: &str, now: f64) -> Result<Task, TaskError> {
        self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            let task = &mut tasks[i];
            if status(task) != PROPOSED {
                return err(format!("task {} is {}, not a proposal", id(task), status(task)));
            }
            set(task, json!({"status": PENDING, "next_attempt_at": now, "enqueued_at": now}));
            note(task, now, "approved", "");
            Ok(task.clone())
        })
    }

    /// A person declined a proposal (`ignored`: nobody answered it before it expired). It
    /// stays as a record, so it is never proposed again.
    pub fn reject(&self, task_id: &str, reason: &str, ignored: bool, now: f64) -> Result<Task, TaskError> {
        let word = if ignored { "expired" } else { "rejected" };
        self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            let task = &mut tasks[i];
            if status(task) != PROPOSED {
                return err(format!("task {} is {}, not a proposal", id(task), status(task)));
            }
            set(
                task,
                json!({"status": CANCELLED, "finished_at": now, "error": clip(&format!("{word}: {reason}"), 300)}),
            );
            note(task, now, word, &clip(reason, 200));
            Ok(task.clone())
        })
    }

    pub fn cancel(&self, task_id: &str, now: f64) -> Result<Task, TaskError> {
        self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            if finished(&tasks[i]) {
                return err(format!("task {} is already {}", id(&tasks[i]), status(&tasks[i])));
            }
            cancel(&mut tasks[i], now, "");
            let task = tasks[i].clone();
            // A cancelled plan's sub-tasks have nothing left to serve, nor have theirs.
            let mut parents = vec![id(&task).to_string()];
            while let Some(parent) = parents.pop() {
                for child in tasks.iter_mut() {
                    if planned(child) && !finished(child) && text(child, "parent_id") == parent {
                        cancel(child, now, "parent cancelled");
                        parents.push(id(child).to_string());
                    }
                }
            }
            Ok(task)
        })
    }

    pub fn set_priority(&self, task_id: &str, priority: &Value) -> Result<Task, TaskError> {
        let level = parse_priority(priority)?;
        self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            tasks[i].insert("priority".into(), json!(level));
            Ok(tasks[i].clone())
        })
    }

    /// Set `key` only when it is unset, in one transaction: the process that gets `true`
    /// sends the message, so two processes never both do.
    pub fn claim_notice(&self, task_id: &str, key: &str, now: f64) -> bool {
        self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            let set_already = match tasks[i].get(key) {
                None | Some(Value::Null) | Some(Value::Bool(false)) => false,
                Some(Value::Number(n)) => n.as_f64() != Some(0.0),
                Some(Value::String(s)) => !s.is_empty(),
                Some(_) => true,
            };
            if set_already {
                return Ok(false);
            }
            tasks[i].insert(key.into(), json!(now));
            Ok(true)
        })
        .unwrap_or(false)
    }

    /// Give a claimed notice back (its delivery failed), so a later tick sends it.
    pub fn release_notice(&self, task_id: &str, key: &str) {
        let _ = self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            tasks[i].insert(key.into(), Value::Null);
            Ok(())
        });
    }
}

/// What `TaskQueue::fail` records.
#[derive(Debug, Clone)]
pub struct Failure {
    pub error: String,
    pub feedback: Option<String>,
    pub verification: Value,
    pub retry_base: f64,
    pub retry_cap: f64,
    pub attempt_note: Option<String>,
}

impl Failure {
    pub fn new(error: impl Into<String>) -> Self {
        Failure {
            error: error.into(),
            feedback: None,
            verification: Value::Null,
            retry_base: 60.0,
            retry_cap: 3600.0,
            attempt_note: None,
        }
    }
}

/// Bring the queue up to date: runs whose worker is gone, plans that are done or broken, and
/// tasks whose prerequisite will not finish.
fn settle(tasks: &mut [Task], now: f64) {
    for task in tasks.iter_mut() {
        if status(task) == RUNNING && num(task, "lease_until") <= now {
            let detail = format!("worker {} lost its lease", text(task, "lease_owner"));
            note(task, now, "lease_expired", &detail);
            set(task, json!({"status": PENDING, "lease_owner": null, "lease_until": null}));
            if int(task, "attempts") >= int_or(task, "max_attempts", 1) {
                give_up(task, now, "the task kept stalling and ran out of attempts", &detail);
            }
        }
    }
    settle_plans(tasks, now);
    // Until nothing changes: a task cancelled here may be what another one waits for.
    loop {
        let broken = (0..tasks.len()).find_map(|i| {
            if status(&tasks[i]) != PENDING {
                return None;
            }
            // Running on a prerequisite that never happened would rest on a false assumption:
            // cancel, and say which one.
            strings(&tasks[i], "depends_on").iter().find_map(|wanted| {
                match tasks.iter().find(|t| id(t) == wanted) {
                    None => Some((i, "a prerequisite that no longer exists".to_string())),
                    Some(t) if will_not_finish(t) => {
                        Some((i, format!("prerequisite {} ({}) {}", id(t), text(t, "title"), status(t))))
                    }
                    Some(_) => None,
                }
            })
        });
        let Some((i, which)) = broken else { break };
        cancel(&mut tasks[i], now, &which);
        set(&mut tasks[i], json!({"error": format!("cancelled: {which}")}));
    }
}

/// The tasks that may start now, the most urgent first.
fn ready(tasks: &[Task], now: f64) -> Vec<usize> {
    let done: HashSet<&str> = tasks.iter().filter(|t| status(t) == DONE).map(id).collect();
    let held = locked_resources(tasks, now);
    let mut ready: Vec<usize> = (0..tasks.len())
        .filter(|&i| status(&tasks[i]) == PENDING && num(&tasks[i], "next_attempt_at") <= now)
        .filter(|&i| strings(&tasks[i], "depends_on").iter().all(|d| done.contains(d.as_str())))
        // Another running task may hold a file, host or port it needs.
        .filter(|&i| !strings(&tasks[i], "resources").iter().any(|r| held.contains(r)))
        .collect();
    ready.sort_by(|&a, &b| {
        effective_priority(&tasks[b], now)
            .total_cmp(&effective_priority(&tasks[a], now))
            .then(num(&tasks[a], "created_at").total_cmp(&num(&tasks[b], "created_at")))
    });
    ready
}

/// Hand `task` to `worker` for a new run.
fn lease(task: &mut Task, worker: &str, lease_seconds: f64, now: f64) -> Task {
    let (attempts, runs) = (int(task, "attempts") + 1, int(task, "runs") + 1);
    set(
        task,
        json!({"status": RUNNING, "lease_owner": worker, "lease_until": now + lease_seconds,
               "attempts": attempts, "runs": runs, "started_at": now}),
    );
    note(task, now, "claimed", worker);
    task.clone()
}

/// Move waiting parents on: all sub-tasks done → synthesize; one stuck → re-plan or escalate.
fn settle_plans(tasks: &mut [Task], now: f64) {
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, task) in tasks.iter().enumerate() {
        let parent = text(task, "parent_id");
        if !parent.is_empty() && planned(task) {
            children.entry(parent).or_default().push(i);
        }
    }
    for p in 0..tasks.len() {
        if status(&tasks[p]) != WAITING {
            continue;
        }
        let round = int(&tasks[p], "replans");
        let kids: Vec<usize> = children
            .get(id(&tasks[p]))
            .map(|all| all.iter().copied().filter(|&k| int(&tasks[k], "plan_round") == round).collect())
            .unwrap_or_default();
        // An escalated sub-task waits for a person: the parent keeps waiting too. Only a
        // failed or cancelled one breaks the plan.
        let stuck: Vec<usize> =
            kids.iter().copied().filter(|&k| matches!(status(&tasks[k]), FAILED | CANCELLED)).collect();
        if !kids.is_empty() && kids.iter().all(|&k| status(&tasks[k]) == DONE) {
            let parent = &mut tasks[p];
            set(
                parent,
                json!({"status": PENDING, "phase": "synthesize", "next_attempt_at": now, "attempts": 0}),
            );
            note(parent, now, "plan_done", &format!("{} sub-tasks done", kids.len()));
        } else if !stuck.is_empty() {
            let summary = stuck
                .iter()
                .map(|&k| {
                    let kid = &tasks[k];
                    let why = match text(kid, "escalation") {
                        e if e.is_empty() => text(kid, "error"),
                        e => e,
                    };
                    clip(&format!("{}: {} ({why})", text(kid, "title"), status(kid)), 200)
                })
                .collect::<Vec<_>>()
                .join("; ");
            // The plan is over: whatever of it still runs or waits, for a person too, serves nothing.
            for &k in &kids {
                if !finished(&tasks[k]) {
                    cancel(&mut tasks[k], now, "another part of the plan failed");
                }
            }
            let parent = &mut tasks[p];
            let replans = int(parent, "replans");
            if replans >= MAX_REPLANS {
                let escalation = format!("the plan failed after {replans} re-plans: {summary}");
                give_up(parent, now, &escalation, &summary);
            } else {
                let feedback =
                    format!("Part of the previous plan failed: {summary}. Make a new plan that avoids this.");
                set(
                    parent,
                    json!({"status": PENDING, "phase": "plan", "replans": replans + 1, "feedback": feedback,
                           "next_attempt_at": now, "attempts": 0}),
                );
                note(parent, now, "replan", &summary);
            }
        }
    }
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
