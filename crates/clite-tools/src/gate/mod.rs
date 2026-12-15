//! The approval gate (port of tools/approval.py, command_patterns.py, shell_reading.py,
//! self_access.py, file_safety.py, python_reading.py). OWNER: gate subagent.
//! Keep these public signatures; the tools subagent calls them.
//!
//! Order of checks, most absolute first:
//!
//! 1. Refusals no mode and no answer lifts: a command too long or too deeply nested to read,
//!    a hardline pattern, a write into C-lite's own code (or its `update`/`uninstall`), an
//!    `approvals.deny` glob, and a Python program that writes C-lite's code or hands a shell a
//!    command refused on its own.
//! 2. `approvals.mode: off` (or `--yolo`) lets everything else through.
//! 3. A command matching no dangerous pattern runs.
//! 4. A dangerous command runs if every matched pattern was approved for this session or sits
//!    on the permanent allowlist.
//! 5. Otherwise the user is asked: once / session / always / deny. A request that gets no
//!    answer within `approvals.timeout` seconds, or is interrupted, is denied.
//!
//! Unattended runs (`batch`, `cron`, `api`, `webhook`) are fixed in code: steps 2 and 4 do not
//! apply, no answer is remembered, and a refusal says there is no one to ask.
//!
//! A command that reaches for the agent's own settings or credentials is never approved from
//! memory and its yes is never remembered: each one is asked about on its own.
//!
//! This gate is a seat belt, not a sandbox. It reads the text of one command, both as written
//! and with the spellings a shell ignores undone. What it cannot read before the run is asked
//! about rather than waved through.

mod env;
mod file_safety;
mod patterns;
mod python;
mod redact;
mod self_access;
mod shell;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use clite_core::{ApprovalChoice, ApprovalRequest, Config, ToolContext};
use futures::FutureExt;

use file_safety::{Scope, path_text};
use patterns::{CORE_WRITE, detect_dangerous_command, detect_hardline};
use python::{PythonReading, read_python};
use self_access::{NEVER_REMEMBERED, detect_self_access, runs_core_changing_cli};
use shell::{fnmatchcase, guard_parse_limits, readings};

pub use redact::{register_credential_value, unregister_credential_value};

/// One dangerous pattern that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DangerMatch {
    /// Stable key ("rm_recursive", "self_access_config", ...) remembered by session/always.
    pub key: String,
    pub description: String,
}

/// The gate's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateDecision {
    pub approved: bool,
    /// Why — for a refusal, the text the model reads.
    pub reason: String,
    /// auto | once | session | always | deny | hardline | denylist | policy | too_complex
    pub choice: String,
    pub matches: Vec<DangerMatch>,
}

impl GateDecision {
    fn new(approved: bool, reason: impl Into<String>, choice: &str, matches: Vec<DangerMatch>) -> Self {
        GateDecision { approved, reason: reason.into(), choice: choice.to_string(), matches }
    }
}

/// The session-state key holding the pattern keys approved for this session (a JSON array).
pub const SESSION_APPROVED_KEY: &str = "gate.session_approved";
const DEFAULT_TIMEOUT_SECONDS: u64 = 300;

/// The answers a prompt offers for a command that matched `keys`: only once/deny when every
/// key is never remembered, since nothing could be kept.
pub fn offered_choices<S: AsRef<str>>(keys: &[S]) -> Vec<ApprovalChoice> {
    if !keys.is_empty() && keys.iter().all(|k| NEVER_REMEMBERED.contains(&k.as_ref())) {
        vec![ApprovalChoice::Once, ApprovalChoice::Deny]
    } else {
        ApprovalChoice::ALL.to_vec()
    }
}

/// The approval mode in force: `off` or `manual` (`smart` counts as manual here).
fn mode(ctx: &ToolContext) -> &'static str {
    if ctx.unattended() {
        return "manual"; // `off` is for a person at the keyboard
    }
    if ctx.approval_mode.trim().eq_ignore_ascii_case("off") {
        return "off";
    }
    match ctx.config.get_str("approvals.mode").trim().to_ascii_lowercase().as_str() {
        "off" | "yolo" | "false" => "off",
        _ => "manual",
    }
}

