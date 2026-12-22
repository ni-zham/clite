use std::collections::VecDeque;

use async_trait::async_trait;
use clite_core::Usage;
use clite_core::approval::{ApprovalChoice, ApprovalRequest, Approver};

use super::*;
use crate::guard::Limits;
use crate::tasks::{PENDING, RUNNING, WAITING, status};

const NOW: f64 = 1_767_268_800.0; // 2026-01-01 12:00 UTC

/// What one scripted run does.
#[derive(Clone, Default)]
struct Step {
    answer: String,
    /// Ask the approver about a destructive command first; the answer lands in `approvals`.
    approve: Option<String>,
    /// Ask a question through `clarify`.
    clarify: Option<String>,
    /// Wait for the run's cancel token and come back interrupted.
    hang: bool,
    tools: Vec<ToolUse>,
    incomplete: bool,
}

fn says(answer: &str) -> Step {
    Step { answer: answer.into(), ..Step::default() }
}

#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<RunRequest>>,
    approvals: Mutex<Vec<ApprovalChoice>>,
    /// The side model (assessment, critic, lessons), when the test gives one.
    side: Mutex<Option<Arc<crate::testing::Scripted>>>,
}

impl Script {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Script { steps: Mutex::new(steps.into()), ..Script::default() })
    }
    fn with_side(self: &Arc<Self>, answers: &[&str]) -> Arc<crate::testing::Scripted> {
        let side = Arc::new(crate::testing::Scripted::new(answers));
        *self.side.lock().unwrap() = Some(side.clone());
        side
    }
    fn prompts(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(|r| r.prompt.clone()).collect()
    }
}

#[async_trait]
impl JobRunner for Script {
    fn side_model(&self) -> Option<Arc<dyn crate::scheduler::SideModel>> {
        self.side.lock().unwrap().clone().map(|s| s as Arc<dyn crate::scheduler::SideModel>)
    }
    async fn run(&self, request: RunRequest) -> anyhow::Result<RunResult> {
        self.run_with(request, Arc::new(clite_core::approval::DenyAll)).await
    }
    async fn run_with(&self, request: RunRequest, approver: Arc<dyn Approver>) -> anyhow::Result<RunResult> {
        self.requests.lock().unwrap().push(request.clone());
        let step = self.steps.lock().unwrap().pop_front().unwrap_or_else(|| says("nothing scripted"));
        if let Some(command) = &step.approve {
            let choice = approver
                .approve(ApprovalRequest {
                    command: command.clone(),
                    description: "recursive delete".into(),
                    pattern_keys: vec!["rm".into()],
                    choices: vec![ApprovalChoice::Once, ApprovalChoice::Deny],
                    tool_name: "terminal".into(),
                })
                .await;
            self.approvals.lock().unwrap().push(choice);
        }
        if let Some(question) = &step.clarify {
            approver.clarify(question.clone(), vec![]).await;
        }
        if step.hang {
            request.cancel.cancelled().await;
            return Ok(RunResult {
                interrupted: true,
                error: Some("interrupted".into()),
                ..RunResult::default()
            });
        }
        // The agent shows each tool call to the run's gate (the effect ledger).
        let mut tools = step.tools;
        if let Some(gate) = &request.gate {
            for tool in &mut tools {
                match gate.0.before(&tool.name, &tool.args) {
                    Some(skipped) => tool.result_head = skipped,
                    None => gate.0.after(&tool.name, &tool.args, &tool.result_head),
                }
            }
        }
        Ok(RunResult {
            text: step.answer,
            completed: !step.incomplete,
            error: step.incomplete.then(|| "the model stopped".to_string()),
            session_id: Some(format!("s-{}", request.id)),
            usage: Usage { input_tokens: 100, output_tokens: 20, ..Usage::default() },
            cost_usd: 0.01,
            tools,
            ..RunResult::default()
        })
    }
}

#[derive(Default)]
struct Sink {
    sent: Mutex<Vec<(Value, String)>>,
}

#[async_trait]
impl Deliverer for Sink {
    async fn deliver(&self, job: &Value, text: &str) -> Result<(), String> {
        self.sent.lock().unwrap().push((job.clone(), text.to_string()));
        Ok(())
    }
}

struct World {
    _dir: tempfile::TempDir,
    ctx: LoopContext,
    script: Arc<Script>,
    sink: Arc<Sink>,
    clock: Arc<Mutex<f64>>,
}

