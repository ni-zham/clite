//! Running scheduled jobs (port of `cron/scheduler.py`).
//!
//! [`tick`] runs every job that is due, once. It is called by the background [`Scheduler`]
//! (inside `clite-rust gateway run`, `serve --gateway` and `cron daemon`) or by an external
//! timer running `clite-rust cron tick`. A lock file makes overlapping ticks harmless: the
//! second one returns at once.
//!
//! The agent itself stays outside this crate: a [`JobRunner`] runs one prompt in a fresh
//! unattended session, and a [`Deliverer`] sends an output to a chat. Both are traits, so the
//! tick is tested with fakes and the time is always passed in.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::{Config, Paths, Usage};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::goals::{GoalStore, review_prompt};
use crate::guard::{Guard, Limits};
use crate::history::CronHistory;
use crate::jobs::{Job, JobStore};
use crate::verify::verify_output;

pub const SILENT_MARKER: &str = "[SILENT]";
pub const TICK_SECONDS: u64 = 60;
/// A job this late is "missed while nothing was running", not "due now".
pub const MISSED_GRACE_SECONDS: f64 = 300.0;
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(60);

/// One unattended run the runner should make.
#[derive(Debug, Clone, Default)]
pub struct RunRequest {
    /// `<job id>` or `goal-<goal id>`.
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

/// The settings a tick follows (the `cron.*` and `autonomy.*` config).
#[derive(Debug, Clone)]
pub struct TickOptions {
    pub enabled: bool,
    pub catch_up_missed: bool,
    pub max_concurrent: usize,
    pub delivery_max_attempts: u64,
    pub verify_output: bool,
    pub inactivity_timeout: Duration,
    /// Review due goals in this tick (`autonomy.enabled`).
    pub goals: bool,
    /// Where goal reviews are reported (`autonomy.escalate_to`); empty or `local` = nowhere.
    pub escalate_to: String,
    pub limits: Limits,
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
            goals: false,
            escalate_to: String::new(),
            limits: Limits::default(),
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
                .map_or(d.inactivity_timeout, |s| Duration::from_secs_f64(s.max(0.0))),
            goals: config.get_bool("autonomy.enabled", false),
            escalate_to: config.get_str("autonomy.escalate_to"),
            limits: Limits::from_config(config),
        }
    }
}

// ── one job ──────────────────────────────────────────────────────────────────────────────