/// Decide whether a shell `command` may run in `cwd`. May ask the user through
/// `ctx.approver`. `python` = the text is a Python program (`execute_code`).
pub async fn check_command(command: &str, cwd: &Path, python: bool, ctx: &ToolContext) -> GateDecision {
    let scope = Scope::from_ctx(ctx);
    decide(command, cwd, python, ctx, &scope).await
}

async fn decide(command: &str, cwd: &Path, python: bool, ctx: &ToolContext, scope: &Scope) -> GateDecision {
    let cwd_text = path_text(&cwd.to_string_lossy());
    let program = if python { Some(read_python(command, 0, scope)) } else { None };
    if let Some(refusal) = absolute_refusal(command, ctx, &cwd_text, scope) {
        return refusal;
    }
    if let Some(refusal) = program.as_ref().and_then(|p| program_refusal(p, &cwd_text, scope)) {
        return refusal;
    }
    if mode(ctx) == "off" {
        return GateDecision::new(true, "approvals are off", "auto", Vec::new());
    }

    let matches = dangerous_matches(command, &cwd_text, program.as_ref(), scope);
    if matches.is_empty() {
        return GateDecision::new(true, "no dangerous pattern", "auto", Vec::new());
    }
    let keys: BTreeSet<String> = matches.iter().map(|m| m.key.clone()).collect();
    let unattended = ctx.unattended();
    // Remembered approvals are a person's shortcut; an unattended run asks about each command.
    let ask_every_time = unattended || keys.iter().any(|k| NEVER_REMEMBERED.contains(&k.as_str()));
    if !ask_every_time {
        let remembered = remembered_keys(ctx);
        if keys.iter().all(|k| remembered.contains(k)) {
            return GateDecision::new(true, "previously approved", "auto", matches);
        }
    }
    ask(command, python, matches, keys, ctx).await
}

/// Every dangerous pattern `command` matches, each key once.
fn dangerous_matches(
    command: &str,
    cwd: &str,
    program: Option<&PythonReading>,
    scope: &Scope,
) -> Vec<DangerMatch> {
    let mut found = detect_dangerous_command(command);
    found.extend(detect_self_access(command, cwd, scope));
    if let Some(program) = program {
        found.extend(program.matches.iter().cloned());
        for inner in &program.commands {
            found.extend(detect_dangerous_command(inner));
            found.extend(detect_self_access(inner, cwd, scope));
        }
    }
    let mut unique: Vec<DangerMatch> = Vec::new();
    for m in found {
        if unique.iter().all(|u| u.key != m.key) {
            unique.push(m);
        }
    }
    unique
}

/// The refusals no mode and no answer can lift: unreadable, hardline, `approvals.deny`.
fn absolute_refusal(command: &str, ctx: &ToolContext, cwd: &str, scope: &Scope) -> Option<GateDecision> {
    if let Err(too_complex) = guard_parse_limits(command, 0) {
        return Some(GateDecision::new(
            false,
            format!(
                "Refused: {}, so it cannot be read safely. Split it into smaller commands, or explain to \
                 the user what needs to be run and why.",
                too_complex.0
            ),
            "too_complex",
            Vec::new(),
        ));
    }
    let hardline = detect_hardline(command, cwd, scope)
        .or_else(|| runs_core_changing_cli(command, scope).then(|| CORE_WRITE.to_string()));
    if let Some(hardline) = hardline {
        return Some(GateDecision::new(
            false,
            format!("Refused: this command would {hardline}. No setting allows it."),
            "hardline",
            Vec::new(),
        ));
    }
    let deny = ctx.config.get_list("approvals.deny");
    if !deny.is_empty() {
        let texts = readings(command);
        for glob in deny {
            if texts.iter().any(|t| fnmatchcase(t, &glob)) {
                return Some(GateDecision::new(
                    false,
                    format!("Refused by the approvals.deny rule {}.", python_repr(&glob)),
                    "denylist",
                    Vec::new(),
                ));
            }
        }
    }
    None
}