impl World {
    fn new(steps: Vec<Step>) -> World {
        World::with(steps, |_| {})
    }

    fn with(steps: Vec<Step>, tune: impl FnOnce(&mut AutonomySettings)) -> World {
        let dir = tempfile::tempdir().unwrap();
        let home = Autonomy::new(
            dir.path().join("autonomy"),
            Limits { tripwire_failures: 5, tripwire_denials: 3, ..Limits::default() },
        )
        .with_memory(Some(Arc::new(crate::testing::FakeMemory::default())));
        let mut settings = AutonomySettings {
            enabled: true,
            escalate_to: "telegram:42".into(),
            morning_brief: false,
            daily_digest: false,
            max_tasks_per_tick: 2,
            ..AutonomySettings::default()
        };
        tune(&mut settings);
        let script = Script::new(steps);
        let sink = Arc::new(Sink::default());
        let mut ctx = LoopContext::new(home, settings, script.clone(), Some(sink.clone()));
        let clock = Arc::new(Mutex::new(NOW));
        let c = clock.clone();
        ctx.clock = Arc::new(move || *c.lock().unwrap());
        ctx.poll = Duration::from_millis(10);
        World { _dir: dir, ctx, script, sink, clock }
    }

    fn add(&self, prompt: &str) -> String {
        self.add_task(NewTask::new(prompt))
    }

    fn add_task(&self, new: NewTask) -> String {
        id(&self.ctx.home.queue.add(new, self.now()).unwrap().unwrap()).to_string()
    }

    fn now(&self) -> f64 {
        *self.clock.lock().unwrap()
    }

    fn advance(&self, seconds: f64) {
        *self.clock.lock().unwrap() += seconds;
    }

    fn task(&self, task_id: &str) -> Task {
        self.ctx.home.queue.get(task_id).unwrap()
    }

    fn sent(&self) -> Vec<(Value, String)> {
        self.sink.sent.lock().unwrap().clone()
    }

    async fn tick(&self) -> Vec<Value> {
        autonomy_tick(&self.ctx, false).await
    }
}

/// A run that goes on until it is cancelled.
fn endless() -> Step {
    Step { hang: true, ..Step::default() }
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
async fn the_loop_is_off_unless_enabled() {
    let w = World::with(vec![says("done")], |s| s.enabled = false);
    w.add("check the disks");
    assert!(w.tick().await.is_empty());
    let forced = autonomy_tick(&w.ctx, true).await;
    assert_eq!(forced.len(), 1);
    assert_eq!(forced[0]["status"], "done");
}

#[tokio::test]
async fn a_verified_answer_completes_reports_and_queues_followups() {
    let w = World::new(vec![says(
        "Disk usage is 40% on every host.\nFOLLOWUP[high]: Rotate logs :: rotate the nginx logs on web1",
    )]);
    let t = w.add("check the disks");
    let outcomes = w.tick().await;
    assert_eq!(outcomes[0]["status"], "done");
    let task = w.task(&t);
    assert_eq!(status(&task), DONE);
    assert_eq!(text(&task, "result"), "Disk usage is 40% on every host.");
    let request = &w.script.requests.lock().unwrap()[0];
    assert_eq!(request.task_id.as_deref(), Some(t.as_str()));
    assert!(request.prompt.contains("## Task: check the disks"));
    assert!(request.prompt.contains("auto mode"));
    assert_eq!(request.max_turns, Some(60));
    let child = &outcomes[0]["followups"][0];
    let child = w.task(child.as_str().unwrap());
    assert_eq!((text(&child, "parent_id"), int(&child, "priority"), int(&child, "depth")), (t.clone(), 2, 1));
    let sent = w.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0["deliver"], "telegram:42");
    assert!(sent[0].0["name"].as_str().unwrap().starts_with("done: "));
    assert!(w.ctx.home.guard.today(NOW)["tokens"].as_u64().unwrap() == 120);
}

