//! The autonomous loop from the command line: what is queued, what waits for a person, the stop
//! switch, and the loop itself. The same decisions the operator's chat takes, for whoever is at
//! the terminal.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use clite_core::{Config, Paths};
use clite_cron::operator::OperatorBroker;
use clite_cron::settings::AutonomySettings;
use clite_cron::tasks::{
    ESCALATED, FINAL_STATES, NewTask, PROPOSED, Task, TaskError, clip, given_up, id, int, num, priority_name,
    status, text,
};
use clite_cron::{Autonomy, AutonomyLoop, local_when};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::cli::{GlobalArgs, TasksCommand};
use crate::cron::AgentRunner;

/// Who decided, in the audit log.
const BY: &str = "cli";
/// How often the running loop looks whether C-lite's own code changed.
const INTEGRITY_CHECK: Duration = Duration::from_secs(60);

/// `clite-rust tasks ...`.
pub async fn command(
    paths: Paths,
    config: Config,
    global: &GlobalArgs,
    action: TasksCommand,
) -> anyhow::Result<i32> {
    match action {
        TasksCommand::Tick => tick(paths, config, global).await,
        TasksCommand::Daemon => daemon(paths, config, global).await,
        other => Ok(match answer(&Autonomy::for_home(&paths, &config), &config, other, clite_cron::now()) {
            Ok(said) => {
                println!("{said}");
                0
            }
            Err(e) => {
                eprintln!("clite-rust: {e}");
                1
            }
        }),
    }
}

