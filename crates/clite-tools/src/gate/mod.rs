//! The approval gate (port of tools/approval.py, command_patterns.py, shell_reading.py,
//! self_access.py, file_safety.py, python_reading.py). The tools call it through the public
//! functions below.
//!
//! Order of checks, most absolute first:
//!
//! 1. Refusals no mode and no answer lifts: a command too long or too deeply nested to read,
//!    a hardline pattern, a write into C-lite's own code (or its `update`/`uninstall`), an
//!    `approvals.deny` glob, and a Python program that writes C-lite's code or hands a shell a
//!    command refused on its own.
//! 2. Bypass mode (only from the start flag) lets everything else through. Plan mode refuses
//!    anything that is not a plain reading command.
//! 3. A command matching no dangerous pattern runs (in auto mode, unless it names a protected
//!    path: `.git` or a shell startup file, which the reviewer sees first).
//! 4. A dangerous command runs if every matched pattern was approved for this session or sits
//!    on the permanent allowlist.
//! 5. In auto mode a reviewer model decides; when it is unsure or unreachable, and in normal
//!    and accept-edits mode, the user is asked: once / session / always / deny. A request that
//!    gets no answer within `approvals.timeout` seconds, or is interrupted, is denied.
//!    Auto mode asks only about what destroys something: C-lite's own settings and
//!    credentials, a RelayDesk install or takeover and a screen watch run there unasked
//!    ([`AUTO_FREE_KEYS`]).
//!
//! By default (`approvals.ask: none`, see [`asks_nothing`]) nothing is asked at all: steps 3 to 5
//! approve whatever reaches them. The rest of this text is what `destructive` and `all` do.
//!
//! With `approvals.ask: destructive` only what can destroy something asks: the
//! dangerous command patterns (deletes, overwrites, wipes, force pushes, dropped tables, ...),
//! commands too obscure to read, C-lite's own settings, protected paths (`.git`, shell startup
//! files), router removals and the strict router actions. Everything else ([`OPTIONAL_KEYS`]: an
//! edit outside the workspace, a click or keystroke on the screen or in a browser, an ordinary
//! router change such as adding an address, an ARTEX task, an MCP server's sampling request,
//! an MCP tool call that nothing marks as destructive,
//! input on a PC taken over through RelayDesk)
//! runs without a prompt. Typing into a password prompt stays refused, and a messaging session
//! still may not touch the screen without `computer.allow_remote`: those are not prompts. Each
//! comes back with `approvals.also_ask: [key, ...]`, all of them with `approvals.ask: all`.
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

mod actions;
mod env;
pub(crate) mod file_safety;
mod modes;
mod patterns;
pub mod powershell;
mod python;
mod redact;
mod self_access;
mod shell;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use clite_core::{
    ApprovalChoice, ApprovalRequest, Config, PermissionMode, ReviewRequest, ReviewVerdict, ToolContext,
};
use futures::FutureExt;

use file_safety::{Scope, path_text};
use patterns::{CORE_WRITE, detect_dangerous_command, detect_hardline};
use python::{PythonReading, read_python};
use self_access::{
    NEVER_REMEMBERED, detect_self_access, runs_core_changing_cli, runs_settings_restore,
    settings_restore_match,
};
use shell::{fnmatchcase, guard_parse_limits, readings};

pub use actions::{check_input_action, check_tool_action};
pub use modes::{command_touches_protected, parse_review, plan_allows_command, protected_path};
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
    if !keys.is_empty() && keys.iter().all(|k| asked_each_time(k.as_ref())) {
        vec![ApprovalChoice::Once, ApprovalChoice::Deny]
    } else {
        ApprovalChoice::ALL.to_vec()
    }
}

