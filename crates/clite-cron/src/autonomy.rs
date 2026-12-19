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
//! `autonomy.max_tasks_per_tick` tasks are claimed per tick; follow-up chains stop at
//! `autonomy.max_depth`; the queue refuses work past `autonomy.max_open_tasks`; the guard's
//! stop switch, budget levels and tripwires apply. A run's risky operations go to the
//! operator ([`crate::operator`]): the run itself can never approve them.
//!
//! Each run is assessed first ([`crate::metacog`]), retries skip outward actions already
//! done ([`crate::effects`]), finished runs leave lessons ([`crate::learning`]), each tick
//! probes a degraded operator channel ([`crate::channels`]) and, in the quiet hours, thinks of
//! ideas ([`crate::ideas`]).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use clite_core::{Config, Paths};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::answers::Autonomy;
use crate::channels::Channels;
use crate::discovery::{notify_proposals, run_discovery};
use crate::effects::EffectLedger;
use crate::goals::GoalStore;
use crate::jobs::JobStore;
use crate::learning::{Ended, Learning, learn, lessons_for};
use crate::metacog::{Assessment, assess, critic, record_calibration};
use crate::operator::{OperatorChannel, guardrail_text, question_buttons};
use crate::reports::{Deliver, daily_digest, notify, question_text, settle_escalations};
use crate::scheduler::{Deliverer, JobRunner, RunGate, RunRequest, RunResult, Tally, ToolUse};
use crate::settings::AutonomySettings;
use crate::spending::{announce_budget_level, climb_ladder, model_for_run};
use crate::task_prompt::{
    Followup, build_task_prompt, parse_default, parse_directives, parse_plan, plan_instructions, step_budget,
    strip_directives,
};
use crate::tasks::{DONE, ESCALATED, Failure, NewTask, Task, clip, id, int, num, text};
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

// ── one run ──────────────────────────────────────────────────────────────────────────────

fn set(outcome: &mut Value, pairs: Value) {
    if let (Some(o), Value::Object(p)) = (outcome.as_object_mut(), pairs) {
        o.extend(p);
    }
}