#[tokio::test]
async fn an_escalation_waits_for_the_answer_and_carries_it_into_the_next_run() {
    let w = World::new(vec![
        says(
            "I checked the config.\nESCALATE: Which database should I migrate first?\nDEFAULT: the smaller one",
        ),
        says("Migrated orders first."),
    ]);
    let t = w.add("migrate the databases");
    assert_eq!(w.tick().await[0]["status"], "escalated");
    let task = w.task(&t);
    assert_eq!(status(&task), ESCALATED);
    assert_eq!(text(&task, "escalation_default"), "the smaller one");
    let (job, message) = w.sent().pop().unwrap();
    assert!(message.contains("Which database") && message.contains(&format!("#{t}")));
    assert_eq!(job["buttons"][0][0]["callback_data"], format!("oq:{t}:default"));
    assert!(w.tick().await.is_empty(), "nothing runs while it waits");

    let reply = w.ctx.home.handle_operator_message(&format!("#{t} orders first"), "op", w.now()).unwrap();
    assert!(reply.starts_with("Thanks"));
    assert_eq!(w.tick().await[0]["status"], "done");
    let prompts = w.script.prompts();
    assert!(prompts[1].contains("Their answer: orders first"));
}

#[tokio::test]
async fn clarify_becomes_an_escalation() {
    let w = World::new(vec![Step {
        answer: "Started, but I need to know the host.".into(),
        clarify: Some("Which host?".into()),
        ..Step::default()
    }]);
    let t = w.add("restart the service");
    assert_eq!(w.tick().await[0]["status"], "escalated");
    assert_eq!(text(&w.task(&t), "escalation"), "Which host?");
}

#[tokio::test]
async fn rejected_answers_retry_with_feedback_then_escalate() {
    let w = World::new(vec![says("short"), says("still short"), says("nope")]);
    let new = NewTask {
        verify: json!({"must_contain": "REPORT"}),
        max_attempts: 2,
        ..NewTask::new("write the report")
    };
    let t = w.add_task(new);
    assert_eq!(w.tick().await[0]["status"], PENDING);
    let task = w.task(&t);
    assert!(num(&task, "next_attempt_at") > NOW);
    assert!(w.tick().await.is_empty(), "backing off");
    w.advance(120.0);
    assert_eq!(w.tick().await[0]["status"], ESCALATED);
    let prompts = w.script.prompts();
    assert!(prompts[1].contains("rejected by the output verifier"));
    assert!(prompts[1].contains("Approaches already tried"));
    let (job, message) = w.sent().pop().unwrap();
    assert!(job["name"].as_str().unwrap().starts_with("failed: "));
    assert!(message.starts_with("Gave up after 2 attempts"));
}

#[tokio::test]
async fn a_rejected_answer_climbs_the_ladder_first() {
    let w = World::with(vec![says("short"), says("A REPORT at last")], |s| {
        s.ladder = vec!["small".into(), "large".into()];
    });
    let t =
        w.add_task(NewTask { verify: json!({"must_contain": "REPORT"}), ..NewTask::new("write the report") });
    let first = w.tick().await;
    assert_eq!(
        (first[0]["status"].as_str(), first[0]["next_model"].as_str()),
        (Some("climbing"), Some("large"))
    );
    assert_eq!(int(&w.task(&t), "attempts"), 0);
    assert_eq!(w.tick().await[0]["status"], "done");
    let models: Vec<Option<String>> =
        w.script.requests.lock().unwrap().iter().map(|r| r.model.clone()).collect();
    assert_eq!(models, vec![Some("small".into()), Some("large".into())]);
}

#[tokio::test]
async fn plans_become_subtasks_and_are_synthesised() {
    let plan = json!({"steps": [
        {"key": "a", "title": "Count users", "prompt": "count the users"},
        {"key": "b", "title": "Count orders", "prompt": "count the orders", "depends_on": ["a"]},
    ]});
    let w = World::new(vec![
        says(&plan.to_string()),
        says("12 users"),
        says("30 orders"),
        says("12 users made 30 orders"),
    ]);
    let t = w.add_task(NewTask { plan: true, ..NewTask::new("summarise the shop") });
    let first = w.tick().await;
    assert_eq!(first[0]["status"], "planned");
    assert_eq!(status(&w.task(&t)), WAITING);
    assert!(w.script.prompts()[0].contains("Plan this task"));
    w.tick().await; // a (b waits for it)
    w.tick().await; // b
    assert_eq!(w.tick().await[0]["status"], "done");
    let last = w.script.prompts().pop().unwrap();
    assert!(last.contains("sub-tasks are done") && last.contains("30 orders"));
    assert_eq!(text(&w.task(&t), "result"), "12 users made 30 orders");
}

