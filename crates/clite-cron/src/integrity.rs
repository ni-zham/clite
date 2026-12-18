//! The crucial code keeps its form: any change to it outside a deploy is detected and treated
//! as critical (port of `core/integrity.py` and the integrity part of `cron/guard.py`).
//!
//! In the Python build the crucial code is a list of modules (the approval gate, the guards,
//! the sandbox, the loop's guard, operator and channels, ...). Here all of it is compiled into
//! one file, the `clite-rust` executable, so that file is what is fingerprinted (SHA-256).
//!
//! * **The seal** (`<home>/integrity.json`) is taken on the machine when a person deploys:
//!   `clite-rust integrity seal`, which `clite-rust gateway install` also runs. It is a
//!   protected file: the agent can neither write it nor run `clite-rust integrity`. Once a
//!   machine is sealed, its seal decides; a person who changed the binary on purpose seals
//!   again and that exact state becomes the reference.
//! * The Python build also ships a manifest of the module hashes with the code. A binary
//!   cannot carry its own hash, so there is no shipped manifest here: the seal is the only
//!   reference, and an unsealed machine is only warned about.
//!
//! [`Integrity::check`] compares the executable with the seal; [`enforce_integrity`] turns a
//! change into a critical stop of unattended work (the loop's stop switch, engaged by
//! [`INTEGRITY_STOPPER`]), announced once per change through the fallback channels and the
//! operator's chat. The cron scheduler checks before every tick and `cron watchdog` from
//! outside the process. The seal's time also tells the watchdog when the deploy happened, so
//! a loop that never ticked is reported ten minutes after a deploy (see
//! [`crate::channels::Channels::stale_components`]).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clite_core::{Config, Paths};
use once_cell::sync::Lazy;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::channels::Channels;
use crate::guard::{Guard, Limits};
use crate::scheduler::Deliverer;

pub const SEAL_FILE: &str = "integrity.json";
/// Who engages the stop when crucial code changed (only that stop is lifted by a new seal).
pub const INTEGRITY_STOPPER: &str = "integrity";
/// In the autonomy directory: the last change announced.
pub const INTEGRITY_ALERT: &str = "integrity_alert.json";
const INTEGRITY_LOCK: &str = ".integrity.lock";
/// The name of the executable in the seal.
pub const EXECUTABLE: &str = "clite-rust";

/// When a file was modified, its size and its SHA-256.
type Fingerprint = (std::time::SystemTime, u64, String);

/// path -> fingerprint: a tick checks a large binary cheaply.
static CACHE: Lazy<Mutex<HashMap<PathBuf, Fingerprint>>> = Lazy::new(Default::default);

fn digest(path: &Path) -> std::io::Result<String> {
    let meta = std::fs::metadata(path)?;
    let modified = meta.modified()?;
    if let Some((at, size, hash)) = CACHE.lock().unwrap().get(path)
        && *at == modified
        && *size == meta.len()
    {
        return Ok(hash.clone());
    }
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    CACHE.lock().unwrap().insert(path.to_path_buf(), (modified, meta.len(), hash.clone()));
    Ok(hash)
}

/// The crucial files of one home and where its seal is kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Integrity {
    /// `<home>/integrity.json`.
    pub seal_path: PathBuf,
    /// `(name in the seal, path on disk)`.
    pub files: Vec<(String, PathBuf)>,
}

impl Integrity {
    pub fn new(seal_path: impl Into<PathBuf>, files: Vec<(String, PathBuf)>) -> Self {
        Integrity { seal_path: seal_path.into(), files }
    }

    /// The running executable, sealed in `<home>/integrity.json`.
    pub fn for_home(paths: &Paths) -> Self {
        let exe = std::env::current_exe().unwrap_or_default();
        Integrity::new(paths.home.join(SEAL_FILE), vec![(EXECUTABLE.to_string(), exe)])
    }

    /// `{name: sha256}` of every crucial file as it is now (`"missing"` if it is gone).
    pub fn fingerprints(&self) -> BTreeMap<String, String> {
        self.files
            .iter()
            .map(|(name, path)| (name.clone(), digest(path).unwrap_or_else(|_| "missing".into())))
            .collect()
    }

