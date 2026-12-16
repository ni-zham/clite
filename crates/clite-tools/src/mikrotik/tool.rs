//! The `mikrotik` tool.

use std::time::Duration;

use async_trait::async_trait;
use clite_core::{Config, Tool, ToolContext};
use serde_json::{Map, Value, json};

use super::command::{self, MASK, RouterCommand, is_secret_name};
use super::config;
use super::{Outcome, execute, scrub};
use crate::guard;
use crate::util::{arg_bool, arg_int, arg_nonempty, error, error_with};

pub const MAX_TIMEOUT_SECONDS: i64 = 300;
pub const MAX_ROWS_LIMIT: i64 = 5000;
pub const DEFAULT_MAX_OUTPUT_CHARS: u64 = 50_000;

pub struct MikrotikTool;

fn max_output_chars(config: &Config) -> usize {
    config.get_u64("mikrotik.max_output_chars").unwrap_or(DEFAULT_MAX_OUTPUT_CHARS) as usize
}

/// Rows as JSON objects, secret values masked unless `reveal`.
fn json_rows(rows: &[Vec<(String, String)>], reveal: bool) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            let mut map = Map::new();
            for (k, v) in row {
                let value =
                    if !reveal && !v.is_empty() && is_secret_name(k) { MASK.to_string() } else { v.clone() };
                map.insert(k.clone(), Value::String(value));
            }
            Value::Object(map)
        })
        .collect()
}

