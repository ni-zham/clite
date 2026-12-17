//! Idempotent retries: an action that changed the outside world is not done twice (port of
//! `cron/effects.py`).
//!
//! A task that crashed halfway, or whose answer was rejected, runs again from the start, and
//! the model would happily send the same message, schedule the same job or click the same
//! "Pay" a second time. Each task therefore keeps a ledger of its outward actions
//! (`task["effects"]`):
//!
//! * an **outward action** is a call that reaches past the workspace and cannot simply be done
//!   again: `send_message`, `send_file`, a `cronjob` change, queueing work with `agent_task`,
//!   and browser clicks or typing ([`outward`]);
//! * when one succeeds, its key (the tool and its exact arguments) is written to the ledger at
//!   once, so a crash right after it still leaves the mark;
//! * in a later run of the same task (a retry, a resume after a crash or a stop, a climb to a
//!   stronger model), the identical call is skipped: the model gets "already done in run N"
//!   with the earlier result, and the skip is in the audit log.
//!
//! Within one run nothing is skipped: repeating a call there is the model's own choice.
//! Commands in the terminal are not tracked: whether `curl -X POST` is safe to repeat cannot be
//! read from its text, so a task that needs that should check before acting.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use clite_core::approval::ToolGate;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::autonomy::Clock;
use crate::guard::{Guard, py_json};
use crate::tasks::{Task, TaskQueue, clip, id, int};

const BROWSER_ACTIONS: &[&str] = &["click", "type", "press", "select", "fill", "submit"];

/// Whether a call reaches past the workspace and must not be repeated by a later run.
pub fn outward(name: &str, args: &Value) -> bool {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    match name {
        "send_message" | "send_file" => true,
        "cronjob" => !matches!(action, "" | "list"),
        "agent_task" => matches!(action, "add" | "goal_add"),
        "browser" => BROWSER_ACTIONS.contains(&action),
        _ => false,
    }
}

