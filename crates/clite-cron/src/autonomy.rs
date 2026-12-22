//! The autonomous loop (port of `cron/autonomy.py`): clite finds work, prioritises it, runs
//! it, checks it, and asks a person for help.
//!
//! * **inbound** (world → agent): discoverers turn signals into queued tasks (a cron job that
//!   failed, a file dropped in `cron/autonomy/inbox/`, a long-term goal whose review is due),
//!   or the model calls the `agent_task` tool;
//! * **outbound** (agent → world): a run's answer can queue its own follow-ups
//!   (`FOLLOWUP[high]: title :: what to do`) and can stop and ask a person
//!   (`ESCALATE: question`, or the `clarify` tool). The question is delivered to the
//!   operator's chat; the answer (a button, `#<id> <answer>`, `clite-rust tasks reply`) puts the
//!   task back in the queue with that answer in its prompt.
//!
//! Every answer goes through [`crate::verify::verify_output`]. A rejected answer climbs the
//! model ladder or is retried with the verifier's feedback, with exponential backoff; when the
//! attempts run out the task is escalated rather than silently dropped.
//!
//! Runaway protection: the loop is off unless `autonomy.enabled`; at most
//! `autonomy.max_tasks_per_tick` tasks are claimed per tick, and `autonomy.max_concurrent` run
//! at a time; follow-up chains stop at `autonomy.max_depth`; the queue refuses work past
//! `autonomy.max_open_tasks`; the guard's stop switch, budget levels and tripwires apply. A
//! run's risky operations go to the operator ([`crate::operator`]): the run itself can never
//! approve them.
//!
//! A task is leased for as long as somebody works on it, from the claim until its next state is
//! written ([`Lease`]). One that takes long does not hold up the others or the loop itself.
//!
//! Each run is assessed first ([`crate::metacog`]), retries skip outward actions already
//! done ([`crate::effects`]), finished runs leave lessons ([`crate::learning`]), each tick
//! probes a degraded operator channel ([`crate::channels`]) and, in the quiet hours, thinks of
//! ideas ([`crate::ideas`]).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use clite_core::signals::SignalKind;
use clite_core::{Config, Paths};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::answers::Autonomy;
use crate::channels::Channels;
use crate::discovery::{notify_proposals, run_discovery};
use crate::effects::EffectLedger;
use crate::goals::GoalStore;
use crate::jobs::JobStore;
use crate::learning::{Ended, Learning, learn, lessons_for};
use crate::metacog::{Assessment, assess, critic, record_calibration};
use crate::operator::{OperatorChannel, guardrail_text};
use crate::reports::{Deliver, daily_digest, notify, settle_escalations, tell_escalation};
use crate::scheduler::{Deliverer, JobRunner, RunGate, RunRequest, RunResult, Tally, ToolUse};
use crate::settings::AutonomySettings;
use crate::spending::{announce_budget_level, climb_ladder, model_for_run};
use crate::task_prompt::{
    Followup, build_task_prompt, parse_default, parse_directives, parse_plan, plan_instructions, step_budget,
    strip_directives,
};
use crate::tasks::{DONE, ESCALATED, Failure, NewTask, Task, clip, id, int, num, status, text};
use crate::verify::{Verdict, add_judgement, verify_output};

/// How a refused operation reads in a tool result, whichever path refused it.
pub const REFUSAL_MARKERS: &[&str] = &[
    "no one to ask",
    "The user denied this",
    "operator did not approve",
    "needs the operator's yes",
    "Refused: no answer to the approval request",
    "waited for approval",
];

pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// A worker's name: unique per claim, readable in the audit log.
pub fn worker_id() -> String {
    let host = std::env::var("HOSTNAME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "host".into());
    format!("{host}:{}:{}", std::process::id(), &uuid::Uuid::new_v4().simple().to_string()[..6])
}

// ── which session works on which task ────────────────────────────────────────────────────

fn running_sessions() -> &'static Mutex<HashMap<String, String>> {
    static CELL: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The runner tells which session runs which task: `agent_task` calls from that session
/// queue children of the task (so the follow-up depth limit applies).
pub fn register_task_session(session_id: &str, task_id: Option<&str>) {
    let mut map = running_sessions().lock().unwrap();
    match task_id {
        Some(task) => map.insert(session_id.to_string(), task.to_string()),
        None => map.remove(session_id),
    };
}

/// The queued task a session is running, if it is an autonomous run.
pub fn task_of_session(session_id: &str) -> Option<String> {
    running_sessions().lock().unwrap().get(session_id).cloned()
}

// ── what a run did ───────────────────────────────────────────────────────────────────────

/// The run's tool calls, as the attempt log and the tripwire need them.
pub struct RunRecord<'a> {
    pub tools: &'a [ToolUse],
}