    /// The seal record (`sealed_at`, `by`, `pid`, `files`); empty when not sealed.
    pub fn read_seal(&self) -> Map<String, Value> {
        std::fs::read_to_string(&self.seal_path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    /// When the machine was sealed (a deploy), if it was.
    pub fn sealed_at(&self) -> Option<f64> {
        self.read_seal().get("sealed_at").and_then(Value::as_f64).filter(|at| *at > 0.0)
    }

    fn sealed_hashes(&self) -> BTreeMap<String, String> {
        match self.read_seal().get("files") {
            Some(Value::Object(files)) => files
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
                .collect(),
            _ => BTreeMap::new(),
        }
    }

    /// Every way the crucial code differs from its seal; empty when intact.
    pub fn check(&self) -> Vec<String> {
        let sealed = self.sealed_hashes();
        let mut problems = Vec::new();
        for (name, digest) in self.fingerprints() {
            if digest == "missing" {
                problems.push(format!("{name} is missing"));
            } else if !sealed.is_empty() && sealed.get(&name) != Some(&digest) {
                problems.push(format!("{name} changed since it was sealed"));
            }
        }
        if sealed.is_empty() {
            problems.push("not sealed on this machine yet (run: clite-rust integrity seal)".into());
        }
        problems
    }

    /// Record the crucial files as they are now as this machine's seal. A person's act.
    pub fn seal(&self, by: &str, now: f64) -> std::io::Result<Value> {
        let record = json!({
            "sealed_at": now,
            "by": by,
            "pid": std::process::id(),
            "files": self.fingerprints(),
        });
        crate::write_json(&self.seal_path, &record)?;
        Ok(record)
    }
}

/// Whether the problems are a change, not only a missing seal on a fresh install.
pub fn tampered(problems: &[String]) -> bool {
    problems.iter().any(|p| !p.contains("not sealed"))
}

fn guard_of(channels: &Channels) -> Guard {
    Guard::new(channels.directory.clone(), Limits::default())
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Crucial code changed: stop unattended work, raise the alarm through the fallback channels
/// and the operator's chat, audit it, and answer the problems. Each distinct change is
/// announced once; the loop stays stopped until a person checks and seals again. A machine
/// that is only unsealed is not a change and answers nothing.
pub async fn enforce_integrity(
    integrity: &Integrity,
    channels: &Channels,
    deliver: Option<&Arc<dyn Deliverer>>,
    now: f64,
) -> Vec<String> {
    let guard = guard_of(channels);
    let marker = channels.directory.join(INTEGRITY_ALERT);
    let real = {
        let _ = std::fs::create_dir_all(&channels.directory);
        let Ok(_lock) = clite_state::FileLock::acquire(&channels.directory.join(INTEGRITY_LOCK)) else {
            return Vec::new();
        };
        let problems = integrity.check();
        if !tampered(&problems) {
            return Vec::new();
        }
        let mut real: Vec<String> = problems.into_iter().filter(|p| !p.contains("not sealed")).collect();
        real.sort();
        let signature = sha256_hex(&real.join("\n"));
        let announced = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("signature").and_then(Value::as_str).map(str::to_string));
        if announced.as_deref() == Some(signature.as_str()) {
            return real; // already stopped and announced for this change
        }
        let _ = crate::write_json(&marker, &json!({"signature": signature, "at": now, "problems": real}));
        real
    };
    let lines: Vec<&str> = real.iter().take(10).map(String::as_str).collect();
    let text = format!(
        "CRITICAL: crucial C-lite code changed outside a deploy:\n- {}\nThe autonomous loop and cron jobs are \
         stopped. Check the change (which binary is installed, and from where); if it is yours, run \
         `clite-rust integrity seal`, then `clite-rust tasks start`.",
        lines.join("\n- ")
    );
    let short: Vec<&str> = real.iter().take(3).map(String::as_str).collect();
    guard.engage(&format!("CRITICAL: crucial code changed ({})", short.join("; ")), INTEGRITY_STOPPER, now);
    let audited: Vec<&String> = real.iter().take(20).collect();
    guard.audit("integrity_violation", now, json!({"problems": audited}));
    channels.send_fallback("C-lite CRITICAL: crucial code changed", &text, true).await;
    let target = channels.operator.as_str();
    if let Some(deliver) = deliver
        && !target.is_empty()
        && !matches!(target, "local" | "cli")
    {
        let job = json!({"id": "integrity", "name": "CRITICAL", "deliver": target});
        if let Err(e) = deliver.deliver(&job, &text).await {
            tracing::warn!("integrity alarm not delivered to the operator chat: {e}");
        }
    }
    real
}

/// [`enforce_integrity`] for a home: its executable, seal and channels.
pub async fn enforce_for_home(
    paths: &Paths,
    config: &Config,
    deliver: Option<&Arc<dyn Deliverer>>,
    now: f64,
) -> Vec<String> {
    let channels = Channels::for_home(paths, config);
    enforce_integrity(&Integrity::for_home(paths), &channels, deliver, now).await
}

/// A person sealed the code as it is now: forget the last alarm (a later change is announced
/// again), and start the loop again when the integrity alarm is what stopped it and nothing is
/// wrong any more. Answers whether the loop was started.
pub fn resealed(integrity: &Integrity, guard: &Guard, by: &str, now: f64) -> bool {
    let _ = std::fs::remove_file(guard.directory.join(INTEGRITY_ALERT));
    if tampered(&integrity.check()) {
        return false;
    }
    let stopped_by_alarm =
        guard.stopped().is_some_and(|stop| stop.get("by").and_then(Value::as_str) == Some(INTEGRITY_STOPPER));
    stopped_by_alarm && guard.release(by, now)
}

/// Audit a person's seal and lift the stop the integrity alarm engaged; what to tell them.
pub fn after_seal(integrity: &Integrity, guard: &Guard, by: &str, now: f64) -> String {
    guard.audit("integrity_sealed", now, json!({"by": by, "forced": false}));
    if resealed(integrity, guard, by, now) {
        return "The loop the integrity alarm had stopped runs again.".into();
    }
    match guard.stopped() {
        Some(stop) => format!(
            "The loop is still stopped ({}); resume it with: clite-rust tasks start",
            stop.get("reason").and_then(Value::as_str).unwrap_or("stopped")
        ),
        None => "The loop is not stopped.".into(),
    }
}

/// Seal `paths` now on a person's behalf (`clite-rust integrity seal`, a deploy); the lines
/// to print.
pub fn seal_home(paths: &Paths, config: &Config, by: &str, now: f64) -> std::io::Result<Vec<String>> {
    let integrity = Integrity::for_home(paths);
    let record = integrity.seal(by, now)?;
    let count = record["files"].as_object().map(Map::len).unwrap_or(0);
    let guard = Guard::for_home(paths, config);
    Ok(vec![format!("Sealed {count} crucial file(s)."), after_seal(&integrity, &guard, by, now)])
}

/// `clite-rust integrity status`: the lines to print and the exit code (1 when tampered).
pub fn status_report(integrity: &Integrity) -> (Vec<String>, i32) {
    let problems = integrity.check();
    let record = integrity.read_seal();
    let mut lines = Vec::new();
    if !record.is_empty() {
        let at = record.get("sealed_at").and_then(Value::as_f64).unwrap_or(0.0);
        let when = chrono::DateTime::from_timestamp(at as i64, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let by = record.get("by").and_then(Value::as_str).unwrap_or("?");
        lines.push(format!("Sealed {when} by {by}; {} crucial file(s).", integrity.files.len()));
    }
    if problems.is_empty() {
        lines.push("Intact: every crucial file matches the seal.".into());
        return (lines, 0);
    }
    let bad = tampered(&problems);
    lines.push(if bad { "CRITICAL:" } else { "Warning:" }.into());
    lines.extend(problems.iter().map(|p| format!("  - {p}")));
    (lines, i32::from(bad))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;

    const NOW: f64 = 1_800_000_000.0;

    #[derive(Default)]
    struct Told(Mutex<Vec<(Value, String)>>);

    #[async_trait]
    impl Deliverer for Told {
        async fn deliver(&self, job: &Value, text: &str) -> Result<(), String> {
            self.0.lock().unwrap().push((job.clone(), text.to_string()));
            Ok(())
        }
    }

    fn world() -> (tempfile::TempDir, Integrity, Channels, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("bin/clite-rust");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"fake-binary-not-real v1").unwrap();
        let integrity = Integrity::new(
            dir.path().join("home").join(SEAL_FILE),
            vec![(EXECUTABLE.into(), binary.clone())],
        );
        let config = Config::from_yaml("autonomy:\n  escalate_to: telegram:9\n").unwrap();
        let channels = Channels::new(dir.path().join("home/cron/autonomy"), &config);
        (dir, integrity, channels, binary)
    }

    fn change(binary: &Path, body: &[u8]) {
        std::fs::write(binary, body).unwrap();
        // A new length, so the digest cache cannot mistake it for the old file.
        CACHE.lock().unwrap().remove(binary);
    }

    #[test]
    fn an_unsealed_machine_is_warned_about_but_not_tampered() {
        let (_d, integrity, _c, _b) = world();
        let problems = integrity.check();
        assert_eq!(problems, vec!["not sealed on this machine yet (run: clite-rust integrity seal)"]);
        assert!(!tampered(&problems));
        let (lines, code) = status_report(&integrity);
        assert_eq!((lines[0].as_str(), code), ("Warning:", 0));
    }

    #[test]
    fn a_change_after_the_seal_is_tampering_and_a_new_seal_accepts_it() {
        let (_d, integrity, _c, binary) = world();
        let record = integrity.seal("tester", NOW).unwrap();
        assert_eq!(record["by"], "tester");
        assert!(integrity.check().is_empty());
        assert_eq!(integrity.sealed_at(), Some(NOW));
        assert_eq!(status_report(&integrity).1, 0);
        change(&binary, b"fake-binary-not-real v2, rebuilt");
        assert_eq!(integrity.check(), vec!["clite-rust changed since it was sealed"]);
        assert_eq!(status_report(&integrity).1, 1);
        std::fs::remove_file(&binary).unwrap();
        assert_eq!(integrity.check(), vec!["clite-rust is missing"]);
    }

    #[tokio::test]
    async fn a_change_stops_the_loop_is_announced_once_and_a_new_seal_starts_it_again() {
        let (_d, integrity, channels, binary) = world();
        let told: Arc<Told> = Arc::default();
        let deliver: Arc<dyn Deliverer> = told.clone();
        // Unsealed: nothing to enforce.
        assert!(enforce_integrity(&integrity, &channels, Some(&deliver), NOW).await.is_empty());
        integrity.seal("tester", NOW).unwrap();
        assert!(enforce_integrity(&integrity, &channels, Some(&deliver), NOW).await.is_empty());

        change(&binary, b"fake-binary-not-real v2, tampered");
        let problems = enforce_integrity(&integrity, &channels, Some(&deliver), NOW + 60.0).await;
        assert_eq!(problems, vec!["clite-rust changed since it was sealed"]);
        let guard = guard_of(&channels);
        let stop = guard.stopped().unwrap();
        assert_eq!(stop["by"], INTEGRITY_STOPPER);
        assert!(stop["reason"].as_str().unwrap().starts_with("CRITICAL: crucial code changed"));
        {
            let told = told.0.lock().unwrap();
            assert_eq!(told.len(), 1);
            assert_eq!(told[0].0["deliver"], "telegram:9");
            assert!(told[0].1.contains("clite-rust integrity seal"));
        }
        let outbox = std::fs::read_to_string(channels.outbox_path()).unwrap();
        assert!(outbox.contains("C-lite CRITICAL: crucial code changed"));
        let audit = std::fs::read_to_string(guard.audit_path()).unwrap();
        assert!(audit.contains("integrity_violation"));

        // The same change is not announced twice.
        enforce_integrity(&integrity, &channels, Some(&deliver), NOW + 120.0).await;
        assert_eq!(told.0.lock().unwrap().len(), 1);

        // A person seals the new binary: the alarm's stop is lifted.
        integrity.seal("tester", NOW + 180.0).unwrap();
        assert_eq!(
            after_seal(&integrity, &guard, "tester", NOW + 180.0),
            "The loop the integrity alarm had stopped runs again."
        );
        assert!(guard.stopped().is_none());
        assert!(!channels.directory.join(INTEGRITY_ALERT).exists());
    }

    #[test]
    fn a_seal_does_not_lift_a_stop_someone_else_engaged() {
        let (_d, integrity, channels, _b) = world();
        let guard = guard_of(&channels);
        guard.engage("a person stopped it", "user", NOW);
        integrity.seal("tester", NOW).unwrap();
        let said = after_seal(&integrity, &guard, "tester", NOW);
        assert!(said.starts_with("The loop is still stopped (a person stopped it)"), "{said}");
        assert!(guard.stopped().is_some());
    }
}
