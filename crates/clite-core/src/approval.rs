//! How a tool asks the user before it does something risky (mirrors `tools/approval.py`'s
//! callback side). The gate logic itself lives in `clite-tools::approval`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// The user's answer to an approval card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalChoice {
    Once,
    Session,
    Always,
    Deny,
}

impl ApprovalChoice {
    pub const ALL: [ApprovalChoice; 4] =
        [ApprovalChoice::Once, ApprovalChoice::Session, ApprovalChoice::Always, ApprovalChoice::Deny];

    pub fn as_str(&self) -> &'static str {
        match self {
            ApprovalChoice::Once => "once",
            ApprovalChoice::Session => "session",
            ApprovalChoice::Always => "always",
            ApprovalChoice::Deny => "deny",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "once" | "o" | "y" | "yes" => Some(ApprovalChoice::Once),
            "session" | "s" => Some(ApprovalChoice::Session),
            "always" | "a" => Some(ApprovalChoice::Always),
            "deny" | "d" | "n" | "no" => Some(ApprovalChoice::Deny),
            _ => None,
        }
    }
}

/// What the approval card shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    /// The command (or a description of the file change) that waits.
    pub command: String,
    /// Why it was stopped, in plain words.
    pub description: String,
    /// The danger-pattern keys that matched ("always" remembers these).
    pub pattern_keys: Vec<String>,
    /// The answers this card may offer. Only once/deny when nothing could be remembered.
    pub choices: Vec<ApprovalChoice>,
    /// The tool asking.
    pub tool_name: String,
}

/// One suggested answer to a clarifying question: what the user picks, and an optional line
/// that says what picking it means. The label is the answer the agent reads back.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClarifyChoice {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

impl ClarifyChoice {
    pub fn new(label: impl Into<String>) -> Self {
        ClarifyChoice { label: label.into(), description: String::new() }
    }

    pub fn with_description(label: impl Into<String>, description: impl Into<String>) -> Self {
        ClarifyChoice { label: label.into(), description: description.into() }
    }

    /// Just the labels, for surfaces that show no descriptions.
    pub fn labels(choices: &[ClarifyChoice]) -> Vec<String> {
        choices.iter().map(|c| c.label.clone()).collect()
    }

    /// The choice a reply names: its number (1-based) or its label, ignoring case.
    pub fn pick<'a>(choices: &'a [ClarifyChoice], reply: &str) -> Option<&'a ClarifyChoice> {
        let t = reply.trim();
        if let Some(c) = t.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| choices.get(i)) {
            return Some(c);
        }
        choices.iter().find(|c| c.label.trim().eq_ignore_ascii_case(t))
    }
}

impl From<&str> for ClarifyChoice {
    fn from(label: &str) -> Self {
        ClarifyChoice::new(label)
    }
}

/// Asks the user. Implemented by each surface (TUI card, CLI prompt, auto-deny for batch).
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice;
    /// Ask the user a free-form clarifying question (the `clarify` tool).
    /// The answer is the picked choice's label or the user's own words.
    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        let _ = (question, choices);
        None
    }
}

/// Looks at each tool call of a run before and after it runs: an autonomous task's ledger of
/// outward actions (`clite_cron::effects`) skips what an earlier run of the task already did.
pub trait ToolGate: Send + Sync {
    /// `Some(result)`: the call is not made and the model reads `result` instead.
    fn before(&self, name: &str, args: &serde_json::Value) -> Option<String>;
    /// The call was made and returned `result`.
    fn after(&self, name: &str, args: &serde_json::Value, result: &str);
}

/// Denies everything: for batch/unattended runs where nobody can answer.
pub struct DenyAll;

#[async_trait]
impl Approver for DenyAll {
    async fn approve(&self, _request: ApprovalRequest) -> ApprovalChoice {
        ApprovalChoice::Deny
    }
}

/// Approves everything once (`--yolo`); the gate's hardline refusals still apply.
pub struct ApproveAll;

#[async_trait]
impl Approver for ApproveAll {
    async fn approve(&self, _request: ApprovalRequest) -> ApprovalChoice {
        ApprovalChoice::Once
    }
}

// ── permission modes ─────────────────────────────────────────────────────────────────────