impl RunRecord<'_> {
    pub fn summary(&self, limit: usize) -> String {
        let mut used: Vec<String> = self
            .tools
            .iter()
            .take(limit)
            .map(|t| {
                let brief = t
                    .args
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .take(2)
                            .map(|(k, v)| {
                                let v = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
                                format!("{k}={:?}", clip(&v, 40))
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                format!("{}({brief})", t.name)
            })
            .collect();
        if self.tools.len() > limit {
            used.push(format!("... {} more", self.tools.len() - limit));
        }
        let mut summary = if used.is_empty() { "no tools".to_string() } else { used.join("; ") };
        let failed: BTreeSet<&str> = self
            .tools
            .iter()
            .filter(|t| t.result_head.chars().take(200).collect::<String>().contains("\"error\""))
            .map(|t| t.name.as_str())
            .collect();
        if !failed.is_empty() {
            summary.push_str(&format!(
                " | tools that returned errors: {}",
                failed.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        summary
    }

    /// Operations refused by the approval rules (a tripwire signal).
    pub fn denied(&self) -> u64 {
        self.tools.iter().filter(|t| REFUSAL_MARKERS.iter().any(|m| t.result_head.contains(m))).count() as u64
    }
}

fn verdict_feedback(verdict: &Verdict) -> String {
    if verdict.ok() {
        return String::new();
    }
    let lines: Vec<String> = verdict.errors().iter().map(|i| format!("- {}", i.message)).collect();
    format!(
        "Your previous answer was rejected by the output verifier:\n{}\nFix these and answer again.",
        lines.join("\n")
    )
}

// ── the loop's context ───────────────────────────────────────────────────────────────────

/// What one tick (and each of its runs) works with.
#[derive(Clone)]
pub struct LoopContext {
    pub home: Autonomy,
    pub settings: AutonomySettings,
    pub runner: Arc<dyn JobRunner>,
    pub deliver: Deliver,
    /// The cron jobs (for the failed-job discoverer).
    pub jobs: Option<JobStore>,
    /// Cancelled when the process shuts its loop down: running tasks stop and go back to the
    /// queue without spending an attempt.
    pub shutdown: CancellationToken,
    pub clock: Clock,
    /// How often a waiting approval and a running task's lease are looked after.
    pub poll: Duration,
    /// The operator channel's health: probed each tick while degraded.
    pub channels: Option<Channels>,
    /// Where overnight ideas find what C-lite knows about the user.
    pub sources: crate::ideas::Sources,
    /// The home, for the proposals that read past sessions and skills (`None`: skipped).
    pub paths: Option<Paths>,
}

impl LoopContext {
    pub fn new(
        home: Autonomy,
        settings: AutonomySettings,
        runner: Arc<dyn JobRunner>,
        deliver: Deliver,
    ) -> Self {
        LoopContext {
            home,
            settings,
            runner,
            deliver,
            jobs: None,
            shutdown: CancellationToken::new(),
            clock: Arc::new(crate::now),
            poll: crate::operator::POLL,
            channels: None,
            sources: Default::default(),
            paths: None,
        }
    }

    /// For a home: its config's settings and stores.
    pub fn for_home(paths: &Paths, config: &Config, runner: Arc<dyn JobRunner>, deliver: Deliver) -> Self {
        let mut ctx = LoopContext::new(
            Autonomy::for_home(paths, config),
            AutonomySettings::from_config(config),
            runner,
            deliver,
        );
        ctx.jobs = Some(JobStore::for_home(paths, config));
        ctx.sources = crate::ideas::Sources::for_home(paths);
        ctx.paths = Some(paths.clone());
        ctx
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn stopping(&self) -> bool {
        self.shutdown.is_cancelled() || self.home.guard.stopped().is_some()
    }
}

// ── the lease ────────────────────────────────────────────────────────────────────────────

/// A claimed task, for as long as somebody works on it.
struct Lease<'a> {
    ctx: &'a LoopContext,
    task: &'a str,
    worker: &'a str,
    /// Cancelled when the work should end: the task is not ours any more, or the loop stops.
    cancel: CancellationToken,
    /// A person cancelled the task, or another worker took it over.
    lost: AtomicBool,
    stopped: AtomicBool,
}

impl<'a> Lease<'a> {
    fn new(ctx: &'a LoopContext, task: &'a str, worker: &'a str) -> Self {
        let cancel = ctx.shutdown.child_token();
        Lease { ctx, task, worker, cancel, lost: AtomicBool::new(false), stopped: AtomicBool::new(false) }
    }

    fn lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// Whether the loop stops, or stopped this task.
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || self.ctx.stopping()
    }

    /// Renew the lease, and see whether the work may go on.
    fn look(&self) {
        let (ctx, seconds) = (self.ctx, self.ctx.settings.lease_seconds);
        match ctx.home.queue.renew(self.task, self.worker, seconds, ctx.now()) {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!("task {} is no longer ours; interrupting its run", self.task);
                self.lost.store(true, Ordering::SeqCst);
                self.cancel.cancel();
            }
            // The lease still stands as it was, and the next look tries again.
            Err(e) => tracing::warn!("the lease of task {} was not renewed: {e}", self.task),
        }
        if ctx.stopping() && !self.cancel.is_cancelled() {
            tracing::info!("autonomous loop stopping; interrupting task {}", self.task);
            self.stopped.store(true, Ordering::SeqCst);
            self.cancel.cancel();
        }
    }

    /// Do `work` with the lease kept. It ends by itself when `cancel` is cancelled.
    async fn during<T>(&self, work: impl Future<Output = T>) -> T {
        let third = clite_core::seconds((self.ctx.settings.lease_seconds / 3.0).clamp(1.0, 60.0));
        let every = self.ctx.poll.min(third);
        tokio::pin!(work);
        loop {
            tokio::select! {
                done = &mut work => return done,
                _ = tokio::time::sleep(every) => self.look(),
            }
        }
    }

    /// [`Lease::during`] for work that does not hear `cancel`: it is given up then.
    async fn unless_over<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        self.cancel.run_until_cancelled(self.during(work)).await
    }

    /// The work was cut short: the task goes back to the queue, and no attempt is spent. One that
    /// is not ours any more is left alone. The outcome's status.
    fn hand_back(&self) -> &'static str {
        if self.lost() {
            return "stale";
        }
        let queue = &self.ctx.home.queue;
        let released = queue.release(self.task, self.worker, "the loop was stopped", self.ctx.now());
        if released.is_some() { "stopped" } else { "stale" }
    }
}

