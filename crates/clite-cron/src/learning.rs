//! What the loop learns from its own runs: lessons for similar tasks, credited by outcome
//! (port of `cron/learning.py`).
//!
//! A run is shown up to three lessons from similar earlier tasks ([`lessons_for`]); how it
//! ends raises or lowers their confidence ([`judge_lessons`]), so one that keeps not holding
//! up is shown as a hypothesis. After a run that needed retries, failed or escalated, a side
//! model writes a new lesson ([`learn`]), and the skills the run read are credited with its
//! outcome (`<home>/skills/.usage.json`, the Python build's sidecar).
//!
//! clite-rust difference: the Python build keeps lessons in the memory vault (`memory.db`,
//! kind `lesson`); this crate has no vault yet, so lessons live in
//! `<cron>/autonomy/lessons.json` with the same fields, labels and confidence rules. When the
//! vault is ported they move there.

use std::path::{Path, PathBuf};

use clite_providers::embeddings::{HashingEmbedder, cosine};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::scheduler::{SideModel, ToolUse};
use crate::tasks::{Task, clip, id, int, text};

/// Below this a lesson reads as a hypothesis (`agent/memory/corrections.py`).
pub const HYPOTHESIS_BELOW: f64 = 0.5;
pub const UNVERIFIED_BELOW: f64 = 0.6;
pub const UNVERIFIED_AGE_DAYS: f64 = 90.0;
const KEEP: usize = 500;
/// How close a lesson must be to the task to be shown.
const RELEVANT: f64 = 0.2;

static WORD: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^\W_]{4,}").unwrap());

/// One lesson, as the vault keeps it.
pub type Lesson = Map<String, Value>;

fn number(item: &Lesson, key: &str) -> f64 {
    item.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// How sure to be about a lesson, as a suffix for its line in the prompt (`label`).
pub fn label(item: &Lesson, now: f64) -> String {
    let confidence = item.get("confidence").and_then(Value::as_f64).unwrap_or(0.7);
    if confidence < HYPOTHESIS_BELOW {
        return " (hypothesis: did not hold up in recent tasks)".into();
    }
    let created = match number(item, "created_at") {
        c if c > 0.0 => c,
        _ => now,
    };
    let old = now - created > UNVERIFIED_AGE_DAYS * 86400.0 && number(item, "use_count") == 0.0;
    if confidence < UNVERIFIED_BELOW || old {
        let when = chrono::DateTime::from_timestamp(created as i64, 0)
            .unwrap_or_default()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d");
        return format!(" (unverified, from {when}: check or ask before relying on it)");
    }
    String::new()
}

/// The lessons of one home: `<cron>/autonomy/lessons.json`.
#[derive(Debug, Clone)]
pub struct LessonBook {
    pub directory: PathBuf,
}

impl LessonBook {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        LessonBook { directory: directory.into() }
    }

    pub fn path(&self) -> PathBuf {
        self.directory.join("lessons.json")
    }

    pub fn list(&self) -> Vec<Lesson> {
        std::fs::read_to_string(self.path())
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_array().cloned())
            .map(|l| l.into_iter().filter_map(|i| i.as_object().cloned()).collect())
            .unwrap_or_default()
    }

    fn change<T>(&self, apply: impl FnOnce(&mut Vec<Lesson>) -> T) -> std::io::Result<T> {
        std::fs::create_dir_all(&self.directory)?;
        let _lock = clite_state::FileLock::acquire(&self.directory.join(".lessons.lock"))?;
        let mut items = self.list();
        let result = apply(&mut items);
        let keep = items.len().saturating_sub(KEEP);
        let kept: Vec<Value> = items.split_off(keep).into_iter().map(Value::Object).collect();
        crate::write_json(&self.path(), &Value::Array(kept))?;
        Ok(result)
    }

    /// Keep a lesson; returns its id.
    pub fn add(&self, text: &str, tags: &[String], source: &str, confidence: f64, now: f64) -> Option<i64> {
        self.change(|items| {
            let next =
                items.iter().filter_map(|i| i.get("id").and_then(Value::as_i64)).max().unwrap_or(0) + 1;
            let item = json!({
                "id": next, "kind": "lesson", "text": text, "tags": tags, "source": source,
                "origin": "observed", "confidence": confidence, "use_count": 0,
                "created_at": now, "updated_at": now,
            });
            items.push(item.as_object().unwrap().clone());
            next
        })
        .map_err(|e| tracing::debug!("storing a lesson failed: {e}"))
        .ok()
    }

    /// Up to `limit` lessons close to `query`, closest first; each one shown is counted as used.
    pub fn search(&self, query: &str, limit: usize, now: f64) -> Vec<Lesson> {
        let items = self.list();
        if items.is_empty() || query.trim().is_empty() {
            return Vec::new();
        }
        let embedder = HashingEmbedder::new(256);
        let wanted = embedder.embed_query(query);
        let mut scored: Vec<(f64, Lesson)> = items
            .into_iter()
            .map(|item| {
                let tags = item
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|t| t.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
                    .unwrap_or_default();
                let body = format!("{} {tags}", item.get("text").and_then(Value::as_str).unwrap_or(""));
                (cosine(&wanted, &embedder.embed(&body)), item)
            })
            .filter(|(score, _)| *score >= RELEVANT)
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        let found: Vec<Lesson> = scored.into_iter().take(limit).map(|(_, item)| item).collect();
        let ids: Vec<i64> = found.iter().filter_map(|i| i.get("id").and_then(Value::as_i64)).collect();
        let _ = self.change(|items| {
            for item in items
                .iter_mut()
                .filter(|i| i.get("id").and_then(Value::as_i64).is_some_and(|x| ids.contains(&x)))
            {
                let used = item.get("use_count").and_then(Value::as_i64).unwrap_or(0) + 1;
                item.insert("use_count".into(), json!(used));
                item.insert("last_used_at".into(), json!(now));
            }
        });
        found
    }

    /// Raise or lower how sure to be about lessons (kept within 0.05..1.0).
    pub fn adjust_confidence(&self, ids: &[i64], delta: f64, now: f64) {
        if ids.is_empty() {
            return;
        }
        let changed = self.change(|items| {
            for item in items.iter_mut() {
                if item.get("id").and_then(Value::as_i64).is_some_and(|x| ids.contains(&x)) {
                    let confidence = item.get("confidence").and_then(Value::as_f64).unwrap_or(0.7);
                    item.insert("confidence".into(), json!((confidence + delta).clamp(0.05, 1.0)));
                    item.insert("updated_at".into(), json!(now));
                }
            }
        });
        if let Err(e) = changed {
            tracing::debug!("adjusting lesson confidence failed: {e}");
        }
    }
}

