//! Skills drafted from verified work: what clite did right several times becomes a skill
//! (port of `cron/skill_drafts.py`).
//!
//! Tasks of the same kind (their titles and prompts close in the hashing embedding space) that
//! finished *and* passed verification at least `autonomy.skill_drafts.min_runs` (3) times are
//! offered as a proposal: "write a skill for this". The proposal carries the evidence (what
//! was asked, what worked) and, from similar tasks that failed, what to put under "When not to
//! use". Nothing is written until the user approves it; the skill is then made with
//! `skill_manage`, whose scanner checks it like any other agent-written skill.
//!
//! A kind of work that a skill in `<home>/skills` already covers is not drafted (the Python
//! build asks the whole skill catalogue; project and external skill folders are not looked at
//! here, because this crate does not know the run's working directory).

use std::path::{Path, PathBuf};

use clite_providers::embeddings::{HashingEmbedder, cosine};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::answers::Autonomy;
use crate::discovery::propose;
use crate::feedback::similar;
use crate::settings::AutonomySettings;
use crate::tasks::{Task, clip, num, status, text};

pub const KIND: &str = "skill_draft";
/// Cosine between two tasks' title + prompt for them to count as one kind.
pub const SAME_KIND: f64 = 0.72;
pub const WINDOW_DAYS: f64 = 90.0;

fn body(task: &Task) -> String {
    format!("{}\n{}", text(task, "title"), clip(&text(task, "prompt"), 400))
}

fn verified(task: &Task) -> bool {
    status(task) == "done"
        && task.get("verification").and_then(|v| v.get("ok")).and_then(Value::as_bool).unwrap_or(false)
}

/// `(name, description)` of each skill in `skills_dir` (`<dir>/SKILL.md`, two levels deep).
pub fn local_skills(skills_dir: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            let hidden = child.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if !child.is_dir() || hidden {
                continue;
            }
            if child.join("SKILL.md").is_file() {
                found.push(child.join("SKILL.md"));
            } else if depth < 2 {
                walk(&child, depth + 1, found);
            }
        }
    }
    let mut files = Vec::new();
    walk(skills_dir, 1, &mut files);
    files
        .iter()
        .filter_map(|file| {
            let text = std::fs::read_to_string(file).ok()?;
            let front = text.strip_prefix("---")?.split("\n---").next()?;
            let field = |key: &str| {
                front.lines().find_map(|l| {
                    l.strip_prefix(key)
                        .and_then(|r| r.strip_prefix(':'))
                        .map(|v| v.trim().trim_matches(['"', '\'']).to_string())
                })
            };
            let dir_name = file.parent()?.file_name()?.to_string_lossy().into_owned();
            Some((field("name").unwrap_or(dir_name), field("description").unwrap_or_default()))
        })
        .collect()
}

/// The name of a skill that already does this, if one does.
fn covered_by_a_skill(title: &str, skills: &[(String, String)]) -> Option<String> {
    skills
        .iter()
        .find(|(name, description)| similar(title, &format!("{}: {description}", name.replace('-', " "))))
        .map(|(name, _)| name.clone())
}

/// `(verified runs, failed runs)` per kind of task done and verified `min_runs` times.
pub fn groups(tasks: &[Task], min_runs: usize) -> Vec<(Vec<Task>, Vec<Task>)> {
    let verified: Vec<&Task> =
        tasks.iter().filter(|t| verified(t) && !text(t, "source").starts_with("proposal")).collect();
    // A task out of attempts may wait on the operator (escalated) rather than end failed.
    let failed: Vec<&Task> = tasks
        .iter()
        .filter(|t| matches!(status(t), "failed" | "escalated") && !text(t, "error").is_empty())
        .collect();
    if verified.len() < min_runs {
        return Vec::new();
    }
    let embedder = HashingEmbedder::new(256);
    let vectors: Vec<_> = verified.iter().map(|t| embedder.embed(&body(t))).collect();
    let failed_vectors: Vec<_> = failed.iter().map(|t| embedder.embed(&body(t))).collect();
    let mut used = vec![false; verified.len()];
    let mut found = Vec::new();
    for i in 0..verified.len() {
        if used[i] {
            continue;
        }
        let members: Vec<usize> = (0..verified.len())
            .filter(|&j| !used[j] && cosine(&vectors[i], &vectors[j]) >= SAME_KIND)
            .collect();
        if members.len() < min_runs {
            continue;
        }
        for &j in &members {
            used[j] = true;
        }
        let misses = (0..failed.len())
            .filter(|&k| cosine(&vectors[i], &failed_vectors[k]) >= SAME_KIND)
            .map(|k| failed[k].clone())
            .collect();
        found.push((members.iter().map(|&j| verified[j].clone()).collect(), misses));
    }
    found
}