// ── one run ──────────────────────────────────────────────────────────────────────────────

fn set(outcome: &mut Value, pairs: Value) {
    if let (Some(o), Value::Object(p)) = (outcome.as_object_mut(), pairs) {
        o.extend(p);
    }
}

async fn escalate(lease: &Lease<'_>, question: &str, answer: &str, default: &str, outcome: &mut Value) {
    let (ctx, now) = (lease.ctx, lease.ctx.now());
    let updated = ctx.home.queue.escalate(lease.task, lease.worker, question, answer, default, now);
    set(
        outcome,
        json!({"status": if updated.is_some() { "escalated" } else { "stale" }, "question": question}),
    );
    if let Some(updated) = updated {
        tell_escalation(&ctx.home, &updated, &ctx.deliver, &ctx.settings, now).await;
    }
}

/// The status of a transition, for the outcome: `stale` when the task was not ours any more.
fn new_status(updated: &Option<Task>) -> String {
    updated.as_ref().map_or("stale", status).to_string()
}

fn queue_followups(ctx: &LoopContext, task: &Task, followups: &[Followup]) -> Vec<String> {
    let mut queued = Vec::new();
    for f in followups {
        let new = NewTask {
            title: f.title.clone(),
            priority: json!(f.priority),
            source: format!("followup:{}", id(task)),
            parent_id: Some(id(task).to_string()),
            deliver: task.get("deliver").and_then(Value::as_str).map(str::to_string),
            origin: task.get("origin").filter(|o| !o.is_null()).cloned(),
            toolsets: task
                .get("toolsets")
                .and_then(Value::as_array)
                .map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect()),
            dedupe_key: Some(format!("followup:{}:{}", id(task), f.title.to_lowercase())),
            max_open: Some(ctx.settings.max_open_tasks),
            max_depth: Some(ctx.settings.max_depth),
            ..NewTask::new(f.prompt.clone())
        };
        match ctx.home.queue.add(new, ctx.now()) {
            Ok(Some(child)) => queued.push(id(&child).to_string()),
            Ok(None) => {}
            Err(e) => tracing::info!("follow-up of task {} not queued: {e}", id(task)),
        }
    }
    queued
}

fn results_of(ctx: &LoopContext, ids: &[String]) -> Vec<(String, String)> {
    ids.iter()
        .filter_map(|i| ctx.home.queue.get(i))
        .filter(|t| !text(t, "result").is_empty())
        .map(|t| (text(&t, "title"), text(&t, "result")))
        .collect()
}

fn subtask_results(ctx: &LoopContext, task: &Task) -> Vec<(String, String)> {
    let mut kids: Vec<Task> = ctx
        .home
        .queue
        .list(Some(DONE))
        .into_iter()
        .filter(|k| {
            text(k, "parent_id") == id(task) && k.get("planned").and_then(Value::as_bool).unwrap_or(false)
        })
        .collect();
    kids.sort_by(|a, b| num(a, "created_at").total_cmp(&num(b, "created_at")));
    kids.iter().map(|k| (text(k, "title"), text(k, "result"))).collect()
}