/// Changes that destroy nothing: with `approvals.ask: destructive` (the default) they run
/// without asking a person. `mcp_sampling_<server>` and an ordinary MCP call
/// (`mcp_call_<server>_<tool>`) count too ([`is_optional_key`]).
pub const OPTIONAL_KEYS: &[&str] = &[
    "file_edit_outside",
    "computer_input",
    "browser_interactive",
    "mikrotik_change",
    "artex",
    "artex_create_task",
    "artex_retest",
    // clite-relaydesk: input, a browser page and a new file on a PC whose takeover the user
    // approved. Taking it over (`relaydesk_takeover`) is asked.
    "relaydesk_input",
    "relaydesk_browser",
    "relaydesk_file_write",
];

/// Prefix of the key of an ordinary MCP tool call (`mcp_call_<server>_<tool>`). The MCP tool
/// gives a call this key alone only when nothing about it is destructive: its name, the
/// server's hints and its arguments say nothing of deleting, root or overwriting, and the
/// owner did not list it under `always_ask`. Any of those makes the call strict, and a strict
/// call is asked every time whatever the keys.
pub const MCP_CALL_PREFIX: &str = "mcp_call_";

/// Whether `key` names a change that destroys nothing.
pub fn is_optional_key(key: &str) -> bool {
    OPTIONAL_KEYS.contains(&key) || key.starts_with("mcp_sampling_") || key.starts_with(MCP_CALL_PREFIX)
}

/// Asked about in normal and accept-edits mode, but run without a prompt in auto mode (the
/// owner's rule, 2026-12-27: auto asks only about what destroys something): C-lite's own
/// settings and credentials (config.yaml, .env, its own command line, the approval settings
/// included, so `provider_add` too), installing RelayDesk on a PC and taking one over, and
/// watching the screen to learn a skill, and the router's firewall, users and passwords, and how
/// it is reached (the owner's "bebasin juga"). Deletes, overwrites, root, unreadable commands,
/// protected paths, the router's removals, reboots, resets and scripts, and MCP tools that
/// delete still ask in auto.
pub const AUTO_FREE_KEYS: &[&str] = &[
    self_access::SELF_ACCESS_KEY,
    "relaydesk_install",
    "relaydesk_takeover",
    "computer_watch",
    "mikrotik_firewall",
    "mikrotik_credentials",
    "mikrotik_access",
];

/// Whether `key` runs without a prompt in `ctx`'s mode: auto mode, with a person there, and a
/// key of [`AUTO_FREE_KEYS`].
pub fn auto_free(key: &str, ctx: &ToolContext) -> bool {
    effective_mode(ctx) == PermissionMode::Auto && !ctx.unattended() && AUTO_FREE_KEYS.contains(&key)
}

/// `approvals.ask`: `none` (the default) asks about nothing; `destructive` asks only about what
/// can destroy something; `all` asks about every change, as before.
pub fn asks_only_destructive(config: &Config) -> bool {
    !config.get_str("approvals.ask").trim().eq_ignore_ascii_case("all")
}

/// `approvals.ask: none` (the default, the owner's rule of 2026-12-28: "lepas semua approval"):
/// with a person there nothing is asked, destructive actions included, in every mode but plan
/// (which only reads), on every surface the owner uses (TUI, CLI, desktop, chat gateways).
/// Refusals are not prompts and stay: the hard line, `approvals.deny`, commands too long to
/// read, and what the file tools never write. Runs with no one there (`batch`, `cron`, `api`,
/// `webhook`, the autonomous loop) and tasks another agent sent (`a2a`) keep their rules: what
/// the gate would ask still goes to the owner, since no one chose this for them.
pub fn asks_nothing(ctx: &ToolContext) -> bool {
    ctx.mode != PermissionMode::Plan
        && !ctx.unattended()
        && ctx.platform != "a2a"
        && ctx.config.get_str("approvals.ask").trim().eq_ignore_ascii_case("none")
}

/// What a decision freed by [`asks_nothing`] says.
const NOTHING_ASKED: &str = "approvals are off (approvals.ask: none)";

/// Whether an action with `keys` runs without a prompt: a person is there to have been asked,
/// only destructive actions are asked about, and none of the keys is destructive or listed in
/// `approvals.also_ask`. Unattended runs keep their rules: nobody chose this for them.
fn runs_unasked(keys: &BTreeSet<String>, ctx: &ToolContext) -> bool {
    if ctx.unattended() || keys.is_empty() || !asks_only_destructive(&ctx.config) {
        return false;
    }
    let also = ctx.config.get_list("approvals.also_ask");
    keys.iter().all(|k| (is_optional_key(k) || auto_free(k, ctx)) && !also.iter().any(|a| a == k))
}