/// What a command that only touches the files of the loop has to say.
fn answer(home: &Autonomy, config: &Config, action: TasksCommand, now: f64) -> Result<String, TaskError> {
    let title = |task: &Task| format!("{} ({})", id(task), text(task, "title"));
    let decide = |action: &str, task_id: &str, note: &[String]| {
        home.decide_task(action, task_id, BY, note.join(" ").trim(), now)
    };
    let request = |request_id: &str, allowed: bool, note: &[String]| {
        let wanted = request_id.trim_start_matches('#').to_ascii_lowercase();
        match home.broker.answer(&wanted, allowed, BY, note.join(" ").trim(), now) {
            Some(entry) => {
                let verdict = if allowed { "Allowed" } else { "Refused" };
                Ok(format!("{verdict}: {}", entry["what"].as_str().unwrap_or("")))
            }
            None => Err(TaskError(match home.broker.get(&wanted) {
                Some(entry) => {
                    format!("request {wanted} is {} already", entry["status"].as_str().unwrap_or("closed"))
                }
                None => format!("no approval request {wanted:?}; see clite-rust tasks status"),
            })),
        }
    };
    match action {
        TasksCommand::Status => Ok(state(home, config, now)),
        TasksCommand::List { all } => {
            let wanted = |t: &Task| all || !FINAL_STATES.contains(&status(t));
            let tasks: Vec<String> = home.queue.list(None).iter().filter(|t| wanted(t)).map(line).collect();
            Ok(match tasks.is_empty() {
                true if all => "No tasks.".into(),
                true => "Nothing is queued. Add work with: clite-rust tasks add \"...\"".into(),
                false => tasks.join("\n"),
            })
        }
        TasksCommand::Show { task_id } => {
            let task = home.queue.get(&task_id).ok_or_else(|| TaskError(format!("no task {task_id:?}")))?;
            Ok(details(&task))
        }
        TasksCommand::Add { prompt, title: name, priority, after, plan } => {
            let new = NewTask {
                title: name.unwrap_or_default(),
                priority: json!(priority),
                depends_on: after,
                plan,
                max_open: Some(AutonomySettings::from_config(config).max_open_tasks),
                ..NewTask::new(prompt)
            };
            let task = home.queue.add(new, now)?.ok_or_else(|| TaskError("already queued".into()))?;
            home.guard.audit(
                "task_add",
                now,
                json!({"task": id(&task), "title": clip(&text(&task, "title"), 120), "by": BY}),
            );
            let when = match config.get_bool("autonomy.enabled", false) {
                true => "the loop takes it on its next round",
                false => "autonomy.enabled is off: run it with `clite-rust tasks tick`",
            };
            Ok(format!("Queued {}; {when}.", title(&task)))
        }
        TasksCommand::Proposals => {
            let proposals = home.queue.list(Some(PROPOSED));
            if proposals.is_empty() {
                return Ok("No proposals to decide.".into());
            }
            let mut said = String::new();
            for task in &proposals {
                let _ = writeln!(said, "{}  {}", id(task), text(task, "title"));
                for detail in [text(task, "reason"), clip(&text(task, "prompt"), 300)] {
                    if !detail.is_empty() {
                        let _ = writeln!(said, "    {}", detail.replace('\n', "\n    "));
                    }
                }
            }
            said.push_str("Decide: clite-rust tasks approve <id>, or clite-rust tasks reject <id> [reason]");
            Ok(said)
        }
        TasksCommand::Approve { task_id } => {
            decide("approve", &task_id, &[]).map(|t| format!("Approved: {} is queued.", title(&t)))
        }
        TasksCommand::Reject { task_id, reason } => decide("reject", &task_id, &reason)
            .map(|t| format!("Rejected: {} is not suggested again.", title(&t))),
        TasksCommand::Reply { task_id, answer } => decide("reply", &task_id, &answer)
            .map(|t| format!("Task {} goes on with your answer.", title(&t))),
        TasksCommand::Cancel { task_id } => {
            decide("cancel", &task_id, &[]).map(|t| format!("Cancelled: {}.", title(&t)))
        }
        TasksCommand::Allow { request_id } => request(&request_id, true, &[]),
        TasksCommand::Deny { request_id, reason } => request(&request_id, false, &reason),
        TasksCommand::Stop { reason } => {
            let reason = reason.join(" ");
            let reason = if reason.trim().is_empty() { "stopped from the terminal" } else { reason.trim() };
            home.guard.engage(reason, BY, now);
            match home.guard.stopped() {
                Some(_) => Ok("Stopped: nothing new starts, and running tasks go back to the queue. \
                               Resume with: clite-rust tasks start"
                    .into()),
                None => Err(TaskError(format!(
                    "NOT stopped: {} cannot be written",
                    home.guard.directory.join("STOP").display()
                ))),
            }
        }
        TasksCommand::Start => {
            let was_stopped = home.guard.release(BY, now);
            if let Some(stop) = home.guard.stopped() {
                let why = stop["reason"].as_str().unwrap_or("stopped");
                return Err(TaskError(format!(
                    "still stopped ({why}): {} cannot be removed",
                    home.guard.directory.join("STOP").display()
                )));
            }
            let begun = if was_stopped { "Unattended work may go on." } else { "It was not stopped." };
            Ok(match home.guard.blocked(now) {
                Some(reason) => format!("{begun} But nothing new starts yet: {reason}."),
                None => begun.into(),
            })
        }
        TasksCommand::Tick | TasksCommand::Daemon => unreachable!("they run the loop"),
    }
}

/// One line about a task.
fn line(task: &Task) -> String {
    let mut said = format!(
        "{}  {:<9} {:<6} {}",
        id(task),
        status(task),
        priority_name(int(task, "priority")),
        clip(&text(task, "title"), 90)
    );
    if status(task) == ESCALATED {
        let _ = write!(said, "\n    {}", clip(&text(task, "escalation"), 300).replace('\n', "\n    "));
    }
    said
}

