//! Running scheduled jobs (port of `cron/scheduler.py`).
//!
//! [`tick`] runs every job that is due, once: an external timer calls it through
//! `clite-rust cron tick`. The background [`Scheduler`] (inside `clite-rust gateway run`,
//! `serve --gateway` and `cron daemon`) does the same every minute, and does not wait for a job
//! that takes long. Any number of them may look at the same jobs: a job is noted as run before it
//! starts (at most once), it never runs twice at the same time, and `cron.max_concurrent_jobs`
//! holds for all of them together. A job that finds no place waits, and is still due.
//!
//! When clite stops, a running job is interrupted and recorded as [`STOPPED`]. One that had not
//! done anything yet runs again after the start.
//!
//! The agent itself stays outside this crate: a [`JobRunner`] runs one prompt in a fresh
//! unattended session, and a [`Deliverer`] sends an output to a chat. Both are traits, so the
//! tick is tested with fakes and the time is always passed in.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::{Config, InstanceLock, Paths, Usage};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::channels::Channels;
use crate::history::CronHistory;
use crate::jobs::{Job, JobStore};
use crate::verify::verify_output;

pub const SILENT_MARKER: &str = "[SILENT]";
pub const TICK_SECONDS: u64 = 60;
/// A job this late is "missed while nothing was running", not "due now".
pub const MISSED_GRACE_SECONDS: f64 = 300.0;
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(60);
/// The status of a run that ended because clite stopped: not the job's failure.
pub const STOPPED: &str = "stopped";

/// One unattended run the runner should make.
#[derive(Debug, Clone, Default)]
pub struct RunRequest {
    /// `<job id>`, or the id of the autonomous task the run works on.
    pub id: String,
    /// Shown as the session's title.
    pub label: String,
    /// The whole first message, skills and collected data included.
    pub prompt: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// `None`: the runner's unattended default (`clite-cron`).
    pub toolsets: Option<Vec<String>>,
    pub origin: Option<Value>,
    /// Interrupt the run after this long without any activity; zero = never.
    pub inactivity_timeout: Duration,
    /// The run's step budget (`None`: the runner's own).
    pub max_turns: Option<u32>,
    /// The queued task this run works on (autonomous runs only): `agent_task` calls made by the
    /// run queue children of it.
    pub task_id: Option<String>,
    /// A wall-clock limit for the whole run (`agent.run_budget_seconds`).
    pub run_seconds: Option<f64>,
    /// How long an approval prompt may wait for its answer (`approvals.timeout`).
    pub approval_timeout: Option<Duration>,
    /// Cancelled when the run should stop (the loop stopped, or the task was taken away).
    pub cancel: CancellationToken,
    /// Sees every tool call of the run (an autonomous task's ledger of outward actions).
    pub gate: Option<RunGate>,
}

/// A [`clite_core::approval::ToolGate`] a run carries.
#[derive(Clone)]
pub struct RunGate(pub Arc<dyn clite_core::approval::ToolGate>);

impl std::fmt::Debug for RunGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunGate")
    }
}

/// One tool call of a run, as the autonomous loop's bookkeeping needs it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolUse {
    pub name: String,
    pub args: Value,
    /// The start of the tool's result (at most a few hundred characters).
    pub result_head: String,
}

/// How a run ended.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunResult {
    pub text: String,
    /// The turn finished (not interrupted, no error).
    pub completed: bool,
    pub error: Option<String>,
    pub session_id: Option<String>,
    pub usage: Usage,
    /// The run was interrupted (stop switch, shutdown, watchdog).
    pub interrupted: bool,
    /// Estimated cost in USD, when the runner knows it.
    pub cost_usd: f64,
    /// The tool calls the run made, in order.
    pub tools: Vec<ToolUse>,
}

