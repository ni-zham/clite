//! Where the autonomous loop finds work by itself (part of `cron/discovery.py`): a cron job
//! whose last run failed, and a file dropped in `cron/autonomy/inbox/`; plus telling the
//! operator about proposals and closing the ones nobody answered.
//!
//! Proposals are made through [`propose`] (skill drafts: [`crate::skill_drafts`]; overnight
//! ideas: [`crate::ideas`]).
//!
//! Open loops in the memory vault become proposals too ([`discover_open_loops`]).
//!
//! Not ported: the proposal discoverers that read past sessions (repeated requests), failing
//! skills (needs the skills curator) and plugin discoverers.

use std::collections::HashMap;
use std::sync::Mutex;

use once_cell::sync::Lazy;
use serde_json::json;

use crate::answers::Autonomy;
use crate::feedback::{category_of_task, never_button};
use crate::jobs::JobStore;
use crate::operator::proposal_buttons;
use crate::reports::Deliver;
use crate::settings::AutonomySettings;
use crate::tasks::{NewTask, PROPOSED, id, num, text};

/// Patterns across 30 or 90 days do not change minute to minute.
pub const REPEAT_SCAN_SECONDS: f64 = 3600.0;

/// A cron job whose last run failed becomes a task to find out why (once per failed run).
pub fn discover_cron_failures(
    home: &Autonomy,
    jobs: &JobStore,
    settings: &AutonomySettings,
    now: f64,
) -> usize {
    let Ok(list) = jobs.list() else { return 0 };
    let mut added = 0;
    for job in list {
        let status = job.last_status.as_deref().unwrap_or("");
        let Some(last_run) = job.last_run_at.filter(|_| matches!(status, "failed" | "unverified")) else {
            continue;
        };
        let name = if job.name.is_empty() { job.id.clone() } else { job.name.clone() };
        let output = job.last_output.clone().filter(|o| !o.is_empty()).unwrap_or_else(|| "(none)".into());
        let prompt = format!(
            "The scheduled job {name:?} (id {}, schedule {}) ended with status {status:?}: {}.\n\
             Its last output is at {output}.\n\
             Find the cause. Fix it if the fix is safe and inside your tools; otherwise explain exactly what a \
             person needs to do.",
            job.id,
            job.schedule_display,
            job.last_error.as_deref().filter(|e| !e.is_empty()).unwrap_or("no error text"),
        );
        let new = NewTask {
            title: format!("Investigate failed cron job {name}"),
            priority: json!("high"),
            source: "discovery:cron".into(),
            dedupe_key: Some(format!(
                "cron-failure:{}:{}",
                job.id,
                crate::guard::py_json(&json!(last_run), false)
            )),
            max_open: Some(settings.max_open_tasks),
            ..NewTask::new(prompt)
        };
        match home.queue.add(new, now) {
            Ok(task) => added += usize::from(task.is_some()),
            Err(e) => {
                tracing::info!("cron failure not queued: {e}");
                break;
            }
        }
    }
    added
}