fn draft_prompt(runs: &[Task], misses: &[Task]) -> String {
    let start = runs.len().saturating_sub(3);
    let examples: Vec<String> = runs[start..]
        .iter()
        .enumerate()
        .map(|(n, task)| {
            format!(
                "Run {} ({}): {}\nAsked: {}\nResult: {}",
                n + 1,
                text(task, "id"),
                text(task, "title"),
                clip(&text(task, "prompt"), 400),
                clip(&text(task, "result"), 500)
            )
        })
        .collect();
    let start = misses.len().saturating_sub(4);
    let failures: Vec<String> = misses[start..]
        .iter()
        .map(|task| format!("- {}: {}", text(task, "title"), clip(&text(task, "error"), 200)))
        .collect();
    let mut prompt = format!(
        "You did this kind of task {} times and every one passed verification. Turn it into a reusable \
         skill so the next run follows what worked.\n\n{}\n\n",
        runs.len(),
        examples.join("\n\n")
    );
    if !failures.is_empty() {
        prompt.push_str(&format!(
            "Similar tasks that FAILED (use them for 'When not to use' and pitfalls):\n{}\n\n",
            failures.join("\n")
        ));
    }
    prompt.push_str(
        "Write it with skill_manage (action: create): a SKILL.md with a name and a one-line description \
         in the frontmatter, then sections 'When to use', 'Steps', 'How to check it worked' and 'When not \
         to use'. Keep it general: no one-off values (dates, ids) from a single run. Then say what you wrote.",
    );
    prompt
}

/// Propose a skill for each kind of task verified `min_runs` times that no skill covers.
pub fn discover_skill_drafts(home: &Autonomy, settings: &AutonomySettings, now: f64) -> usize {
    if !settings.skill_drafts {
        return 0;
    }
    let min_runs = settings.skill_draft_min_runs.max(2);
    let since = now - WINDOW_DAYS * 86400.0;
    let recent: Vec<Task> = home
        .queue
        .list(None)
        .into_iter()
        .filter(|t| {
            let at = match num(t, "finished_at") {
                f if f > 0.0 => f,
                _ => num(t, "created_at"),
            };
            at >= since
        })
        .collect();
    // `<home>/skills`: the queue lives in `<home>/cron/autonomy`.
    let skills_dir =
        home.queue.directory.parent().and_then(Path::parent).map(|h| h.join("skills")).unwrap_or_default();
    let mut skills: Option<Vec<(String, String)>> = None;
    let mut made = 0;
    for (runs, misses) in groups(&recent, min_runs) {
        let title = clip(&text(runs.last().unwrap(), "title"), 80);
        let skills = skills.get_or_insert_with(|| local_skills(&skills_dir));
        if let Some(covered) = covered_by_a_skill(&title, skills) {
            tracing::debug!("no skill draft for {title:?}: the skill {covered} covers it");
            continue;
        }
        let mut reason = format!("done and verified {} times", runs.len());
        if !misses.is_empty() {
            reason.push_str(&format!(", failed {} times", misses.len()));
        }
        let digest = short_digest(&title.to_lowercase());
        made += propose(
            home,
            settings,
            &draft_prompt(&runs, &misses),
            &format!("Make a skill from repeated work: {}", clip(&title, 60)),
            &reason,
            &format!("{KIND}:{digest}"),
            now,
        );
    }
    made
}

