//! `delegate_task`: hand focused work to subagents with isolated context (port of
//! `builtin/delegate.py` and the dispatch half of `agent/delegation.py`). The subagent itself
//! is run by `ctx.delegator` (implemented by clite-agent).

use std::time::Instant;

use async_trait::async_trait;
use clite_core::{Tool, ToolContext};
use futures::StreamExt;
use serde_json::{Value, json};

use crate::util::{arg_str, error, truthy};

pub const MAX_TASKS_PER_CALL: usize = 12;

pub struct DelegateTaskTool;

fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from))
            .collect(),
        Some(Value::String(s)) => {
            s.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
        }
        _ => Vec::new(),
    }
}

#[async_trait]
impl Tool for DelegateTaskTool {
    fn name(&self) -> &str {
        "delegate_task"
    }
    fn toolset(&self) -> &str {
        "delegation"
    }
    fn winds_down(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        "Run one or more subagents, each on a focused task, and get back only their final reports. Use it \
         to keep large intermediate output (research, wide code searches, log analysis) out of your own \
         context, or to do independent tasks in parallel. A subagent starts with no knowledge of this \
         conversation: put everything it needs (paths, constraints, what to return) in goal and context. \
         For one task pass goal; for several pass tasks. Set background=true to return at once and receive \
         the reports later as a note. Subagents cannot ask the user questions or write memory."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string", "description": "What the subagent must accomplish and what to report back."},
                "context": {"type": "string", "description": "Background the subagent needs: file paths, constraints, findings so far."},
                "toolsets": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Toolsets for the subagent (default: terminal, file, web, skills, session_search, todo).",
                },
                "background": {
                    "type": "boolean",
                    "description": "Return immediately with an id per task; the reports arrive later as a note. Use for long tasks you can work alongside.",
                },
                "tasks": {
                    "type": "array",
                    "description": "Several tasks to run in parallel, each with its own goal, context and toolsets.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "goal": {"type": "string"},
                            "context": {"type": "string"},
                            "toolsets": {"type": "array", "items": {"type": "string"}},
                        },
                        "required": ["goal"],
                    },
                },
            },
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let Some(delegator) = ctx.delegator.clone() else {
            return error("delegate_task is only available inside an agent session.");
        };
        let tasks: Vec<Value> = if truthy(args.get("tasks")) {
            match args.get("tasks") {
                Some(Value::Array(items)) => items.clone(),
                _ => return error("tasks must be a list of {goal, context?, toolsets?} objects"),
            }
        } else {
            vec![json!({
                "goal": args.get("goal").cloned().unwrap_or(Value::Null),
                "context": args.get("context").cloned().unwrap_or(Value::Null),
                "toolsets": args.get("toolsets").cloned().unwrap_or(Value::Null),
            })]
        };
        let max_depth =
            ctx.config.get_u64("delegation.max_spawn_depth").filter(|d| *d > 0).unwrap_or(1) as u32;
        if ctx.depth >= max_depth {
            return error(format!("Delegation depth limit reached ({max_depth}). Do this task yourself."));
        }
        let tasks: Vec<(String, String, Vec<String>)> = tasks
            .iter()
            .filter(|t| t.is_object())
            .filter_map(|t| {
                let goal = arg_str(t, "goal").unwrap_or_default().trim().to_string();
                (!goal.is_empty()).then(|| {
                    (
                        goal,
                        arg_str(t, "context").unwrap_or_default().trim().to_string(),
                        strings(t.get("toolsets")),
                    )
                })
            })
            .collect();
        if tasks.is_empty() {
            return error("Provide a goal, or a tasks list where each task has a goal.");
        }
        if tasks.len() > MAX_TASKS_PER_CALL {
            return error(format!(
                "At most {MAX_TASKS_PER_CALL} tasks per call; split the work into several calls."
            ));
        }
        // A run that ends with its answer has nobody to come back to later: it waits.
        let ends = ctx.unattended() || ctx.platform == "a2a" || ctx.depth > 0;
        if truthy(args.get("background")) && !ends {
            let mut ids = Vec::new();
            for (index, (goal, context, toolsets)) in tasks.into_iter().enumerate() {
                match delegator.delegate_background(index, goal, context, toolsets, ctx) {
                    Ok(id) => ids.push(id),
                    Err(e) if ids.is_empty() => return error(e),
                    Err(e) => tracing::warn!("background subagent {index} did not start: {e}"),
                }
            }
            let total = ids.len();
            return json!({
                "background": true,
                "tasks": ids,
                "total": total,
                "note": "Results arrive as a note after your next tool result. Keep working.",
            })
            .to_string();
        }
        let configured =
            ctx.config.get_u64("delegation.max_concurrent_children").filter(|n| *n > 0).unwrap_or(3);
        let workers = (configured as usize).min(tasks.len()).max(1);
        let reports: Vec<Value> = futures::stream::iter(tasks.into_iter().enumerate())
            .map(|(index, (goal, context, toolsets))| {
                let delegator = delegator.clone();
                async move {
                    let started = Instant::now();
                    let outcome = delegator.delegate(index, goal.clone(), context, toolsets, ctx).await;
                    let seconds = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                    match outcome {
                        Ok(summary) => json!({
                            "index": index,
                            "goal": goal,
                            "status": "completed",
                            "summary": summary,
                            "duration_seconds": seconds,
                        }),
                        Err(e) => json!({
                            "index": index,
                            "goal": goal,
                            "status": if ctx.interrupted() { "interrupted" } else { "failed" },
                            "summary": "",
                            "duration_seconds": seconds,
                            "error": e,
                        }),
                    }
                }
            })
            .buffered(workers)
            .collect()
            .await;
        let completed = reports.iter().filter(|r| r["status"] == "completed").count();
        let total = reports.len();
        json!({"results": reports, "completed": completed, "total": total}).to_string()
    }
}
