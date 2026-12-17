use std::sync::Mutex;

use super::*;
use crate::jobs::NewJob;

const NOW: f64 = 1_767_261_600.0; // 2026-01-01 10:00 UTC

/// Answers every run with `answer`, or fails when `fail` is set; remembers the requests.
#[derive(Default)]
struct FakeRunner {
    answer: Mutex<String>,
    fail: bool,
    requests: Mutex<Vec<RunRequest>>,
}

impl FakeRunner {
    fn answering(text: &str) -> Self {
        FakeRunner { answer: Mutex::new(text.into()), ..FakeRunner::default() }
    }
    fn prompts(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(|r| r.prompt.clone()).collect()
    }
}

#[async_trait]
impl JobRunner for FakeRunner {
    async fn run(&self, request: RunRequest) -> anyhow::Result<RunResult> {
        self.requests.lock().unwrap().push(request.clone());
        if self.fail {
            anyhow::bail!("provider exploded");
        }
        Ok(RunResult {
            text: self.answer.lock().unwrap().clone(),
            completed: true,
            error: None,
            session_id: Some(format!("session-{}", request.id)),
            usage: Usage { input_tokens: 10, output_tokens: 5, ..Usage::default() },
            ..RunResult::default()
        })
    }
    fn skill_message(&self, name: &str) -> Option<String> {
        (name == "disks").then(|| "[skill disks loaded]".to_string())
    }
}

#[derive(Default)]
struct FakeDeliverer {
    down: Mutex<bool>,
    sent: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Deliverer for FakeDeliverer {
    async fn deliver(&self, job: &Value, text: &str) -> Result<(), String> {
        if *self.down.lock().unwrap() {
            return Err("telegram is down".into());
        }
        self.sent.lock().unwrap().push((job["deliver"].as_str().unwrap_or("").to_string(), text.to_string()));
        Ok(())
    }
}

fn setup() -> (tempfile::TempDir, JobStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = JobStore::new(dir.path().join("cron"), "UTC");
    (dir, store)
}

fn job(store: &JobStore, prompt: &str, schedule: &str, deliver: &str) -> Job {
    store
        .create(
            NewJob {
                prompt: prompt.into(),
                schedule: schedule.into(),
                deliver: deliver.into(),
                ..NewJob::default()
            },
            NOW,
        )
        .unwrap()
}

fn options() -> TickOptions {
    TickOptions::default()
}

#[tokio::test]
async fn a_due_job_runs_once_records_and_delivers() {
    let (_d, store) = setup();
    let j = job(&store, "check the disks", "every 1h", "telegram:42");
    let runner = FakeRunner::answering("All disks are fine.");
    let fake = Arc::new(FakeDeliverer::default());
    let deliver: Arc<dyn Deliverer> = fake.clone();
    assert!(tick(&store, &runner, Some(&deliver), &options(), NOW + 10.0).await.is_empty(), "not due yet");
    let due = NOW + 3600.0;
    let outcomes = tick(&store, &runner, Some(&deliver), &options(), due).await;
    assert_eq!(outcomes.len(), 1);
    let o = &outcomes[0];
    assert_eq!((o["status"].as_str(), o["delivered"].as_bool()), (Some("ok"), Some(true)));
    assert_eq!(o["session_id"], format!("session-{}", j.id));
    assert_eq!(
        *fake.sent.lock().unwrap(),
        vec![("telegram:42".to_string(), "All disks are fine.".to_string())]
    );
    let stored = store.get(&j.id).unwrap().unwrap();
    assert_eq!((stored.run_count, stored.next_run_at), (1, Some(due + 3600.0)));
    assert_eq!(stored.last_status.as_deref(), Some("ok"));
    let output = stored.last_output.unwrap();
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "All disks are fine.");
    let history = CronHistory::new(&store.directory).list(None);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["usage"]["input_tokens"], 10);
    assert_eq!(history[0]["output_path"].as_str(), Some(output.as_str()));
    // The same tick time again: nothing is due any more (at-most-once).
    assert!(tick(&store, &runner, Some(&deliver), &options(), due).await.is_empty());
    assert_eq!(runner.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn local_and_silent_outputs_are_not_sent() {
    let (_d, store) = setup();
    job(&store, "local one", "30m", "local");
    let silent = job(&store, "silent one", "30m", "telegram:1");
    let runner = FakeRunner::answering("[SILENT] nothing new");
    let fake = Arc::new(FakeDeliverer::default());
    let deliver: Arc<dyn Deliverer> = fake.clone();
    let outcomes = tick(&store, &runner, Some(&deliver), &options(), NOW + 1800.0).await;
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|o| o["status"] == "ok" && o["delivered"] == false));
    assert!(fake.sent.lock().unwrap().is_empty());
    // A one-shot job is finished after its run.
    assert!(!store.get(&silent.id).unwrap().unwrap().enabled);
}

