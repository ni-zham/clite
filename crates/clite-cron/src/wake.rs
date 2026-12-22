//! When the initiative looks: on signals, after the user goes quiet, and on a slow clock.
//!
//! [`Plan`] is the pure part: it hears signals and says what is due when. [`watch_files`]
//! turns what other processes write into signals (a session journal changed, a file waits in
//! the inbox), by looking at modification times every few seconds: cheap, and the same on
//! every platform. [`install_reflector`] lets the binary plug in memory consolidation for the
//! idle reflection, which lives in a crate that depends on this one.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use clite_core::signals::{SignalKind, emit};
use clite_core::{Config, Paths};
use tokio_util::sync::CancellationToken;

use crate::initiative::InitiativeSettings;

/// What is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    /// The user went quiet: consolidate what was just said.
    Reflect,
    /// Look for something worth a question.
    Look(Why),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Something changed.
    Signal,
    /// The user stopped being active, and a look was put off until then.
    Deferred,
    /// The slow fallback clock.
    Clock,
}

/// The initiative's timers.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// When the user or a session last did something.
    pub last_activity: f64,
    /// The activity already reflected on (no second reflection for the same quiet spell).
    pub reflected_for: f64,
    /// A look gathered from signals, due then.
    pub look_at: Option<f64>,
    /// A look put off while the user was active.
    pub deferred: Option<f64>,
    pub next_clock: f64,
}

impl Plan {
    /// Start with what is already known: activity before now is not reflected on again.
    pub fn new(now: f64, last_activity: f64, settings: &InitiativeSettings) -> Self {
        Plan {
            last_activity,
            reflected_for: last_activity,
            look_at: None,
            deferred: None,
            next_clock: now + clock_seconds(settings),
        }
    }

    pub fn signal(&mut self, kind: SignalKind, now: f64, settings: &InitiativeSettings) {
        match kind {
            SignalKind::UserMessage | SessionActivity => self.last_activity = self.last_activity.max(now),
            SignalKind::TaskChanged | SignalKind::Inbox | SignalKind::MemoryChanged => {
                // The earliest pending look stays: a steady drip of signals cannot postpone it.
                self.look_at.get_or_insert(now + settings.wake_seconds);
            }
        }
    }

    fn reflect_at(&self, settings: &InitiativeSettings) -> Option<f64> {
        (settings.idle_minutes > 0.0 && self.last_activity > self.reflected_for)
            .then_some(self.last_activity + settings.idle_minutes * 60.0)
    }

    /// The next moment something may be due.
    pub fn next(&self, settings: &InitiativeSettings) -> f64 {
        [self.reflect_at(settings), self.look_at, self.deferred, Some(self.next_clock)]
            .into_iter()
            .flatten()
            .fold(f64::INFINITY, f64::min)
    }

    /// What is due at `now`, consumed (a reflection first).
    pub fn take(&mut self, now: f64, settings: &InitiativeSettings) -> Option<Due> {
        if self.reflect_at(settings).is_some_and(|t| t <= now) {
            self.reflected_for = self.last_activity;
            return Some(Due::Reflect);
        }
        if self.look_at.is_some_and(|t| t <= now) {
            self.look_at = None;
            return Some(Due::Look(Why::Signal));
        }
        if self.deferred.is_some_and(|t| t <= now) {
            self.deferred = None;
            return Some(Due::Look(Why::Deferred));
        }
        if self.next_clock <= now {
            self.next_clock = now + clock_seconds(settings);
            return Some(Due::Look(Why::Clock));
        }
        None
    }

    /// A look found the user active until `until`: look again then.
    pub fn defer(&mut self, until: f64) {
        self.deferred = Some(self.deferred.map_or(until, |d| d.min(until)));
    }
}

use SignalKind::SessionActivity;

fn clock_seconds(settings: &InitiativeSettings) -> f64 {
    (settings.check_minutes * 60.0).max(60.0)
}

// ── other processes ──────────────────────────────────────────────────────────────────────

/// The newest modification time in `dir` (its files), and how many of them `keep` accepts.
fn survey(dir: &Path, keep: impl Fn(&Path) -> bool) -> (Option<SystemTime>, usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return (None, 0) };
    let mut newest = None;
    let mut count = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !keep(&path) {
            continue;
        }
        count += 1;
        if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
            newest = newest.max(Some(modified));
        }
    }
    (newest, count)
}

/// Whether `path` is a file the inbox takes.
pub(crate) fn inbox_file(path: &Path) -> bool {
    path.is_file()
        && matches!(
            path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(),
            Some("md" | "txt")
        )
}

/// Emit [`SignalKind::SessionActivity`] when a session journal under `journal` changes and
/// [`SignalKind::Inbox`] when files wait in `inbox`, looking every `every`, until stopped.
pub fn watch_files(
    journal: PathBuf,
    inbox: PathBuf,
    every: Duration,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut sessions = survey(&journal, |p| p.is_file());
        let mut waiting = survey(&inbox, inbox_file);
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(every) => {}
            }
            let now_sessions = survey(&journal, |p| p.is_file());
            if now_sessions != sessions {
                sessions = now_sessions;
                emit(SignalKind::SessionActivity, "journal");
            }
            let now_waiting = survey(&inbox, inbox_file);
            if now_waiting != waiting {
                if now_waiting.1 > 0 {
                    emit(SignalKind::Inbox, format!("{} file(s)", now_waiting.1));
                }
                waiting = now_waiting;
            }
        }
    })
}