/// Only these reach a collector script: no API keys, no tokens.
const SCRIPT_ENV: &[&str] =
    &["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TMPDIR", "SHELL"];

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
        let mut c = tokio::process::Command::new("python3");
        c.arg(&real);
        c
    } else {
        tokio::process::Command::new(&real)
    };
    command.env_clear().current_dir(&root).kill_on_drop(true).stdin(std::process::Stdio::null());
    for key in SCRIPT_ENV {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    let output = match tokio::time::timeout(SCRIPT_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return (String::new(), Some(format!("script failed: {e}"))),
        Err(_) => {
            return (
                String::new(),
                Some(format!("script failed: timed out after {}s", SCRIPT_TIMEOUT.as_secs())),
            );
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let code = output.status.code().map_or("a signal".to_string(), |c| c.to_string());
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

/// Run one (already dispatched) job in a fresh session and record the outcome.
pub async fn run_job(
    job: &Job,
    store: &JobStore,
    runner: &dyn JobRunner,
    deliver: Option<&Arc<dyn Deliverer>>,
    options: &TickOptions,
    now: f64,
) -> Value {
    let history = CronHistory::new(&store.directory);
    let clock = Instant::now();
    let (script_output, script_error) = run_script(job, &store.directory).await;
    let mut outcome = json!({"job_id": job.id, "status": "failed", "delivered": false});
    let request = RunRequest {
        id: job.id.clone(),
        label: if job.name.is_empty() { format!("cron {}", job.id) } else { job.name.clone() },
        prompt: build_job_prompt(job, &script_output, runner),
        model: job.model.clone(),
        provider: job.provider.clone(),
        toolsets: job.toolsets.clone().filter(|t| !t.is_empty()),
        origin: job.origin.clone(),
        inactivity_timeout: options.inactivity_timeout,
        ..RunRequest::default()
    };
    let mut usage = Usage::default();
    match runner.run(request).await {
        Ok(result) => {
            let text = result.text.trim().to_string();
            usage = result.usage;
            let output_path = store
                .save_output(&job.id, if text.is_empty() { "(no output)" } else { &text }, now)
                .map(|p| p.display().to_string())
                .map_err(|e| tracing::warn!("cron output for {} not saved: {e}", job.id))
                .ok();
            outcome["status"] = json!(if result.completed { "ok" } else { "failed" });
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
            let error = outcome["error"].as_str().map(str::to_string).or(result.error);
            store.mark_finished(
                &job.id,
                outcome["status"].as_str().unwrap_or("failed"),
                error.as_deref(),
                output_path.as_deref(),
            );
        }
        Err(e) => {
            // One job failing must not stop the tick.
            tracing::warn!("cron job {} failed: {e:#}", job.id);
            outcome["status"] = json!("failed");
            outcome["error"] = json!(format!("{e:#}"));
            store.mark_finished(&job.id, "failed", outcome["error"].as_str(), None);
        }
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

// ── goal reviews ─────────────────────────────────────────────────────────────────────────

type Pending<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send + 'a>>;

/// What a goal review needs from its tick.
struct ReviewContext<'a> {
    goals: &'a GoalStore,
    guard: &'a Guard,
    runner: &'a dyn JobRunner,
    deliver: Option<&'a Arc<dyn Deliverer>>,
    history: &'a CronHistory,
    options: &'a TickOptions,
    now: f64,
}

async fn review_goal(goal: crate::goals::Goal, ctx: &ReviewContext<'_>) -> Value {
    let ReviewContext { goals, guard, runner, deliver, history, options, now } = *ctx;
    let id = format!("goal-{}", goal.id);
    let mut outcome = json!({"goal_id": goal.id, "job_id": id, "status": "failed", "delivered": false});
    let request = RunRequest {
        id: id.clone(),
        label: format!("Goal review: {}", goal.title.chars().take(80).collect::<String>()),
        prompt: review_prompt(&goal),
        inactivity_timeout: options.inactivity_timeout,
        ..RunRequest::default()
    };
    let mut tokens = 0;
    match runner.run(request).await {
        Ok(result) => {
            tokens = result.usage.input_tokens + result.usage.output_tokens;
            let verdict = verify_output(&result.text, &json!({}), false);
            let status = if !result.completed {
                "failed"
            } else if verdict.ok() {
                "ok"
            } else {
                "unverified"
            };
            outcome["status"] = json!(status);
            outcome["error"] = json!(result.error);
            outcome["session_id"] = json!(result.session_id);
            if status == "ok"
                && let Some(updated) = goals.report_review(&goal.id, &result.text, now)
            {
                outcome["progress"] = json!(updated.latest_progress());
                outcome["goal_status"] = json!(updated.status);
                let target = options.escalate_to.trim();
                if !target.is_empty() && target != "local" {
                    let job = json!({"id": id, "name": format!("goal {}", goal.id), "deliver": target});
                    let text = format!("Goal review: {}\n{}", goal.title, updated.latest_progress());
                    Delivery { deliver, history }.send(&job, &text, now, &mut outcome).await;
                }
            }
        }
        Err(e) => {
            outcome["error"] = json!(format!("{e:#}"));
        }
    }
    guard.record_run(&id, outcome["status"].as_str().unwrap_or("failed"), tokens, 0.0, now);
    outcome
}

// ── the tick ─────────────────────────────────────────────────────────────────────────────

/// An exclusive, non-blocking OS lock on `cron/.tick.lock`, released when dropped or when
/// the process exits.
pub struct TickLock {
    _file: std::fs::File,
}

impl TickLock {
    pub fn try_acquire(cron_dir: &Path) -> Option<TickLock> {
        std::fs::create_dir_all(cron_dir).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(cron_dir.join(".tick.lock"))
            .ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: flock on a descriptor we own; released when the file is closed.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return None;
            }
        }
        Some(TickLock { _file: file })
    }
}

/// Run every due job once (and, with `options.goals`, every due goal review). Returns one
/// outcome per run; empty when another tick holds the lock or scheduling is disabled.
pub async fn tick(
    store: &JobStore,
    runner: &dyn JobRunner,
    deliver: Option<&Arc<dyn Deliverer>>,
    options: &TickOptions,
    now: f64,
) -> Vec<Value> {
    if !options.enabled {
        return Vec::new();
    }
    let Some(_lock) = TickLock::try_acquire(&store.directory) else { return Vec::new() };
    let history = CronHistory::new(&store.directory);
    if let Some(deliver) = deliver {
        history
            .retry_deliveries(
                |job, text| {
                    let deliver = deliver.clone();
                    async move { deliver.deliver(&job, &text).await }
                },
                options.delivery_max_attempts,
            )
            .await;
    }
    let due = match store.due(now) {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!("cron jobs could not be read: {e}");
            Vec::new()
        }
    };
    let mut dispatched = Vec::new();
    for job in due {
        // The list was read without the store lock: each transition re-checks under it, and a
        // job that changed or vanished is skipped instead of failing the tick.
        if !options.catch_up_missed && job.next_run_at.is_some_and(|at| now - at > MISSED_GRACE_SECONDS) {
            if let Err(e) = store.skip_missed(&job.id, now) {
                tracing::info!("cron job {} changed before dispatch: {e}", job.id);
            }
            continue;
        }
        match store.mark_dispatched(&job.id, now, true) {
            Ok(Some(job)) => dispatched.push(job), // before running: at-most-once
            Ok(None) => {}
            Err(e) => tracing::info!("cron job {} changed before dispatch: {e}", job.id),
        }
    }
    let limit = tokio::sync::Semaphore::new(options.max_concurrent.max(1));
    let mut runs: Vec<Pending<'_>> = Vec::new();
    for job in &dispatched {
        let limit = &limit;
        runs.push(Box::pin(async move {
            let _permit = limit.acquire().await;
            run_job(job, store, runner, deliver, options, now).await
        }));
    }
    let mut outcomes = futures::future::join_all(runs).await;
    if options.goals {
        let guard = Guard::new(store.directory.join("autonomy"), options.limits.clone());
        match guard.blocked(now) {
            Some(reason) => tracing::info!("goal reviews wait: {reason}"),
            None => {
                let goals = GoalStore::new(guard.clone());
                let mut reviews = Vec::new();
                for goal in goals.due(now) {
                    if goals.scheduled(&goal.id, now).is_ok() {
                        reviews.push(goal);
                    }
                }
                let ctx = ReviewContext {
                    goals: &goals,
                    guard: &guard,
                    runner,
                    deliver,
                    history: &history,
                    options,
                    now,
                };
                let mut runs: Vec<Pending<'_>> = Vec::new();
                for goal in reviews {
                    let (limit, ctx) = (&limit, &ctx);
                    runs.push(Box::pin(async move {
                        let _permit = limit.acquire().await;
                        review_goal(goal, ctx).await
                    }));
                }
                outcomes.extend(futures::future::join_all(runs).await);
            }
        }
    }
    outcomes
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

impl Scheduler {
    pub fn new(paths: Paths, runner: Arc<dyn JobRunner>, deliver: Option<Arc<dyn Deliverer>>) -> Self {
        Scheduler { paths, runner, deliver, interval: Duration::from_secs(TICK_SECONDS) }
    }

    /// One tick with the current config and clock.
    pub async fn tick_once(&self) -> Vec<Value> {
        let config = Config::load(&self.paths.config_file()).unwrap_or_default();
        let store = JobStore::for_home(&self.paths, &config);
        let channels = crate::channels::Channels::for_home(&self.paths, &config);
        channels.beat("cron", self.interval.as_secs_f64(), crate::now());
        let deliver = crate::channels::resilient(self.deliver.clone(), channels);
        let options = TickOptions::from_config(&config);
        if options.enabled
            && !crate::integrity::enforce_for_home(&self.paths, &config, deliver.as_ref(), crate::now())
                .await
                .is_empty()
        {
            return Vec::new(); // crucial code changed: unattended jobs wait until a person seals it again
        }
        tick(&store, self.runner.as_ref(), deliver.as_ref(), &options, crate::now()).await
    }

    /// Tick until `stop` is cancelled.
    pub async fn run(self, stop: CancellationToken) {
        loop {
            if stop.is_cancelled() {
                return;
            }
            let outcomes = tokio::select! {
                _ = stop.cancelled() => return,
                outcomes = self.tick_once() => outcomes,
            };
            for o in &outcomes {
                tracing::info!(
                    "cron {}: {}",
                    o["job_id"].as_str().unwrap_or("?"),
                    o["status"].as_str().unwrap_or("?")
                );
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(self.interval) => {}
            }
        }
    }

    /// Start the loop on the runtime; it stops when `stop` is cancelled.
    pub fn spawn(self, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run(stop))
    }
}

#[cfg(test)]
mod tests;