/// Everything about one task that a person may want to know.
fn details(task: &Task) -> String {
    let mut said = format!(
        "{}  {}\n{}, priority {}, from {}, {} of {} attempts",
        id(task),
        text(task, "title"),
        status(task),
        priority_name(int(task, "priority")),
        text(task, "source"),
        int(task, "attempts"),
        int(task, "max_attempts"),
    );
    let next = num(task, "next_attempt_at");
    if status(task) == "pending" && next > clite_cron::now() {
        let _ = write!(said, ", not before {}", local_when(Some(next)));
    }
    for (label, key) in [
        ("Why it was suggested", "reason"),
        ("Asks", "escalation"),
        ("Without an answer it goes on with", "escalation_default"),
        ("Your answer", "human_reply"),
        ("Error", "error"),
        ("Prompt", "prompt"),
        ("Result", "result"),
    ] {
        let value = text(task, key);
        if !value.trim().is_empty() {
            let _ = write!(said, "\n\n{label}:\n{}", value.trim());
        }
    }
    let history = task.get("history").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if !history.is_empty() {
        said.push_str("\n\nHistory:");
    }
    for entry in history {
        let field = |key: &str| entry[key].as_str().unwrap_or("").replace('\n', " ");
        let _ =
            write!(said, "\n  {}  {}  {}", local_when(entry["at"].as_f64()), field("event"), field("detail"));
    }
    said
}

/// Whether the loop works, what it used today, and what waits for a person.
fn state(home: &Autonomy, config: &Config, now: f64) -> String {
    let settings = AutonomySettings::from_config(config);
    let mut said = format!(
        "Autonomous work is {} (autonomy.enabled), mode {}.\n",
        if settings.enabled { "on" } else { "off" },
        settings.mode()
    );
    if let Some(stop) = home.guard.stopped() {
        let field = |key: &str| stop[key].as_str().unwrap_or("?").to_string();
        let _ = writeln!(
            said,
            "STOPPED by {} ({}): {}\n  Resume with: clite-rust tasks start",
            field("by"),
            local_when(stop["at"].as_f64()),
            field("reason")
        );
    } else if let Some(reason) = home.guard.blocked(now) {
        let _ = writeln!(said, "Nothing new starts now: {reason}.");
    }
    let today = home.guard.today(now);
    let _ = writeln!(
        said,
        "{} {} run(s), {:.0}% of the daily budget.",
        clite_cron::reports::spent_line(home, now, "Today"),
        today["runs"].as_u64().unwrap_or(0),
        home.guard.budget_used(now) * 100.0
    );

    let tasks = home.queue.list(None);
    let counts: Vec<String> = ["running", "pending", "waiting"]
        .iter()
        .map(|state| format!("{} {state}", tasks.iter().filter(|t| status(t) == *state).count()))
        .collect();
    let _ = write!(said, "Queue: {}.", counts.join(", "));

    let requests = home.broker.pending();
    if !requests.is_empty() {
        said.push_str("\n\nWaiting for your yes (clite-rust tasks allow|deny <id>):");
    }
    for entry in &requests {
        let _ = write!(said, "\n  {}", request_line(entry));
    }
    let asking = |t: &&Task| status(t) == ESCALATED && !given_up(t);
    let questions: Vec<&Task> = tasks.iter().filter(asking).collect();
    if !questions.is_empty() {
        said.push_str("\n\nWaiting for your answer (clite-rust tasks reply <id> <answer>):");
    }
    for task in &questions {
        let _ = write!(said, "\n  {}", line(task).replace('\n', "\n  "));
    }
    let given_up: Vec<&Task> = tasks.iter().filter(|t| given_up(t)).collect();
    if !given_up.is_empty() {
        said.push_str("\n\nGiven up (clite-rust tasks reply <id> <what to do>, or cancel <id>):");
    }
    for task in &given_up {
        let _ = write!(said, "\n  {}", line(task).replace('\n', "\n  "));
    }
    let proposals = tasks.iter().filter(|t| status(t) == PROPOSED).count();
    if proposals > 0 {
        let _ = write!(said, "\n\n{proposals} proposal(s) to decide: clite-rust tasks proposals");
    }
    said
}

