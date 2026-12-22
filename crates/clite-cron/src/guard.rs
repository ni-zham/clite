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

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use clite_core::Config;
use clite_core::io::{read_json, read_tail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{items, keep_last, list_mut, object_mut, try_change};

pub const KEEP_DAYS: usize = 14;
pub const RECENT_RUNS: usize = 50;
/// Guards the stop switch, the ledger and the audit log.
const LOCK: &str = ".guard.lock";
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

/// The last whole line of the log at `path`, and what follows it: a line without its end.
fn end_of(path: &Path) -> std::io::Result<(String, Vec<u8>)> {
    let mut most = 64 * 1024;
    loop {
        let (tail, all) = read_tail(path, most)?;
        let end = tail.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        let whole = String::from_utf8_lossy(&tail[..end]);
        let whole = whole.trim_end();
        let line = whole.rsplit('\n').next().unwrap_or("");
        // The start of the line is only known to be here when something comes before it.
        if all || line.len() < whole.len() {
            return Ok((line.to_string(), tail[end..].to_vec()));
        }
        most *= 8;
    }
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

    fn lock(&self) -> std::io::Result<clite_core::FileLock> {
        clite_core::FileLock::acquire(&self.directory.join(LOCK))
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

    /// The stop record when unattended work is stopped; it also is when that cannot be told.
    pub fn stopped(&self) -> Option<Value> {
        let path = self.stop_path();
        if !path.try_exists().unwrap_or(true) {
            return None;
        }
        // A `STOP` that somebody made by hand is as good as one of ours.
        let record = read_json::<Map<String, Value>>(&path).ok().flatten().filter(|r| !r.is_empty());
        Some(record.map_or_else(|| json!({"reason": "stopped", "at": null, "by": "?"}), Value::Object))
    }

    /// Stop unattended work. This has to succeed when little else does: without the lock when that
    /// cannot be had, and with an empty file when there is no room for a record.
    pub fn engage(&self, reason: &str, by: &str, now: f64) -> Value {
        let record = json!({"reason": reason, "at": now, "by": by});
        {
            let _lock = self.lock(); // so that a release under way does not take this one with it
            let path = self.stop_path();
            let written =
                crate::write_json(&path, &record).or_else(|_| std::fs::File::create(&path).map(drop));
            if let Err(e) = written {
                tracing::error!("unattended work is NOT stopped, {} was not written: {e}", path.display());
            }
        }
        self.audit("stop", now, json!({"reason": reason, "by": by}));
        tracing::warn!("unattended work stopped by {by}: {reason}");
        record
    }

    /// Let unattended work go on; `false` when it was not stopped, or still is. The failures and
    /// refusals that tripped it have been seen, and do not count again.
    pub fn release(&self, by: &str, now: f64) -> bool {
        {
            let Ok(_lock) = self.lock() else { return false };
            if let Err(e) = std::fs::remove_file(self.stop_path()) {
                if e.kind() != ErrorKind::NotFound {
                    tracing::error!("{} was not removed: {e}", self.stop_path().display());
                }
                return false;
            }
        }
        try_change(&self.ledger_path(), LOCK, |ledger: &mut Map<String, Value>| ledger.remove("recent"));
        self.audit("start", now, json!({"by": by}));
        true
    }

    // ── budgets ──────────────────────────────────────────────────────────────────────────

    /// Today's totals: tokens, cost_usd, runs, failures, denied.
    pub fn today(&self, now: f64) -> Value {
        let mut base = json!({"tokens": 0, "cost_usd": 0.0, "runs": 0, "failures": 0, "denied": 0});
        let ledger: Map<String, Value> = crate::load(&self.ledger_path());
        if let Some(entry) = ledger.get("days").and_then(|d| d.get(day(now))).and_then(Value::as_object) {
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
        if (self.limits.max_tokens_per_day > 0 || self.limits.max_cost_per_day > 0.0)
            && let Err(e) = read_json::<Value>(&self.ledger_path())
            && e.kind() != ErrorKind::InvalidData
        {
            return Some(format!("the daily budget cannot be checked: {e}"));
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
        let accounted = try_change(&self.ledger_path(), LOCK, |ledger: &mut Map<String, Value>| {
            let days = object_mut(ledger, "days");
            let entry = object_mut(days, &day(now));
            for (what, n) in
                [("tokens", tokens), ("runs", 1), ("failures", u64::from(failed)), ("denied", denied)]
            {
                let before = entry.get(what).and_then(Value::as_u64).unwrap_or(0);
                entry.insert(what.into(), json!(before + n));
            }
            let before = entry.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
            let cost = ((before + cost_usd) * 1e6).round() / 1e6;
            entry.insert("cost_usd".into(), json!(cost));
            let mut dates: Vec<String> = days.keys().cloned().collect();
            dates.sort();
            for old in dates.iter().take(dates.len().saturating_sub(KEEP_DAYS)) {
                days.remove(old);
            }
            let recent = list_mut(ledger, "recent");
            recent.push(json!({"at": now, "task": task_id, "failed": failed, "denied": denied}));
            keep_last(recent, RECENT_RUNS);
            (items(ledger, "recent").to_vec(), cost)
        });
        let (recent, spent) = accounted.unwrap_or_default();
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

    /// Append one event, chained to the previous line by hash. Never fails the caller.
    pub fn audit(&self, event: &str, now: f64, data: Value) {
        let mut record = Map::new();
        record.insert("at".into(), json!(now));
        record.insert("event".into(), json!(event));
        if let Value::Object(extra) = data {
            record.extend(extra);
        }
        if let Err(e) = self.lock().and_then(|_lock| self.append(record)) {
            tracing::warn!("could not write the autonomy audit log: {e}");
        }
    }

    fn append(&self, mut record: Map<String, Value>) -> std::io::Result<()> {
        let path = self.audit_path();
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        let (mut last, rest) = end_of(&path)?;
        let mut line = String::new();
        match String::from_utf8(rest) {
            Ok(rest) if rest.is_empty() => {}
            Ok(rest) if serde_json::from_str::<Value>(&rest).is_ok() => {
                last = rest; // only its end is missing
                line.push('\n');
            }
            rest => {
                // What a crash or a full disk cut short. With the next line behind it, neither
                // could be read, and the log would never verify again.
                let cut = rest.map_or_else(|e| e.into_bytes().len(), |rest| rest.len()) as u64;
                tracing::warn!("the last line of {} was cut short; it is taken off", path.display());
                std::fs::OpenOptions::new().write(true).open(&path)?.set_len(log.metadata()?.len() - cut)?;
            }
        }
        let previous = serde_json::from_str::<Value>(&last)
            .ok()
            .and_then(|v| v.get("hash").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| GENESIS.into());
        let hash = digest(&previous, &Value::Object(record.clone()));
        record.insert("prev".into(), json!(previous));
        record.insert("hash".into(), json!(hash));
        line.push_str(&py_json(&Value::Object(record), false));
        line.push('\n');
        log.write_all(line.as_bytes()) // in one piece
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
        // A person has looked at those failures: one more is not the sixth in a row.
        assert_eq!(g.record_run("t6", "failed", 0, 0.0, now), None);
        assert!(g.stopped().is_none());
        assert!(!g.release("cli", now), "it was not stopped");
        assert!(g.verify_audit().0);
    }

    #[test]
    fn refusals_that_were_seen_do_not_stop_the_loop_again() {
        let (_d, g) = guard(Limits { tripwire_failures: 5, tripwire_denials: 3, ..Limits::default() });
        assert!(g.record_run_denied("t1", "done", 0, 0.0, 3, 100.0).is_some());
        assert!(g.release("cli", 200.0));
        assert_eq!(g.record_run_denied("t2", "done", 0, 0.0, 1, 300.0), None);
        assert!(g.stopped().is_none());
    }

    #[test]
    fn a_line_cut_short_does_not_spoil_the_log() {
        let (_d, g) = guard(Limits::default());
        g.audit("one", 1.0, json!({}));
        g.audit("two", 2.0, json!({}));
        // A crash in the middle of the third.
        let mut text = std::fs::read_to_string(g.audit_path()).unwrap();
        text.push_str("{\"at\": 3.0, \"event\": \"th");
        std::fs::write(g.audit_path(), &text).unwrap();
        g.audit("four", 4.0, json!({}));
        assert_eq!(g.verify_audit(), (true, 3, String::new()));
        // Only the newline is missing, as an editor may leave it: nothing is lost.
        let text = std::fs::read_to_string(g.audit_path()).unwrap();
        std::fs::write(g.audit_path(), text.trim_end()).unwrap();
        g.audit("five", 5.0, json!({}));
        assert_eq!(g.verify_audit(), (true, 4, String::new()));
    }

    #[test]
    fn the_end_of_a_long_log_is_found_without_reading_it_all() {
        let (_d, g) = guard(Limits::default());
        g.audit("long", 1.0, json!({"text": "x".repeat(70_000)}));
        g.audit("next", 2.0, json!({}));
        g.audit("last", 3.0, json!({}));
        assert_eq!(g.verify_audit(), (true, 3, String::new()));
        std::fs::write(g.audit_path(), "\n\n").unwrap();
        assert_eq!(end_of(&g.audit_path()).unwrap(), (String::new(), Vec::new()));
    }

    #[test]
    fn many_writers_keep_one_chain_and_one_ledger() {
        let (_d, g) = guard(Limits { tripwire_failures: 1000, ..Limits::default() });
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let g = g.clone();
                scope.spawn(move || {
                    for run in 0..10 {
                        g.record_run(&format!("t{worker}-{run}"), "done", 10, 0.01, 1000.0);
                    }
                });
            }
        });
        let today = g.today(1000.0);
        assert_eq!((today["runs"].as_u64(), today["tokens"].as_u64()), (Some(40), Some(400)));
        assert_eq!(g.verify_audit(), (true, 40, String::new()));
    }

    #[test]
    fn the_stop_switch_holds_when_little_else_does() {
        let (_d, g) = guard(Limits { max_tokens_per_day: 10, ..Limits::default() });
        // Made by hand, and empty.
        std::fs::write(g.stop_path(), "").unwrap();
        assert_eq!(g.stopped().unwrap()["reason"], "stopped");
        std::fs::remove_file(g.stop_path()).unwrap();
        // The lock cannot be had: it is stopped all the same.
        let _ = std::fs::remove_file(g.directory.join(LOCK));
        std::fs::create_dir(g.directory.join(LOCK)).unwrap();
        g.engage("the operator said so", "op", 1.0);
        assert_eq!(g.stopped().unwrap()["reason"], "the operator said so");
        assert!(!g.release("op", 2.0), "not without the lock");
        assert!(g.stopped().is_some());
        std::fs::remove_dir(g.directory.join(LOCK)).unwrap();
        assert!(g.release("op", 3.0));
        // A budget that cannot be checked is not one that was not spent.
        let _ = std::fs::remove_file(g.ledger_path());
        std::fs::create_dir(g.ledger_path()).unwrap();
        assert!(g.blocked(4.0).unwrap().contains("cannot be checked"));
    }
}
