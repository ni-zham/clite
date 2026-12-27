//! One indirection between the tools and the approval gate (`crate::gate`).
//!
//! Every tool reaches the gate through [`hooks()`], never through `crate::gate` directly, so a
//! unit test can run the tools with a permissive stand-in while the gate is developed or
//! changed. Outside tests the hooks are always the real gate.

use std::path::Path;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use clite_core::ToolContext;
use once_cell::sync::Lazy;

use crate::gate::{self, GateDecision};

#[async_trait]
pub(crate) trait GateHooks: Send + Sync {
    async fn check_command(&self, command: &str, cwd: &Path, python: bool, ctx: &ToolContext)
    -> GateDecision;
    async fn check_file_write(&self, path: &Path, ctx: &ToolContext) -> GateDecision;
    fn check_file_read(&self, path: &Path, ctx: &ToolContext) -> Result<(), String>;
    fn redact(&self, text: &str) -> String;
    fn scrubbed_env(&self, ctx: &ToolContext) -> Vec<(String, String)>;
    /// An action the tool classified itself (router commands). The real gate in tests too:
    /// the classification is what those tests check.
    async fn check_action(
        &self,
        action: &str,
        tool_name: &str,
        matches: Vec<gate::DangerMatch>,
        strict: bool,
        ctx: &ToolContext,
    ) -> GateDecision {
        gate::check_tool_action(action, tool_name, matches, strict, ctx).await
    }
    /// A command for another machine (a `hosts` machine or the SSH backend). The real gate by
    /// default; the test gate reads a POSIX one like [`GateHooks::check_command`].
    async fn check_remote_command(
        &self,
        command: &str,
        cwd: &str,
        shell: gate::RemoteShell,
        ctx: &ToolContext,
    ) -> GateDecision {
        gate::check_remote_command(command, cwd, shell, ctx).await
    }
    /// Input to the screen (the `computer` tool). The real gate in tests too, for the same
    /// reason.
    async fn check_input(
        &self,
        action: &str,
        tool_name: &str,
        matches: Vec<gate::DangerMatch>,
        ctx: &ToolContext,
    ) -> GateDecision {
        gate::check_input_action(action, tool_name, matches, ctx).await
    }
}

/// The real gate.
#[cfg_attr(test, allow(dead_code))]
pub(crate) struct RealGate;

#[async_trait]
impl GateHooks for RealGate {
    async fn check_command(
        &self,
        command: &str,
        cwd: &Path,
        python: bool,
        ctx: &ToolContext,
    ) -> GateDecision {
        gate::check_command(command, cwd, python, ctx).await
    }
    async fn check_file_write(&self, path: &Path, ctx: &ToolContext) -> GateDecision {
        gate::check_file_write(path, ctx).await
    }
    fn check_file_read(&self, path: &Path, ctx: &ToolContext) -> Result<(), String> {
        gate::check_file_read(path, ctx)
    }
    fn redact(&self, text: &str) -> String {
        gate::redact(text)
    }
    fn scrubbed_env(&self, ctx: &ToolContext) -> Vec<(String, String)> {
        gate::scrubbed_env(ctx)
    }
}

static HOOKS: Lazy<RwLock<Arc<dyn GateHooks>>> = Lazy::new(|| RwLock::new(default_hooks()));

#[cfg(not(test))]
fn default_hooks() -> Arc<dyn GateHooks> {
    Arc::new(RealGate)
}

#[cfg(test)]
fn default_hooks() -> Arc<dyn GateHooks> {
    Arc::new(test_gate::TestGate)
}

pub(crate) fn hooks() -> Arc<dyn GateHooks> {
    HOOKS.read().unwrap().clone()
}

#[allow(dead_code)]
pub(crate) fn set_hooks(hooks: Arc<dyn GateHooks>) {
    *HOOKS.write().unwrap() = hooks;
}

// ── convenience wrappers ──────────────────────────────────────────────────────────────────

pub(crate) async fn check_command(
    command: &str,
    cwd: &Path,
    python: bool,
    ctx: &ToolContext,
) -> GateDecision {
    hooks().check_command(command, cwd, python, ctx).await
}

