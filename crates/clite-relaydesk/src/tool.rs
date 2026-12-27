//! The `relaydesk_*` tools: each one puts its call to the approval gate, then forwards it to the
//! gateway over MCP.
//!
//! What is asked (the owner's decisions, see `docs/rancangan/relaydesk.md`):
//!
//! | Tool | Gate |
//! | --- | --- |
//! | `devices_list`, `system_info`, `desktop_screenshot`, `files_list`, `files_read`, `session_release` | nothing |
//! | `session_acquire` | asked once per takeover, in auto mode too (not the reviewer); "session" covers later ones |
//! | `desktop_*` input, `browser_open` | runs under an approved takeover (`relaydesk_input`, `relaydesk_browser`) |
//! | `system_exec` | runs, unless the command destroys data or touches C-lite's own settings: then asked every time |
//! | `system_exec` on a Windows PC | asked (the shell reader cannot read PowerShell) |
//! | `system_exec_root` | asked every time, auto mode too, never remembered |
//! | `files_write` | a new file runs (`relaydesk_file_write`); overwriting or C-lite's own settings: asked every time |
//! | a tool the gateway offers that C-lite does not know (`relaydesk_call`) | asked |
//!
//! Plan mode and unattended runs allow only what reads; a chat-app session may not take over a
//! PC without `relaydesk.allow_remote: true`. Every tool but `devices_list` and
//! `session_acquire` needs this session's own approved lease on the PC.

use std::sync::Arc;

use clite_core::{Config, Paths, PermissionMode, Tool, ToolContext, async_trait, tool_error};
use clite_tools::gate::{
    DangerMatch, GateDecision, PLAN_REFUSAL, check_input_action, check_tool_action, text_dangers,
};
use serde_json::{Value, json};

use crate::catalog::{Class, KNOWN, Known, known};
use crate::config::{MAX_EXEC_SECONDS, RelayDeskConfig};
use crate::gateway;

pub const TOOLSET: &str = "relaydesk";
pub const CALL_TOOL: &str = "relaydesk_call";

pub const TAKEOVER_KEY: &str = "relaydesk_takeover";
pub const INPUT_KEY: &str = "relaydesk_input";
pub const BROWSER_KEY: &str = "relaydesk_browser";
pub const FILE_WRITE_KEY: &str = "relaydesk_file_write";
pub const FILE_OVERWRITE_KEY: &str = "relaydesk_file_overwrite";
pub const ROOT_KEY: &str = "relaydesk_root";
pub const WINDOWS_EXEC_KEY: &str = "relaydesk_exec_windows";
pub const UNKNOWN_KEY: &str = "relaydesk_unknown";

/// Platforms whose user sits at this machine; others are chat apps.
const LOCAL_PLATFORMS: &[&str] = &["cli", "tui", "desktop"];

/// What the approval card shows of a call, at most.
const CARD_CHARS: usize = 400;

/// Every `relaydesk_*` tool, for the session's tool list.
pub fn tools(paths: &Paths) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = KNOWN
        .iter()
        .map(|k| {
            Arc::new(RelayDeskTool { paths: paths.clone(), kind: Kind::Known(k), name: k.name() })
                as Arc<dyn Tool>
        })
        .collect();
    tools.push(Arc::new(RelayDeskTool { paths: paths.clone(), kind: Kind::Call, name: CALL_TOOL.into() }));
    tools.push(Arc::new(crate::install::InstallTool));
    tools
}

enum Kind {
    Known(&'static Known),
    /// A gateway tool not in the table.
    Call,
}

pub struct RelayDeskTool {
    paths: Paths,
    kind: Kind,
    name: String,
}

const CALL_DESCRIPTION: &str = "Call a RelayDesk gateway tool that has no relaydesk_* tool of its own (one from a newer \
RelayDesk). tool: the gateway's own name; arguments: its arguments. Always asked about.";

#[async_trait]
impl Tool for RelayDeskTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn toolset(&self) -> &str {
        TOOLSET
    }
    fn description(&self) -> &str {
        match &self.kind {
            Kind::Known(k) => k.description,
            Kind::Call => CALL_DESCRIPTION,
        }
    }
    fn parameters(&self) -> Value {
        match &self.kind {
            Kind::Known(k) => k.schema(),
            Kind::Call => json!({
                "type": "object",
                "properties": {
                    "tool": {"type": "string"},
                    "arguments": {"type": "object"},
                },
                "required": ["tool"],
            }),
        }
    }
    fn is_available(&self, config: &Config) -> bool {
        RelayDeskConfig::is_set(config)
    }
    fn read_only(&self) -> bool {
        matches!(&self.kind, Kind::Known(k) if k.class.reads())
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let args = if args.is_object() { args } else { json!({}) };
        let cfg = match RelayDeskConfig::from_config(&ctx.config) {
            Ok(cfg) => cfg,
            Err(e) => return tool_error(e),
        };
        match &self.kind {
            Kind::Known(k) => call_known(&self.paths, &cfg, k, args, ctx).await,
            Kind::Call => call_unknown(&self.paths, &cfg, args, ctx).await,
        }
    }
}

