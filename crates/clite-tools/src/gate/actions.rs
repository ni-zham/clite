//! Actions a tool classified itself, with no shell text for the gate to read: the router
//! commands of the `mikrotik` tool, and input to the screen from the `computer` tool
//! ([`check_input_action`]).
//!
//! The tool says what the action is (`matches`, empty for a plain read) and whether it is
//! strict. The gate then applies the modes as it does to a terminal command:
//!
//! - bypass lets everything through; a read with no match runs in every mode;
//! - plan refuses anything that matched;
//! - a remembered yes (session or `command_allowlist`) lets a non-strict action through;
//! - auto hands a non-strict action to the reviewer, which may allow it;
//! - everything else asks the user.
//!
//! A strict action (a router's users and passwords, firewall, reboot, reset, upgrade, scripts)
//! is never remembered and never decided by the reviewer: the user is asked every time, with
//! only once / deny on offer, in auto mode too, unless every key is one auto mode frees
//! ([`super::AUTO_FREE_KEYS`]: C-lite's own settings, a RelayDesk install or takeover, a screen
//! watch).

use std::collections::BTreeSet;

use clite_core::{ApprovalChoice, ApprovalRequest, PermissionMode, ToolContext};

use super::{
    Answer, DangerMatch, GateDecision, NOTHING_ASKED, PLAN_REFUSAL, ask, ask_offering, asks_nothing,
    effective_mode, remembered_keys, review_then_ask, runs_unasked, strict_runs_unasked, wait_for_answer,
};

/// Decide whether a classified tool action may run. `action` is what the approval card shows.
pub async fn check_tool_action(
    action: &str,
    tool_name: &str,
    matches: Vec<DangerMatch>,
    strict: bool,
    ctx: &ToolContext,
) -> GateDecision {
    let mode = effective_mode(ctx);
    if mode == PermissionMode::Bypass {
        return GateDecision::new(true, "approvals are off", "auto", matches);
    }
    if matches.is_empty() {
        return GateDecision::new(true, "read only", "auto", Vec::new());
    }
    if mode == PermissionMode::Plan {
        return GateDecision::new(false, PLAN_REFUSAL, "plan", matches);
    }
    if asks_nothing(ctx) {
        return GateDecision::new(true, NOTHING_ASKED, "optional", matches);
    }
    let keys: BTreeSet<String> = matches.iter().map(|m| m.key.clone()).collect();
    if strict {
        if strict_runs_unasked(&keys, ctx) {
            return GateDecision::new(true, "auto mode: nothing destructive", "optional", matches);
        }
        return ask_each_time(action, tool_name, matches, keys, ctx).await;
    }
    if runs_unasked(&keys, ctx) {
        return GateDecision::new(true, "not destructive: approvals.ask is destructive", "optional", matches);
    }
    if !ctx.unattended() {
        let remembered = remembered_keys(ctx);
        if keys.iter().all(|k| remembered.contains(k)) {
            return GateDecision::new(true, "previously approved", "auto", matches);
        }
    }
    if mode == PermissionMode::Auto {
        return review_then_ask(action, tool_name, matches, ctx).await;
    }
    ask(action, tool_name, matches, keys, ctx).await
}

/// Decide whether input to the screen (a click, typed text, a key, a scroll) may happen.
///
/// Like [`check_tool_action`] for a non-strict action, with one difference: auto mode never
/// hands it to the reviewer. A click lands wherever the screen happens to be, which no reviewer
/// can see, so the user is asked, in auto mode as in normal mode. The prompt offers once /
/// session / deny: a yes for the session covers later input in this session, and "always" is
/// not offered (an owner who wants that lists the key in `command_allowlist` by hand).
pub async fn check_input_action(
    action: &str,
    tool_name: &str,
    matches: Vec<DangerMatch>,
    ctx: &ToolContext,
) -> GateDecision {
    let mode = effective_mode(ctx);
    if mode == PermissionMode::Bypass {
        return GateDecision::new(true, "approvals are off", "auto", matches);
    }
    if matches.is_empty() {
        return GateDecision::new(true, "read only", "auto", Vec::new());
    }
    if mode == PermissionMode::Plan {
        return GateDecision::new(false, PLAN_REFUSAL, "plan", matches);
    }
    if asks_nothing(ctx) {
        return GateDecision::new(true, NOTHING_ASKED, "optional", matches);
    }
    let keys: BTreeSet<String> = matches.iter().map(|m| m.key.clone()).collect();
    if runs_unasked(&keys, ctx) {
        return GateDecision::new(true, "not destructive: approvals.ask is destructive", "optional", matches);
    }
    if !ctx.unattended() {
        let remembered = remembered_keys(ctx);
        if keys.iter().all(|k| remembered.contains(k)) {
            return GateDecision::new(true, "previously approved", "auto", matches);
        }
    }
    let choices = if ctx.unattended() {
        vec![ApprovalChoice::Once, ApprovalChoice::Deny]
    } else {
        vec![ApprovalChoice::Once, ApprovalChoice::Session, ApprovalChoice::Deny]
    };
    ask_offering(action, tool_name, matches, keys, choices, ctx).await
}

/// Ask once / deny; nothing is remembered.
async fn ask_each_time(
    action: &str,
    tool_name: &str,
    matches: Vec<DangerMatch>,
    keys: BTreeSet<String>,
    ctx: &ToolContext,
) -> GateDecision {
    let description = matches.iter().map(|m| m.description.as_str()).collect::<Vec<_>>().join("; ");
    let request = ApprovalRequest {
        command: action.to_string(),
        description: description.clone(),
        pattern_keys: keys.into_iter().collect(),
        choices: vec![ApprovalChoice::Once, ApprovalChoice::Deny],
        tool_name: tool_name.to_string(),
    };
    match wait_for_answer(ctx, request).await {
        Answer::Choice(ApprovalChoice::Deny) if ctx.unattended() => GateDecision::new(
            false,
            format!(
                "Refused: this action needs approval ({description}) and there is no one to ask. Tell the \
                 user what needs to be done and why."
            ),
            "policy",
            matches,
        ),
        Answer::Choice(ApprovalChoice::Deny) => GateDecision::new(
            false,
            "The user denied this action. Do not retry it; ask what they prefer.",
            "deny",
            matches,
        ),
        // Any yes holds for this action only.
        Answer::Choice(_) => GateDecision::new(true, "approved (once)", "once", matches),
        Answer::TimedOut(seconds) => GateDecision::new(
            false,
            format!(
                "Refused: no answer to the approval request came within {seconds} seconds ({description}). \
                 Do not retry it; tell the user what needs to be done and why."
            ),
            "deny",
            matches,
        ),
        Answer::Cancelled => GateDecision::new(
            false,
            "Refused: the run was interrupted while this action waited for approval.",
            "deny",
            matches,
        ),
    }
}
