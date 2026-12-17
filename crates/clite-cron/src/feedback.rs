//! What the user thinks of what clite starts on its own (port of `cron/feedback.py`).
//!
//! Every suggestion clite makes by itself (a proposal, an idea, the morning brief) is
//! remembered under a short `ref`, and every answer to it is recorded: a proposal approved,
//! rejected or left to expire (`ignored`), a 👍/👎 reaction, or "🔕 Jangan lagi" (button
//! `fb:<ref>:never`), after which that subject is never suggested again.
//!
//! [`Feedback::muted`] is asked before anything is suggested. Everything lives in
//! `cron/autonomy/feedback.json` under a file lock, bounded in size, in the Python build's
//! format.

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{Map, Value, json};

use crate::guard::Guard;
use crate::operator::FEEDBACK_PREFIX;
use crate::tasks::{Task, clip, text};
use crate::write_json;

pub const VERDICTS: &[&str] = &["accepted", "rejected", "ignored", "liked", "disliked", "never"];
pub const POSITIVE: &[&str] = &["accepted", "liked"];
pub const NEGATIVE: &[&str] = &["rejected", "disliked", "never"];
const LIKE: &[&str] = &["👍", "❤", "❤️", "🔥", "👏", "🥰", "😍", "🙏", "💯", "⚡", "🏆", "🎉", "🤩", "👌"];
const DISLIKE: &[&str] = &["👎", "💩", "🤮", "😡", "🥱", "😴", "🙈", "🤡", "💔"];
/// A subject this close to one the user said "never" to is the same subject.
pub const SIMILAR: f64 = 0.6;
pub const RARELY_WANTED: f64 = 0.2;
pub const MIN_ANSWERS: f64 = 5.0;
pub const WINDOW_DAYS: f64 = 60.0;
const LIMITS: &[(&str, usize)] = &[("refs", 400), ("messages", 400), ("events", 1000), ("never", 300)];

fn squash(text: &str, n: usize) -> String {
    clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), n)
}

/// `proposal:<kind>`: the kind is what the task's dedupe key starts with.
pub fn category_of_task(task: &Task) -> String {
    let key = text(task, "dedupe_key");
    match key.split_once(':') {
        Some((kind, _)) => format!("proposal:{kind}"),
        None => "proposal:other".into(),
    }
}

pub fn never_button(reference: &str) -> Value {
    json!([{"text": "🔕 Jangan usulkan ini lagi", "callback_data": format!("{FEEDBACK_PREFIX}:{reference}:never")}])
}

/// A label in front of a subject ("Follow up: ...") is the same for every suggestion of a kind.
fn unlabel(text: &str) -> &str {
    match text.split_once(':') {
        Some((label, rest))
            if !label.is_empty() && label.chars().count() <= 40 && rest.starts_with(char::is_whitespace) =>
        {
            rest.trim_start()
        }
        _ => text,
    }
}

fn words(text: &str) -> HashMap<String, f64> {
    let mut counts = HashMap::new();
    for word in text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() > 1) {
        *counts.entry(word.to_string()).or_insert(0.0) += 1.0;
    }
    counts
}

/// Whether two subjects are the same (cosine of their word counts, labels left out).
pub fn similar(a: &str, b: &str) -> bool {
    let (a, b) = (words(unlabel(a)), words(unlabel(b)));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let dot: f64 = a.iter().map(|(w, n)| n * b.get(w).copied().unwrap_or(0.0)).sum();
    let norm = |m: &HashMap<String, f64>| m.values().map(|n| n * n).sum::<f64>().sqrt();
    dot / (norm(&a) * norm(&b)) >= SIMILAR
}

/// The feedback memory of one home: `<home>/cron/autonomy/feedback.json`.
#[derive(Debug, Clone)]
pub struct Feedback {
    pub directory: PathBuf,
    guard: Guard,
}

impl Feedback {
    pub fn new(guard: Guard) -> Self {
        Feedback { directory: guard.directory.clone(), guard }
    }

    fn path(&self) -> PathBuf {
        self.directory.join("feedback.json")
    }

    fn read(&self) -> Map<String, Value> {
        let mut data = std::fs::read_to_string(self.path())
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        for (key, list) in [("refs", false), ("messages", false), ("events", true), ("never", true)] {
            let ok = if list {
                data.get(key).is_some_and(Value::is_array)
            } else {
                data.get(key).is_some_and(Value::is_object)
            };
            if !ok {
                data.insert(key.into(), if list { json!([]) } else { json!({}) });
            }
        }
        data
    }