fn device_of(args: &Value) -> String {
    args.get("device_id").and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

/// Refusals that come before the gate: modes and places where only reading is allowed.
fn refused_up_front(class: Class, cfg: &RelayDeskConfig, ctx: &ToolContext) -> Option<String> {
    if class.reads() {
        return None;
    }
    if ctx.mode == PermissionMode::Plan {
        return Some(PLAN_REFUSAL.to_string());
    }
    if ctx.unattended() {
        return Some(
            "Refused: this run has no one at the keyboard, and taking over or changing another PC needs the \
             user. Only relaydesk tools that read run here. Tell the user what needs to be done."
                .to_string(),
        );
    }
    if !LOCAL_PLATFORMS.contains(&ctx.platform.as_str()) && !cfg.allow_remote {
        return Some(format!(
            "Refused: a session from {} may not take over or change another PC. The owner allows it with \
             relaydesk.allow_remote: true.",
            ctx.platform
        ));
    }
    None
}

async fn call_known(
    paths: &Paths,
    cfg: &RelayDeskConfig,
    k: &Known,
    mut args: Value,
    ctx: &ToolContext,
) -> String {
    let device = device_of(&args);
    if k.class != Class::List {
        if device.is_empty() {
            return tool_error("device_id is required; relaydesk_devices_list shows the PCs");
        }
        if !cfg.allows_device(&device) {
            return tool_error(format!(
                "the PC {device} is not in relaydesk.devices, so C-lite may not use it"
            ));
        }
    }
    if let Some(refusal) = refused_up_front(k.class, cfg, ctx) {
        return tool_error(refusal);
    }
    if k.class.needs_lease() && !gateway::holds(&ctx.session_id, &device) {
        return tool_error(format!(
            "this session has not taken over {device}. Call relaydesk_session_acquire first (the user is asked)."
        ));
    }
    if matches!(k.class, Class::Exec | Class::Root)
        && let Some(t) = args.get("timeout_seconds").and_then(Value::as_i64)
    {
        args["timeout_seconds"] = json!(t.clamp(1, MAX_EXEC_SECONDS as i64));
    }
    if k.class == Class::Input && args.get("frame_id").and_then(Value::as_str).is_none_or(str::is_empty) {
        match gateway::take_frame(&ctx.session_id, &device) {
            Some(frame) => args["frame_id"] = json!(frame),
            None => {
                if let Some(map) = args.as_object_mut() {
                    map.remove("frame_id");
                }
            }
        }
    }
    let decision = gate(k, &device, &args, ctx).await;
    if !decision.approved {
        return tool_error(decision.reason);
    }
    let server = match gateway::server(paths, &ctx.config, cfg).await {
        Ok(s) => s,
        Err(e) => return tool_error(e),
    };
    if k.class == Class::Acquire {
        // Held before the call: a lease the gateway grants is released at the end of the turn
        // even when the answer is lost on the way.
        gateway::hold(&ctx.session_id, &device);
    }
    let answer = server.call_tool_in(ctx, k.remote, args).await;
    after_call(k, &device, answer, ctx)
}

/// What the gate says about one call of a known tool.
async fn gate(k: &Known, device: &str, args: &Value, ctx: &ToolContext) -> GateDecision {
    let action = action_text(k.remote, args);
    let name = k.name();
    match k.class {
        Class::List | Class::Read | Class::Release => approved("reads"),
        Class::Acquire => {
            let m =
                danger(TAKEOVER_KEY, format!("takes over the PC {device} (screen, keyboard, mouse, shell)"));
            check_input_action(&action, &name, vec![m], ctx).await
        }
        Class::Input => {
            check_input_action(&action, &name, vec![danger(INPUT_KEY, format!("input on {device}"))], ctx)
                .await
        }
        Class::Browser => {
            let m = danger(BROWSER_KEY, format!("opens a page in the browser of {device}"));
            check_input_action(&action, &name, vec![m], ctx).await
        }
        Class::Exec => {
            let dangers = command_dangers(args, ctx);
            if !dangers.is_empty() {
                return check_tool_action(&action, &name, with_call(k, device, dangers), true, ctx).await;
            }
            if gateway::platform(device).is_some_and(|p| p.contains("windows")) {
                let m = danger(
                    WINDOWS_EXEC_KEY,
                    format!(
                        "runs a command on the Windows PC {device}, which C-lite cannot read before it runs"
                    ),
                );
                return check_tool_action(&action, &name, vec![m], false, ctx).await;
            }
            approved("an ordinary command under an approved takeover")
        }
        Class::Root => {
            let mut matches = vec![danger(ROOT_KEY, format!("runs a command as root on {device}"))];
            matches.extend(command_dangers(args, ctx).into_iter().filter(|d| d.key != ROOT_KEY));
            check_tool_action(&action, &name, matches, true, ctx).await
        }
        Class::FileWrite => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or_default();
            let mut dangers = text_dangers(path, ctx);
            if args.get("overwrite").and_then(Value::as_bool) == Some(true) {
                dangers.push(danger(FILE_OVERWRITE_KEY, format!("overwrites {path} on {device}")));
            }
            if !dangers.is_empty() {
                return check_tool_action(&action, &name, with_call(k, device, dangers), true, ctx).await;
            }
            let m = danger(FILE_WRITE_KEY, format!("writes the new file {path} on {device}"));
            check_tool_action(&action, &name, vec![m], false, ctx).await
        }
    }
}

