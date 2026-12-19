//! The model's side of scheduling: `cronjob` (port of `builtin/cronjob.py`) and `agent_task`
//! (port of `builtin/agent_task.py`), the autonomous task queue and the long-term goals.

use async_trait::async_trait;
use clite_core::{Tool, ToolContext, tool_error, tool_result};
use serde_json::{Map, Value, json};

use crate::goals::{GoalStore, parse_every};
use crate::jobs::{JobStore, NewJob};

fn arg_str(args: &Value, key: &str) -> String {
    match args.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn str_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|i| i.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// Where a job made in this conversation reports back with `deliver: origin`.
fn origin(ctx: &ToolContext) -> Value {
    let known = clite_core::messaging::origin_of(&ctx.session_id).map(|o| o.origin);
    let field = |key: &str| known.as_ref().and_then(|o| o.get(key)).cloned().unwrap_or(Value::Null);
    let platform = known
        .as_ref()
        .and_then(|o| o.get("platform"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| ctx.platform.clone());
    json!({
        "platform": platform,
        "chat_id": field("chat_id"),
        "thread_id": field("thread_id"),
        "session_id": ctx.session_id,
    })
}

pub struct CronjobTool;

#[async_trait]
impl Tool for CronjobTool {
    fn name(&self) -> &str {
        "cronjob"
    }
    fn toolset(&self) -> &str {
        "cronjob"
    }
    fn description(&self) -> &str {
        "Schedule a task for later. Each run starts a fresh session with no memory of this conversation, so \
         the prompt must be self-contained: say what to do, where, and what to report. Actions: 'create' \
         (prompt, schedule), 'list', 'update' (job_id plus fields to change), 'pause', 'resume', 'run' (make it \
         due now), 'remove'. Schedules: a delay ('30m', '2h'), an interval ('every 1d'), a cron expression \
         ('0 9 * * 1-5') or a timestamp ('2026-01-31T09:00'). deliver: 'local' saves the output to a file; \
         'origin' sends it back to the chat this job was created from; '<platform>:<chat id>' (for example \
         'telegram:123456') sends it to that chat."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "list", "update", "pause", "resume", "run", "remove"]},
                "job_id": {"type": "string", "description": "Job id (or a unique prefix) for update, pause, resume, run, remove."},
                "prompt": {"type": "string", "description": "What the agent should do on each run. Self-contained."},
                "schedule": {"type": "string", "description": "When to run: '30m', 'every 2h', '0 9 * * *', or an ISO timestamp."},
                "name": {"type": "string", "description": "Short label for the job."},
                "deliver": {"type": "string", "description": "'local' (default), 'origin', or '<platform>:<chat id>'."},
                "repeat": {"type": "integer", "description": "Stop after this many runs. Omit to run until removed."},
                "skills": {"type": "array", "items": {"type": "string"}, "description": "Skills to load into each run."},
            },
            "required": ["action"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        if args.get("script").is_some() {
            return tool_error("cronjob cannot attach scripts; only the user may configure cron/scripts");
        }
        let store = JobStore::for_home(&ctx.paths, &ctx.config);
        match cronjob(&store, &args, ctx) {
            Ok(text) => text,
            Err(e) => tool_error(e),
        }
    }
}