    fn change<R>(&self, f: impl FnOnce(&mut Map<String, Value>) -> R) -> Option<R> {
        let _lock = clite_state::FileLock::acquire(&self.directory.join(".feedback.lock")).ok()?;
        let mut data = self.read();
        let result = f(&mut data);
        for (key, limit) in LIMITS {
            match data.get_mut(*key) {
                Some(Value::Array(items)) => {
                    let excess = items.len().saturating_sub(*limit);
                    items.drain(..excess);
                }
                Some(Value::Object(map)) if map.len() > *limit => {
                    // serde_json keeps keys sorted; refs are random, so drop the oldest by time.
                    let mut keys: Vec<(String, f64)> = map
                        .iter()
                        .map(|(k, v)| (k.clone(), v.get("at").and_then(Value::as_f64).unwrap_or(0.0)))
                        .collect();
                    keys.sort_by(|a, b| a.1.total_cmp(&b.1));
                    let excess = map.len() - limit;
                    for (k, _) in keys.into_iter().take(excess) {
                        map.remove(&k);
                    }
                }
                _ => {}
            }
        }
        if let Err(e) = write_json(&self.path(), &Value::Object(data)) {
            tracing::warn!("cannot save feedback: {e}");
        }
        Some(result)
    }

    /// Remember a suggestion about to be shown; its `ref` goes on its buttons.
    pub fn remember(&self, category: &str, subject: &str, task: Option<&str>, now: f64) -> String {
        let reference = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        self.change(|data| {
            data["refs"][&reference] =
                json!({"category": category, "subject": squash(subject, 300), "task": task, "at": now});
        });
        reference
    }

    /// The suggestion went out as this message: a reaction to it is an answer to it.
    pub fn link_message(&self, reference: &str, platform: &str, chat_id: &str, message_id: &str) {
        if reference.is_empty() || message_id.is_empty() {
            return;
        }
        self.change(|data| {
            if data["refs"].get(reference).is_some() {
                data["messages"][format!("{platform}:{chat_id}:{message_id}")] = json!(reference);
            }
        });
    }

