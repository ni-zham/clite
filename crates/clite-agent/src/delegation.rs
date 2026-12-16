//! Delegation (port of `agent/delegation.py`): a child agent with its own empty
//! conversation runs one goal and only its final report returns to the parent.

use std::sync::{Arc, Weak};

use clite_core::{AgentEvent, Delegator, EventSink, Message, SubagentEvent, Tool, ToolContext, async_trait};
use serde_json::{Value, json};

use crate::agent::Agent;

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
        let limit = max_depth(&parent);
        if parent.depth >= limit {
            return Err(format!("Delegation depth limit reached ({limit}). Do this task yourself."));
        }
        let goal = goal.trim().to_string();
        if goal.is_empty() {
            return Err("Provide a goal for the subagent.".into());
        }
        let config = parent.config();
        let (route, provider) = {
            let provider_name = config.get_str("delegation.provider");
            let model = config.get_str("delegation.model");
            let mut route = parent.route();
            if provider_name.is_empty() && model.is_empty() {
                (route, parent.provider())
            } else {
                if !provider_name.is_empty() {
                    route.provider = provider_name.clone();
                    route.base_url = config.get_str(&format!("providers.{provider_name}.base_url"));
                    route.api_mode = config.get_str(&format!("providers.{provider_name}.api_mode"));
                    let resolved = clite_providers_resolve(&parent, &provider_name, &model);
                    if let Some(r) = resolved {
                        route = r;
                    }
                }
                if !model.is_empty() {
                    route.model = model;
                }
                match parent.setup().source.build(&route) {
                    Ok(p) => (route, p),
                    Err(e) => {
                        tracing::warn!(
                            "delegation route is unusable ({e}); the child uses the parent's model"
                        );
                        (parent.route(), parent.provider())
                    }
                }
            }
        };
        let max_iterations =
            config.get_u64("delegation.max_iterations").filter(|v| *v > 0).unwrap_or(50) as u32;
        let tools = child_tools(&parent, &toolsets);
        let child = parent.spawn_child(route.clone(), provider, tools, max_iterations);

        let spawn_id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let goal_preview: String = goal.chars().take(120).collect();
        let base = json!({
            "index": index,
            "goal": goal_preview,
            "model": route.model,
            "spawn_id": spawn_id,
            "session_id": child.session_id,
        });
        let emit = |events: &EventSink, event: SubagentEvent, iteration: u32, extra: Value| {
            let mut payload = base.clone();
            payload["iteration"] = json!(iteration);
            if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
                for (k, v) in e {
                    p.insert(k.clone(), v.clone());
                }
            }
            events.emit(AgentEvent::Subagent { event, payload });
        };
        emit(&ctx.events, SubagentEvent::Start, 0, json!({}));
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
        let parent_events = ctx.events.clone();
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
        let report = if ctx.cancel.is_cancelled() || !child.try_begin_turn() {
            None
        } else {
            let r = child
                .run_turn(Message::user(prompt), child_sink.take().unwrap_or_else(EventSink::none))
                .await;
            child.end_turn();
            Some(r)
        };
        // Close the child's event stream so the forwarder finishes.
        child.set_events(EventSink::none());
        drop(child);
        drop(child_sink);
        let iteration = forward.await.unwrap_or(0);
        let (status, result) = match report {
            None => ("interrupted", Err("interrupted before the subagent started".to_string())),
            Some(r) if r.completed => ("completed", Ok(r.final_text)),
            Some(r) if r.interrupted => (
                "interrupted",
                Err(format!("interrupted: {}", r.final_text).trim_end_matches(": ").to_string()),
            ),
            Some(r) => ("failed", Err(r.error.unwrap_or_else(|| r.final_text.clone()))),
        };
        emit(&ctx.events, SubagentEvent::Complete, iteration, json!({"status": status}));
        crate::ext::fire(
            &home,
            "subagent_stop",
            vec![
                ("parent_session_id", json!(parent.session_id)),
                ("session_id", json!(child_id)),
                ("status", json!(status)),
            ],
        )
        .await;
        result
    }
}

/// Resolve a configured delegation provider through `clite-providers`.
fn clite_providers_resolve(parent: &Agent, provider: &str, model: &str) -> Option<clite_providers::Route> {
    let model = (!model.is_empty()).then_some(model);
    clite_providers::resolve_route(&parent.setup().paths, parent.config(), Some(provider), model).ok()
}