/// Rows as text: one `name=value ...` line per row.
fn text_rows(rows: &[Value]) -> String {
    rows.iter()
        .map(|row| {
            row.as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| {
                            let v = v.as_str().unwrap_or_default();
                            if v.is_empty() || v.chars().any(char::is_whitespace) {
                                format!("{k}={v:?}")
                            } else {
                                format!("{k}={v}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn list_routers(ctx: &ToolContext) -> String {
    let routers: Vec<Value> = config::router_names(&ctx.config)
        .into_iter()
        .map(|name| match config::router(&ctx.config, Some(&name)) {
            Ok(r) => json!({
                "name": name,
                "address": r.address(),
                "transport": r.transport.as_str(),
                "user": r.user,
                "password_set": ctx.paths.secret(&r.password_env).is_some(),
            }),
            Err(e) => json!({"name": name, "error": e}),
        })
        .collect();
    json!({"routers": routers}).to_string()
}

fn result_payload(
    router: &config::RouterConfig,
    cmd: &RouterCommand,
    outcome: Outcome,
    reveal: bool,
    text: bool,
) -> Value {
    let rows = json_rows(&outcome.rows, reveal);
    let mut payload = json!({
        "router": router.name,
        "command": cmd.display(),
        "count": outcome.total,
    });
    if text {
        payload["output"] = json!(text_rows(&rows));
    } else {
        payload["rows"] = Value::Array(rows);
    }
    if outcome.truncated {
        payload["truncated"] = json!(true);
        payload["note"] = json!(format!(
            "only the first {} of {} rows are shown; narrow it with query words or .proplist",
            outcome.rows.len(),
            outcome.total
        ));
    }
    if let Some(ret) = outcome.ret {
        payload["ret"] = json!(ret);
    }
    if let Some(warning) = router.warning() {
        payload["warning"] = json!(warning);
    }
    payload
}

#[async_trait]
impl Tool for MikrotikTool {
    fn name(&self) -> &str {
        "mikrotik"
    }
    fn toolset(&self) -> &str {
        "mikrotik"
    }
    fn description(&self) -> &str {
        "Run a RouterOS command on a configured MikroTik router (RouterOS API or REST). The command \
         is a menu path and verb with parameters, e.g. `/interface/print`, `/ip/address/print \
         ?interface=ether1`, `/ip/address/add address=10.0.0.1/24 interface=ether1`. Query words \
         start with ?, `.proplist=name,type` picks columns, a bare word after the verb is a flag. \
         Reads (print, get, monitor once, export) run directly; anything that changes the router \
         needs the user's approval, and is refused in plan mode. Secret values are masked. \
         action=routers lists the configured routers."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["run", "routers"], "description": "run (default) or routers to list the configured routers."},
                "router": {"type": "string", "description": "Router name from the config (optional when there is one, or a default)."},
                "command": {"type": "string", "description": "Path, verb and parameters, e.g. /ip/route/print ?dst-address=0.0.0.0/0"},
                "params": {"type": "object", "description": "More parameters as name: value (true/false become yes/no, null is a flag)."},
                "query": {"type": "array", "items": {"type": "string"}, "description": "Query words for print, e.g. [\"type=ether\", \"running=true\"]."},
                "proplist": {"type": "array", "items": {"type": "string"}, "description": "Only these properties."},
                "limit": {"type": "integer", "description": "Most rows returned (default mikrotik.max_rows, 200)."},
                "timeout": {"type": "integer", "description": "Seconds for the whole call (default mikrotik.timeout, 30)."},
                "format": {"type": "string", "enum": ["json", "text"], "description": "Rows as JSON objects (default) or as name=value lines."},
                "reveal_secrets": {"type": "boolean", "description": "Show password and key values unmasked (always asks the user)."},
            },
        })
    }
    fn is_available(&self, config: &Config) -> bool {
        !config::router_names(config).is_empty()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let action = arg_nonempty(&args, "action").unwrap_or_else(|| "run".into());
        match action.trim().to_ascii_lowercase().as_str() {
            "routers" | "list" => return list_routers(ctx),
            "run" => {}
            other => return error(format!("unknown action {other:?}; use run or routers")),
        }
        let Some(text) = arg_nonempty(&args, "command") else {
            return error("command is required, e.g. /interface/print");
        };
        let params = args.get("params").and_then(Value::as_object);
        if args.get("params").is_some_and(|p| !p.is_null() && !p.is_object()) {
            return error("params must be an object of name: value");
        }
        let mut cmd = match command::parse(&text, params, args.get("query"), args.get("proplist")) {
            Ok(cmd) => cmd,
            Err(e) => return error(e),
        };
        cmd.bound();
        let reveal = arg_bool(&args, "reveal_secrets");
        let router = match config::router(&ctx.config, arg_nonempty(&args, "router").as_deref()) {
            Ok(r) => r,
            Err(e) => return error(e),
        };
        let limit = match arg_int(&args, "limit") {
            Ok(v) => v
                .map(|v| v.clamp(1, MAX_ROWS_LIMIT) as usize)
                .unwrap_or_else(|| config::max_rows(&ctx.config)),
            Err(()) => return error("limit must be an integer"),
        };
        let timeout = match arg_int(&args, "timeout") {
            Ok(v) => v
                .map(|v| v.clamp(1, MAX_TIMEOUT_SECONDS) as u64)
                .unwrap_or_else(|| config::timeout_seconds(&ctx.config)),
            Err(()) => return error("timeout must be an integer number of seconds"),
        };

        let classification = command::classify(&cmd, reveal);
        let action_text = format!("{} on router {} ({})", cmd.display(), router.name, router.address());
        let decision =
            guard::check_action(&action_text, "mikrotik", classification.matches, classification.strict, ctx)
                .await;
        if !decision.approved {
            return error_with(decision.reason, json!({"status": "blocked", "router": router.name}));
        }

        let password = match config::password(&ctx.paths, &router) {
            Ok(p) => p,
            Err(e) => return error(e),
        };
        crate::gate::register_credential_value(&password);
        let run =
            execute(&router, &password, std::slice::from_ref(&cmd), limit, Duration::from_secs(timeout));
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return error("interrupted"),
            result = run => result,
        };
        let text_format = arg_nonempty(&args, "format").is_some_and(|f| f.eq_ignore_ascii_case("text"));
        let payload = match outcome {
            Err(e) => {
                tracing::warn!("mikrotik {}: {}", router.name, e);
                error_with(format!("router {}: {e}", router.name), json!({"router": router.name}))
            }
            Ok(mut outcomes) => {
                let outcome = outcomes.pop().unwrap_or_default();
                if let Some(trap) = outcome.trap.clone() {
                    error_with(
                        format!("router {} refused {}: {trap}", router.name, cmd.path()),
                        json!({"router": router.name, "status": "trap"}),
                    )
                } else {
                    result_payload(&router, &cmd, outcome, reveal && decision.approved, text_format)
                        .to_string()
                }
            }
        };
        let cleaned = guard::redact(&scrub(&payload, &password));
        crate::cap_result(&cleaned, max_output_chars(&ctx.config))
    }
}