/// Runs one prompt in a fresh unattended agent session.
#[async_trait]
pub trait JobRunner: Send + Sync {
    async fn run(&self, request: RunRequest) -> anyhow::Result<RunResult>;
    /// Run an autonomous task with `approver` answering its approval prompts and its
    /// `clarify` questions (the operator channel). A runner that cannot take one runs the
    /// request as an ordinary unattended run, where every approval is refused.
    async fn run_with(
        &self,
        request: RunRequest,
        approver: Arc<dyn clite_core::approval::Approver>,
    ) -> anyhow::Result<RunResult> {
        let _ = approver;
        self.run(request).await
    }
    /// What a task run's prompt may say about the tools and machines `toolsets` give it.
    fn task_context(&self, _toolsets: &[String]) -> crate::task_prompt::PromptContext {
        crate::task_prompt::PromptContext::default()
    }
    /// The message that loads skill `name` into a run, or `None` when there is no such skill.
    fn skill_message(&self, _name: &str) -> Option<String> {
        None
    }
    /// The side model for short calls around a run (assessment, critic, lessons, ideas,
    /// initiative): `None` when the runner has none, and those calls are skipped.
    fn side_model(&self) -> Option<Arc<dyn SideModel>> {
        None
    }
}

/// One answer of a side model, with what it cost.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SideReply {
    pub text: String,
    pub tokens: u64,
    pub cost_usd: f64,
}

/// A cheap model for short calls around a run (port of `providers/auxiliary.py`'s
/// `call_auxiliary`): `task` is the `auxiliary.<task>` section that may name its own provider
/// and model (`assess`, `critic`, `memory`, `ideas`, `initiative`).
#[async_trait]
pub trait SideModel: Send + Sync {
    async fn complete(
        &self,
        task: &str,
        prompt: &str,
        max_tokens: u64,
        temperature: f64,
    ) -> anyhow::Result<SideReply>;
}

/// A side model that adds up what its calls cost (they count toward the loop's budgets as
/// much as the run does).
pub struct Tally {
    inner: Arc<dyn SideModel>,
    spent: std::sync::Mutex<(u64, f64)>,
}

impl Tally {
    pub fn new(inner: Arc<dyn SideModel>) -> Arc<Self> {
        Arc::new(Tally { inner, spent: std::sync::Mutex::new((0, 0.0)) })
    }

    /// `(tokens, cost in USD)` so far.
    pub fn spent(&self) -> (u64, f64) {
        *self.spent.lock().unwrap()
    }
}

#[async_trait]
impl SideModel for Tally {
    async fn complete(
        &self,
        task: &str,
        prompt: &str,
        max_tokens: u64,
        temperature: f64,
    ) -> anyhow::Result<SideReply> {
        let reply = self.inner.complete(task, prompt, max_tokens, temperature).await?;
        let mut spent = self.spent.lock().unwrap();
        spent.0 += reply.tokens;
        spent.1 += reply.cost_usd;
        Ok(reply)
    }
}

/// A side model whose calls end when clite stops.
pub(crate) struct UntilStopped {
    pub(crate) inner: Arc<dyn SideModel>,
    pub(crate) stop: CancellationToken,
}

#[async_trait]
impl SideModel for UntilStopped {
    async fn complete(
        &self,
        task: &str,
        prompt: &str,
        max_tokens: u64,
        temperature: f64,
    ) -> anyhow::Result<SideReply> {
        let reply = self.inner.complete(task, prompt, max_tokens, temperature);
        self.stop
            .run_until_cancelled(reply)
            .await
            .unwrap_or_else(|| Err(anyhow::anyhow!("clite is stopping")))
    }
}

/// Sends a job's output to where the job asked (`origin`, `platform:chat` or a platform's
/// home channel). `job` is the stored job object.
#[async_trait]
pub trait Deliverer: Send + Sync {
    async fn deliver(&self, job: &Value, text: &str) -> Result<(), String>;
}

/// Delivers through the gateway running in this process (`clite_core::messaging`).
pub struct GatewayDeliverer;

