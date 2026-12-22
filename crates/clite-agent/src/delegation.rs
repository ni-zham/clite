//! Delegation (port of `agent/delegation.py`): a child agent with its own empty
//! conversation runs one goal and only its final report returns to the parent.

use std::sync::{Arc, Weak};
use std::time::Instant;

use clite_core::{AgentEvent, Delegator, EventSink, Message, SubagentEvent, Tool, ToolContext, async_trait};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::turn::TurnControl;

/// A child never gets these: no questions to the user, no writes to shared memory, no
/// scheduling. `delegate_task` is removed at the bottom of the depth budget.
pub const CHILD_BLOCKED_TOOLS: [&str; 3] = ["clarify", "memory", "cronjob"];
pub const DEFAULT_CHILD_TOOLSETS: [&str; 6] = ["terminal", "file", "web", "skills", "session_search", "todo"];
const ARGS_PREVIEW_CHARS: usize = 160;

pub struct AgentDelegator {
    pub parent: Weak<Agent>,
}

/// A one-line, redaction-safe rendering of a tool call's arguments for progress events.
pub fn preview_args(args: &Value) -> String {
    let Some(map) = args.as_object() else { return String::new() };
    let parts: Vec<String> = map
        .iter()
        .map(|(k, v)| {
            let text = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let text = text.replace('\n', " ");
            let text = text.trim();
            let text = if text.chars().count() > 60 {
                format!("{}…", text.chars().take(57).collect::<String>())
            } else {
                text.to_string()
            };
            format!("{k}={text}")
        })
        .collect();
    let mut joined = parts.join(", ");
    if joined.chars().count() > ARGS_PREVIEW_CHARS {
        joined = format!("{}…", joined.chars().take(ARGS_PREVIEW_CHARS - 1).collect::<String>());
    }
    clite_tools::gate::redact(&joined)
}

fn max_depth(parent: &Agent) -> u32 {
    parent.config().get_u64("delegation.max_spawn_depth").filter(|v| *v > 0).unwrap_or(1) as u32
}

/// The tools a child gets: the requested toolsets (or the default set), limited to what the
/// parent has, minus the blocked tools.
pub fn child_tools(parent: &Agent, toolsets: &[String]) -> Vec<Arc<dyn Tool>> {
    let wanted: Vec<String> = if toolsets.is_empty() {
        DEFAULT_CHILD_TOOLSETS.iter().map(|s| s.to_string()).collect()
    } else {
        toolsets.to_vec()
    };
    let may_delegate = parent.depth + 1 < max_depth(parent);
    parent
        .tools()
        .iter()
        .filter(|t| {
            let name = t.name();
            if CHILD_BLOCKED_TOOLS.contains(&name) {
                return false;
            }
            if name == "delegate_task" || t.toolset() == "delegation" {
                return may_delegate;
            }
            wanted.iter().any(|w| w == t.toolset() || w == name)
        })
        .cloned()
        .collect()
}

/// How one subagent ended.
struct ChildRun {
    status: &'static str,
    summary: String,
    error: Option<String>,
    model: String,
    provider: String,
    api_calls: u32,
    session_id: String,
}

impl ChildRun {
    fn result(self) -> Result<String, String> {
        match self.status {
            "completed" => Ok(self.summary),
            _ => Err(self.error.unwrap_or(self.summary)),
        }
    }
}

/// The route and provider a child runs on: `delegation.provider`/`delegation.model`, or the
/// parent's own when neither is set or the configured one is unusable.
fn child_route(parent: &Agent) -> (clite_providers::Route, Arc<dyn clite_core::Provider>) {
    let config = parent.config();
    let provider_name = config.get_str("delegation.provider");
    let model = config.get_str("delegation.model");
    let mut route = parent.route();
    if provider_name.is_empty() && model.is_empty() {
        return (route, parent.provider());
    }
    if !provider_name.is_empty() {
        route.provider = provider_name.clone();
        route.base_url = config.get_str(&format!("providers.{provider_name}.base_url"));
        route.api_mode = config.get_str(&format!("providers.{provider_name}.api_mode"));
        if let Some(r) = clite_providers_resolve(parent, &provider_name, &model) {
            route = r;
        }
    }
    if !model.is_empty() {
        route.model = model;
    }
    match parent.setup().source.build(&route) {
        Ok(p) => (route, p),
        Err(e) => {
            tracing::warn!("delegation route is unusable ({e}); the child uses the parent's model");
            (parent.route(), parent.provider())
        }
    }
}