fn cronjob(store: &JobStore, args: &Value, ctx: &ToolContext) -> Result<String, crate::JobError> {
    let now = crate::now();
    let action = arg_str(args, "action");
    let job_id = arg_str(args, "job_id");
    match action.as_str() {
        "list" => {
            let jobs: Vec<Value> = store.list()?.iter().map(|j| j.public()).collect();
            return Ok(tool_result(json!({"jobs": jobs})));
        }
        "create" => {
            let max_jobs = ctx.config.get_u64("cron.max_jobs_from_tool").unwrap_or(20) as usize;
            if max_jobs > 0 && store.list()?.len() >= max_jobs {
                return Ok(tool_error(format!(
                    "cron job limit reached ({max_jobs}); remove or pause an existing job first"
                )));
            }
            let deliver = arg_str(args, "deliver");
            let job = store.create(
                NewJob {
                    prompt: arg_str(args, "prompt"),
                    schedule: arg_str(args, "schedule"),
                    name: arg_str(args, "name"),
                    deliver: if deliver.is_empty() { "local".into() } else { deliver },
                    repeat: args.get("repeat").cloned().unwrap_or(Value::Null),
                    skills: str_list(args.get("skills")),
                    origin: Some(origin(ctx)),
                    ..NewJob::default()
                },
                now,
            )?;
            return Ok(tool_result(json!({"job": job.public(), "created": true})));
        }
        "update" | "pause" | "resume" | "run" | "remove" => {}
        other => return Ok(tool_error(format!("Unknown action {other:?}."))),
    }
    if job_id.is_empty() {
        return Ok(tool_error("job_id is required for this action; use action='list' to see ids"));
    }
    Ok(match action.as_str() {
        "update" => {
            let mut fields = Map::new();
            for key in ["prompt", "name", "deliver", "repeat", "skills"] {
                if let Some(v) = args.get(key) {
                    fields.insert(key.into(), v.clone());
                }
            }
            let schedule = args.get("schedule").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
            let job = store.update(&job_id, schedule, fields, now)?;
            tool_result(json!({"job": job.public(), "updated": true}))
        }
        "pause" => tool_result(json!({"job": store.pause(&job_id)?.public()})),
        "resume" => tool_result(json!({"job": store.resume(&job_id, now)?.public()})),
        "run" => tool_result(json!({
            "job": store.trigger(&job_id, now)?.public(),
            "note": "The job will run on the next scheduler tick.",
        })),
        _ => {
            if store.remove(&job_id)? {
                tool_result(json!({"removed": true}))
            } else {
                tool_error(format!("no job with id {job_id:?}"))
            }
        }
    })
}

/// `agent_task`: the model's side of the autonomous task queue (port of
/// `builtin/agent_task.py`).
///
/// The model can queue work to be done later and unattended (with a priority, retries and an
/// output check), look at the queue, cancel or re-prioritise work, pass a person's answer to a
/// task that escalated a question, and keep the user's long-term goals. Queued work runs on
/// the autonomous loop when `autonomy.enabled` is on; escalations and results come back to the
/// chat the task was queued from.
pub struct AgentTaskTool;

const ACTIONS: &[&str] = &[
    "watch_add",
    "watch_list",
    "watch_remove",
    "add",
    "list",
    "show",
    "cancel",
    "prioritize",
    "reply",
    "approve",
    "reject",
    "goal_add",
    "goal_list",
    "goal_pause",
    "goal_resume",
    "goal_done",
    "goal_remove",
];
const STATUSES: &[&str] =
    &["proposed", "pending", "running", "waiting", "done", "failed", "escalated", "cancelled"];
const VERIFY_KEYS: &[&str] =
    &["must_contain", "must_not_contain", "pattern", "format", "min_chars", "max_chars"];
/// The fields `list` shows of a task (`show` adds its prompt, result, verification and history).
const PUBLIC: &[&str] = &[
    "id",
    "title",
    "status",
    "priority",
    "source",
    "attempts",
    "max_attempts",
    "parent_id",
    "escalation",
    "error",
    "next_attempt_at",
];

fn task_public(task: &crate::tasks::Task, full: bool) -> Value {
    let mut data = Map::new();
    for key in PUBLIC {
        data.insert((*key).into(), task.get(*key).cloned().unwrap_or(Value::Null));
    }
    let level = task.get("priority").and_then(Value::as_i64).unwrap_or(1);
    data.insert("priority".into(), json!(crate::tasks::priority_name(level)));
    if full {
        let field = |key: &str| task.get(key).cloned().unwrap_or(Value::Null);
        data.insert("prompt".into(), field("prompt"));
        data.insert("result".into(), json!(crate::tasks::clip(&crate::tasks::text(task, "result"), 4000)));
        data.insert("verification".into(), field("verification"));
        data.insert("history".into(), field("history"));
    }
    Value::Object(data)
}