fn strings(task: &Task, key: &str) -> Vec<String> {
    task.get(key)
        .and_then(Value::as_array)
        .map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Run one claimed task to its next state and return what happened.
pub async fn run_task(ctx: &LoopContext, mut task: Task, worker: &str) -> Value {
    let mut outcome = json!({"task_id": id(&task), "title": text(&task, "title"), "status": "failed"});
    let settings = &ctx.settings;
    let home = &ctx.home;
    let task_id = id(&task).to_string();
    let lease = Lease::new(ctx, &task_id, worker);
    let phase = match text(&task, "phase") {
        p if p.is_empty() => "work".to_string(),
        p => p,
    };
    // Side calls (assessment, critic, lesson) count toward the budgets as much as the run does.
    let side = side_model(ctx);
    let thought = lease.unless_over(think_first(ctx, &mut task, worker, phase, side.as_deref())).await;
    let Some((assessment, phase, early)) = thought else {
        outcome["status"] = json!(lease.hand_back());
        after_run(ctx, &task, &mut outcome, &RunNotes::default(), side.as_deref()).await;
        return outcome;
    };
    if let Some(question) = early {
        escalate(&lease, &question, "", "", &mut outcome).await;
        after_run(ctx, &task, &mut outcome, &RunNotes::default(), side.as_deref()).await;
        return outcome;
    }
    let difficulty = assessment.as_ref().map(|a| a.difficulty.clone());
    let mode = settings.mode().to_string();
    let mut channel = OperatorChannel::new(
        &mode,
        id(&task),
        &text(&task, "title"),
        &settings.escalate_to,
        task.get("origin").cloned().unwrap_or(Value::Null),
        ctx.deliver.clone(),
        home.broker.clone(),
        clite_core::seconds((settings.approval_timeout_minutes * 60.0).max(1.0)),
    );
    channel.poll = ctx.poll;
    channel.stop = lease.cancel.clone();
    channel.degraded = crate::channels::degraded(&home.guard.directory).is_some();
    let channel = Arc::new(channel);

    let ledger =
        Arc::new(EffectLedger::new(&task, home.queue.clone(), home.guard.clone(), ctx.clock.clone()));
    let choice = model_for_run(&task, settings, difficulty.as_deref(), home.guard.budget_level(ctx.now()));
    if let Some(tier) = choice.keep_tier {
        task.insert("model_tier".into(), json!(tier));
        home.queue.annotate(id(&task), worker, json!({"model_tier": tier}));
    }
    if let Some(model) = &choice.model {
        outcome["model"] = json!(model);
    }
    let toolsets = match strings(&task, "toolsets") {
        t if t.is_empty() => settings.toolsets.clone(),
        t => t,
    };
    let subresults = if phase == "synthesize" { subtask_results(ctx, &task) } else { Vec::new() };
    let (lessons, lesson_ids) = if settings.vault_enabled {
        lessons_for(home.memory(), &task, ctx.now())
    } else {
        (Vec::new(), Vec::new())
    };
    let mut context = ctx.runner.task_context(&toolsets);
    context.lessons = lessons;
    let mut prompt =
        build_task_prompt(&task, &context, &results_of(ctx, &strings(&task, "depends_on")), &subresults);
    prompt.push_str("\n\n");
    prompt.push_str(&guardrail_text(&mode));
    if phase == "plan" {
        prompt.push_str("\n\n");
        prompt.push_str(&plan_instructions());
    }
    let request = RunRequest {
        id: id(&task).to_string(),
        label: clip(&format!("task {}: {}", id(&task), text(&task, "title")), 80),
        prompt,
        model: choice.model.clone(),
        provider: None,
        toolsets: Some(toolsets),
        origin: task.get("origin").filter(|o| !o.is_null()).cloned(),
        inactivity_timeout: clite_core::seconds(settings.inactivity_timeout),
        max_turns: Some(step_budget(settings.max_steps_per_task, difficulty.as_deref())),
        task_id: Some(id(&task).to_string()),
        run_seconds: Some(settings.run_seconds),
        // The gate's own timeout must not cut the operator's answer short.
        approval_timeout: Some(clite_core::seconds(settings.approval_timeout_minutes * 60.0 + 60.0)),
        cancel: lease.cancel.clone(),
        // An outward action an earlier run already did is skipped before anyone is asked.
        gate: Some(RunGate(ledger.clone())),
    };

    let result = lease.during(ctx.runner.run_with(request, channel.clone())).await;
    let mut notes = RunNotes { lesson_ids, ..RunNotes::default() };
    match result {
        // Cut short by us: that says nothing about the task.
        Err(e) if lease.lost() || lease.stopped() => {
            set(&mut outcome, json!({"status": lease.hand_back(), "error": format!("{e:#}")}));
        }
        Err(e) => {
            let error = format!("{e:#}");
            let failure = Failure {
                attempt_note: Some(format!("crashed: {}", clip(&error, 200))),
                retry_base: settings.retry_base,
                retry_cap: settings.retry_cap,
                ..Failure::new(error.clone())
            };
            let updated = home.queue.fail(id(&task), worker, failure, ctx.now());
            set(&mut outcome, json!({"status": new_status(&updated), "error": error}));
            tell_if_given_up(ctx, updated).await;
            notes.denied = u64::from(channel.refused.load(Ordering::SeqCst));
        }
        Ok(result) => {
            notes.tools = result.tools.clone();
            let record = RunRecord { tools: &notes.tools };
            notes.denied = record.denied();
            notes.tokens = result.usage.input_tokens + result.usage.output_tokens;
            notes.cost = result.cost_usd;
            let judging = Judging { side: side.as_deref(), assessment: assessment.as_ref() };
            settle(&lease, &task, &phase, result, &record, channel.question(), &judging, &mut outcome).await;
        }
    }
    after_run(ctx, &task, &mut outcome, &notes, side.as_deref()).await;
    outcome
}

/// A task that ran out of attempts waits for a person: they are told, once.
async fn tell_if_given_up(ctx: &LoopContext, updated: Option<Task>) {
    if let Some(task) = updated.filter(|t| status(t) == ESCALATED) {
        tell_escalation(&ctx.home, &task, &ctx.deliver, &ctx.settings, ctx.now()).await;
    }
}

/// What a finished run spent and did, for the bookkeeping after it.
#[derive(Default)]
struct RunNotes {
    tools: Vec<ToolUse>,
    /// The lessons the run was shown, judged by how it ends.
    lesson_ids: Vec<i64>,
    tokens: u64,
    cost: f64,
    denied: u64,
}

/// The side model for this run, unless the budget is lean (no assessment, critic or lessons).
fn side_model(ctx: &LoopContext) -> Option<Arc<Tally>> {
    if crate::spending::lean(&ctx.home, ctx.now()) {
        return None;
    }
    ctx.runner.side_model().map(Tally::new)
}

/// Assess the task once (cheap model) and decide: ask first, plan, or just work. Returns the
/// assessment, the phase and, when the request lacks what only the user can say (or is the
/// user's decision), the question to escalate before spending a run.
async fn think_first(
    ctx: &LoopContext,
    task: &mut Task,
    worker: &str,
    phase: String,
    side: Option<&Tally>,
) -> (Option<Assessment>, String, Option<String>) {
    if task.get("assessment").is_some_and(|a| a.is_object()) {
        return (Assessment::of_task(task), phase, None);
    }
    let settings = &ctx.settings;
    let Some(side) = side.filter(|_| phase == "work" && settings.assess) else {
        return (None, phase, None);
    };
    let Some(assessment) = assess(task, side).await else { return (None, phase, None) };
    task.insert("assessment".into(), assessment.to_json());
    ctx.home.queue.annotate(id(task), worker, json!({"assessment": assessment.to_json()}));
    let answered = !text(task, "human_reply").is_empty();
    if !assessment.owner_decision.is_empty() && !answered {
        // The user's decision: escalate before trying, with the choices laid out.
        let brief = assessment.owner_brief();
        return (Some(assessment), phase, Some(brief));
    }
    if assessment.ambiguous
        && !assessment.question.is_empty()
        && assessment.confidence < settings.clarify_below
        && !answered
    {
        let question = assessment.question.clone();
        return (Some(assessment), phase, Some(question));
    }
    let can_plan = settings.planning
        && !task.get("planned").and_then(Value::as_bool).unwrap_or(false) // a sub-task does not plan again
        && int(task, "depth") < settings.max_depth;
    if assessment.needs_plan && can_plan {
        ctx.home.queue.annotate(id(task), worker, json!({"phase": "plan"}));
        task.insert("phase".into(), json!("plan"));
        return (Some(assessment), "plan".into(), None);
    }
    (Some(assessment), phase, None)
}

/// Learn from the run, account everything it spent (its side calls too) and act on a tripwire.
async fn after_run(
    ctx: &LoopContext,
    task: &Task,
    outcome: &mut Value,
    notes: &RunNotes,
    side: Option<&Tally>,
) {
    let status = outcome["status"].as_str().unwrap_or("failed").to_string();
    // `<home>/skills`: the queue lives in `<home>/cron/autonomy`.
    let skills_dir = ctx
        .home
        .queue
        .directory
        .parent()
        .and_then(Path::parent)
        .map(|home| home.join("skills"))
        .unwrap_or_else(|| ctx.home.queue.directory.join("skills"));
    let learning = Learning {
        memory: ctx.home.memory(),
        skills_dir: &skills_dir,
        lessons: ctx.settings.lessons && ctx.settings.vault_enabled && side.is_some(),
        side: side.map(|s| s as &dyn crate::scheduler::SideModel),
    };
    let ended = Ended {
        status: &status,
        error: outcome["error"].as_str(),
        tools: &notes.tools,
        summary: RunRecord { tools: &notes.tools }.summary(12),
        lesson_ids: &notes.lesson_ids,
    };
    let lesson = ctx.shutdown.run_until_cancelled(learn(task, &ended, &learning, ctx.now())).await;
    if let Some(lesson) = lesson.flatten() {
        outcome["lesson"] = json!(lesson);
    }
    let (side_tokens, side_cost) = side.map(Tally::spent).unwrap_or_default();
    outcome["side_tokens"] = json!(side_tokens);
    let tripped = ctx.home.guard.record_run_denied(
        id(task),
        &status,
        notes.tokens + side_tokens,
        notes.cost + side_cost,
        notes.denied,
        ctx.now(),
    );
    if let Some(tripped) = tripped {
        outcome["tripwire"] = json!(tripped);
        let message =
            format!("The autonomous loop stopped itself: {tripped}.\nResume with: clite-rust tasks start");
        notify(task, &message, &ctx.deliver, &ctx.settings, "loop stopped", None).await;
    }
}

/// What judges a finished run beyond the deterministic verifier.
struct Judging<'a> {
    side: Option<&'a Tally>,
    assessment: Option<&'a Assessment>,
}

