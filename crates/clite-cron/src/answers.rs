//! The operator's answers, from wherever they come (port of `cron/answers.py`): an inline
//! button, a chat message, the command line or the agent on the user's behalf.
//!
//! * An approval request (`op:<id>` button, `ya <id>` / `tidak <id>`) goes to the broker.
//! * A proposal (`pp:<task id>` button, `ya <task id>` / `tidak <task id> [reason]`) is
//!   approved or rejected.
//! * An escalated question (`oq:<task id>` button for its default or to cancel,
//!   `#<task id> <answer>` in text) is answered.
//! * `fb:<ref>:never`: that subject is never suggested again.
//!
//! Every decision is written to the hash-chained audit log with who made it. Which chat and
//! which user may answer is the platform's check, made before these functions run.

use std::path::PathBuf;

use clite_core::{Config, Paths};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::json;

use crate::feedback::Feedback;
use crate::guard::{Guard, Limits};
use crate::operator::{FEEDBACK_PREFIX, OPERATOR_PREFIX, OperatorBroker, PROPOSAL_PREFIX, QUESTION_PREFIX};
use crate::tasks::{ESCALATED, PROPOSED, Task, TaskError, TaskQueue, clip, status, text};

/// The files of a home's autonomous loop: the queue, the guard, the approval requests and
/// the feedback memory, all under `<home>/cron/autonomy`.
#[derive(Debug, Clone)]
pub struct Autonomy {
    pub queue: TaskQueue,
    pub guard: Guard,
    pub broker: OperatorBroker,
    pub feedback: Feedback,
    /// The home's memory vault (lessons, open loops, facts); `None` runs without memory.
    pub memory: Option<crate::memory::SharedMemory>,
}

impl Autonomy {
    pub fn new(directory: impl Into<PathBuf>, limits: Limits) -> Self {
        let directory = directory.into();
        let guard = Guard::new(&directory, limits);
        Autonomy {
            queue: TaskQueue::new(&directory),
            broker: OperatorBroker::new(guard.clone()),
            feedback: Feedback::new(guard.clone()),
            guard,
            memory: None,
        }
    }

    /// The autonomy home of `paths`, with its memory vault when one can be opened.
    pub fn for_home(paths: &Paths, config: &Config) -> Self {
        let home = Autonomy::new(crate::cron_dir(paths).join("autonomy"), Limits::from_config(config));
        home.with_memory(crate::memory::open_memory(paths, config))
    }

    pub fn with_memory(self, memory: Option<crate::memory::SharedMemory>) -> Self {
        Autonomy { memory, ..self }
    }

    /// The memory vault, borrowed.
    pub fn memory(&self) -> Option<&dyn crate::memory::CronMemory> {
        self.memory.as_deref()
    }

    /// A person's decision on a queued task, audited: `approve`/`reject` a proposal, `reply`
    /// to or `cancel` an escalated one.
    pub fn decide_task(
        &self,
        action: &str,
        task_id: &str,
        by: &str,
        note: &str,
        now: f64,
    ) -> Result<Task, TaskError> {
        let task = match action {
            "approve" => self.queue.approve(task_id, now)?,
            "reject" => self.queue.reject(task_id, note, false, now)?,
            "reply" => self.queue.reply(task_id, note, now)?,
            "cancel" => self.queue.cancel(task_id, now)?,
            other => return Err(TaskError(format!("unknown decision {other:?}"))),
        };
        self.guard.audit(
            &format!("task_{action}"),
            now,
            json!({"task": crate::tasks::id(&task), "title": clip(&text(&task, "title"), 120), "by": by,
                   "text": clip(note, 300)}),
        );
        match action {
            "approve" => self.feedback.answered(&task, "accepted", "", now),
            "reject" => self.feedback.answered(&task, "rejected", note, now),
            _ => {}
        }
        Ok(task)
    }

    /// A proposal nobody answered before it expired: declined, and remembered as `ignored`.
    pub fn expire_proposal(&self, task_id: &str, now: f64) -> Result<Task, TaskError> {
        let task = self.queue.reject(task_id, "no answer before it expired", true, now)?;
        self.feedback.answered(&task, "ignored", "", now);
        Ok(task)
    }