/// Every `*.md`/`*.txt` in the inbox becomes a task; the file moves to `processed/`. Optional
/// header lines before the body: `priority: high` and `title: ...`.
pub fn discover_inbox(home: &Autonomy, settings: &AutonomySettings, now: f64) -> usize {
    let inbox = home.queue.directory.join("inbox");
    let Ok(entries) = std::fs::read_dir(&inbox) else { return 0 };
    let processed = inbox.join("processed");
    if std::fs::create_dir_all(&processed).is_err() {
        return 0;
    }
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    let mut added = 0;
    for path in paths {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if !path.is_file() || !matches!(ext.as_str(), "md" | "txt") {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        // Claim the file first by renaming it: two ticks never queue the same file twice.
        let claimed = processed.join(format!(
            "{}-{}-{name}",
            now as i64,
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        if std::fs::rename(&path, &claimed).is_err() {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&claimed) else { continue };
        let mut lines: Vec<&str> = content.lines().collect();
        let (mut title, mut priority) = (String::new(), "normal".to_string());
        while let Some((key, value)) = lines.first().and_then(|l| l.split_once(':')) {
            match key.trim_end().to_ascii_lowercase().as_str() {
                "title" => title = value.trim().to_string(),
                "priority" => priority = value.trim().to_string(),
                _ => break,
            }
            lines.remove(0);
        }
        let claimed_name = claimed.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let new = NewTask {
            title,
            priority: json!(priority),
            source: format!("inbox:{name}"),
            dedupe_key: Some(format!("inbox:{claimed_name}")),
            max_open: Some(settings.max_open_tasks),
            ..NewTask::new(lines.join("\n").trim())
        };
        match home.queue.add(new, now) {
            Ok(task) => added += usize::from(task.is_some()),
            Err(e) => {
                tracing::warn!("inbox file {name} was not queued: {e}");
                let rejected = claimed.with_file_name(format!("{claimed_name}.rejected"));
                let _ = std::fs::write(&rejected, format!("{e}\n\n{content}"));
                let _ = std::fs::remove_file(&claimed);
            }
        }
    }
    added
}

/// Things someone said would be done later (found by memory consolidation).
pub fn discover_open_loops(home: &Autonomy, settings: &AutonomySettings, now: f64) -> usize {
    let Some(memory) = home.memory() else { return 0 };
    let mut made = 0;
    for item in memory.items(&["open_loop"], 50, now) {
        let source = if item.source.is_empty() { "a past session" } else { item.source.as_str() };
        made += propose(
            home,
            settings,
            &format!(
                "Follow up on something left open in an earlier conversation: {}\n\
                 Check whether it is still needed (memory, session_search), do it if it is, and report.",
                item.text
            ),
            &format!("Follow up: {}", crate::tasks::clip(&item.text, 80)),
            &format!("said in {source}"),
            &format!("open_loop:{}", item.id),
            now,
        );
    }
    made
}

/// Which kinds of proposal run without waiting, per mode (`autonomy.auto_approve` overrides).
pub fn auto_approved_kinds(settings: &AutonomySettings) -> Vec<String> {
    if let Some(kinds) = &settings.auto_approve {
        return kinds.clone();
    }
    let kinds: &[&str] = match settings.mode() {
        "manual" => &[],
        "full" => &["open_loop", "skill_fix", "repeat"],
        _ => &["open_loop", "skill_fix"],
    };
    kinds.iter().map(|k| k.to_string()).collect()
}

/// Offer `prompt` as a proposal (or queue it at once when its kind, the part of `key` before
/// the first `:`, is auto-approved). Returns 1 when a task was made, else 0.
pub fn propose(
    home: &Autonomy,
    settings: &AutonomySettings,
    prompt: &str,
    title: &str,
    reason: &str,
    key: &str,
    now: f64,
) -> usize {
    let kind = key.split(':').next().unwrap_or("");
    if let Some(why_not) = home.feedback.muted(&format!("proposal:{kind}"), title, now) {
        tracing::info!("proposal {:?} held back: {why_not}", crate::tasks::clip(title, 80));
        return 0;
    }
    let automatic = auto_approved_kinds(settings).iter().any(|k| k == kind);
    let new = NewTask {
        title: title.to_string(),
        source: if automatic { "proposal:auto" } else { "proposal" }.to_string(),
        dedupe_key: Some(key.to_string()),
        proposed: !automatic,
        reason: reason.to_string(),
        max_open: Some(if automatic { settings.max_open_tasks } else { settings.max_proposals }.max(1)),
        ..NewTask::new(prompt)
    };
    match home.queue.add(new, now) {
        Ok(task) => usize::from(task.is_some()),
        Err(e) => {
            tracing::info!("proposal not made: {e}");
            0
        }
    }
}

/// For a slow scan: `true` (and the time noted) at most once per `every` seconds per home.
pub fn scan_due(home: &Autonomy, name: &str, now: f64, every: f64) -> bool {
    static LAST: Lazy<Mutex<HashMap<String, f64>>> = Lazy::new(|| Mutex::new(HashMap::new()));
    let key = format!("{name}:{}", home.queue.directory.display());
    let mut last = LAST.lock().unwrap();
    if now - last.get(&key).copied().unwrap_or(0.0) < every {
        return false;
    }
    last.insert(key, now);
    true
}

/// Tell the operator about proposals they have not heard of yet: one message each, with
/// Approve/Reject and "never suggest this again" buttons.
pub async fn notify_proposals(
    home: &Autonomy,
    deliver: &Deliver,
    settings: &AutonomySettings,
    now: f64,
) -> usize {
    let fresh: Vec<_> = home
        .queue
        .list(Some(PROPOSED))
        .into_iter()
        .filter(|t| num(t, "proposal_notified_at") <= 0.0)
        .collect();
    let (Some(deliver), Some(target)) = (deliver, settings.operator_target()) else { return 0 };
    let mut told = 0;
    for task in fresh.iter().take(10) {
        let task_id = id(task);
        let reason = match text(task, "reason") {
            r if r.is_empty() => "suggested".to_string(),
            r => r,
        };
        let message = format!(
            "{}\nWhy: {reason}\n\nTap a button, or reply 'ya {task_id}' / 'tidak {task_id} [reason]'. \
             From a terminal: clite-rust tasks approve {task_id} (or reject).",
            text(task, "title")
        );
        if !home.queue.claim_notice(task_id, "proposal_notified_at", now) {
            continue; // another process is telling the operator about this one
        }
        let reference =
            home.feedback.remember(&category_of_task(task), &text(task, "title"), Some(task_id), now);
        let mut buttons = proposal_buttons(task_id).as_array().cloned().unwrap_or_default();
        buttons.push(never_button(&reference));
        let job = json!({"id": task_id, "name": "C-lite suggests", "deliver": target, "origin": null,
                         "buttons": buttons, "feedback_ref": reference});
        if let Err(e) = deliver.deliver(&job, &message).await {
            tracing::warn!("could not deliver proposal {task_id}: {e}");
            home.queue.release_notice(task_id, "proposal_notified_at");
            break;
        }
        told += 1;
    }
    told
}

/// Proposals nobody answered for `autonomy.proposal_expire_days` after they were announced:
/// closed as ignored, which counts against suggesting more like them.
pub fn expire_proposals(home: &Autonomy, settings: &AutonomySettings, now: f64) -> usize {
    let days = settings.proposal_expire_days;
    if days <= 0.0 {
        return 0;
    }
    home.queue
        .list(Some(PROPOSED))
        .iter()
        .filter(|t| {
            let told = num(t, "proposal_notified_at");
            told > 0.0 && now - told > days * 86400.0
        })
        .filter(|t| home.expire_proposal(id(t), now).is_ok())
        .count()
}

/// Every discoverer that is switched on; returns how many tasks were queued.
pub fn run_discovery(
    home: &Autonomy,
    jobs: Option<&JobStore>,
    settings: &AutonomySettings,
    now: f64,
) -> usize {
    let mut added = 0;
    if settings.discover_cron_failures
        && let Some(jobs) = jobs
    {
        added += discover_cron_failures(home, jobs, settings, now);
    }
    if settings.discover_inbox {
        added += discover_inbox(home, settings, now);
    }
    if settings.proposals {
        added += discover_open_loops(home, settings, now);
        if scan_due(home, "skill_drafts", now, REPEAT_SCAN_SECONDS) {
            added += crate::skill_drafts::discover_skill_drafts(home, settings, now);
        }
        expire_proposals(home, settings, now); // closing old ones is not new work
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::Limits;
    use crate::tasks::status;

    fn home() -> (tempfile::TempDir, Autonomy) {
        let dir = tempfile::tempdir().unwrap();
        let a = Autonomy::new(dir.path().join("cron/autonomy"), Limits::default());
        (dir, a)
    }

    #[test]
    fn inbox_files_become_tasks_once() {
        let (_d, a) = home();
        let inbox = a.queue.directory.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(
            inbox.join("one.md"),
            "priority: high\ntitle: Check backups\n\nLook at last night's backup log.",
        )
        .unwrap();
        std::fs::write(inbox.join("skip.json"), "{}").unwrap();
        let s = AutonomySettings::default();
        assert_eq!(discover_inbox(&a, &s, 100.0), 1);
        assert_eq!(discover_inbox(&a, &s, 101.0), 0);
        let task = &a.queue.list(None)[0];
        assert_eq!((text(task, "title").as_str(), crate::tasks::int(task, "priority")), ("Check backups", 2));
        assert_eq!(text(task, "prompt"), "Look at last night's backup log.");
        assert!(inbox.join("skip.json").exists());
    }

    #[test]
    fn failed_jobs_are_investigated_once_per_run() {
        let (d, a) = home();
        let jobs = JobStore::new(d.path().join("cron"), "UTC");
        let job = jobs
            .create(
                crate::jobs::NewJob {
                    prompt: "check disks".into(),
                    schedule: "every 1h".into(),
                    ..Default::default()
                },
                10.0,
            )
            .unwrap();
        jobs.mark_dispatched(&job.id, 4000.0, true).unwrap().unwrap();
        jobs.mark_finished(&job.id, "failed", Some("disk full"), None);
        let s = AutonomySettings::default();
        assert_eq!(run_discovery(&a, Some(&jobs), &s, 4100.0), 1);
        assert_eq!(run_discovery(&a, Some(&jobs), &s, 4101.0), 0);
        let task = &a.queue.list(None)[0];
        assert!(text(task, "prompt").contains("disk full"));
        assert_eq!(text(task, "source"), "discovery:cron");
    }

    #[test]
    fn unanswered_proposals_expire_as_ignored() {
        let (_d, a) = home();
        let new = NewTask { proposed: true, dedupe_key: Some("idea:x".into()), ..NewTask::new("an idea") };
        let task = a.queue.add(new, 1.0).unwrap().unwrap();
        a.queue.claim_notice(id(&task), "proposal_notified_at", 1.0);
        let s = AutonomySettings::default();
        assert_eq!(expire_proposals(&a, &s, 2.0 * 86400.0), 0);
        assert_eq!(expire_proposals(&a, &s, 9.0 * 86400.0), 1);
        assert_eq!(status(&a.queue.get(id(&task)).unwrap()), "cancelled");
        assert_eq!(a.feedback.stats("proposal:idea", 60.0, 9.0 * 86400.0)["ignored"], 1.0);
    }

    #[test]
    fn open_loops_in_memory_become_follow_ups_once() {
        let (_d, a) = home();
        let memory = crate::testing::FakeMemory::default();
        let id = memory.push("open_loop", "Send the signed lease back to the landlord", 0.7, 5.0);
        let a = a.with_memory(Some(std::sync::Arc::new(memory)));
        let manual = AutonomySettings::from_config(
            &clite_core::Config::from_yaml("autonomy:\n  mode: manual\n").unwrap(),
        );
        assert_eq!(discover_open_loops(&a, &manual, 10.0), 1);
        assert_eq!(discover_open_loops(&a, &manual, 11.0), 0);
        let task = &a.queue.list(Some(PROPOSED))[0];
        assert_eq!(text(task, "title"), "Follow up: Send the signed lease back to the landlord");
        assert_eq!(text(task, "dedupe_key"), format!("open_loop:{id}"));
        assert!(text(task, "prompt").starts_with("Follow up on something left open"));
        assert_eq!(text(task, "reason"), "said in a past session");
    }
}