async fn escalate(
    ctx: &LoopContext,
    task: &Task,
    worker: &str,
    question: &str,
    answer: &str,
    default: &str,
    outcome: &mut Value,
) {
    let now = ctx.now();
    let updated = ctx.home.queue.escalate(id(task), worker, question, answer, default, now);
    set(
        outcome,
        json!({"status": if updated.is_some() { "escalated" } else { "stale" }, "question": question}),
    );
    if let Some(updated) = updated {
        let buttons = question_buttons(id(task), !default.is_empty());
        let message = question_text(&updated, ctx.settings.escalation_timeout_hours, false);
        if notify(&updated, &message, &ctx.deliver, &ctx.settings, "needs you", Some(buttons)).await {
            ctx.home.queue.mark_notified(id(task), "escalation_notified_at", now);
        }
    }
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
    let phase = match text(&task, "phase") {
        p if p.is_empty() => "work".to_string(),
        p => p,
    };
    // Side calls (assessment, critic, lesson) count toward the budgets as much as the run does.
    let side = side_model(ctx);
    let (assessment, phase, early) = think_first(ctx, &mut task, worker, phase, side.as_deref()).await;
    if let Some(question) = early {
        escalate(ctx, &task, worker, &question, "", "", &mut outcome).await;
        after_run(ctx, &task, &mut outcome, &RunNotes::default(), side.as_deref()).await;
        return outcome;
    }
    let difficulty = assessment.as_ref().map(|a| a.difficulty.clone());
    let mode = settings.mode().to_string();
    let cancel = ctx.shutdown.child_token();
    let mut channel = OperatorChannel::new(
        &mode,
        id(&task),
        &text(&task, "title"),
        &settings.escalate_to,
        task.get("origin").cloned().unwrap_or(Value::Null),
        ctx.deliver.clone(),
        home.broker.clone(),
        Duration::from_secs_f64((settings.approval_timeout_minutes * 60.0).max(1.0)),
    );
    channel.poll = ctx.poll;
    channel.stop = cancel.clone();
    channel.degraded = crate::channels::degraded(&home.guard.directory).is_some();
    let channel = Arc::new(channel);

    let ledger =
        Arc::new(EffectLedger::new(&task, worker, home.queue.clone(), home.guard.clone(), ctx.clock.clone()));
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
        inactivity_timeout: Duration::from_secs_f64(settings.inactivity_timeout.max(0.0)),
        max_turns: Some(step_budget(settings.max_steps_per_task, difficulty.as_deref())),
        task_id: Some(id(&task).to_string()),
        run_seconds: Some(settings.run_seconds),
        // The gate's own timeout must not cut the operator's answer short.
        approval_timeout: Some(Duration::from_secs_f64(settings.approval_timeout_minutes * 60.0 + 60.0)),
        cancel: cancel.clone(),
        // An outward action an earlier run already did is skipped before anyone is asked.
        gate: Some(RunGate(ledger.clone())),
    };

    // Renew the lease while the run is alive; a refused renewal means the task was cancelled
    // or taken over, and the stop switch or a shutdown stops the run too.
    let renew_every = ctx.poll.min(Duration::from_secs_f64((settings.lease_seconds / 3.0).clamp(1.0, 60.0)));
    let run = ctx.runner.run_with(request, channel.clone());
    tokio::pin!(run);
    let result = loop {
        tokio::select! {
            result = &mut run => break result,
            _ = tokio::time::sleep(renew_every) => {
                if !home.queue.renew(id(&task), worker, settings.lease_seconds, ctx.now()) {
                    tracing::info!("task {} is no longer ours; interrupting its run", id(&task));
                    cancel.cancel();
                }
                if ctx.stopping() {
                    tracing::info!("autonomous loop stopping; interrupting task {}", id(&task));
                    cancel.cancel();
                }
            }
        }
    };
    let mut notes = RunNotes { lesson_ids, ..RunNotes::default() };
    match result {
        Err(e) => {
            let error = format!("{e:#}");
            let updated = home.queue.fail(
                id(&task),
                worker,
                Failure {
                    attempt_note: Some(format!("crashed: {}", clip(&error, 200))),
                    retry_base: settings.retry_base,
                    retry_cap: settings.retry_cap,
                    ..Failure::new(error.clone())
                },
                ctx.now(),
            );
            set(
                &mut outcome,
                json!({"status": updated.map_or("stale".to_string(), |t| crate::tasks::status(&t).to_string()), "error": error}),
            );
            notes.denied = u64::from(channel.refused.load(std::sync::atomic::Ordering::SeqCst));
        }
        Ok(result) => {
            notes.tools = result.tools.clone();
            let record = RunRecord { tools: &notes.tools };
            notes.denied = record.denied();
            notes.tokens = result.usage.input_tokens + result.usage.output_tokens;
            notes.cost = result.cost_usd;
            let judging = Judging { side: side.as_deref(), assessment: assessment.as_ref() };
            settle(ctx, &task, worker, &phase, result, &record, channel.question(), &judging, &mut outcome)
                .await;
        }
    }
    after_run(ctx, &task, &mut outcome, &notes, side.as_deref()).await;
    outcome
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
    if let Some(lesson) = learn(task, &ended, &learning, ctx.now()).await {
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
    ctx: &LoopContext,
    task: &Task,
    worker: &str,
    phase: &str,
    result: RunResult,
    record: &RunRecord<'_>,
    asked: Option<String>,
    judging: &Judging<'_>,
    outcome: &mut Value,
) {
    let home = &ctx.home;
    let settings = &ctx.settings;
    let full = result.text.trim().to_string();
    let (followups, question) = parse_directives(&full);
    let question = question.or(asked); // clarify during the run is an escalation too
    let answer = strip_directives(&full);
    set(outcome, json!({"session_id": result.session_id, "tools_used": record.tools.len()}));
    if !result.completed && ctx.stopping() {
        // Interrupted by the stop switch or a shutdown: not the task's failure, so no attempt
        // is spent and it runs again later.
        let released = home.queue.release(id(task), worker, "the loop was stopped", ctx.now());
        outcome["status"] = json!(if released.is_some() { "stopped" } else { "stale" });
        return;
    }
    if let Some(question) = question {
        escalate(ctx, task, worker, &question, &answer, &parse_default(&full), outcome).await;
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
                set(
                    outcome,
                    json!({"status": updated.map_or("stale".into(), |t| crate::tasks::status(&t).to_string()), "error": e}),
                );
            }
        }
        return;
    }
    let mut verdict = verify_output(&answer, task.get("verify").unwrap_or(&Value::Null), false);
    if let Some(side) = judging.side.filter(|_| settings.critic) {
        add_judgement(&mut verdict, critic(task, &answer, side).await);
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
        set(
            outcome,
            json!({"status": updated.as_ref().map_or("stale".into(), |t| crate::tasks::status(t).to_string()), "error": error}),
        );
        if let Some(updated) = updated.filter(|t| crate::tasks::status(t) == ESCALATED) {
            let message = format!("Gave up after {} attempts: {error}", int(&updated, "attempts"));
            if notify(&updated, &message, &ctx.deliver, settings, "failed", None).await {
                home.queue.mark_notified(id(task), "escalation_notified_at", ctx.now());
            }
        }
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

/// Discover work, tell the operator what waits, then claim and run up to
/// `autonomy.max_tasks_per_tick` tasks. Safe to run from several processes at once: each
/// task is claimed under a lock with a lease. `force` runs even with `autonomy.enabled` off
/// (`clite-rust tasks tick`).
pub async fn autonomy_tick(ctx: &LoopContext, force: bool) -> Vec<Value> {
    let settings = &ctx.settings;
    if !force && !settings.enabled {
        return Vec::new();
    }
    let home = &ctx.home;
    let now = ctx.now();
    if let Some(channels) = &ctx.channels {
        channels.probe(ctx.deliver.as_ref(), now).await;
    }
    run_discovery(home, ctx.jobs.as_ref(), settings, ctx.paths.as_ref(), now); // finding work is always allowed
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
        crate::ideas::idea_night(home, settings, &ctx.sources, side, now, false).await;
    }
    let mut claimed = Vec::new();
    for _ in 0..settings.max_tasks_per_tick {
        if let Some(reason) = home.guard.blocked(now) {
            tracing::info!("autonomous loop not claiming work: {reason}");
            break;
        }
        let worker = worker_id();
        let task = match home.queue.claim(&worker, settings.lease_seconds, now) {
            Ok(Some(task)) => task,
            Ok(None) => break,
            Err(e) => {
                tracing::warn!("the task queue could not be read: {e}");
                break;
            }
        };
        home.guard.audit(
            "claim",
            now,
            json!({"task": id(&task), "title": text(&task, "title"), "attempt": task.get("attempts")}),
        );
        claimed.push((task, worker));
    }
    let limit = tokio::sync::Semaphore::new(settings.max_concurrent.max(1));
    let runs = claimed.into_iter().map(|(task, worker)| {
        let limit = &limit;
        async move {
            let _permit = limit.acquire().await;
            run_task(ctx, task, &worker).await
        }
    });
    futures::future::join_all(runs).await
}