/// A Python program refused in every mode: it writes C-lite's code through its import path, or
/// hands a shell a command that is refused on its own.
fn program_refusal(program: &PythonReading, cwd: &str, scope: &Scope) -> Option<GateDecision> {
    let mut reason = program.writes_core.then(|| CORE_WRITE.to_string());
    for inner in &program.commands {
        if reason.is_some() {
            break;
        }
        reason = detect_hardline(inner, cwd, scope)
            .or_else(|| runs_core_changing_cli(inner, scope).then(|| CORE_WRITE.to_string()));
    }
    reason.map(|r| {
        GateDecision::new(
            false,
            format!("Refused: this program would {r}. No setting allows it."),
            "hardline",
            Vec::new(),
        )
    })
}

/// `repr(text)` as Python writes a plain string.
fn python_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// The keys approved for this session plus the permanent allowlist (the loaded config and the
/// file on disk, which an "always" during this run may have changed).
fn remembered_keys(ctx: &ToolContext) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = session_approved(ctx);
    keys.extend(ctx.config.get_list("command_allowlist"));
    if let Ok(file) = Config::load(&ctx.paths.config_file()) {
        keys.extend(file.get_list("command_allowlist"));
    }
    keys
}

fn session_approved(ctx: &ToolContext) -> BTreeSet<String> {
    match ctx.session_state.get(SESSION_APPROVED_KEY) {
        Some(serde_json::Value::Array(items)) => {
            items.iter().filter_map(|v| v.as_str().map(String::from)).collect()
        }
        _ => BTreeSet::new(),
    }
}

fn remember_for_session(ctx: &ToolContext, keys: &BTreeSet<String>) {
    ctx.session_state.update(SESSION_APPROVED_KEY, |value| {
        let mut all: BTreeSet<String> = match value {
            serde_json::Value::Array(items) => {
                items.iter().filter_map(|v| v.as_str().map(String::from)).collect()
            }
            _ => BTreeSet::new(),
        };
        all.extend(keys.iter().cloned());
        *value = serde_json::Value::Array(all.into_iter().map(serde_json::Value::String).collect());
    });
}

fn remember_always(ctx: &ToolContext, keys: &BTreeSet<String>) {
    let path = ctx.paths.config_file();
    let result = Config::update_file(&path, |config| {
        let mut all: BTreeSet<String> = config.get_list("command_allowlist").into_iter().collect();
        all.extend(keys.iter().cloned());
        config.set(
            "command_allowlist",
            serde_yaml::Value::Sequence(all.into_iter().map(serde_yaml::Value::String).collect()),
        );
    });
    if let Err(error) = result {
        // The approval still holds for this session.
        tracing::warn!("could not persist command_allowlist to {}: {error}", path.display());
    }
}

/// How waiting for an answer ended.
enum Answer {
    Choice(ApprovalChoice),
    TimedOut(u64),
    Cancelled,
}

async fn wait_for_answer(ctx: &ToolContext, request: ApprovalRequest) -> Answer {
    let seconds = ctx.config.get_u64("approvals.timeout").unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    // A panicking prompt must fail closed.
    let asking = std::panic::AssertUnwindSafe(ctx.approver.approve(request)).catch_unwind();
    let answered = async {
        if seconds == 0 {
            Some(asking.await)
        } else {
            tokio::time::timeout(Duration::from_secs(seconds), asking).await.ok()
        }
    };
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Answer::Cancelled,
        answer = answered => match answer {
            Some(Ok(choice)) => Answer::Choice(choice),
            Some(Err(_)) => Answer::Choice(ApprovalChoice::Deny),
            None => Answer::TimedOut(seconds),
        },
    }
}