/// A stable 12-digit digest of a title for a proposal's dedupe key. (The Python build takes
/// SHA-1; the key only has to be stable within one home, and SHA-256 is already a dependency.)
pub fn short_digest(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(6).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::guard::Limits;
    use crate::tasks::{Failure, NewTask, PROPOSED};

    const NOW: f64 = 1_800_000_000.0;
    const DAY: f64 = 86400.0;

    fn home() -> (tempfile::TempDir, Autonomy, AutonomySettings) {
        let dir = tempfile::tempdir().unwrap();
        let home = Autonomy::new(dir.path().join("cron/autonomy"), Limits::default());
        let settings = AutonomySettings {
            escalate_to: "telegram:7".into(),
            auto_approve: Some(Vec::new()),
            ..AutonomySettings::default()
        };
        (dir, home, settings)
    }

    fn run(home: &Autonomy, host: &str, ok: bool, verified: bool) {
        let at = NOW - DAY;
        let new = NewTask {
            title: format!("Check disk space on {host}"),
            max_attempts: 1,
            ..NewTask::new(format!(
                "Check free disk space on {host} with df -h and report any filesystem above 80%."
            ))
        };
        home.queue.add(new, at - 60.0).unwrap().unwrap();
        let task = home.queue.claim("w", 600.0, at - 30.0).unwrap().unwrap();
        let task_id = crate::tasks::id(&task).to_string();
        if ok {
            home.queue.complete(
                &task_id,
                "w",
                &format!("{host}: / at 41%"),
                json!({"ok": verified}),
                None,
                at,
            );
        } else {
            home.queue.fail(
                &task_id,
                "w",
                Failure::new("ssh: connection refused (host is behind the VPN)"),
                at,
            );
        }
    }

    #[test]
    fn work_verified_three_times_is_offered_as_a_skill_with_its_failures_as_limits() {
        let (_d, home, settings) = home();
        for host in ["vm-db", "vm-web"] {
            run(&home, host, true, true);
        }
        assert_eq!(discover_skill_drafts(&home, &settings, NOW), 0); // twice is not a pattern yet
        run(&home, "vm-app", true, true);
        run(&home, "vm-office", false, true);
        assert_eq!(discover_skill_drafts(&home, &settings, NOW), 1);
        let drafts = home.queue.list(Some(PROPOSED));
        assert_eq!(drafts.len(), 1);
        let draft = &drafts[0];
        assert!(text(draft, "dedupe_key").starts_with("skill_draft:"));
        assert!(text(draft, "reason").contains("verified 3 times"), "{}", text(draft, "reason"));
        assert!(text(draft, "prompt").contains("skill_manage"));
        assert!(text(draft, "prompt").contains("When not to use"));
        assert!(text(draft, "prompt").contains("connection refused")); // a failure becomes a limit
        assert_eq!(discover_skill_drafts(&home, &settings, NOW + 60.0), 0); // proposed once
    }

    #[test]
    fn unverified_work_or_work_a_skill_already_covers_is_not_drafted() {
        let (dir, home, settings) = home();
        for host in ["vm-db", "vm-web", "vm-app"] {
            run(&home, host, true, false);
        }
        assert_eq!(discover_skill_drafts(&home, &settings, NOW), 0); // finished is not checked
        for host in ["vm-1", "vm-2", "vm-3"] {
            run(&home, host, true, true);
        }
        let skill = dir.path().join("skills/check-disk-space/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            &skill,
            "---\nname: check-disk-space\ndescription: Check disk space on a host\n---\nRun df -h.\n",
        )
        .unwrap();
        assert_eq!(discover_skill_drafts(&home, &settings, NOW), 0); // a skill does this already
    }

    #[test]
    fn discovery_runs_the_slow_scan_at_most_once_an_hour() {
        let (_d, home, settings) = home();
        for host in ["vm-db", "vm-web"] {
            run(&home, host, true, true);
        }
        let drafts = |home: &Autonomy| {
            home.queue
                .list(Some(PROPOSED))
                .iter()
                .filter(|t| text(t, "dedupe_key").starts_with("skill_draft:"))
                .count()
        };
        crate::discovery::run_discovery(&home, None, &settings, None, NOW);
        run(&home, "vm-app", true, true);
        crate::discovery::run_discovery(&home, None, &settings, None, NOW + 60.0); // within the hour
        assert_eq!(drafts(&home), 0);
        crate::discovery::run_discovery(&home, None, &settings, None, NOW + 3700.0);
        assert_eq!(drafts(&home), 1);
    }
}