    /// Answer an approval, a proposal or an escalated task from a chat message; `None` when
    /// the message is none of these (it then goes to the conversation as usual). Only ids
    /// that exist are taken: "ok abc123" in ordinary chat stays ordinary chat.
    pub fn handle_operator_message(&self, message: &str, by: &str, now: f64) -> Option<String> {
        if let Some(caps) = APPROVAL_RE.captures(message) {
            let id = caps["id"].to_ascii_lowercase();
            if self.broker.get(&id).is_some() {
                let approved = YES_RE.is_match(&caps["verb"]);
                return Some(match self.broker.answer(&id, approved, by, caps["note"].trim(), now) {
                    Some(entry) => format!(
                        "{}: {}",
                        if approved { "Allowed" } else { "Refused" },
                        entry["what"].as_str().unwrap_or("")
                    ),
                    None => format!("Approval {id} was already answered or expired."),
                });
            }
        }
        if let Some(caps) = PROPOSAL_RE.captures(message) {
            let id = caps["id"].to_ascii_lowercase();
            if let Some(proposal) = self.queue.get(&id).filter(|t| status(t) == PROPOSED) {
                let approved = YES_RE.is_match(&caps["verb"]);
                let action = if approved { "approve" } else { "reject" };
                let task_id = crate::tasks::id(&proposal).to_string();
                return Some(match self.decide_task(action, &task_id, by, caps["note"].trim(), now) {
                    Err(e) => e.to_string(),
                    Ok(_) if approved => {
                        format!("Approved — task {task_id} ({}) is queued.", text(&proposal, "title"))
                    }
                    Ok(_) => format!("Rejected — {} will not be suggested again.", text(&proposal, "title")),
                });
            }
        }
        if let Some(caps) = REPLY_RE.captures(message)
            && self.queue.get(&caps["id"]).is_some()
        {
            return Some(match self.decide_task("reply", &caps["id"], by, caps["answer"].trim(), now) {
                Err(e) => e.to_string(),
                Ok(task) => format!(
                    "Thanks — task {} ({}) continues with your answer.",
                    crate::tasks::id(&task),
                    text(&task, "title")
                ),
            });
        }
        None
    }

    /// Apply an operator's button press: `(toast, new message text)`, or `None` when the
    /// data is not an operator button.
    pub fn answer_button(&self, data: &str, by: &str, now: f64) -> Option<(String, String)> {
        let parts: Vec<&str> = data.split(':').collect();
        let [prefix, key, choice] = parts.as_slice() else { return None };
        let (key, choice) = (*key, *choice);
        match *prefix {
            p if p == FEEDBACK_PREFIX => self.never_button(key, choice, by, now),
            p if p == PROPOSAL_PREFIX => self.proposal_button(key, choice, by, now),
            p if p == OPERATOR_PREFIX => {
                if !matches!(choice, "yes" | "no") {
                    return None;
                }
                let yes = choice == "yes";
                Some(match self.broker.answer(key, yes, by, "", now) {
                    None => {
                        let state = self
                            .broker
                            .get(key)
                            .and_then(|e| e["status"].as_str().map(str::to_string))
                            .unwrap_or_else(|| "unknown".into());
                        (format!("Already {state}."), format!("Approval {key}: {state}."))
                    }
                    Some(entry) => {
                        let verdict = if yes { "Allowed" } else { "Refused" };
                        let mark = if yes { "✅" } else { "❌" };
                        (
                            format!("{verdict}."),
                            format!("{mark} {verdict} by {by}: {}", entry["what"].as_str().unwrap_or("")),
                        )
                    }
                })
            }
            p if p == QUESTION_PREFIX => Some(self.question_button(key, choice, by, now)),
            _ => None,
        }
    }