/// What is dangerous in a command and its folder, read as the terminal reads a command, through
/// the same reader the MCP gate uses. What would be refused outright here is asked about every
/// time instead: the command runs on another PC, not this one.
fn command_dangers(args: &Value, ctx: &ToolContext) -> Vec<DangerMatch> {
    let mut parts = serde_json::Map::new();
    for key in ["command", "cwd"] {
        if let Some(v) = args.get(key) {
            parts.insert(key.into(), v.clone());
        }
    }
    clite_ext::mcp::argument_dangers(&Value::Object(parts), ctx)
}

/// The call's own match first, so the card says what the action is, then the dangers.
fn with_call(k: &Known, device: &str, dangers: Vec<DangerMatch>) -> Vec<DangerMatch> {
    let mut out = vec![danger(&format!("relaydesk_{}", k.remote), format!("{} on {device}", k.remote))];
    for d in dangers {
        if out.iter().all(|o| o.key != d.key) {
            out.push(d);
        }
    }
    out
}

fn danger(key: &str, description: String) -> DangerMatch {
    DangerMatch { key: key.to_string(), description }
}

fn approved(reason: &str) -> GateDecision {
    GateDecision { approved: true, reason: reason.into(), choice: "auto".into(), matches: Vec::new() }
}

/// What the approval card shows: `relaydesk.<tool> <arguments>`, without credentials or file
/// contents, clipped.
fn action_text(remote: &str, args: &Value) -> String {
    let mut shown = args.clone();
    if let Some(b64) = shown.get_mut("base64") {
        let len = b64.as_str().map(str::len).unwrap_or(0);
        *b64 = json!(format!("<{len} base64 characters>"));
    }
    let text = clite_tools::gate::redact(&format!("relaydesk.{remote} {shown}"));
    if text.chars().count() > CARD_CHARS {
        format!("{}...", text.chars().take(CARD_CHARS).collect::<String>())
    } else {
        text
    }
}

/// Keep the session's view of its leases in step with the gateway's answer, and explain the
/// answers the model would otherwise misread.
fn after_call(k: &Known, device: &str, answer: String, ctx: &ToolContext) -> String {
    let parsed: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
    if let Some(error) = parsed.get("error").and_then(Value::as_str) {
        if k.class == Class::Acquire {
            gateway::drop_lease(&ctx.session_id, device);
        }
        return tool_error(explain_error(k, device, error, ctx));
    }
    let text = parsed.get("result").and_then(Value::as_str).unwrap_or_default();
    match k.class {
        Class::List => remember_platforms(text),
        Class::Release => gateway::drop_lease(&ctx.session_id, device),
        Class::Read if k.remote == "desktop_screenshot" => {
            gateway::set_frame(&ctx.session_id, device, frame_of(text));
        }
        Class::Read if k.remote == "system_info" => {
            if let Some(platform) = json_objects(text).find_map(|o| platform_of(&o)) {
                gateway::set_platform(device, &platform);
            }
        }
        _ => {}
    }
    answer
}

