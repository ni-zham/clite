//! What the autonomous loop tells the operator (port of `cron/reports.py`): escalated
//! questions (with a reminder halfway and, at the timeout, the task's stated default),
//! finished results, and the morning brief (or, with `autonomy.morning_brief` off, the older
//! rolling daily digest). Everything goes out through the scheduler's [`Deliverer`], the same
//! messaging path cron jobs use.

use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Timelike};
use serde_json::{Map, Value, json};

use crate::answers::Autonomy;
use crate::goals::{ACTIVE, GoalStore};
use crate::operator::question_buttons;
use crate::scheduler::Deliverer;
use crate::settings::{AutonomySettings, is_chat};
use crate::tasks::{ESCALATED, Task, clip, escalated_at, given_up, id, int, num, status, text};

pub type Deliver = Option<Arc<dyn Deliverer>>;

// ── local time ───────────────────────────────────────────────────────────────────────────

/// `now` in `initiative.timezone` (an IANA name), else in the machine's zone.
pub fn local_time(now: f64, timezone: &str) -> DateTime<FixedOffset> {
    let utc = DateTime::from_timestamp(now as i64, 0).unwrap_or_default();
    if !timezone.is_empty() {
        match timezone.parse::<chrono_tz::Tz>() {
            Ok(tz) => return utc.with_timezone(&tz).fixed_offset(),
            Err(_) => tracing::warn!("unknown initiative.timezone {timezone:?}; using the system time zone"),
        }
    }
    utc.with_timezone(&chrono::Local).fixed_offset()
}

/// Whether `now` falls in `window` (`HH:MM-HH:MM`, may wrap midnight).
pub fn in_quiet_hours(now: f64, window: &str, timezone: &str) -> bool {
    let parse = |part: &str| -> Option<u32> {
        let (h, m) = part.trim().split_once(':')?;
        if h.is_empty() || h.len() > 2 || m.len() != 2 {
            return None;
        }
        Some(h.parse::<u32>().ok()? * 60 + m.parse::<u32>().ok()?)
    };
    let Some((start, end)) = window.split_once('-').and_then(|(a, b)| Some((parse(a)?, parse(b)?))) else {
        return false;
    };
    let local = local_time(now, timezone);
    let minute = local.hour() * 60 + local.minute();
    if start <= end { start <= minute && minute < end } else { minute >= start || minute < end }
}

// ── telling the operator about one task ──────────────────────────────────────────────────

/// Where news of `task` goes: its own `deliver`, else `autonomy.escalate_to`.
pub fn escalation_target(task: &Task, settings: &AutonomySettings) -> String {
    match text(task, "deliver") {
        t if t.is_empty() => settings.escalate_to.clone(),
        t => t,
    }
}

/// Whether there is a chat that news of `task` can go to.
fn has_chat(task: &Task, deliver: &Deliver, settings: &AutonomySettings) -> bool {
    deliver.is_some() && is_chat(&escalation_target(task, settings))
}

/// Send `message` about `task`; `false` when there is nowhere to send it or it failed (the
/// task's state is on disk either way).
pub async fn notify(
    task: &Task,
    message: &str,
    deliver: &Deliver,
    settings: &AutonomySettings,
    label: &str,
    buttons: Option<Value>,
) -> bool {
    let Some(deliver) = deliver.as_ref().filter(|_| has_chat(task, deliver, settings)) else { return false };
    let target = escalation_target(task, settings);
    let mut job = json!({
        "id": id(task),
        "name": format!("{label}: {}", text(task, "title")),
        "deliver": target,
        "origin": task.get("origin").cloned().unwrap_or(Value::Null),
    });
    if let Some(buttons) = buttons {
        job["buttons"] = buttons;
    }
    match deliver.deliver(&job, message).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("notifying about task {} failed: {e}", id(task));
            false
        }
    }
}

fn hours_text(hours: f64) -> String {
    if hours.fract() == 0.0 { format!("{}", hours as i64) } else { format!("{hours}") }
}

pub fn question_text(task: &Task, hours: f64, reminder: bool) -> String {
    let default = text(task, "escalation_default");
    let mut lines = vec![format!("{}{}", if reminder { "Reminder: " } else { "" }, text(task, "escalation"))];
    if !default.is_empty() {
        lines.push(format!("If there is no answer within {} h I will: {default}", hours_text(hours)));
    }
    lines.push(format!("Answer with a button, or in text: #{} <your answer>", id(task)));
    lines.join("\n\n")
}