/// The queued task this call's session is running, when it is an autonomous run.
fn running_task(ctx: &ToolContext) -> Option<String> {
    crate::autonomy::task_of_session(&ctx.session_id)
}

/// An autonomous run, a cron job or another run with no person present.
fn unattended(ctx: &ToolContext) -> bool {
    ctx.unattended() || running_task(ctx).is_some()
}

fn for_the_user(ctx: &ToolContext) -> String {
    format!("agent for the user ({})", if ctx.platform.is_empty() { "cli" } else { &ctx.platform })
}

#[async_trait]
impl Tool for AgentTaskTool {
    fn name(&self) -> &str {
        "agent_task"
    }
    fn toolset(&self) -> &str {
        "autonomy"
    }
    fn description(&self) -> &str {
        "Queue work for C-lite's autonomous loop, which runs it later without the user present, verifies the \
         answer, retries failures with backoff, and escalates questions back to this chat. Use it for work that \
         should continue after this conversation (long checks, follow-ups, things to try again later). Actions: \
         'add' (prompt, optional title, priority low|normal|high|urgent, verify rules), 'list' (optional \
         status), 'show' (task_id), 'cancel' (task_id), 'prioritize' (task_id, priority), 'reply' (task_id, \
         answer: the user's answer to a task that escalated), 'approve'/'reject' (task_id: only when the user \
         decided on a proposal C-lite suggested; list them with status 'proposed'). Long-term goals (things to \
         keep true or bring about, reviewed on their own every few hours): 'goal_add' (title, prompt: what the \
         goal means and how to tell it is met, every: review interval like 6h, 1d, 1w), 'goal_list', and \
         'goal_pause'/'goal_resume'/'goal_done'/'goal_remove' (goal_id). Add or change a goal only when the \
         user asked for it. Standing watches (C-lite brings it up by itself when new information matches, \
         e.g. 'tell me when there is news about the warehouse tender'): 'watch_add' (query: the words to \
         look for, optional threshold 0.1-0.95), 'watch_list', 'watch_remove' (watch_id). Add or remove a \
         watch only when the user asked for it."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ACTIONS},
                "goal_id": {"type": "string"},
                "watch_id": {"type": "string"},
                "query": {"type": "string", "description": "For watch_add: what to keep an eye on, in a few words."},
                "threshold": {"type": "number", "description": "For watch_add: how close a match must be (0.1-0.95, default 0.45)."},
                "after": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "For add: task ids that must be done first; if one fails, this one is cancelled.",
                },
                "resources": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "For add: what the task changes and must not share with another running task (host:<name>, file:<path>, port:<n>).",
                },
                "every": {"type": "string", "description": "For goal_add: how often to review it, e.g. 6h, 1d, 1w."},
                "prompt": {"type": "string", "description": "For add: everything the unattended run needs."},
                "title": {"type": "string", "description": "For add: a short title."},
                "priority": {"type": "string", "enum": ["low", "normal", "high", "urgent"]},
                "task_id": {"type": "string"},
                "answer": {"type": "string", "description": "For reply: the user's answer."},
                "status": {"type": "string", "enum": STATUSES},
                "plan": {"type": "boolean", "description": "For add: break the task into dependent sub-tasks before doing it."},
                "verify": {
                    "type": "object",
                    "description": "For add: checks the answer must pass: must_contain, must_not_contain, pattern, format ('json'), min_chars, max_chars.",
                },
            },
            "required": ["action"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let action = arg_str(&args, "action");
        if action.starts_with("goal_") {
            return goal_action(&action, &args, ctx);
        }
        if action.starts_with("watch_") {
            return watch_action(&action, &args, ctx);
        }
        match task_action(&action, &args, ctx) {
            Ok(text) => text,
            Err(e) => tool_error(e),
        }
    }
}