#[tokio::test]
async fn a_destructive_command_waits_for_the_operator() {
    let w = World::new(vec![Step {
        answer: "Cleaned.".into(),
        approve: Some("rm -rf build".into()),
        ..Step::default()
    }]);
    w.add("clean the build directory");
    let broker = w.ctx.home.broker.clone();
    let answer = tokio::spawn(async move {
        loop {
            if let Some(entry) = broker.pending().first() {
                let id = entry["id"].as_str().unwrap().to_string();
                broker.answer(&id, true, "op (telegram:7)", "", NOW).unwrap();
                return id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    assert_eq!(w.tick().await[0]["status"], "done");
    let id = answer.await.unwrap();
    assert_eq!(*w.script.approvals.lock().unwrap(), vec![ApprovalChoice::Once]);
    let (job, message) = w.sent().first().cloned().unwrap();
    assert_eq!(job["buttons"][0][0]["callback_data"], format!("op:{id}:yes"));
    assert!(message.contains("rm -rf build"));
}

#[tokio::test]
async fn full_mode_and_a_missing_operator_refuse() {
    let w = World::with(
        vec![Step {
            answer: "Could not clean.".into(),
            approve: Some("rm -rf build".into()),
            ..Step::default()
        }],
        |s| {
            s.configured_mode = "full".into();
            s.terminal_backend = "docker".into();
        },
    );
    w.add("clean the build directory");
    w.tick().await;
    assert_eq!(*w.script.approvals.lock().unwrap(), vec![ApprovalChoice::Deny]);
    assert!(w.ctx.home.broker.pending().is_empty());
    assert!(w.script.prompts()[0].contains("full autonomy"));

    let w = World::with(
        vec![Step { answer: "x".into(), approve: Some("rm -rf build".into()), ..Step::default() }],
        |s| s.escalate_to = String::new(),
    );
    w.add("clean");
    w.tick().await;
    assert_eq!(*w.script.approvals.lock().unwrap(), vec![ApprovalChoice::Deny]);
}

#[tokio::test]
async fn the_stop_switch_hands_a_running_task_back_unpunished() {
    let w = World::new(vec![Step { hang: true, ..Step::default() }]);
    let t = w.add("long job");
    let guard = w.ctx.home.guard.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        guard.engage("operator pressed stop", "op", NOW);
    });
    assert_eq!(w.tick().await[0]["status"], "stopped");
    let task = w.task(&t);
    assert_eq!((status(&task), int(&task, "attempts")), (PENDING, 0));
    assert!(w.tick().await.is_empty(), "nothing is claimed while stopped");
}

#[tokio::test]
async fn a_task_is_claimed_only_when_its_turn_comes() {
    let w = World::with(vec![endless(), says("never")], |s| s.max_concurrent = 1);
    let (first, second) = (w.add("first"), w.add("second"));
    let (outcomes, ()) = tokio::join!(w.tick(), async {
        until("the first runs", || !w.script.prompts().is_empty()).await;
        assert_eq!((status(&w.task(&first)), status(&w.task(&second))), (RUNNING, PENDING));
        w.ctx.home.guard.engage("enough", "op", NOW);
    });
    // The second was never taken: there is no lease that runs out, and no attempt is spent.
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["status"], "stopped");
    for task in [first, second] {
        assert_eq!((status(&w.task(&task)), int(&w.task(&task), "attempts")), (PENDING, 0));
    }
}

#[tokio::test]
async fn a_task_that_takes_long_does_not_hold_up_the_others() {
    let w = World::new(vec![endless(), says("one"), says("two")]);
    let long = w.add("long");
    let mut runs = Runs::new();
    start_tasks(&w.ctx, &mut runs).await;
    until("the long one runs", || status(&w.task(&long)) == RUNNING && !w.script.prompts().is_empty()).await;
    let (one, two) = (w.add("one"), w.add("two"));
    // There is room for one beside it, twice.
    for task in [one, two] {
        start_tasks(&w.ctx, &mut runs).await;
        until("the short one is done", || status(&w.task(&task)) == DONE).await;
    }
    assert_eq!(status(&w.task(&long)), RUNNING);
    w.ctx.shutdown.cancel();
    while let Some(ended) = runs.join_next().await {
        ended.unwrap();
    }
    assert_eq!((status(&w.task(&long)), int(&w.task(&long), "attempts")), (PENDING, 0));
}

#[tokio::test]
async fn a_task_cancelled_while_it_runs_is_not_judged() {
    let w = World::new(vec![endless()]);
    let side = w.script.with_side(&[&assessed(json!({"confidence": 0.8}))]);
    let t = w.add("tidy the photos");
    let (outcomes, ()) = tokio::join!(w.tick(), async {
        until("it runs", || !w.script.prompts().is_empty()).await;
        w.ctx.home.queue.cancel(&t, NOW).unwrap();
    });
    assert_eq!(outcomes[0]["status"], "stale");
    assert_eq!(status(&w.task(&t)), crate::tasks::CANCELLED);
    let asked: Vec<String> = side.prompts.lock().unwrap().iter().map(|p| p.0.clone()).collect();
    assert_eq!(asked, ["assess"], "no critic, no lesson");
    assert_eq!(crate::metacog::calibration_report(&w.ctx.home.queue.directory, 5)["n"], 0);
    assert!(w.sent().is_empty());
}

#[tokio::test]
async fn a_lease_is_kept_while_the_task_is_still_worked_on() {
    let w = World::with(vec![endless()], |s| s.lease_seconds = 60.0);
    let t = w.add("long");
    let (_, ()) = tokio::join!(w.tick(), async {
        until("it runs", || !w.script.prompts().is_empty()).await;
        for _ in 0..5 {
            w.advance(50.0);
            until("the lease is renewed", || num(&w.task(&t), "lease_until") >= w.now() + 45.0).await;
            assert!(w.ctx.home.queue.claim("another process", 60.0, w.now()).unwrap().is_none());
        }
        w.ctx.shutdown.cancel();
    });
    assert_eq!(status(&w.task(&t)), PENDING);
}

/// The whole loop over a home with this config; `script` runs its tasks.
fn background(
    config: &str,
    script: &Arc<Script>,
) -> (tempfile::TempDir, Paths, CancellationToken, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(paths.config_file(), config).unwrap();
    crate::tasks::TaskQueue::for_home(&paths).add(NewTask::new("long"), crate::now()).unwrap();
    let stop = CancellationToken::new();
    let running = AutonomyLoop::new(paths.clone(), script.clone(), None).spawn(stop.clone());
    (dir, paths, stop, running)
}

#[tokio::test]
async fn a_stopped_loop_hands_its_tasks_back_before_it_ends() {
    let script = Script::new(vec![endless()]);
    let (_d, paths, stop, running) = background("autonomy:\n  enabled: true\n  proposals: false\n", &script);
    until("the task runs", || !script.prompts().is_empty()).await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), running).await.expect("the loop ends").unwrap();
    let task = crate::tasks::TaskQueue::for_home(&paths).list(None).pop().unwrap();
    assert_eq!((status(&task), int(&task, "attempts")), (PENDING, 0));
    assert_eq!(text(&task, "lease_owner"), "");
}

