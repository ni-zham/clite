use std::sync::Mutex;

use super::*;
use crate::jobs::NewJob;

const NOW: f64 = 1_767_261_600.0; // 2026-01-01 10:00 UTC

/// Answers every run with `answer`, or fails when `fail` is set; remembers the requests.
#[derive(Default)]
struct FakeRunner {
    answer: Mutex<String>,
    fail: bool,
    /// Runs whose prompt has this word go on until they are cancelled.
    hang: Option<&'static str>,
    /// What an interrupted run had done by then.
    tools: Vec<ToolUse>,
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
        if self.hang.is_some_and(|word| request.prompt.contains(word)) {
            request.cancel.cancelled().await;
            return Ok(RunResult {
                interrupted: true,
                error: Some("interrupted".into()),
                tools: self.tools.clone(),
                ..RunResult::default()
            });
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

/// [`super::tick`] that nothing stops.
async fn tick(
    store: &JobStore,
    runner: &dyn JobRunner,
    deliver: Option<&Arc<dyn Deliverer>>,
    options: &TickOptions,
    now: f64,
) -> Vec<Value> {
    super::tick(store, runner, deliver, options, now, &CancellationToken::new()).await
}

fn stored(store: &JobStore, job: &Job) -> Job {
    store.get(&job.id).unwrap().unwrap()
}

/// Wait until `holds`, or fail.
async fn until(what: &str, holds: impl Fn() -> bool) {
    for _ in 0..500 {
        if holds() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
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
async fn disabled_scheduling_runs_nothing() {
    let (_d, store) = setup();
    job(&store, "x", "30m", "local");
    let runner = FakeRunner::answering("ok");
    let off = TickOptions { enabled: false, ..options() };
    assert!(tick(&store, &runner, None, &off, NOW + 1800.0).await.is_empty());
    assert_eq!(tick(&store, &runner, None, &options(), NOW + 1800.0).await.len(), 1);
}

#[tokio::test]
async fn a_job_that_still_runs_waits_with_its_next_run() {
    let (_d, store) = setup();
    let (long, other) = (job(&store, "long", "every 1h", "local"), job(&store, "other", "every 1h", "local"));
    let runner = FakeRunner::answering("ok");
    // In another process, since its last turn.
    let running = InstanceLock::try_acquire(&store.run_lock(&long.id)).unwrap().unwrap();
    let outcomes = tick(&store, &runner, None, &options(), NOW + 3600.0).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["job_id"], other.id);
    assert_eq!((stored(&store, &long).run_count, stored(&store, &long).next_run_at), (0, long.next_run_at));
    drop(running);
    assert_eq!(tick(&store, &runner, None, &options(), NOW + 3660.0).await[0]["job_id"], long.id);
}

#[tokio::test]
async fn the_limit_on_running_jobs_holds_for_every_process() {
    let (_d, store) = setup();
    let j = job(&store, "x", "30m", "local");
    let runner = FakeRunner::answering("ok");
    let one = TickOptions { max_concurrent: 1, ..options() };
    let taken = place(&store.directory, 1).unwrap().unwrap();
    assert!(place(&store.directory, 1).unwrap().is_none());
    assert!(tick(&store, &runner, None, &one, NOW + 1800.0).await.is_empty());
    assert!(stored(&store, &j).enabled, "it is still due");
    drop(taken);
    assert_eq!(tick(&store, &runner, None, &one, NOW + 1860.0).await.len(), 1);
}

#[tokio::test]
async fn two_ticks_at_once_run_each_job_once() {
    let (_d, store) = setup();
    for n in 0..6 {
        job(&store, &format!("job {n}"), "every 1h", "local");
    }
    let runner = FakeRunner::answering("ok");
    let (opts, due) = (options(), NOW + 3600.0);
    let (a, b) =
        tokio::join!(tick(&store, &runner, None, &opts, due), tick(&store, &runner, None, &opts, due));
    // One that found no free place is still due: the next tick has it.
    let rest = tick(&store, &runner, None, &opts, due).await;
    assert_eq!(a.len() + b.len() + rest.len(), 6);
    let mut prompts = runner.prompts();
    prompts.sort();
    assert_eq!(prompts, (0..6).map(|n| format!("job {n}")).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_stop_interrupts_a_job_and_leaves_the_waiting_ones_due() {
    let (_d, store) = setup();
    let (first, second) = (job(&store, "endless", "30m", "local"), job(&store, "later", "30m", "local"));
    let done = ToolUse { name: "terminal".into(), args: json!({"command": "make"}), ..ToolUse::default() };
    let runner = FakeRunner { hang: Some("endless"), tools: vec![done], ..FakeRunner::default() };
    let one = TickOptions { max_concurrent: 1, ..options() };
    let stop = CancellationToken::new();
    let (outcomes, ()) = tokio::join!(super::tick(&store, &runner, None, &one, NOW + 1800.0, &stop), async {
        until("the first job runs", || !runner.prompts().is_empty()).await;
        stop.cancel();
    });
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        (outcomes[0]["job_id"].as_str(), outcomes[0]["status"].as_str()),
        (Some(first.id.as_str()), Some("stopped"))
    );
    // It had begun to do things: it is not started again, and it did not fail either.
    let first = stored(&store, &first);
    assert_eq!((first.enabled, first.last_status.as_deref()), (false, Some("stopped")));
    assert_eq!(CronHistory::new(&store.directory).list(None)[0]["status"], "stopped");
    assert_eq!((stored(&store, &second).enabled, stored(&store, &second).run_count), (true, 0));
}

#[tokio::test]
async fn a_job_stopped_before_it_did_anything_is_due_again() {
    let (_d, store) = setup();
    let once = job(&store, "endless reminder", "30m", "telegram:7");
    let counted = store
        .create(
            NewJob {
                prompt: "endless count".into(),
                schedule: "every 1h".into(),
                repeat: json!(1),
                ..NewJob::default()
            },
            NOW,
        )
        .unwrap();
    let runner = FakeRunner { hang: Some("endless"), ..FakeRunner::default() };
    let (opts, stop) = (options(), CancellationToken::new());
    let (outcomes, ()) =
        tokio::join!(super::tick(&store, &runner, None, &opts, NOW + 3600.0, &stop), async {
            until("both run", || runner.prompts().len() == 2).await;
            stop.cancel();
        });
    assert!(outcomes.iter().all(|o| o["status"] == "stopped"), "{outcomes:?}");
    assert_eq!(stored(&store, &once), once);
    assert_eq!(stored(&store, &counted), counted);
    // After the start it runs as if nothing had happened.
    let runner = FakeRunner::answering("Stand up.");
    assert_eq!(tick(&store, &runner, None, &options(), NOW + 3700.0).await.len(), 2);
    assert_eq!((stored(&store, &once).enabled, stored(&store, &counted).enabled), (false, false));
}

#[cfg(unix)]
#[tokio::test]
async fn a_stop_ends_the_script_of_a_job() {
    use std::os::unix::fs::PermissionsExt;
    let (_d, store) = setup();
    let scripts = store.directory.join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("slow.sh"), "#!/bin/sh\necho > began\nexec sleep 300\n").unwrap();
    std::fs::set_permissions(scripts.join("slow.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let new = NewJob {
        prompt: "summarise".into(),
        schedule: "30m".into(),
        script: Some("slow.sh".into()),
        ..NewJob::default()
    };
    let job = store.create(new, NOW).unwrap();
    let runner = FakeRunner::answering("never");
    let (opts, stop) = (options(), CancellationToken::new());
    let (outcomes, ()) =
        tokio::join!(super::tick(&store, &runner, None, &opts, NOW + 1800.0, &stop), async {
            until("the script runs", || scripts.join("began").exists()).await;
            stop.cancel();
        });
    assert_eq!(outcomes[0]["status"], "stopped");
    assert!(runner.prompts().is_empty());
    assert_eq!(stored(&store, &job), job);
}

#[test]
fn only_what_came_due_while_nobody_looked_was_missed() {
    let every = Duration::from_secs(60);
    let mut watch = Watch::new(NOW);
    assert!(watch.missed(NOW - MISSED_GRACE_SECONDS - 1.0));
    assert!(!watch.missed(NOW - MISSED_GRACE_SECONDS + 1.0));
    // An hour of ticks: a job that waits for a place since then was not missed.
    for minute in 1..=60 {
        watch.look(NOW + f64::from(minute) * 60.0, every);
    }
    assert!(!watch.missed(NOW + 60.0));
    // The computer slept for a night.
    let morning = NOW + 8.0 * 3600.0;
    watch.look(morning, every);
    assert!(watch.missed(NOW + 2.0 * 3600.0));
    assert!(!watch.missed(morning - 10.0));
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
async fn the_cron_tick_leaves_goal_reviews_to_the_autonomous_loop() {
    let (_d, store) = setup();
    let guard = crate::guard::Guard::new(store.directory.join("autonomy"), crate::guard::Limits::default());
    let goals = crate::goals::GoalStore::new(guard);
    let goal = goals.add("Keep backups fresh", "", 6.0, "cli", NOW).unwrap();
    let runner = FakeRunner::answering("PROGRESS: nothing");
    assert!(tick(&store, &runner, None, &options(), NOW).await.is_empty());
    assert!(runner.prompts().is_empty());
    assert_eq!(goals.get(&goal.id).unwrap().next_review_at, Some(NOW)); // still due for the loop
}

/// A home whose jobs came due a moment ago, one for each of `prompts`.
fn home(config: &str, prompts: &[&str]) -> (tempfile::TempDir, Paths, JobStore) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(paths.config_file(), config).unwrap();
    let store = JobStore::for_home(&paths, &Config::default());
    for prompt in prompts {
        let new = NewJob { prompt: (*prompt).into(), schedule: "every 1h".into(), ..NewJob::default() };
        store.create(new, crate::now() - 3610.0).unwrap();
    }
    (dir, paths, store)
}

/// The loop with this runner, looking every `interval`.
fn looking(
    paths: Paths,
    runner: &Arc<FakeRunner>,
    interval: Duration,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let mut scheduler = Scheduler::new(paths, runner.clone(), None);
    scheduler.interval = interval;
    let stop = CancellationToken::new();
    (stop.clone(), scheduler.spawn(stop))
}

async fn ended(handle: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(10), handle).await.expect("the loop ends").unwrap();
}

#[tokio::test]
async fn the_scheduler_loop_ticks_and_stops() {
    let (_d, paths, _store) = home("", &["loop"]);
    let runner = Arc::new(FakeRunner::answering("ran"));
    let (stop, handle) = looking(paths, &runner, Duration::from_millis(20));
    until("the job runs", || !runner.prompts().is_empty()).await;
    stop.cancel();
    ended(handle).await;
    assert_eq!(runner.prompts(), vec!["loop".to_string()]);
}

#[tokio::test]
async fn a_long_job_does_not_hold_up_the_loop() {
    let (_d, paths, store) = home("", &["endless"]);
    let runner = Arc::new(FakeRunner { hang: Some("endless"), ..FakeRunner::default() });
    let (stop, handle) = looking(paths, &runner, Duration::from_millis(20));
    until("the long job runs", || !runner.prompts().is_empty()).await;
    let new = NewJob { prompt: "short".into(), schedule: "every 1h".into(), ..NewJob::default() };
    let short = store.create(new, crate::now() - 3610.0).unwrap();
    until("the short one is done", || stored(&store, &short).last_status.is_some()).await;
    // The long one is due again, but it still runs.
    let long = store.list().unwrap().into_iter().find(|j| j.prompt == "endless").unwrap();
    store.trigger(&long.id, crate::now()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runner.prompts(), ["endless", "short"]);
    stop.cancel();
    ended(handle).await;
    // The loop waited for what it had started: how that ended is on record.
    let history = CronHistory::new(&store.directory).list(Some(&long.id));
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["status"], "stopped");
}

#[tokio::test]
async fn a_job_that_waited_for_a_place_starts_when_there_is_one() {
    let (_d, paths, store) = home("cron:\n  max_concurrent_jobs: 1\n", &["one", "two", "three"]);
    let runner = Arc::new(FakeRunner::answering("ran"));
    // The next look at the clock is an hour away.
    let (stop, handle) = looking(paths, &runner, Duration::from_secs(3600));
    until("all three ran", || CronHistory::new(&store.directory).list(None).len() == 3).await;
    stop.cancel();
    ended(handle).await;
    assert_eq!(runner.prompts(), ["one", "two", "three"]);
}

#[tokio::test]
async fn no_job_starts_while_the_config_cannot_be_read() {
    let (_d, paths, _store) = home("cron: [broken", &["x"]);
    let runner = Arc::new(FakeRunner::answering("ran"));
    let (stop, handle) = looking(paths.clone(), &runner, Duration::from_millis(20));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(runner.prompts().is_empty());
    std::fs::write(paths.config_file(), "").unwrap();
    until("it runs", || !runner.prompts().is_empty()).await;
    stop.cancel();
    ended(handle).await;
}
