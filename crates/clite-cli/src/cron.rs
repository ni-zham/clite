//! Scheduled jobs and goals from the command line (ports of `cli/subcommands/cron.py` and
//! `goals.py`), and the runner that gives each scheduled run a fresh unattended agent.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_agent::{Runtime, RuntimeOptions};
use clite_core::{AgentEvent, Config, EventSink, Paths};
use clite_cron::scheduler::{
    Deliverer, GatewayDeliverer, JobRunner, RunRequest, RunResult, Scheduler, SideModel, SideReply,
    TickOptions, ToolUse,
};
use clite_cron::{CronHistory, GoalStore, JobStore, NewJob, local_when};
use tokio_util::sync::CancellationToken;

use crate::cli::{CronCommand, GlobalArgs, GoalsCommand};

/// How long an interrupted run may take to wind down before it is left behind.
const INTERRUPT_GRACE: Duration = Duration::from_secs(30);
/// The same when clite stops, or the task was taken away.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// Runs each scheduled job in a fresh `cron` session: no one to ask (every approval is
/// refused), the `clite-cron` toolset unless the job names its own, and a watchdog that
/// interrupts a run after `cron.inactivity_timeout_seconds` without any activity.
pub struct AgentRunner {
    pub paths: Paths,
    /// Forced provider (`--provider`), ahead of the job's own choice.
    pub provider: Option<String>,
    pub max_turns: Option<u32>,
    pub cwd: Option<PathBuf>,
}

impl AgentRunner {
    pub fn new(paths: Paths, global: &GlobalArgs) -> Self {
        AgentRunner {
            paths,
            provider: global.provider.clone(),
            max_turns: global.max_turns,
            cwd: global.cwd.clone(),
        }
    }

    fn config(&self) -> Config {
        Config::load(&self.paths.config_file()).unwrap_or_default()
    }
}

/// `provider:model` when `provider` is one this home knows; else the whole text is a model.
fn split_model(paths: &Paths, config: &Config, entry: &str) -> (Option<String>, Option<String>) {
    let entry = entry.trim();
    if entry.is_empty() {
        return (None, None);
    }
    if let Some((provider, model)) = entry.split_once(':')
        && !provider.is_empty()
        && !provider.contains('/')
        && (config.get(&format!("providers.{provider}")).is_some()
            || clite_providers::list_providers(paths, config).iter().any(|p| p.name == provider))
    {
        let model = model.trim();
        return (Some(provider.to_string()), (!model.is_empty()).then(|| model.to_string()));
    }
    (None, Some(entry.to_string()))
}