fn task_action(action: &str, args: &Value, ctx: &ToolContext) -> Result<String, crate::tasks::TaskError> {
    use crate::settings::safety_setting;
    use crate::tasks::{NewTask, OPEN_STATES, TaskQueue, status, text};

    let config = &ctx.config;
    let queue = TaskQueue::for_home(&ctx.paths);
    let task_id = arg_str(args, "task_id");
    let now = crate::now();
    match action {
        "add" => {
            let limit = safety_setting(config, "autonomy.max_tasks_from_tool", 10.0) as usize;
            let mine = queue
                .list(None)
                .iter()
                .filter(|t| {
                    let source = text(t, "source");
                    (source.starts_with("agent") || source.starts_with("followup:"))
                        && OPEN_STATES.contains(&status(t))
                })
                .count();
            if limit > 0 && mine >= limit {
                return Ok(tool_error(format!(
                    "open task limit reached ({limit}); cancel or wait for existing tasks"
                )));
            }
            let verify: Map<String, Value> = args
                .get("verify")
                .and_then(Value::as_object)
                .map(|v| {
                    v.iter()
                        .filter(|(k, _)| VERIFY_KEYS.contains(&k.as_str()))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let origin = origin(ctx);
            let deliver = (!origin["chat_id"].is_null()).then(|| "origin".to_string());
            // Inside an autonomous run, a queued task is a child of the running one, so the
            // follow-up depth limit applies and the agent cannot fan out without bound.
            let parent_id = running_task(ctx);
            let priority = match args.get("priority") {
                None | Some(Value::Null) => json!("normal"),
                Some(Value::String(s)) if s.is_empty() => json!("normal"),
                Some(other) => other.clone(),
            };
            let new = NewTask {
                title: arg_str(args, "title"),
                priority,
                source: parent_id.as_ref().map_or_else(|| "agent".into(), |p| format!("followup:{p}")),
                max_depth: parent_id
                    .as_ref()
                    .map(|_| safety_setting(config, "autonomy.max_depth", 3.0) as i64),
                parent_id,
                verify: Value::Object(verify),
                deliver,
                origin: Some(origin),
                max_open: Some(safety_setting(config, "autonomy.max_open_tasks", 50.0) as usize),
                plan: args.get("plan").is_some_and(truthy),
                depends_on: str_list(args.get("after")),
                resources: str_list(args.get("resources")),
                ..NewTask::new(arg_str(args, "prompt"))
            };
            let task = queue.add(new, now)?.unwrap_or_default();
            let note = if config.get_bool("autonomy.enabled", false) {
                "Queued; it runs on the next autonomy tick."
            } else {
                "Queued, but autonomy.enabled is off: it runs only when the user enables the loop."
            };
            return Ok(tool_result(json!({"task": task_public(&task, false), "note": note})));
        }
        "list" => {
            let wanted = arg_str(args, "status");
            let tasks: Vec<Value> = queue
                .list((!wanted.is_empty()).then_some(wanted.as_str()))
                .iter()
                .map(|t| task_public(t, false))
                .collect();
            return Ok(tool_result(json!({"tasks": tasks, "counts": queue.counts()})));
        }
        _ => {}
    }
    if task_id.is_empty() {
        return Ok(tool_error("task_id is required for this action; use action='list' to see ids"));
    }
    Ok(match action {
        "show" => match queue.get(&task_id) {
            Some(task) => tool_result(json!({"task": task_public(&task, true)})),
            None => tool_error(format!("no task {task_id:?}")),
        },
        "cancel" => tool_result(json!({"task": task_public(&decide("cancel", &task_id, ctx, "")?, false)})),
        "prioritize" => {
            let priority = args.get("priority").cloned().unwrap_or(Value::Null);
            tool_result(json!({"task": task_public(&queue.set_priority(&task_id, &priority)?, false)}))
        }
        "approve" | "reject" => {
            // Only a person decides on proposals: an autonomous run must not approve the work
            // it (or the loop) suggested itself.
            if unattended(ctx) {
                return Ok(tool_error("Proposals are decided by the user, not from an unattended run."));
            }
            let task = decide(action, &task_id, ctx, &arg_str(args, "answer"))?;
            tool_result(json!({"task": task_public(&task, false)}))
        }
        "reply" => {
            let task = decide("reply", &task_id, ctx, &arg_str(args, "answer"))?;
            tool_result(json!({"task": task_public(&task, false)}))
        }
        other => tool_error(format!("Unknown action {other:?}.")),
    })
}

/// Python's truthiness for the `plan` flag.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Null => false,
    }
}

