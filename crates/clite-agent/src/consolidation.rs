//! Automatic memory consolidation: finished sessions become vault facts, episodes and open
//! loops without anyone running `clite-rust memory consolidate`.
//!
//! Two moments start a pass, both on the top-level agent only (never a subagent): a session
//! starts (`on_session_start`), and a compression finishes (`on_compaction`). The pass runs in
//! the background, so neither the first turn nor the compressed turn waits for it.
//!
//! It never runs twice: [`clite_memory::consolidate::maybe_consolidate`] skips a pass while
//! another runs, and until `memory.consolidation.interval_seconds` have passed since the last
//! one on this home, in this process or any other. `memory.consolidation.enabled: false`
//! turns it off. A session counts as finished once it has been idle for 30 minutes, so the
//! conversation in progress is picked up by a later pass.

use std::sync::Arc;

use clite_core::{CancellationToken, Config, Paths};
use clite_memory::consolidate::ConsolidationSettings;

/// What started a pass, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    SessionStart,
    Compaction,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::SessionStart => "session start",
            Trigger::Compaction => "compaction",
        }
    }
}

/// Start a consolidation pass in the background when one is due. Returns whether a task was
/// started (it may still find the pass not due and do nothing).
pub fn trigger(paths: &Paths, config: &Arc<Config>, why: Trigger) -> bool {
    if !ConsolidationSettings::from_config(config).enabled {
        return false;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let paths = paths.clone();
    let config = config.clone();
    runtime.spawn(async move {
        let cancel = CancellationToken::new();
        let redact: clite_memory::vault::Redactor = Arc::new(clite_tools::gate::redact);
        match clite_memory::commands::consolidate_home(&paths, &config, Some(redact), false, &cancel).await {
            Ok(Some(report)) => {
                tracing::info!("memory consolidation after {}: {}", why.as_str(), report.summary());
            }
            Ok(None) => tracing::debug!("memory consolidation after {}: not due", why.as_str()),
            Err(e) => tracing::warn!("memory consolidation after {} failed: {e}", why.as_str()),
        }
    });
    true
}