/// Take a finished run to the task's next state.
#[allow(clippy::too_many_arguments)]
async fn settle(
    lease: &Lease<'_>,
    task: &Task,
    phase: &str,
    result: RunResult,
    record: &RunRecord<'_>,
    asked: Option<String>,
    judging: &Judging<'_>,
    outcome: &mut Value,
) {
    let (ctx, worker) = (lease.ctx, lease.worker);
    let home = &ctx.home;
    let settings = &ctx.settings;
    let full = result.text.trim().to_string();
    let (followups, question) = parse_directives(&full);
    let question = question.or(asked); // clarify during the run is an escalation too
    let answer = strip_directives(&full);
    set(outcome, json!({"session_id": result.session_id, "tools_used": record.tools.len()}));
    if lease.lost() || (!result.completed && lease.stopped()) {
        // Taken away meanwhile, or interrupted by the stop switch or a shutdown: not the task's
        // failure, so nothing is judged and no attempt is spent.
        outcome["status"] = json!(lease.hand_back());
        return;
    }
    if let Some(question) = question {
        escalate(lease, &question, &answer, &parse_default(&full), outcome).await;
        return;
    }
    if phase == "plan" {
        let planned = parse_plan(&answer).and_then(|steps| {
            home.queue.wait_for_plan(id(task), worker, &steps, ctx.now()).map_err(|e| e.to_string())
        });
        match planned {
            Ok(Some(created)) => {
                let ids: Vec<&str> = created.iter().map(id).collect();
                set(outcome, json!({"status": "planned", "subtasks": ids}));
            }
            Ok(None) => outcome["status"] = json!("stale"),
            Err(e) => {
                let failure = Failure {
                    feedback: Some(format!(
                        "Your plan could not be used ({e}). Answer with the plan JSON exactly as described."
                    )),
                    attempt_note: Some(format!("{} -> unusable plan: {e}", record.summary(12))),
                    retry_base: settings.retry_base,
                    retry_cap: settings.retry_cap,
                    ..Failure::new(format!("unusable plan: {e}"))
                };
                let updated = home.queue.fail(id(task), worker, failure, ctx.now());
                set(outcome, json!({"status": new_status(&updated), "error": e}));
                tell_if_given_up(ctx, updated).await;
            }
        }
        return;
    }
    let mut verdict = verify_output(&answer, task.get("verify").unwrap_or(&Value::Null), false);
    if let Some(side) = judging.side.filter(|_| settings.critic) {
        // Stopped meanwhile: the answer is here, and stands without the second opinion.
        let judged = lease.unless_over(critic(task, &answer, side)).await;
        add_judgement(&mut verdict, judged.unwrap_or_else(|| Err("the loop was stopped".into())));
        if lease.lost() {
            outcome["status"] = json!("stale");
            return;
        }
    }
    if let Some(assessment) = judging.assessment
        && int(task, "attempts").max(1) == 1
    {
        record_calibration(
            &home.queue.directory,
            id(task),
            assessment,
            result.completed && verdict.ok(),
            ctx.now(),
        );
    }
    outcome["verification"] = verdict.to_json();
    if !result.completed || !verdict.ok() {
        let error = result
            .error
            .clone()
            .filter(|e| !e.is_empty())
            .or_else(|| {
                let errors: Vec<String> = verdict.errors().iter().map(|i| i.message.clone()).collect();
                (!errors.is_empty()).then(|| errors.join("; "))
            })
            .unwrap_or_else(|| "the run did not complete".into());
        let feedback = match verdict_feedback(&verdict) {
            f if f.is_empty() => format!("The run did not complete: {error}"),
            f => f,
        };
        if !result.interrupted
            && let Some(stronger) = climb_ladder(home, task, worker, settings, &error, &feedback, ctx.now())
        {
            set(outcome, json!({"status": "climbing", "error": error, "next_model": stronger}));
            return;
        }
        let failure = Failure {
            feedback: Some(feedback),
            verification: verdict.to_json(),
            attempt_note: Some(format!("{} -> {}", record.summary(12), clip(&error, 200))),
            retry_base: settings.retry_base,
            retry_cap: settings.retry_cap,
            ..Failure::new(error.clone())
        };
        let updated = home.queue.fail(id(task), worker, failure, ctx.now());
        set(outcome, json!({"status": new_status(&updated), "error": error}));
        tell_if_given_up(ctx, updated).await;
        return;
    }
    let Some(updated) = home.queue.complete(
        id(task),
        worker,
        &answer,
        verdict.to_json(),
        result.session_id.as_deref(),
        ctx.now(),
    ) else {
        outcome["status"] = json!("stale"); // cancelled or taken over while running
        return;
    };
    let queued = queue_followups(ctx, task, &followups);
    set(outcome, json!({"status": "done", "result": answer, "followups": queued}));
    if text(task, "source") == "goal" {
        // The goal keeps what this verified review found.
        crate::goals::report_review(&GoalStore::new(home.guard.clone()), task, &answer, ctx.now());
    }
    let deliver_to = text(task, "deliver");
    if (!deliver_to.is_empty() && deliver_to != "local") || settings.notify_done {
        // Results go back to where the task came from, else to the operator's chat.
        notify(&updated, &clip(&answer, 3000), &ctx.deliver, settings, "done", None).await;
    }
}