/// The ledger key of a call: the first 24 hex digits of the SHA-256 of
/// `json.dumps({"tool": name, "args": args}, sort_keys=True, ensure_ascii=False)`.
pub fn effect_key(name: &str, args: &Value) -> String {
    let args = if args.is_null() { json!({}) } else { args.clone() };
    let body = py_json(&json!({"tool": name, "args": args}), true);
    let digest = Sha256::digest(body.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect::<String>()[..24].to_string()
}

fn local_hm(ts: f64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
        .format("%H:%M")
        .to_string()
}

/// The outward actions of one task, across its runs.
pub struct EffectLedger {
    pub task_id: String,
    worker: String,
    queue: TaskQueue,
    guard: Guard,
    clock: Clock,
    /// Runs, not attempts: an attempt handed back (a stop, a climb to a stronger model) is not
    /// counted, but what that run did outside still happened.
    pub run: i64,
    earlier: HashMap<String, Value>,
    skipped: AtomicU64,
}

impl EffectLedger {
    pub fn new(task: &Task, worker: &str, queue: TaskQueue, guard: Guard, clock: Clock) -> Self {
        let run = match int(task, "runs") {
            0 => match int(task, "attempts") {
                0 => 1,
                a => a,
            },
            r => r,
        };
        let earlier = task
            .get("effects")
            .and_then(Value::as_object)
            .map(|effects| {
                effects
                    .iter()
                    .filter(|(_, entry)| entry.is_object())
                    .filter(|(_, entry)| {
                        let entry = entry.as_object().unwrap();
                        let done_in = entry
                            .get("run")
                            .and_then(Value::as_i64)
                            .filter(|r| *r != 0)
                            .or_else(|| entry.get("attempt").and_then(Value::as_i64))
                            .unwrap_or(0);
                        done_in < run
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        EffectLedger {
            task_id: id(task).to_string(),
            worker: worker.to_string(),
            queue,
            guard,
            clock,
            run,
            earlier,
            skipped: AtomicU64::new(0),
        }
    }

    /// Calls skipped so far because an earlier run did them.
    pub fn skipped(&self) -> u64 {
        self.skipped.load(Ordering::SeqCst)
    }

    /// `Some(note)` when an earlier run of this task already made this outward call.
    pub fn gate(&self, name: &str, args: &Value) -> Option<String> {
        if !outward(name, args) {
            return None;
        }
        let entry = self.earlier.get(&effect_key(name, args))?;
        self.skipped.fetch_add(1, Ordering::SeqCst);
        let when = local_hm(entry.get("at").and_then(Value::as_f64).unwrap_or(0.0));
        let done_in = entry.get("run").filter(|r| !r.is_null()).or_else(|| entry.get("attempt")).cloned();
        self.guard.audit(
            "effect_skipped",
            (self.clock)(),
            json!({"task": self.task_id, "tool": name, "run": self.run, "done_in": done_in}),
        );
        let done_in = done_in.map(|d| d.to_string()).unwrap_or_else(|| "None".into());
        let result = entry.get("result").and_then(Value::as_str).unwrap_or("");
        Some(format!(
            "Already done in run {done_in} of this task (at {when}), so it was not repeated. \
             Its result then: {} Continue from there.",
            clip(result, 300)
        ))
    }

    /// Note a successful outward call at once.
    pub fn complete(&self, name: &str, args: &Value, result: &str) {
        let head: String = result.chars().take(200).collect();
        if !outward(name, args) || head.contains("\"error\"") {
            return;
        }
        self.queue.record_effect(
            &self.task_id,
            &self.worker,
            &effect_key(name, args),
            json!({"tool": name, "run": self.run, "at": (self.clock)(), "result": clip(result, 500)}),
        );
    }
}

impl ToolGate for EffectLedger {
    fn before(&self, name: &str, args: &Value) -> Option<String> {
        self.gate(name, args)
    }

    fn after(&self, name: &str, args: &Value, result: &str) {
        self.complete(name, args, result);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::guard::Limits;
    use crate::tasks::NewTask;

    fn setup() -> (tempfile::TempDir, TaskQueue, Guard, Clock) {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("cron/autonomy");
        let queue = TaskQueue::new(&directory);
        let guard = Guard::new(&directory, Limits::default());
        (dir, queue, guard, Arc::new(|| 1000.0))
    }

    #[test]
    fn what_counts_as_an_outward_action() {
        assert!(outward("send_message", &json!({"target": "telegram:7", "text": "hi"})));
        assert!(outward("cronjob", &json!({"action": "create"})));
        assert!(!outward("cronjob", &json!({"action": "list"})));
        assert!(outward("agent_task", &json!({"action": "add"})));
        assert!(!outward("agent_task", &json!({"action": "list"})));
        assert!(outward("browser", &json!({"action": "click"})));
        assert!(!outward("browser", &json!({"action": "open"})));
        assert!(!outward("read_file", &json!({"path": "x"})));
        assert!(!outward("terminal", &json!({"command": "ls"})));
        assert_eq!(
            effect_key("send_message", &json!({"a": 1, "b": 2})),
            effect_key("send_message", &json!({"b": 2, "a": 1}))
        );
    }

    #[test]
    fn keys_match_the_python_build() {
        // hashlib.sha256(json.dumps({"tool": "send_message", "args": {"target": "t", "text": "hi"}},
        //     sort_keys=True, ensure_ascii=False).encode()).hexdigest()[:24]
        let body = r#"{"args": {"target": "t", "text": "hi"}, "tool": "send_message"}"#;
        let expected: String =
            Sha256::digest(body.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..24]
                .into();
        assert_eq!(effect_key("send_message", &json!({"target": "t", "text": "hi"})), expected);
    }

    #[test]
    fn the_same_call_twice_within_one_run_is_not_skipped() {
        let (_d, queue, guard, clock) = setup();
        let task = queue.add(NewTask::new("x"), 1.0).unwrap().unwrap();
        let claimed = queue.claim("w", 600.0, 2.0).unwrap().unwrap();
        let ledger = EffectLedger::new(&claimed, "w", queue.clone(), guard.clone(), clock.clone());
        let args = json!({"target": "telegram:7", "text": "hello"});
        ledger.complete("send_message", &args, r#"{"ok": true}"#);
        assert!(ledger.gate("send_message", &args).is_none());
        let mut stored = queue.get(id(&task)).unwrap();
        stored.insert("runs".into(), json!(2));
        let resumed = EffectLedger::new(&stored, "w", queue.clone(), guard.clone(), clock);
        assert!(resumed.gate("send_message", &args).unwrap().contains("Already done in run 1"));
        assert_eq!(resumed.skipped(), 1);
        let other = json!({"target": "telegram:7", "text": "a different message"});
        assert!(resumed.gate("send_message", &other).is_none());
        let log = std::fs::read_to_string(guard.audit_path()).unwrap();
        assert!(log.contains("\"effect_skipped\""));
    }

    #[test]
    fn a_failed_call_is_not_recorded() {
        let (_d, queue, guard, clock) = setup();
        let task = queue.add(NewTask::new("x"), 1.0).unwrap().unwrap();
        let claimed = queue.claim("w", 600.0, 2.0).unwrap().unwrap();
        let ledger = EffectLedger::new(&claimed, "w", queue.clone(), guard, clock);
        ledger.complete("send_message", &json!({"text": "hi"}), r#"{"error": "no such chat"}"#);
        ledger.complete("read_file", &json!({"path": "x"}), "content");
        assert!(queue.get(id(&task)).unwrap().get("effects").is_none());
    }

    #[test]
    fn a_run_handed_back_still_counts_for_the_ledger() {
        let (_d, queue, guard, clock) = setup();
        let task = queue.add(NewTask::new("x"), 1.0).unwrap().unwrap();
        let first = queue.claim("w", 600.0, 2.0).unwrap().unwrap();
        let args = json!({"target": "t", "text": "hi"});
        EffectLedger::new(&first, "w", queue.clone(), guard.clone(), clock.clone()).complete(
            "send_message",
            &args,
            r#"{"ok": true}"#,
        );
        queue.release(id(&task), "w", "climbing", 3.0).unwrap();
        let second = queue.claim("w", 600.0, 4.0).unwrap().unwrap();
        assert_eq!(int(&second, "attempts"), int(&first, "attempts"));
        assert_eq!(int(&second, "runs"), 2);
        let ledger = EffectLedger::new(&second, "w", queue, guard, clock);
        assert!(ledger.gate("send_message", &args).unwrap().contains("Already done in run 1"));
    }
}