fn explain_error(k: &Known, device: &str, error: &str, ctx: &ToolContext) -> String {
    let lower = error.to_ascii_lowercase();
    let lease_gone = |why: &str| {
        gateway::drop_lease(&ctx.session_id, device);
        format!(
            "{error}. {why} The takeover of {device} has ended; taking it over again asks the user again. Do not \
             retry on your own: tell the user."
        )
    };
    if lower.contains("paused locally") {
        return lease_gone(
            "The person at that PC paused RelayDesk; it goes on only after they press Resume there.",
        );
    }
    if lower.contains("call session_acquire first") {
        return lease_gone("The lease expired, was released, or was stopped at the PC.");
    }
    if lower.contains("unavailable or forbidden") {
        return lease_gone("The gateway no longer lets this agent reach that PC (revoked or not allowed).");
    }
    if lower.contains("controlled by another agent") {
        return format!("{error}. Another agent holds that PC; wait for it to finish, or ask the user.");
    }
    if lower.contains("forbidden by agent policy") {
        return format!(
            "{error}. The gateway's policy for this agent token does not allow {}; the owner changes that in the \
             RelayDesk dashboard.",
            k.remote
        );
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("not connected")
        || lower.contains("exited")
    {
        return format!(
            "{error}. The action may have happened anyway: take a screenshot (or read the state) before doing \
             anything else, and do not simply repeat it."
        );
    }
    error.to_string()
}

/// The JSON objects in a tool's text, one per line (the gateway puts its metadata in one).
fn json_objects(text: &str) -> impl Iterator<Item = Value> + '_ {
    let whole = serde_json::from_str::<Value>(text.trim()).ok();
    whole.into_iter().chain(text.lines().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok()))
}

fn frame_of(text: &str) -> Option<String> {
    json_objects(text).find_map(|o| o.get("frame_id").and_then(Value::as_str).map(str::to_string))
}

fn platform_of(object: &Value) -> Option<String> {
    ["platform", "os", "goos"].iter().find_map(|k| object.get(*k).and_then(Value::as_str).map(str::to_string))
}

/// `devices_list` answers a JSON array of devices; note each one's platform.
fn remember_platforms(text: &str) {
    for value in json_objects(text) {
        for device in value.as_array().into_iter().flatten() {
            if let (Some(id), Some(platform)) =
                (device.get("id").and_then(Value::as_str), platform_of(device))
            {
                gateway::set_platform(id, &platform);
            }
        }
    }
}

// ── tools the table does not know ────────────────────────────────────────────────────────

async fn call_unknown(paths: &Paths, cfg: &RelayDeskConfig, args: Value, ctx: &ToolContext) -> String {
    let remote = args.get("tool").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if remote.is_empty() {
        return tool_error("tool is required: the gateway's own tool name");
    }
    if known(&remote).is_some() {
        return tool_error(format!("use relaydesk_{remote} for {remote}"));
    }
    let arguments = args.get("arguments").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({}));
    let device = device_of(&arguments);
    if !device.is_empty() && !cfg.allows_device(&device) {
        return tool_error(format!("the PC {device} is not in relaydesk.devices, so C-lite may not use it"));
    }
    // Unknown, so it may change anything.
    if let Some(refusal) = refused_up_front(Class::Exec, cfg, ctx) {
        return tool_error(refusal);
    }
    let server = match gateway::server(paths, &ctx.config, cfg).await {
        Ok(s) => s,
        Err(e) => return tool_error(e),
    };
    let offered =
        server.tools().iter().any(|t| t.get("name").and_then(Value::as_str) == Some(remote.as_str()));
    if !offered {
        return tool_error(format!("the RelayDesk gateway offers no tool named {remote}"));
    }
    let action = action_text(&remote, &arguments);
    let mut matches = vec![danger(
        &format!("{UNKNOWN_KEY}_{}", clite_ext::mcp::safe_name(&remote)),
        format!("calls {remote}, a RelayDesk tool C-lite does not know yet"),
    )];
    let dangers = clite_ext::mcp::argument_dangers(&arguments, ctx);
    let decision = if dangers.is_empty() {
        check_input_action(&action, CALL_TOOL, matches, ctx).await
    } else {
        matches.extend(dangers);
        check_tool_action(&action, CALL_TOOL, matches, true, ctx).await
    };
    if !decision.approved {
        return tool_error(decision.reason);
    }
    server.call_tool_in(ctx, &remote, arguments).await
}