/// Check the depth budget and the goal before a child is started.
fn check(parent: &Agent, goal: &str) -> Result<(), String> {
    let limit = max_depth(parent);
    if parent.depth >= limit {
        return Err(format!("Delegation depth limit reached ({limit}). Do this task yourself."));
    }
    if goal.trim().is_empty() {
        return Err("Provide a goal for the subagent.".into());
    }
    Ok(())
}

/// Run one child to the end. Progress goes to `events`; `cancel` stops it.
#[allow(clippy::too_many_arguments)]
async fn run_child(
    parent: &Arc<Agent>,
    index: usize,
    goal: String,
    context: String,
    toolsets: Vec<String>,
    events: EventSink,
    cancel: CancellationToken,
    spawn_id: String,
    background: bool,
) -> ChildRun {
    let goal = goal.trim().to_string();
    let (route, provider) = child_route(parent);
    let max_iterations =
        parent.config().get_u64("delegation.max_iterations").filter(|v| *v > 0).unwrap_or(50) as u32;
    let tools = child_tools(parent, &toolsets);
    let child = parent.spawn_child(route.clone(), provider, tools, max_iterations);
    let _linked = clite_tools::agents::lend_link(&parent.session_id, &child.session_id);

    let goal_preview: String = goal.chars().take(120).collect();
    let mut base = json!({
        "index": index,
        "goal": goal_preview,
        "model": route.model,
        "spawn_id": spawn_id,
        "session_id": child.session_id,
    });
    if background {
        base["background"] = json!(true);
    }
    let emit = |event: SubagentEvent, iteration: u32, extra: Value| {
        let mut payload = base.clone();
        payload["iteration"] = json!(iteration);
        if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                p.insert(k.clone(), v.clone());
            }
        }
        events.emit(AgentEvent::Subagent { event, payload });
    };
    emit(SubagentEvent::Start, 0, json!({}));
    let home = parent.setup().paths.home.clone();
    let child_id = child.session_id.clone();
    crate::ext::fire(
        &home,
        "subagent_start",
        vec![
            ("parent_session_id", json!(parent.session_id)),
            ("session_id", json!(child_id)),
            ("goal", json!(goal)),
        ],
    )
    .await;

    // The child's events become progress events on the parent's stream.
    let (child_sink, mut rx) = EventSink::channel();
    let mut child_sink = Some(child_sink);
    let parent_events = events.clone();
    let base_fwd = base.clone();
    let forward = tokio::spawn(async move {
        let mut iteration = 0u32;
        while let Some(event) = rx.recv().await {
            match event {
                AgentEvent::Step { iteration: i } => iteration = i,
                AgentEvent::Delta { text } if !text.is_empty() => {
                    let mut payload = base_fwd.clone();
                    payload["iteration"] = json!(iteration);
                    payload["text"] = json!(text);
                    parent_events.emit(AgentEvent::Subagent { event: SubagentEvent::Text, payload });
                }
                AgentEvent::ToolStart { name, args, .. } => {
                    let mut payload = base_fwd.clone();
                    payload["iteration"] = json!(iteration);
                    payload["tool"] = json!(name);
                    payload["args"] = json!(preview_args(&args));
                    parent_events.emit(AgentEvent::Subagent { event: SubagentEvent::Tool, payload });
                }
                _ => {}
            }
        }
        iteration
    });

    let prompt = if context.trim().is_empty() {
        format!("# Task\n\n{goal}")
    } else {
        format!("# Task\n\n{goal}\n\n# Context\n\n{}", context.trim())
    };
    let report = if cancel.is_cancelled() {
        None
    } else {
        let events = child_sink.take().unwrap_or_else(EventSink::none);
        Some(child.run_turn(Message::user(prompt), events, TurnControl::stopped_by(cancel)).await)
    };
    // Close the child's event stream so the forwarder finishes.
    child.set_events(EventSink::none());
    let provider_name = child.route().provider;
    drop(child);
    drop(child_sink);
    let iteration = forward.await.unwrap_or(0);
    let mut run = ChildRun {
        status: "failed",
        summary: String::new(),
        error: None,
        model: route.model.clone(),
        provider: provider_name,
        api_calls: 0,
        session_id: child_id.clone(),
    };
    match report {
        None => {
            run.status = "interrupted";
            run.error = Some("interrupted before the subagent started".into());
        }
        Some(r) => {
            run.api_calls = r.api_calls;
            if r.completed {
                run.status = "completed";
                run.summary = r.final_text;
            } else if r.interrupted {
                run.status = "interrupted";
                run.error = Some(format!("interrupted: {}", r.final_text).trim_end_matches(": ").to_string());
                run.summary = r.final_text;
            } else {
                run.error = Some(r.error.unwrap_or_else(|| r.final_text.clone()));
                run.summary = r.final_text;
            }
        }
    }
    emit(SubagentEvent::Complete, iteration, json!({"status": run.status}));
    crate::ext::fire(
        &home,
        "subagent_stop",
        vec![
            ("parent_session_id", json!(parent.session_id)),
            ("session_id", json!(child_id)),
            ("status", json!(run.status)),
        ],
    )
    .await;
    run
}