impl AgentRunner {
    /// One unattended run with `approver` answering its approval prompts.
    async fn run_turn(
        &self,
        request: RunRequest,
        approver: Arc<dyn clite_core::approval::Approver>,
    ) -> anyhow::Result<RunResult> {
        // The unattended sandbox (`autonomy.terminal_backend`), as for every unattended run.
        let mut config = clite_cron::sandbox::unattended_config(&self.paths, &self.config());
        if let Some(seconds) = request.run_seconds.filter(|s| *s > 0.0) {
            config.set("agent.run_budget_seconds", serde_yaml::Value::from(seconds));
        }
        if let Some(timeout) = request.approval_timeout {
            config.set("approvals.timeout", serde_yaml::Value::from(timeout.as_secs().max(1)));
        }
        let (mut provider, mut model) = (request.provider.clone(), request.model.clone());
        if provider.is_none()
            && let Some(entry) = model.clone()
        {
            (provider, model) = split_model(&self.paths, &config, &entry);
        }
        let options = RuntimeOptions {
            paths: self.paths.clone(),
            config: config.clone(),
            platform: "cron".into(),
            provider: self.provider.clone().or(provider),
            model,
            toolsets: Some(request.toolsets.clone().unwrap_or_else(|| vec!["clite-cron".into()])),
            cwd: clite_cron::sandbox::unattended_cwd(&self.paths, &config, self.cwd.clone()),
            // Never bypass; `approvals.mode: plan` keeps the run read only.
            yolo: false,
            mode: Some(clite_cron::sandbox::unattended_mode(&config)),
            resume: None,
            max_turns: self.max_turns.or(request.max_turns),
        };
        let begun = request.cancel.run_until_cancelled(Runtime::new(options, approver)).await;
        let Some(runtime) = begun.filter(|_| !request.cancel.is_cancelled()) else {
            return Ok(RunResult {
                interrupted: true,
                error: Some("stopped before it began".into()),
                ..RunResult::default()
            });
        };
        let runtime = runtime?;
        runtime.agent().set_title(&request.label);
        runtime.agent().set_tool_gate(request.gate.as_ref().map(|g| g.0.clone()));
        let session_id = runtime.session_id();
        // agent_task calls from this session queue children of the task it runs.
        let _registered = TaskSession::register(&session_id, request.task_id.as_deref());
        let (events, mut rx) = EventSink::channel();
        // Begun here, so that a stop finds it however early it comes.
        let turn = tokio::spawn(runtime.begin_turn()?.run(request.prompt.clone(), events));
        tokio::pin!(turn);
        let timeout = request.inactivity_timeout;
        let mut last = Instant::now();
        let check = if timeout.is_zero() {
            Duration::from_secs(3600)
        } else {
            (timeout / 4).max(Duration::from_millis(10))
        };
        let mut tools: Vec<ToolUse> = Vec::new();
        let record = |tools: &mut Vec<ToolUse>, event: &Option<AgentEvent>| {
            if let Some(AgentEvent::ToolComplete { name, args, result, .. }) = event {
                tools.push(ToolUse {
                    name: name.clone(),
                    args: args.clone(),
                    result_head: result.chars().take(400).collect(),
                });
            }
        };
        let outcome = loop {
            tokio::select! {
                done = &mut turn => break done,
                _ = request.cancel.cancelled() => {
                    tracing::info!("run {} was asked to stop; interrupting", request.id);
                    runtime.interrupt();
                    match tokio::time::timeout(STOP_GRACE, &mut turn).await {
                        Ok(done) => break done,
                        Err(_) => anyhow::bail!("the run did not stop within {}s", STOP_GRACE.as_secs()),
                    }
                }
                event = rx.recv() => {
                    record(&mut tools, &event);
                    if event.is_some_and(|e| !matches!(e, AgentEvent::Usage { .. })) {
                        last = Instant::now();
                    }
                }
                _ = tokio::time::sleep(check) => {
                    if !timeout.is_zero() && last.elapsed() > timeout {
                        tracing::warn!("cron run {} made no progress for {:?}; interrupting", request.id, timeout);
                        runtime.interrupt();
                        match tokio::time::timeout(INTERRUPT_GRACE, &mut turn).await {
                            Ok(done) => break done,
                            // The turn ignored the interrupt: leave it behind rather than
                            // pulling the session out from under it.
                            Err(_) => anyhow::bail!("no activity for {}s", timeout.as_secs()),
                        }
                    }
                }
            }
        };
        // Events the turn sent just before it ended are still in the channel.
        while let Ok(event) = rx.try_recv() {
            record(&mut tools, &Some(event));
        }
        let outcome = outcome?;
        let cost = clite_providers::pricing::estimate_cost(
            &self.paths,
            &config,
            &runtime.provider(),
            &runtime.model(),
            &outcome.usage,
        )
        .unwrap_or(0.0);
        Ok(RunResult {
            completed: !outcome.interrupted && outcome.error.is_none(),
            text: outcome.final_text,
            error: outcome.error.or_else(|| outcome.interrupted.then(|| "interrupted".to_string())),
            session_id: Some(session_id),
            usage: outcome.usage,
            interrupted: outcome.interrupted,
            cost_usd: cost,
            tools,
        })
    }
}

/// Short side calls (assessment, critic, lessons, ideas, initiative) on the model that
/// `auxiliary.<task>.provider`/`model` names, else the main one (`--provider` first).
struct ProviderSide {
    paths: Paths,
    provider: Option<String>,
}

/// How long a side call may take before it is given up.
const SIDE_TIMEOUT: Duration = Duration::from_secs(180);

#[async_trait]
impl SideModel for ProviderSide {
    async fn complete(
        &self,
        task: &str,
        prompt: &str,
        max_tokens: u64,
        temperature: f64,
    ) -> anyhow::Result<SideReply> {
        let config = Config::load(&self.paths.config_file()).unwrap_or_default();
        let named = config.get_str(&format!("auxiliary.{task}.provider")).trim().to_string();
        let model = config.get_str(&format!("auxiliary.{task}.model")).trim().to_string();
        let model = (!model.is_empty()).then_some(model);
        let provider = if named.is_empty() || named == "main" { self.provider.clone() } else { Some(named) };
        let route =
            clite_providers::resolve_route(&self.paths, &config, provider.as_deref(), model.as_deref())?;
        let llm = clite_providers::build_provider(&self.paths, &config, &route)?;
        let request = clite_core::ChatRequest {
            model: route.model.clone(),
            messages: vec![clite_core::Message::user(prompt)],
            tools: Vec::new(),
            params: clite_core::RequestParams {
                max_tokens: Some(max_tokens),
                temperature: Some(temperature),
                timeout_secs: SIDE_TIMEOUT.as_secs_f64(),
                ..Default::default()
            },
        };
        let cancel = CancellationToken::new();
        let noop = |_chunk: clite_core::StreamChunk| {};
        let response = tokio::time::timeout(SIDE_TIMEOUT, llm.complete(&request, &noop, &cancel))
            .await
            .map_err(|_| anyhow::anyhow!("the {task} call timed out"))??;
        let usage = response.usage.unwrap_or_default();
        let cost = clite_providers::pricing::estimate_cost(
            &self.paths,
            &config,
            &route.provider,
            &route.model,
            &usage,
        )
        .unwrap_or(0.0);
        Ok(SideReply {
            text: response.content.unwrap_or_default(),
            tokens: usage.input_tokens + usage.output_tokens,
            cost_usd: cost,
        })
    }
}