/// A decision the agent passes on for the user, audited as such.
fn decide(
    action: &str,
    task_id: &str,
    ctx: &ToolContext,
    note: &str,
) -> Result<crate::tasks::Task, crate::tasks::TaskError> {
    let home = crate::answers::Autonomy::new(
        crate::cron_dir(&ctx.paths).join("autonomy"),
        crate::guard::Limits::from_config(&ctx.config),
    );
    let by = if running_task(ctx).is_some() { "agent run".to_string() } else { for_the_user(ctx) };
    home.decide_task(action, task_id, &by, note, crate::now())
}

/// Watches are the user's own: an unattended run may list them, never add or remove one.
fn watch_action(action: &str, args: &Value, ctx: &ToolContext) -> String {
    let store = crate::watches::WatchStore::new(crate::cron_dir(&ctx.paths).join("autonomy"));
    if action == "watch_list" {
        return tool_result(json!({"watches": store.list()}));
    }
    if unattended(ctx) {
        return tool_error("Watches are set by the user, not from an unattended run.");
    }
    match action {
        "watch_add" => {
            let threshold = args.get("threshold").and_then(Value::as_f64);
            match store.add(&arg_str(args, "query"), threshold, crate::now()) {
                Ok(watch) => tool_result(json!({"watch": watch,
                    "note": "New information is compared with it from now on; a match is raised with the user."})),
                Err(e) => tool_error(e),
            }
        }
        "watch_remove" => {
            let id = arg_str(args, "watch_id");
            if store.remove(&id) {
                tool_result(json!({"removed": id}))
            } else {
                tool_error(format!("no watch {id:?}; use action='watch_list' to see ids"))
            }
        }
        other => tool_error(format!("Unknown action {other:?}.")),
    }
}