    fn question_button(&self, key: &str, choice: &str, by: &str, now: f64) -> (String, String) {
        let task = self.queue.get(key);
        let open = task.as_ref().is_some_and(|t| status(t) == ESCALATED);
        let Some(task) = task.filter(|_| open && matches!(choice, "default" | "cancel")) else {
            let state = self.queue.get(key).map(|t| status(&t).to_string()).unwrap_or_else(|| "gone".into());
            return (
                "This question is no longer open.".into(),
                format!("Question for task {key} closed ({state})."),
            );
        };
        let title = text(&task, "title");
        let result = if choice == "cancel" {
            self.decide_task("cancel", key, by, "", now)
                .map(|_| ("Task cancelled.".to_string(), format!("⏹ Task {key} cancelled by {by}: {title}")))
        } else {
            let default = text(&task, "escalation_default");
            if default.is_empty() {
                return (
                    "This question has no default; answer it in text.".into(),
                    format!("#{key}: answer with text."),
                );
            }
            let note = format!("The operator chose your stated default: {default}");
            self.decide_task("reply", key, by, &note, now).map(|_| {
                (
                    "Continuing with the default.".to_string(),
                    format!("▶ Task {key} continues with: {default} (chosen by {by})"),
                )
            })
        };
        result.unwrap_or_else(|e| (clip(&e.to_string(), 180), format!("Task {key}: {e}")))
    }

    fn proposal_button(&self, task_id: &str, choice: &str, by: &str, now: f64) -> Option<(String, String)> {
        if !matches!(choice, "yes" | "no") {
            return None;
        }
        let task = self.queue.get(task_id);
        let Some(task) = task.filter(|t| status(t) == PROPOSED) else {
            let state =
                self.queue.get(task_id).map(|t| status(&t).to_string()).unwrap_or_else(|| "gone".into());
            return Some((format!("Already decided ({state})."), format!("Proposal {task_id}: {state}.")));
        };
        let yes = choice == "yes";
        if let Err(e) = self.decide_task(if yes { "approve" } else { "reject" }, task_id, by, "", now) {
            return Some((clip(&e.to_string(), 180), format!("Proposal {task_id}: {e}")));
        }
        let title = text(&task, "title");
        Some(if yes {
            ("Approved.".into(), format!("✅ Approved by {by}: {title} (task {task_id} is queued)"))
        } else {
            ("Rejected.".into(), format!("❌ Rejected by {by}: {title} (not suggested again)"))
        })
    }

    /// `fb:<ref>:never`: the subject is never suggested again, and a waiting proposal for it
    /// is declined.
    fn never_button(&self, reference: &str, choice: &str, by: &str, now: f64) -> Option<(String, String)> {
        if choice != "never" {
            return None;
        }
        let Some(known) = self.feedback.known(reference) else {
            return Some(("This suggestion is too old to answer.".into(), "🔕 (expired)".into()));
        };
        self.feedback.record(
            "never",
            reference,
            "",
            "",
            "the user pressed 'never suggest this again'",
            by,
            now,
        );
        if let Some(task_id) = known["task"].as_str()
            && self.queue.get(task_id).is_some_and(|t| status(&t) == PROPOSED)
        {
            let _ = self.decide_task("reject", task_id, by, "never suggest this again", now);
        }
        let subject = clip(known["subject"].as_str().unwrap_or(""), 200);
        Some(("Noted: not again.".into(), format!("🔕 Tidak akan diusulkan lagi: {subject}")))
    }
}