/// Lessons recorded by earlier tasks that look like this one, labelled, with their ids (judged
/// by how this run ends).
pub fn lessons_for(book: &LessonBook, task: &Task, now: f64) -> (Vec<String>, Vec<i64>) {
    let query = format!("{} {}", text(task, "title"), clip(&text(task, "prompt"), 300));
    let found = book.search(&query, 3, now);
    let ids = found.iter().filter_map(|i| i.get("id").and_then(Value::as_i64)).collect();
    let lines = found
        .iter()
        .map(|i| format!("{}{}", i.get("text").and_then(Value::as_str).unwrap_or(""), label(i, now)))
        .collect();
    (lines, ids)
}

/// Lessons shown to a run gain a little when it succeeds and lose more when it fails, so one
/// that keeps not holding up drops to a hypothesis.
pub fn judge_lessons(book: &LessonBook, ids: &[i64], status: &str, now: f64) {
    if ids.is_empty() || matches!(status, "stale" | "stopped" | "climbing" | "planned") {
        return;
    }
    book.adjust_confidence(ids, if status == "done" { 0.05 } else { -0.1 }, now);
}

/// `<home>/skills/.usage.json`: count whether a run that used skill `name` ended verified.
pub fn record_skill_outcome(skills_dir: &Path, name: &str, success: bool, now: f64) {
    let path = skills_dir.join(".usage.json");
    let written = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(skills_dir)?;
        let _lock = clite_state::FileLock::acquire(&skills_dir.join(".usage.lock"))?;
        let mut usage = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let entry = usage.entry(name.to_string()).or_insert_with(
            || json!({"use_count": 0, "created_by": "user", "created_at": now, "last_used_at": null}),
        );
        if !entry.is_object() {
            *entry = json!({});
        }
        let key = if success { "successes" } else { "failures" };
        let count = entry.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
        entry.as_object_mut().unwrap().insert(key.into(), json!(count));
        crate::write_json(&path, &Value::Object(usage))
    })();
    if let Err(e) = written {
        tracing::debug!("could not record the outcome of skill {name}: {e}");
    }
}