#[async_trait]
impl Deliverer for GatewayDeliverer {
    async fn deliver(&self, job: &Value, text: &str) -> Result<(), String> {
        let Some(gateway) = clite_core::messaging::active() else {
            return Err("no gateway is running in this process".into());
        };
        let target = job.get("deliver").and_then(Value::as_str).unwrap_or("local");
        let name = job.get("name").and_then(Value::as_str).unwrap_or("");
        let label = if name.is_empty() {
            format!("job {}", job.get("id").and_then(Value::as_str).unwrap_or("?"))
        } else {
            name.to_string()
        };
        let origin = job.get("origin").filter(|o| !o.is_null());
        let buttons = job.get("buttons").filter(|b| b.as_array().is_some_and(|rows| !rows.is_empty()));
        // A suggestion's message is linked to it: a reaction to it is an answer.
        let feedback_ref = job.get("feedback_ref").and_then(Value::as_str).unwrap_or("");
        if !feedback_ref.is_empty() {
            return gateway
                .deliver_job_with_feedback(target, origin, &label, text, buttons, feedback_ref)
                .await;
        }
        match buttons {
            Some(buttons) => gateway.deliver_job_with_buttons(target, origin, &label, text, buttons).await,
            None => gateway.deliver_job(target, origin, &label, text).await,
        }
    }
}

/// The settings a tick follows (the `cron.*` config).
#[derive(Debug, Clone)]
pub struct TickOptions {
    pub enabled: bool,
    pub catch_up_missed: bool,
    pub max_concurrent: usize,
    pub delivery_max_attempts: u64,
    pub verify_output: bool,
    pub inactivity_timeout: Duration,
}

impl Default for TickOptions {
    fn default() -> Self {
        TickOptions {
            enabled: true,
            catch_up_missed: true,
            max_concurrent: 4,
            delivery_max_attempts: 3,
            verify_output: true,
            inactivity_timeout: Duration::from_secs(600),
        }
    }
}

impl TickOptions {
    pub fn from_config(config: &Config) -> Self {
        let d = TickOptions::default();
        TickOptions {
            enabled: config.get_bool("cron.enabled", true),
            catch_up_missed: config.get_bool("cron.catch_up_missed", true),
            max_concurrent: config
                .get_u64("cron.max_concurrent_jobs")
                .map_or(d.max_concurrent, |n| n.max(1) as usize),
            delivery_max_attempts: config
                .get_u64("cron.delivery_max_attempts")
                .filter(|n| *n > 0)
                .unwrap_or(d.delivery_max_attempts),
            verify_output: config.get_bool("cron.verify_output", true),
            inactivity_timeout: config
                .get_f64("cron.inactivity_timeout_seconds")
                .map_or(d.inactivity_timeout, clite_core::seconds),
        }
    }
}

// ── one job ──────────────────────────────────────────────────────────────────────────────

/// Only these reach a collector script: no API keys, no tokens.
const SCRIPT_ENV: &[&str] =
    &["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TMPDIR", "SHELL"];
/// What a Windows program needs to start at all (no secrets either).
#[cfg(windows)]
const SCRIPT_ENV_SYSTEM: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "windir",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "USERNAME",
    "TEMP",
    "TMP",
    "APPDATA",
    "LOCALAPPDATA",
];
#[cfg(not(windows))]
const SCRIPT_ENV_SYSTEM: &[&str] = &[];

/// Run a user-owned collector from `cron/scripts`: `(stdout, failure)`. A `.py` file runs
/// under `python3`, anything else must be executable.
pub async fn run_script(job: &Job, cron_dir: &Path) -> (String, Option<String>) {
    let Some(script) = job.script.as_deref().filter(|s| !s.is_empty()) else { return (String::new(), None) };
    let scripts = cron_dir.join("scripts");
    let path = scripts.join(script);
    let (Ok(real), Ok(root)) = (path.canonicalize(), scripts.canonicalize()) else {
        return (String::new(), Some(format!("script {script:?} does not exist in cron/scripts")));
    };
    if !real.starts_with(&root) {
        return (String::new(), Some("script is outside cron/scripts".into()));
    }
    if !real.is_file() {
        return (String::new(), Some(format!("script {script:?} does not exist in cron/scripts")));
    }
    let mut command = if real.extension().is_some_and(|e| e == "py") {
        // Windows installs Python as `python`; `python3` there is often only a Store alias.
        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut c = std::process::Command::new(python);
        c.arg(&real);
        c
    } else {
        std::process::Command::new(&real)
    };
    command.env_clear().current_dir(&root);
    for key in SCRIPT_ENV.iter().chain(SCRIPT_ENV_SYSTEM) {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    let output = match clite_core::process::run_async(command, None, SCRIPT_TIMEOUT).await {
        Ok(output) => output,
        Err(e) => return (String::new(), Some(format!("script failed: {e}"))),
    };
    let Some(status) = output.status else {
        let reason = format!("script failed: timed out after {}s", SCRIPT_TIMEOUT.as_secs());
        return (String::new(), Some(reason));
    };
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let code = status.code().map_or("a signal".to_string(), |c| c.to_string());
        return (stdout, Some(format!("script exited with status {code}: {stderr}")));
    }
    (stdout, None)
}