const YES: &str = r"(?:ya|y|ok|oke|boleh|izinkan|setuju|approve|allow|yes)";
const NO: &str = r"(?:tidak|tdk|no|n|tolak|jangan|deny|refuse)";
static YES_RE: Lazy<Regex> = Lazy::new(|| Regex::new(&format!(r"(?i)^{YES}$")).unwrap());
static APPROVAL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(r"(?is)^\s*(?P<verb>{YES}|{NO})\s+#?(?P<id>[0-9a-f]{{6}})\b\s*(?P<note>.*)$"))
        .unwrap()
});
static PROPOSAL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(r"(?is)^\s*(?P<verb>{YES}|{NO})\s+#?(?P<id>[0-9a-f]{{10}})\b\s*(?P<note>.*)$"))
        .unwrap()
});
static REPLY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)^\s*#(?P<id>[0-9a-f]{10})\b[\s:,-]*(?P<answer>.+)$").unwrap());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{NewTask, PENDING};

    fn home() -> (tempfile::TempDir, Autonomy) {
        let dir = tempfile::tempdir().unwrap();
        let a = Autonomy::new(dir.path().join("autonomy"), Limits::default());
        (dir, a)
    }

    fn proposal(a: &Autonomy, title: &str) -> String {
        let new = NewTask {
            title: title.into(),
            proposed: true,
            dedupe_key: Some(format!("idea:{title}")),
            ..NewTask::new("do it")
        };
        crate::tasks::id(&a.queue.add(new, 1.0).unwrap().unwrap()).to_string()
    }

    #[test]
    fn chat_answers_only_known_ids() {
        let (_d, a) = home();
        assert_eq!(a.handle_operator_message("ok abc123", "op", 1.0), None);
        let entry = a.broker.request("t1", "x", "run `rm -rf build`", "is destructive", 1.0).unwrap();
        let id = entry["id"].as_str().unwrap().to_string();
        assert_eq!(
            a.handle_operator_message(&format!("ya {id}"), "op", 2.0).unwrap(),
            "Allowed: run `rm -rf build`"
        );
        assert!(
            a.handle_operator_message(&format!("tidak {id}"), "op", 3.0)
                .unwrap()
                .contains("already answered")
        );

        let pid = proposal(&a, "Tidy logs");
        let reply = a.handle_operator_message(&format!("tidak {pid} too noisy"), "op", 4.0).unwrap();
        assert!(reply.starts_with("Rejected"));
        assert!(a.feedback.stats("proposal:idea", 60.0, 5.0)["rejected"] == 1.0);
    }

    #[test]
    fn replies_and_question_buttons() {
        let (_d, a) = home();
        let task = a.queue.add(NewTask::new("deploy"), 1.0).unwrap().unwrap();
        let id = crate::tasks::id(&task).to_string();
        let claimed = a.queue.claim("w", 600.0, 2.0).unwrap().unwrap();
        assert_eq!(crate::tasks::id(&claimed), id);
        a.queue.escalate(&id, "w", "Which server?", "", "use staging", 3.0).unwrap();
        let (toast, _) = a.answer_button(&format!("oq:{id}:default"), "op", 4.0).unwrap();
        assert_eq!(toast, "Continuing with the default.");
        let task = a.queue.get(&id).unwrap();
        assert_eq!(status(&task), PENDING);
        assert!(text(&task, "human_reply").contains("use staging"));
        let (toast, _) = a.answer_button(&format!("oq:{id}:default"), "op", 5.0).unwrap();
        assert_eq!(toast, "This question is no longer open.");
        assert!(a.answer_button("zz:1:2", "op", 5.0).is_none());
        let audit = std::fs::read_to_string(a.guard.audit_path()).unwrap();
        assert!(audit.contains("task_reply"));
        assert!(a.guard.verify_audit().0);
    }

    #[test]
    fn hash_replies_and_proposal_and_never_buttons() {
        let (_d, a) = home();
        let task = a.queue.add(NewTask::new("check disk"), 1.0).unwrap().unwrap();
        let id = crate::tasks::id(&task).to_string();
        a.queue.claim("w", 600.0, 2.0).unwrap();
        a.queue.escalate(&id, "w", "Which disk?", "", "", 3.0).unwrap();
        let reply = a.handle_operator_message(&format!("#{id} the second one"), "op", 4.0).unwrap();
        assert!(reply.starts_with("Thanks"));

        let pid = proposal(&a, "Rotate keys");
        let (toast, msg) = a.answer_button(&format!("pp:{pid}:yes"), "op", 5.0).unwrap();
        assert_eq!(toast, "Approved.");
        assert!(msg.contains("is queued"));
        assert_eq!(
            a.answer_button(&format!("pp:{pid}:no"), "op", 6.0).unwrap().0,
            "Already decided (pending)."
        );

        let pid = proposal(&a, "Archive mail");
        let r = a.feedback.remember("proposal:idea", "Archive mail", Some(&pid), 6.0);
        let (toast, _) = a.answer_button(&format!("fb:{r}:never"), "op", 7.0).unwrap();
        assert_eq!(toast, "Noted: not again.");
        assert_eq!(status(&a.queue.get(&pid).unwrap()), "cancelled");
        assert!(a.feedback.muted("proposal:idea", "Archive mail", 8.0).is_some());
        // The "never" answer is recorded once, not again as a plain rejection.
        assert_eq!(a.feedback.stats("proposal:idea", 60.0, 8.0)["rejected"], 0.0);
    }
}