/// Goals are the user's standing orders: an unattended run may list them, never change them.
fn goal_action(action: &str, args: &Value, ctx: &ToolContext) -> String {
    let store = GoalStore::for_home(&ctx.paths, &ctx.config);
    if action == "goal_list" {
        let goals: Vec<Value> = store.list(None).iter().map(|g| g.public()).collect();
        return tool_result(json!({"goals": goals}));
    }
    if unattended(ctx) {
        return tool_error("Goals are set and changed by the user, not from an unattended run.");
    }
    let by = for_the_user(ctx);
    let goal_id = arg_str(args, "goal_id");
    let now = crate::now();
    let outcome = match action {
        "goal_add" => {
            let every = arg_str(args, "every");
            parse_every(if every.is_empty() { "24h" } else { &every }).and_then(|hours| {
                store.add(&arg_str(args, "title"), &arg_str(args, "prompt"), hours, &by, now).map(|g| {
                    json!({"goal": g.public(), "note": "Its first review runs on the next autonomy tick."})
                })
            })
        }
        "goal_remove" => store.remove(&goal_id, &by, now).map(|_| json!({"removed": goal_id})),
        "goal_pause" => store.pause(&goal_id, &by, now).map(|g| json!({"goal": g.public()})),
        "goal_resume" => store.resume(&goal_id, &by, now).map(|g| json!({"goal": g.public()})),
        "goal_done" => store.finish(&goal_id, "", &by, now).map(|g| json!({"goal": g.public()})),
        other => return tool_error(format!("Unknown action {other:?}.")),
    };
    match outcome {
        Ok(v) => tool_result(v),
        Err(e) => tool_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::Paths;

    fn ctx(dir: &std::path::Path, platform: &str) -> ToolContext {
        let mut ctx = ToolContext::for_test(dir.to_path_buf(), Paths::at(dir));
        ctx.platform = platform.into();
        ctx
    }

    async fn call(tool: &dyn Tool, ctx: &ToolContext, args: Value) -> Value {
        serde_json::from_str(&tool.call(args, ctx).await).unwrap()
    }

    fn error(v: &Value) -> &str {
        v["error"].as_str().unwrap_or("")
    }

    #[tokio::test]
    async fn cronjob_actions() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), "telegram");
        let t = CronjobTool;
        let made = call(
            &t,
            &ctx,
            json!({"action": "create", "prompt": "check disks", "schedule": "every 1d", "deliver": "origin", "repeat": 3, "name": "disks"}),
        )
        .await;
        assert_eq!(made["created"], true);
        let id = made["job"]["id"].as_str().unwrap().to_string();
        assert_eq!(made["job"]["schedule_display"], "every 1d");
        let stored = JobStore::for_home(&ctx.paths, &ctx.config).get(&id).unwrap().unwrap();
        assert_eq!(stored.origin.unwrap()["platform"], "telegram");
        let listed = call(&t, &ctx, json!({"action": "list"})).await;
        assert_eq!(listed["jobs"].as_array().unwrap().len(), 1);
        let updated = call(
            &t,
            &ctx,
            json!({"action": "update", "job_id": &id[..4], "name": "renamed", "schedule": "every 2h"}),
        )
        .await;
        assert_eq!(updated["job"]["name"], "renamed");
        assert_eq!(updated["job"]["schedule_display"], "every 2h");
        assert_eq!(call(&t, &ctx, json!({"action": "pause", "job_id": id})).await["job"]["enabled"], false);
        assert_eq!(call(&t, &ctx, json!({"action": "resume", "job_id": id})).await["job"]["enabled"], true);
        let ran = call(&t, &ctx, json!({"action": "run", "job_id": id})).await;
        assert!(ran["note"].as_str().unwrap().contains("next scheduler tick"));
        assert!(error(&call(&t, &ctx, json!({"action": "pause"})).await).contains("job_id is required"));
        let scripted =
            call(&t, &ctx, json!({"action": "create", "prompt": "x", "schedule": "30m", "script": "a.py"}))
                .await;
        assert!(error(&scripted).contains("cannot attach scripts"));
        let unreadable =
            call(&t, &ctx, json!({"action": "create", "prompt": "x", "schedule": "soonish"})).await;
        assert!(error(&unreadable).contains("cannot read schedule"));
        assert!(error(&call(&t, &ctx, json!({"action": "explode"})).await).contains("Unknown action"));
        assert_eq!(call(&t, &ctx, json!({"action": "remove", "job_id": id})).await["removed"], true);
        assert!(error(&call(&t, &ctx, json!({"action": "remove", "job_id": id})).await).contains("no job"));
    }

    #[tokio::test]
    async fn cronjob_respects_the_job_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx(dir.path(), "cli");
        let config = clite_core::Config::from_yaml("cron:\n  max_jobs_from_tool: 1\n").unwrap();
        ctx.config = std::sync::Arc::new(config);
        let t = CronjobTool;
        call(&t, &ctx, json!({"action": "create", "prompt": "a", "schedule": "30m"})).await;
        let refused = call(&t, &ctx, json!({"action": "create", "prompt": "b", "schedule": "30m"})).await;
        assert!(error(&refused).contains("limit reached (1)"));
    }

    #[tokio::test]
    async fn goals_through_agent_task() {
        let dir = tempfile::tempdir().unwrap();
        let user = ctx(dir.path(), "cli");
        let t = AgentTaskTool;
        let added = call(
            &t,
            &user,
            json!({"action": "goal_add", "title": "Keep VPS healthy", "prompt": "all answer", "every": "6h"}),
        )
        .await;
        let id = added["goal"]["id"].as_str().unwrap().to_string();
        assert_eq!(added["goal"]["every_hours"], 6.0);
        assert_eq!(call(&t, &user, json!({"action": "goal_list"})).await["goals"][0]["id"], id);
        assert_eq!(
            call(&t, &user, json!({"action": "goal_pause", "goal_id": id})).await["goal"]["status"],
            "paused"
        );
        assert_eq!(
            call(&t, &user, json!({"action": "goal_resume", "goal_id": id})).await["goal"]["status"],
            "active"
        );
        assert_eq!(
            call(&t, &user, json!({"action": "goal_done", "goal_id": id})).await["goal"]["status"],
            "done"
        );
        let cron = ctx(dir.path(), "cron");
        let refused = call(&t, &cron, json!({"action": "goal_remove", "goal_id": id})).await;
        assert!(error(&refused).contains("not from an unattended run"));
        assert_eq!(
            call(&t, &cron, json!({"action": "goal_list"})).await["goals"].as_array().unwrap().len(),
            1
        );
        assert_eq!(call(&t, &user, json!({"action": "goal_remove", "goal_id": id})).await["removed"], id);
    }

    fn audit_by(ctx: &ToolContext, event: &str) -> Vec<String> {
        let path = crate::cron_dir(&ctx.paths).join("autonomy").join("audit.jsonl");
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| e["event"] == event)
            .map(|e| e["by"].as_str().unwrap_or("").to_string())
            .collect()
    }

    #[tokio::test]
    async fn the_task_queue_through_agent_task() {
        let dir = tempfile::tempdir().unwrap();
        let user = ctx(dir.path(), "cli");
        let t = AgentTaskTool;
        let added = call(
            &t,
            &user,
            json!({"action": "add", "prompt": "Watch the build", "priority": "high",
                   "verify": {"must_contain": "green", "shell": "rm -rf /"}, "after": ["x1"],
                   "resources": ["host:ci"]}),
        )
        .await;
        let id = added["task"]["id"].as_str().unwrap().to_string();
        assert_eq!(
            (added["task"]["priority"].as_str(), added["task"]["source"].as_str()),
            (Some("high"), Some("agent"))
        );
        assert!(added["note"].as_str().unwrap().contains("autonomy.enabled is off"));
        let stored = crate::tasks::TaskQueue::for_home(&user.paths).get(&id).unwrap();
        assert_eq!(stored["verify"], json!({"must_contain": "green"}));
        assert_eq!(
            (stored["depends_on"].clone(), stored["resources"].clone()),
            (json!(["x1"]), json!(["host:ci"]))
        );
        assert_eq!(stored["origin"]["platform"], "cli");
        assert!(stored["deliver"].is_null()); // no chat to report back to
        let listed = call(&t, &user, json!({"action": "list"})).await;
        assert_eq!(
            (listed["tasks"][0]["id"].as_str(), listed["counts"]["pending"].as_u64()),
            (Some(id.as_str()), Some(1))
        );
        assert!(
            call(&t, &user, json!({"action": "list", "status": "done"})).await["tasks"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let shown = call(&t, &user, json!({"action": "show", "task_id": &id[..6]})).await;
        assert_eq!(shown["task"]["prompt"], "Watch the build");
        assert!(shown["task"].get("history").is_some());
        assert!(
            error(&call(&t, &user, json!({"action": "show", "task_id": "nope"})).await).contains("no task")
        );
        let urgent =
            call(&t, &user, json!({"action": "prioritize", "task_id": id, "priority": "urgent"})).await;
        assert_eq!(urgent["task"]["priority"], "urgent");
        let bad = call(&t, &user, json!({"action": "prioritize", "task_id": id, "priority": "soon"})).await;
        assert!(error(&bad).contains("priority must be one of"));
        // A pending task is not waiting for a reply.
        let reply = call(&t, &user, json!({"action": "reply", "task_id": id, "answer": "x"})).await;
        assert!(error(&reply).contains("not waiting for a reply"));
        assert!(error(&call(&t, &user, json!({"action": "cancel"})).await).contains("task_id is required"));
        assert!(
            error(&call(&t, &user, json!({"action": "explode", "task_id": id})).await)
                .contains("Unknown action")
        );
        assert_eq!(
            call(&t, &user, json!({"action": "cancel", "task_id": id})).await["task"]["status"],
            "cancelled"
        );
        assert_eq!(audit_by(&user, "task_cancel"), vec!["agent for the user (cli)"]);
        assert!(
            error(&call(&t, &user, json!({"action": "add", "prompt": " "})).await).contains("needs a prompt")
        );
    }

    #[tokio::test]
    async fn the_tool_queues_only_so_many_open_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let mut user = ctx(dir.path(), "cli");
        user.config = std::sync::Arc::new(
            clite_core::Config::from_yaml("autonomy:\n  enabled: true\n  max_tasks_from_tool: 1\n").unwrap(),
        );
        let t = AgentTaskTool;
        let first = call(&t, &user, json!({"action": "add", "prompt": "one"})).await;
        assert!(first["note"].as_str().unwrap().contains("next autonomy tick"));
        let refused = call(&t, &user, json!({"action": "add", "prompt": "two"})).await;
        assert!(error(&refused).contains("open task limit reached (1)"));
        // A cancelled task no longer counts.
        let id = first["task"]["id"].as_str().unwrap().to_string();
        call(&t, &user, json!({"action": "cancel", "task_id": id})).await;
        assert!(call(&t, &user, json!({"action": "add", "prompt": "two"})).await["task"]["id"].is_string());
    }

    #[tokio::test]
    async fn an_autonomous_run_queues_children_and_never_decides_proposals() {
        let dir = tempfile::tempdir().unwrap();
        let user = ctx(dir.path(), "telegram");
        let queue = crate::tasks::TaskQueue::for_home(&user.paths);
        let parent = queue.add(crate::tasks::NewTask::new("Audit the repo"), 1.0).unwrap().unwrap();
        let proposal = queue
            .add(crate::tasks::NewTask { proposed: true, ..crate::tasks::NewTask::new("Tidy the logs") }, 1.0)
            .unwrap()
            .unwrap();
        let mut run = ctx(dir.path(), "cron");
        run.session_id = "agent-task-run-session".into();
        crate::autonomy::register_task_session(&run.session_id, Some(crate::tasks::id(&parent)));
        let t = AgentTaskTool;
        let child =
            call(&t, &run, json!({"action": "add", "prompt": "Fix lint errors", "title": "lint"})).await;
        let child = queue.get(child["task"]["id"].as_str().unwrap()).unwrap();
        assert_eq!(crate::tasks::text(&child, "parent_id"), crate::tasks::id(&parent));
        assert_eq!(crate::tasks::int(&child, "depth"), 1);
        assert_eq!(crate::tasks::text(&child, "source"), format!("followup:{}", crate::tasks::id(&parent)));
        let pid = crate::tasks::id(&proposal).to_string();
        for action in ["approve", "reject"] {
            let refused = call(&t, &run, json!({"action": action, "task_id": pid})).await;
            assert!(error(&refused).contains("decided by the user"), "{action}");
        }
        assert_eq!(queue.get(&pid).unwrap()["status"], "proposed");
        let cancelled = call(&t, &run, json!({"action": "cancel", "task_id": child["id"]})).await;
        assert_eq!(cancelled["task"]["status"], "cancelled");
        assert_eq!(audit_by(&run, "task_cancel"), vec!["agent run"]);
        crate::autonomy::register_task_session(&run.session_id, None);
        // The same conversation with a person present may pass on the user's decision.
        let approved = call(&t, &user, json!({"action": "approve", "task_id": pid})).await;
        assert_eq!(approved["task"]["status"], "pending");
        assert_eq!(audit_by(&user, "task_approve"), vec!["agent for the user (telegram)"]);
    }
}
