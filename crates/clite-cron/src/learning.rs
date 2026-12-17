//! What the loop learns from its own runs: lessons for similar tasks, credited by outcome
//! (port of `cron/learning.py`).
//!
//! A run is shown up to three lessons from similar earlier tasks ([`lessons_for`]); how it
//! ends raises or lowers their confidence ([`judge_lessons`]), so one that keeps not holding
//! up is shown as a hypothesis. After a run that needed retries, failed or escalated, a side
//! model writes a new lesson ([`learn`]), and the skills the run read are credited with its
//! outcome (`<home>/skills/.usage.json`, the Python build's sidecar).
//!
//! Lessons are kept in the memory vault (kind `lesson`), reached through
//! [`crate::memory::CronMemory`]; without a vault nothing is shown or kept.

use std::path::Path;

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Value, json};

use crate::memory::{CronMemory, NewMemory};
use crate::scheduler::{SideModel, ToolUse};
use crate::tasks::{Task, clip, id, int, text};

static WORD: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^\W_]{4,}").unwrap());

/// Lessons recorded by earlier tasks that look like this one, labelled, with their ids (judged
/// by how this run ends).
pub fn lessons_for(memory: Option<&dyn CronMemory>, task: &Task, now: f64) -> (Vec<String>, Vec<i64>) {
    let Some(memory) = memory else { return (Vec::new(), Vec::new()) };
    let query = format!("{} {}", text(task, "title"), clip(&text(task, "prompt"), 300));
    let found = memory.search(&query, &["lesson"], 3, now);
    let ids = found.iter().map(|i| i.id).collect();
    let lines = found.iter().map(|i| format!("{}{}", i.text, i.label)).collect();
    (lines, ids)
}

/// Lessons shown to a run gain a little when it succeeds and lose more when it fails, so one
/// that keeps not holding up drops to a hypothesis.
pub fn judge_lessons(memory: Option<&dyn CronMemory>, ids: &[i64], status: &str) {
    let Some(memory) = memory else { return };
    if ids.is_empty() || matches!(status, "stale" | "stopped" | "climbing" | "planned") {
        return;
    }
    memory.adjust_confidence(ids, if status == "done" { 0.05 } else { -0.1 });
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
    /// The vault lessons go to (`None`: none are kept).
    pub memory: Option<&'a dyn CronMemory>,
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
    judge_lessons(learning.memory, ended.lesson_ids, status);
    let attempts = int(task, "attempts").max(1);
    let memory = learning.memory?;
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
    memory.add(NewMemory {
        kind: "lesson".into(),
        text: lesson,
        tags,
        source: format!("task:{}", id(task)),
        origin: "observed".into(),
        confidence: 0.7,
        at: now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeMemory, Scripted};

    fn task(title: &str, attempts: i64) -> Task {
        json!({"id": "t1", "title": title, "prompt": "do it", "attempts": attempts})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn lessons_are_found_for_similar_tasks_and_labelled() {
        let memory = FakeMemory::default();
        let a = memory.push("lesson", "Renewing certificates needs the DNS token first", 0.7, 10.0);
        memory.push("lesson", "Backups on vm-db finish after 03:00", 0.4, 10.0);
        memory.push("fact", "The certificate for the TLS site renews monthly", 0.7, 10.0);
        let (lines, ids) = lessons_for(Some(&memory), &task("Renew the TLS certificate", 1), 20.0);
        assert_eq!(ids, vec![a]);
        assert_eq!(lines, vec!["Renewing certificates needs the DNS token first".to_string()]);
        let (lines, _) = lessons_for(Some(&memory), &task("When do backups on vm-db finish", 1), 20.0);
        assert!(lines[0].ends_with("(hypothesis: did not hold up in recent tasks)"), "{lines:?}");
        assert!(lessons_for(Some(&memory), &task("zzz qqq", 1), 20.0).0.is_empty());
        assert!(lessons_for(None, &task("Renew the TLS certificate", 1), 20.0).0.is_empty());
    }

    #[test]
    fn outcomes_move_the_confidence_of_lessons_shown() {
        let memory = FakeMemory::default();
        let a = memory.push("lesson", "x", 0.7, 1.0);
        judge_lessons(Some(&memory), &[a], "done");
        judge_lessons(Some(&memory), &[a], "climbing");
        assert!((memory.items.lock().unwrap()[0].confidence - 0.75).abs() < 1e-9);
        for _ in 0..10 {
            judge_lessons(Some(&memory), &[a], "failed");
        }
        assert_eq!(memory.items.lock().unwrap()[0].confidence, 0.05);
    }

    #[tokio::test]
    async fn a_hard_won_success_leaves_a_lesson_and_credits_skills() {
        let dir = tempfile::tempdir().unwrap();
        let memory = FakeMemory::default();
        let skills = dir.path().join("skills");
        let side = Scripted::new(&["Check the DNS token before renewing."]);
        let tools =
            vec![ToolUse { name: "skill_view".into(), args: json!({"name": "certs"}), ..ToolUse::default() }];
        let learning =
            Learning { memory: Some(&memory), skills_dir: &skills, lessons: true, side: Some(&side) };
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
        let lesson = memory.added.lock().unwrap()[0].clone();
        assert_eq!(made, 1);
        assert_eq!(
            lesson,
            NewMemory {
                kind: "lesson".into(),
                text: "Check the DNS token before renewing.".into(),
                tags: vec!["renew".into(), "certificate".into()],
                source: "task:t1".into(),
                origin: "observed".into(),
                confidence: 0.7,
                at: 6.0,
            }
        );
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
        let memory = FakeMemory::default();
        let skills = dir.path().join("skills");
        let learning = Learning { memory: Some(&memory), skills_dir: &skills, lessons: true, side: None };
        let ended = Ended {
            status: "failed",
            error: Some("timeout"),
            tools: &[],
            summary: "no tools".into(),
            lesson_ids: &[],
        };
        learn(&task("Check backups", 2), &ended, &learning, 1.0).await.unwrap();
        assert_eq!(
            memory.added.lock().unwrap()[0].text,
            "Task 'Check backups' ended failed (timeout) after 2 attempt(s); it tried: no tools"
        );
        let off = Learning { lessons: false, ..learning };
        assert!(learn(&task("Check backups", 2), &ended, &off, 1.0).await.is_none());
        let no_vault = Learning { lessons: true, memory: None, ..off };
        assert!(learn(&task("Check backups", 2), &ended, &no_vault, 1.0).await.is_none());
        let stopped = Ended { status: "stopped", ..ended };
        let on = Learning { memory: Some(&memory), ..no_vault };
        assert!(learn(&task("Check backups", 2), &stopped, &on, 1.0).await.is_none());
    }
}
