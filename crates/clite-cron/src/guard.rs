//! Guardrails for unattended work (part of `cron/guard.py`), kept in files under
//! `<home>/cron/autonomy` so several processes share them:
//!
//! * the stop switch, a `STOP` file: while it exists no goal review starts;
//! * the daily ledger, `usage.json`: tokens and estimated cost of every unattended run, with
//!   the budget levels `normal`, `economy` (70 %), `lean` (85 %), `finishing` (95 %) and
//!   `blocked` (100 %) of `autonomy.max_tokens_per_day` / `autonomy.max_cost_per_day`;
//! * tripwires: several failed runs in a row, or the day's cost spent, engage the stop switch;
//! * the audit log, `audit.jsonl`: each line carries the hash of the line before it, so a
//!   removed or edited line shows (`verify_audit`). The hashes are computed exactly as the
//!   Python build computes them, so one log can be written by both.

use std::io::Write;
use std::path::PathBuf;

use clite_core::Config;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::write_json;

pub const KEEP_DAYS: usize = 14;
pub const RECENT_RUNS: usize = 50;
const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// (level, fraction of the daily budget from which it applies), mildest first.
pub const BUDGET_LEVELS: &[(&str, f64)] =
    &[("normal", 0.0), ("economy", 0.70), ("lean", 0.85), ("finishing", 0.95), ("blocked", 1.0)];

/// Whether budget `level` is `floor` or tighter.
pub fn at_least(level: &str, floor: &str) -> bool {
    let index = |l: &str| BUDGET_LEVELS.iter().position(|(n, _)| *n == l).unwrap_or(0);
    index(level) >= index(floor)
}

/// `json.dumps(value, sort_keys=..., ensure_ascii=False)` with Python's default separators.
pub fn py_json(value: &Value, sort_keys: bool) -> String {
    let mut out = String::new();
    write_py(value, sort_keys, &mut out);
    out
}

fn write_py(value: &Value, sort: bool, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py(item, sort, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            if sort {
                keys.sort();
            }
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap());
                out.push_str(": ");
                write_py(&map[k], sort, out);
            }
            out.push('}');
        }
        other => out.push_str(&serde_json::to_string(other).unwrap()),
    }
}