#[tokio::test]
async fn no_task_starts_while_the_config_cannot_be_read() {
    let script = Script::new(vec![says("done")]);
    let (_d, _paths, stop, running) = background("autonomy:\n  enabled: true\n  - broken", &script);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(script.prompts().is_empty());
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), running).await.expect("the loop ends").unwrap();
}

#[tokio::test]
async fn refused_commands_trip_the_wire() {
    let refused = ToolUse {
        name: "terminal".into(),
        args: json!({"command": "rm -rf /data"}),
        result_head: "{\"error\": \"Refused: this command needs approval (x) and there is no one to ask.\"}"
            .into(),
    };
    let step = Step {
        answer: "Could not do it.".into(),
        tools: vec![refused.clone(), refused.clone(), refused],
        ..Step::default()
    };
    let w = World::new(vec![step]);
    w.add("wipe the data");
    let outcome = w.tick().await;
    assert_eq!(outcome[0]["tripwire"], "3 commands were refused by approval rules within an hour");
    assert!(w.ctx.home.guard.stopped().is_some());
    assert!(w.sent().iter().any(|(job, _)| job["name"].as_str().unwrap().starts_with("loop stopped")));
    let record = RunRecord {
        tools: &[ToolUse { name: "x".into(), args: json!({}), result_head: "{\"error\": 1}".into() }],
    };
    assert!(record.summary(12).contains("tools that returned errors: x"));
}