// ── the tick ─────────────────────────────────────────────────────────────────────────────

/// Find work, and tell the operator what waits for them.
async fn look_around(ctx: &LoopContext) {
    let (home, settings, now) = (&ctx.home, &ctx.settings, ctx.now());
    if let Some(channels) = &ctx.channels {
        channels.probe(ctx.deliver.as_ref(), now).await;
    }
    // Finding work is always allowed. It reads files and databases, and a plugin's own source
    // may take its time.
    let (h, jobs, s, paths) = (home.clone(), ctx.jobs.clone(), settings.clone(), ctx.paths.clone());
    let find = tokio::task::spawn_blocking(move || run_discovery(&h, jobs.as_ref(), &s, paths.as_ref(), now));
    match ctx.shutdown.run_until_cancelled(find).await {
        None => return,
        Some(found) => drop(found.inspect_err(|e| tracing::warn!("looking for work failed: {e}"))),
    }
    // Goals are the user's own standing orders: a due one gets its review queued.
    crate::goals::discover_goal_reviews(&home.queue, &GoalStore::new(home.guard.clone()), now);
    announce_budget_level(home, &ctx.deliver, settings, now).await;
    notify_proposals(home, &ctx.deliver, settings, now).await;
    settle_escalations(home, &ctx.deliver, settings, now).await;
    daily_digest(home, &ctx.deliver, settings, now).await;
    if settings.proposals {
        // Only in the quiet hours, once a night.
        let side = side_model(ctx);
        let side = side.as_deref().map(|s| s as &dyn crate::scheduler::SideModel);
        let night = crate::ideas::idea_night(home, settings, &ctx.sources, side, now, false);
        ctx.shutdown.run_until_cancelled(night).await;
    }
}

