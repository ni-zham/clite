//! Reaching the operator when the main channel fails, and noticing when C-lite itself stops.
//!
//! Everything the loop tells the operator (approvals, questions, results, digests) goes
//! through one [`Deliverer`], normally the gateway's chat. [`resilient`] wraps it:
//!
//! * every message is also kept in `cron/autonomy/outbox.log` (one older generation in
//!   `outbox.log.1`), so nothing said is lost;
//! * after [`CHANNEL_FAILURES`] deliveries in a row to the operator (`autonomy.escalate_to`)
//!   fail, C-lite marks itself **degraded**: no new task is claimed, approvals are refused, and
//!   the alert goes to every `autonomy.fallback_channels` entry (a webhook URL, or
//!   `ntfy:<topic>`), never to the channel that is failing;
//! * while degraded, each tick tries one "I can reach you again" message at most every
//!   [`PROBE_SECONDS`]; the first delivery that succeeds ends the degraded state.
//!
//! The schedulers write a heartbeat each tick. `clite-rust cron watchdog` checks them from
//! outside the process: a scheduler that has not ticked for more than twice its interval, a
//! loop that never ticked at all (once another one has, or ten minutes after the deploy that
//! sealed the machine, [`crate::integrity`]), crucial code changed since that seal, or a
//! degraded state, is reported through the fallback channels, because the chat is exactly
//! what may be dead.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::Paths;
use clite_core::config::Config;
use serde_json::{Map, Value, json};

use crate::guard::Guard;
use crate::scheduler::Deliverer;
use crate::{load, try_change};

pub const CHANNEL_FAILURES: u64 = 3;
pub const OUTBOX_MAX_BYTES: u64 = 5_000_000;
pub const PROBE_SECONDS: f64 = 900.0;
pub const ALERT_REPEAT_SECONDS: f64 = 3600.0;
/// A tick that takes longer than this has stalled.
const LONG_TICK: Duration = Duration::from_secs(1800);
const LOCK: &str = ".channels.lock";

/// Posts to a fallback channel; answers the HTTP status.
#[async_trait]
pub trait Poster: Send + Sync {
    async fn post(
        &self,
        url: &str,
        body: Vec<u8>,
        headers: Vec<(&'static str, String)>,
    ) -> Result<u16, String>;
}

/// The real one: an HTTPS POST with a ten-second timeout.
pub struct HttpPoster;

#[async_trait]
impl Poster for HttpPoster {
    async fn post(
        &self,
        url: &str,
        body: Vec<u8>,
        headers: Vec<(&'static str, String)>,
    ) -> Result<u16, String> {
        let client =
            reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|e| e.to_string())?;
        let mut request = client.post(url).body(body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request.send().await.map(|r| r.status().as_u16()).map_err(|e| e.to_string())
    }
}

/// The channel state of one home (`<home>/cron/autonomy`).
#[derive(Clone)]
pub struct Channels {
    pub directory: PathBuf,
    /// `autonomy.escalate_to`: the only destination whose failures make C-lite degraded.
    pub operator: String,
    /// `autonomy.fallback_channels`.
    pub fallback: Vec<String>,
    /// `cron.enabled` and `autonomy.enabled`: a loop switched off is not a stalled one.
    pub cron_enabled: bool,
    pub autonomy_enabled: bool,
    pub outbox_max_bytes: u64,
    pub poster: Arc<dyn Poster>,
    /// The crucial code and its seal: the watchdog enforces it, and the seal's time is when
    /// the machine was deployed. `None`: neither.
    pub integrity: Option<crate::integrity::Integrity>,
}

impl Channels {
    pub fn new(directory: impl Into<PathBuf>, config: &Config) -> Self {
        Channels {
            directory: directory.into(),
            operator: config.get_str("autonomy.escalate_to").trim().to_string(),
            fallback: config.get_list("autonomy.fallback_channels"),
            cron_enabled: config.get_bool("cron.enabled", true),
            autonomy_enabled: config.get_bool("autonomy.enabled", false),
            outbox_max_bytes: OUTBOX_MAX_BYTES,
            poster: Arc::new(HttpPoster),
            integrity: None,
        }
    }

    pub fn for_home(paths: &Paths, config: &Config) -> Self {
        Channels {
            integrity: Some(crate::integrity::Integrity::for_home(paths)),
            ..Channels::new(crate::cron_dir(paths).join("autonomy"), config)
        }
    }

    pub fn outbox_path(&self) -> PathBuf {
        self.directory.join("outbox.log")
    }