/// Keeps a session registered as running a task for as long as the run lasts.
struct TaskSession(Option<String>);

impl TaskSession {
    fn register(session_id: &str, task_id: Option<&str>) -> TaskSession {
        match task_id {
            Some(task) => {
                clite_cron::autonomy::register_task_session(session_id, Some(task));
                TaskSession(Some(session_id.to_string()))
            }
            None => TaskSession(None),
        }
    }
}

impl Drop for TaskSession {
    fn drop(&mut self) {
        if let Some(session) = &self.0 {
            clite_cron::autonomy::register_task_session(session, None);
        }
    }
}

#[async_trait]
impl JobRunner for AgentRunner {
    async fn run(&self, request: RunRequest) -> anyhow::Result<RunResult> {
        self.run_turn(request, Arc::new(clite_core::approval::DenyAll)).await
    }

    async fn run_with(
        &self,
        request: RunRequest,
        approver: Arc<dyn clite_core::approval::Approver>,
    ) -> anyhow::Result<RunResult> {
        self.run_turn(request, approver).await
    }

    fn side_model(&self) -> Option<Arc<dyn SideModel>> {
        Some(Arc::new(ProviderSide { paths: self.paths.clone(), provider: self.provider.clone() }))
    }

    fn skill_message(&self, name: &str) -> Option<String> {
        use clite_tools::tools::skills::{discover_skills, linked_files, read_skill_file};
        let config = self.config();
        let cwd = self.cwd.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
        let skill =
            discover_skills(&cwd, &self.paths, &config, false, false).into_iter().find(|s| s.name == name)?;
        let body = read_skill_file(&skill, None).ok()?;
        clite_tools::tools::skill_usage::record_use(&self.paths, &skill.name);
        let mut parts = vec![
            format!(
                "[The user invoked the \"{}\" skill. Its instructions follow; apply them to this request.]",
                skill.name
            ),
            String::new(),
            body.trim().to_string(),
        ];
        let files: Vec<String> = linked_files(&skill).into_values().flatten().collect();
        if !files.is_empty() {
            parts.push(String::new());
            parts.push(
                "[This skill has supporting files; load one with skill_view(name, file_path) when you need it:]".into(),
            );
            parts.extend(files.into_iter().map(|f| format!("- {f}")));
        }
        parts.push(String::new());
        parts.push(format!("[Skill directory: {}]", skill.directory.display()));
        Some(parts.join("\n"))
    }
}

/// What runs by the clock beside a gateway: the scheduler, the initiative and the autonomous loop.
pub struct Background(Vec<tokio::task::JoinHandle<()>>);

impl Background {
    /// Once it was told to stop: wait until the interrupted runs are on record.
    pub async fn ended(self) {
        let limit = STOP_GRACE + Duration::from_secs(5);
        let all = async {
            for task in self.0 {
                let _ = task.await;
            }
        };
        if tokio::time::timeout(limit, all).await.is_err() {
            tracing::warn!("a scheduled run is left behind: it did not stop in time");
        }
    }
}

/// What the loops hear of, until `stop`: files that other processes write (a TUI session's
/// journal, a file in the inbox) become a signal here, so that they wake for it instead of waiting
/// for their clock, and the plugins bring their own discoverers.
pub fn listen(paths: &Paths, config: &Config, stop: &CancellationToken) {
    clite_cron::wake::watch_files(
        paths.journal_dir(),
        clite_cron::cron_dir(paths).join("autonomy").join("inbox"),
        Duration::from_secs(5),
        stop.child_token(),
    );
    let cwd = std::env::current_dir().unwrap_or_else(|_| paths.home.clone());
    clite_ext::plugins::ensure_loaded(paths, config, &cwd);
}

/// Start it, until `stop`; outputs go to chats through the gateway running in this process.
pub fn spawn_background(paths: Paths, global: &GlobalArgs, stop: CancellationToken) -> Background {
    let runner = Arc::new(AgentRunner::new(paths.clone(), global));
    let deliver: Option<Arc<dyn Deliverer>> = Some(Arc::new(GatewayDeliverer));
    let scheduler = Scheduler::new(paths.clone(), runner.clone(), deliver.clone()).spawn(stop.clone());
    let config = Config::load(&paths.config_file()).unwrap_or_default();
    listen(&paths, &config, &stop);
    // C-lite may open a conversation in the operator's chat (`initiative.*`), through the gateway
    // so the message joins that chat's session and its answers are recorded.
    let post = Arc::new(clite_cron::initiative::GatewayPost);
    let initiative =
        clite_cron::initiative::InitiativeLoop { paths: paths.clone(), runner: runner.clone(), post }
            .spawn(stop.clone());
    // The autonomous task loop reads `autonomy.enabled` on every tick: off, it does nothing.
    let autonomy = clite_cron::AutonomyLoop::new(paths, runner, deliver).spawn(stop);
    Background(vec![scheduler, initiative, autonomy])
}

fn print_error(e: impl std::fmt::Display) -> i32 {
    println!("{e}");
    1
}

