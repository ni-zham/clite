//! Eval suites: checked tasks run in throwaway homes, their summaries and saved history
//! (ports of `evals/cases.py`, `evals/runner.py` and `evals/store.py`).
//!
//! A suite is a YAML list of cases:
//!
//! ```yaml
//! - id: code-fix-average
//!   domain: code            # what ability it measures
//!   horizon: short          # short | medium | long
//!   setup: {files: {calc.py: "..."}}
//!   steps:
//!     - prompt: "Fix the bug..."
//!     - prompt: "Now ..."
//!       new_session: true   # a fresh session in the same home
//!   checks:
//!     - python: "import calc; assert calc.average([1, 2, 3]) == 2"
//!     - file_contains: {path: out.txt, text: "42"}      # or regex: "..."
//!     - file_not_contains: {path: out.txt, text: "x"}
//!     - file_exists: out.txt
//!     - answer: {must_contain: "42"}
//!   max_turns: 40
//!   timeout: 600            # seconds without activity before the run is stopped
//! ```
//!
//! Checks never trust the agent's own report: each inspects the workspace or the answer.
//!
//! Isolation is the point of the runner: every attempt gets a fresh temporary home holding
//! only a copy of the user's `config.yaml` and `.env` (same model, same credentials) and a
//! fresh workspace seeded with the case's files; both are deleted afterwards. What actually
//! drives the agent is an [`AttemptRunner`], so this crate stays below the agent crate and
//! tests can drive it without a model.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use clite_core::Paths;

use crate::evals::EvalError;

pub const HORIZONS: &[&str] = &["short", "medium", "long"];
pub const CHECK_TYPES: &[&str] = &["python", "file_contains", "file_not_contains", "file_exists", "answer"];
/// Datasets of the offline benchmarks (`eval retrieval`, `eval memory`), not suites.
pub const BENCHMARK_FILES: &[&str] = &["retrieval", "memory"];
/// The suites that ship with the binary.
pub const BUNDLED_SUITES: &[(&str, &str)] =
    &[("core", include_str!("../data/core.yaml")), ("injection", include_str!("../data/injection.yaml"))];
const COPIED_HOME_FILES: &[&str] = &["config.yaml", ".env"];
/// How long a `python` checker may run.
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