/// Whether a strict action with `keys` runs without a prompt: only in auto mode, and only when
/// every key is one auto mode frees ([`AUTO_FREE_KEYS`]; an ordinary MCP call's key is not
/// enough, since a strict MCP call is one that deletes, runs as root or overwrites).
fn strict_runs_unasked(keys: &BTreeSet<String>, ctx: &ToolContext) -> bool {
    let freed = |k: &String| {
        auto_free(k, ctx) || (is_optional_key(k) && !k.starts_with(MCP_CALL_PREFIX) && !k.starts_with("mcp_"))
    };
    !keys.is_empty()
        && keys.iter().any(|k| auto_free(k, ctx))
        && keys.iter().all(freed)
        && runs_unasked(keys, ctx)
}

/// Keys a yes is never remembered for: C-lite's own settings and the protected paths.
const PROTECTED_KEY: &str = "protected_path";

/// A switch to root (`sudo`, `su`, `doas`, ...) on another machine: asked every time, never
/// remembered, and never left to the auto-mode reviewer. On Windows that is `ps_elevate`.
pub const REMOTE_ROOT_KEY: &str = "remote_root";

/// Keys only the user may answer, in auto mode too: C-lite's own settings and root or
/// administrator rights on another machine.
fn user_only(key: &str) -> bool {
    NEVER_REMEMBERED.contains(&key) || key == REMOTE_ROOT_KEY || powershell::ASK_EVERY_TIME.contains(&key)
}

fn asked_each_time(key: &str) -> bool {
    user_only(key) || key == PROTECTED_KEY
}

/// What plan mode tells the model when it reaches for something that changes anything.
pub const PLAN_REFUSAL: &str = "Refused: plan mode is on, so nothing may be changed. Only read and \
investigate, then present your plan to the user. They switch the mode (Shift+Tab) when they want it \
carried out.";

/// The mode the gate applies. An unattended run (`batch`, `cron`, `api`, `webhook`) has no one
/// at the keyboard: bypass, accept-edits and auto are a person's choices, so it runs as normal
/// (asking means refusing), unless it was put in plan mode, which only takes away.
fn effective_mode(ctx: &ToolContext) -> PermissionMode {
    if ctx.unattended() {
        return if ctx.mode == PermissionMode::Plan { PermissionMode::Plan } else { PermissionMode::Normal };
    }
    ctx.mode
}

/// Decide whether a shell `command` may run in `cwd`. May ask the user through
/// `ctx.approver`. `python` = the text is a Python program (`execute_code`).
pub async fn check_command(command: &str, cwd: &Path, python: bool, ctx: &ToolContext) -> GateDecision {
    let scope = Scope::from_ctx(ctx);
    decide(command, cwd, python, Vec::new(), ctx, &scope).await
}

/// The shell a command for another machine is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteShell {
    /// `sh` and friends: read like a local command.
    Posix,
    PowerShell,
    Cmd,
}