fn new_spawn_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// One line per finished background task, phrased like a `/steer` note.
pub fn note_report(report: &Value) -> String {
    let status = report["status"].as_str().unwrap_or("failed");
    let headline = if status == "completed" { "done" } else { status };
    let detail = [&report["summary"], &report["error"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let mut detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if detail.chars().count() > 400 {
        detail = format!("{}…", detail.chars().take(397).collect::<String>());
    }
    let index = report["index"].as_u64().unwrap_or(0) + 1;
    let goal: String = report["goal"].as_str().unwrap_or("").chars().take(60).collect();
    format!("subagent {index} ({goal}) {headline}: {detail}")
}

#[async_trait]
impl Delegator for AgentDelegator {
    async fn delegate(
        &self,
        index: usize,
        goal: String,
        context: String,
        toolsets: Vec<String>,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        let parent = self.parent.upgrade().ok_or_else(|| "the parent agent is gone".to_string())?;
        check(&parent, &goal)?;
        run_child(
            &parent,
            index,
            goal,
            context,
            toolsets,
            ctx.events.clone(),
            ctx.cancel.clone(),
            new_spawn_id(),
            false,
        )
        .await
        .result()
    }

    fn delegate_background(
        &self,
        index: usize,
        goal: String,
        context: String,
        toolsets: Vec<String>,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        let parent = self.parent.upgrade().ok_or_else(|| "the parent agent is gone".to_string())?;
        check(&parent, &goal)?;
        let spawn_id = new_spawn_id();
        // Its own stop token: the parent's turn may end long before the child does, but
        // interrupting the parent still stops it.
        let cancel = CancellationToken::new();
        let events = ctx.events.clone();
        let (id, stop) = (spawn_id.clone(), cancel.clone());
        let owner = parent.clone();
        let work = async move {
            let goal = goal.trim().to_string();
            let started = Instant::now();
            let run =
                run_child(&owner, index, goal.clone(), context, toolsets, events, stop, id.clone(), true)
                    .await;
            let mut report = json!({
                "index": index,
                "goal": goal,
                "status": run.status,
                "summary": run.summary,
                "model": run.model,
                "provider": run.provider,
                "api_calls": run.api_calls,
                "duration_seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                "session_id": run.session_id,
            });
            if let Some(error) = run.error {
                report["error"] = json!(error);
            }
            owner.queue_note(&format!("[Background delegation finished] {}", note_report(&report)));
            crate::ext::fire(
                &owner.setup().paths.home,
                "subagent_result",
                vec![
                    ("parent_session_id", json!(owner.session_id)),
                    ("spawn_id", json!(id)),
                    ("report", report),
                ],
            )
            .await;
        };
        parent.spawn_background(cancel, &ctx.cancel, work);
        Ok(spawn_id)
    }
}

/// Resolve a configured delegation provider through `clite-providers`.
fn clite_providers_resolve(parent: &Agent, provider: &str, model: &str) -> Option<clite_providers::Route> {
    let model = (!model.is_empty()).then_some(model);
    clite_providers::resolve_route(&parent.setup().paths, parent.config(), Some(provider), model).ok()
}
