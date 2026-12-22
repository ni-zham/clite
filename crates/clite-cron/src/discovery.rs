//! Where the autonomous loop finds work by itself (port of `cron/discovery.py`): a cron job
//! whose last run failed, a file dropped in `cron/autonomy/inbox/`, and any discoverer added
//! with [`register_discoverer`] (an enabled plugin's `discoverers:` in `plugin.yaml`); plus
//! telling the operator about proposals and closing the ones nobody answered.
//!
//! Proposals are work C-lite suggests on its own, made through [`propose`]: open loops in the
//! memory vault ([`discover_open_loops`]), a request repeated across sessions
//! ([`discover_repeated_requests`]), an agent-made skill whose runs mostly fail
//! ([`discover_failing_skills`], through the skills curator the binary installs with
//! [`install_skill_curator`]), skill drafts ([`crate::skill_drafts`]) and overnight ideas
//! ([`crate::ideas`]).

use std::collections::HashMap;
use std::io::ErrorKind::NotFound;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use clite_core::Paths;
use clite_providers::embeddings::{HashingEmbedder, cosine};
use once_cell::sync::Lazy;
use serde_json::json;
use sha1::{Digest, Sha1};

use crate::answers::Autonomy;
use crate::feedback::{category_of_task, never_button};
use crate::jobs::JobStore;
use crate::operator::proposal_buttons;
use crate::reports::Deliver;
use crate::settings::AutonomySettings;
use crate::tasks::{NewTask, PROPOSED, id, num, open_tasks, text};
use crate::wake::inbox_file;

/// Patterns across 30 or 90 days do not change minute to minute.
pub const REPEAT_SCAN_SECONDS: f64 = 3600.0;
/// A request counts as repeated when it was asked in this many separate sessions.
pub const REPEAT_MIN_SESSIONS: usize = 3;
/// How far back past sessions are read for repeated requests.
pub const REPEAT_WINDOW_DAYS: f64 = 30.0;
/// Cosine between two first messages for them to be the same request.
pub const SAME_REQUEST: f64 = 0.8;
/// A skill is offered for repair after this many verified runs ...
pub const FAILING_SKILL_MIN_OUTCOMES: i64 = 3;
/// ... when at least this share of them failed.
pub const FAILING_SKILL_MAX_FAILURE_RATE: f64 = 0.5;

/// A source of tasks: queues what it finds (with a `dedupe_key`, so the same finding is not
/// queued on every tick) and answers how many it queued.
pub type Discoverer = Arc<dyn Fn(&Autonomy, &AutonomySettings, f64) -> usize + Send + Sync>;

static DISCOVERERS: Lazy<Mutex<Vec<(String, Discoverer)>>> = Lazy::new(Default::default);

/// Add a source of tasks, run on every tick after the built-in ones (a second one under the
/// same name replaces the first).
pub fn register_discoverer(name: &str, discoverer: Discoverer) {
    replace_discoverers(&[], vec![(name.to_string(), discoverer)]);
}

pub fn unregister_discoverer(name: &str) {
    replace_discoverers(&[name.to_string()], Vec::new());
}

/// Put `new` in place of the sources named in `old`, in one step: a tick that starts meanwhile
/// runs the ones or the others. A name in both keeps its place in the order.
pub fn replace_discoverers(old: &[String], new: Vec<(String, Discoverer)>) {
    let mut all = DISCOVERERS.lock().unwrap();
    all.retain(|(n, _)| !old.contains(n) || new.iter().any(|(name, _)| name == n));
    for (name, discoverer) in new {
        match all.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = discoverer,
            None => all.push((name, discoverer)),
        }
    }
}

/// The names of the registered discoverers, in the order they run.
pub fn registered_discoverers() -> Vec<String> {
    DISCOVERERS.lock().unwrap().iter().map(|(n, _)| n.clone()).collect()
}