/// How much the agent may do before it asks. Shift+Tab in the TUI cycles
/// normal → accept-edits → plan → auto (→ bypass, only when started with the bypass flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Dangerous commands and edits outside the workspace are asked about.
    #[default]
    Normal,
    /// File edits pass without asking (protected paths still ask); commands as in normal.
    AcceptEdits,
    /// Read only: the agent investigates and proposes a plan; nothing is changed.
    Plan,
    /// A reviewer model decides what normal would ask about. Changes to C-lite's own settings
    /// still ask the user.
    Auto,
    /// Nothing is asked. Only reachable with a start flag; hardline refusals still apply.
    Bypass,
}

impl PermissionMode {
    /// The order Shift+Tab walks through.
    pub const CYCLE: [PermissionMode; 4] =
        [PermissionMode::Normal, PermissionMode::AcceptEdits, PermissionMode::Plan, PermissionMode::Auto];

    pub fn as_str(&self) -> &'static str {
        match self {
            PermissionMode::Normal => "normal",
            PermissionMode::AcceptEdits => "accept-edits",
            PermissionMode::Plan => "plan",
            PermissionMode::Auto => "auto",
            PermissionMode::Bypass => "bypass",
        }
    }

    /// Words for the status bar.
    pub fn label(&self) -> &'static str {
        match self {
            PermissionMode::Normal => "normal",
            PermissionMode::AcceptEdits => "accept edits",
            PermissionMode::Plan => "plan (read only)",
            PermissionMode::Auto => "auto (reviewed)",
            PermissionMode::Bypass => "bypass (nothing asked)",
        }
    }

    /// A mode name from a flag, a setting or `/mode`. The old `approvals.mode` values map on:
    /// `manual` is normal, `smart` is auto. Bypass is never parsed here: it comes only from
    /// the start flag (see [`PermissionMode::from_setting`]).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().replace(['_', ' '], "-").as_str() {
            "normal" | "default" | "manual" | "on" | "ask" => Some(PermissionMode::Normal),
            "accept-edits" | "acceptedits" | "edits" | "accept" => Some(PermissionMode::AcceptEdits),
            "plan" | "read-only" | "readonly" => Some(PermissionMode::Plan),
            "auto" | "smart" | "reviewed" => Some(PermissionMode::Auto),
            _ => None,
        }
    }

    /// The mode `approvals.mode` asks for at start. `off`/`yolo` no longer turn approvals off
    /// (bypass needs the start flag) and fall back to normal, as does anything unknown.
    pub fn from_setting(text: &str) -> Self {
        PermissionMode::parse(text).unwrap_or_default()
    }

    /// The mode after this one. Bypass joins the cycle only when it was allowed at start.
    pub fn next(&self, bypass_allowed: bool) -> Self {
        match self {
            PermissionMode::Normal => PermissionMode::AcceptEdits,
            PermissionMode::AcceptEdits => PermissionMode::Plan,
            PermissionMode::Plan => PermissionMode::Auto,
            PermissionMode::Auto if bypass_allowed => PermissionMode::Bypass,
            PermissionMode::Auto | PermissionMode::Bypass => PermissionMode::Normal,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            PermissionMode::Normal => 0,
            PermissionMode::AcceptEdits => 1,
            PermissionMode::Plan => 2,
            PermissionMode::Auto => 3,
            PermissionMode::Bypass => 4,
        }
    }
    fn from_u8(v: u8) -> Self {
        match v {
            1 => PermissionMode::AcceptEdits,
            2 => PermissionMode::Plan,
            3 => PermissionMode::Auto,
            4 => PermissionMode::Bypass,
            _ => PermissionMode::Normal,
        }
    }
}

/// The live mode of one conversation, shared by the agent, its subagents and the UI.
#[derive(Debug, Default)]
pub struct ModeCell {
    mode: std::sync::atomic::AtomicU8,
    bypass_allowed: bool,
}