/// When the operator was told what an escalated task waits for.
const TOLD: &str = "escalation_notified_at";
/// How long a message about an escalated task that could not be sent is tried again.
const TELL_SECONDS: f64 = 86400.0;

/// Tell the operator what an escalated task waits for, once: the question with its buttons, or
/// that the task was given up. Whoever claims the notice sends it. One that could not be sent is
/// given back, and [`settle_escalations`] tries it again.
pub async fn tell_escalation(
    home: &Autonomy,
    task: &Task,
    deliver: &Deliver,
    settings: &AutonomySettings,
    now: f64,
) {
    if !has_chat(task, deliver, settings) || !home.queue.claim_notice(id(task), TOLD, now) {
        return;
    }
    let sent = if given_up(task) {
        let why = text(task, "escalation");
        let attempts = int(task, "attempts");
        let message = match why.strip_prefix("failed after ").and_then(|w| w.split_once(": ")) {
            Some((_, error)) if attempts == 1 => format!("Gave up after 1 attempt: {error}"),
            Some((_, error)) => format!("Gave up after {attempts} attempts: {error}"),
            None => format!("Gave up: {why}"),
        };
        notify(task, &message, deliver, settings, "failed", None).await
    } else {
        let buttons = question_buttons(id(task), !text(task, "escalation_default").is_empty());
        let message = question_text(task, settings.escalation_timeout_hours, false);
        notify(task, &message, deliver, settings, "needs you", Some(buttons)).await
    };
    if !sent {
        home.queue.release_notice(id(task), TOLD);
    }
}

/// Tell the operator what they have not heard of yet (the chat was down, or no run was left to
/// say it). Remind once halfway; at the timeout, continue with the stated default (if any).
/// Returns how many tasks resumed with their default. A question without a default keeps waiting:
/// proceeding blind is exactly what a person was asked to prevent.
pub async fn settle_escalations(
    home: &Autonomy,
    deliver: &Deliver,
    settings: &AutonomySettings,
    now: f64,
) -> usize {
    let hours = settings.escalation_timeout_hours;
    let reachable = crate::channels::degraded(&home.queue.directory).is_none();
    let mut resumed = 0;
    for task in home.queue.list(Some(ESCALATED)) {
        if reachable && num(&task, TOLD) <= 0.0 && now - escalated_at(&task) < TELL_SECONDS {
            tell_escalation(home, &task, deliver, settings, now).await;
        }
        let asked = num(&task, "escalated_at");
        if asked <= 0.0 || hours <= 0.0 {
            continue; // given up, or questions wait for ever
        }
        let waited = now - asked;
        let default = text(&task, "escalation_default");
        if waited >= hours * 3600.0 && !default.is_empty() {
            let note = format!(
                "(No answer from the operator within {} h.) Proceed with your stated default: {default}",
                hours_text(hours)
            );
            if home.queue.reply(id(&task), &note, now).is_err() {
                continue;
            }
            home.guard.audit(
                "task_reply",
                now,
                json!({"task": id(&task), "by": "timeout (stated default)", "text": clip(&default, 300)}),
            );
            let message = format!("No answer in {} h; continuing with: {default}", hours_text(hours));
            notify(&task, &message, deliver, settings, "continuing", None).await;
            resumed += 1;
        } else if waited >= hours * 1800.0 && home.queue.claim_notice(id(&task), "escalation_reminded", now) {
            let buttons = question_buttons(id(&task), !default.is_empty());
            let message = question_text(&task, hours, true);
            if !notify(&task, &message, deliver, settings, "still waiting", Some(buttons)).await {
                home.queue.release_notice(id(&task), "escalation_reminded");
            }
        }
    }
    resumed
}

// ── the daily report ─────────────────────────────────────────────────────────────────────

/// Guards `digest.json` and `brief.json`.
const DIGEST_LOCK: &str = ".digest.lock";

