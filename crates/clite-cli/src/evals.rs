//! `clite-rust eval ...` and `clite-rust evolve ...` (ports of `cli/subcommands/eval.py` and
//! `evolve.py`), the runner that drives a fresh unattended agent through an eval case, and
//! the steps of `evolve code` (the agent patching its own source in a worktree, see
//! [`clite_memory::evolve_code`]): the patching agent, `cargo test`, and the eval suite run
//! by a binary built from the patched worktree.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clap::Subcommand;
use clite_agent::{Runtime, RuntimeOptions};
use clite_core::{
    AgentEvent, CancellationToken, ChatRequest, Config, EventSink, Message, Paths, RequestParams, StreamChunk,
};
use clite_memory::evals::{
    format_memory_report, format_retrieval_report, run_memory_benchmark, run_retrieval_benchmark,
};
use clite_memory::evolve::{self, Proposer, Rng, Search};
use clite_memory::evolve_code::{self, CodeSteps};
use clite_memory::suite::{self, AttemptRunner, Case, CaseResult, StepsOutcome};
use serde_json::Value;

use crate::cli::GlobalArgs;

#[derive(Debug, Clone, Subcommand)]
pub enum EvalAction {
    /// List the eval suites.
    List,
    /// Run a suite and save the result.
    Run {
        #[arg(default_value = "core")]
        suite: String,
        /// Only this case id (repeatable).
        #[arg(long = "case")]
        case: Vec<String>,
        /// Only cases of this domain (repeatable).
        #[arg(long = "domain")]
        domain: Vec<String>,
        /// Run every case this many times.
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// Print the run as one `CLITE_EVAL_JSON=` line and save nothing (how `evolve code`
        /// measures a patched build).
        #[arg(long, hide = true)]
        emit_json: bool,
    },
    /// List saved runs.
    History {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Compare two saved runs per domain.
    Compare {
        /// Run file name or prefix.
        before: String,
        #[arg(default_value = "latest")]
        after: String,
    },
    /// Benchmark memory search (offline).
    Retrieval {
        /// A dataset YAML instead of the bundled one.
        #[arg(long)]
        dataset: Option<std::path::PathBuf>,
    },
    /// Does memory stay true over months of changes (offline).
    Memory {
        /// A scenario YAML instead of the bundled one.
        #[arg(long)]
        dataset: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum EvolveAction {
    /// Evaluate the baseline and propose new variants.
    Run {
        #[arg(default_value = "core")]
        suite: String,
        #[arg(long, default_value_t = 3)]
        generations: u32,
        /// Repeats per evaluation (promotion needs 2 or more).
        #[arg(long, default_value_t = 2)]
        repeat: u32,
    },
    /// The archive of variants.
    List,
    /// A variant in full, with its promotion gates.
    Show { variant_id: String },
    /// Apply a variant to your setup (gated).
    Promote { variant_id: String },
    /// Undo a promotion.
    Rollback { variant_id: String },
    /// Let the agent patch its own code in a worktree of the clite-rust checkout (opt-in:
    /// evolve.code_enabled).
    Code {
        #[arg(default_value = "core")]
        suite: String,
        /// The archived run to improve on (default: the suite's baseline).
        #[arg(long)]
        baseline: Option<String>,
        #[arg(long, default_value_t = 2)]
        repeat: u32,
    },
    /// Commit a gate-passing code patch to a local branch for review.
    Export { variant_id: String },
}

// ── the attempt runner ───────────────────────────────────────────────────────────────────

/// Drives a fresh agent on the headless `cron` platform through a case's steps: nobody
/// answers questions and every approval is refused, exactly like the unattended runs an eval
/// measures. A step marked `new_session` starts a new session in the same throwaway home.
pub struct AgentAttempt {
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The user's home, for the labels of the saved run.
    pub home: Paths,
}

impl AgentAttempt {
    pub fn new(paths: &Paths, global: &GlobalArgs) -> Self {
        AgentAttempt { provider: global.provider.clone(), model: global.model.clone(), home: paths.clone() }
    }
}

/// What a session spent, read before it is replaced.
fn settle(runtime: &Runtime, outcome: &mut StepsOutcome) {
    outcome.cost_usd += runtime.cost_usd().unwrap_or(0.0);
    outcome.api_calls += runtime.api_call_total();
}

#[async_trait]
impl AttemptRunner for AgentAttempt {
    async fn run_steps(
        &self,
        case: &Case,
        attempt: u32,
        home: &Path,
        workspace: &Path,
    ) -> anyhow::Result<StepsOutcome> {
        let paths = Paths::at(home);
        let config = Config::load(&paths.config_file()).unwrap_or_default();
        let timeout = Duration::from_secs_f64(case.timeout.max(1.0));
        let mut outcome = StepsOutcome::default();
        let mut runtime: Option<Arc<Runtime>> = None;
        for (index, step) in case.steps.iter().enumerate() {
            if runtime.is_none() || step.new_session {
                if let Some(old) = runtime.take() {
                    settle(&old, &mut outcome);
                }
                let options = RuntimeOptions {
                    paths: paths.clone(),
                    config: config.clone(),
                    platform: "cron".into(),
                    provider: self.provider.clone(),
                    model: self.model.clone(),
                    toolsets: Some(case.toolsets.clone().unwrap_or_else(|| vec!["all".into()])),
                    cwd: Some(workspace.to_path_buf()),
                    yolo: false,
                    mode: None,
                    resume: None,
                    max_turns: Some(case.max_turns),
                };
                let fresh = Runtime::new(options, Arc::new(clite_core::approval::DenyAll)).await?;
                fresh.agent().set_title(&format!("eval {} #{attempt}", case.id));
                runtime = Some(fresh);
            }
            let current = runtime.clone().expect("a runtime");
            let (turn, tools) = watched_turn(&current, &step.prompt, timeout).await;
            outcome.tool_calls += tools;
            match turn {
                Ok(turn) => {
                    outcome.input_tokens += turn.usage.input_tokens;
                    outcome.output_tokens += turn.usage.output_tokens;
                    outcome.answer = turn.final_text.trim().to_string();
                    if turn.interrupted || turn.error.is_some() {
                        outcome.error = Some(turn.error.unwrap_or_else(|| "interrupted".into()));
                    }
                }
                Err(e) => {
                    outcome.error = Some(format!("step {}: {e:#}", index + 1));
                    break;
                }
            }
        }
        if let Some(last) = runtime {
            settle(&last, &mut outcome);
        }
        Ok(outcome)
    }

    fn labels(&self) -> (String, String) {
        let config = Config::load(&self.home.config_file()).unwrap_or_default();
        match clite_providers::resolve_route(
            &self.home,
            &config,
            self.provider.as_deref(),
            self.model.as_deref(),
        ) {
            Ok(route) => (route.model, route.provider),
            Err(_) => (self.model.clone().unwrap_or_default(), self.provider.clone().unwrap_or_default()),
        }
    }
}

/// One turn with a watchdog: interrupted after `timeout` without any activity. Returns the
/// outcome and the number of tool calls it made.
async fn watched_turn(
    runtime: &Arc<Runtime>,
    prompt: &str,
    timeout: Duration,
) -> (anyhow::Result<clite_agent::TurnOutcome>, u64) {
    let (events, mut rx) = EventSink::channel();
    let turn = {
        let runtime = runtime.clone();
        let prompt = prompt.to_string();
        tokio::spawn(async move { runtime.run_turn(prompt, events).await })
    };
    tokio::pin!(turn);
    let check = (timeout / 4).max(Duration::from_millis(10));
    let mut last = Instant::now();
    let mut tools = 0;
    let result = loop {
        tokio::select! {
            done = &mut turn => break done,
            event = rx.recv() => {
                if let Some(event) = event {
                    if matches!(event, AgentEvent::ToolStart { .. }) {
                        tools += 1;
                    }
                    if !matches!(event, AgentEvent::Usage { .. }) {
                        last = Instant::now();
                    }
                }
            }
            _ = tokio::time::sleep(check) => {
                if last.elapsed() > timeout {
                    runtime.interrupt();
                    match tokio::time::timeout(Duration::from_secs(30), &mut turn).await {
                        Ok(done) => break done,
                        Err(_) => return (Err(anyhow::anyhow!("no activity for {}s", timeout.as_secs())), tools),
                    }
                }
            }
        }
    };
    // Events sent just before the turn ended.
    while let Ok(event) = rx.try_recv() {
        if matches!(event, AgentEvent::ToolStart { .. }) {
            tools += 1;
        }
    }
    (result.map_err(anyhow::Error::from).and_then(|r| r), tools)
}

/// Asks the model named by `auxiliary.evolve` (default: the main route) for a variant.
pub struct ModelProposer {
    pub paths: Paths,
    pub config: Config,
}

#[async_trait]
impl Proposer for ModelProposer {
    async fn ask(&self, prompt: &str) -> anyhow::Result<String> {
        let provider = self.config.get_str("auxiliary.evolve.provider");
        let provider = Some(provider.trim()).filter(|p| !p.is_empty() && *p != "main");
        let model = self.config.get_str("auxiliary.evolve.model");
        let model = Some(model.trim()).filter(|m| !m.is_empty());
        let route = clite_providers::resolve_route(&self.paths, &self.config, provider, model)?;
        let built = clite_providers::build_provider(&self.paths, &self.config, &route)?;
        let request = ChatRequest {
            model: route.model.clone(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            params: RequestParams {
                max_tokens: Some(2500),
                temperature: Some(0.7),
                timeout_secs: 180.0,
                ..Default::default()
            },
        };
        let noop = |_c: StreamChunk| {};
        let response = built.complete(&request, &noop, &CancellationToken::new()).await?;
        Ok(response.content.unwrap_or_default())
    }
}

// ── eval ─────────────────────────────────────────────────────────────────────────────────

fn pct(value: f64) -> String {
    format!("{:5.1}%", value * 100.0)
}

fn commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A run's summary as `eval run` prints it.
pub fn format_summary(summary: &Value) -> String {
    let f = |key: &str| summary[key].as_f64().unwrap_or(0.0);
    let n = |key: &str| summary[key].as_u64().unwrap_or(0);
    let spread = f("spread");
    let mut lines = vec![format!(
        "\nPass rate {} over {} attempts{}",
        pct(f("pass_rate")),
        n("attempts"),
        if spread > 0.0 { format!(" (spread between repeats {})", pct(spread)) } else { String::new() }
    )];
    for group in ["by_domain", "by_horizon"] {
        let cells: Vec<String> = summary[group]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| format!("{k} {}", pct(v.as_f64().unwrap_or(0.0))))
            .collect();
        lines.push(format!("  {}", cells.join("  ")));
    }
    lines.push(format!(
        "  tokens in/out {}/{}  cost ${:.4}  time {:.0}s",
        commas(n("input_tokens")),
        commas(n("output_tokens")),
        f("cost_usd"),
        f("duration")
    ));
    let per_case = format!("  · per case {} tokens", commas(n("tokens_per_case")));
    lines.push(match summary["tokens_per_success"].as_u64() {
        Some(tokens) => format!(
            "  per success: {} tokens, ${:.5} {per_case}",
            commas(tokens),
            summary["cost_per_success"].as_f64().unwrap_or(0.0)
        ),
        None => format!("  per success: - (nothing passed) {per_case}"),
    });
    lines.join("\n")
}

/// One finished attempt as `eval run` prints it.
pub fn format_result(result: &CaseResult) -> String {
    let mark = if result.passed { "PASS" } else { "FAIL" };
    let reason = result
        .error
        .clone()
        .or_else(|| result.checks.iter().find(|c| !c.passed).map(|c| c.detail.clone()))
        .unwrap_or_default();
    format!(
        "[{mark}] #{} {:<34} {:6.1}s  {}",
        result.attempt,
        result.case_id,
        result.duration,
        reason.chars().take(80).collect::<String>()
    )
}

fn suites_listing(paths: &Paths) -> Vec<String> {
    suite::available_suites(paths)
        .keys()
        .map(|name| match suite::load_suite(paths, name) {
            Ok(cases) => {
                let mut domains: Vec<&str> = cases.iter().map(|c| c.domain.as_str()).collect();
                domains.sort();
                domains.dedup();
                format!("{name:<16} {:>3} cases  {}", cases.len(), domains.join(", "))
            }
            Err(e) => format!("{name:<16} (broken: {e})"),
        })
        .collect()
}

/// `clite-rust eval ...`.
pub async fn eval(paths: &Paths, global: &GlobalArgs, action: Option<EvalAction>) -> i32 {
    match action.unwrap_or(EvalAction::List) {
        EvalAction::List => {
            for line in suites_listing(paths) {
                println!("{line}");
            }
            0
        }
        EvalAction::Run { suite: name, case, domain, repeat, emit_json: true } => {
            let runner = AgentAttempt::new(paths, global);
            match run_for_json(paths, &runner, &name, &case, &domain, repeat).await {
                Ok(line) => {
                    println!("{line}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        EvalAction::Run { suite: name, case, domain, repeat, .. } => {
            let runner = AgentAttempt::new(paths, global);
            match run(paths, &runner, &name, &case, &domain, repeat, &mut |line| println!("{line}")).await {
                Ok(code) => code,
                Err(e) => {
                    println!("{e}");
                    1
                }
            }
        }
        EvalAction::History { limit } => {
            let runs = suite::list_runs(paths);
            if runs.is_empty() {
                println!("No eval runs saved yet. Start with: clite-rust eval run core");
                return 0;
            }
            for path in runs.iter().skip(runs.len().saturating_sub(limit)) {
                let data: Value = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or(Value::Null);
                let summary = &data["summary"];
                println!(
                    "{:<60} {}  ${:.4}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    pct(summary["pass_rate"].as_f64().unwrap_or(0.0)),
                    summary["cost_usd"].as_f64().unwrap_or(0.0)
                );
            }
            0
        }
        EvalAction::Compare { before, after } => {
            let loaded =
                suite::load_run(paths, &before).and_then(|b| Ok((b, suite::load_run(paths, &after)?)));
            let (before, after) = match loaded {
                Ok(pair) => pair,
                Err(e) => {
                    println!("{e}");
                    return 1;
                }
            };
            println!("{:<28} {:>8} {:>8} {:>8}", "", "before", "after", "delta");
            for (label, x, y, delta) in suite::compare(&before, &after) {
                let sign = if delta > 0.0 { "+" } else { "" };
                println!("{label:<28} {:>8} {:>8} {sign}{:6.1}", pct(x), pct(y), delta * 100.0);
            }
            0
        }
        EvalAction::Retrieval { dataset } => {
            let dimensions = Config::load(&paths.config_file())
                .ok()
                .and_then(|c| c.get_u64("embeddings.hash_dimensions"))
                .unwrap_or(256) as usize;
            match run_retrieval_benchmark(dataset.as_deref(), Some(&paths.home), dimensions) {
                Ok(report) => {
                    println!("{}", format_retrieval_report(&report));
                    0
                }
                Err(e) => {
                    println!("{e}");
                    1
                }
            }
        }
        EvalAction::Memory { dataset } => match run_memory_benchmark(dataset.as_deref(), Some(&paths.home)) {
            Ok(report) => {
                println!("{}", format_memory_report(&report));
                i32::from(!report.failures.is_empty())
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
    }
}

/// `eval run`: the selected cases, each attempt reported as it ends, then the summary; the
/// run is saved under `<home>/evals/runs`.
pub async fn run(
    paths: &Paths,
    runner: &dyn AttemptRunner,
    name: &str,
    only_cases: &[String],
    only_domains: &[String],
    repeat: u32,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<i32, clite_memory::evals::EvalError> {
    let mut cases = suite::load_suite(paths, name)?;
    if !only_cases.is_empty() {
        cases.retain(|c| only_cases.contains(&c.id));
    }
    if !only_domains.is_empty() {
        cases.retain(|c| only_domains.contains(&c.domain));
    }
    if cases.is_empty() {
        out("No case matches.".into());
        return Ok(1);
    }
    out(format!("Running {} case(s) x {repeat} in isolated homes...", cases.len()));
    let run = {
        let mut show = |r: &CaseResult| out(format_result(r));
        suite::run_suite(&cases, name, repeat, &paths.home, runner, None, &mut show).await
    };
    let saved = suite::save_run(paths, &run)?;
    out(format_summary(&run.to_value()["summary"]));
    out(format!("\nSaved {}", saved.display()));
    Ok(0)
}

/// `eval run --emit-json`: the selected cases, nothing printed on the way and nothing saved;
/// the summary and results as one `CLITE_EVAL_JSON=` line (the Python build's `_EVAL_SCRIPT`).
pub async fn run_for_json(
    paths: &Paths,
    runner: &dyn AttemptRunner,
    name: &str,
    only_cases: &[String],
    only_domains: &[String],
    repeat: u32,
) -> Result<String, clite_memory::evals::EvalError> {
    let mut cases = suite::load_suite(paths, name)?;
    cases.retain(|c| only_cases.is_empty() || only_cases.contains(&c.id));
    cases.retain(|c| only_domains.is_empty() || only_domains.contains(&c.domain));
    if cases.is_empty() {
        return Err(clite_memory::evals::EvalError("No case matches.".into()));
    }
    let run = suite::run_suite(&cases, name, repeat, &paths.home, runner, None, &mut |_| {}).await;
    let data = run.to_value();
    Ok(format!(
        "{EVAL_JSON_PREFIX}{}",
        serde_json::json!({"summary": data["summary"], "results": data["results"]})
    ))
}

const EVAL_JSON_PREFIX: &str = "CLITE_EVAL_JSON=";

// ── evolve code ──────────────────────────────────────────────────────────────────────────

/// The real steps of `evolve code`: an agent on the headless `cron` platform with files and a
/// terminal, `cargo test --workspace`, and `eval run` by a binary built from the worktree.
pub struct AgentCodeSteps {
    pub paths: Paths,
    pub config: Config,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// The last lines of a command's output: stdout, or stderr when stdout is empty.
fn tail(output: &std::process::Output, lines: usize) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = if stdout.trim().is_empty() { stderr.trim() } else { stdout.trim() };
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// What `cargo test` said that matters: the failures and the totals (its own last lines are
/// the empty doc-test runs). The last line is always `N passed, M failed` when tests ran.
fn test_summary(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (mut passed, mut failed, mut runs) = (0u64, 0u64, 0);
    let mut notable = Vec::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("test result: ") {
            runs += 1;
            let words: Vec<&str> = rest.split([' ', ';', '.']).filter(|w| !w.is_empty()).collect();
            for pair in words.windows(2) {
                match pair[1] {
                    "passed" => passed += pair[0].parse::<u64>().unwrap_or(0),
                    "failed" => failed += pair[0].parse::<u64>().unwrap_or(0),
                    _ => {}
                }
            }
        } else if line.ends_with("FAILED") || line.contains("panicked") {
            notable.push(line.trim().to_string());
        }
    }
    if runs == 0 {
        return tail(output, 5);
    }
    let mut lines: Vec<String> = notable.split_off(notable.len().saturating_sub(4));
    lines.push(format!("{passed} passed, {failed} failed"));
    lines.join("\n")
}

impl AgentCodeSteps {
    fn cargo(&self, worktree: &Path, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new("cargo");
        command
            .args(args)
            .current_dir(worktree)
            .env("CARGO_TARGET_DIR", evolve_code::target_dir(&self.paths));
        command
    }
}

#[async_trait]
impl CodeSteps for AgentCodeSteps {
    async fn patch(&self, worktree: &Path, prompt: &str) -> anyhow::Result<String> {
        let steps = self.config.get_u64("evolve.code_max_steps").filter(|n| *n > 0).unwrap_or(40);
        let options = RuntimeOptions {
            paths: self.paths.clone(),
            config: self.config.clone(),
            platform: "cron".into(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            toolsets: Some(vec!["file".into(), "terminal".into()]),
            cwd: Some(worktree.to_path_buf()),
            yolo: false,
            // Never looser than normal, whatever approvals.mode says: with every approval
            // refused, dangerous commands (a push among them) and edits outside the worktree
            // are refused.
            mode: Some(clite_core::approval::PermissionMode::Normal),
            resume: None,
            max_turns: Some(u32::try_from(steps).unwrap_or(u32::MAX)),
        };
        let runtime = Runtime::new(options, Arc::new(clite_core::approval::DenyAll)).await?;
        runtime.agent().set_title("evolve: code patch");
        let (turn, _) = watched_turn(&runtime, prompt, Duration::from_secs(600)).await;
        let turn = turn?;
        match turn.error {
            Some(error) if turn.final_text.trim().is_empty() => Err(anyhow::anyhow!(error)),
            _ => Ok(turn.final_text.trim().to_string()),
        }
    }

    async fn unit_tests(&self, worktree: &Path) -> (bool, String) {
        let Ok(scratch) = tempfile::tempdir() else { return (false, "no temporary directory".into()) };
        // The tests get a throwaway home, never the user's.
        let mut command = self.cargo(worktree, &["test", "--workspace"]);
        command.env(clite_core::paths::HOME_ENV, scratch.path());
        let done =
            tokio::task::spawn_blocking(move || evolve_code::run_limited(command, evolve_code::TEST_TIMEOUT))
                .await;
        match done {
            Ok(Ok(Some(output))) => (output.status.success(), test_summary(&output)),
            Ok(Ok(None)) => (false, "the unit tests timed out".into()),
            Ok(Err(e)) => (false, format!("cargo could not run: {e}")),
            Err(e) => (false, format!("the unit tests stopped: {e}")),
        }
    }

    async fn patched_eval(
        &self,
        worktree: &Path,
        suite: &str,
        repeat: u32,
    ) -> Result<Value, clite_memory::evals::EvalError> {
        use clite_memory::evals::EvalError;
        let build = self.cargo(worktree, &["build", "-p", "clite-cli", "--bin", "clite-rust"]);
        let binary = evolve_code::target_dir(&self.paths)
            .join("debug")
            .join(format!("clite-rust{}", std::env::consts::EXE_SUFFIX));
        let mut eval = std::process::Command::new(&binary);
        eval.args(["eval", "run", suite, "--repeat", &repeat.to_string(), "--emit-json"]);
        if let Some(provider) = &self.provider {
            eval.args(["--provider", provider]);
        }
        if let Some(model) = &self.model {
            eval.args(["--model", model]);
        }
        // The same home as this process: config, credentials and the eval suites.
        eval.current_dir(worktree).env(clite_core::paths::HOME_ENV, &self.paths.home);
        let done = tokio::task::spawn_blocking(move || {
            match evolve_code::run_limited(build, evolve_code::TEST_TIMEOUT) {
                Ok(Some(output)) if output.status.success() => {}
                Ok(Some(output)) => return Err(format!("the patched build failed: {}", tail(&output, 5))),
                Ok(None) => return Err("the patched build timed out".into()),
                Err(e) => return Err(format!("cargo could not run: {e}")),
            }
            match evolve_code::run_limited(eval, evolve_code::TEST_TIMEOUT * 2) {
                Ok(Some(output)) => Ok(output),
                Ok(None) => Err("the patched eval timed out".into()),
                Err(e) => Err(format!("{}: {e}", binary.display())),
            }
        })
        .await
        .map_err(|e| EvalError(format!("the patched eval stopped: {e}")))?
        .map_err(EvalError)?;
        let stdout = String::from_utf8_lossy(&done.stdout);
        for line in stdout.lines().rev() {
            if let Some(data) = line.strip_prefix(EVAL_JSON_PREFIX) {
                return serde_json::from_str(data).map_err(|e| EvalError(format!("the patched eval: {e}")));
            }
        }
        let detail: String = {
            let text = tail(&done, 5);
            text.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect()
        };
        Err(EvalError(format!("the patched eval did not finish: {detail}")))
    }
}

/// The suite's baseline: the newest root run of `suite` with a score.
fn suite_baseline(paths: &Paths, suite: &str) -> Option<String> {
    evolve::load_archive(paths)
        .into_iter()
        .rfind(|e| {
            e["parent"].is_null()
                && e["suite"] == suite
                && e["summary"].as_object().is_some_and(|s| !s.is_empty())
        })
        .and_then(|e| e["id"].as_str().map(str::to_string))
}

/// The checkout `evolve code` and `evolve export` work on, said out loud; `None` (printed)
/// when there is none. Only looked up once code-level evolve is on.
fn announced_checkout(config: &Config) -> Result<Option<std::path::PathBuf>, String> {
    if !config.get_bool("evolve.code_enabled", false) {
        return Ok(None);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = evolve_code::repo_root(config, &cwd).map_err(|e| e.0)?;
    println!("Checkout: {}", root.display());
    Ok(Some(root))
}

/// `evolve code`: one patch, reported like the Python build.
#[allow(clippy::too_many_arguments)]
pub async fn evolve_code_command(
    paths: &Paths,
    config: &Config,
    steps: &dyn CodeSteps,
    root: Option<&Path>,
    suite: &str,
    baseline: Option<String>,
    repeat: u32,
    out: &mut dyn FnMut(String),
) -> i32 {
    let Some(baseline) = baseline.or_else(|| suite_baseline(paths, suite)) else {
        out(format!("No baseline for {suite}. Run first: clite-rust evolve run {suite} --generations 0"));
        return 1;
    };
    let entry = match evolve_code::evolve_code(paths, config, root, &baseline, suite, repeat, steps).await {
        Ok(entry) => entry,
        Err(e) => {
            out(e.0);
            return 1;
        }
    };
    out(evolve::entry_line(&entry));
    let touched: Vec<&str> =
        entry["paths"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !touched.is_empty() {
        out(format!("Touched: {}", touched.join(", ")));
    }
    if let Some(tests) = entry["tests"].as_str().filter(|t| !t.is_empty()) {
        out(format!("Tests: {}", tests.lines().last().unwrap_or_default()));
    }
    let evaluated = entry["status"] == "evaluated";
    if evaluated {
        let id = entry["id"].as_str().unwrap_or("?");
        out(format!(
            "Review: clite-rust evolve show {id}   ·   hand over for review: clite-rust evolve export {id}"
        ));
    }
    i32::from(!evaluated)
}

// ── evolve ───────────────────────────────────────────────────────────────────────────────

/// `clite-rust evolve ...`.
pub async fn evolve(
    paths: &Paths,
    config: &Config,
    global: &GlobalArgs,
    action: Option<EvolveAction>,
) -> i32 {
    let fail = |e: clite_memory::evals::EvalError| {
        println!("{e}");
        1
    };
    match action.unwrap_or(EvolveAction::List) {
        EvolveAction::Run { suite: name, generations, repeat } => {
            let cases = match suite::load_suite(paths, &name) {
                Ok(cases) => cases,
                Err(e) => return fail(e),
            };
            println!("Evolving on {name} ({} cases x {repeat}), {generations} generation(s)...", cases.len());
            let runner = AgentAttempt::new(paths, global);
            let proposer = ModelProposer { paths: paths.clone(), config: config.clone() };
            let search = Search { paths, cases: &cases, suite: &name, repeat, runner: &runner };
            let mut rng = Rng::from_time();
            let made = evolve::evolve(&search, config, generations, &proposer, &mut rng, &mut |e| {
                println!("{}", evolve::entry_line(e))
            })
            .await;
            if let Err(e) = made {
                return fail(e);
            }
            println!(
                "\nNothing is applied to your setup. Inspect with `clite-rust evolve show <id>`; apply with `clite-rust evolve promote <id>`."
            );
            0
        }
        EvolveAction::List => {
            let entries = evolve::load_archive(paths);
            if entries.is_empty() {
                println!("No variants yet. Start with: clite-rust evolve run core");
            }
            for entry in entries {
                println!("{}", evolve::entry_line(&entry));
            }
            0
        }
        EvolveAction::Show { variant_id } => match evolve::get_entry(paths, &variant_id) {
            Ok(entry) => {
                println!("{}", show_entry(paths, config, &entry));
                0
            }
            Err(e) => fail(e),
        },
        EvolveAction::Promote { variant_id } => match evolve::promote(paths, config, &variant_id) {
            Ok(entry) => {
                let id = entry["id"].as_str().unwrap_or("?");
                println!("Promoted {id}. Undo with: clite-rust evolve rollback {id}");
                0
            }
            Err(e) => fail(e),
        },
        EvolveAction::Rollback { variant_id } => match evolve::rollback(paths, config, &variant_id) {
            Ok(entry) => {
                println!(
                    "Rolled back {}: previous settings restored, its skills removed.",
                    entry["id"].as_str().unwrap_or("?")
                );
                0
            }
            Err(e) => fail(e),
        },
        EvolveAction::Code { suite: name, baseline, repeat } => {
            let root = match announced_checkout(config) {
                Ok(root) => root,
                Err(e) => {
                    println!("{e}");
                    return 1;
                }
            };
            let steps = AgentCodeSteps {
                paths: paths.clone(),
                config: config.clone(),
                provider: global.provider.clone(),
                model: global.model.clone(),
            };
            evolve_code_command(
                paths,
                config,
                &steps,
                root.as_deref(),
                &name,
                baseline,
                repeat,
                &mut |line| println!("{line}"),
            )
            .await
        }
        EvolveAction::Export { variant_id } => {
            let root = match announced_checkout(config) {
                Ok(root) => root,
                Err(e) => {
                    println!("{e}");
                    return 1;
                }
            };
            match evolve_code::export(paths, config, root.as_deref(), &variant_id) {
                Ok(branch) => {
                    println!("Committed to the local branch {branch}. Review with: git diff HEAD...{branch}");
                    println!("Nothing was merged or pushed.");
                    0
                }
                Err(e) => fail(e),
            }
        }
    }
}

/// A variant in full (without its run's results), with its promotion gates.
pub fn show_entry(paths: &Paths, config: &Config, entry: &Value) -> String {
    let mut shown = entry.clone();
    if let Some(map) = shown.as_object_mut() {
        map.remove("run");
    }
    let mut text = serde_json::to_string_pretty(&shown).unwrap_or_default();
    if !entry["parent"].is_null() && entry["status"] == "evaluated" {
        let gates = match evolve::baseline_for(paths, entry) {
            Ok(baseline) => {
                let problems = evolve::gate(entry, &baseline, config);
                if problems.is_empty() { "all passed".to_string() } else { problems.join("; ") }
            }
            Err(e) => e.0,
        };
        text.push_str(&format!("\n\nPromotion gates: {gates}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::json;

    use super::*;
    use crate::cli::{Cli, Command};

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("clite-rust").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn eval_and_evolve_subcommands_parse() {
        assert!(matches!(parse(&["eval"]).command, Some(Command::Eval { action: None })));
        match parse(&["eval", "run", "--case", "a", "--case", "b", "--repeat", "2", "--provider", "mock"]) {
            Cli {
                command: Some(Command::Eval { action: Some(EvalAction::Run { suite, case, repeat, .. }) }),
                global,
                ..
            } => {
                assert_eq!(
                    (suite.as_str(), case, repeat),
                    ("core", vec!["a".to_string(), "b".to_string()], 2)
                );
                assert_eq!(global.provider.as_deref(), Some("mock"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["eval", "compare", "2026"]).command,
            Some(Command::Eval { action: Some(EvalAction::Compare { after, .. }) }) if after == "latest"
        ));
        assert!(matches!(
            parse(&["evolve", "run", "injection", "--generations", "0"]).command,
            Some(Command::Evolve { action: Some(EvolveAction::Run { generations: 0, repeat: 2, .. }) })
        ));
        assert!(matches!(
            parse(&["evolve", "promote", "abcd"]).command,
            Some(Command::Evolve { action: Some(EvolveAction::Promote { .. }) })
        ));
        assert!(matches!(
            parse(&["evolve", "code"]).command,
            Some(Command::Evolve { action: Some(EvolveAction::Code { suite, baseline: None, repeat: 2 }) })
                if suite == "core"
        ));
        assert!(matches!(
            parse(&["evolve", "code", "t", "--baseline", "base", "--repeat", "3"]).command,
            Some(Command::Evolve { action: Some(EvolveAction::Code { baseline: Some(b), repeat: 3, .. }) })
                if b == "base"
        ));
        assert!(matches!(
            parse(&["evolve", "export", "abcd"]).command,
            Some(Command::Evolve { action: Some(EvolveAction::Export { variant_id }) }) if variant_id == "abcd"
        ));
        assert!(Cli::try_parse_from(["clite-rust", "evolve", "export"]).is_err());
    }

    fn mock_runner(paths: &Paths) -> AgentAttempt {
        AgentAttempt { provider: Some("mock".into()), model: None, home: paths.clone() }
    }

    #[tokio::test]
    async fn eval_run_drives_the_mock_agent_and_prints_a_score() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure().unwrap();
        std::fs::create_dir_all(paths.home.join("evals")).unwrap();
        // The mock model calls a tool when told to, and echoes everything else.
        let suite = r#"
- id: write-hello
  domain: files
  steps:
    - prompt: '!write_file {"path": "out.txt", "content": "hello"}'
  checks:
    - file_contains: {path: out.txt, text: hello}
- id: echo-across-sessions
  domain: memory
  steps:
    - prompt: "first"
    - prompt: "remember 6543"
      new_session: true
  checks:
    - answer: {must_contain: "6543"}
- id: only-claims
  domain: files
  steps:
    - prompt: "I wrote out.txt"
  checks:
    - file_exists: out.txt
"#;
        std::fs::write(paths.home.join("evals/mine.yaml"), suite).unwrap();
        let runner = mock_runner(&paths);
        let mut lines = Vec::new();
        let code = run(&paths, &runner, "mine", &[], &[], 1, &mut |l| lines.push(l)).await.unwrap();
        let text = lines.join("\n");
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Running 3 case(s) x 1 in isolated homes..."), "{text}");
        assert!(text.contains("[PASS] #1 write-hello"), "{text}");
        assert!(text.contains("[PASS] #1 echo-across-sessions"), "{text}");
        assert!(text.contains("[FAIL] #1 only-claims") && text.contains("out.txt is missing"), "{text}");
        assert!(text.contains("Pass rate  66.7% over 3 attempts"), "{text}");
        assert!(text.contains("files  50.0%  memory 100.0%"), "{text}");
        let saved = suite::load_run(&paths, "latest").unwrap();
        assert_eq!(saved["provider"], "mock");
        assert_eq!(saved["model"], "mock-1");
        let write =
            saved["results"].as_array().unwrap().iter().find(|r| r["case_id"] == "write-hello").unwrap();
        assert_eq!(write["tool_calls"], 1, "{write}");
        assert!(write["api_calls"].as_u64().unwrap() >= 2, "{write}");
        let echo = saved["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["case_id"] == "echo-across-sessions")
            .unwrap();
        assert_eq!(echo["answer"], "You said: remember 6543");
        // Nothing of the attempts landed in the user's home besides the saved run.
        assert!(!paths.state_db().exists());
        let mut none = Vec::new();
        assert_eq!(
            run(&paths, &runner, "mine", &["nope".into()], &[], 1, &mut |l| none.push(l)).await.unwrap(),
            1
        );
        assert_eq!(none, vec!["No case matches."]);
        assert!(run(&paths, &runner, "missing", &[], &[], 1, &mut |_| {}).await.is_err());
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(repo).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A git repository shaped like a clite-rust checkout: a real one-crate workspace.
    fn checkout(root: &Path, test_body: &str) {
        for (relative, text) in [
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/clite-cli\"]\nresolver = \"2\"\n".to_string()),
            (
                "crates/clite-cli/Cargo.toml",
                "[package]\nname = \"clite-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_string(),
            ),
            ("crates/clite-cli/src/lib.rs", format!("#[test]\nfn it_works() {{\n    {test_body}\n}}\n")),
            ("crates/clite-agent/src/prompt.rs", "pub const HINT: &str = \"old\";\n".to_string()),
            (".gitignore", "target/\nCargo.lock\n".to_string()),
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        git(root, &["init", "-q"]);
        for (key, value) in
            [("user.name", "t"), ("user.email", "t@example.invalid"), ("commit.gpgsign", "false")]
        {
            git(root, &["config", key, value]);
        }
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "base"]);
    }

    fn code_home(dir: &Path) -> (Paths, Config) {
        let paths = Paths::at(dir.join("home"));
        paths.ensure().unwrap();
        let yaml = "model:\n  provider: mock\n  default: mock-1\nevolve:\n  code_enabled: true\n";
        std::fs::write(paths.config_file(), yaml).unwrap();
        (paths.clone(), Config::load(&paths.config_file()).unwrap())
    }

    fn mock_steps(paths: &Paths, config: &Config) -> AgentCodeSteps {
        AgentCodeSteps {
            paths: paths.clone(),
            config: config.clone(),
            provider: Some("mock".into()),
            model: None,
        }
    }

    #[tokio::test]
    async fn evolve_code_drives_the_mock_agent_in_a_worktree_and_keeps_nothing_it_did_not_change() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, config) = code_home(dir.path());
        let repo = dir.path().join("repo");
        checkout(&repo, "assert!(true);");
        let steps = mock_steps(&paths, &config);
        let mut lines = Vec::new();
        let code =
            evolve_code_command(&paths, &config, &steps, Some(&repo), "t", None, 2, &mut |l| lines.push(l))
                .await;
        assert_eq!(
            (code, lines.clone()),
            (1, vec!["No baseline for t. Run first: clite-rust evolve run t --generations 0".to_string()])
        );
        evolve::save_entry(
            &paths,
            &json!({"id": "base0000", "parent": null, "suite": "t", "status": "evaluated", "repeat": 2,
                    "summary": {"pass_rate": 0.5, "by_domain": {"files": 0.5}}, "run": {"results": []}}),
        )
        .unwrap();
        lines.clear();
        let code =
            evolve_code_command(&paths, &config, &steps, Some(&repo), "t", None, 2, &mut |l| lines.push(l))
                .await;
        let text = lines.join("\n");
        // The mock model only echoes: a real agent turn ran in the worktree and changed nothing.
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("invalid") && text.contains("the agent changed nothing"), "{text}");
        let archive = evolve::load_archive(&paths);
        let entry = archive.iter().find(|e| e["kind"] == "code").unwrap();
        assert!(
            entry["rationale"]
                .as_str()
                .unwrap()
                .starts_with("You said: You are improving your own source code")
        );
        assert_eq!(entry["parent"], "base0000");
        assert_eq!(entry["base_commit"].as_str().unwrap(), git(&repo, &["rev-parse", "HEAD"]).trim());
        // The session ran in this home, the checkout and the worktrees are as they were.
        assert!(paths.state_db().exists());
        assert!(git(&repo, &["status", "--porcelain"]).is_empty());
        assert_eq!(std::fs::read_dir(paths.home.join("evolve/worktrees")).unwrap().count(), 0);
        // Off means off, before anything else happens.
        let off = Config::from_yaml("model:\n  provider: mock\n").unwrap();
        lines.clear();
        let code =
            evolve_code_command(&paths, &off, &steps, Some(&repo), "t", None, 2, &mut |l| lines.push(l))
                .await;
        assert_eq!(
            (code, lines),
            (1, vec!["code-level evolve is off; enable it with evolve.code_enabled: true".to_string()])
        );
    }

    #[tokio::test]
    async fn unit_tests_run_cargo_in_the_worktree_with_a_throwaway_home() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, config) = code_home(dir.path());
        let steps = mock_steps(&paths, &config);
        let good = dir.path().join("good");
        checkout(&good, "assert!(std::env::var(\"CLITE_RUST_HOME\").unwrap().len() > 0);");
        let (ok, tail) = steps.unit_tests(&good).await;
        assert_eq!((ok, tail.as_str()), (true, "1 passed, 0 failed"));
        assert!(evolve_code::target_dir(&paths).join("debug").exists());
        assert!(!good.join("target").exists());
        let bad = dir.path().join("bad");
        checkout(&bad, "assert_eq!(1, 2);");
        let (ok, tail) = steps.unit_tests(&bad).await;
        assert!(
            !ok && tail.contains("it_works ... FAILED") && tail.ends_with("0 passed, 1 failed"),
            "{tail}"
        );
    }

    #[tokio::test]
    async fn emit_json_prints_one_line_and_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure().unwrap();
        std::fs::create_dir_all(paths.home.join("evals")).unwrap();
        let suite = "- id: echo\n  domain: chat\n  steps:\n    - prompt: hello\n  checks:\n    - answer: {must_contain: hello}\n";
        std::fs::write(paths.home.join("evals/one.yaml"), suite).unwrap();
        let line = run_for_json(&paths, &mock_runner(&paths), "one", &[], &[], 1).await.unwrap();
        let data: Value = serde_json::from_str(line.strip_prefix(EVAL_JSON_PREFIX).unwrap()).unwrap();
        assert_eq!(data["summary"]["pass_rate"], 1.0);
        assert_eq!(data["results"][0]["case_id"], "echo");
        assert!(suite::list_runs(&paths).is_empty());
        assert!(run_for_json(&paths, &mock_runner(&paths), "one", &["nope".into()], &[], 1).await.is_err());
        assert!(matches!(
            parse(&["eval", "run", "one", "--emit-json"]).command,
            Some(Command::Eval { action: Some(EvalAction::Run { emit_json: true, .. }) })
        ));
    }

    #[test]
    fn suites_are_listed_with_their_domains() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let lines = suites_listing(&paths);
        assert!(
            lines.iter().any(|l| l.starts_with("core") && l.contains("cases") && l.contains("code")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.starts_with("injection") && l.contains("security")));
    }

    #[test]
    fn summaries_and_variants_print_like_the_python_build() {
        let summary = json!({"pass_rate": 0.5, "attempts": 4, "spread": 0.5, "by_domain": {"code": 0.5},
            "by_horizon": {"short": 0.5}, "input_tokens": 12000, "output_tokens": 800, "cost_usd": 0.01,
            "duration": 12.3, "tokens_per_success": 6400, "cost_per_success": 0.005, "tokens_per_case": 3200});
        let text = format_summary(&summary);
        assert!(text.contains("Pass rate  50.0% over 4 attempts (spread between repeats  50.0%)"), "{text}");
        assert!(text.contains("  code  50.0%\n  short  50.0%"), "{text}");
        assert!(text.contains("tokens in/out 12,000/800  cost $0.0100  time 12s"), "{text}");
        assert!(text.contains("per success: 6,400 tokens, $0.00500   · per case 3,200 tokens"), "{text}");
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let root = json!({"id": "root0000", "parent": null, "suite": "t", "status": "evaluated", "repeat": 2,
            "summary": {"pass_rate": 0.5, "by_domain": {"code": 0.5}}, "run": {"results": []}});
        evolve::save_entry(&paths, &root).unwrap();
        let child = json!({"id": "kid00000", "parent": "root0000", "suite": "t", "status": "evaluated", "repeat": 2,
            "summary": {"pass_rate": 0.9, "by_domain": {"code": 0.9}}, "run": {"results": []}});
        let shown = show_entry(&paths, &Config::default(), &child);
        assert!(!shown.contains("\"run\"") && shown.ends_with("Promotion gates: all passed"), "{shown}");
    }
}