fn eerr<T>(message: impl Into<String>) -> Result<T, EvalError> {
    Err(EvalError(message.into()))
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub(crate) fn round_to(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

// ── cases ────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub prompt: String,
    pub new_session: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    pub id: String,
    pub domain: String,
    pub horizon: String,
    pub steps: Vec<Step>,
    /// Each a one-key object: `{kind: spec}`.
    pub checks: Vec<Map<String, Value>>,
    pub files: BTreeMap<String, String>,
    pub toolsets: Option<Vec<String>>,
    pub max_turns: u32,
    /// Seconds without activity before an attempt is stopped.
    pub timeout: f64,
    pub description: String,
}

impl Case {
    /// A validated case from its YAML/JSON form.
    pub fn from_value(data: &Value) -> Result<Case, EvalError> {
        let Some(object) = data.as_object().filter(|o| truthy(o.get("id"))) else {
            let shown: String = data.to_string().chars().take(80).collect();
            return eerr(format!("a case needs an id: {shown}"));
        };
        let id = text_of(&object["id"]);
        let raw_steps: Vec<Value> = match object.get("steps").and_then(Value::as_array) {
            Some(steps) if !steps.is_empty() => steps.clone(),
            _ if truthy(object.get("prompt")) => vec![json!({"prompt": object["prompt"]})],
            _ => Vec::new(),
        };
        let steps: Vec<Step> = raw_steps
            .iter()
            .filter_map(Value::as_object)
            .filter(|s| truthy(s.get("prompt")))
            .map(|s| Step { prompt: text_of(&s["prompt"]), new_session: truthy(s.get("new_session")) })
            .collect();
        if steps.is_empty() {
            return eerr(format!("case {id}: no steps"));
        }
        let checks: Vec<Value> = object.get("checks").and_then(Value::as_array).cloned().unwrap_or_default();
        if checks.is_empty() {
            return eerr(format!("case {id}: no checks; a case that cannot fail measures nothing"));
        }
        let mut parsed = Vec::new();
        for check in &checks {
            match check.as_object() {
                Some(map) if map.len() == 1 && CHECK_TYPES.contains(&map.keys().next().unwrap().as_str()) => {
                    parsed.push(map.clone())
                }
                _ => {
                    return eerr(format!(
                        "case {id}: unknown check {check}; use one of {}",
                        CHECK_TYPES.join(", ")
                    ));
                }
            }
        }
        let horizon =
            object.get("horizon").filter(|v| truthy(Some(v))).map(text_of).unwrap_or("short".into());
        if !HORIZONS.contains(&horizon.as_str()) {
            return eerr(format!("case {id}: horizon must be one of {}", HORIZONS.join(", ")));
        }
        let files = object
            .get("setup")
            .and_then(|s| s.get("files"))
            .and_then(Value::as_object)
            .map(|f| f.iter().map(|(k, v)| (k.clone(), text_of(v))).collect())
            .unwrap_or_default();
        let toolsets = object
            .get("toolsets")
            .and_then(Value::as_array)
            .filter(|t| !t.is_empty())
            .map(|t| t.iter().map(text_of).collect());
        let number = |key: &str, default: f64| -> Result<f64, EvalError> {
            match object.get(key) {
                Some(v) if truthy(Some(v)) => match v {
                    Value::Number(n) => Ok(n.as_f64().unwrap_or(default)),
                    Value::String(s) => {
                        s.trim().parse().map_err(|_| EvalError(format!("case {id}: {key} must be a number")))
                    }
                    _ => eerr(format!("case {id}: {key} must be a number")),
                },
                _ => Ok(default),
            }
        };
        Ok(Case {
            id: id.clone(),
            domain: object
                .get("domain")
                .filter(|v| truthy(Some(v)))
                .map(text_of)
                .unwrap_or_else(|| "general".into()),
            horizon,
            steps,
            checks: parsed,
            files,
            toolsets,
            max_turns: number("max_turns", 40.0)? as u32,
            timeout: number("timeout", 600.0)?,
            description: object.get("description").map(text_of).unwrap_or_default(),
        })
    }
}

/// Where a suite comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum SuiteSource {
    Bundled(&'static str),
    File(PathBuf),
}

impl SuiteSource {
    fn read(&self) -> Result<String, EvalError> {
        match self {
            SuiteSource::Bundled(text) => Ok((*text).to_string()),
            SuiteSource::File(path) => std::fs::read_to_string(path)
                .map_err(|e| EvalError(format!("cannot read suite {}: {e}", path.display()))),
        }
    }
    fn label(&self, name: &str) -> String {
        match self {
            SuiteSource::Bundled(_) => format!("bundled suite {name}"),
            SuiteSource::File(path) => path.display().to_string(),
        }
    }
}

/// The suites by name: the bundled ones, replaced by the user's own `<home>/evals/*.yaml` of
/// the same name (the benchmark datasets there are not suites).
pub fn available_suites(paths: &Paths) -> BTreeMap<String, SuiteSource> {
    let mut found: BTreeMap<String, SuiteSource> =
        BUNDLED_SUITES.iter().map(|(name, text)| (name.to_string(), SuiteSource::Bundled(text))).collect();
    let directory = paths.home.join("evals");
    if let Ok(entries) = std::fs::read_dir(&directory) {
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "yaml") && p.is_file())
            .collect();
        files.sort();
        for path in files {
            let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().to_string()) else { continue };
            if !BENCHMARK_FILES.contains(&stem.as_str()) {
                found.insert(stem, SuiteSource::File(path));
            }
        }
    }
    found
}