/// The background loop of a long-running process (the gateway, `clite-rust tasks daemon`):
/// one tick every `autonomy.interval_seconds`, with the config read again each time.
pub struct AutonomyLoop {
    pub paths: Paths,
    pub runner: Arc<dyn JobRunner>,
    pub deliver: Option<Arc<dyn Deliverer>>,
}

impl AutonomyLoop {
    pub fn new(paths: Paths, runner: Arc<dyn JobRunner>, deliver: Option<Arc<dyn Deliverer>>) -> Self {
        AutonomyLoop { paths, runner, deliver }
    }

    fn context(&self, stop: &CancellationToken) -> (LoopContext, Duration) {
        let config = Config::load(&self.paths.config_file()).unwrap_or_default();
        let channels = Channels::for_home(&self.paths, &config);
        let deliver = crate::channels::resilient(self.deliver.clone(), channels.clone());
        let mut ctx = LoopContext::for_home(&self.paths, &config, self.runner.clone(), deliver);
        ctx.shutdown = stop.clone();
        ctx.channels = Some(channels);
        let interval = config.get_f64("autonomy.interval_seconds").filter(|s| *s > 0.0).unwrap_or(120.0);
        (ctx, Duration::from_secs_f64(interval.max(5.0)))
    }

    /// One tick with the current config and clock.
    pub async fn tick_once(&self, stop: &CancellationToken, force: bool) -> Vec<Value> {
        let (ctx, _) = self.context(stop);
        autonomy_tick(&ctx, force).await
    }

    /// Tick until `stop` is cancelled. Running tasks are interrupted and handed back to the
    /// queue, unpunished.
    pub async fn run(self, stop: CancellationToken) {
        // A file dropped in the inbox is picked up at once, not at the next tick.
        let mut signals = clite_core::signals::subscribe();
        loop {
            if stop.is_cancelled() {
                return;
            }
            let (ctx, interval) = self.context(&stop);
            if let Some(channels) = &ctx.channels {
                channels.beat("autonomy", interval.as_secs_f64(), crate::now());
            }
            for o in autonomy_tick(&ctx, false).await {
                tracing::info!(
                    "task {}: {}",
                    o["task_id"].as_str().unwrap_or("?"),
                    o["status"].as_str().unwrap_or("?")
                );
            }
            let sleep = tokio::time::sleep(interval);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = &mut sleep => break,
                    received = signals.recv() => match received {
                        Ok(signal) if signal.kind == clite_core::signals::SignalKind::Inbox => {
                            // Let the writer finish the file before it is read.
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            break;
                        }
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            (&mut sleep).await;
                            break;
                        }
                    },
                }
            }
        }
    }

    pub fn spawn(self, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run(stop))
    }
}

#[cfg(test)]
#[path = "autonomy_tests.rs"]
mod tests;