#[tokio::test]
async fn crashes_and_incomplete_runs_spend_an_attempt() {
    let w = World::new(vec![Step { incomplete: true, ..says("half") }]);
    let t = w.add("do a thing");
    let outcome = w.tick().await;
    assert_eq!(outcome[0]["status"], PENDING);
    assert_eq!(text(&w.task(&t), "error"), "the model stopped");
    assert_eq!(w.ctx.home.guard.today(NOW)["failures"], 1);
    assert_eq!(w.ctx.home.broker.pending().len(), 0);
}

#[test]
fn sessions_map_to_their_task() {
    register_task_session("sess-1", Some("task-1"));
    assert_eq!(task_of_session("sess-1").as_deref(), Some("task-1"));
    register_task_session("sess-1", None);
    assert_eq!(task_of_session("sess-1"), None);
}

#[tokio::test]
async fn a_retry_skips_the_outward_action_the_first_run_already_did() {
    let follow_up = ToolUse {
        name: "agent_task".into(),
        args: json!({"action": "add", "prompt": "Renew the TLS certificate on vm-web", "title": "Renew TLS"}),
        result_head: r#"{"queued": "t-1"}"#.into(),
    };
    let w = World::new(vec![
        Step {
            answer: "Queued it.".into(),
            tools: vec![follow_up.clone()],
            incomplete: true,
            ..Step::default()
        },
        Step { answer: "The follow-up was queued before.".into(), tools: vec![follow_up], ..Step::default() },
    ]);
    let t = w.add("Queue a follow-up to renew the TLS certificate");
    w.tick().await;
    assert!(w.task(&t).get("effects").and_then(Value::as_object).is_some_and(|e| e.len() == 1));
    w.advance(3600.0);
    let outcomes = w.tick().await;
    assert_eq!(outcomes[0]["status"], "done", "{outcomes:?}");
    let log = std::fs::read_to_string(w.ctx.home.guard.audit_path()).unwrap();
    assert!(log.contains("\"effect_skipped\""));
}

fn assessed(fields: Value) -> String {
    let mut data = json!({"difficulty": "medium", "confidence": 0.7, "ambiguous": false, "question": "",
                          "needs_plan": false});
    data.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    data.to_string()
}

#[tokio::test]
async fn an_underspecified_task_asks_before_spending_a_run() {
    let w = World::new(vec![says("booked")]);
    let assessment =
        assessed(json!({"ambiguous": true, "confidence": 0.2, "question": "Which date and airline?"}));
    let side = w.script.with_side(&[&assessment]);
    let t = w.add("Book the usual flight");
    let outcomes = w.tick().await;
    assert_eq!(outcomes[0]["status"], "escalated");
    assert!(w.script.requests.lock().unwrap().is_empty()); // no agent run happened
    assert_eq!(text(&w.task(&t), "escalation"), "Which date and airline?");
    assert_eq!(outcomes[0]["side_tokens"], 50);
    assert_eq!(side.prompts.lock().unwrap()[0].0, "assess");
}

#[tokio::test]
async fn an_owner_decision_is_escalated_with_its_choices() {
    let w = World::new(vec![says("renewed")]);
    let assessment = assessed(json!({"owner_decision": "money (paying)", "options": ["annual", "monthly"],
                                     "recommendation": "annual"}));
    w.script.with_side(&[&assessment]);
    let t = w.add("Renew the hosting plan");
    assert_eq!(w.tick().await[0]["status"], "escalated");
    let question = text(&w.task(&t), "escalation");
    assert!(question.starts_with("This is your decision (money (paying))"), "{question}");
    assert!(question.contains("Option 2: monthly"));
}

#[tokio::test]
async fn the_critic_rejects_an_answer_that_does_not_do_the_task() {
    let w = World::new(vec![says("I will summarise it later.")]);
    w.script.with_side(&[
        &assessed(json!({"confidence": 0.8})),
        r#"{"pass": false, "reason": "it only promises the work"}"#,
    ]);
    let t = w.add("Summarise the incident report");
    let outcomes = w.tick().await;
    assert_eq!(outcomes[0]["status"], PENDING);
    assert!(text(&w.task(&t), "feedback").contains("only promises the work"));
    assert_eq!(outcomes[0]["side_tokens"], 100);
    let report = crate::metacog::calibration_report(&w.ctx.home.queue.directory, 5);
    assert_eq!(report["n"], 1); // predicted 0.8, failed
    // The assessment is kept: the retry does not assess again.
    assert_eq!(w.task(&t)["assessment"]["confidence"], 0.8);
}