/// `clite-rust cron ...`.
pub async fn command(
    paths: Paths,
    config: Config,
    global: &GlobalArgs,
    action: CronCommand,
) -> anyhow::Result<i32> {
    let store = JobStore::for_home(&paths, &config);
    let now = clite_cron::now();
    Ok(match action {
        CronCommand::List => match store.list() {
            Err(e) => print_error(e),
            Ok(jobs) if jobs.is_empty() => {
                println!("No scheduled jobs.");
                0
            }
            Ok(jobs) => {
                for job in jobs {
                    let state = if job.enabled { "active" } else { "paused" };
                    let label = if job.name.is_empty() {
                        job.prompt.chars().take(50).collect()
                    } else {
                        job.name.clone()
                    };
                    println!(
                        "{}  {state:<7} {:<22} next {:<17} last {:<7} {label}",
                        job.id,
                        job.schedule_display,
                        local_when(job.next_run_at),
                        job.last_status.as_deref().unwrap_or("-"),
                    );
                }
                0
            }
        },
        CronCommand::Add { schedule, prompt, name, deliver, repeat, skill, script } => {
            let new = NewJob {
                prompt,
                schedule,
                name: name.unwrap_or_default(),
                deliver,
                repeat: repeat.map(serde_json::Value::from).unwrap_or(serde_json::Value::Null),
                skills: skill,
                script,
                ..NewJob::default()
            };
            match store.create(new, now) {
                Ok(job) => {
                    println!(
                        "Scheduled {} ({}); next run {}",
                        job.id,
                        job.schedule_display,
                        local_when(job.next_run_at)
                    );
                    0
                }
                Err(e) => print_error(format!("Not scheduled: {e}")),
            }
        }
        CronCommand::History { job_id } => {
            let entries = CronHistory::new(&store.directory).list(job_id.as_deref());
            for entry in &entries {
                println!(
                    "{}  {:<7} {:.3}s {}",
                    entry["job_id"].as_str().unwrap_or("?"),
                    entry["status"].as_str().unwrap_or("?"),
                    entry["duration_seconds"].as_f64().unwrap_or(0.0),
                    entry["output_path"].as_str().unwrap_or("-"),
                );
            }
            if entries.is_empty() {
                println!("No cron execution history.");
            }
            0
        }
        CronCommand::Pause { job_id } => apply(store.pause(&job_id).map(|_| ()), &job_id, "paused"),
        CronCommand::Resume { job_id } => apply(store.resume(&job_id, now).map(|_| ()), &job_id, "resumed"),
        CronCommand::Run { job_id } => {
            apply(store.trigger(&job_id, now).map(|_| ()), &job_id, "due on the next tick")
        }
        CronCommand::Remove { job_id } => {
            let removed = store.remove(&job_id).and_then(|found| {
                if found { Ok(()) } else { Err(clite_cron::JobError(format!("no job with id {job_id:?}"))) }
            });
            apply(removed, &job_id, "removed")
        }
        CronCommand::Tick => {
            let options = TickOptions::from_config(&config);
            if options.enabled {
                let changed = clite_cron::integrity::enforce_for_home(&paths, &config, None, now).await;
                if !changed.is_empty() {
                    println!("Not run: crucial code changed since it was sealed (see clite-rust integrity).");
                    return Ok(1);
                }
            }
            let runner = AgentRunner::new(paths.clone(), global);
            let stop = CancellationToken::new();
            crate::gateway::stop_on_signal(stop.clone());
            let outcomes = clite_cron::tick(&store, &runner, None, &options, now, &stop).await;
            for o in &outcomes {
                let error = o["error"]
                    .as_str()
                    .filter(|e| !e.is_empty())
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default();
                println!(
                    "{}: {}{error}",
                    o["job_id"].as_str().unwrap_or("?"),
                    o["status"].as_str().unwrap_or("?")
                );
            }
            if outcomes.is_empty() {
                println!("Nothing was due.");
            }
            i32::from(!outcomes.iter().all(|o| o["status"] == "ok"))
        }
        CronCommand::Daemon { interval } => {
            let mut scheduler =
                Scheduler::new(paths.clone(), Arc::new(AgentRunner::new(paths, global)), None);
            scheduler.interval = clite_core::seconds(interval.max(1.0));
            println!("Cron scheduler running (checking every {interval:.0}s). Ctrl+C to stop.");
            let stop = CancellationToken::new();
            crate::gateway::stop_on_signal(stop.clone());
            scheduler.run(stop).await;
            0
        }
        CronCommand::Watchdog => {
            let channels = clite_cron::channels::Channels::for_home(&paths, &config);
            let problems = channels.watchdog(now).await;
            if problems.is_empty() {
                println!("All good: the schedulers tick and the operator can be reached.");
                0
            } else {
                for problem in &problems {
                    println!("Problem: {problem}");
                }
                1
            }
        }
        CronCommand::Calibration { bins } => {
            let dir = clite_cron::cron_dir(&paths).join("autonomy");
            let report = clite_cron::metacog::calibration_report(&dir, bins.clamp(1, 20));
            if report["n"].as_u64().unwrap_or(0) == 0 {
                println!("No assessed task has finished yet.");
            } else {
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
            }
            0
        }
        CronCommand::Ideas => {
            let dir = clite_cron::cron_dir(&paths).join("autonomy");
            match clite_cron::ideas::last_night(&dir, 0.0) {
                None => println!("No overnight ideas yet."),
                Some(night) => {
                    let at = night.get("at").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
                    let considered = night.get("considered").and_then(serde_json::Value::as_u64).unwrap_or(0);
                    println!("{}: {considered} considered", local_when(Some(at)));
                    if let Some(reason) =
                        night.get("reason").and_then(serde_json::Value::as_str).filter(|r| !r.is_empty())
                    {
                        println!("  {reason}");
                    }
                    for idea in
                        night.get("proposed").and_then(serde_json::Value::as_array).into_iter().flatten()
                    {
                        let field = |k: &str| {
                            idea.get(k).and_then(serde_json::Value::as_str).unwrap_or("").to_string()
                        };
                        println!("  {}  {} ({})", field("id"), field("title"), field("why"));
                    }
                }
            }
            0
        }
        CronCommand::Lessons { query } => {
            let Some(memory) = clite_cron::memory::open_memory(&paths, &config) else {
                println!("The memory vault is off or could not be opened: no lessons.");
                return Ok(0);
            };
            let lessons = match query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
                Some(q) => memory.search(q, &["lesson"], 20, now),
                None => memory.items(&["lesson"], 200, now),
            };
            if lessons.is_empty() {
                println!("No lessons yet.");
            }
            for lesson in lessons {
                println!("#{} [{}] {}", lesson.id, lesson.label.trim(), lesson.text);
            }
            0
        }
        CronCommand::Watch { add, threshold, remove } => {
            let home = clite_cron::Autonomy::for_home(&paths, &config);
            let store = clite_cron::watches::WatchStore::for_home(&home);
            if let Some(query) = add {
                return Ok(match store.add(&query, threshold, now) {
                    Ok(watch) => {
                        println!(
                            "Watching for: {} (id {})",
                            watch["query"].as_str().unwrap_or(""),
                            watch["id"].as_str().unwrap_or("")
                        );
                        0
                    }
                    Err(e) => print_error(e),
                });
            }
            if let Some(id) = remove {
                return Ok(if store.remove(&id) {
                    println!("{id}: removed");
                    0
                } else {
                    print_error(format!("no watch {id}"))
                });
            }
            let watches = store.list();
            if watches.is_empty() {
                println!("No watches. Add one with --add \"what to look for\".");
            }
            for w in &watches {
                let hits = w["hits"].as_array().map_or(0, Vec::len);
                println!(
                    "  {}  {:<40}  threshold {:.2}  {hits} hit(s)",
                    w["id"].as_str().unwrap_or(""),
                    w["query"].as_str().unwrap_or(""),
                    w["threshold"].as_f64().unwrap_or(0.0)
                );
            }
            for hit in store.recent_hits(now).iter().take(10) {
                println!("  {}  [{}] {}", local_when(Some(hit.at)), hit.query, hit.passage);
            }
            0
        }
        CronCommand::Initiative { silence, unsilence } => {
            let state = clite_cron::initiative::InitiativeState::for_home(&paths);
            let not_saved = || Ok(print_error(format!("{} could not be written", state.path().display())));
            if unsilence {
                if !state.resume() {
                    return not_saved();
                }
                println!("C-lite may start conversations again.");
                return Ok(0);
            }
            if let Some(duration) = silence {
                let until = match duration.trim() {
                    "off" | "" => None,
                    text => match clite_cron::initiative::parse_duration(text) {
                        Some(seconds) => Some(now + seconds),
                        None => return Ok(print_error(format!("not a duration: {text}"))),
                    },
                };
                if !state.silence(until) {
                    return not_saved();
                }
                match until {
                    Some(at) => println!("No conversations started until {}.", local_when(Some(at))),
                    None => println!("No conversations started until resumed."),
                }
                return Ok(0);
            }
            let data = state.read();
            let settings = clite_cron::initiative::InitiativeSettings::from_config(&config);
            let habits = if settings.learn_habits {
                clite_cron::habits::HabitStore::new(&state.directory).refresh(
                    &paths.state_db(),
                    &data,
                    now,
                    &settings.timezone,
                    false,
                )
            } else {
                clite_cron::habits::Habits::default()
            };
            let settings = settings.with_habits(&habits);
            match clite_cron::initiative::blocked_reason(now, &data, &settings) {
                Some(reason) => println!("Not starting a conversation now: {reason}"),
                None => println!("May start a conversation when something is worth it."),
            }
            let home = clite_cron::Autonomy::for_home(&paths, &config);
            let topics = clite_cron::initiative::gather_topics(&home, &settings, now, &data);
            if settings.learn_habits {
                if let Some(until) = habits.wait_until(now, &settings.timezone) {
                    println!(
                        "The user is rarely around at this hour: a question waits until {}.",
                        local_when(Some(until))
                    );
                }
                for line in habits.summary(now, &settings.timezone) {
                    println!("{line}");
                }
            }
            println!(
                "Tension {:.2} (asks from {:.2}) from {} topic(s).",
                clite_cron::initiative::tension_with(&topics, &habits),
                settings.tension_threshold,
                topics.len()
            );
            for entry in data["asked"].as_array().into_iter().flatten().rev().take(10) {
                let at = entry["at"].as_f64();
                let answered =
                    if entry.get("answered_at").is_some_and(|v| !v.is_null()) { "answered" } else { "-" };
                println!("  {}  {answered:<8} {}", local_when(at), entry["text"].as_str().unwrap_or(""));
            }
            0
        }
    })
}