/// The job's prompt, preceded by its skills and the data its script collected.
pub fn build_job_prompt(job: &Job, script_output: &str, runner: &dyn JobRunner) -> String {
    let mut parts = Vec::new();
    for name in &job.skills {
        match runner.skill_message(name) {
            Some(message) => parts.push(message),
            None => tracing::warn!("cron job {} names an unknown skill: {name}", job.id),
        }
    }
    if !script_output.is_empty() {
        parts.push(format!("Data collected before this run:\n{script_output}"));
    }
    parts.push(job.prompt.clone());
    parts.join("\n\n")
}

/// What one delivery attempt needs.
struct Delivery<'a> {
    deliver: Option<&'a Arc<dyn Deliverer>>,
    history: &'a CronHistory,
}

impl Delivery<'_> {
    /// Send `text` for `job`; a failed send is queued for a retry on a later tick.
    async fn send(&self, job: &Value, text: &str, now: f64, outcome: &mut Value) {
        let Some(deliver) = self.deliver else { return };
        match deliver.deliver(job, text).await {
            Ok(()) => outcome["delivered"] = json!(true),
            Err(e) => {
                tracing::warn!("delivery for cron job {} failed: {e}", job["id"]);
                outcome["delivery_error"] = json!(e);
                let target = job.get("deliver").and_then(Value::as_str).unwrap_or("local");
                self.history.enqueue_delivery(job, target, text, &e, now);
            }
        }
    }
}

/// A job whose turn it is: noted as run, and held so that nobody else runs it meanwhile.
struct Started {
    job: Job,
    /// The job before this run was noted.
    before: Job,
    at: f64,
    _turn: InstanceLock,
    _place: InstanceLock,
}

enum Start {
    Run(Box<Started>),
    /// As many jobs run as may at a time, or this one still does: it stays due.
    Wait,
    /// It is not to run any more.
    Not,
}

/// One of the `most` places for running jobs, shared by every process of the home.
fn place(cron_dir: &Path, most: usize) -> std::io::Result<Option<InstanceLock>> {
    for n in 0..most.max(1) {
        let path = cron_dir.join(".places").join(format!("{n}.lock"));
        if !InstanceLock::is_held(&path)
            && let Some(place) = InstanceLock::try_acquire(&path)?
        {
            return Ok(Some(place));
        }
    }
    Ok(None)
}

/// Take `job`, which was seen due, for a run that begins now.
fn start(store: &JobStore, job: Job, options: &TickOptions, watch: &Watch, now: f64) -> Start {
    if !options.catch_up_missed && job.next_run_at.is_some_and(|at| watch.missed(at)) {
        if let Err(e) = store.skip_missed(&job.id, now) {
            tracing::info!("cron job {} changed before its run: {e}", job.id);
        }
        return Start::Not;
    }
    let turn = store.run_lock(&job.id);
    let held = if InstanceLock::is_held(&turn) {
        Ok(None)
    } else {
        place(&store.directory, options.max_concurrent)
            .and_then(|place| Ok(place.zip(InstanceLock::try_acquire(&turn)?)))
    };
    let (_place, _turn) = match held {
        Ok(Some(held)) => held,
        Ok(None) => return Start::Wait,
        Err(e) => {
            tracing::warn!("cron job {} waits, its lock cannot be taken: {e}", job.id);
            return Start::Wait;
        }
    };
    // The list was read without a lock: whether the job is (still) due is looked at again as it is
    // noted. That comes before the run, so that it runs at most once.
    match store.mark_dispatched(&job.id, now, true) {
        Ok(Some(noted)) => Start::Run(Box::new(Started { job: noted, before: job, at: now, _turn, _place })),
        Ok(None) => Start::Not,
        Err(e) => {
            tracing::info!("cron job {} changed before its run: {e}", job.id);
            Start::Not
        }
    }
}