fn digest(previous: &str, record: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(previous.as_bytes());
    hasher.update(py_json(record, true).as_bytes());
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn day(ts: f64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string()
}

/// The limits that shape unattended work, read from the config.
#[derive(Debug, Clone, Default)]
pub struct Limits {
    pub max_tokens_per_day: u64,
    pub max_cost_per_day: f64,
    pub tripwire_failures: u64,
    /// Commands refused by approval rules within an hour that stop the loop (`0`: off).
    pub tripwire_denials: u64,
}

impl Limits {
    pub fn from_config(config: &Config) -> Self {
        Limits {
            max_tokens_per_day: config.get_u64("autonomy.max_tokens_per_day").unwrap_or(0),
            max_cost_per_day: config.get_f64("autonomy.max_cost_per_day").unwrap_or(0.0),
            // Never off: a person must look after this many failures in a row.
            tripwire_failures: config.get_u64("autonomy.tripwire_failures").filter(|n| *n > 0).unwrap_or(5),
            tripwire_denials: config.get_u64("autonomy.tripwire_denials").filter(|n| *n > 0).unwrap_or(5),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Guard {
    pub directory: PathBuf,
    pub limits: Limits,
}

impl Guard {
    pub fn new(directory: impl Into<PathBuf>, limits: Limits) -> Self {
        Guard { directory: directory.into(), limits }
    }

    /// `<home>/cron/autonomy`, with the limits from `config`.
    pub fn for_home(paths: &clite_core::Paths, config: &Config) -> Self {
        Guard::new(crate::cron_dir(paths).join("autonomy"), Limits::from_config(config))
    }

    fn lock(&self) -> std::io::Result<clite_state::FileLock> {
        clite_state::FileLock::acquire(&self.directory.join(".guard.lock"))
    }
    fn stop_path(&self) -> PathBuf {
        self.directory.join("STOP")
    }
    fn ledger_path(&self) -> PathBuf {
        self.directory.join("usage.json")
    }
    pub fn audit_path(&self) -> PathBuf {
        self.directory.join("audit.jsonl")
    }

    // ── stop switch ──────────────────────────────────────────────────────────────────────

    /// The stop record when unattended work is stopped.
    pub fn stopped(&self) -> Option<Value> {
        if !self.stop_path().exists() {
            return None;
        }
        let data: Value = std::fs::read_to_string(self.stop_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        Some(if data.as_object().is_some_and(|m| !m.is_empty()) {
            data
        } else {
            json!({"reason": "stopped", "at": null, "by": "?"})
        })
    }

    pub fn engage(&self, reason: &str, by: &str, now: f64) -> Value {
        let record = json!({"reason": reason, "at": now, "by": by});
        if let Ok(_lock) = self.lock() {
            let _ = write_json(&self.stop_path(), &record);
        }
        self.audit("stop", now, json!({"reason": reason, "by": by}));
        tracing::warn!("unattended work stopped by {by}: {reason}");
        record
    }

    pub fn release(&self, by: &str, now: f64) -> bool {
        {
            let Ok(_lock) = self.lock() else { return false };
            if !self.stop_path().exists() || std::fs::remove_file(self.stop_path()).is_err() {
                return false;
            }
        }
        self.audit("start", now, json!({"by": by}));
        true
    }

    // ── budgets ──────────────────────────────────────────────────────────────────────────

    fn ledger(&self) -> Value {
        let mut data: Value = std::fs::read_to_string(self.ledger_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        if !data["days"].is_object() {
            data["days"] = json!({});
        }
        if !data["recent"].is_array() {
            data["recent"] = json!([]);
        }
        data
    }

    /// Today's totals: tokens, cost_usd, runs, failures, denied.
    pub fn today(&self, now: f64) -> Value {
        let mut base = json!({"tokens": 0, "cost_usd": 0.0, "runs": 0, "failures": 0, "denied": 0});
        if let Some(entry) = self.ledger()["days"].get(day(now)).and_then(Value::as_object) {
            for (k, v) in entry {
                base[k] = v.clone();
            }
        }
        base
    }

    /// The larger of today's token and cost use, as a fraction of its daily limit.
    pub fn budget_used(&self, now: f64) -> f64 {
        let today = self.today(now);
        let mut used: f64 = 0.0;
        if self.limits.max_tokens_per_day > 0 {
            used = used.max(today["tokens"].as_f64().unwrap_or(0.0) / self.limits.max_tokens_per_day as f64);
        }
        if self.limits.max_cost_per_day > 0.0 {
            used = used.max(today["cost_usd"].as_f64().unwrap_or(0.0) / self.limits.max_cost_per_day);
        }
        used
    }

    pub fn budget_level(&self, now: f64) -> &'static str {
        let used = self.budget_used(now);
        BUDGET_LEVELS.iter().rev().find(|(_, t)| used >= *t).map(|(l, _)| *l).unwrap_or("normal")
    }

    /// Why nothing new may start now, or `None`.
    pub fn blocked(&self, now: f64) -> Option<String> {
        if let Some(stop) = self.stopped() {
            return Some(format!("stopped: {}", stop["reason"].as_str().unwrap_or("stopped")));
        }
        if let Some(state) = crate::channels::degraded(&self.directory) {
            let reason = state.get("reason").and_then(Value::as_str).unwrap_or("");
            return Some(format!("degraded: the operator cannot be reached ({reason})"));
        }
        if at_least(self.budget_level(now), "finishing") {
            return Some(format!(
                "daily budget at {:.0}%: running work finishes, nothing new starts",
                self.budget_used(now) * 100.0
            ));
        }
        None
    }

    /// Account one finished run; returns the tripwire it set off, if any.
    pub fn record_run(
        &self,
        task_id: &str,
        status: &str,
        tokens: u64,
        cost_usd: f64,
        now: f64,
    ) -> Option<String> {
        self.record_run_denied(task_id, status, tokens, cost_usd, 0, now)
    }

    /// [`Guard::record_run`] for a run that also had `denied` operations refused by the
    /// approval rules (a tripwire of its own: `autonomy.tripwire_denials` within an hour).
    pub fn record_run_denied(
        &self,
        task_id: &str,
        status: &str,
        tokens: u64,
        cost_usd: f64,
        denied: u64,
        now: f64,
    ) -> Option<String> {
        let failed =
            !matches!(status, "done" | "ok" | "escalated" | "stale" | "planned" | "stopped" | "climbing");
        let (recent, spent) = {
            let Ok(_lock) = self.lock() else { return None };
            let mut data = self.ledger();
            let key = day(now);
            let days = data["days"].as_object_mut().unwrap();
            let entry = days.entry(key).or_insert_with(
                || json!({"tokens": 0, "cost_usd": 0.0, "runs": 0, "failures": 0, "denied": 0}),
            );
            let add = |e: &mut Value, k: &str, n: u64| e[k] = json!(e[k].as_u64().unwrap_or(0) + n);
            add(entry, "tokens", tokens);
            add(entry, "runs", 1);
            add(entry, "failures", u64::from(failed));
            add(entry, "denied", denied);
            let cost = ((entry["cost_usd"].as_f64().unwrap_or(0.0) + cost_usd) * 1e6).round() / 1e6;
            entry["cost_usd"] = json!(cost);
            let mut keys: Vec<String> = days.keys().cloned().collect();
            keys.sort();
            for old in keys.iter().take(keys.len().saturating_sub(KEEP_DAYS)) {
                days.remove(old);
            }
            let recent = data["recent"].as_array_mut().unwrap();
            recent.push(json!({"at": now, "task": task_id, "failed": failed, "denied": denied}));
            let excess = recent.len().saturating_sub(RECENT_RUNS);
            recent.drain(..excess);
            let snapshot = recent.clone();
            let _ = write_json(&self.ledger_path(), &data);
            (snapshot, cost)
        };
        self.audit(
            "run",
            now,
            json!({"task": task_id, "status": status, "tokens": tokens, "cost_usd": cost_usd, "denied": denied}),
        );
        let streak =
            recent.iter().rev().take_while(|r| r["failed"].as_bool().unwrap_or(false)).count() as u64;
        let refused: u64 = recent
            .iter()
            .filter(|r| now - r["at"].as_f64().unwrap_or(0.0) <= 3600.0)
            .map(|r| r["denied"].as_u64().unwrap_or(0))
            .sum();
        let reason = if streak >= self.limits.tripwire_failures {
            Some(format!("{streak} task runs failed in a row"))
        } else if self.limits.tripwire_denials > 0 && refused >= self.limits.tripwire_denials {
            Some(format!("{refused} commands were refused by approval rules within an hour"))
        } else if self.limits.max_cost_per_day > 0.0 && spent >= self.limits.max_cost_per_day {
            Some(format!("the daily cost budget (${:.2}) is spent", self.limits.max_cost_per_day))
        } else {
            None
        };
        if let Some(reason) = &reason
            && self.stopped().is_none()
        {
            self.engage(reason, "tripwire", now);
        }
        reason
    }

    // ── audit log ────────────────────────────────────────────────────────────────────────

    fn last_hash(&self) -> String {
        let Ok(text) = std::fs::read_to_string(self.audit_path()) else { return GENESIS.into() };
        text.lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .and_then(|l| serde_json::from_str::<Value>(l).ok())
            .and_then(|v| v.get("hash").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| GENESIS.into())
    }

    /// Append one event, chained to the previous line by hash. Never fails the caller.
    pub fn audit(&self, event: &str, now: f64, data: Value) {
        let mut record = Map::new();
        record.insert("at".into(), json!(now));
        record.insert("event".into(), json!(event));
        if let Value::Object(extra) = data {
            record.extend(extra);
        }
        let Ok(_lock) = self.lock() else { return };
        let previous = self.last_hash();
        let hash = digest(&previous, &Value::Object(record.clone()));
        record.insert("prev".into(), json!(previous));
        record.insert("hash".into(), json!(hash));
        let line = py_json(&Value::Object(record), false);
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.audit_path())
            .and_then(|mut f| writeln!(f, "{line}"));
        if let Err(e) = written {
            tracing::warn!("could not write the autonomy audit log: {e}");
        }
    }

    /// `(intact, events, problem)`: re-derive every hash from the start of the log.
    pub fn verify_audit(&self) -> (bool, usize, String) {
        let Ok(text) = std::fs::read_to_string(self.audit_path()) else { return (true, 0, String::new()) };
        let mut previous = GENESIS.to_string();
        let mut count = 0;
        for (index, raw) in text.lines().enumerate() {
            let number = index + 1;
            if raw.trim().is_empty() {
                continue;
            }
            let Ok(Value::Object(mut line)) = serde_json::from_str::<Value>(raw) else {
                return (false, count, format!("line {number} is not JSON"));
            };
            let stored = line.remove("hash");
            let prev = line.remove("prev");
            if prev.as_ref().and_then(Value::as_str) != Some(previous.as_str()) {
                return (
                    false,
                    count,
                    format!(
                        "line {number} does not follow line {} (a line was removed or reordered)",
                        number - 1
                    ),
                );
            }
            let expected = digest(&previous, &Value::Object(line));
            if stored.as_ref().and_then(Value::as_str) != Some(expected.as_str()) {
                return (false, count, format!("line {number} was modified"));
            }
            previous = expected;
            count += 1;
        }
        (true, count, String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(limits: Limits) -> (tempfile::TempDir, Guard) {
        let dir = tempfile::tempdir().unwrap();
        let g = Guard::new(dir.path().join("autonomy"), limits);
        std::fs::create_dir_all(&g.directory).unwrap();
        (dir, g)
    }

    #[test]
    fn python_compatible_json_and_hash() {
        let v = json!({"b": 1, "a": [1.5, "é\n", null, true], "c": 1e16});
        assert_eq!(py_json(&v, true), r#"{"a": [1.5, "é\n", null, true], "b": 1, "c": 1e+16}"#);
        // sha256("0"*64 + '{"at": 1.0, "event": "x"}'), as hashlib computes it.
        let h = digest(GENESIS, &json!({"event": "x", "at": 1.0}));
        let mut hasher = Sha256::new();
        hasher.update(format!("{GENESIS}{{\"at\": 1.0, \"event\": \"x\"}}").as_bytes());
        let expected: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(h, expected);
    }

    #[test]
    fn audit_chain_detects_edits() {
        let (_d, g) = guard(Limits::default());
        g.audit("goal_add", 1.0, json!({"goal": "g1", "by": "cli"}));
        g.audit("goal_pause", 2.0, json!({"goal": "g1", "by": "cli"}));
        assert_eq!(g.verify_audit(), (true, 2, String::new()));
        let text = std::fs::read_to_string(g.audit_path()).unwrap().replace("goal_pause", "goal_resume");
        std::fs::write(g.audit_path(), text).unwrap();
        let (ok, count, problem) = g.verify_audit();
        assert!(!ok && count == 1 && problem.contains("line 2 was modified"));
    }

    #[test]
    fn budget_levels_and_tripwires() {
        let (_d, g) = guard(Limits {
            max_tokens_per_day: 1000,
            max_cost_per_day: 0.0,
            tripwire_failures: 3,
            tripwire_denials: 0,
        });
        let now = 1_767_261_600.0;
        assert_eq!(g.budget_level(now), "normal");
        g.record_run("t1", "ok", 750, 0.0, now);
        assert_eq!(g.budget_level(now), "economy");
        assert!(g.blocked(now).is_none());
        g.record_run("t2", "ok", 200, 0.0, now);
        assert_eq!(g.budget_level(now), "finishing");
        assert!(g.blocked(now).unwrap().contains("daily budget"));
        assert_eq!(g.today(now)["runs"], 2);
        g.record_run("t3", "failed", 0, 0.0, now);
        g.record_run("t4", "failed", 0, 0.0, now);
        assert!(g.stopped().is_none());
        assert_eq!(g.record_run("t5", "failed", 0, 0.0, now).as_deref(), Some("3 task runs failed in a row"));
        assert!(g.blocked(now).unwrap().starts_with("stopped: 3 task runs"));
        assert!(g.release("cli", now));
        assert!(g.stopped().is_none());
        assert!(g.verify_audit().0);
    }
}
