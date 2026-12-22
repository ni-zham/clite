//! The operator: the person unattended runs ask (port of `cron/operator.py`).
//!
//! `autonomy.mode` decides who approves a run's risky operations:
//!
//! * `manual` and `auto` (default): an operation the approval rules stop (a destructive
//!   command, a protected write) waits for the operator's yes;
//! * `full`: nothing is asked and every such operation is refused, so the run escalates
//!   instead. `full` needs the strict Docker sandbox ([`crate::settings`]).
//!
//! An approval request is stored in `cron/autonomy/operator.json` (the Python build's format),
//! written to the audit log and sent to `autonomy.escalate_to` with Allow/Refuse buttons. The
//! run waits until a person answers (a button, `ya <id>` / `tidak <id>` in the operator chat,
//! or `clite-rust tasks allow|deny <id>`), or the request expires and is refused.
//!
//! Fixed in code: the run's own process can never answer its requests. The approver below
//! only *asks*; answers come from [`OperatorBroker::answer`], which only the operator's
//! surfaces call, and a yes holds for that one operation (never for the session).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use clite_core::approval::{ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::guard::Guard;
use crate::scheduler::Deliverer;
use crate::tasks::clip;

/// `op:<request id>:yes|no`
pub const OPERATOR_PREFIX: &str = "op";
/// `oq:<task id>:default|cancel`
pub const QUESTION_PREFIX: &str = "oq";
/// `pp:<task id>:yes|no`
pub const PROPOSAL_PREFIX: &str = "pp";
/// `fb:<ref>:never` (see [`crate::feedback`]).
pub const FEEDBACK_PREFIX: &str = "fb";
/// Every button prefix a chat platform routes back to the operator handler.
pub const OPERATOR_PREFIXES: &[&str] = &["op:", "oq:", "pp:", "fb:"];

const KEEP: usize = 200;
pub const POLL: Duration = Duration::from_secs(2);

fn button(text: &str, data: String) -> Value {
    json!({"text": text, "callback_data": data})
}

pub fn approval_buttons(request_id: &str) -> Value {
    json!([[
        button("✅ Izinkan", format!("{OPERATOR_PREFIX}:{request_id}:yes")),
        button("❌ Tolak", format!("{OPERATOR_PREFIX}:{request_id}:no")),
    ]])
}

pub fn proposal_buttons(task_id: &str) -> Value {
    json!([[
        button("✅ Setujui", format!("{PROPOSAL_PREFIX}:{task_id}:yes")),
        button("❌ Tolak", format!("{PROPOSAL_PREFIX}:{task_id}:no")),
    ]])
}

pub fn question_buttons(task_id: &str, has_default: bool) -> Value {
    let mut row = vec![button("⏹ Batalkan tugas", format!("{QUESTION_PREFIX}:{task_id}:cancel"))];
    if has_default {
        row.insert(0, button("▶ Pakai default", format!("{QUESTION_PREFIX}:{task_id}:default")));
    }
    json!([row])
}