    /// Record an answer to a suggestion (by `reference`, or by category and subject).
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        verdict: &str,
        reference: &str,
        category: &str,
        subject: &str,
        reason: &str,
        by: &str,
        now: f64,
    ) -> Option<Value> {
        if !VERDICTS.contains(&verdict) {
            return None;
        }
        let event = self
            .change(|data| {
                let known = (!reference.is_empty()).then(|| data["refs"].get(reference).cloned()).flatten();
                let field = |k: &str| known.as_ref().and_then(|v| v.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
                let category = if category.is_empty() { field("category") } else { category.to_string() };
                if category.is_empty() {
                    return None;
                }
                let known_subject = field("subject");
                let subject = squash(if subject.is_empty() { &known_subject } else { subject }, 300);
                let event = json!({"at": now, "ref": reference, "category": category, "subject": subject,
                                   "verdict": verdict, "reason": squash(reason, 300), "by": clip(by, 80)});
                data["events"].as_array_mut().unwrap().push(event.clone());
                if verdict == "never" {
                    data["never"].as_array_mut().unwrap().push(
                        json!({"at": now, "category": category, "subject": subject, "reason": event["reason"]}),
                    );
                }
                Some(event)
            })
            .flatten()?;
        self.guard.audit(
            "feedback",
            now,
            json!({"verdict": verdict, "category": event["category"],
                   "subject": clip(event["subject"].as_str().unwrap_or(""), 120), "by": by}),
        );
        Some(event)
    }

    /// How a proposal was answered (never fails the decision). A "never" press recorded its
    /// own, stronger answer.
    pub fn answered(&self, task: &Task, verdict: &str, reason: &str, now: f64) {
        if reason.starts_with("never suggest") {
            return;
        }
        self.record(verdict, "", &category_of_task(task), &text(task, "title"), reason, "", now);
    }

    /// A reaction on one of clite's messages: the verdict recorded, if any.
    pub fn react(
        &self,
        platform: &str,
        chat_id: &str,
        message_id: &str,
        emojis: &[&str],
        by: &str,
        now: f64,
    ) -> Option<&'static str> {
        let verdict = if emojis.iter().any(|e| DISLIKE.contains(e)) {
            "disliked"
        } else if emojis.iter().any(|e| LIKE.contains(e)) {
            "liked"
        } else {
            return None;
        };
        let reference =
            self.read()["messages"].get(format!("{platform}:{chat_id}:{message_id}"))?.as_str()?.to_string();
        self.record(verdict, &reference, "", "", "", by, now);
        Some(verdict)
    }

    /// The suggestion behind `reference`, if it is still remembered.
    pub fn known(&self, reference: &str) -> Option<Value> {
        self.read()["refs"].get(reference).cloned()
    }

    /// Answers per verdict in the last `days`, for one category (or category prefix).
    pub fn stats(&self, category: &str, days: f64, now: f64) -> HashMap<String, f64> {
        let since = now - days * 86400.0;
        let mut counts: HashMap<String, f64> = VERDICTS.iter().map(|v| (v.to_string(), 0.0)).collect();
        for event in self.read()["events"].as_array().into_iter().flatten() {
            let at = event["at"].as_f64().unwrap_or(0.0);
            if at >= since && event["category"].as_str().unwrap_or("").starts_with(category) {
                *counts.entry(event["verdict"].as_str().unwrap_or("").to_string()).or_insert(0.0) += 1.0;
            }
        }
        counts
    }

    /// Why a suggestion should not be made, or `None` when it may.
    pub fn muted(&self, category: &str, subject: &str, now: f64) -> Option<String> {
        for rule in self.read()["never"].as_array().into_iter().flatten() {
            let said = rule["subject"].as_str().unwrap_or("");
            if rule["category"] == category && (said.is_empty() || similar(said, subject)) {
                return Some(format!("the user said not to suggest this again ({})", clip(said, 80)));
            }
        }
        let counts = self.stats(category, WINDOW_DAYS, now);
        let sum = |vs: &[&str]| vs.iter().map(|v| counts.get(*v).copied().unwrap_or(0.0)).sum::<f64>();
        let positive = sum(POSITIVE);
        let negative = sum(NEGATIVE) + 0.5 * counts.get("ignored").copied().unwrap_or(0.0);
        let answered = positive + negative;
        if answered >= MIN_ANSWERS && positive / answered < RARELY_WANTED {
            return Some(format!(
                "rarely wanted ({positive} of {answered} answers positive in {WINDOW_DAYS} days)"
            ));
        }
        None
    }

    /// What the user turned down and liked lately, for a model that writes suggestions.
    pub fn preferences_text(&self, limit: usize, now: f64) -> String {
        let since = now - WINDOW_DAYS * 86400.0;
        let events: Vec<Value> = self.read()["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["at"].as_f64().unwrap_or(0.0) >= since)
            .cloned()
            .collect();
        let pick = |set: &[&str]| -> Vec<Value> {
            let all: Vec<Value> = events
                .iter()
                .filter(|e| set.contains(&e["verdict"].as_str().unwrap_or("")))
                .cloned()
                .collect();
            all[all.len().saturating_sub(limit)..].to_vec()
        };
        let (declined, liked) = (pick(NEGATIVE), pick(POSITIVE));
        let mut lines = Vec::new();
        if !declined.is_empty() {
            lines.push("The user turned these down (do not suggest the like again):".to_string());
            for e in &declined {
                let reason = e["reason"].as_str().unwrap_or("");
                let tail = if reason.is_empty() { String::new() } else { format!(" (reason: {reason})") };
                lines.push(format!("- {}{tail}", e["subject"].as_str().unwrap_or("")));
            }
        }
        if !liked.is_empty() {
            lines.push("The user welcomed these (more in this spirit is fine):".to_string());
            lines.extend(liked.iter().map(|e| format!("- {}", e["subject"].as_str().unwrap_or(""))));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Limits;

    fn feedback() -> (tempfile::TempDir, Feedback) {
        let dir = tempfile::tempdir().unwrap();
        let guard = Guard::new(dir.path().join("autonomy"), Limits::default());
        (dir, Feedback::new(guard))
    }

    #[test]
    fn never_mutes_similar_subjects() {
        let (_d, f) = feedback();
        let r = f.remember("proposal:idea", "Idea: clean the old backup folder", Some("t1"), 10.0);
        f.record("never", &r, "", "", "not wanted", "op", 11.0).unwrap();
        assert!(f.muted("proposal:idea", "Idea: clean old backup folder", 12.0).is_some());
        assert!(f.muted("proposal:idea", "Write release notes for v2", 12.0).is_none());
        assert!(f.muted("proposal:repeat", "clean the old backup folder", 12.0).is_none());
    }

    #[test]
    fn rarely_wanted_kinds_are_held_back_and_reactions_count() {
        let (_d, f) = feedback();
        for i in 0..5 {
            f.record("rejected", "", "proposal:repeat", &format!("thing {i}"), "", "", 100.0).unwrap();
        }
        assert!(f.muted("proposal:repeat", "anything", 200.0).unwrap().starts_with("rarely wanted"));
        assert!(f.muted("proposal:repeat", "anything", 100.0 + 61.0 * 86400.0).is_none());
        let r = f.remember("brief", "morning brief", None, 1.0);
        f.link_message(&r, "telegram", "42", "7");
        assert_eq!(f.react("telegram", "42", "7", &["👍"], "op", 2.0), Some("liked"));
        assert_eq!(f.react("telegram", "42", "7", &["🤔"], "op", 2.0), None);
        assert_eq!(f.react("telegram", "42", "8", &["👍"], "op", 2.0), None);
        assert!(f.preferences_text(8, 200.0).contains("turned these down"));
    }
}