impl ModeCell {
    /// `bypass_allowed` is the start flag; without it `Bypass` is never entered.
    pub fn new(mode: PermissionMode, bypass_allowed: bool) -> Self {
        let mode =
            if mode == PermissionMode::Bypass && !bypass_allowed { PermissionMode::Normal } else { mode };
        ModeCell { mode: std::sync::atomic::AtomicU8::new(mode.to_u8()), bypass_allowed }
    }
    pub fn get(&self) -> PermissionMode {
        PermissionMode::from_u8(self.mode.load(std::sync::atomic::Ordering::SeqCst))
    }
    /// Set the mode; `Bypass` without the start flag is refused (returns false).
    pub fn set(&self, mode: PermissionMode) -> bool {
        if mode == PermissionMode::Bypass && !self.bypass_allowed {
            return false;
        }
        self.mode.store(mode.to_u8(), std::sync::atomic::Ordering::SeqCst);
        true
    }
    /// Step to the next mode and return it. Every call steps once, also when two arrive together.
    pub fn cycle(&self) -> PermissionMode {
        use std::sync::atomic::Ordering::SeqCst;
        let next = |mode| PermissionMode::from_u8(mode).next(self.bypass_allowed);
        let mut before = self.mode.load(SeqCst);
        loop {
            let after = next(before);
            match self.mode.compare_exchange_weak(before, after.to_u8(), SeqCst, SeqCst) {
                Ok(_) => return after,
                Err(current) => before = current,
            }
        }
    }
    pub fn bypass_allowed(&self) -> bool {
        self.bypass_allowed
    }
}

// ── reviewer (auto mode) ─────────────────────────────────────────────────────────────────

/// What auto mode shows the reviewer model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRequest {
    /// The command, or a description of the file change.
    pub action: String,
    /// Why it was flagged.
    pub reason: String,
    pub tool_name: String,
}

/// The reviewer's answer. Anything but a clear allow or block is `Unsure`, which asks the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewVerdict {
    Allow,
    Block(String),
    Unsure,
}

/// Decides, in auto mode, what normal mode would ask the user about. Implemented in
/// `clite-agent` with a (cheap) side model.
#[async_trait]
pub trait ActionReviewer: Send + Sync {
    async fn review(&self, request: ReviewRequest) -> ReviewVerdict;
}

#[cfg(test)]
mod mode_tests {
    use super::*;

    #[test]
    fn cycle_skips_bypass_without_the_flag() {
        let cell = ModeCell::new(PermissionMode::Normal, false);
        let seen: Vec<_> = (0..5).map(|_| cell.cycle()).collect();
        assert_eq!(
            seen,
            [
                PermissionMode::AcceptEdits,
                PermissionMode::Plan,
                PermissionMode::Auto,
                PermissionMode::Normal,
                PermissionMode::AcceptEdits
            ]
        );
        assert!(!cell.set(PermissionMode::Bypass));
        assert_eq!(cell.get(), PermissionMode::AcceptEdits);
    }

    #[test]
    fn cycle_includes_bypass_with_the_flag() {
        let cell = ModeCell::new(PermissionMode::Auto, true);
        assert_eq!(cell.cycle(), PermissionMode::Bypass);
        assert_eq!(cell.cycle(), PermissionMode::Normal);
    }

    #[test]
    fn settings_map_old_names_and_never_bypass() {
        assert_eq!(PermissionMode::from_setting("manual"), PermissionMode::Normal);
        assert_eq!(PermissionMode::from_setting("smart"), PermissionMode::Auto);
        assert_eq!(PermissionMode::from_setting("accept_edits"), PermissionMode::AcceptEdits);
        assert_eq!(PermissionMode::from_setting("off"), PermissionMode::Normal);
        assert_eq!(PermissionMode::from_setting("yolo"), PermissionMode::Normal);
        assert_eq!(PermissionMode::parse("bypass"), None);
        assert_eq!(ModeCell::new(PermissionMode::Bypass, false).get(), PermissionMode::Normal);
    }
}

#[cfg(test)]
mod clarify_choice_tests {
    use super::ClarifyChoice;

    #[test]
    fn a_reply_picks_by_number_or_label() {
        let choices =
            vec![ClarifyChoice::new("main"), ClarifyChoice::with_description("dev", "the work branch")];
        assert_eq!(ClarifyChoice::pick(&choices, "2").map(|c| c.label.as_str()), Some("dev"));
        assert_eq!(ClarifyChoice::pick(&choices, " MAIN ").map(|c| c.label.as_str()), Some("main"));
        assert_eq!(ClarifyChoice::pick(&choices, "3"), None);
        assert_eq!(ClarifyChoice::pick(&choices, "0"), None);
        assert_eq!(ClarifyChoice::pick(&choices, "staging"), None);
        assert_eq!(ClarifyChoice::labels(&choices), vec!["main".to_string(), "dev".to_string()]);
    }
}