fn titles(items: &[&Task], prefix: &str, limit: usize) -> String {
    items
        .iter()
        .take(limit)
        .map(|t| format!("  - {prefix}{}: {}", id(t), clip(&text(t, "title"), 70)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Today's tokens and cost in one sentence.
pub fn spent_line(home: &Autonomy, now: f64, lead: &str) -> String {
    let today = home.guard.today(now);
    let tokens = today["tokens"].as_u64().unwrap_or(0);
    let grouped = {
        let digits = tokens.to_string();
        let mut out = String::new();
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(c);
        }
        out
    };
    format!("{lead}: {grouped} tokens, ${:.2}.", today["cost_usd"].as_f64().unwrap_or(0.0))
}

fn goal_lines(home: &Autonomy, width: usize) -> Vec<String> {
    GoalStore::new(home.guard.clone())
        .list(Some(ACTIVE))
        .into_iter()
        .take(5)
        .map(|g| format!("  - {}: {}", clip(&g.title, 60), clip(&g.latest_progress(), width)))
        .collect()
}

fn operator_target(settings: &AutonomySettings, deliver: &Deliver) -> Option<String> {
    deliver.as_ref()?;
    settings.operator_target().map(str::to_string)
}

/// Once a day, tell the operator what the loop did and what waits for them.
pub async fn daily_digest(home: &Autonomy, deliver: &Deliver, settings: &AutonomySettings, now: f64) -> bool {
    if !settings.daily_digest {
        return false;
    }
    if settings.morning_brief {
        return morning_brief(home, deliver, settings, now).await;
    }
    let Some(target) = operator_target(settings, deliver) else { return false };
    let path = home.queue.directory.join("digest.json");
    let claimed = crate::try_change(&path, DIGEST_LOCK, |data: &mut Map<String, Value>| {
        let last = data.get("sent_at").and_then(Value::as_f64).unwrap_or(0.0);
        if last > 0.0 && now - last < 86400.0 {
            return None;
        }
        data.insert("sent_at".into(), json!(now));
        (last > 0.0).then_some(last) // without one before, the first day starts now
    });
    let Some(last) = claimed.flatten() else { return false };
    let tasks = home.queue.list(None);
    let since = |t: &&Task| num(t, "finished_at") >= last;
    let done: Vec<&Task> = tasks.iter().filter(|t| status(t) == "done").filter(since).collect();
    let failed: Vec<&Task> =
        tasks.iter().filter(|t| matches!(status(t), "failed" | "cancelled")).filter(since).collect();
    let waiting: Vec<&Task> = tasks.iter().filter(|t| status(t) == ESCALATED).collect();
    let proposals = tasks.iter().filter(|t| status(t) == "proposed").count();
    let pending = tasks.iter().filter(|t| matches!(status(t), "pending" | "running" | "waiting")).count();
    let mut lines = vec![
        format!(
            "Since the last digest: {} done, {} failed or cancelled; {pending} queued or running.",
            done.len(),
            failed.len()
        ),
        spent_line(home, now, "Spent today"),
    ];
    if !done.is_empty() {
        lines.push(format!("Done:\n{}", titles(&done, "", 8)));
    }
    if !waiting.is_empty() {
        lines
            .push(format!("Waiting for your answer (reply '#<id> <answer>'):\n{}", titles(&waiting, "#", 8)));
    }
    if proposals > 0 {
        lines.push(format!("{proposals} proposal(s) to decide: clite-rust tasks proposals"));
    }
    for goal in GoalStore::new(home.guard.clone()).list(Some(ACTIVE)).into_iter().take(5) {
        lines.push(format!("Goal {}: {}", clip(&goal.title, 60), clip(&goal.latest_progress(), 160)));
    }
    if let Some(stop) = home.guard.stopped() {
        lines.push(format!(
            "The loop is STOPPED: {}. Resume with: clite-rust tasks start",
            stop["reason"].as_str().unwrap_or("")
        ));
    }
    let job = json!({"id": "digest", "name": "C-lite daily", "deliver": target, "origin": null});
    if let Err(e) = deliver.as_ref().unwrap().deliver(&job, &lines.join("\n\n")).await {
        tracing::warn!("daily digest not delivered: {e}");
        crate::try_change(&path, DIGEST_LOCK, |data: &mut Map<String, Value>| {
            data.insert("sent_at".into(), json!(last)); // give the claim back
        });
        return false;
    }
    true
}

/// Whether today's brief is due (first tick after the quiet hours), and when the previous one
/// went out. Claimed under the lock, so the daemon and a manual tick send it once.
fn brief_due(home: &Autonomy, settings: &AutonomySettings, now: f64) -> Option<f64> {
    let local = local_time(now, &settings.timezone);
    if in_quiet_hours(now, &settings.quiet_hours, &settings.timezone) || local.hour() >= 22 {
        return None; // not in the middle of the night, and not as a late-evening surprise
    }
    let today = local.format("%Y-%m-%d").to_string();
    let path = home.queue.directory.join("brief.json");
    crate::try_change(&path, DIGEST_LOCK, |data: &mut Map<String, Value>| {
        if data.get("date").and_then(Value::as_str) == Some(today.as_str()) {
            return None;
        }
        let mut previous = std::mem::take(data);
        previous.remove("previous");
        data.insert("date".into(), json!(today));
        data.insert("sent_at".into(), json!(now));
        if previous.is_empty() {
            return None; // the first brief is tomorrow's
        }
        let last = previous.get("sent_at").and_then(Value::as_f64).filter(|v| *v > 0.0);
        data.insert("previous".into(), Value::Object(previous));
        Some(last.unwrap_or(now - 86400.0))
    })
    .flatten()
}

fn give_back(home: &Autonomy) {
    let path = home.queue.directory.join("brief.json");
    crate::try_change(&path, DIGEST_LOCK, |data: &mut Map<String, Value>| {
        *data = data.remove("previous").and_then(|p| p.as_object().cloned()).unwrap_or_default();
    });
}

static DATE: once_cell::sync::Lazy<regex::Regex> =
    once_cell::sync::Lazy::new(|| regex::Regex::new(r"\b(\d{4}-\d{2}-\d{2})\b").unwrap());

/// Open loops and facts in memory that name a date in the next `days` (local days).
pub fn upcoming(home: &Autonomy, settings: &AutonomySettings, now: f64, days: i64) -> Vec<String> {
    let Some(memory) = home.memory() else { return Vec::new() };
    let today = local_time(now, &settings.timezone).date_naive();
    let mut found: Vec<(chrono::NaiveDate, String)> = Vec::new();
    for item in memory.items(&["open_loop", "fact"], 300, now) {
        let day = DATE
            .captures_iter(&item.text)
            .filter_map(|c| chrono::NaiveDate::parse_from_str(&c[1], "%Y-%m-%d").ok())
            .find(|day| (0..=days).contains(&(*day - today).num_days()));
        if let Some(day) = day {
            found.push((day, clip(&item.text, 140)));
        }
    }
    found.sort();
    found.into_iter().take(6).map(|(day, text)| format!("  - {day}: {text}")).collect()
}

/// Once a day, the first tick after `initiative.quiet_hours`: what happened, goals, what waits
/// for the operator. Nothing is sent on a day with nothing to say.
pub async fn morning_brief(
    home: &Autonomy,
    deliver: &Deliver,
    settings: &AutonomySettings,
    now: f64,
) -> bool {
    let Some(target) = operator_target(settings, deliver) else { return false };
    let Some(since) = brief_due(home, settings, now) else { return false };
    let tasks = home.queue.list(None);
    let finished: Vec<&Task> = tasks.iter().filter(|t| num(t, "finished_at") >= since).collect();
    let done: Vec<&Task> = finished.iter().copied().filter(|t| status(t) == "done").collect();
    let failed: Vec<&Task> =
        finished.iter().copied().filter(|t| matches!(status(t), "failed" | "cancelled")).collect();
    let waiting: Vec<&Task> = tasks.iter().filter(|t| status(t) == ESCALATED).collect();
    let proposals = tasks.iter().filter(|t| status(t) == "proposed").count();
    let mut sections = Vec::new();
    if !done.is_empty() || !failed.is_empty() {
        sections.push(format!("Since yesterday: {} done, {} failed or cancelled.", done.len(), failed.len()));
    }
    if !done.is_empty() {
        sections.push(format!("Done:\n{}", titles(&done, "", 6)));
    }
    if !failed.is_empty() {
        sections.push(format!("Did not work out:\n{}", titles(&failed, "", 6)));
    }
    let night = crate::ideas::last_night(&home.queue.directory, since);
    let ideas: Vec<String> = night
        .as_ref()
        .and_then(|n| n.get("proposed"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|i| {
            let field = |k: &str| i.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            format!("  - {}: {} ({})", field("id"), clip(&field("title"), 80), clip(&field("why"), 100))
        })
        .collect();
    if !ideas.is_empty() {
        let considered =
            night.as_ref().and_then(|n| n.get("considered")).and_then(Value::as_u64).unwrap_or(0);
        sections.push(format!("New ideas from last night ({considered} considered):\n{}", ideas.join("\n")));
    }
    if !waiting.is_empty() {
        sections
            .push(format!("Waiting for your answer (reply '#<id> <answer>'):\n{}", titles(&waiting, "#", 6)));
    }
    if proposals > 0 {
        sections.push(format!(
            "{proposals} proposal(s) to decide: tap the buttons, or clite-rust tasks proposals"
        ));
    }
    let goals = goal_lines(home, 140);
    if !goals.is_empty() {
        sections.push(format!("Goals:\n{}", goals.join("\n")));
    }
    let upcoming = upcoming(home, settings, now, 7);
    if !upcoming.is_empty() {
        sections.push(format!("Coming up:\n{}", upcoming.join("\n")));
    }
    let stop = home.guard.stopped();
    if let Some(stop) = &stop {
        sections.push(format!(
            "The loop is STOPPED: {}. Resume with: clite-rust tasks start",
            stop["reason"].as_str().unwrap_or("")
        ));
    }
    if done.is_empty()
        && failed.is_empty()
        && waiting.is_empty()
        && goals.is_empty()
        && upcoming.is_empty()
        && stop.is_none()
        && ideas.is_empty()
    {
        return false; // a quiet day: no message beats a message about nothing
    }
    sections.push(spent_line(home, now, "Spent today so far"));
    let reference = home.feedback.remember("brief", "morning brief", None, now);
    let job = json!({"id": "brief", "name": "C-lite morning", "deliver": target, "origin": null,
                     "feedback_ref": reference});
    if let Err(e) = deliver.as_ref().unwrap().deliver(&job, &sections.join("\n\n")).await {
        tracing::warn!("morning brief not delivered: {e}");
        give_back(home);
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Limits;
    use crate::tasks::NewTask;
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sink {
        sent: Mutex<Vec<(Value, String)>>,
        down: Mutex<bool>,
    }

    #[async_trait]
    impl Deliverer for Sink {
        async fn deliver(&self, job: &Value, text: &str) -> Result<(), String> {
            if *self.down.lock().unwrap() {
                return Err("down".into());
            }
            self.sent.lock().unwrap().push((job.clone(), text.to_string()));
            Ok(())
        }
    }

    fn setup() -> (tempfile::TempDir, Autonomy, Arc<Sink>, Deliver, AutonomySettings) {
        let dir = tempfile::tempdir().unwrap();
        let home = Autonomy::new(dir.path().join("autonomy"), Limits::default());
        let sink = Arc::new(Sink::default());
        let deliver: Deliver = Some(sink.clone());
        let settings = AutonomySettings {
            escalate_to: "telegram:42".into(),
            timezone: "UTC".into(),
            ..AutonomySettings::default()
        };
        (dir, home, sink, deliver, settings)
    }

    const NOON: f64 = 1_767_268_800.0; // 2026-01-01 12:00 UTC

    #[test]
    fn quiet_hours_wrap_midnight() {
        assert!(in_quiet_hours(NOON, "11:00-13:00", "UTC"));
        assert!(!in_quiet_hours(NOON, "02:00-07:00", "UTC"));
        assert!(in_quiet_hours(NOON, "22:00-12:30", "UTC"));
        assert!(!in_quiet_hours(NOON, "nonsense", "UTC"));
        assert!(in_quiet_hours(NOON, "18:00-20:00", "Asia/Jakarta")); // 19:00 there
    }

    #[tokio::test]
    async fn escalations_remind_then_take_the_default() {
        let (_d, home, sink, deliver, settings) = setup();
        let t = home.queue.add(NewTask::new("deploy"), NOON).unwrap().unwrap();
        home.queue.claim("w", 600.0, NOON).unwrap();
        let asked = home.queue.escalate(id(&t), "w", "Which host?", "", "use staging", NOON).unwrap();
        tell_escalation(&home, &asked, &deliver, &settings, NOON).await;
        assert_eq!(sink.sent.lock().unwrap().drain(..).count(), 1);
        assert_eq!(settle_escalations(&home, &deliver, &settings, NOON + 3600.0).await, 0);
        assert!(sink.sent.lock().unwrap().is_empty());
        assert_eq!(settle_escalations(&home, &deliver, &settings, NOON + 7.0 * 3600.0).await, 0);
        assert_eq!(settle_escalations(&home, &deliver, &settings, NOON + 8.0 * 3600.0).await, 0);
        {
            let sent = sink.sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "reminded exactly once");
            assert!(sent[0].1.starts_with("Reminder: Which host?"));
            assert_eq!(sent[0].0["buttons"][0][0]["callback_data"], format!("oq:{}:default", id(&t)));
        }
        assert_eq!(settle_escalations(&home, &deliver, &settings, NOON + 13.0 * 3600.0).await, 1);
        let task = home.queue.get(id(&t)).unwrap();
        assert_eq!(status(&task), "pending");
        assert!(text(&task, "human_reply").contains("use staging"));
    }

    #[tokio::test]
    async fn what_the_chat_missed_is_told_once_it_is_back() {
        let (_d, home, sink, deliver, settings) = setup();
        let mut waiting = Vec::new();
        for (title, attempts) in [("deploy", 3), ("backup", 1)] {
            let new = NewTask { max_attempts: attempts, ..NewTask::new(title) };
            let task = home.queue.add(new, NOON).unwrap().unwrap();
            home.queue.claim_one(id(&task), "w", 600.0, NOON).unwrap().unwrap();
            waiting.push(id(&task).to_string());
        }
        *sink.down.lock().unwrap() = true;
        let asked = home.queue.escalate(&waiting[0], "w", "Which host?", "", "", NOON).unwrap();
        tell_escalation(&home, &asked, &deliver, &settings, NOON).await;
        // This one was given up by a worker that ended before it could say so.
        home.queue.fail(&waiting[1], "w", crate::tasks::Failure::new("disk full"), NOON).unwrap();
        *sink.down.lock().unwrap() = false;
        for later in [60.0, 120.0] {
            settle_escalations(&home, &deliver, &settings, NOON + later).await;
        }
        let sent: Vec<String> = sink.sent.lock().unwrap().iter().map(|(_, text)| text.clone()).collect();
        assert_eq!(sent.len(), 2, "each once: {sent:?}");
        assert!(sent.iter().any(|text| text.contains("Which host?")));
        assert!(sent.iter().any(|text| text.starts_with("Gave up after 1 attempt: disk full")));
    }

    #[tokio::test]
    async fn the_brief_goes_once_a_day_and_not_on_quiet_days() {
        let (_d, home, sink, deliver, settings) = setup();
        // The first brief is tomorrow's.
        assert!(!morning_brief(&home, &deliver, &settings, NOON).await);
        let t = home.queue.add(NewTask::new("report"), NOON).unwrap().unwrap();
        let w = home.queue.claim("w", 600.0, NOON).unwrap().unwrap();
        home.queue.complete(id(&w), "w", "all fine", Value::Null, None, NOON + 60.0).unwrap();
        let tomorrow = NOON + 86400.0;
        assert!(morning_brief(&home, &deliver, &settings, tomorrow).await);
        assert!(!morning_brief(&home, &deliver, &settings, tomorrow + 600.0).await);
        let sent = sink.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.contains(id(&t)) && sent[0].1.contains("1 done"));
        // Quiet hours (02:00-07:00 by default) never get one.
        let mut night = settings.clone();
        night.quiet_hours = "00:00-23:59".into();
        assert!(!morning_brief(&home, &deliver, &night, tomorrow + 2.0 * 86400.0).await);
    }

    #[tokio::test]
    async fn a_failed_brief_is_given_back() {
        let (_d, home, sink, deliver, settings) = setup();
        assert!(!morning_brief(&home, &deliver, &settings, NOON).await);
        home.guard.engage("testing", "op", NOON);
        *sink.down.lock().unwrap() = true;
        assert!(!morning_brief(&home, &deliver, &settings, NOON + 86400.0).await);
        *sink.down.lock().unwrap() = false;
        assert!(morning_brief(&home, &deliver, &settings, NOON + 86400.0 + 60.0).await);
        assert!(sink.sent.lock().unwrap()[0].1.contains("STOPPED"));
    }

    #[test]
    fn dates_in_memory_in_the_next_week_are_coming_up() {
        let (_d, home, _sink, _deliver, settings) = setup();
        let settings = AutonomySettings { timezone: "UTC".into(), ..settings };
        let now = 1_781_000_000.0; // 2026-06-09 UTC
        let memory = crate::testing::FakeMemory::default();
        memory.push("open_loop", "Pay the domain renewal by 2026-06-12", 0.7, now);
        memory.push("fact", "Visa expired on 2026-01-02, renewed until 2026-06-10", 0.7, now);
        memory.push("fact", "The lease ends on 2027-01-01", 0.7, now);
        memory.push("lesson", "Deploy freeze on 2026-06-11", 0.7, now);
        let home = home.with_memory(Some(Arc::new(memory)));
        assert_eq!(
            upcoming(&home, &settings, now, 7),
            vec![
                "  - 2026-06-10: Visa expired on 2026-01-02, renewed until 2026-06-10".to_string(),
                "  - 2026-06-12: Pay the domain renewal by 2026-06-12".to_string(),
            ]
        );
    }
}