    fn health_path(&self) -> PathBuf {
        self.directory.join("channel.json")
    }

    // ── fallback channels ────────────────────────────────────────────────────────────────

    /// Write `text` to the local outbox, and when `urgent` also post it to every fallback
    /// channel. Answers how many fallback channels took it. Never fails.
    pub async fn send_fallback(&self, subject: &str, text: &str, urgent: bool) -> usize {
        self.write_outbox(subject, text);
        if !urgent {
            return 0;
        }
        let mut sent = 0;
        for entry in &self.fallback {
            let url = webhook_url(entry.trim());
            if url.is_empty() {
                continue;
            }
            let short = clip_chars(text, 4000);
            let title = clip_chars(subject, 200);
            let (body, headers) = if url.starts_with("https://ntfy.sh/") {
                (short.into_bytes(), vec![("Title", title), ("Priority", "high".to_string())])
            } else {
                let body = json!({"subject": subject, "text": short}).to_string().into_bytes();
                (body, vec![("Content-Type", "application/json".to_string()), ("Title", title)])
            };
            match self.poster.post(&url, body, headers).await {
                Ok(status) if (200..300).contains(&status) => sent += 1,
                Ok(status) => tracing::warn!("fallback channel {} answered {status}", strip_query(&url)),
                Err(e) => tracing::warn!("fallback channel {} failed: {e}", strip_query(&url)),
            }
        }
        sent
    }

    fn write_outbox(&self, subject: &str, text: &str) {
        use std::io::Write;
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let path = self.outbox_path();
        let _lock = match clite_core::FileLock::acquire(&self.directory.join(LOCK)) {
            Ok(lock) => lock,
            Err(e) => return tracing::warn!("could not lock the outbox: {e}"),
        };
        if std::fs::metadata(&path).map(|m| m.len() > self.outbox_max_bytes).unwrap_or(false) {
            let _ = std::fs::rename(&path, path.with_file_name("outbox.log.1"));
        }
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| writeln!(f, "--- {stamp} {subject}\n{}", text.trim_end()));
        if let Err(e) = written {
            tracing::warn!("could not write the outbox: {e}");
        }
    }

    // ── health of the main channel ───────────────────────────────────────────────────────

    pub fn health(&self) -> Map<String, Value> {
        load(&self.health_path())
    }

    /// The degraded state (since when, why), or `None` while the operator can be reached.
    pub fn degraded(&self) -> Option<Map<String, Value>> {
        degraded(&self.directory)
    }

    async fn record(&self, ok: bool, error: &str, now: f64) {
        let error = clip_chars(error, 300);
        let noted = try_change(&self.health_path(), LOCK, |state: &mut Map<String, Value>| {
            let was = state.get("degraded_since").is_some_and(|v| !v.is_null());
            if ok {
                state.insert("failures".into(), json!(0));
                state.insert("last_ok".into(), json!(now));
                state.remove("degraded_since");
                state.remove("reason");
                return (was, false);
            }
            let failures = state.get("failures").and_then(Value::as_u64).unwrap_or(0) + 1;
            state.insert("failures".into(), json!(failures));
            state.insert("last_error".into(), json!(error));
            state.insert("last_failure".into(), json!(now));
            let becomes = failures >= CHANNEL_FAILURES && !was;
            if becomes {
                state.insert("degraded_since".into(), json!(now));
                state.insert("reason".into(), json!(error));
            }
            (was, becomes)
        });
        let Some((was_degraded, became)) = noted else { return };
        let guard = Guard::new(&self.directory, Default::default());
        if ok && was_degraded {
            guard.audit("channel_recovered", now, json!({}));
            self.send_fallback(
                "C-lite recovered",
                "The operator channel works again; the loop resumes.",
                true,
            )
            .await;
        } else if became {
            guard.audit("channel_degraded", now, json!({"reason": error}));
            let target = if self.operator.is_empty() { "the operator chat" } else { &self.operator };
            let text = format!(
                "{CHANNEL_FAILURES} deliveries in a row to {target} failed (last error: {error}).\n\
                 No new tasks are claimed and approvals are refused until a delivery succeeds \
                 again. Messages meanwhile are kept in {}.",
                self.outbox_path().display()
            );
            self.send_fallback("C-lite is DEGRADED", &text, true).await;
        }
    }