#[tokio::test]
async fn a_task_assessed_as_needing_a_plan_is_planned_first() {
    let plan = r#"{"steps": [{"key": "a", "title": "Collect", "prompt": "Collect the numbers."},
                             {"key": "b", "title": "Write", "prompt": "Write it up.", "depends_on": ["a"]}]}"#;
    let w = World::new(vec![says(plan)]);
    w.script.with_side(&[&assessed(json!({"needs_plan": true, "difficulty": "hard"}))]);
    let t = w.add("Prepare the quarterly report");
    let outcomes = w.tick().await;
    assert_eq!(outcomes[0]["status"], "planned", "{outcomes:?}");
    assert_eq!(status(&w.task(&t)), WAITING);
    assert!(w.script.prompts()[0].contains("Plan this task"));
    // Hard: a bigger step budget.
    assert_eq!(w.script.requests.lock().unwrap()[0].max_turns, Some(90));
}

#[tokio::test]
async fn a_lean_budget_skips_the_side_calls() {
    let mut w = World::new(vec![says("Disk usage is 40% on every host.")]);
    w.ctx.home.guard.limits.max_tokens_per_day = 1000;
    w.ctx.home.guard.record_run_denied("earlier", "done", 900, 0.0, 0, w.now());
    let side =
        w.script.with_side(&[&assessed(json!({"ambiguous": true, "question": "?", "confidence": 0.1}))]);
    w.add("check the disks");
    assert_eq!(w.tick().await[0]["status"], "done");
    assert!(side.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_retried_task_leaves_a_lesson_that_the_next_similar_task_sees() {
    let w = World::with(
        vec![
            Step { answer: "partial".into(), incomplete: true, ..Step::default() },
            says("Renewed the TLS certificate on vm-web after loading the DNS token."),
            says("Renewed the TLS certificate on vm-api."),
        ],
        |s| s.assess = false,
    );
    let side = w.script.with_side(&[
        "the critic could not judge this",
        "Certificates: the first try stopped halfway.",
        r#"{"pass": true}"#,
        "Load the DNS token before renewing a certificate.",
        r#"{"pass": true}"#,
    ]);
    w.add("Renew the TLS certificate on vm-web");
    let first = w.tick().await;
    assert_eq!(first[0]["status"], PENDING);
    assert!(first[0]["lesson"].is_i64(), "{first:?}");
    w.advance(3600.0);
    let outcomes = w.tick().await;
    assert_eq!(outcomes[0]["status"], "done", "{outcomes:?}");
    assert!(outcomes[0]["lesson"].is_i64(), "{outcomes:?}");
    w.add("Renew the TLS certificate on vm-api");
    let last = w.tick().await;
    assert!(last[0].get("lesson").is_none(), "a first-try success teaches little");
    let prompt = w.script.prompts().last().unwrap().clone();
    assert!(prompt.contains("Load the DNS token before renewing a certificate."), "{prompt}");
    let kinds: Vec<String> = side.prompts.lock().unwrap().iter().map(|p| p.0.clone()).collect();
    assert_eq!(kinds, ["critic", "memory", "critic", "memory", "critic"]);
}

// ── goal reviews ─────────────────────────────────────────────────────────────────────────

fn goals(w: &World) -> GoalStore {
    GoalStore::new(w.ctx.home.guard.clone())
}

#[tokio::test]
async fn a_due_goal_is_reviewed_as_a_task_of_the_loop() {
    let w = World::new(vec![says(
        "Checked all three VMs; vm-db disk at 71%.\nPROGRESS: all VMs up; watch vm-db disk",
    )]);
    let goal = goals(&w).add("Keep every VPS healthy", "disk < 80%, services up", 24.0, "cli", NOW).unwrap();
    let outcomes = w.tick().await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["status"], "done", "{}", outcomes[0]);
    let review = w.task(outcomes[0]["task_id"].as_str().unwrap());
    assert_eq!((text(&review, "source").as_str(), text(&review, "goal")), ("goal", goal.id.clone()));
    assert!(text(&review, "title").starts_with("Goal review: Keep every VPS healthy"));
    assert!(w.script.prompts()[0].contains("disk < 80%"));
    let stored = goals(&w).get(&goal.id).unwrap();
    assert_eq!((stored.reviews, stored.latest_progress()), (1, "all VMs up; watch vm-db disk".to_string()));
    assert_eq!(stored.next_review_at, Some(NOW + 24.0 * 3600.0));
    assert!(crate::goals::review_prompt(&stored).contains("watch vm-db disk"));
    // The result reaches the operator like any finished task.
    assert!(w.sent().iter().any(|(_, t)| t.contains("PROGRESS: all VMs up")));
    // Not due again until the next interval.
    assert!(w.tick().await.is_empty());
}

#[tokio::test]
async fn a_goal_is_reviewed_once_while_its_review_is_open() {
    let w = World::new(vec![]);
    let goal = goals(&w).add("Rotate the logs", "", 6.0, "cli", NOW).unwrap();
    let queue = &w.ctx.home.queue;
    let store = goals(&w);
    assert_eq!(crate::goals::discover_goal_reviews(queue, &store, NOW), 1);
    let review = queue.list(None).pop().unwrap();
    assert_eq!(crate::goals::goal_of(&review), goal.id);
    assert_eq!(crate::goals::discover_goal_reviews(queue, &store, NOW + 25.0 * 3600.0), 0);
    assert_eq!(store.get(&goal.id).unwrap().next_review_at, Some(NOW + 6.0 * 3600.0));
    // A paused goal is not reviewed at all.
    let paused = store.add("Archive the mail", "", 6.0, "cli", NOW).unwrap();
    store.pause(&paused.id, "cli", NOW).unwrap();
    assert_eq!(crate::goals::discover_goal_reviews(queue, &store, NOW + 86400.0), 0);
    // An older review task is tied to its goal by its dedupe key.
    let mut old = review.clone();
    old.insert("goal".into(), Value::Null);
    assert_eq!(crate::goals::goal_of(&old), goal.id);
}

#[tokio::test]
async fn goal_reviews_follow_the_loops_gating() {
    // Off: nothing is queued or run.
    let off = World::with(vec![says("PROGRESS: x")], |s| s.enabled = false);
    let goal = goals(&off).add("Get staging green", "", 6.0, "cli", NOW).unwrap();
    assert!(off.tick().await.is_empty());
    assert!(off.ctx.home.queue.list(None).is_empty());
    assert_eq!(goals(&off).get(&goal.id).unwrap().reviews, 0);
    // The stop switch: the review is queued (finding work is allowed) but does not run.
    let stopped = World::new(vec![says("PROGRESS: x")]);
    let goal = goals(&stopped).add("Get staging green", "", 6.0, "cli", NOW).unwrap();
    stopped.ctx.home.guard.engage("maintenance", "cli", NOW);
    assert!(stopped.tick().await.is_empty());
    assert!(stopped.script.prompts().is_empty());
    assert_eq!(stopped.ctx.home.queue.list(Some(crate::tasks::PENDING)).len(), 1);
    assert_eq!(goals(&stopped).get(&goal.id).unwrap().reviews, 0);
}

#[tokio::test]
async fn goal_done_finishes_a_goal_with_an_end() {
    let w =
        World::new(vec![says("All checks pass.\nPROGRESS: checklist complete\nGOAL_DONE: every row passed")]);
    let goal = goals(&w).add("Get staging green", "", 6.0, "cli", NOW).unwrap();
    assert_eq!(w.tick().await[0]["status"], "done");
    let stored = goals(&w).get(&goal.id).unwrap();
    assert_eq!(
        (stored.status.as_str(), stored.done_note.as_deref()),
        (crate::goals::DONE, Some("every row passed"))
    );
    let log = std::fs::read_to_string(w.ctx.home.guard.audit_path()).unwrap();
    assert!(log.contains("\"goal_done\""));
}

#[tokio::test]
async fn a_rejected_review_keeps_no_progress() {
    let w = World::with(vec![says(""), says(""), says("")], |s| s.max_tasks_per_tick = 1);
    let goal = goals(&w).add("Keep backups fresh", "", 6.0, "cli", NOW).unwrap();
    let outcome = w.tick().await;
    assert_ne!(outcome[0]["status"], "done");
    assert_eq!(goals(&w).get(&goal.id).unwrap().reviews, 0);
}