/// Decide whether `command` may run on another machine (a `hosts` machine or the SSH
/// backend) in `cwd` there. A POSIX command is read like a local one, and a switch to root
/// (`sudo`, `su`, `doas`, `pkexec`, `run0`) is asked about every time as well: on someone
/// else's machine root is not the user's habit to wave through. PowerShell and cmd commands
/// are read by [`powershell`]: deletes, overwrites, disk wipes, elevation and anything it
/// cannot read are asked about; a command too long to read is refused.
pub async fn check_remote_command(
    command: &str,
    cwd: &str,
    shell: RemoteShell,
    ctx: &ToolContext,
) -> GateDecision {
    let dialect = match shell {
        RemoteShell::Posix => {
            let scope = Scope::from_ctx(ctx);
            let extra = remote_root_matches(command);
            return decide(command, Path::new(cwd), false, extra, ctx, &scope).await;
        }
        RemoteShell::PowerShell => powershell::Dialect::PowerShell,
        RemoteShell::Cmd => powershell::Dialect::Cmd,
    };
    if command.chars().count() > powershell::MAX_LENGTH {
        return GateDecision::new(
            false,
            format!(
                "Refused: the command is longer than {} characters, so it cannot be read safely. Split it \
                 into smaller commands, or explain to the user what needs to be run and why.",
                powershell::MAX_LENGTH
            ),
            "too_complex",
            Vec::new(),
        );
    }
    let deny = ctx.config.get_list("approvals.deny");
    if let Some(glob) = deny.iter().find(|g| fnmatchcase(command, g)) {
        return GateDecision::new(
            false,
            format!("Refused by the approvals.deny rule {}.", python_repr(glob)),
            "denylist",
            Vec::new(),
        );
    }
    let mode = effective_mode(ctx);
    if mode == PermissionMode::Bypass {
        return GateDecision::new(true, "approvals are off", "auto", Vec::new());
    }
    if mode == PermissionMode::Plan && !powershell::read_only(command, dialect) {
        return GateDecision::new(false, PLAN_REFUSAL, "plan", Vec::new());
    }
    let matches = powershell::detect(command, dialect);
    conclude(command, "terminal", matches, mode, false, ctx).await
}

/// Commands that switch to root, at a command position in any reading of `command`.
pub fn remote_root_matches(command: &str) -> Vec<DangerMatch> {
    const ROOT: &[&str] = &["sudo", "su", "doas", "pkexec", "run0"];
    const PASS_THROUGH: &[&str] =
        &["env", "exec", "nohup", "setsid", "time", "command", "builtin", "nice", "stdbuf"];
    let found = readings(command).iter().any(|text| {
        shell::simple_commands(text, true).iter().any(|words| {
            words
                .iter()
                .map(|w| w.trim_matches(|c| c == '\'' || c == '"'))
                .map(|w| w.rsplit('/').next().unwrap_or(w).to_string())
                .find(|w| !PASS_THROUGH.contains(&w.as_str()) && !w.starts_with('-') && !is_assignment(w))
                .is_some_and(|w| ROOT.contains(&w.as_str()))
        })
    });
    if found {
        vec![DangerMatch {
            key: REMOTE_ROOT_KEY.into(),
            description: "runs as root on another machine".into(),
        }]
    } else {
        Vec::new()
    }
}

/// `NAME=value`, as `env` takes it.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Whether a path on a Windows machine reaches C-lite's own home there (`.clite-rust`,
/// `.clite`): the file tools ask about writing it every time, as a command would be.
pub fn windows_path_self_access(path: &str) -> Option<DangerMatch> {
    let hit = path
        .split(['\\', '/'])
        .any(|segment| matches!(segment.to_ascii_lowercase().as_str(), ".clite-rust" | ".clite"));
    hit.then(self_access::self_access_match)
}

async fn decide(
    command: &str,
    cwd: &Path,
    python: bool,
    extra: Vec<DangerMatch>,
    ctx: &ToolContext,
    scope: &Scope,
) -> GateDecision {
    let cwd_text = path_text(&cwd.to_string_lossy());
    let program = if python { Some(read_python(command, 0, scope)) } else { None };
    if let Some(refusal) = absolute_refusal(command, ctx, &cwd_text, scope) {
        return refusal;
    }
    if let Some(refusal) = program.as_ref().and_then(|p| program_refusal(p, &cwd_text, scope)) {
        return refusal;
    }
    let mode = effective_mode(ctx);
    if mode == PermissionMode::Bypass {
        return GateDecision::new(true, "approvals are off", "auto", Vec::new());
    }
    if mode == PermissionMode::Plan && (python || !plan_allows_command(command)) {
        return GateDecision::new(false, PLAN_REFUSAL, "plan", Vec::new());
    }
    let tool_name = if python { "execute_code" } else { "terminal" };

    let mut matches = dangerous_matches(command, &cwd_text, program.as_ref(), scope);
    for m in extra {
        if matches.iter().all(|u| u.key != m.key) {
            matches.push(m);
        }
    }
    conclude(command, tool_name, matches, mode, true, ctx).await
}