/// An agent-made skill and the verified outcomes of the runs that used it.
#[derive(Debug, Clone, PartialEq)]
pub struct FailingSkill {
    pub name: String,
    pub successes: i64,
    pub failures: i64,
}

/// The skills curator as the loop sees it: the agent-made skills of a home with at least
/// `min_outcomes` verified runs, of which at least `max_failure_rate` failed.
pub type SkillCurator = Arc<dyn Fn(&Paths, i64, f64) -> Vec<FailingSkill> + Send + Sync>;

static CURATOR: OnceLock<SkillCurator> = OnceLock::new();

/// Install the skills curator (once per process; a second call is ignored). The curator lives
/// in `clite-ext`, which depends on this crate through `clite-tools`.
pub fn install_skill_curator(curator: SkillCurator) {
    let _ = CURATOR.set(curator);
}

/// The failing agent-made skills of `paths`, through the installed curator (none without one).
pub fn failing_skills(paths: &Paths) -> Vec<FailingSkill> {
    CURATOR
        .get()
        .map(|curator| curator(paths, FAILING_SKILL_MIN_OUTCOMES, FAILING_SKILL_MAX_FAILURE_RATE))
        .unwrap_or_default()
}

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

/// How long a file in the inbox must have been left alone: until then somebody may be writing it.
const SETTLED: Duration = Duration::from_secs(2);

/// Every `*.md`/`*.txt` in the inbox becomes a task; the file moves to `processed/`. Optional
/// header lines before the body: `priority: high` and `title: ...`. The task is queued first and
/// its key names the file as it is, so that nothing is lost when this is cut short, and two
/// ticks at once make one task of it. Files the queue has no room for stay for a later tick.
pub fn discover_inbox(home: &Autonomy, settings: &AutonomySettings, now: f64) -> usize {
    let inbox = home.queue.directory.join("inbox");
    let Ok(entries) = std::fs::read_dir(&inbox) else { return 0 };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| inbox_file(p)).collect();
    if paths.is_empty() {
        return 0;
    }
    paths.sort();
    let mut room = settings.max_open_tasks.saturating_sub(open_tasks(&home.queue.list(None)));
    let mut added = 0;
    for path in paths {
        if room == 0 {
            tracing::info!("files stay in the inbox: the task queue is full");
            break;
        }
        let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) else { continue };
        if modified.elapsed().is_ok_and(|age| age < SETTLED) {
            continue;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let content = match std::fs::read(&path) {
            Ok(content) => String::from_utf8_lossy(&content).into_owned(),
            Err(e) => {
                if e.kind() != NotFound {
                    tracing::warn!("inbox file {name} cannot be read: {e}");
                }
                continue;
            }
        };
        let written = modified.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let new = NewTask {
            source: format!("inbox:{name}"),
            dedupe_key: Some(format!("inbox:{name}:{written}")),
            max_open: Some(settings.max_open_tasks),
            ..inbox_task(&content)
        };
        let done = inbox.join("processed");
        let place = format!("{}-{}-{name}", now as i64, &uuid::Uuid::new_v4().simple().to_string()[..6]);
        let refused = new.check().err();
        if let Some(reason) = &refused {
            tracing::warn!("inbox file {name} was not queued: {reason}");
            let kept = std::fs::create_dir_all(&done).and_then(|()| {
                std::fs::write(done.join(format!("{place}.rejected")), format!("{reason}\n\n{content}"))
            });
            if let Err(e) = kept.and_then(|()| std::fs::remove_file(&path)) {
                tracing::warn!("inbox file {name} stays where it is: {e}");
            }
            continue;
        }
        match home.queue.add(new, now) {
            Ok(task) => {
                added += usize::from(task.is_some());
                room -= usize::from(task.is_some());
            }
            Err(e) => {
                tracing::warn!("inbox file {name} waits: {e}");
                break;
            }
        }
        match std::fs::create_dir_all(&done).and_then(|()| std::fs::rename(&path, done.join(place))) {
            Err(e) if e.kind() != NotFound => {
                tracing::warn!("inbox file {name} is queued, but stays where it is: {e}");
            }
            _ => {}
        }
    }
    added
}