pub(crate) async fn check_file_write(path: &Path, ctx: &ToolContext) -> GateDecision {
    hooks().check_file_write(path, ctx).await
}

pub(crate) async fn check_remote_command(
    command: &str,
    cwd: &str,
    shell: gate::RemoteShell,
    ctx: &ToolContext,
) -> GateDecision {
    hooks().check_remote_command(command, cwd, shell, ctx).await
}

pub(crate) fn check_file_read(path: &Path, ctx: &ToolContext) -> Result<(), String> {
    hooks().check_file_read(path, ctx)
}

pub(crate) fn redact(text: &str) -> String {
    hooks().redact(text)
}

pub(crate) fn scrubbed_env(ctx: &ToolContext) -> Vec<(String, String)> {
    hooks().scrubbed_env(ctx)
}

pub(crate) async fn check_action(
    action: &str,
    tool_name: &str,
    matches: Vec<gate::DangerMatch>,
    strict: bool,
    ctx: &ToolContext,
) -> GateDecision {
    hooks().check_action(action, tool_name, matches, strict, ctx).await
}

pub(crate) async fn check_input(
    action: &str,
    tool_name: &str,
    matches: Vec<gate::DangerMatch>,
    ctx: &ToolContext,
) -> GateDecision {
    hooks().check_input(action, tool_name, matches, ctx).await
}

/// The text the model reads for a refused file operation: the gate's own sentence when it
/// wrote one, else `Refused to <verb> <path>: <reason>.` as the Python tools word it.
pub(crate) fn refusal(verb: &str, path: &Path, reason: &str) -> String {
    let reason = reason.trim();
    if reason.starts_with("Refused") || reason.starts_with("refused") {
        return reason.to_string();
    }
    let reason = reason.trim_end_matches('.');
    if reason.is_empty() {
        format!("Refused to {verb} {}.", path.display())
    } else {
        format!("Refused to {verb} {}: {reason}.", path.display())
    }
}

/// A permissive gate for this crate's unit tests. Paths containing `.denied` are refused,
/// commands containing `__deny__` are refused, `SECRETVALUE` is redacted and variables named
/// `CLITE_TEST_SECRET*` are removed from child environments.
#[cfg(test)]
pub(crate) mod test_gate {
    use super::*;

    pub(crate) struct TestGate;

    fn decision(approved: bool, reason: &str) -> GateDecision {
        GateDecision {
            approved,
            reason: reason.to_string(),
            choice: if approved { "auto" } else { "deny" }.to_string(),
            matches: Vec::new(),
        }
    }

    #[async_trait]
    impl GateHooks for TestGate {
        async fn check_command(
            &self,
            command: &str,
            _cwd: &Path,
            _python: bool,
            _ctx: &ToolContext,
        ) -> GateDecision {
            if command.contains("__deny__") {
                decision(false, "Refused: the user denied this command.")
            } else {
                decision(true, "")
            }
        }
        async fn check_file_write(&self, path: &Path, _ctx: &ToolContext) -> GateDecision {
            if path.to_string_lossy().contains(".denied") {
                decision(false, "a protected file")
            } else {
                decision(true, "")
            }
        }
        fn check_file_read(&self, path: &Path, _ctx: &ToolContext) -> Result<(), String> {
            if path.to_string_lossy().contains(".denied") { Err("a protected file".into()) } else { Ok(()) }
        }
        async fn check_remote_command(
            &self,
            command: &str,
            cwd: &str,
            shell: gate::RemoteShell,
            ctx: &ToolContext,
        ) -> GateDecision {
            match shell {
                gate::RemoteShell::Posix => self.check_command(command, Path::new(cwd), false, ctx).await,
                _ => gate::check_remote_command(command, cwd, shell, ctx).await,
            }
        }
        fn redact(&self, text: &str) -> String {
            text.replace("SECRETVALUE", "[REDACTED]")
        }
        fn scrubbed_env(&self, _ctx: &ToolContext) -> Vec<(String, String)> {
            std::env::vars().filter(|(k, _)| !k.starts_with("CLITE_TEST_SECRET")).collect()
        }
    }
}
