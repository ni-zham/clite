//! `clite-rust eval ...` and `clite-rust evolve ...` (ports of `cli/subcommands/eval.py` and
//! `evolve.py`), and the runner that drives a fresh unattended agent through an eval case.
//!
//! `evolve code` and `evolve export` (the agent patching its own source in a worktree,
//! `evals/evolve_code.py`) are not ported.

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
        EvalAction::Run { suite: name, case, domain, repeat } => {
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
        assert!(Cli::try_parse_from(["clite-rust", "evolve", "code"]).is_err());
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