/// The task a file in the inbox describes.
fn inbox_task(content: &str) -> NewTask {
    let mut lines: Vec<&str> = content.trim_start_matches('\u{feff}').lines().collect();
    let (mut title, mut priority) = (String::new(), "normal".to_string());
    while let Some((key, value)) = lines.first().and_then(|l| l.split_once(':')) {
        match key.trim_end().to_ascii_lowercase().as_str() {
            "title" => title = value.trim().to_string(),
            "priority" => priority = value.trim().to_string(),
            _ => break,
        }
        lines.remove(0);
    }
    NewTask { title, priority: json!(priority), ..NewTask::new(lines.join("\n").trim()) }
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

/// A request the user made in several separate sessions (the first message of each session
/// started in the last 30 days, scheduled runs left out): offer to automate it. Scanned at
/// most once per [`REPEAT_SCAN_SECONDS`] unless `force`.
pub fn discover_repeated_requests(
    home: &Autonomy,
    settings: &AutonomySettings,
    state_db: &Path,
    now: f64,
    min_sessions: usize,
    force: bool,
) -> usize {
    if !scan_due(home, "repeated_requests", now, REPEAT_SCAN_SECONDS) && !force {
        return 0;
    }
    if !state_db.is_file() {
        return 0;
    }
    let Ok(db) = clite_state::SessionDb::open(state_db) else { return 0 };
    let since = now - REPEAT_WINDOW_DAYS * 86400.0;
    let filter = clite_state::ListFilter { limit: 200, roots_only: true, ..Default::default() };
    let sessions = db.list_sessions_filtered(&filter).unwrap_or_default();
    let mut asks: Vec<(String, String)> = Vec::new();
    for session in sessions.iter().filter(|s| s.created_at >= since && s.source != "cron") {
        let first = db.first_message_text(&session.id, "user").ok().flatten().unwrap_or_default();
        let first = first.trim();
        if first.chars().count() >= 15 {
            asks.push((session.id.clone(), crate::tasks::clip(first, 400)));
        }
    }
    if asks.len() < min_sessions {
        return 0;
    }
    let texts: Vec<String> = asks.iter().map(|(_, t)| t.clone()).collect();
    let vectors = HashingEmbedder::new(256).embed_documents(&texts);
    let mut used = vec![false; asks.len()];
    let mut made = 0;
    for i in 0..asks.len() {
        if used[i] {
            continue;
        }
        let group: Vec<usize> = (0..asks.len())
            .filter(|&j| !used[j] && cosine(&vectors[i], &vectors[j]) >= SAME_REQUEST)
            .collect();
        let distinct: std::collections::HashSet<&str> = group.iter().map(|&j| asks[j].0.as_str()).collect();
        if distinct.len() < min_sessions {
            continue;
        }
        for &j in &group {
            used[j] = true;
        }
        let text = &asks[i].1;
        let digest = Sha1::digest(text.to_lowercase().as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        made += propose(
            home,
            settings,
            &format!(
                "The user asked for this in {} separate sessions recently, for example: {text:?}.\n\
                 Work out what they want each time and set it up so it happens without asking: a cron job \
                 (cronjob tool) or a skill. Explain what you set up.",
                group.len()
            ),
            &format!("Automate a recurring request: {}", crate::tasks::clip(text, 60)),
            &format!("asked in {} sessions in the last 30 days", group.len()),
            &format!("repeat:{}", &hex[..12]),
            now,
        );
    }
    made
}

/// An agent-made skill whose runs mostly fail (`found`, from [`failing_skills`]): offer to
/// repair it. A new failure makes a new proposal.
pub fn discover_failing_skills(
    home: &Autonomy,
    settings: &AutonomySettings,
    found: &[FailingSkill],
    now: f64,
) -> usize {
    let mut made = 0;
    for entry in found {
        made += propose(
            home,
            settings,
            &format!(
                "The skill {:?} was used in {} task runs and {} of them failed. Read it (skill_view), find what \
                 is wrong or outdated, and fix it with skill_manage. Explain the change.",
                entry.name,
                entry.successes + entry.failures,
                entry.failures
            ),
            &format!("Repair the skill {}", entry.name),
            &format!("{} failed runs", entry.failures),
            &format!("skill_fix:{}:{}", entry.name, entry.failures),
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

/// Every discoverer that is switched on; returns how many tasks were queued. `paths` (the
/// home) lets the proposals read past sessions and the skills; without it they are skipped.
pub fn run_discovery(
    home: &Autonomy,
    jobs: Option<&JobStore>,
    settings: &AutonomySettings,
    paths: Option<&Paths>,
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
        if let Some(paths) = paths {
            added += discover_repeated_requests(
                home,
                settings,
                &paths.state_db(),
                now,
                REPEAT_MIN_SESSIONS,
                false,
            );
            added += discover_failing_skills(home, settings, &failing_skills(paths), now);
        }
        if scan_due(home, "skill_drafts", now, REPEAT_SCAN_SECONDS) {
            added += crate::skill_drafts::discover_skill_drafts(home, settings, now);
        }
        expire_proposals(home, settings, now); // closing old ones is not new work
    }
    let registered: Vec<(String, Discoverer)> = DISCOVERERS.lock().unwrap().clone();
    for (name, discoverer) in registered {
        // One bad source must not stop the loop.
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| discoverer(home, settings, now)));
        match run {
            Ok(n) => added += n,
            Err(_) => tracing::warn!("task discoverer {name} failed"),
        }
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

    /// A file that was put in the inbox a while ago.
    fn put(a: &Autonomy, name: &str, content: impl AsRef<[u8]>) -> std::path::PathBuf {
        let path = a.queue.directory.join("inbox").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        let earlier = std::time::SystemTime::now() - Duration::from_secs(10);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(earlier).unwrap();
        path
    }

    fn processed(a: &Autonomy) -> Vec<String> {
        let dir = std::fs::read_dir(a.queue.directory.join("inbox/processed"));
        dir.into_iter().flatten().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }

    #[test]
    fn a_file_that_is_still_being_written_waits() {
        let (_d, a) = home();
        let path = put(&a, "long.md", "the first half");
        std::fs::write(&path, "the first half and the second").unwrap(); // just now
        let s = AutonomySettings::default();
        assert_eq!(discover_inbox(&a, &s, 100.0), 0);
        assert!(path.exists() && processed(&a).is_empty());
    }

    #[test]
    fn a_file_the_queue_has_no_room_for_waits_and_is_not_refused() {
        let (_d, a) = home();
        let s = AutonomySettings { max_open_tasks: 1, ..AutonomySettings::default() };
        let (first, second) = (put(&a, "a.md", "one"), put(&a, "b.md", "two"));
        assert_eq!(discover_inbox(&a, &s, 100.0), 1);
        assert!(!first.exists() && second.exists());
        a.queue.cancel(id(&a.queue.list(None)[0]), 101.0).unwrap();
        assert_eq!(discover_inbox(&a, &s, 102.0), 1);
        assert!(!second.exists());
        assert!(processed(&a).iter().all(|name| !name.ends_with(".rejected")));
    }

    #[test]
    fn a_file_that_cannot_become_a_task_is_put_aside_with_the_reason() {
        let (_d, a) = home();
        put(&a, "bad.md", b"priority: whenever\n\ncaf\xe9");
        put(&a, "latin.md", b"Le caf\xe9 est froid."); // not UTF-8: read as well as it can be
        assert_eq!(discover_inbox(&a, &AutonomySettings::default(), 100.0), 1);
        assert!(text(&a.queue.list(None)[0], "prompt").starts_with("Le caf"));
        let names = processed(&a);
        let rejected = names.iter().find(|name| name.ends_with(".rejected")).unwrap();
        let kept = std::fs::read_to_string(a.queue.directory.join("inbox/processed").join(rejected)).unwrap();
        assert!(kept.starts_with("priority must be one of"), "{kept}");
    }

    #[test]
    fn a_file_whose_move_was_cut_short_makes_no_second_task() {
        let (_d, a) = home();
        let path = put(&a, "one.md", "Look at the log.");
        let s = AutonomySettings::default();
        // Queued, and then the process ended.
        let away = a.queue.directory.join("inbox/processed");
        std::fs::write(&away, "in the way").unwrap();
        assert_eq!(discover_inbox(&a, &s, 100.0), 1);
        assert!(path.exists());
        std::fs::remove_file(&away).unwrap();
        assert_eq!(discover_inbox(&a, &s, 101.0), 0);
        assert!(!path.exists());
        assert_eq!(a.queue.list(None).len(), 1);
    }

    #[test]
    fn ticks_at_the_same_time_make_one_task_of_a_file() {
        let (_d, a) = home();
        for n in 0..5 {
            put(&a, &format!("{n}.md"), format!("Do thing {n}."));
        }
        let s = AutonomySettings::default();
        let made: usize = std::thread::scope(|scope| {
            let ticks: Vec<_> = (0..4).map(|_| scope.spawn(|| discover_inbox(&a, &s, 100.0))).collect();
            ticks.into_iter().map(|tick| tick.join().unwrap()).sum()
        });
        assert_eq!((made, a.queue.list(None).len()), (5, 5));
    }

    #[test]
    fn inbox_files_become_tasks_once() {
        let (_d, a) = home();
        let inbox = a.queue.directory.join("inbox");
        put(&a, "one.md", "priority: high\ntitle: Check backups\n\nLook at last night's backup log.");
        put(&a, "skip.json", "{}");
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
        assert_eq!(run_discovery(&a, Some(&jobs), &s, None, 4100.0), 1);
        assert_eq!(run_discovery(&a, Some(&jobs), &s, None, 4101.0), 0);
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

    fn proposals_only() -> AutonomySettings {
        AutonomySettings::from_config(
            &clite_core::Config::from_yaml("autonomy:\n  auto_approve: []\n").unwrap(),
        )
    }

    #[test]
    fn a_request_repeated_across_sessions_is_offered_for_automation() {
        let (d, a) = home();
        let db_path = d.path().join("state.db");
        let db = clite_state::SessionDb::open(&db_path).unwrap();
        for n in 0..3 {
            db.create_session(&format!("s{n}"), "cli", "mock-1", None).unwrap();
            db.append_messages(
                &format!("s{n}"),
                &[clite_core::Message::user("Ringkas email penting saya hari ini dong")],
            )
            .unwrap();
        }
        db.create_session("c1", "cron", "mock-1", None).unwrap();
        db.append_messages("c1", &[clite_core::Message::user("Ringkas email penting saya hari ini dong")])
            .unwrap();
        drop(db);
        let s = proposals_only();
        let now = crate::now();
        assert_eq!(discover_repeated_requests(&a, &s, &db_path, now, REPEAT_MIN_SESSIONS, false), 1);
        // Scanned at most hourly, and deduplicated when forced.
        assert_eq!(discover_repeated_requests(&a, &s, &db_path, now + 10.0, REPEAT_MIN_SESSIONS, false), 0);
        assert_eq!(discover_repeated_requests(&a, &s, &db_path, now + 20.0, REPEAT_MIN_SESSIONS, true), 0);
        let [task] = &a.queue.list(Some(PROPOSED))[..] else { panic!("one proposal") };
        assert!(text(task, "title").starts_with("Automate a recurring request: Ringkas email"));
        assert_eq!(text(task, "reason"), "asked in 3 sessions in the last 30 days");
        assert!(text(task, "dedupe_key").starts_with("repeat:"));
        assert_eq!(text(task, "dedupe_key").len(), "repeat:".len() + 12);
        assert!(text(task, "prompt").contains("in 3 separate sessions"));
    }

    #[test]
    fn requests_from_fewer_sessions_or_too_long_ago_are_not_offered() {
        let (d, a) = home();
        let db_path = d.path().join("state.db");
        let db = clite_state::SessionDb::open(&db_path).unwrap();
        for n in 0..2 {
            db.create_session(&format!("s{n}"), "cli", "mock-1", None).unwrap();
            db.append_messages(
                &format!("s{n}"),
                &[clite_core::Message::user("Check the backup log for errors")],
            )
            .unwrap();
        }
        db.create_session("short", "cli", "mock-1", None).unwrap();
        db.append_messages("short", &[clite_core::Message::user("hi")]).unwrap();
        drop(db);
        let s = proposals_only();
        let now = crate::now();
        assert_eq!(discover_repeated_requests(&a, &s, &db_path, now, REPEAT_MIN_SESSIONS, true), 0);
        // Sessions older than the window do not count.
        let later = now + 31.0 * 86400.0;
        assert_eq!(discover_repeated_requests(&a, &s, &db_path, later, 2, true), 0);
        assert_eq!(discover_repeated_requests(&a, &s, &db_path, now, 2, true), 1);
        // No session database: nothing, and none is made.
        let missing = d.path().join("none/state.db");
        assert_eq!(discover_repeated_requests(&a, &s, &missing, now, 2, true), 0);
        assert!(!missing.exists());
    }

    #[test]
    fn a_failing_agent_skill_is_offered_for_repair_once_per_failure() {
        let (_d, a) = home();
        let s = proposals_only();
        let found = vec![FailingSkill { name: "weekly-report".into(), successes: 1, failures: 2 }];
        assert_eq!(discover_failing_skills(&a, &s, &found, 10.0), 1);
        assert_eq!(discover_failing_skills(&a, &s, &found, 11.0), 0);
        let task = &a.queue.list(Some(PROPOSED))[0];
        assert_eq!(text(task, "title"), "Repair the skill weekly-report");
        assert_eq!(text(task, "reason"), "2 failed runs");
        assert_eq!(text(task, "dedupe_key"), "skill_fix:weekly-report:2");
        assert!(text(task, "prompt").contains("used in 3 task runs and 2 of them failed"));
        // In the default mode a skill repair starts without waiting.
        let (_d2, b) = home();
        let auto = AutonomySettings::default();
        assert_eq!(discover_failing_skills(&b, &auto, &found, 10.0), 1);
        assert_eq!(text(&b.queue.list(None)[0], "source"), "proposal:auto");
    }

    #[test]
    fn registered_discoverers_run_after_the_built_in_ones_and_a_panic_is_contained() {
        let (_d, a) = home();
        let dir = a.queue.directory.clone();
        let mine: Discoverer = Arc::new(move |home: &Autonomy, settings: &AutonomySettings, now: f64| {
            if home.queue.directory != dir {
                return 0; // another home's tick
            }
            let new = NewTask {
                source: "plugin:test".into(),
                dedupe_key: Some("plugin:test:one".into()),
                max_open: Some(settings.max_open_tasks),
                ..NewTask::new("Look at the plugin's finding")
            };
            usize::from(home.queue.add(new, now).ok().flatten().is_some())
        });
        let broken: Discoverer =
            Arc::new(|_: &Autonomy, _: &AutonomySettings, _: f64| -> usize { panic!("boom") });
        register_discoverer("test-broken", broken);
        register_discoverer("test-mine", mine);
        let s = AutonomySettings::default();
        assert_eq!(run_discovery(&a, None, &s, None, 1.0), 1);
        assert_eq!(run_discovery(&a, None, &s, None, 2.0), 0);
        unregister_discoverer("test-broken");
        unregister_discoverer("test-mine");
        assert!(!registered_discoverers().iter().any(|n| n.starts_with("test-")));
        assert_eq!(text(&a.queue.list(None)[0], "source"), "plugin:test");
    }
}