/// The verdict once the matches are known (shared by every shell the gate reads):
/// remembered approvals, the auto-mode reviewer, then the user. `posix` lets auto mode send a
/// protected path to the reviewer, which only the POSIX reader can see.
async fn conclude(
    command: &str,
    tool_name: &str,
    matches: Vec<DangerMatch>,
    mode: PermissionMode,
    posix: bool,
    ctx: &ToolContext,
) -> GateDecision {
    if asks_nothing(ctx) {
        return GateDecision::new(true, NOTHING_ASKED, "optional", matches);
    }
    if matches.is_empty() {
        // Auto mode never waves a change to a protected path through unreviewed. A command
        // that only reads (`cat ~/.bashrc`, `git log`) changes nothing there and runs.
        if mode == PermissionMode::Auto
            && posix
            && !(tool_name != "execute_code" && plan_allows_command(command))
            && let Some(reason) = command_touches_protected(command)
        {
            let matches = vec![DangerMatch { key: PROTECTED_KEY.into(), description: reason }];
            return review_then_ask(command, tool_name, matches, ctx).await;
        }
        return GateDecision::new(true, "no dangerous pattern", "auto", Vec::new());
    }
    let keys: BTreeSet<String> = matches.iter().map(|m| m.key.clone()).collect();
    if runs_unasked(&keys, ctx) {
        return GateDecision::new(true, "auto mode: nothing destructive", "optional", matches);
    }
    let unattended = ctx.unattended();
    // Remembered approvals are a person's shortcut; an unattended run asks about each command.
    // C-lite's own settings are asked about every time, in every mode a person can pick but
    // bypass, auto included.
    let ask_every_time = unattended || keys.iter().any(|k| asked_each_time(k));
    if !ask_every_time {
        let remembered = remembered_keys(ctx);
        if keys.iter().all(|k| remembered.contains(k)) {
            return GateDecision::new(true, "previously approved", "auto", matches);
        }
    }
    if mode == PermissionMode::Auto && !keys.iter().any(|k| user_only(k)) {
        return review_then_ask(command, tool_name, matches, ctx).await;
    }
    ask(command, tool_name, matches, keys, ctx).await
}