    /// While degraded, try one delivery at most every [`PROBE_SECONDS`]; `true` when the
    /// channel works again. `deliver` should be the [`resilient`] one, so that its success
    /// ends the degraded state.
    pub async fn probe(&self, deliver: Option<&Arc<dyn Deliverer>>, now: f64) -> bool {
        let (Some(state), Some(deliver)) = (self.degraded(), deliver) else {
            return false;
        };
        let due = |s: &Map<String, Value>| {
            now - s.get("last_probe").and_then(Value::as_f64).unwrap_or(0.0) >= PROBE_SECONDS
        };
        if !due(&state) {
            return false;
        }
        // Looked at again under the lock: of several processes one probes.
        let ours = try_change(&self.health_path(), LOCK, |state: &mut Map<String, Value>| {
            let due = due(state);
            if due {
                state.insert("last_probe".into(), json!(now));
            }
            due
        });
        if ours != Some(true) {
            return false;
        }
        let job = json!({"id": "probe", "name": "C-lite is back", "deliver": self.operator});
        let text =
            "I can reach you again. The autonomous loop resumes; anything said meanwhile is in the outbox.";
        if deliver.deliver(&job, text).await.is_err() {
            return false; // still degraded; the next probe tries again
        }
        self.degraded().is_none()
    }

    // ── heartbeats and the watchdog ──────────────────────────────────────────────────────

    fn heartbeat_path(&self) -> PathBuf {
        self.directory.join("heartbeat.json")
    }

    /// A scheduler ticked. `interval` is how often it should, in seconds.
    pub fn beat(&self, component: &str, interval: f64, now: f64) {
        try_change(&self.heartbeat_path(), LOCK, |beats: &mut Map<String, Value>| {
            beats.insert(component.to_string(), json!({"at": now, "interval": interval}));
        });
    }