const LESSON_PROMPT: &str = "An autonomous task just ended. Write ONE lesson (max 2 sentences) that would help a future, \
similar task succeed faster: what approach worked or failed and why. Be concrete; no \
secrets. Reply with the lesson only.\n\nTask: {title}\n{prompt}\n\nOutcome: {status}\
{error}\nAttempts so far: {attempts}\nWhat this run did: {summary}";

/// What [`learn`] needs to know about the run that just ended.
pub struct Ended<'a> {
    pub status: &'a str,
    pub error: Option<&'a str>,
    pub tools: &'a [ToolUse],
    pub summary: String,
    pub lesson_ids: &'a [i64],
}

/// Where learning writes, and whether it may.
pub struct Learning<'a> {
    pub book: &'a LessonBook,
    pub skills_dir: &'a Path,
    /// `autonomy.lessons` and `memory.vault_enabled`, and the budget is not lean.
    pub lessons: bool,
    pub side: Option<&'a dyn SideModel>,
}

/// After a run: credit the skills it read, judge the lessons it was shown, and keep a lesson
/// when there is one to learn (the task needed retries, failed or escalated: a first-try
/// success teaches little and is not worth a model call). Returns the new lesson's id.
pub async fn learn(task: &Task, ended: &Ended<'_>, learning: &Learning<'_>, now: f64) -> Option<i64> {
    let status = ended.status;
    if matches!(status, "done" | "escalated" | "failed") {
        let mut skills: Vec<&str> = ended
            .tools
            .iter()
            .filter(|t| t.name == "skill_view")
            .filter_map(|t| t.args.get("name").and_then(Value::as_str))
            .filter(|n| !n.is_empty())
            .collect();
        skills.sort_unstable();
        skills.dedup();
        for name in skills {
            record_skill_outcome(learning.skills_dir, name, status == "done", now);
        }
    }
    judge_lessons(learning.book, ended.lesson_ids, status, now);
    let attempts = int(task, "attempts").max(1);
    if !learning.lessons
        || (status == "done" && attempts <= 1)
        || matches!(status, "stale" | "stopped" | "planned" | "climbing")
    {
        return None;
    }
    let error = ended.error.filter(|e| !e.is_empty()).map(|e| format!(" ({e})")).unwrap_or_default();
    let mut lesson = String::new();
    if let Some(side) = learning.side {
        let prompt = LESSON_PROMPT
            .replace("{title}", &text(task, "title"))
            .replace("{prompt}", &clip(&text(task, "prompt"), 800))
            .replace("{status}", status)
            .replace("{error}", &clip(&error, 300))
            .replace("{attempts}", &attempts.to_string())
            .replace("{summary}", &ended.summary);
        match side.complete("memory", &prompt, 200, 0.0).await {
            Ok(reply) => lesson = reply.text.trim().to_string(),
            Err(e) => tracing::debug!("lesson generation failed: {e}"),
        }
    }
    if lesson.is_empty() {
        lesson = format!(
            "Task '{}' ended {status}{error} after {attempts} attempt(s); it tried: {}",
            text(task, "title"),
            ended.summary
        );
    }
    let title = text(task, "title").to_lowercase();
    let tags: Vec<String> = WORD.find_iter(&title).take(6).map(|m| m.as_str().to_string()).collect();
    learning.book.add(&lesson, &tags, &format!("task:{}", id(task)), 0.7, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scripted;

    fn task(title: &str, attempts: i64) -> Task {
        json!({"id": "t1", "title": title, "prompt": "do it", "attempts": attempts})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn lessons_are_found_for_similar_tasks_and_labelled() {
        let dir = tempfile::tempdir().unwrap();
        let book = LessonBook::new(dir.path());
        let a = book.add(
            "Renewing certificates needs the DNS token first",
            &["certificate".into()],
            "task:x",
            0.7,
            10.0,
        );
        book.add("Backups on vm-db finish after 03:00", &[], "task:y", 0.4, 10.0);
        let (lines, ids) = lessons_for(&book, &task("Renew the TLS certificate", 1), 20.0);
        assert_eq!(ids, vec![a.unwrap()]);
        assert_eq!(lines, vec!["Renewing certificates needs the DNS token first".to_string()]);
        assert_eq!(book.list()[0]["use_count"], 1);
        let (lines, _) = lessons_for(&book, &task("When do backups on vm-db finish", 1), 20.0);
        assert!(lines[0].ends_with("(hypothesis: did not hold up in recent tasks)"), "{lines:?}");
        assert!(lessons_for(&book, &task("zzz qqq", 1), 20.0).0.is_empty());
    }

    #[test]
    fn an_old_unused_lesson_reads_as_unverified() {
        let item = json!({"confidence": 0.7, "created_at": 1.0, "use_count": 0}).as_object().unwrap().clone();
        assert!(label(&item, 100.0 * 86400.0).starts_with(" (unverified, from "));
        let used = json!({"confidence": 0.7, "created_at": 1.0, "use_count": 2}).as_object().unwrap().clone();
        assert_eq!(label(&used, 100.0 * 86400.0), "");
    }

    #[test]
    fn outcomes_move_the_confidence_of_lessons_shown() {
        let dir = tempfile::tempdir().unwrap();
        let book = LessonBook::new(dir.path());
        let a = book.add("x", &[], "s", 0.7, 1.0).unwrap();
        judge_lessons(&book, &[a], "done", 2.0);
        judge_lessons(&book, &[a], "climbing", 2.0);
        assert!((book.list()[0]["confidence"].as_f64().unwrap() - 0.75).abs() < 1e-9);
        for _ in 0..10 {
            judge_lessons(&book, &[a], "failed", 3.0);
        }
        assert_eq!(book.list()[0]["confidence"], 0.05);
    }

    #[tokio::test]
    async fn a_hard_won_success_leaves_a_lesson_and_credits_skills() {
        let dir = tempfile::tempdir().unwrap();
        let book = LessonBook::new(dir.path().join("autonomy"));
        let skills = dir.path().join("skills");
        let side = Scripted::new(&["Check the DNS token before renewing."]);
        let tools =
            vec![ToolUse { name: "skill_view".into(), args: json!({"name": "certs"}), ..ToolUse::default() }];
        let learning = Learning { book: &book, skills_dir: &skills, lessons: true, side: Some(&side) };
        let ended = Ended {
            status: "done",
            error: None,
            tools: &tools,
            summary: "skill_view(name='certs')".into(),
            lesson_ids: &[],
        };
        // A first-try success teaches little: no lesson, but the skill is credited.
        assert!(learn(&task("Renew the TLS certificate", 1), &ended, &learning, 5.0).await.is_none());
        let made = learn(&task("Renew the TLS certificate", 3), &ended, &learning, 6.0).await.unwrap();
        let lesson = &book.list()[0];
        assert_eq!(
            (lesson["id"].as_i64(), lesson["text"].as_str()),
            (Some(made), Some("Check the DNS token before renewing."))
        );
        assert_eq!(lesson["tags"], json!(["renew", "certificate"]));
        assert_eq!(lesson["source"], "task:t1");
        let (kind, prompt) = side.prompts.lock().unwrap()[0].clone();
        assert_eq!(kind, "memory");
        assert!(prompt.contains("Outcome: done\nAttempts so far: 3"));
        let usage: Value =
            serde_json::from_str(&std::fs::read_to_string(skills.join(".usage.json")).unwrap()).unwrap();
        assert_eq!(usage["certs"]["successes"], 2);
    }

    #[tokio::test]
    async fn without_a_side_model_the_lesson_is_the_outcome_itself() {
        let dir = tempfile::tempdir().unwrap();
        let book = LessonBook::new(dir.path());
        let skills = dir.path().join("skills");
        let learning = Learning { book: &book, skills_dir: &skills, lessons: true, side: None };
        let ended = Ended {
            status: "failed",
            error: Some("timeout"),
            tools: &[],
            summary: "no tools".into(),
            lesson_ids: &[],
        };
        learn(&task("Check backups", 2), &ended, &learning, 1.0).await.unwrap();
        assert_eq!(
            book.list()[0]["text"],
            "Task 'Check backups' ended failed (timeout) after 2 attempt(s); it tried: no tools"
        );
        let off = Learning { lessons: false, ..learning };
        assert!(learn(&task("Check backups", 2), &ended, &off, 1.0).await.is_none());
        let stopped = Ended { status: "stopped", ..ended };
        assert!(
            learn(&task("Check backups", 2), &stopped, &Learning { lessons: true, ..off }, 1.0)
                .await
                .is_none()
        );
    }
}
