//! What an autonomous run may spend (port of `cron/spending.py`): which model it gets and how
//! the day's budget shapes it.
//!
//! * [`model_for_run`] picks the run's rung of `judging.ladder` (else
//!   `autonomy.models.<difficulty>`); while the budget is at `economy` the cheapest rung is
//!   used for that run without touching the task's own rung;
//! * [`climb_ladder`] retries a rejected answer one rung up without spending an attempt;
//! * [`lean`] and [`announce_budget_level`] apply and announce the budget levels of
//!   [`crate::guard::Guard::budget_level`].

use serde_json::{Value, json};

use crate::answers::Autonomy;
use crate::guard::at_least;
use crate::reports::Deliver;
use crate::settings::AutonomySettings;
use crate::tasks::{Task, clip, id, int};
use crate::write_json;

/// The day's budget is past 85 %: no self-assessment, critic or lesson calls.
pub fn lean(home: &Autonomy, now: f64) -> bool {
    at_least(home.guard.budget_level(now), "lean")
}

fn level_meaning(level: &str) -> &'static str {
    match level {
        "economy" => "economy: the cheapest model only, no climbing",
        "lean" => "lean: also no self-assessment, critic or lessons",
        "finishing" => "finishing: running tasks finish, no new task starts",
        "blocked" => "blocked: nothing runs until the budget resets tomorrow",
        _ => "back to normal",
    }
}

/// Tell the operator when the budget level changes (once per change, across processes).
/// Returns the new level when it changed.
pub async fn announce_budget_level(
    home: &Autonomy,
    deliver: &Deliver,
    settings: &AutonomySettings,
    now: f64,
) -> Option<String> {
    let guard = &home.guard;
    let level = guard.budget_level(now);
    let path = guard.directory.join("budget_level.json");
    let previous = {
        let _lock = clite_state::FileLock::acquire(&guard.directory.join(".budget_level.lock")).ok()?;
        let previous = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("level").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| "normal".into());
        if previous == level {
            return None;
        }
        let _ = write_json(&path, &json!({"level": level, "at": now}));
        previous
    };
    let used = guard.budget_used(now);
    guard.audit(
        "budget_level",
        now,
        json!({"level": level, "used": (used * 1000.0).round() / 1000.0, "previous": previous}),
    );
    if let (Some(deliver), Some(target)) = (deliver, settings.operator_target()) {
        let job = json!({"id": "budget", "name": "budget", "deliver": target});
        let message = format!("Daily budget at {:.0}% → {}.", used * 100.0, level_meaning(level));
        if let Err(e) = deliver.deliver(&job, &message).await {
            tracing::warn!("budget level change not delivered: {e}");
        }
    }
    Some(level.to_string())
}

/// `(rung, model)` of `judging.ladder` for this run, or `None` without a ladder. A task starts
/// on the bottom rung (one up when it was assessed as hard) and climbs one rung each time its
/// answer is rejected (`model_tier`).
pub fn ladder_rung(
    task: &Task,
    settings: &AutonomySettings,
    difficulty: Option<&str>,
) -> Option<(usize, String)> {
    let rungs = &settings.ladder;
    if rungs.is_empty() || !settings.judging_autonomy {
        return None;
    }
    let tier = match task.get("model_tier").filter(|v| !v.is_null()) {
        Some(_) => int(task, "model_tier").max(0) as usize,
        None => usize::from(difficulty == Some("hard") && rungs.len() > 1),
    };
    let tier = tier.min(rungs.len() - 1);
    Some((tier, rungs[tier].clone()))
}

/// What a run uses: a ladder entry or `autonomy.models.<difficulty>` (`None`: the default
/// model), and the rung to keep on the task.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    pub model: Option<String>,
    /// The rung to store as the task's `model_tier` (not set while economising).
    pub keep_tier: Option<usize>,
}

/// The model for this run. A ladder entry may carry a provider (`openrouter:vendor/model`);
/// the runner splits it.
pub fn model_for_run(
    task: &Task,
    settings: &AutonomySettings,
    difficulty: Option<&str>,
    budget_level: &str,
) -> ModelChoice {
    let economy = at_least(budget_level, "economy");
    // The budget running down picks the cheapest rung for this run only; the task's own rung
    // is kept for when the budget resets.
    let mut probe = task.clone();
    if economy {
        probe.insert("model_tier".into(), json!(0));
    }
    match ladder_rung(&probe, settings, difficulty) {
        Some((tier, entry)) => ModelChoice { model: Some(entry), keep_tier: (!economy).then_some(tier) },
        None if economy => ModelChoice { model: settings.model_for("easy"), keep_tier: None },
        None => ModelChoice { model: difficulty.and_then(|d| settings.model_for(d)), keep_tier: None },
    }
}