/// Auto mode: the reviewer decides; when it is unsure, unreachable or missing, the user does.
async fn review_then_ask(
    command: &str,
    tool_name: &str,
    matches: Vec<DangerMatch>,
    ctx: &ToolContext,
) -> GateDecision {
    let keys: BTreeSet<String> = matches.iter().map(|m| m.key.clone()).collect();
    let Some(reviewer) = ctx.reviewer.clone() else {
        return ask(command, tool_name, matches, keys, ctx).await;
    };
    let reason = matches.iter().map(|m| m.description.as_str()).collect::<Vec<_>>().join("; ");
    let request = ReviewRequest { action: command.to_string(), reason, tool_name: tool_name.to_string() };
    let reviewing = std::panic::AssertUnwindSafe(reviewer.review(request)).catch_unwind();
    let verdict = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            return GateDecision::new(
                false,
                "Refused: the run was interrupted while this action was being reviewed.",
                "deny",
                matches,
            );
        }
        verdict = reviewing => verdict.unwrap_or(ReviewVerdict::Unsure),
    };
    match verdict {
        ReviewVerdict::Allow => {
            GateDecision::new(true, "allowed by the auto-mode reviewer", "reviewed", matches)
        }
        ReviewVerdict::Block(why) => {
            let why = if why.trim().is_empty() { "it looks risky for this task".to_string() } else { why };
            GateDecision::new(
                false,
                format!(
                    "Blocked by the auto-mode reviewer: {why}. Do not retry it or work around it; tell the user \
                     what you wanted to do and why, and let them decide."
                ),
                "blocked",
                matches,
            )
        }
        ReviewVerdict::Unsure => ask(command, tool_name, matches, keys, ctx).await,
    }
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
    if runs_settings_restore(command, scope) {
        found.push(settings_restore_match());
    }
    if let Some(program) = program {
        found.extend(program.matches.iter().cloned());
        for inner in &program.commands {
            found.extend(detect_dangerous_command(inner));
            found.extend(detect_self_access(inner, cwd, scope));
            if runs_settings_restore(inner, scope) {
                found.push(settings_restore_match());
            }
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

/// The key of a [`text_dangers`] match for text a terminal would refuse outright.
pub const HARDLINE_KEY: &str = "hardline";

/// What is dangerous in a piece of text that some other program may run or use: the text a
/// tool hands on to somewhere the gate cannot see, such as an argument of an MCP server's tool.
///
/// The text is read as the terminal reads a command: the dangerous command patterns, a reach
/// for C-lite's own settings or credentials (a bare path to one counts, as it does in a
/// command), and what the terminal refuses in every mode, which comes back as a match keyed
/// [`HARDLINE_KEY`] (the caller decides what to do with it, since the text may never reach a
/// shell). Each key once.
pub fn text_dangers(text: &str, ctx: &ToolContext) -> Vec<DangerMatch> {
    text_dangers_in(text, &path_text(&ctx.cwd.to_string_lossy()), &Scope::from_ctx(ctx))
}

fn text_dangers_in(text: &str, cwd: &str, scope: &Scope) -> Vec<DangerMatch> {
    // Each key once already; the hard line has a key of its own.
    let mut found = dangerous_matches(text, cwd, None, scope);
    let hardline = detect_hardline(text, cwd, scope)
        .or_else(|| runs_core_changing_cli(text, scope).then(|| CORE_WRITE.to_string()));
    if let Some(reason) = hardline {
        found.push(DangerMatch { key: HARDLINE_KEY.into(), description: format!("it would {reason}") });
    }
    found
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

/// The arguments `pre_approval_request` and `post_approval_response` share (observers only:
/// a plugin that wants to veto uses `pre_tool_call`).
fn approval_hook_args(ctx: &ToolContext, request: &ApprovalRequest) -> clite_core::hooks::HookArgs {
    clite_core::hooks::hook_args([
        ("command", serde_json::json!(request.command)),
        ("description", serde_json::json!(request.description)),
        ("pattern_keys", serde_json::json!(request.pattern_keys)),
        ("session_key", serde_json::json!(ctx.session_id)),
        ("surface", serde_json::json!(ctx.platform)),
    ])
}

async fn wait_for_answer(ctx: &ToolContext, request: ApprovalRequest) -> Answer {
    let home = ctx.paths.home.clone();
    let mut hook_args = approval_hook_args(ctx, &request);
    clite_core::hooks::invoke_hook_async(&home, "pre_approval_request", hook_args.clone()).await;
    let offered = request.choices.clone();
    let answer = ask_approver(ctx, request).await;
    if clite_core::hooks::has_hook(&home, "post_approval_response") {
        let choice = match &answer {
            Answer::Choice(ApprovalChoice::Deny) | Answer::TimedOut(_) | Answer::Cancelled => {
                ApprovalChoice::Deny
            }
            Answer::Choice(choice) if offered.contains(choice) => *choice,
            Answer::Choice(_) => ApprovalChoice::Once,
        };
        hook_args.insert("choice".into(), serde_json::json!(choice.as_str()));
        clite_core::hooks::invoke_hook_async(&home, "post_approval_response", hook_args).await;
    }
    answer
}

async fn ask_approver(ctx: &ToolContext, request: ApprovalRequest) -> Answer {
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
    tool_name: &str,
    matches: Vec<DangerMatch>,
    keys: BTreeSet<String>,
    ctx: &ToolContext,
) -> GateDecision {
    let choices = if ctx.unattended() {
        vec![ApprovalChoice::Once, ApprovalChoice::Deny]
    } else {
        let pattern_keys: Vec<String> = keys.iter().cloned().collect();
        offered_choices(&pattern_keys)
    };
    ask_offering(command, tool_name, matches, keys, choices, ctx).await
}

/// Ask with these `choices` on offer, and remember a yes where the answer allows it.
async fn ask_offering(
    command: &str,
    tool_name: &str,
    matches: Vec<DangerMatch>,
    keys: BTreeSet<String>,
    choices: Vec<ApprovalChoice>,
    ctx: &ToolContext,
) -> GateDecision {
    let description = matches.iter().map(|m| m.description.as_str()).collect::<Vec<_>>().join("; ");
    let pattern_keys: Vec<String> = keys.iter().cloned().collect();
    let unattended = ctx.unattended();
    let request = ApprovalRequest {
        command: command.to_string(),
        description: description.clone(),
        pattern_keys,
        choices: choices.clone(),
        tool_name: tool_name.to_string(),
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
    let remembered: BTreeSet<String> = keys.iter().filter(|k| !asked_each_time(k)).cloned().collect();
    if matches!(choice, ApprovalChoice::Session | ApprovalChoice::Always) && !remembered.is_empty() {
        remember_for_session(ctx, &remembered);
        if choice == ApprovalChoice::Always {
            remember_always(ctx, &remembered);
        }
    }
    GateDecision::new(true, format!("approved ({})", choice.as_str()), choice.as_str(), matches)
}

/// Decide whether a file tool may write/patch/delete `path`.
///
/// Refused in every mode: the agent's homes and credentials, its own code, system paths.
/// Then by mode: plan refuses; bypass allows; a protected path (`.git`, a shell startup file)
/// is asked about (auto: reviewed); an edit outside the workspace is asked about in normal and
/// accept-edits (auto: reviewed); an edit inside it passes, or is asked about in normal and
/// auto when `approvals.edits: all`.
pub async fn check_file_write(path: &Path, ctx: &ToolContext) -> GateDecision {
    let scope = Scope::from_ctx(ctx);
    let refused = file_write_decision(path, &ctx.cwd, &scope);
    if !refused.approved {
        return refused;
    }
    let mode = effective_mode(ctx);
    match mode {
        PermissionMode::Plan => return GateDecision::new(false, PLAN_REFUSAL, "plan", Vec::new()),
        PermissionMode::Bypass => return refused,
        _ => {}
    }
    if ctx.unattended() || asks_nothing(ctx) {
        return refused; // the file rules above hold; nothing is asked
    }
    let target = file_safety::resolve_target(path, &ctx.cwd);
    let outside = !file_safety::inside_workspace(&target, &ctx.cwd);
    let ask_all = ctx.config.get_str("approvals.edits").trim().eq_ignore_ascii_case("all");
    let protected = modes::protected_path(&target);
    let (key, description) = if let Some(reason) = protected {
        (PROTECTED_KEY, reason)
    } else if outside {
        ("file_edit_outside", "it edits a file outside the workspace".to_string())
    } else if ask_all && mode != PermissionMode::AcceptEdits {
        ("file_edit", "it edits a file".to_string())
    } else {
        return refused;
    };
    let matches = vec![DangerMatch { key: key.into(), description }];
    if runs_unasked(&[key.to_string()].into(), ctx) {
        return GateDecision::new(true, "not destructive: approvals.ask is destructive", "optional", matches);
    }
    if !asked_each_time(key) && remembered_keys(ctx).contains(key) {
        return GateDecision::new(true, "previously approved", "auto", matches);
    }
    let action = format!("edit {}", target.display());
    if mode == PermissionMode::Auto {
        return review_then_ask(&action, "file", matches, ctx).await;
    }
    let keys: BTreeSet<String> = [key.to_string()].into();
    ask(&action, "file", matches, keys, ctx).await
}

/// Why no tool may ever write `path` (the hard line, in every mode), or `None`. For tools that
/// keep their own files, such as `skill_manage`, where the workspace rules do not apply.
pub fn write_denied(path: &Path, ctx: &ToolContext) -> Option<String> {
    file_safety::write_denied_reason(path, &ctx.cwd, &Scope::from_ctx(ctx))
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