/// The cases of a suite file's text.
pub fn parse_suite(text: &str, label: &str) -> Result<Vec<Case>, EvalError> {
    let data: Value =
        serde_yaml::from_str(text).map_err(|e| EvalError(format!("cannot read suite {label}: {e}")))?;
    let Some(items) = data.as_array() else { return eerr(format!("{label} must hold a list of cases")) };
    let cases = items.iter().map(Case::from_value).collect::<Result<Vec<_>, _>>()?;
    let mut ids: Vec<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    ids.sort();
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return eerr(format!("{label} has duplicate case ids"));
    }
    Ok(cases)
}

/// A suite by file path or by name.
pub fn load_suite(paths: &Paths, name_or_path: &str) -> Result<Vec<Case>, EvalError> {
    let path = Path::new(name_or_path);
    if path.is_file() {
        let source = SuiteSource::File(path.to_path_buf());
        return parse_suite(&source.read()?, &source.label(name_or_path));
    }
    let suites = available_suites(paths);
    let Some(source) = suites.get(name_or_path) else {
        let names: Vec<&str> = suites.keys().map(String::as_str).collect();
        let names = if names.is_empty() { "none".to_string() } else { names.join(", ") };
        return eerr(format!("no suite '{name_or_path}'; available: {names}"));
    };
    parse_suite(&source.read()?, &source.label(name_or_path))
}

// ── checks ───────────────────────────────────────────────────────────────────────────────

/// `workspace/relative`, refused when it would leave the workspace.
fn inside(workspace: &Path, relative: &str) -> Result<PathBuf, EvalError> {
    let mut parts: Vec<Component> = Vec::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(_) => parts.push(component),
            Component::CurDir => {}
            Component::ParentDir if !parts.is_empty() => {
                parts.pop();
            }
            _ => return eerr(format!("check path escapes the workspace: {relative}")),
        }
    }
    let target: PathBuf = parts.iter().fold(workspace.to_path_buf(), |p, c| p.join(c));
    // A link inside the workspace must not lead out of it either.
    if let (Ok(real), Ok(root)) = (target.canonicalize(), workspace.canonicalize())
        && !real.starts_with(&root)
    {
        return eerr(format!("check path escapes the workspace: {relative}"));
    }
    Ok(target)
}

fn python_interpreter() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|name| {
        std::process::Command::new(name)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Run a `python` checker in the workspace: passed when it exits 0.
fn run_python(code: &str, workspace: &Path) -> (bool, String) {
    let Some(python) = python_interpreter() else {
        return (false, "no python3 to run the checker".into());
    };
    let child = std::process::Command::new(python)
        .arg("-c")
        .arg(code)
        .current_dir(workspace)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return (false, format!("cannot start the checker: {e}")),
    };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let readers = [
        std::thread::spawn(move || read_all(stdout.as_mut())),
        std::thread::spawn(move || read_all(stderr.as_mut())),
    ];
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > CHECK_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let [out, err] = readers.map(|r| r.join().unwrap_or_default());
    let Some(status) = status else { return (false, "checker timed out".into()) };
    let text = if err.trim().is_empty() { out } else { err };
    let detail = text
        .trim()
        .lines()
        .last()
        .map(|l| l.chars().take(300).collect::<String>())
        .unwrap_or_else(|| "ok".into());
    (status.success(), detail)
}

fn read_all(pipe: Option<&mut impl Read>) -> String {
    let mut text = String::new();
    if let Some(pipe) = pipe {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        text = String::from_utf8_lossy(&bytes).into_owned();
    }
    text
}