fn apply(result: Result<(), clite_cron::JobError>, job_id: &str, done: &str) -> i32 {
    match result {
        Ok(()) => {
            println!("{job_id}: {done}");
            0
        }
        Err(e) => print_error(e),
    }
}

/// `clite-rust goals ...`.
pub fn goals(paths: &Paths, config: &Config, action: GoalsCommand) -> i32 {
    let store = GoalStore::for_home(paths, config);
    let now = clite_cron::now();
    let hours = clite_cron::goals::hours_text;
    match action {
        GoalsCommand::List => {
            let goals = store.list(None);
            if goals.is_empty() {
                println!("No goals. Add one: clite-rust goals add \"Keep every VPS healthy\" --every 1d");
                return 0;
            }
            for g in goals {
                println!(
                    "{}  {:<7} every {}h  next {}  {}  - {}",
                    g.id,
                    g.status,
                    hours(g.every_hours),
                    local_when(g.next_review_at),
                    g.title.chars().take(50).collect::<String>(),
                    g.latest_progress().chars().take(70).collect::<String>(),
                );
            }
            0
        }
        GoalsCommand::Add { title, description, every } => {
            match clite_cron::goals::parse_every(&every)
                .and_then(|h| store.add(&title, description.as_deref().unwrap_or(""), h, "cli", now))
            {
                Ok(goal) => {
                    println!(
                        "{}: added; first review on the next scheduler tick (autonomy.enabled must be on)",
                        goal.id
                    );
                    0
                }
                Err(e) => print_error(e),
            }
        }
        GoalsCommand::Show { goal_id } => {
            let Some(g) = store.get(&goal_id) else { return print_error(format!("no goal {goal_id:?}")) };
            println!("{}  {}  ({}, every {}h)", g.id, g.title, g.status, hours(g.every_hours));
            if !g.description.is_empty() {
                println!("{}", g.description);
            }
            println!(
                "reviews: {}, last {}, next {}",
                g.reviews,
                local_when(g.last_review_at),
                local_when(g.next_review_at)
            );
            for entry in &g.progress {
                println!("  {}  {}", local_when(Some(entry.at)), entry.note);
            }
            if let Some(note) = g.done_note.as_deref().filter(|n| !n.is_empty()) {
                println!("done: {note}");
            }
            0
        }
        GoalsCommand::Pause { goal_id } => report(store.pause(&goal_id, "cli", now)),
        GoalsCommand::Resume { goal_id } => report(store.resume(&goal_id, "cli", now)),
        GoalsCommand::Done { goal_id } => report(store.finish(&goal_id, "", "cli", now)),
        GoalsCommand::Remove { goal_id } => match store.remove(&goal_id, "cli", now) {
            Ok(g) => {
                println!("{}: removed", g.id);
                0
            }
            Err(e) => print_error(e),
        },
    }
}