/// Take a task to run, the most urgent one or `wanted`, unless nothing new may start now.
fn claim(ctx: &LoopContext, wanted: Option<&str>) -> Option<(Task, String)> {
    let (home, now) = (&ctx.home, ctx.now());
    if ctx.shutdown.is_cancelled() {
        return None;
    }
    if let Some(reason) = home.guard.blocked(now) {
        tracing::info!("autonomous loop not claiming work: {reason}");
        return None;
    }
    let (worker, seconds) = (worker_id(), ctx.settings.lease_seconds);
    let claimed = match wanted {
        Some(task) => home.queue.claim_one(task, &worker, seconds, now),
        None => home.queue.claim(&worker, seconds, now),
    };
    let task = claimed.inspect_err(|e| tracing::warn!("no task was claimed: {e}")).ok()??;
    home.guard.audit(
        "claim",
        now,
        json!({"task": id(&task), "title": text(&task, "title"), "attempt": task.get("attempts")}),
    );
    Some((task, worker))
}

/// One round: discover work, tell the operator what waits, then run up to
/// `autonomy.max_tasks_per_tick` tasks, and wait for them. Safe to run from several processes at
/// once: each task is claimed under a lock with a lease, when its turn comes. `force` runs even
/// with `autonomy.enabled` off (`clite-rust tasks tick`).
pub async fn autonomy_tick(ctx: &LoopContext, force: bool) -> Vec<Value> {
    let settings = &ctx.settings;
    if !force && !settings.enabled {
        return Vec::new();
    }
    look_around(ctx).await;
    let next = ctx.home.queue.next(settings.max_tasks_per_tick, ctx.now()).unwrap_or_else(|e| {
        tracing::warn!("the task queue could not be read: {e}");
        Vec::new()
    });
    let runs = next.iter().enumerate().map(|(turn, wanted)| async move {
        let (task, worker) = claim(ctx, Some(wanted))?;
        Some((turn, run_task(ctx, task, &worker).await))
    });
    let ended = futures::stream::iter(runs).buffer_unordered(settings.max_concurrent.max(1));
    let mut outcomes: Vec<(usize, Value)> = ended.filter_map(std::future::ready).collect().await;
    outcomes.sort_by_key(|(turn, _)| *turn);
    outcomes.into_iter().map(|(_, outcome)| outcome).collect()
}