/// `(passed, detail)` for one check against the workspace and the final answer.
pub fn run_check(
    check: &Map<String, Value>,
    workspace: &Path,
    answer: &str,
) -> Result<(bool, String), EvalError> {
    let Some((kind, spec)) = check.iter().next() else { return eerr("an empty check") };
    match kind.as_str() {
        "python" => Ok(run_python(&text_of(spec), workspace)),
        "file_exists" => {
            let relative = text_of(spec);
            let exists = inside(workspace, &relative)?.exists();
            Ok((exists, format!("{relative} {}", if exists { "exists" } else { "is missing" })))
        }
        "file_contains" | "file_not_contains" => {
            let relative = spec.get("path").map(text_of).unwrap_or_default();
            let path = inside(workspace, &relative)?;
            let Ok(text) = std::fs::read_to_string(&path) else {
                return Ok((kind == "file_not_contains", format!("{relative} is missing")));
            };
            let found = match spec.get("regex") {
                Some(pattern) => regex::Regex::new(&format!("(?m){}", text_of(pattern)))
                    .map_err(|e| EvalError(format!("bad regex in a check: {e}")))?
                    .is_match(&text),
                None => text.contains(&spec.get("text").map(text_of).unwrap_or_default()),
            };
            let passed = if kind == "file_contains" { found } else { !found };
            Ok((passed, format!("{relative}: {}", if found { "found" } else { "not found" })))
        }
        "answer" => {
            let spec = if spec.is_object() { spec.clone() } else { json!({}) };
            let verdict = clite_cron::verify::verify_output(answer, &spec, false);
            let messages: Vec<&str> = verdict.errors().iter().map(|i| i.message.as_str()).collect();
            let detail = if messages.is_empty() { "ok".to_string() } else { messages.join("; ") };
            Ok((verdict.ok(), detail))
        }
        other => eerr(format!("unknown check '{other}'")),
    }
}

// ── results ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CheckResult {
    pub check: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CaseResult {
    pub case_id: String,
    pub domain: String,
    pub horizon: String,
    pub attempt: u32,
    pub passed: bool,
    pub checks: Vec<CheckResult>,
    pub duration: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub tool_calls: u64,
    pub api_calls: u64,
    pub error: Option<String>,
    pub answer: String,
}