// ── reflection ───────────────────────────────────────────────────────────────────────────

/// Consolidates the sessions quiet for the given seconds, until it is told to stop; a summary of
/// what it did, if it ran.
pub type Reflector = Arc<
    dyn Fn(Paths, Config, f64, CancellationToken) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

static REFLECTOR: OnceLock<Reflector> = OnceLock::new();

/// Install the idle reflection (once per process; the binary does, with memory consolidation).
pub fn install_reflector(reflector: Reflector) {
    let _ = REFLECTOR.set(reflector);
}

/// Reflect on what was just said, when a reflector is installed.
pub async fn reflect(
    paths: &Paths,
    config: &Config,
    idle_seconds: f64,
    stop: &CancellationToken,
) -> Option<String> {
    let reflector = REFLECTOR.get()?.clone();
    reflector(paths.clone(), config.clone(), idle_seconds, stop.clone()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_795_600_800.0;

    fn settings() -> InitiativeSettings {
        InitiativeSettings::from_config(&Config::default())
    }

    #[test]
    fn a_signal_brings_a_look_after_a_short_gather_and_the_clock_stays_slow() {
        let s = settings();
        let mut plan = Plan::new(NOW, 0.0, &s);
        assert_eq!(plan.next(&s), NOW + 3600.0);
        plan.signal(SignalKind::TaskChanged, NOW + 1.0, &s);
        plan.signal(SignalKind::MemoryChanged, NOW + 15.0, &s);
        assert_eq!(plan.next(&s), NOW + 21.0, "the earliest look stays");
        assert_eq!(plan.take(NOW + 20.0, &s), None);
        assert_eq!(plan.take(NOW + 21.0, &s), Some(Due::Look(Why::Signal)));
        assert_eq!(plan.take(NOW + 22.0, &s), None);
        assert_eq!(plan.take(NOW + 3600.0, &s), Some(Due::Look(Why::Clock)));
    }

    #[test]
    fn going_quiet_brings_one_reflection_per_quiet_spell() {
        let s = settings();
        let mut plan = Plan::new(NOW, NOW - 10_000.0, &s);
        assert_eq!(plan.take(NOW, &s), None, "activity from before the start is not reflected on");
        plan.signal(SignalKind::UserMessage, NOW + 10.0, &s);
        plan.signal(SignalKind::SessionActivity, NOW + 100.0, &s);
        assert_eq!(plan.next(&s), NOW + 400.0);
        assert_eq!(plan.take(NOW + 399.0, &s), None);
        assert_eq!(plan.take(NOW + 400.0, &s), Some(Due::Reflect));
        assert_eq!(plan.take(NOW + 900.0, &s), None);
        plan.signal(SignalKind::UserMessage, NOW + 1000.0, &s);
        assert_eq!(plan.take(NOW + 1300.0, &s), Some(Due::Reflect));
    }

    #[test]
    fn idle_reflection_can_be_turned_off() {
        let s =
            InitiativeSettings::from_config(&Config::from_yaml("initiative:\n  idle_minutes: 0\n").unwrap());
        let mut plan = Plan::new(NOW, 0.0, &s);
        plan.signal(SignalKind::UserMessage, NOW, &s);
        assert_eq!(plan.take(NOW + 86_400.0, &s), Some(Due::Look(Why::Clock)));
    }

    #[test]
    fn a_deferred_look_comes_when_the_user_stops_being_active() {
        let s = settings();
        let mut plan = Plan::new(NOW, 0.0, &s);
        plan.defer(NOW + 600.0);
        plan.defer(NOW + 900.0);
        assert_eq!(plan.next(&s), NOW + 600.0);
        assert_eq!(plan.take(NOW + 600.0, &s), Some(Due::Look(Why::Deferred)));
    }

    #[tokio::test]
    async fn files_written_by_other_processes_become_signals() {
        let dir = tempfile::tempdir().unwrap();
        let (journal, inbox) = (dir.path().join("journal"), dir.path().join("inbox"));
        std::fs::create_dir_all(&journal).unwrap();
        std::fs::create_dir_all(&inbox).unwrap();
        let mut rx = clite_core::signals::subscribe();
        let stop = CancellationToken::new();
        watch_files(journal.clone(), inbox.clone(), Duration::from_millis(20), stop.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(journal.join("s1.jsonl"), "x\n").unwrap();
        std::fs::write(inbox.join("note.md"), "tender gudang").unwrap();
        let mut seen = std::collections::HashSet::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while seen.len() < 2 && tokio::time::Instant::now() < deadline {
            if let Ok(Ok(sig)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                && matches!(sig.kind, SignalKind::SessionActivity | SignalKind::Inbox)
            {
                seen.insert(sig.kind);
            }
        }
        stop.cancel();
        assert!(seen.contains(&SignalKind::SessionActivity) && seen.contains(&SignalKind::Inbox), "{seen:?}");
    }
}