/// One line a person can approve or refuse.
pub fn describe_call(name: &str, args: &Value) -> String {
    let field = |k: &str| match args.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let first = |keys: &[&str]| keys.iter().map(|k| field(k)).find(|v| !v.is_empty()).unwrap_or_default();
    let detail = match name {
        "terminal" | "execute_code" | "process" => first(&["command", "code", "action"]),
        "write_file" | "patch" | "read_file" => field("path"),
        "browser" => format!("{} {}", field("action"), first(&["url", "text", "ref"])),
        "send_message" | "send_file" => {
            format!("to {}: {}", field("target"), clip(&first(&["text", "path"]), 120))
        }
        _ => args
            .as_object()
            .map(|m| {
                m.iter()
                    .take(3)
                    .map(|(k, v)| {
                        let v = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
                        format!("{k}={}", clip(&v, 60))
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
    };
    clip(&format!("{name}: {detail}"), 400)
}

const OWNER_RULE: &str = "\n\nSome decisions are always the user's, whatever the mode: money, legal matters, personal \
relationships, changes to production systems, anything irreversible. If the task turns into one, stop and \
ESCALATE with: what you know, what you do not know, 2-4 options, your recommendation and the risk; not an \
open question.";

/// What the run is told about who approves its actions.
pub fn guardrail_text(mode: &str) -> String {
    let head = match mode {
        "full" => {
            "## Nobody approves your actions in this run (full autonomy)\n\
             Destructive commands are refused by the harness. Never attempt anything irreversible or outside \
             the task: deleting data you did not create, overwriting history, dropping databases, spending \
             money, messaging people the task does not name. If such a step is truly needed, stop and \
             ESCALATE with the exact action and why."
        }
        "manual" => {
            "## Operations the approval rules stop wait for the operator (manual mode)\n\
             Plan so that you need few such operations; batch changes; if one is refused, do not retry it."
        }
        _ => {
            "## Destructive operations wait for the operator (auto mode)\n\
             Destructive operations (deleting or irreversibly overwriting files, data, history, accounts, \
             jobs or infrastructure) are held for a yes. If one is refused, do not retry it: find another \
             way or ESCALATE."
        }
    };
    format!("{head}{OWNER_RULE}")
}

// ── the request store ────────────────────────────────────────────────────────────────────

const LOCK: &str = ".operator.lock";

/// Pending approval requests, shared by every process of a home (file + lock).
#[derive(Debug, Clone)]
pub struct OperatorBroker {
    pub directory: PathBuf,
    pub path: PathBuf,
    guard: Guard,
}

impl OperatorBroker {
    /// The broker of the guard's directory (`<home>/cron/autonomy`); decisions are audited there.
    pub fn new(guard: Guard) -> Self {
        let directory = guard.directory.clone();
        OperatorBroker { path: directory.join("operator.json"), directory, guard }
    }

    fn read(&self) -> Vec<Value> {
        crate::load(&self.path)
    }

    fn change<R>(&self, f: impl FnOnce(&mut Vec<Value>) -> R) -> Option<R> {
        crate::try_change(&self.path, LOCK, |entries: &mut Vec<Value>| {
            let result = f(entries);
            while entries.len() > KEEP {
                // One that still waits goes last: a run stands behind it.
                let answered = entries.iter().position(|e| e["status"] != "pending");
                entries.remove(answered.unwrap_or(0));
            }
            result
        })
    }

    /// Ask for a yes to `what`. `None` when the request could not be kept: nobody could answer it.
    pub fn request(&self, task_id: &str, title: &str, what: &str, why: &str, now: f64) -> Option<Value> {
        let entry = json!({
            "id": &uuid::Uuid::new_v4().simple().to_string()[..6],
            "task_id": task_id,
            "title": clip(title, 120),
            "what": clip(what, 400),
            "why": clip(why, 200),
            "status": "pending",
            "created_at": now,
        });
        self.change(|entries| entries.push(entry.clone()))?;
        self.guard.audit(
            "approval_requested",
            now,
            json!({"request": entry["id"], "task": task_id, "what": entry["what"]}),
        );
        Some(entry)
    }

    /// Record the operator's answer; `None` when no pending request has that id.
    pub fn answer(&self, request_id: &str, approved: bool, by: &str, note: &str, now: f64) -> Option<Value> {
        let wanted = request_id.to_ascii_lowercase();
        let answered = self
            .change(|entries| {
                let entry =
                    entries.iter_mut().find(|e| e["id"] == wanted.as_str() && e["status"] == "pending")?;
                entry["status"] = json!(if approved { "approved" } else { "denied" });
                entry["answered_at"] = json!(now);
                entry["by"] = json!(by);
                entry["note"] = json!(clip(note, 300));
                Some(entry.clone())
            })
            .flatten()?;
        self.guard.audit(
            "approval_answered",
            now,
            json!({"request": answered["id"], "task": answered["task_id"], "status": answered["status"],
                   "by": by, "what": answered["what"]}),
        );
        Some(answered)
    }

    pub fn get(&self, request_id: &str) -> Option<Value> {
        self.read().into_iter().find(|e| e["id"] == request_id)
    }

    pub fn pending(&self) -> Vec<Value> {
        self.read().into_iter().filter(|e| e["status"] == "pending").collect()
    }

    /// Mark a still-pending request expired; `true` when it was pending.
    pub fn expire(&self, request_id: &str, now: f64) -> bool {
        let expired = self
            .change(|entries| {
                match entries.iter_mut().find(|e| e["id"] == request_id && e["status"] == "pending") {
                    Some(entry) => {
                        entry["status"] = json!("expired");
                        entry["answered_at"] = json!(now);
                        true
                    }
                    None => false,
                }
            })
            .unwrap_or(false);
        if expired {
            self.guard.audit("approval_expired", now, json!({"request": request_id}));
        }
        expired
    }

    /// Expire what `task_id` still waits for: the process that asked died, and nobody would
    /// hear the answer.
    pub fn expire_task(&self, task_id: &str, now: f64) {
        for entry in self.pending().iter().filter(|e| e["task_id"] == task_id) {
            self.expire(entry["id"].as_str().unwrap_or(""), now);
        }
    }

    /// Wait until the request is answered: `approved`, `denied` or `expired` (timed out,
    /// stopped, or gone).
    pub async fn wait(
        &self,
        request_id: &str,
        timeout: Duration,
        poll: Duration,
        stop: &CancellationToken,
    ) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut over = false;
        loop {
            let status = self.get(request_id).and_then(|e| e["status"].as_str().map(str::to_string));
            match status.as_deref() {
                Some("approved") | Some("denied") => return status.unwrap(),
                Some("pending") if !over => {}
                _ => return "expired".into(),
            }
            over = tokio::time::Instant::now() >= deadline || stop.is_cancelled();
            if over {
                if self.expire(request_id, crate::now()) {
                    return "expired".into();
                }
                continue; // it was answered in this very moment, and that counts
            }
            tokio::select! {
                _ = stop.cancelled() => {}
                _ = tokio::time::sleep(poll) => {}
            }
        }
    }
}

// ── one run's approver ───────────────────────────────────────────────────────────────────

/// A request somebody waits for. Dropped before the answer (the run was stopped meanwhile), it
/// expires: left open, the operator would allow something nobody does any more.
struct Waiting<'a> {
    broker: &'a OperatorBroker,
    id: &'a str,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.broker.expire(self.id, crate::now());
    }
}

/// The approver of one unattended task run: asks the operator in `manual`/`auto`, refuses in
/// `full`, and turns `clarify` into an escalation.
pub struct OperatorChannel {
    pub mode: String,
    pub task_id: String,
    pub title: String,
    /// `autonomy.escalate_to`.
    pub target: String,
    pub origin: Value,
    pub deliver: Option<Arc<dyn Deliverer>>,
    pub broker: OperatorBroker,
    pub timeout: Duration,
    pub poll: Duration,
    /// Cancelled when the loop stops: a waiting request expires at once.
    pub stop: CancellationToken,
    /// The operator chat is failing: asking there would only wait for nothing.
    pub degraded: bool,
    pub asked: AtomicU32,
    pub refused: AtomicU32,
    question: Mutex<Option<String>>,
}

impl OperatorChannel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: &str,
        task_id: &str,
        title: &str,
        target: &str,
        origin: Value,
        deliver: Option<Arc<dyn Deliverer>>,
        broker: OperatorBroker,
        timeout: Duration,
    ) -> Self {
        OperatorChannel {
            mode: mode.to_string(),
            task_id: task_id.to_string(),
            title: title.to_string(),
            target: target.trim().to_string(),
            origin,
            deliver,
            broker,
            timeout,
            poll: POLL,
            stop: CancellationToken::new(),
            degraded: false,
            asked: AtomicU32::new(0),
            refused: AtomicU32::new(0),
            question: Mutex::new(None),
        }
    }

    /// Where a person can be asked: `cli` (`clite-rust tasks allow|deny`), `chat`, or `None`.
    pub fn channel(&self) -> Option<&'static str> {
        if self.degraded {
            return None;
        }
        match self.target.as_str() {
            "cli" => Some("cli"),
            "" | "local" => None,
            _ if self.deliver.is_some() => Some("chat"),
            _ => None,
        }
    }

    /// The question the run asked through `clarify`, if any.
    pub fn question(&self) -> Option<String> {
        self.question.lock().unwrap().clone()
    }

    async fn ask(&self, what: &str, why: &str) -> bool {
        let Some(channel) = self.channel() else {
            self.refused.fetch_add(1, Ordering::SeqCst);
            tracing::info!("refused without asking (no operator channel): {what}");
            return false;
        };
        let Some(entry) = self.broker.request(&self.task_id, &self.title, what, why, crate::now()) else {
            self.refused.fetch_add(1, Ordering::SeqCst);
            tracing::warn!("refused without asking (the request could not be kept): {what}");
            return false;
        };
        self.asked.fetch_add(1, Ordering::SeqCst);
        let id = entry["id"].as_str().unwrap_or("").to_string();
        let waiting = Waiting { broker: &self.broker, id: &id };
        if channel == "chat"
            && let Some(deliver) = &self.deliver
        {
            let text = format!(
                "Approval {id} — task {}: {}\nWants to: {what}\nBecause it {why}.\n\n\
                 Tap a button, or reply 'ya {id}' / 'tidak {id}'.",
                self.task_id, self.title
            );
            let job = json!({"id": self.task_id, "name": "needs approval", "deliver": self.target,
                             "origin": self.origin, "buttons": approval_buttons(&id)});
            if let Err(e) = deliver.deliver(&job, &text).await {
                tracing::warn!("approval request {id} could not be delivered: {e}");
            }
        }
        let status = self.broker.wait(&id, self.timeout, self.poll, &self.stop).await;
        std::mem::forget(waiting); // answered, or expired already
        if status != "approved" {
            self.refused.fetch_add(1, Ordering::SeqCst);
        }
        status == "approved"
    }
}