/// Run a job in a fresh session and record the outcome.
async fn run_job(
    started: Started,
    store: &JobStore,
    runner: &dyn JobRunner,
    deliver: Option<&Arc<dyn Deliverer>>,
    options: &TickOptions,
    stop: &CancellationToken,
) -> Value {
    let (job, now) = (&started.job, started.at);
    let history = CronHistory::new(&store.directory);
    let clock = Instant::now();
    let mut outcome = json!({"job_id": job.id, "status": "failed", "delivered": false});
    let mut usage = Usage::default();
    let mut script_error = None;
    let mut untouched = true; // nothing was done yet that a second run would do again
    let ran = match stop.run_until_cancelled(run_script(job, &store.directory)).await {
        None => Err(anyhow::anyhow!("clite stopped before the run began")),
        Some((collected, failure)) => {
            script_error = failure;
            let request = RunRequest {
                id: job.id.clone(),
                label: if job.name.is_empty() { format!("cron {}", job.id) } else { job.name.clone() },
                prompt: build_job_prompt(job, &collected, runner),
                model: job.model.clone(),
                provider: job.provider.clone(),
                toolsets: job.toolsets.clone().filter(|t| !t.is_empty()),
                origin: job.origin.clone(),
                inactivity_timeout: options.inactivity_timeout,
                cancel: stop.child_token(),
                ..RunRequest::default()
            };
            untouched = false;
            runner.run(request).await
        }
    };
    match ran {
        Ok(result) => {
            let text = result.text.trim().to_string();
            usage = result.usage;
            untouched = result.tools.is_empty();
            let output_path = store
                .save_output(&job.id, if text.is_empty() { "(no output)" } else { &text }, now)
                .map(|p| p.display().to_string())
                .map_err(|e| tracing::warn!("cron output for {} not saved: {e}", job.id))
                .ok();
            outcome["status"] = json!(match result.completed {
                true => "ok",
                false if stop.is_cancelled() => STOPPED,
                false => "failed",
            });
            outcome["output_path"] = json!(output_path);
            outcome["response"] = json!(text);
            outcome["session_id"] = json!(result.session_id);
            outcome["error"] = json!(result.error);
            let silent = text.is_empty() || text.to_uppercase().starts_with(SILENT_MARKER);
            if result.completed && options.verify_output {
                // Nobody reads a cron answer before it is delivered: the verifier does. A
                // rejected answer is kept on disk and recorded, but not sent anywhere.
                let spec = job.verify.clone().unwrap_or_else(|| json!({}));
                let verdict = verify_output(&text, &spec, true);
                outcome["verification"] = verdict.to_json();
                if !verdict.ok() {
                    let messages: Vec<String> = verdict.errors().iter().map(|i| i.message.clone()).collect();
                    outcome["status"] = json!("unverified");
                    outcome["error"] = json!(messages.join("; "));
                }
            }
            if outcome["status"] == "ok" && !silent && job.deliver != "local" {
                let job_value = serde_json::to_value(job).unwrap_or_default();
                Delivery { deliver, history: &history }.send(&job_value, &text, now, &mut outcome).await;
            }
        }
        Err(e) => {
            // One job failing must not stop the others.
            let status = if stop.is_cancelled() { STOPPED } else { "failed" };
            tracing::warn!("cron job {} {status}: {e:#}", job.id);
            outcome["status"] = json!(status);
            outcome["error"] = json!(format!("{e:#}"));
        }
    }
    let status = outcome["status"].as_str().unwrap_or("failed");
    if status == STOPPED && untouched {
        // As if it had not been started: it is due again.
        if let Err(e) = store.put_back(&started.before, now) {
            tracing::warn!("cron job {} was stopped, and is not due again: {e}", job.id);
        }
    } else {
        store.mark_finished(&job.id, status, outcome["error"].as_str(), outcome["output_path"].as_str());
    }
    history.record(json!({
        "job_id": job.id,
        "started_at": now,
        "duration_seconds": (clock.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "status": outcome["status"],
        "usage": {
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_read_tokens": usage.cache_read_tokens,
            "cache_write_tokens": usage.cache_write_tokens,
            "reasoning_tokens": usage.reasoning_tokens,
        },
        "output_path": outcome.get("output_path").cloned().unwrap_or(Value::Null),
        "error": outcome.get("error").cloned().unwrap_or(Value::Null),
        "script_error": script_error,
        "verification": outcome.get("verification").cloned().unwrap_or(Value::Null),
    }));
    outcome
}

// ── looking for due jobs ─────────────────────────────────────────────────────────────────

/// Since when somebody has looked for due jobs, without a break. What came due before that was
/// missed; what came due since and waits for a place was not.
#[derive(Debug, Clone, Copy)]
struct Watch {
    since: f64,
    last: f64,
}

impl Watch {
    fn new(now: f64) -> Self {
        Watch { since: now, last: now }
    }

    /// Somebody looks now, and does so every `interval`.
    fn look(&mut self, now: f64, interval: Duration) {
        if now - self.last > interval.as_secs_f64() + MISSED_GRACE_SECONDS || now < self.last {
            self.since = now; // the computer slept, or its clock was changed
        }
        self.last = now;
    }

    fn missed(&self, due_at: f64) -> bool {
        self.since - due_at > MISSED_GRACE_SECONDS
    }
}

fn due_jobs(store: &JobStore, now: f64) -> Vec<Job> {
    store.due(now).unwrap_or_else(|e| {
        tracing::warn!("cron jobs could not be read: {e}");
        Vec::new()
    })
}

async fn deliver_again(
    store: &JobStore,
    deliver: Option<&Arc<dyn Deliverer>>,
    options: &TickOptions,
    stop: &CancellationToken,
) {
    let Some(deliver) = deliver else { return };
    let send = |job, text: String| {
        let deliver = deliver.clone();
        async move { deliver.deliver(&job, &text).await }
    };
    CronHistory::new(&store.directory).retry_deliveries(send, options.delivery_max_attempts, stop).await;
}

/// Run every due job once and wait for them; one outcome per run, in the order they were due.
/// Nothing when scheduling is disabled. (Goal reviews are tasks of the autonomous loop:
/// [`crate::goals::discover_goal_reviews`].)
pub async fn tick(
    store: &JobStore,
    runner: &dyn JobRunner,
    deliver: Option<&Arc<dyn Deliverer>>,
    options: &TickOptions,
    now: f64,
    stop: &CancellationToken,
) -> Vec<Value> {
    if !options.enabled {
        return Vec::new();
    }
    deliver_again(store, deliver, options, stop).await;
    let clock = Instant::now();
    let (watch, clock) = (&Watch::new(now), &clock);
    let runs = due_jobs(store, now).into_iter().enumerate().map(|(turn, job)| async move {
        // Only now, when there is room for it: a stop meanwhile leaves it due.
        let at = now + clock.elapsed().as_secs() as f64;
        match (!stop.is_cancelled()).then(|| start(store, job, options, watch, at)) {
            Some(Start::Run(started)) => {
                Some((turn, run_job(*started, store, runner, deliver, options, stop).await))
            }
            _ => None,
        }
    });
    let ended = futures::stream::iter(runs).buffer_unordered(options.max_concurrent.max(1));
    let mut outcomes: Vec<(usize, Value)> = ended.filter_map(std::future::ready).collect().await;
    outcomes.sort_by_key(|(turn, _)| *turn);
    outcomes.into_iter().map(|(_, outcome)| outcome).collect()
}

// ── the background loop ──────────────────────────────────────────────────────────────────

/// The background ticker for long-running processes. Each tick reads the config again, so a
/// `config set cron.enabled false` takes effect at the next one.
pub struct Scheduler {
    pub paths: Paths,
    pub runner: Arc<dyn JobRunner>,
    pub deliver: Option<Arc<dyn Deliverer>>,
    pub interval: Duration,
}

/// What goes on beside the ticks: running jobs (their outcome), and deliveries (`None`).
type Runs = JoinSet<Option<Value>>;

/// Log how a job ended; whether it was one.
fn report(ended: Result<Option<Value>, JoinError>) -> bool {
    match ended {
        Ok(None) => return false,
        Ok(Some(o)) => tracing::info!(
            "cron {}: {}",
            o["job_id"].as_str().unwrap_or("?"),
            o["status"].as_str().unwrap_or("?")
        ),
        Err(e) => tracing::error!("a cron job's run broke off: {e}"),
    }
    true
}

impl Scheduler {
    pub fn new(paths: Paths, runner: Arc<dyn JobRunner>, deliver: Option<Arc<dyn Deliverer>>) -> Self {
        Scheduler { paths, runner, deliver, interval: Duration::from_secs(TICK_SECONDS) }
    }

    /// Start what is due and has a place. `true` when a job has to wait for one.
    async fn start_due(
        &self,
        config: &Config,
        deliver: Option<&Arc<dyn Deliverer>>,
        watch: &Watch,
        stop: &CancellationToken,
        runs: &mut Runs,
    ) -> bool {
        let options = TickOptions::from_config(config);
        if !options.enabled {
            return false;
        }
        let changed = crate::integrity::enforce_for_home(&self.paths, config, deliver, crate::now()).await;
        if !changed.is_empty() {
            return false; // crucial code changed: jobs wait until a person seals it again
        }
        let store = JobStore::for_home(&self.paths, config);
        let mut waits = false;
        for job in due_jobs(&store, crate::now()) {
            if stop.is_cancelled() {
                break;
            }
            let started = match start(&store, job, &options, watch, crate::now()) {
                Start::Run(started) => *started,
                Start::Wait => {
                    waits = true;
                    continue;
                }
                Start::Not => continue,
            };
            let (store, options, stop) = (store.clone(), options.clone(), stop.clone());
            let (runner, deliver) = (self.runner.clone(), deliver.cloned());
            runs.spawn(async move {
                Some(run_job(started, &store, runner.as_ref(), deliver.as_ref(), &options, &stop).await)
            });
        }
        waits
    }

    /// Tick until `stop` is cancelled. Running jobs are interrupted then, and this returns when
    /// they have ended.
    pub async fn run(self, stop: CancellationToken) {
        let mut runs = Runs::new();
        let mut watch = Watch::new(crate::now());
        let mut next_tick = tokio::time::Instant::now();
        while !stop.is_cancelled() {
            // Also in between, when a job that waits may have got its place.
            let ticks = tokio::time::Instant::now() >= next_tick;
            if ticks {
                next_tick = tokio::time::Instant::now() + self.interval;
            }
            watch.look(crate::now(), self.interval);
            let waits = match Config::load(&self.paths.config_file()) {
                Ok(config) => {
                    let channels = Channels::for_home(&self.paths, &config);
                    let deliver = crate::channels::resilient(self.deliver.clone(), channels.clone());
                    if ticks && config.get_bool("cron.enabled", true) {
                        let store = JobStore::for_home(&self.paths, &config);
                        let options = TickOptions::from_config(&config);
                        let (deliver, stop) = (deliver.clone(), stop.clone());
                        runs.spawn(async move {
                            deliver_again(&store, deliver.as_ref(), &options, &stop).await;
                            None
                        });
                    }
                    let look = self.start_due(&config, deliver.as_ref(), &watch, &stop, &mut runs);
                    channels.beating("cron", self.interval, look).await
                }
                Err(e) => {
                    // Not with the defaults: they are not what the user chose for unattended work.
                    tracing::warn!("no cron job starts while the config cannot be read: {e:#}");
                    false
                }
            };
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep_until(next_tick) => break,
                    Some(ended) = runs.join_next() => {
                        if report(ended) && waits {
                            break;
                        }
                    }
                }
            }
        }
        while let Some(ended) = runs.join_next().await {
            report(ended);
        }
    }

    /// Start the loop on the runtime; it ends when `stop` is cancelled and its jobs have ended.
    pub fn spawn(self, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run(stop))
    }
}

#[cfg(test)]
mod tests;