fn request_line(entry: &Value) -> String {
    let field = |key: &str| entry[key].as_str().unwrap_or("").replace('\n', " ");
    format!(
        "{}  {}, because it {} (task {}: {})",
        field("id"),
        field("what"),
        field("why"),
        field("task_id"),
        field("title")
    )
}

// ── the loop ─────────────────────────────────────────────────────────────────────────────

/// Tell whoever watches the terminal of each request that waits for a yes: there is no chat in
/// this process to ask in.
async fn show_requests(broker: OperatorBroker) {
    let mut shown: HashSet<String> = HashSet::new();
    loop {
        for entry in broker.pending() {
            if shown.insert(entry["id"].as_str().unwrap_or("").to_string()) {
                println!(
                    "Waiting for your yes: {}\n  In another terminal: clite-rust tasks allow|deny {}",
                    request_line(&entry),
                    entry["id"].as_str().unwrap_or("")
                );
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Whether C-lite's own code is what was sealed; unattended work is stopped when it is not.
async fn trusted(paths: &Paths, config: &Config) -> bool {
    clite_cron::integrity::enforce_for_home(paths, config, None, clite_cron::now()).await.is_empty()
}

const NOT_TRUSTED: &str = "Not run: crucial code changed since it was sealed (see clite-rust integrity).";

async fn tick(paths: Paths, config: Config, global: &GlobalArgs) -> anyhow::Result<i32> {
    if !trusted(&paths, &config).await {
        println!("{NOT_TRUSTED}");
        return Ok(1);
    }
    let stop = CancellationToken::new();
    crate::gateway::stop_on_signal(stop.clone());
    let runner = Arc::new(AgentRunner::new(paths.clone(), global));
    let (ctx, _) = AutonomyLoop::new(paths, runner, None).context(&stop)?;
    let outcomes = tokio::select! {
        outcomes = clite_cron::autonomy_tick(&ctx, true) => outcomes,
        () = show_requests(ctx.home.broker.clone()) => unreachable!("it never ends"),
    };
    for o in &outcomes {
        let field = |key: &str| o[key].as_str().unwrap_or("").trim().to_string();
        println!("{}  {}: {}", field("task_id"), field("title"), field("status"));
        let task = ctx.home.queue.get(&field("task_id")).filter(|t| status(t) == ESCALATED);
        let asks = task.map(|t| text(&t, "escalation")).unwrap_or_default();
        if let Some(detail) = [field("result"), asks, field("error")].iter().find(|d| !d.is_empty()) {
            println!("  {}", clip(detail, 2000).replace('\n', "\n  "));
        }
    }
    if outcomes.is_empty() {
        match ctx.home.guard.blocked(clite_cron::now()) {
            Some(reason) => println!("Nothing ran: {reason}."),
            None => println!("Nothing was due."),
        }
    }
    Ok(0)
}

async fn daemon(paths: Paths, config: Config, global: &GlobalArgs) -> anyhow::Result<i32> {
    if !trusted(&paths, &config).await {
        println!("{NOT_TRUSTED}");
        return Ok(1);
    }
    println!("The autonomous loop is running. Ctrl+C to stop.");
    if !config.get_bool("autonomy.enabled", false) {
        println!("autonomy.enabled is off: it only waits until that is turned on.");
    }
    let stop = CancellationToken::new();
    crate::gateway::stop_on_signal(stop.clone());
    crate::cron::listen(&paths, &config, &stop);
    let broker = Autonomy::for_home(&paths, &config).broker;
    let runner = Arc::new(AgentRunner::new(paths.clone(), global));
    let watch_code = async {
        loop {
            tokio::time::sleep(INTEGRITY_CHECK).await;
            if let Ok(config) = Config::load(&paths.config_file()) {
                trusted(&paths, &config).await;
            }
        }
    };
    tokio::select! {
        () = AutonomyLoop::new(paths.clone(), runner, None).run(stop) => {}
        () = async { tokio::join!(show_requests(broker), watch_code); } => {}
    }
    Ok(0)
}
