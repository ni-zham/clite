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

/// Asks the user. Implemented by each surface (TUI card, CLI prompt, auto-deny for batch).
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice;
    /// Ask the user a free-form clarifying question (the `clarify` tool).
    async fn clarify(&self, question: String, choices: Vec<String>) -> Option<String> {
        let _ = (question, choices);
        None
    }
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