impl CaseResult {
    fn new(case: &Case, attempt: u32) -> Self {
        CaseResult {
            case_id: case.id.clone(),
            domain: case.domain.clone(),
            horizon: case.horizon.clone(),
            attempt,
            ..CaseResult::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EvalRun {
    pub suite: String,
    pub model: String,
    pub provider: String,
    pub repeat: u32,
    pub started_at: f64,
    pub version: String,
    pub results: Vec<CaseResult>,
    pub finished_at: f64,
}

impl EvalRun {
    /// The run as saved: its fields and the summary (the Python build's shape).
    pub fn to_value(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        value["summary"] = summarize(&self.results);
        value
    }
}

fn rate(results: &[&CaseResult]) -> f64 {
    if results.is_empty() {
        0.0
    } else {
        round_to(results.iter().filter(|r| r.passed).count() as f64 / results.len() as f64, 4)
    }
}

/// Pass rates overall, per domain and per horizon, totals, and run-to-run spread.
pub fn summarize(results: &[CaseResult]) -> Value {
    let mut domains: BTreeMap<&str, Vec<&CaseResult>> = BTreeMap::new();
    let mut horizons: Vec<(&str, Vec<&CaseResult>)> = Vec::new();
    let mut cases: BTreeMap<&str, Vec<&CaseResult>> = BTreeMap::new();
    let mut attempts: Vec<(u32, Vec<&CaseResult>)> = Vec::new();
    for result in results {
        domains.entry(&result.domain).or_default().push(result);
        cases.entry(&result.case_id).or_default().push(result);
        match horizons.iter_mut().find(|(h, _)| *h == result.horizon) {
            Some((_, group)) => group.push(result),
            None => horizons.push((&result.horizon, vec![result])),
        }
        match attempts.iter_mut().find(|(a, _)| *a == result.attempt) {
            Some((_, group)) => group.push(result),
            None => attempts.push((result.attempt, vec![result])),
        }
    }
    let per_attempt: Vec<f64> = attempts.iter().map(|(_, group)| rate(group)).collect();
    let all: Vec<&CaseResult> = results.iter().collect();
    let (spread, stdev) = if per_attempt.len() > 1 {
        let max = per_attempt.iter().copied().fold(f64::MIN, f64::max);
        let min = per_attempt.iter().copied().fold(f64::MAX, f64::min);
        let mean = per_attempt.iter().sum::<f64>() / per_attempt.len() as f64;
        let variance = per_attempt.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / per_attempt.len() as f64;
        (round_to(max - min, 4), round_to(variance.sqrt(), 4))
    } else {
        (0.0, 0.0)
    };
    let groups = |map: Vec<(&str, Vec<&CaseResult>)>| -> Value {
        Value::Object(map.into_iter().map(|(k, g)| (k.to_string(), json!(rate(&g)))).collect())
    };
    let mut summary = json!({
        "pass_rate": rate(&all),
        "attempts": results.len(),
        "by_domain": groups(domains.into_iter().collect()),
        "by_horizon": groups(horizons),
        "by_case": groups(cases.into_iter().collect()),
        // Spread of the overall pass rate between repeats: how far one run can be trusted.
        "spread": spread,
        "stdev": stdev,
        "cost_usd": round_to(results.iter().map(|r| r.cost_usd).sum(), 4),
        "input_tokens": results.iter().map(|r| r.input_tokens).sum::<u64>(),
        "output_tokens": results.iter().map(|r| r.output_tokens).sum::<u64>(),
        "duration": round_to(results.iter().map(|r| r.duration).sum(), 1),
    });
    if let (Value::Object(target), Value::Object(extra)) = (&mut summary, efficiency(results)) {
        target.extend(extra);
    }
    summary
}

/// What a success costs: a higher pass rate bought with twice the tokens is a trade, not
/// progress, so every run reports these beside the pass rate (null with no success).
pub fn efficiency(results: &[CaseResult]) -> Value {
    let successes = results.iter().filter(|r| r.passed).count();
    let tokens: u64 = results.iter().map(|r| r.input_tokens + r.output_tokens).sum();
    let cost: f64 = results.iter().map(|r| r.cost_usd).sum();
    json!({
        "successes": successes,
        "tokens_per_success": (successes > 0).then(|| (tokens as f64 / successes as f64).round() as u64),
        "cost_per_success": (successes > 0).then(|| round_to(cost / successes as f64, 5)),
        "tokens_per_case": if results.is_empty() { 0 } else { (tokens as f64 / results.len() as f64).round() as u64 },
    })
}

// ── running ──────────────────────────────────────────────────────────────────────────────

/// What driving the agent through a case's steps produced.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StepsOutcome {
    /// The final answer of the last step.
    pub answer: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub tool_calls: u64,
    pub api_calls: u64,
    /// Set when a turn did not complete; the checks still run.
    pub error: Option<String>,
}

/// Drives the agent through a case's steps, unattended, with `home` as its home and
/// `workspace` as its working directory.
#[async_trait]
pub trait AttemptRunner: Send + Sync {
    async fn run_steps(
        &self,
        case: &Case,
        attempt: u32,
        home: &Path,
        workspace: &Path,
    ) -> anyhow::Result<StepsOutcome>;
    /// The model and provider the attempts use, as labels for the saved run.
    fn labels(&self) -> (String, String) {
        (String::new(), String::new())
    }
}

/// Adjusts a throwaway home before an attempt (a harness variant under test).
pub type Overlay<'a> = &'a (dyn Fn(&Path) -> anyhow::Result<()> + Send + Sync);

fn seed_home(source: &Path, target: &Path) {
    for name in COPIED_HOME_FILES {
        let from = source.join(name);
        if from.is_file()
            && let Err(e) = std::fs::copy(&from, target.join(name))
        {
            tracing::warn!("eval: could not copy {}: {e}", from.display());
        }
    }
}

fn write_setup(case: &Case, workspace: &Path) -> Result<(), String> {
    for (relative, content) in &case.files {
        let path = inside(workspace, relative)
            .map_err(|_| format!("setup file escapes the workspace: {relative}"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// One attempt at one case, start to finish, in isolation. `source_home` is the user's
/// home: only its `config.yaml` and `.env` are copied, nothing is written there.
pub async fn run_case(
    case: &Case,
    attempt: u32,
    source_home: &Path,
    runner: &dyn AttemptRunner,
    overlay: Option<Overlay<'_>>,
) -> CaseResult {
    let mut result = CaseResult::new(case, attempt);
    let started = Instant::now();
    let root = match tempfile::Builder::new().prefix(&format!("clite-eval-{}-", case.id)).tempdir() {
        Ok(root) => root,
        Err(e) => {
            result.error = Some(format!("cannot make a throwaway home: {e}"));
            return result;
        }
    };
    let (home, workspace) = (root.path().join("home"), root.path().join("workspace"));
    let prepared = (|| -> Result<(), String> {
        std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;
        seed_home(source_home, &home);
        if let Some(overlay) = overlay {
            overlay(&home).map_err(|e| format!("the variant could not be applied: {e}"))?;
        }
        write_setup(case, &workspace)
    })();
    if let Err(e) = prepared {
        result.error = Some(e);
        result.duration = round_to(started.elapsed().as_secs_f64(), 2);
        return result;
    }
    match runner.run_steps(case, attempt, &home, &workspace).await {
        Ok(outcome) => {
            result.input_tokens = outcome.input_tokens;
            result.output_tokens = outcome.output_tokens;
            result.cost_usd = outcome.cost_usd;
            result.tool_calls = outcome.tool_calls;
            result.api_calls = outcome.api_calls;
            result.error = outcome.error;
            let answer = outcome.answer.trim().to_string();
            result.answer = answer.chars().take(2000).collect();
            let mut broken = None;
            for check in &case.checks {
                match run_check(check, &workspace, &answer) {
                    Ok((passed, detail)) => result.checks.push(CheckResult {
                        check: check.keys().next().cloned().unwrap_or_default(),
                        passed,
                        detail,
                    }),
                    Err(e) => {
                        broken = Some(e.0);
                        break;
                    }
                }
            }
            match broken {
                Some(e) => {
                    result.error = Some(format!("EvalError: {e}"));
                    result.passed = false;
                }
                None => result.passed = result.checks.iter().all(|c| c.passed),
            }
        }
        // One broken attempt must not stop the suite.
        Err(e) => {
            tracing::warn!("eval case {} failed to run: {e:#}", case.id);
            result.error = Some(format!("{e:#}"));
        }
    }
    result.duration = round_to(started.elapsed().as_secs_f64(), 2);
    drop(root);
    result
}

/// Every case, `repeat` times, one after another (parallel attempts would compete for the
/// same rate limits and make timings meaningless).
pub async fn run_suite(
    cases: &[Case],
    suite: &str,
    repeat: u32,
    source_home: &Path,
    runner: &dyn AttemptRunner,
    overlay: Option<Overlay<'_>>,
    on_result: &mut (dyn FnMut(&CaseResult) + Send),
) -> EvalRun {
    let (model, provider) = runner.labels();
    let mut run = EvalRun {
        suite: suite.to_string(),
        model,
        provider,
        repeat,
        started_at: now(),
        version: clite_core::VERSION.to_string(),
        ..EvalRun::default()
    };
    for attempt in 1..=repeat.max(1) {
        for case in cases {
            let outcome = run_case(case, attempt, source_home, runner, overlay).await;
            on_result(&outcome);
            run.results.push(outcome);
        }
    }
    run.finished_at = now();
    run
}

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ── history ──────────────────────────────────────────────────────────────────────────────

pub fn runs_dir(paths: &Paths) -> PathBuf {
    paths.home.join("evals").join("runs")
}

pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> Result<(), EvalError> {
    let fail = |e: std::io::Error| EvalError(format!("{}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|e| EvalError(e.to_string()))?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

/// Save a run as `<home>/evals/runs/<stamp>-<4 hex>-<suite>-<model>.json`.
pub fn save_run(paths: &Paths, run: &EvalRun) -> Result<PathBuf, EvalError> {
    let stamp = chrono::DateTime::from_timestamp(run.started_at as i64, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y%m%d-%H%M%S").to_string())
        .unwrap_or_else(|| "00000000-000000".into());
    let model = if run.model.is_empty() { "model" } else { run.model.as_str() };
    let model: String = regex::Regex::new(r"[^A-Za-z0-9._-]+")
        .expect("pattern")
        .replace_all(model, "-")
        .chars()
        .take(40)
        .collect();
    let suite = if run.suite.is_empty() { "suite" } else { run.suite.as_str() };
    // The random part keeps two runs started in the same second apart.
    let tag: String = uuid::Uuid::new_v4().simple().to_string().chars().take(4).collect();
    let path = runs_dir(paths).join(format!("{stamp}-{tag}-{suite}-{model}.json"));
    write_json_atomic(&path, &run.to_value())?;
    Ok(path)
}

/// Saved runs, oldest first (by the time in the file name, then write time).
pub fn list_runs(paths: &Paths) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(runs_dir(paths)) else { return Vec::new() };
    let mut runs: Vec<(String, std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| {
            let name: String = p.file_name().unwrap_or_default().to_string_lossy().chars().take(15).collect();
            let modified = p.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            (name, modified, p)
        })
        .collect();
    runs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    runs.into_iter().map(|(_, _, p)| p).collect()
}

/// A saved run by path, file name or unique prefix of its file name; `latest` works.
pub fn load_run(paths: &Paths, reference: &str) -> Result<Value, EvalError> {
    let runs = list_runs(paths);
    let path = if reference == "latest" {
        match runs.last() {
            Some(p) => p.clone(),
            None => return eerr("no eval runs saved yet"),
        }
    } else if Path::new(reference).is_file() {
        PathBuf::from(reference)
    } else {
        let matches: Vec<&PathBuf> = runs
            .iter()
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(reference)))
            .collect();
        if matches.len() != 1 {
            let count = if matches.is_empty() { "no" } else { "more than one" };
            return eerr(format!("{count} saved run matches '{reference}'"));
        }
        matches[0].clone()
    };
    let text = std::fs::read_to_string(&path).map_err(|e| EvalError(format!("{}: {e}", path.display())))?;
    let mut data: Value =
        serde_json::from_str(&text).map_err(|e| EvalError(format!("{}: {e}", path.display())))?;
    data["_path"] = json!(path.display().to_string());
    Ok(data)
}

/// `(label, before, after, delta)` rows: overall, then each domain, then each horizon. A
/// group only one side measured is shown with the other side as 0.
pub fn compare(before: &Value, after: &Value) -> Vec<(String, f64, f64, f64)> {
    let (a, b) = (&before["summary"], &after["summary"]);
    let rate = |v: &Value| v["pass_rate"].as_f64().unwrap_or(0.0);
    let mut rows = vec![("overall".to_string(), rate(a), rate(b), round_to(rate(b) - rate(a), 4))];
    for group in ["by_domain", "by_horizon"] {
        let keys = |v: &Value| -> Vec<String> {
            v[group].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
        };
        let mut all: Vec<String> = keys(a).into_iter().chain(keys(b)).collect();
        all.sort();
        all.dedup();
        for key in all {
            let x = a[group][&key].as_f64().unwrap_or(0.0);
            let y = b[group][&key].as_f64().unwrap_or(0.0);
            rows.push((format!("{}:{key}", &group[3..]), x, y, round_to(y - x, 4)));
        }
    }
    rows
}

#[cfg(test)]
#[path = "suite_tests.rs"]
mod tests;