#[tokio::test]
async fn a_failed_delivery_is_queued_and_retried() {
    let (_d, store) = setup();
    job(&store, "report", "30m", "telegram:7");
    let runner = FakeRunner::answering("The report.");
    let fake = Arc::new(FakeDeliverer::default());
    *fake.down.lock().unwrap() = true;
    let deliver: Arc<dyn Deliverer> = fake.clone();
    let outcomes = tick(&store, &runner, Some(&deliver), &options(), NOW + 1800.0).await;
    assert_eq!(outcomes[0]["delivery_error"], "telegram is down");
    let history = CronHistory::new(&store.directory);
    assert_eq!(history.pending_deliveries().len(), 1);
    *fake.down.lock().unwrap() = false;
    assert!(tick(&store, &runner, Some(&deliver), &options(), NOW + 1900.0).await.is_empty());
    assert_eq!(*fake.sent.lock().unwrap(), vec![("telegram:7".to_string(), "The report.".to_string())]);
    assert!(history.pending_deliveries().is_empty());
}

#[tokio::test]
async fn a_rejected_answer_is_kept_but_not_delivered() {
    let (_d, store) = setup();
    let j = job(&store, "write it", "30m", "telegram:7");
    let mut fields = serde_json::Map::new();
    fields.insert("verify".into(), json!({"must_contain": "TOTAL"}));
    store.update(&j.id, None, fields, NOW).unwrap();
    let runner = FakeRunner::answering("Dear [insert name], here it is.");
    let fake = Arc::new(FakeDeliverer::default());
    let deliver: Arc<dyn Deliverer> = fake.clone();
    let o = &tick(&store, &runner, Some(&deliver), &options(), NOW + 1800.0).await[0];
    assert_eq!(o["status"], "unverified");
    let error = o["error"].as_str().unwrap();
    assert!(error.contains("Placeholder") && error.contains("TOTAL"), "{error}");
    assert!(fake.sent.lock().unwrap().is_empty());
    let stored = store.get(&j.id).unwrap().unwrap();
    assert_eq!(stored.last_status.as_deref(), Some("unverified"));
    assert!(stored.last_output.is_some());
}

#[tokio::test]
async fn a_failing_run_is_recorded_and_the_tick_goes_on() {
    let (_d, store) = setup();
    let a = job(&store, "first", "30m", "local");
    let b = job(&store, "second", "30m", "local");
    let runner = FakeRunner { fail: true, ..FakeRunner::default() };
    let outcomes = tick(&store, &runner, None, &options(), NOW + 1800.0).await;
    assert_eq!(outcomes.len(), 2);
    for (o, id) in outcomes.iter().zip([&a.id, &b.id]) {
        assert_eq!((o["job_id"].as_str(), o["status"].as_str()), (Some(id.as_str()), Some("failed")));
        assert!(o["error"].as_str().unwrap().contains("provider exploded"));
    }
    assert_eq!(store.get(&a.id).unwrap().unwrap().last_status.as_deref(), Some("failed"));
    assert_eq!(CronHistory::new(&store.directory).list(Some(&b.id)).len(), 1);
}

#[tokio::test]
async fn missed_jobs_are_skipped_when_catch_up_is_off() {
    let (_d, store) = setup();
    let j = job(&store, "hourly", "every 1h", "local");
    let runner = FakeRunner::answering("ok");
    let late = NOW + 3600.0 + MISSED_GRACE_SECONDS + 1.0;
    let opts = TickOptions { catch_up_missed: false, ..options() };
    assert!(tick(&store, &runner, None, &opts, late).await.is_empty());
    assert_eq!(store.get(&j.id).unwrap().unwrap().next_run_at, Some(late + 3600.0));
    // With catch-up (the default) a late job still runs.
    let j2 = job(&store, "hourly two", "every 1h", "local");
    let outcomes = tick(&store, &runner, None, &options(), late).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["job_id"], j2.id);
}