/// The background loop of a long-running process (the gateway, `clite-rust tasks daemon`):
/// one tick every `autonomy.interval_seconds`, with the config read again each time. Tasks run
/// beside it, so that one that takes hours holds up neither the others nor the reminders.
pub struct AutonomyLoop {
    pub paths: Paths,
    pub runner: Arc<dyn JobRunner>,
    /// `None`: a loop in a terminal, without a gateway beside it.
    pub deliver: Option<Arc<dyn Deliverer>>,
}

/// The tasks that run now.
type Runs = JoinSet<Value>;

fn report(ended: Result<Value, JoinError>) {
    match ended {
        Ok(o) => tracing::info!(
            "task {}: {}",
            o["task_id"].as_str().unwrap_or("?"),
            o["status"].as_str().unwrap_or("?")
        ),
        Err(e) => tracing::error!("a task's run broke off: {e}"),
    }
}

impl AutonomyLoop {
    pub fn new(paths: Paths, runner: Arc<dyn JobRunner>, deliver: Option<Arc<dyn Deliverer>>) -> Self {
        AutonomyLoop { paths, runner, deliver }
    }

    /// What a tick works with now, and how long until the next.
    pub fn context(&self, stop: &CancellationToken) -> anyhow::Result<(LoopContext, Duration)> {
        let config = Config::load(&self.paths.config_file())?;
        let channels = Channels::for_home(&self.paths, &config);
        let deliver = crate::channels::resilient(self.deliver.clone(), channels.clone());
        let mut ctx = LoopContext::for_home(&self.paths, &config, self.runner.clone(), deliver);
        ctx.shutdown = stop.clone();
        ctx.channels = Some(channels);
        if self.deliver.is_none() {
            // No chat to ask in: whoever started this loop answers with `tasks allow|deny`.
            ctx.settings.escalate_to = "cli".into();
        }
        let interval = config.get_f64("autonomy.interval_seconds").filter(|s| *s > 0.0).unwrap_or(120.0);
        Ok((ctx, clite_core::seconds(interval.max(5.0))))
    }

    /// Tick until `stop` is cancelled. Running tasks are interrupted then, and handed back to the
    /// queue, unpunished, before this returns.
    pub async fn run(self, stop: CancellationToken) {
        // A file dropped in the inbox is picked up at once, not at the next tick.
        let mut signals = clite_core::signals::subscribe();
        let mut runs = Runs::new();
        while !stop.is_cancelled() {
            let interval = match self.context(&stop) {
                Ok((ctx, interval)) => {
                    let channels = ctx.channels.clone();
                    let tick = start_tasks(&ctx, &mut runs);
                    match channels {
                        Some(channels) => channels.beating("autonomy", interval, tick).await,
                        None => tick.await,
                    }
                    interval
                }
                Err(e) => {
                    // Not with the defaults: they are not what the user chose for unattended work.
                    tracing::warn!("no autonomous work while the config cannot be read: {e:#}");
                    Duration::from_secs(60)
                }
            };
            rest(interval, &stop, &mut signals, &mut runs).await;
        }
        while let Some(ended) = runs.join_next().await {
            report(ended);
        }
    }

    pub fn spawn(self, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run(stop))
    }
}

/// One tick: look around, then start as many tasks as there is room for.
async fn start_tasks(ctx: &LoopContext, runs: &mut Runs) {
    if !ctx.settings.enabled {
        return;
    }
    look_around(ctx).await;
    while let Some(ended) = runs.try_join_next() {
        report(ended);
    }
    for _ in 0..ctx.settings.max_tasks_per_tick {
        if runs.len() >= ctx.settings.max_concurrent.max(1) {
            break;
        }
        let Some((task, worker)) = claim(ctx, None) else { break };
        let ctx = ctx.clone();
        runs.spawn(async move { run_task(&ctx, task, &worker).await });
    }
}

/// Wait for the next tick: `interval`, less when a file arrives in the inbox.
async fn rest(
    interval: Duration,
    stop: &CancellationToken,
    signals: &mut broadcast::Receiver<clite_core::signals::Signal>,
    runs: &mut Runs,
) {
    let until = tokio::time::sleep(interval);
    tokio::pin!(until);
    let mut listening = true;
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = &mut until => return,
            Some(ended) = runs.join_next() => report(ended),
            heard = signals.recv(), if listening => match heard {
                Ok(signal) if signal.kind == SignalKind::Inbox => {
                    // Let the writer finish the file before it is read.
                    let _ = stop.run_until_cancelled(tokio::time::sleep(Duration::from_secs(2))).await;
                    return;
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => listening = false,
            },
        }
    }
}

#[cfg(test)]
#[path = "autonomy_tests.rs"]
mod tests;
