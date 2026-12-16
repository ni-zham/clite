//! The model's side of scheduling: `cronjob` (port of `builtin/cronjob.py`) and the goal
//! actions of `agent_task` (from `builtin/agent_task.py`).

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

/// `agent_task`, limited to the goal list: the task queue itself is not ported yet.
pub struct AgentTaskTool;

const GOAL_ACTIONS: &[&str] =
    &["goal_add", "goal_list", "goal_pause", "goal_resume", "goal_done", "goal_remove"];

#[async_trait]
impl Tool for AgentTaskTool {
    fn name(&self) -> &str {
        "agent_task"
    }
    fn toolset(&self) -> &str {
        "autonomy"
    }
    fn description(&self) -> &str {
        "Long-term goals: things to keep true or bring about, reviewed on their own every few hours by an \
         unattended run (when autonomy.enabled is on). Actions: 'goal_add' (title, prompt: what the goal means \
         and how to tell it is met, every: review interval like 6h, 1d, 1w), 'goal_list', and \
         'goal_pause'/'goal_resume'/'goal_done'/'goal_remove' (goal_id). Add or change a goal only when the user \
         asked for it."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": GOAL_ACTIONS},
                "goal_id": {"type": "string"},
                "title": {"type": "string", "description": "For goal_add: a short title."},
                "prompt": {"type": "string", "description": "For goal_add: what the goal means and how to tell it is met."},
                "every": {"type": "string", "description": "For goal_add: how often to review it, e.g. 6h, 1d, 1w."},
            },
            "required": ["action"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let action = arg_str(&args, "action");
        if !GOAL_ACTIONS.contains(&action.as_str()) {
            return tool_error(format!(
                "Unknown action {action:?}. This build of agent_task keeps long-term goals only: {}.",
                GOAL_ACTIONS.join(", ")
            ));
        }
        let store = GoalStore::for_home(&ctx.paths, &ctx.config);
        if action == "goal_list" {
            let goals: Vec<Value> = store.list(None).iter().map(|g| g.public()).collect();
            return tool_result(json!({"goals": goals}));
        }
        // Goals are the user's standing orders: an unattended run may list them, never change them.
        if ctx.unattended() {
            return tool_error("Goals are set and changed by the user, not from an unattended run.");
        }
        let by =
            format!("agent for the user ({})", if ctx.platform.is_empty() { "cli" } else { &ctx.platform });
        let goal_id = arg_str(&args, "goal_id");
        let now = crate::now();
        let outcome = match action.as_str() {
            "goal_add" => {
                let every = arg_str(&args, "every");
                parse_every(if every.is_empty() { "24h" } else { &every }).and_then(|hours| {
                    store.add(&arg_str(&args, "title"), &arg_str(&args, "prompt"), hours, &by, now).map(|g| {
                        json!({"goal": g.public(), "note": "Its first review runs on the next scheduler tick."})
                    })
                })
            }
            "goal_remove" => store.remove(&goal_id, &by, now).map(|_| json!({"removed": goal_id})),
            "goal_pause" => store.pause(&goal_id, &by, now).map(|g| json!({"goal": g.public()})),
            "goal_resume" => store.resume(&goal_id, &by, now).map(|g| json!({"goal": g.public()})),
            _ => store.finish(&goal_id, "", &by, now).map(|g| json!({"goal": g.public()})),
        };
        match outcome {
            Ok(v) => tool_result(v),
            Err(e) => tool_error(e),
        }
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
        assert!(error(&call(&t, &user, json!({"action": "add"})).await).contains("goals only"));
        let cron = ctx(dir.path(), "cron");
        let refused = call(&t, &cron, json!({"action": "goal_remove", "goal_id": id})).await;
        assert!(error(&refused).contains("not from an unattended run"));
        assert_eq!(
            call(&t, &cron, json!({"action": "goal_list"})).await["goals"].as_array().unwrap().len(),
            1
        );
        assert_eq!(call(&t, &user, json!({"action": "goal_remove", "goal_id": id})).await["removed"], id);
    }
}