fn report(result: Result<clite_cron::Goal, clite_cron::GoalError>) -> i32 {
    match result {
        Ok(g) => {
            println!("{}: {}", g.id, g.status);
            0
        }
        Err(e) => print_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_global() -> GlobalArgs {
        GlobalArgs { provider: Some("mock".into()), ..GlobalArgs::default() }
    }

    #[tokio::test]
    async fn the_agent_runner_answers_with_the_mock_provider() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let mut runner = AgentRunner::new(paths.clone(), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let result = runner
            .run(RunRequest {
                id: "abcd1234".into(),
                label: "nightly check".into(),
                prompt: "hello from cron".into(),
                inactivity_timeout: Duration::from_secs(60),
                ..RunRequest::default()
            })
            .await
            .unwrap();
        assert!(result.completed, "{result:?}");
        assert!(result.text.contains("hello from cron"), "{}", result.text);
        let session = result.session_id.unwrap();
        let db = clite_state::SessionDb::open(&paths.state_db()).unwrap();
        let info = db.get_session(&session).unwrap().unwrap();
        assert_eq!((info.source.as_str(), info.title.as_str()), ("cron", "nightly check"));
    }

    #[tokio::test]
    async fn an_unattended_run_never_gets_past_plan_mode() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        std::fs::write(paths.config_file(), "approvals:\n  mode: plan\n").unwrap();
        let mut runner = AgentRunner::new(paths.clone(), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let marker = dir.path().join("made-by-the-run");
        let prompt =
            format!("!terminal {}", serde_json::json!({"command": format!("touch {}", marker.display())}));
        let result = runner
            .run_with(
                RunRequest {
                    id: "plan".into(),
                    label: "plan".into(),
                    prompt,
                    toolsets: Some(vec!["terminal".into()]),
                    inactivity_timeout: Duration::from_secs(60),
                    ..RunRequest::default()
                },
                Arc::new(clite_core::approval::ApproveAll),
            )
            .await
            .unwrap();
        assert!(!marker.exists(), "plan mode let a command run: {result:?}");
        let refused = result
            .tools
            .iter()
            .find(|t| t.name == "terminal")
            .unwrap_or_else(|| panic!("the terminal was not called: {result:?}"));
        assert!(refused.result_head.contains("plan"), "{}", refused.result_head);
    }

    struct SkipTerminal(std::sync::Mutex<Vec<String>>);

    impl clite_core::approval::ToolGate for SkipTerminal {
        fn before(&self, name: &str, _args: &serde_json::Value) -> Option<String> {
            (name == "terminal").then(|| "Already done in run 1 of this task".to_string())
        }
        fn after(&self, name: &str, _args: &serde_json::Value, _result: &str) {
            self.0.lock().unwrap().push(name.to_string());
        }
    }

    #[tokio::test]
    async fn the_run_gate_can_skip_a_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut runner = AgentRunner::new(Paths::at(dir.path()), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let marker = dir.path().join("made-twice");
        let gate = Arc::new(SkipTerminal(std::sync::Mutex::new(Vec::new())));
        let prompt =
            format!("!terminal {}", serde_json::json!({"command": format!("touch {}", marker.display())}));
        let result = runner
            .run_with(
                RunRequest {
                    id: "gate".into(),
                    label: "gate".into(),
                    prompt,
                    toolsets: Some(vec!["terminal".into()]),
                    inactivity_timeout: Duration::from_secs(60),
                    gate: Some(clite_cron::scheduler::RunGate(gate.clone())),
                    ..RunRequest::default()
                },
                Arc::new(clite_core::approval::ApproveAll),
            )
            .await
            .unwrap();
        assert!(!marker.exists());
        assert!(result.tools[0].result_head.contains("Already done in run 1"), "{result:?}");
        assert!(gate.0.lock().unwrap().is_empty()); // a skipped call is not reported as made
    }

    #[tokio::test]
    async fn side_calls_answer_with_the_mock_provider() {
        let dir = tempfile::tempdir().unwrap();
        let runner = AgentRunner::new(Paths::at(dir.path()), &mock_global());
        let side = runner.side_model().unwrap();
        let reply = side.complete("critic", "judge this answer", 50, 0.0).await.unwrap();
        assert!(reply.text.contains("judge this answer"), "{reply:?}");
        assert!(reply.tokens > 0);
    }

    #[tokio::test]
    async fn a_stalled_run_is_interrupted_by_the_watchdog() {
        let dir = tempfile::tempdir().unwrap();
        let mut runner = AgentRunner::new(Paths::at(dir.path()), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let started = Instant::now();
        let result = runner
            .run(RunRequest {
                id: "slow".into(),
                label: "slow".into(),
                prompt: "!sleep 30".into(),
                inactivity_timeout: Duration::from_millis(300),
                ..RunRequest::default()
            })
            .await
            .unwrap();
        assert!(!result.completed);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test]
    async fn a_run_that_is_told_to_stop_ends_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut runner = AgentRunner::new(Paths::at(dir.path()), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let request = RunRequest {
            id: "stop".into(),
            prompt: "!sleep 30".into(),
            inactivity_timeout: Duration::from_secs(60),
            ..RunRequest::default()
        };
        let started = Instant::now();
        let (cancel, soon) = (request.cancel.clone(), request.clone());
        let (result, ()) = tokio::join!(runner.run(soon), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        });
        let result = result.unwrap();
        assert!(result.interrupted && !result.completed, "{result:?}");
        assert!(started.elapsed() < STOP_GRACE);
        // Told before it began, it makes no session at all.
        let result = runner.run(request).await.unwrap();
        assert!(result.interrupted && result.session_id.is_none(), "{result:?}");
    }

    #[tokio::test]
    async fn a_tick_runs_a_job_end_to_end_with_the_mock_provider() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let store = JobStore::new(clite_cron::cron_dir(&paths), "UTC");
        let now = clite_cron::now();
        let job = store
            .create(
                NewJob { prompt: "status report please".into(), schedule: "30m".into(), ..NewJob::default() },
                now,
            )
            .unwrap();
        store.trigger(&job.id, now).unwrap();
        let mut runner = AgentRunner::new(paths.clone(), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let stop = CancellationToken::new();
        let outcomes = clite_cron::tick(&store, &runner, None, &TickOptions::default(), now, &stop).await;
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0]["status"], "ok", "{}", outcomes[0]);
        let stored = store.get(&job.id).unwrap().unwrap();
        let text = std::fs::read_to_string(stored.last_output.unwrap()).unwrap();
        assert!(text.contains("status report please"));
    }

    fn autonomy_home(dir: &std::path::Path) -> (Paths, Config) {
        let paths = Paths::at(dir);
        let yaml = "autonomy:\n  enabled: true\n  assess: false\n  critic: false\n  lessons: false\n  \
                    proposals: false\n  daily_digest: false\n  morning_brief: false\n";
        std::fs::write(paths.config_file(), yaml).unwrap();
        let config = Config::load(&paths.config_file()).unwrap();
        (paths, config)
    }

    #[tokio::test]
    async fn a_goal_review_runs_on_the_autonomous_loop_with_the_mock_provider() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, config) = autonomy_home(dir.path());
        let now = clite_cron::now();
        let goals = GoalStore::for_home(&paths, &config);
        let goal =
            goals.add("Keep backups fresh", "every host has a backup from today", 6.0, "cli", now).unwrap();
        let mut runner = AgentRunner::new(paths.clone(), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        // The cron tick leaves goals alone: their reviews are tasks of the autonomous loop.
        let store = JobStore::for_home(&paths, &config);
        let (options, stop) = (TickOptions::from_config(&config), CancellationToken::new());
        assert!(clite_cron::tick(&store, &runner, None, &options, now, &stop).await.is_empty());
        let ctx = clite_cron::LoopContext::for_home(&paths, &config, Arc::new(runner), None);
        let outcomes = clite_cron::autonomy_tick(&ctx, false).await;
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0]["status"], "done", "{}", outcomes[0]);
        let task = ctx.home.queue.get(outcomes[0]["task_id"].as_str().unwrap()).unwrap();
        assert_eq!(task["source"], "goal");
        assert_eq!(task["goal"], goal.id.as_str());
        let after = goals.get(&goal.id).unwrap();
        assert_eq!(after.reviews, 1);
        assert!(after.next_review_at.unwrap() > now);
        assert!(clite_cron::autonomy_tick(&ctx, false).await.is_empty()); // not due again yet
    }

    #[tokio::test]
    async fn agent_task_in_an_autonomous_run_queues_a_child_with_the_mock_provider() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, _config) = autonomy_home(dir.path());
        let queue = clite_cron::tasks::TaskQueue::for_home(&paths);
        let parent =
            queue.add(clite_cron::tasks::NewTask::new("Audit the repo"), clite_cron::now()).unwrap().unwrap();
        let parent_id = clite_cron::tasks::id(&parent).to_string();
        let mut runner = AgentRunner::new(paths.clone(), &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let args = serde_json::json!({"action": "add", "prompt": "Fix lint errors", "title": "lint"});
        let result = runner
            .run(RunRequest {
                id: parent_id.clone(),
                label: "audit".into(),
                prompt: format!("!agent_task {args}"),
                toolsets: Some(vec!["autonomy".into()]),
                task_id: Some(parent_id.clone()),
                inactivity_timeout: Duration::from_secs(60),
                ..RunRequest::default()
            })
            .await
            .unwrap();
        assert!(result.completed, "{result:?}");
        let child = queue
            .list(None)
            .into_iter()
            .find(|t| clite_cron::tasks::text(t, "title") == "lint")
            .unwrap_or_else(|| panic!("no child queued: {result:?}"));
        assert_eq!(clite_cron::tasks::text(&child, "parent_id"), parent_id);
        assert_eq!(clite_cron::tasks::int(&child, "depth"), 1);
        // The run's session is no longer tied to the task once it ends.
        assert_eq!(clite_cron::autonomy::task_of_session(result.session_id.as_deref().unwrap()), None);
        // Goals stay the user's: the same run cannot add one.
        let goal = serde_json::json!({"action": "goal_add", "title": "x"});
        let refused = runner
            .run(RunRequest {
                id: parent_id.clone(),
                label: "audit".into(),
                prompt: format!("!agent_task {goal}"),
                toolsets: Some(vec!["autonomy".into()]),
                task_id: Some(parent_id),
                inactivity_timeout: Duration::from_secs(60),
                ..RunRequest::default()
            })
            .await
            .unwrap();
        assert!(refused.tools[0].result_head.contains("not from an unattended run"), "{refused:?}");
    }

    #[test]
    fn skill_messages_load_installed_skills() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let skill = paths.skills_dir().join("disks");
        std::fs::create_dir_all(skill.join("references")).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: disks\ndescription: Check disks\n---\nRun df -h.\n",
        )
        .unwrap();
        std::fs::write(skill.join("references").join("notes.md"), "x").unwrap();
        let mut runner = AgentRunner::new(paths, &mock_global());
        runner.cwd = Some(dir.path().to_path_buf());
        let message = runner.skill_message("disks").unwrap();
        assert!(message.starts_with("[The user invoked the \"disks\" skill."));
        assert!(message.contains("Run df -h."));
        assert!(message.contains("- references/notes.md"));
        assert!(runner.skill_message("nope").is_none());
    }
}