    /// Do the `work` of one tick, with the heartbeat going on for as long as a tick may take: a
    /// night of ideas takes longer than the watchdog waits.
    pub async fn beating<T>(&self, component: &str, interval: Duration, work: impl Future<Output = T>) -> T {
        let began = Instant::now();
        tokio::pin!(work);
        loop {
            if began.elapsed() < LONG_TICK {
                self.beat(component, interval.as_secs_f64(), crate::now());
            }
            tokio::select! {
                done = &mut work => return done,
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }

    /// The last heartbeat of each scheduler that ever ticked on this machine.
    pub fn beats(&self) -> Map<String, Value> {
        load(&self.heartbeat_path())
    }

    /// Schedulers whose last tick is older than twice their interval (at least 5 minutes).
    pub fn stale_components(&self, now: f64) -> Vec<String> {
        let data = self.beats();
        let enabled = [("cron", self.cron_enabled), ("autonomy", self.autonomy_enabled)];
        let mut stale = Vec::new();
        // A loop that is on but never ticked is the worst stall of all (a service that dies
        // at start). It is reported once any loop on this machine has ticked, or once the
        // deploy (the integrity seal) is more than ten minutes old.
        let deployed = self.integrity.as_ref().and_then(|i| i.sealed_at()).unwrap_or(0.0);
        if !data.is_empty() || (deployed > 0.0 && now - deployed > 600.0) {
            for (component, on) in enabled {
                if on && !data.contains_key(component) {
                    stale.push(format!("{component} (no heartbeat at all: is its service running?)"));
                }
            }
        }
        for (component, entry) in &data {
            let Some(entry) = entry.as_object() else { continue };
            let on = enabled.iter().find(|(c, _)| c == component).map(|(_, on)| *on).unwrap_or(true);
            if !on {
                continue; // a loop switched off on purpose is not a stalled one
            }
            let interval = entry.get("interval").and_then(Value::as_f64).unwrap_or(60.0);
            let at = entry.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            if now - at > (2.0 * interval).max(300.0) {
                stale.push(format!("{component} (last tick {} min ago)", ((now - at) / 60.0) as i64));
            }
        }
        stale
    }

    /// What is wrong, reported through the fallback channels at most once an hour per
    /// problem (and once more when it clears). Answers the current problems.
    pub async fn watchdog(&self, now: f64) -> Vec<String> {
        let mut problems = self.stale_components(now);
        if let Some(integrity) = &self.integrity {
            // Also from outside the process: a changed crucial file stops the loop even when
            // every scheduler is down, and its alarm goes out here (once per change).
            let changed = crate::integrity::enforce_integrity(integrity, self, None, now).await;
            problems.extend(changed.into_iter().map(|p| format!("integrity: {p}")));
        }
        if let Some(state) = self.degraded() {
            let since = state.get("degraded_since").and_then(Value::as_f64).unwrap_or(now);
            let reason = state.get("reason").and_then(Value::as_str).unwrap_or("");
            problems.push(format!("degraded since {}: {reason}", local_minute(since)));
        }
        let path = self.directory.join("watchdog.json");
        let news = try_change(&path, LOCK, |alerts: &mut Map<String, Value>| {
            let mut messages = Vec::new();
            alerts.retain(|_, at| at.is_number());
            for problem in &problems {
                let key = problem.split(" (").next().unwrap_or("").split(':').next().unwrap_or("");
                let last = alerts.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                if now - last >= ALERT_REPEAT_SECONDS {
                    messages.push(format!("Problem: {problem}"));
                    alerts.insert(key.to_string(), json!(now));
                }
            }
            let cleared: Vec<String> = alerts
                .keys()
                .filter(|k| !problems.iter().any(|p| p.starts_with(k.as_str())))
                .cloned()
                .collect();
            for key in cleared {
                messages.push(format!("Cleared: {key}"));
                alerts.remove(&key);
            }
            messages
        });
        // When it cannot be noted what was said, saying it again is better than saying nothing.
        for message in news.unwrap_or_else(|| problems.iter().map(|p| format!("Problem: {p}")).collect()) {
            self.send_fallback("C-lite watchdog", &message, true).await;
        }
        problems
    }
}

/// The degraded state kept in `directory` (the autonomy directory), if any. The guard reads
/// it so that a degraded C-lite claims no new work.
pub fn degraded(directory: &Path) -> Option<Map<String, Value>> {
    let state: Map<String, Value> = load(&directory.join("channel.json"));
    state.get("degraded_since").is_some_and(|v| !v.is_null()).then_some(state)
}

// ── the resilient deliverer ──────────────────────────────────────────────────────────────

/// A [`Deliverer`] with failure counting, the local outbox, and the fallback alerts.
pub struct Resilient {
    pub inner: Arc<dyn Deliverer>,
    pub channels: Channels,
}

#[async_trait]
impl Deliverer for Resilient {
    async fn deliver(&self, job: &Value, text: &str) -> Result<(), String> {
        let name = job.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or("message");
        self.channels.send_fallback(name, text, false).await;
        // Only the operator's chat decides "degraded": a cron job's own destination failing
        // (a stale group, a typo) says nothing about whether the operator can be reached.
        let operator = &self.channels.operator;
        let counts = crate::settings::is_chat(operator)
            && job.get("deliver").and_then(Value::as_str) == Some(operator);
        let result = self.inner.deliver(job, text).await;
        if counts {
            match &result {
                Ok(()) => self.channels.record(true, "", crate::now()).await,
                Err(e) => self.channels.record(false, e, crate::now()).await,
            }
        }
        result
    }
}

/// `deliver` wrapped in [`Resilient`].
pub fn resilient(deliver: Option<Arc<dyn Deliverer>>, channels: Channels) -> Option<Arc<dyn Deliverer>> {
    deliver.map(|inner| Arc::new(Resilient { inner, channels }) as Arc<dyn Deliverer>)
}

// ── helpers ──────────────────────────────────────────────────────────────────────────────

fn webhook_url(entry: &str) -> String {
    if let Some(topic) = entry.strip_prefix("ntfy:") {
        return format!("https://ntfy.sh/{}", topic.trim());
    }
    if let Some(url) = entry.strip_prefix("webhook:") {
        return url.trim().to_string();
    }
    if entry.starts_with("https://") || entry.starts_with("http://") {
        entry.to_string()
    } else {
        String::new()
    }
}

fn strip_query(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

fn clip_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn local_minute(at: f64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const NOW: f64 = 1_800_000_000.0;

    #[derive(Default)]
    struct Posted(Mutex<Vec<(String, Vec<u8>)>>);

    #[async_trait]
    impl Poster for Posted {
        async fn post(
            &self,
            url: &str,
            body: Vec<u8>,
            _: Vec<(&'static str, String)>,
        ) -> Result<u16, String> {
            self.0.lock().unwrap().push((url.to_string(), body));
            Ok(200)
        }
    }

    impl Posted {
        fn urls(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().map(|(u, _)| u.clone()).collect()
        }
        fn bodies(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().map(|(_, b)| String::from_utf8_lossy(b).into_owned()).collect()
        }
    }

    struct Dead;

    #[async_trait]
    impl Deliverer for Dead {
        async fn deliver(&self, _: &Value, _: &str) -> Result<(), String> {
            Err("RuntimeError: telegram: bot was blocked".into())
        }
    }

    #[derive(Default)]
    struct Alive(Mutex<Vec<String>>);

    #[async_trait]
    impl Deliverer for Alive {
        async fn deliver(&self, _: &Value, text: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    fn world() -> (tempfile::TempDir, Channels, Arc<Posted>) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::from_yaml(
            "autonomy:\n  enabled: true\n  escalate_to: telegram:7\n  fallback_channels: \
             ['https://hooks.example/alert', 'ntfy:clite-ops', 'not a url']\n",
        )
        .unwrap();
        let posted = Arc::new(Posted::default());
        let mut channels = Channels::new(dir.path().join("autonomy"), &config);
        channels.poster = posted.clone();
        (dir, channels, posted)
    }

    fn wrap(channels: &Channels, inner: Arc<dyn Deliverer>) -> Arc<dyn Deliverer> {
        resilient(Some(inner), channels.clone()).unwrap()
    }

    async fn fail(deliver: &Arc<dyn Deliverer>, to: &str, times: usize) {
        for _ in 0..times {
            let job = json!({"id": "t", "name": "done", "deliver": to});
            assert!(deliver.deliver(&job, "result").await.is_err());
        }
    }

    #[tokio::test]
    async fn three_failed_deliveries_make_c_lite_degraded_and_say_so_elsewhere() {
        let (_dir, channels, posted) = world();
        let deliver = wrap(&channels, Arc::new(Dead));
        fail(&deliver, "telegram:7", 2).await;
        assert!(channels.degraded().is_none() && posted.urls().is_empty());
        fail(&deliver, "telegram:7", 1).await;
        assert!(channels.degraded().is_some());
        assert_eq!(posted.urls(), ["https://hooks.example/alert", "https://ntfy.sh/clite-ops"]);
        let bodies = posted.bodies();
        assert!(bodies[0].contains("DEGRADED") && bodies[1].contains("bot was blocked"));
        // No new work, and nobody is asked.
        let guard = Guard::new(&channels.directory, Default::default());
        assert!(guard.blocked(NOW).unwrap().starts_with("degraded"));
        // Nothing said was lost.
        let outbox = std::fs::read_to_string(channels.outbox_path()).unwrap();
        assert_eq!(outbox.matches("result").count(), 3);
        let audit = std::fs::read_to_string(guard.audit_path()).unwrap();
        assert!(audit.contains("channel_degraded"));
    }

    #[tokio::test]
    async fn a_successful_delivery_ends_the_degraded_state() {
        let (_dir, channels, posted) = world();
        fail(&wrap(&channels, Arc::new(Dead)), "telegram:7", 3).await;
        let job = json!({"id": "t", "deliver": "telegram:7"});
        wrap(&channels, Arc::new(Alive::default())).deliver(&job, "back").await.unwrap();
        let guard = Guard::new(&channels.directory, Default::default());
        assert!(channels.degraded().is_none() && guard.blocked(NOW).is_none());
        assert!(posted.bodies().iter().any(|b| b.contains("recovered")));
    }

    #[tokio::test]
    async fn the_probe_tries_at_most_every_fifteen_minutes() {
        let (_dir, channels, _posted) = world();
        fail(&wrap(&channels, Arc::new(Dead)), "telegram:7", 3).await;
        assert!(!channels.probe(Some(&wrap(&channels, Arc::new(Dead))), NOW).await);
        let alive = Arc::new(Alive::default());
        assert!(!channels.probe(Some(&wrap(&channels, alive.clone())), NOW + 60.0).await);
        assert!(alive.0.lock().unwrap().is_empty());
        assert!(channels.probe(Some(&wrap(&channels, alive.clone())), NOW + 16.0 * 60.0).await);
        assert!(alive.0.lock().unwrap()[0].contains("reach you again"));
        assert!(channels.degraded().is_none());
    }

    #[tokio::test]
    async fn the_watchdog_reports_a_stalled_scheduler_once_an_hour_and_when_it_clears() {
        let (_dir, channels, posted) = world();
        channels.beat("cron", 60.0, NOW);
        channels.beat("autonomy", 600.0, NOW); // allowed 20 min
        assert!(channels.watchdog(NOW + 200.0).await.is_empty());
        let problems = channels.watchdog(NOW + 600.0).await; // cron: 10 min without a tick
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("cron"));
        assert_eq!(posted.urls().len(), 2);
        channels.watchdog(NOW + 900.0).await;
        assert_eq!(posted.urls().len(), 2); // not again within the hour
        channels.beat("cron", 60.0, NOW + 1000.0);
        assert!(channels.watchdog(NOW + 1010.0).await.is_empty());
        assert!(posted.bodies().iter().any(|b| b.contains("Cleared: cron")));
    }

    #[tokio::test]
    async fn a_cron_job_failing_to_reach_its_own_chat_does_not_make_c_lite_degraded() {
        let (_dir, channels, posted) = world();
        fail(&wrap(&channels, Arc::new(Dead)), "discord:old-room", 5).await;
        assert!(channels.degraded().is_none() && posted.urls().is_empty());
    }

    #[tokio::test]
    async fn a_long_tick_keeps_its_heartbeat() {
        let (_dir, channels, _posted) = world();
        let at = || channels.beats()["autonomy"]["at"].as_f64().unwrap();
        let work = async {
            let first = at();
            for _ in 0..200 {
                if at() > first {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        };
        assert!(channels.beating("autonomy", Duration::from_millis(5), work).await);
        assert_eq!(channels.beats()["autonomy"]["interval"], 0.005);
    }

    #[tokio::test]
    async fn processes_that_probe_at_once_send_one_message() {
        let (_dir, channels, _posted) = world();
        fail(&wrap(&channels, Arc::new(Dead)), "telegram:7", 3).await;
        let probes = (0..4).map(|_| channels.clone()).map(|c| async move {
            // Not through `resilient`: the state stays degraded, and all four get to the claim.
            let counted = Arc::new(Alive::default());
            let deliver: Arc<dyn Deliverer> = counted.clone();
            c.probe(Some(&deliver), NOW).await;
            counted.0.lock().unwrap().len()
        });
        assert_eq!(futures::future::join_all(probes).await.into_iter().sum::<usize>(), 1);
    }

    #[tokio::test]
    async fn a_loop_switched_off_is_not_reported_as_stalled() {
        let (_dir, mut channels, _posted) = world();
        channels.beat("autonomy", 120.0, NOW);
        channels.beat("cron", 60.0, NOW + 7100.0); // cron keeps ticking; autonomy was switched off
        channels.autonomy_enabled = false;
        assert!(channels.watchdog(NOW + 7200.0).await.is_empty());
    }

    #[tokio::test]
    async fn a_loop_that_never_ticked_is_reported_once_another_one_has() {
        let (_dir, channels, _posted) = world();
        assert!(channels.stale_components(NOW).is_empty());
        channels.beat("cron", 60.0, NOW);
        let problems = channels.stale_components(NOW + 10.0);
        assert!(problems.iter().any(|p| p.starts_with("autonomy (no heartbeat at all")));
    }

    #[tokio::test]
    async fn a_loop_that_never_ticked_is_reported_ten_minutes_after_the_deploy() {
        let (dir, mut channels, _posted) = world();
        let binary = dir.path().join("clite-rust");
        std::fs::write(&binary, b"fake-binary-not-real").unwrap();
        let integrity = crate::integrity::Integrity::new(
            dir.path().join("integrity.json"),
            vec![("clite-rust".into(), binary.clone())],
        );
        channels.integrity = Some(integrity.clone());
        assert!(channels.stale_components(NOW).is_empty()); // never deployed, nothing ticked
        integrity.seal("tester", NOW).unwrap();
        assert!(channels.stale_components(NOW + 300.0).is_empty()); // still starting
        let problems = channels.stale_components(NOW + 700.0);
        assert_eq!(
            problems,
            vec![
                "cron (no heartbeat at all: is its service running?)",
                "autonomy (no heartbeat at all: is its service running?)"
            ]
        );
        // The watchdog also reports crucial code that changed since the seal.
        std::fs::write(&binary, b"fake-binary-not-real, rebuilt").unwrap();
        let problems = channels.watchdog(NOW + 700.0).await;
        assert!(problems.contains(&"integrity: clite-rust changed since it was sealed".to_string()));
        assert!(crate::guard::Guard::new(channels.directory.clone(), Default::default()).stopped().is_some());
    }

    #[tokio::test]
    async fn the_outbox_keeps_one_older_generation() {
        let (_dir, mut channels, _posted) = world();
        channels.outbox_max_bytes = 100;
        for index in 0..10 {
            channels.send_fallback("m", &format!("message {index} {}", "x".repeat(30)), false).await;
        }
        let size = std::fs::metadata(channels.outbox_path()).unwrap().len();
        assert!(size < 300);
        assert!(channels.outbox_path().with_file_name("outbox.log.1").exists());
    }
}