#[tokio::test]
async fn disabled_scheduling_and_a_held_lock_run_nothing() {
    let (_d, store) = setup();
    job(&store, "x", "30m", "local");
    let runner = FakeRunner::answering("ok");
    let off = TickOptions { enabled: false, ..options() };
    assert!(tick(&store, &runner, None, &off, NOW + 1800.0).await.is_empty());
    let held = TickLock::try_acquire(&store.directory).unwrap();
    assert!(TickLock::try_acquire(&store.directory).is_none());
    assert!(tick(&store, &runner, None, &options(), NOW + 1800.0).await.is_empty());
    drop(held);
    assert_eq!(tick(&store, &runner, None, &options(), NOW + 1800.0).await.len(), 1);
}

#[tokio::test]
async fn skills_and_script_output_lead_the_prompt() {
    let (_d, store) = setup();
    let scripts = store.directory.join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    let script = scripts.join("collect.sh");
    std::fs::write(&script, "#!/bin/sh\necho disk-usage-42\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    store
        .create(
            NewJob {
                prompt: "summarise".into(),
                schedule: "30m".into(),
                skills: vec!["disks".into(), "missing".into()],
                script: Some("collect.sh".into()),
                ..NewJob::default()
            },
            NOW,
        )
        .unwrap();
    let runner = FakeRunner::answering("done");
    tick(&store, &runner, None, &options(), NOW + 1800.0).await;
    let prompt = &runner.prompts()[0];
    assert_eq!(prompt, "[skill disks loaded]\n\nData collected before this run:\ndisk-usage-42\n\nsummarise");
    // A missing script is recorded, and the run still happens.
    let other = store
        .create(
            NewJob {
                prompt: "p".into(),
                schedule: "30m".into(),
                script: Some("nope.sh".into()),
                ..NewJob::default()
            },
            NOW,
        )
        .unwrap();
    tick(&store, &runner, None, &options(), NOW + 1800.0).await;
    let entry = CronHistory::new(&store.directory).list(Some(&other.id)).pop().unwrap();
    assert!(entry["script_error"].as_str().unwrap().contains("does not exist"));
}

#[tokio::test]
async fn due_goals_are_reviewed_when_autonomy_is_on() {
    let (_d, store) = setup();
    let guard = Guard::new(store.directory.join("autonomy"), Limits::default());
    let goals = GoalStore::new(guard.clone());
    let goal =
        goals.add("Keep backups fresh", "every host has a backup from today", 6.0, "cli", NOW).unwrap();
    let runner = FakeRunner::answering("Looked at all hosts.\nPROGRESS: 2 of 3 hosts backed up today");
    let fake = Arc::new(FakeDeliverer::default());
    let deliver: Arc<dyn Deliverer> = fake.clone();
    assert!(tick(&store, &runner, Some(&deliver), &options(), NOW).await.is_empty(), "autonomy is off");
    let on = TickOptions { goals: true, escalate_to: "telegram:9".into(), ..options() };
    let outcomes = tick(&store, &runner, Some(&deliver), &on, NOW).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        (outcomes[0]["goal_id"].as_str(), outcomes[0]["status"].as_str()),
        (Some(goal.id.as_str()), Some("ok"))
    );
    assert!(runner.prompts()[0].starts_with(&format!("Review the long-term goal {}", goal.id)));
    let after = goals.get(&goal.id).unwrap();
    assert_eq!(after.latest_progress(), "2 of 3 hosts backed up today");
    assert_eq!(after.next_review_at, Some(NOW + 6.0 * 3600.0));
    assert_eq!(fake.sent.lock().unwrap()[0].0, "telegram:9");
    assert_eq!(guard.today(NOW)["runs"], 1);
    // Not due again until six hours later; a stopped guard holds reviews back.
    assert!(tick(&store, &runner, Some(&deliver), &on, NOW + 60.0).await.is_empty());
    guard.engage("maintenance", "cli", NOW);
    assert!(tick(&store, &runner, Some(&deliver), &on, NOW + 7.0 * 3600.0).await.is_empty());
}

#[tokio::test]
async fn the_scheduler_loop_ticks_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let store = JobStore::for_home(&paths, &Config::default());
    let past = crate::now() - 10.0;
    store
        .create(
            NewJob { prompt: "loop".into(), schedule: "every 1h".into(), ..NewJob::default() },
            past - 3600.0,
        )
        .unwrap();
    let runner = Arc::new(FakeRunner::answering("ran"));
    let mut scheduler = Scheduler::new(paths, runner.clone(), None);
    scheduler.interval = Duration::from_millis(20);
    let stop = CancellationToken::new();
    let handle = scheduler.spawn(stop.clone());
    for _ in 0..200 {
        if !runner.requests.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
    assert_eq!(runner.prompts(), vec!["loop".to_string()]);
}