/// Ask once / session / always / deny, and remember a yes where the answer allows it.
async fn ask(
    command: &str,
    python: bool,
    matches: Vec<DangerMatch>,
    keys: BTreeSet<String>,
    ctx: &ToolContext,
) -> GateDecision {
    let description = matches.iter().map(|m| m.description.as_str()).collect::<Vec<_>>().join("; ");
    let pattern_keys: Vec<String> = keys.iter().cloned().collect();
    let unattended = ctx.unattended();
    let choices = if unattended {
        vec![ApprovalChoice::Once, ApprovalChoice::Deny]
    } else {
        offered_choices(&pattern_keys)
    };
    let request = ApprovalRequest {
        command: command.to_string(),
        description: description.clone(),
        pattern_keys,
        choices: choices.clone(),
        tool_name: if python { "execute_code" } else { "terminal" }.to_string(),
    };
    let mut choice = match wait_for_answer(ctx, request).await {
        Answer::Choice(choice) => choice,
        Answer::TimedOut(seconds) => {
            return GateDecision::new(
                false,
                format!(
                    "Refused: no answer to the approval request came within {seconds} seconds ({description}). \
                     Do not retry it; tell the user what needs to be run and why."
                ),
                "deny",
                matches,
            );
        }
        Answer::Cancelled => {
            return GateDecision::new(
                false,
                "Refused: the run was interrupted while this command waited for approval.",
                "deny",
                matches,
            );
        }
    };
    if !choices.contains(&choice) {
        // A yes the prompt did not offer to remember holds for this command only.
        choice = if choice == ApprovalChoice::Deny { ApprovalChoice::Deny } else { ApprovalChoice::Once };
    }
    if choice == ApprovalChoice::Deny {
        if unattended {
            return GateDecision::new(
                false,
                format!(
                    "Refused: this command needs approval ({description}) and there is no one to ask. Use a \
                     safer command, or tell the user what needs to be run."
                ),
                "policy",
                matches,
            );
        }
        return GateDecision::new(
            false,
            "The user denied this command. Do not retry it; ask what they prefer.",
            "deny",
            matches,
        );
    }
    let remembered: BTreeSet<String> =
        keys.iter().filter(|k| !NEVER_REMEMBERED.contains(&k.as_str())).cloned().collect();
    if matches!(choice, ApprovalChoice::Session | ApprovalChoice::Always) && !remembered.is_empty() {
        remember_for_session(ctx, &remembered);
        if choice == ApprovalChoice::Always {
            remember_always(ctx, &remembered);
        }
    }
    GateDecision::new(true, format!("approved ({})", choice.as_str()), choice.as_str(), matches)
}

/// Decide whether a file tool may write/patch/delete `path` (protected homes, own source,
/// sensitive system paths). Like C-lite's file tools, a protected path is refused, not asked
/// about, in every mode.
pub async fn check_file_write(path: &Path, ctx: &ToolContext) -> GateDecision {
    let scope = Scope::from_ctx(ctx);
    file_write_decision(path, &ctx.cwd, &scope)
}

fn file_write_decision(path: &Path, cwd: &Path, scope: &Scope) -> GateDecision {
    match file_safety::write_denied_reason(path, cwd, scope) {
        Some(reason) => GateDecision::new(false, reason, "hardline", Vec::new()),
        None => GateDecision::new(true, "", "auto", Vec::new()),
    }
}

/// Whether a file tool may read `path` (secrets such as `.env` in the homes are refused).
pub fn check_file_read(path: &Path, ctx: &ToolContext) -> Result<(), String> {
    let scope = Scope::from_ctx(ctx);
    match file_safety::read_denied_reason(path, &ctx.cwd, &scope) {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// Remove credentials from text before it enters the conversation (port of core/redact.py).
pub fn redact(text: &str) -> String {
    redact::redact(text)
}

/// Environment for a child process: the parent's environment minus every known credential
/// (provider keys, names in the `.env` files) unless listed in `terminal.env_passthrough`.
pub fn scrubbed_env(ctx: &ToolContext) -> Vec<(String, String)> {
    env::scrubbed_env(ctx)
}