#[async_trait]
impl Approver for OperatorChannel {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        if self.mode == "full" {
            // Nobody approves in full autonomy: what the rules stop stays stopped.
            self.refused.fetch_add(1, Ordering::SeqCst);
            return ApprovalChoice::Deny;
        }
        let what = if request.tool_name.is_empty() || request.tool_name == "terminal" {
            format!("run `{}`", clip(&request.command, 300))
        } else {
            format!("{}: {}", request.tool_name, clip(&request.command, 300))
        };
        let why = format!("is destructive ({})", request.description);
        // A yes holds for this one operation, never for the session or for good.
        if self.ask(&what, &why).await { ApprovalChoice::Once } else { ApprovalChoice::Deny }
    }

    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        {
            let mut slot = self.question.lock().unwrap();
            if slot.is_none() {
                let options = if choices.is_empty() {
                    String::new()
                } else {
                    format!(" (options: {})", ClarifyChoice::labels(&choices).join(", "))
                };
                *slot = Some(format!("{question}{options}"));
            }
        }
        Some(
            "No person is present during this unattended run. Your question has been recorded and will be \
             sent to them. Do not wait: finish what you can without the answer, summarise your progress, \
             and end your answer with the line `ESCALATE: <the question>`."
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Limits;

    fn broker() -> (tempfile::TempDir, OperatorBroker) {
        let dir = tempfile::tempdir().unwrap();
        let guard = Guard::new(dir.path().join("autonomy"), Limits::default());
        std::fs::create_dir_all(&guard.directory).unwrap();
        (dir, OperatorBroker::new(guard))
    }

    fn request(command: &str) -> ApprovalRequest {
        ApprovalRequest {
            command: command.into(),
            description: "recursive delete".into(),
            pattern_keys: vec!["rm".into()],
            choices: vec![ApprovalChoice::Once, ApprovalChoice::Deny],
            tool_name: "terminal".into(),
        }
    }

    #[test]
    fn requests_are_answered_once_and_audited() {
        let (_d, b) = broker();
        let entry = b.request("t1", "clean up", "run `rm -rf x`", "is destructive", 1.0).unwrap();
        let id = entry["id"].as_str().unwrap();
        assert_eq!(b.pending().len(), 1);
        let answered = b.answer(&id.to_uppercase(), true, "op (telegram:1)", "", 2.0).unwrap();
        assert_eq!(answered["status"], "approved");
        assert!(b.answer(id, false, "someone", "", 3.0).is_none());
        assert!(b.pending().is_empty());
        let audit = std::fs::read_to_string(b.directory.join("audit.jsonl")).unwrap();
        assert!(audit.contains("approval_requested") && audit.contains("approval_answered"));
    }

    #[test]
    fn a_long_list_drops_what_was_answered_first() {
        let (_d, b) = broker();
        let waiting = b.request("t1", "x", "run `a`", "is destructive", 1.0).unwrap();
        let filler: Vec<Value> =
            (0..KEEP).map(|n| json!({"id": format!("f{n}"), "status": "denied"})).collect();
        b.change(|entries| entries.extend(filler)).unwrap();
        assert_eq!(b.read().len(), KEEP);
        assert_eq!(b.pending(), [waiting]);
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_kept_is_refused_at_once() {
        let (_d, b) = broker();
        std::fs::create_dir(&b.path).unwrap(); // the list cannot be read, nor written
        let limit = Duration::from_secs(60);
        let channel = OperatorChannel::new("auto", "t1", "x", "cli", Value::Null, None, b.clone(), limit);
        let answer = tokio::time::timeout(Duration::from_secs(5), channel.approve(request("rm -rf build")));
        assert_eq!(answer.await.unwrap(), ApprovalChoice::Deny);
        assert_eq!(channel.refused.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn full_mode_and_no_channel_refuse_without_asking() {
        let (_d, b) = broker();
        let full = OperatorChannel::new("full", "t1", "x", "telegram", Value::Null, None, b.clone(), POLL);
        assert_eq!(full.approve(request("rm -rf /tmp/x")).await, ApprovalChoice::Deny);
        let local = OperatorChannel::new("auto", "t1", "x", "local", Value::Null, None, b.clone(), POLL);
        assert_eq!(local.approve(request("rm -rf /tmp/x")).await, ApprovalChoice::Deny);
        assert!(b.pending().is_empty() && b.read().is_empty());
        assert_eq!(local.refused.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_waiting_run_gets_the_operators_answer_or_expires() {
        let (_d, b) = broker();
        let mut channel = OperatorChannel::new(
            "auto",
            "t1",
            "x",
            "cli",
            Value::Null,
            None,
            b.clone(),
            Duration::from_secs(5),
        );
        channel.poll = Duration::from_millis(10);
        let channel = Arc::new(channel);
        let asking = {
            let channel = channel.clone();
            tokio::spawn(async move { channel.approve(request("rm -rf build")).await })
        };
        let id = loop {
            if let Some(e) = b.pending().first() {
                break e["id"].as_str().unwrap().to_string();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        b.answer(&id, true, "operator (cli)", "", 1.0).unwrap();
        assert_eq!(asking.await.unwrap(), ApprovalChoice::Once);

        let mut quick = OperatorChannel::new(
            "auto",
            "t2",
            "y",
            "cli",
            Value::Null,
            None,
            b.clone(),
            Duration::from_millis(30),
        );
        quick.poll = Duration::from_millis(5);
        assert_eq!(quick.approve(request("rm -rf build")).await, ApprovalChoice::Deny);
        assert!(b.read().iter().any(|e| e["task_id"] == "t2" && e["status"] == "expired"));
    }

    #[tokio::test]
    async fn a_request_nobody_waits_for_any_more_expires() {
        let (_d, b) = broker();
        let limit = Duration::from_secs(60);
        let channel = OperatorChannel::new("auto", "t1", "x", "cli", Value::Null, None, b.clone(), limit);
        let asking = tokio::spawn(async move { channel.approve(request("rm -rf build")).await });
        while b.pending().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        asking.abort(); // the run is stopped while it waits
        let _ = asking.await;
        assert!(b.pending().is_empty());
        assert_eq!(b.read()[0]["status"], "expired");

        // A process that dies expires nothing; the next one does it for the task it takes up.
        b.request("t1", "x", "run `a`", "is destructive", 1.0);
        b.request("t2", "y", "run `b`", "is destructive", 1.0);
        b.expire_task("t1", 2.0);
        let open: Vec<Value> = b.pending().iter().map(|e| e["task_id"].clone()).collect();
        assert_eq!(open, ["t2"]);
    }

    #[tokio::test]
    async fn clarify_records_the_first_question() {
        let (_d, b) = broker();
        let c = OperatorChannel::new("auto", "t1", "x", "", Value::Null, None, b, POLL);
        assert!(c.clarify("Which branch?".into(), vec!["main".into(), "dev".into()]).await.is_some());
        c.clarify("second".into(), vec![]).await;
        assert_eq!(c.question().as_deref(), Some("Which branch? (options: main, dev)"));
    }

    #[test]
    fn buttons_and_descriptions() {
        assert_eq!(question_buttons("abc", false)[0].as_array().unwrap().len(), 1);
        assert_eq!(question_buttons("abc", true)[0][0]["callback_data"], "oq:abc:default");
        assert_eq!(approval_buttons("a1b2c3")[0][1]["callback_data"], "op:a1b2c3:no");
        assert_eq!(describe_call("terminal", &json!({"command": "ls -la"})), "terminal: ls -la");
        assert!(guardrail_text("full").contains("full autonomy"));
    }
}
