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

use serde_json::{Map, Value, json};

use crate::write_json;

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

/// A prerequisite that will not finish: failed, cancelled, or escalated after its attempts ran
/// out (a question may still be answered, so it is waited on).
fn gave_up(task: &Task) -> bool {
    match status(task) {
        FAILED | CANCELLED => true,
        ESCALATED => text(task, "escalation").starts_with("failed after"),
        _ => false,
    }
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
}

/// One step of a plan: `key` is local to the plan; `depends_on` names other keys.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    pub key: String,
    pub title: String,
    pub prompt: String,
    pub depends_on: Vec<String>,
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

    fn load(&self) -> Result<Vec<Task>, TaskError> {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return err(format!("cannot read {}: {e}", self.path.display())),
        };
        let data: Value = match serde_json::from_str(&raw) {
            Ok(data) => data,
            Err(_) => {
                // Never let a corrupt file be silently replaced by an empty queue: keep the bytes.
                let stamp = crate::local_stamp(crate::now());
                let keep = self.directory.join(format!(
                    "tasks.json.corrupt-{stamp}-{}",
                    &uuid::Uuid::new_v4().simple().to_string()[..4]
                ));
                let _ = clite_core::io::atomic_write(&keep, raw.as_bytes());
                tracing::warn!(
                    "task queue {} was not valid JSON; kept as {}",
                    self.path.display(),
                    keep.display()
                );
                return Ok(Vec::new());
            }
        };
        Ok(data
            .get("tasks")
            .and_then(Value::as_array)
            .map(|tasks| {
                tasks
                    .iter()
                    .filter_map(|t| t.as_object().cloned())
                    .filter(|t| t.get("id").is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty())))
                    .collect()
            })
            .unwrap_or_default())
    }

    fn save(&self, mut tasks: Vec<Task>) -> Result<(), TaskError> {
        let mut finished: Vec<&Task> = tasks.iter().filter(|t| FINAL_STATES.contains(&status(t))).collect();
        if finished.len() > KEEP_FINISHED {
            finished.sort_by(|a, b| num(a, "finished_at").total_cmp(&num(b, "finished_at")));
            let drop: HashSet<String> =
                finished[..finished.len() - KEEP_FINISHED].iter().map(|t| id(t).to_string()).collect();
            tasks.retain(|t| !drop.contains(id(t)));
        }
        let tasks: Vec<Value> = tasks.into_iter().map(Value::Object).collect();
        write_json(&self.path, &json!({"tasks": tasks}))
            .map_err(|e| TaskError(format!("cannot save {}: {e}", self.path.display())))
    }

    /// Read, change and write the queue under its lock (never nest another file lock inside).
    fn transaction<R>(
        &self,
        change: impl FnOnce(&mut Vec<Task>) -> Result<R, TaskError>,
    ) -> Result<R, TaskError> {
        let _lock = clite_state::FileLock::acquire(&self.directory.join(".tasks.lock"))
            .map_err(|e| TaskError(format!("cannot lock the task queue: {e}")))?;
        let mut tasks = self.load()?;
        let result = change(&mut tasks)?;
        self.save(tasks)?;
        Ok(result)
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
        self.load()
            .unwrap_or_default()
            .into_iter()
            .filter(|t| wanted.is_none_or(|s| status(t) == s))
            .collect()
    }

    pub fn get(&self, task_id: &str) -> Option<Task> {
        let tasks = self.load().ok()?;
        Self::find(&tasks, task_id).ok().map(|i| tasks[i].clone())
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
                let open = tasks.iter().filter(|t| OPEN_STATES.contains(&status(t))).count();
                if open >= max {
                    return err(format!("the queue already holds {open} open tasks (limit {max})"));
                }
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
            for task in tasks.iter_mut() {
                if status(task) == RUNNING && num(task, "lease_until") <= now {
                    let detail = format!("worker {} lost its lease", text(task, "lease_owner"));
                    note(task, now, "lease_expired", &detail);
                    set(task, json!({"status": PENDING, "lease_owner": null, "lease_until": null}));
                    if int(task, "attempts") >= int_or(task, "max_attempts", 1) {
                        let escalation = match text(task, "escalation") {
                            e if e.is_empty() => "the task kept stalling and ran out of attempts".to_string(),
                            e => e,
                        };
                        set(task, json!({"status": ESCALATED, "escalation": escalation}));
                    }
                }
            }
            settle_plans(tasks, now);
            let mut ready: Vec<usize> = Vec::new();
            for i in 0..tasks.len() {
                if status(&tasks[i]) != PENDING || num(&tasks[i], "next_attempt_at") > now {
                    continue;
                }
                let deps = strings(&tasks[i], "depends_on");
                let found: Vec<Option<usize>> = deps.iter().map(|d| tasks.iter().position(|t| id(t) == d)).collect();
                let missing = found.iter().any(Option::is_none);
                let broken = found.iter().flatten().copied().find(|&j| gave_up(&tasks[j]));
                if missing || broken.is_some() {
                    // Running on a prerequisite that never happened would rest on a false
                    // assumption: cancel, and say which one.
                    let which = match broken {
                        Some(j) => format!(
                            "prerequisite {} ({}) {}",
                            id(&tasks[j]),
                            text(&tasks[j], "title"),
                            status(&tasks[j])
                        ),
                        None => "a prerequisite that no longer exists".into(),
                    };
                    let task = &mut tasks[i];
                    set(task, json!({"status": CANCELLED, "error": format!("cancelled: {which}"), "finished_at": now}));
                    note(task, now, "cancelled", &clip(&which, 200));
                    continue;
                }
                if !found.iter().flatten().all(|&j| status(&tasks[j]) == DONE) {
                    continue;
                }
                let held = locked_resources(tasks, now);
                if strings(&tasks[i], "resources").iter().any(|r| held.contains(r)) {
                    continue; // another running task holds a file, host or port it needs
                }
                ready.push(i);
            }
            if ready.is_empty() {
                return Ok(None);
            }
            ready.sort_by(|&a, &b| {
                effective_priority(&tasks[b], now)
                    .total_cmp(&effective_priority(&tasks[a], now))
                    .then(num(&tasks[a], "created_at").total_cmp(&num(&tasks[b], "created_at")))
            });
            let task = &mut tasks[ready[0]];
            let attempts = int(task, "attempts") + 1;
            let runs = int(task, "runs") + 1;
            set(
                task,
                json!({
                    "status": RUNNING,
                    "lease_owner": worker,
                    "lease_until": now + lease_seconds,
                    "attempts": attempts,
                    "runs": runs,
                    "started_at": now,
                }),
            );
            note(task, now, "claimed", worker);
            Ok(Some(task.clone()))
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
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(false) };
            set(&mut tasks[i], fields);
            Ok(true)
        })
        .unwrap_or(false)
    }

    /// Note an outward action the running task just completed.
    pub fn record_effect(&self, task_id: &str, worker: &str, key: &str, entry: Value) -> bool {
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(false) };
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
            Ok(true)
        })
        .unwrap_or(false)
    }

    /// Hand a running task back without counting the attempt (a stop, not a failure).
    pub fn release(&self, task_id: &str, worker: &str, reason: &str, now: f64) -> Option<Task> {
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(None) };
            let task = &mut tasks[i];
            let attempts = (int_or(task, "attempts", 1) - 1).max(0);
            set(
                task,
                json!({"status": PENDING, "lease_owner": null, "lease_until": null,
                       "attempts": attempts, "next_attempt_at": now}),
            );
            note(task, now, "released", &clip(reason, 200));
            Ok(Some(task.clone()))
        })
        .ok()
        .flatten()
    }

    /// Extend the lease while the worker is still making progress.
    pub fn renew(&self, task_id: &str, worker: &str, lease_seconds: f64, now: f64) -> bool {
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(false) };
            tasks[i].insert("lease_until".into(), json!(now + lease_seconds));
            Ok(true)
        })
        .unwrap_or(false)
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
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(None) };
            let task = &mut tasks[i];
            set(
                task,
                json!({"status": DONE, "result": clip(result, 20_000), "verification": verification,
                       "session_id": session_id, "lease_owner": null, "lease_until": null,
                       "finished_at": now, "error": null}),
            );
            note(task, now, "done", "");
            Ok(Some(task.clone()))
        })
        .ok()
        .flatten()
    }

    /// Record a failed attempt: retry with backoff, or escalate when attempts are spent.
    /// `attempt_note` (what the attempt tried and how it ended) goes into a short log the next
    /// attempt's prompt shows, so a retry tries something different.
    pub fn fail(&self, task_id: &str, worker: &str, failure: Failure, now: f64) -> Option<Task> {
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(None) };
            let task = &mut tasks[i];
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
                set(task, json!({"status": ESCALATED, "escalation": escalation}));
                note(task, now, "escalated", &clip(&failure.error, 300));
            }
            Ok(Some(task.clone()))
        })
        .ok()
        .flatten()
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
        self.transaction(|tasks| {
            let Some(i) = Self::owned(tasks, task_id, worker) else { return Ok(None) };
            let task = &mut tasks[i];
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
            Ok(Some(task.clone()))
        })
        .ok()
        .flatten()
        .inspect(|_| clite_core::signals::emit(clite_core::signals::SignalKind::TaskChanged, task_id))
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
                       "escalated_at": null, "escalation_reminded": false}),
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
            if FINAL_STATES.contains(&status(&tasks[i])) {
                return err(format!("task {} is already {}", id(&tasks[i]), status(&tasks[i])));
            }
            // A running task's worker keeps going, but its fenced result will be discarded.
            let task = &mut tasks[i];
            set(task, json!({"status": CANCELLED, "lease_owner": null, "lease_until": null, "finished_at": now}));
            note(task, now, "cancelled", "");
            let parent = task.clone();
            for child in tasks.iter_mut() {
                // A cancelled plan's sub-tasks have nothing left to serve.
                if child.get("parent_id").and_then(Value::as_str) == Some(id(&parent))
                    && child.get("planned").and_then(Value::as_bool).unwrap_or(false)
                    && !FINAL_STATES.contains(&status(child))
                {
                    set(
                        child,
                        json!({"status": CANCELLED, "lease_owner": null, "lease_until": null, "finished_at": now}),
                    );
                    note(child, now, "cancelled", "parent cancelled");
                }
            }
            Ok(parent)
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

    pub fn mark_notified(&self, task_id: &str, key: &str, now: f64) {
        let _ = self.transaction(|tasks| {
            let i = Self::find(tasks, task_id)?;
            tasks[i].insert(key.into(), json!(now));
            Ok(())
        });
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

/// Move waiting parents on: all sub-tasks done → synthesize; one stuck → re-plan or escalate.
fn settle_plans(tasks: &mut [Task], now: f64) {
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, task) in tasks.iter().enumerate() {
        let parent = text(task, "parent_id");
        if !parent.is_empty() && task.get("planned").and_then(Value::as_bool).unwrap_or(false) {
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
            for &k in &kids {
                if matches!(status(&tasks[k]), PENDING | WAITING) {
                    set(&mut tasks[k], json!({"status": CANCELLED, "finished_at": now}));
                }
            }
            let parent = &mut tasks[p];
            let replans = int(parent, "replans");
            if replans >= MAX_REPLANS {
                let escalation = format!("the plan failed after {replans} re-plans: {summary}");
                set(parent, json!({"status": ESCALATED, "escalation": escalation}));
                note(parent, now, "escalated", &summary);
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
