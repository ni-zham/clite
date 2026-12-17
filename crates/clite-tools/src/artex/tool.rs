//! One `artex_<op>` tool per ARTEX operation.

use std::sync::Arc;

use async_trait::async_trait;
use clite_core::{Config, Tool, ToolContext};
use serde_json::{Value, json};

use super::{ArtexOp, config, error_message, plan, result_payload, scrub, send};
use crate::gate::{self, DangerMatch};
use crate::guard;
use crate::util::{arg_nonempty, error, error_with};

/// Every ARTEX tool, one per operation. Registered under the `artex` toolset.
pub fn artex_tools() -> Vec<Arc<dyn Tool>> {
    ArtexOp::ALL.iter().map(|&op| Arc::new(ArtexTool { op }) as Arc<dyn Tool>).collect()
}

/// A thin HTTP wrapper over one ARTEX endpoint.
pub struct ArtexTool {
    pub op: ArtexOp,
}

/// `query` object into string pairs; non-string values are rendered.
fn query_pairs(args: &Value) -> Result<Vec<(String, String)>, String> {
    match args.get("query") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) => Ok(map
            .iter()
            .map(|(k, v)| {
                let value = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (k.clone(), value)
            })
            .collect()),
        Some(_) => Err("query must be an object of name: value".into()),
    }
}

fn create_body(args: &Value) -> Result<Option<Value>, String> {
    match args.get("body") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(Value::Object(map.clone()))),
        Some(_) => Err("body must be an object (the task payload)".into()),
    }
}

impl ArtexTool {
    fn descr(&self) -> &'static str {
        match self.op {
            ArtexOp::Health => {
                "Check that the ARTEX executor is reachable and healthy (GET). No arguments. Use this \
                 to verify the connector is set up before anything else."
            }
            ArtexOp::ListTasks => {
                "List tasks on the ARTEX executor (GET). Optional `query` is an object of filter \
                 parameters appended to the URL, e.g. {\"status\": \"running\"}."
            }
            ArtexOp::GetTask => "Fetch one ARTEX task by id (GET). `id` is required.",
            ArtexOp::CreateTask => {
                "Create a task on the ARTEX executor (POST). `body` is the task payload as an object; \
                 its fields depend on your ARTEX API. Needs the user's approval."
            }
            ArtexOp::Retest => {
                "Re-run (retest) an ARTEX task by id (POST). `id` is required. Needs the user's approval."
            }
        }
    }

    fn params(&self) -> Value {
        match self.op {
            ArtexOp::Health => json!({"type": "object", "properties": {}}),
            ArtexOp::ListTasks => json!({
                "type": "object",
                "properties": {
                    "query": {"type": "object", "description": "Filter parameters as name: value, appended to the URL."},
                },
            }),
            ArtexOp::GetTask => json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "The task id."}},
                "required": ["id"],
            }),
            ArtexOp::CreateTask => json!({
                "type": "object",
                "properties": {
                    "body": {"type": "object", "description": "The task payload (fields depend on the ARTEX API)."},
                },
            }),
            ArtexOp::Retest => json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "The task id to retest."}},
                "required": ["id"],
            }),
        }
    }
}

#[async_trait]
impl Tool for ArtexTool {
    fn name(&self) -> &str {
        match self.op {
            ArtexOp::Health => "artex_health",
            ArtexOp::ListTasks => "artex_list_tasks",
            ArtexOp::GetTask => "artex_get_task",
            ArtexOp::CreateTask => "artex_create_task",
            ArtexOp::Retest => "artex_retest",
        }
    }
    fn toolset(&self) -> &str {
        "artex"
    }
    fn description(&self) -> &str {
        self.descr()
    }
    fn parameters(&self) -> Value {
        self.params()
    }
    fn is_available(&self, config: &Config) -> bool {
        config::configured(config)
    }
    fn read_only(&self) -> bool {
        self.op.read_only()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let name = self.name();
        let cfg = match config::load(&ctx.config, &ctx.paths) {
            Ok(cfg) => cfg,
            Err(e) => return error(e),
        };
        let id = arg_nonempty(&args, "id");
        if self.op.needs_id() && id.is_none() {
            return error(format!("{name}: id is required"));
        }
        let query = match query_pairs(&args) {
            Ok(q) => q,
            Err(e) => return error(e),
        };
        let body = match create_body(&args) {
            Ok(b) => b,
            Err(e) => return error(e),
        };
        let request = match plan(&cfg, self.op, id.as_deref(), body, query) {
            Ok(r) => r,
            Err(e) => return error(e.0),
        };

        // Writes go through the approval gate, like any other change.
        if self.op.is_write() {
            let action = match &id {
                Some(id) => format!("{name} (task {id}) on {}", cfg.base_url),
                None => format!("{name} on {}", cfg.base_url),
            };
            let matches = vec![DangerMatch {
                key: self.op.danger_key().into(),
                description: format!("{name} changes state on the ARTEX executor"),
            }];
            let decision = guard::check_action(&action, name, matches, false, ctx).await;
            if !decision.approved {
                return error_with(decision.reason, json!({"status": "blocked", "tool": name}));
            }
        }

        let token = config::token(&ctx.paths, &cfg);
        if let Some(token) = &token {
            gate::register_credential_value(token);
        }
        let run = send(&cfg, token.as_deref(), &request);
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return error("interrupted"),
            result = run => result,
        };
        let payload = match outcome {
            Err(e) => {
                tracing::warn!("artex {name}: {e}");
                error_with(format!("ARTEX request failed: {e}"), json!({"tool": name}))
            }
            Ok(outcome) if !outcome.ok => error_with(
                format!(
                    "ARTEX returned {}: {}",
                    outcome.status,
                    error_message(outcome.status, &outcome.body)
                ),
                json!({"tool": name, "status": outcome.status}),
            ),
            Ok(outcome) => result_payload(self.op, &outcome).to_string(),
        };
        let cleaned = guard::redact(&scrub(&payload, token.as_deref().unwrap_or_default()));
        crate::cap_result(&cleaned, cfg.max_output_chars)
    }
}