/// A rejected answer below the top rung: hand the task back at once to retry one rung up,
/// without spending one of its attempts. `None` when there is no ladder, no rung left, the
/// budget is economising, or the task is no longer this worker's; else the stronger model.
pub fn climb_ladder(
    home: &Autonomy,
    task: &Task,
    worker: &str,
    settings: &AutonomySettings,
    error: &str,
    feedback: &str,
    now: f64,
) -> Option<String> {
    let rungs = &settings.ladder;
    let tier =
        task.get("model_tier").filter(|v| !v.is_null()).map(|_| int(task, "model_tier").max(0) as usize)?;
    if rungs.is_empty() || tier + 1 >= rungs.len() || at_least(home.guard.budget_level(now), "economy") {
        return None;
    }
    let stronger = rungs[tier + 1].clone();
    let mut log: Vec<Value> = task.get("attempt_log").and_then(Value::as_array).cloned().unwrap_or_default();
    log.push(
        json!({"attempt": task.get("attempts"), "note": format!("{}: {}", rungs[tier], clip(error, 300))}),
    );
    let excess = log.len().saturating_sub(10);
    log.drain(..excess);
    home.queue.annotate(
        id(task),
        worker,
        json!({"model_tier": tier + 1, "feedback": feedback, "attempt_log": log}),
    );
    let reason = format!("judged not good enough on {}; retrying on {stronger}", rungs[tier]);
    home.queue.release(id(task), worker, &reason, now)?;
    home.guard.audit(
        "model_escalated",
        now,
        json!({"task": id(task), "frm": rungs[tier], "to": stronger, "reason": clip(error, 200)}),
    );
    Some(stronger)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Limits;
    use crate::tasks::{NewTask, text};

    fn settings(ladder: &[&str]) -> AutonomySettings {
        AutonomySettings {
            ladder: ladder.iter().map(|e| e.to_string()).collect(),
            models_easy: "cheap-model".into(),
            models_hard: "strong-model".into(),
            ..AutonomySettings::default()
        }
    }

    #[test]
    fn rungs_follow_difficulty_and_the_budget() {
        let s = settings(&["small", "medium", "large"]);
        let task = Task::new();
        assert_eq!(
            model_for_run(&task, &s, None, "normal"),
            ModelChoice { model: Some("small".into()), keep_tier: Some(0) }
        );
        assert_eq!(model_for_run(&task, &s, Some("hard"), "normal").model.as_deref(), Some("medium"));
        let mut climbed = Task::new();
        climbed.insert("model_tier".into(), json!(9));
        assert_eq!(model_for_run(&climbed, &s, None, "normal").model.as_deref(), Some("large"));
        assert_eq!(
            model_for_run(&climbed, &s, None, "economy"),
            ModelChoice { model: Some("small".into()), keep_tier: None }
        );
        let none = settings(&[]);
        assert_eq!(
            model_for_run(&task, &none, Some("hard"), "normal").model.as_deref(),
            Some("strong-model")
        );
        assert_eq!(model_for_run(&task, &none, Some("hard"), "lean").model.as_deref(), Some("cheap-model"));
        assert_eq!(model_for_run(&task, &none, None, "normal").model, None);
    }

    #[test]
    fn climbing_releases_without_spending_an_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let home = Autonomy::new(dir.path().join("a"), Limits::default());
        let s = settings(&["small", "large"]);
        home.queue.add(NewTask::new("summarise"), 1.0).unwrap();
        let task = home.queue.claim("w", 600.0, 1.0).unwrap().unwrap();
        assert_eq!(climb_ladder(&home, &task, "w", &s, "too short", "say more", 2.0), None, "no tier yet");
        home.queue.annotate(id(&task), "w", json!({"model_tier": 0}));
        let task = home.queue.get(id(&task)).unwrap();
        assert_eq!(
            climb_ladder(&home, &task, "w", &s, "too short", "say more", 2.0).as_deref(),
            Some("large")
        );
        let after = home.queue.get(id(&task)).unwrap();
        assert_eq!(
            (crate::tasks::status(&after), int(&after, "attempts"), int(&after, "model_tier")),
            ("pending", 0, 1)
        );
        assert_eq!(text(&after, "feedback"), "say more");
    }

    #[tokio::test]
    async fn level_changes_are_announced_once() {
        let dir = tempfile::tempdir().unwrap();
        let limits = Limits { max_tokens_per_day: 100, ..Limits::default() };
        let home = Autonomy::new(dir.path().join("a"), limits);
        let s = AutonomySettings::default();
        assert_eq!(announce_budget_level(&home, &None, &s, 10.0).await, None);
        home.guard.record_run("t", "done", 90, 0.0, 10.0);
        assert!(lean(&home, 10.0));
        assert_eq!(announce_budget_level(&home, &None, &s, 11.0).await.as_deref(), Some("lean"));
        assert_eq!(announce_budget_level(&home, &None, &s, 12.0).await, None);
    }
}
