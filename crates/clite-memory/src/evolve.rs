//! Self-improvement of the harness, tested empirically and applied only by a person (port of
//! `evals/evolve.py`; the code-level variant, `evolve_code.py`, is [`crate::evolve_code`]).
//!
//! Propose a change, measure it on an eval suite, keep an archive of variants to branch from,
//! inside a deliberately narrow box:
//!
//! * **What a variant may change** (nothing else is representable): a short allow-list of
//!   tuning knobs ([`TUNABLE`]), each with a type and a range; extra instructions for
//!   unattended runs (`platform_hints.cron.append`); up to three new skills. No key that
//!   decides what the agent is *allowed* to do ([`LOCKED_SETTINGS`]) can appear. Every text
//!   passes the threat scan; skills also pass the skill bundle scanner of `clite-ext`.
//! * **How a variant is judged**: the suite runs with the variant applied to each attempt's
//!   throwaway home, so the user's setup is never touched during the search. Scores, cost and
//!   lineage go to `<home>/evolve/archive.json`.
//! * **How a variant reaches the real setup**: only through `evolve promote`, typed by a
//!   person, and only when it beats the baseline by `evolve.min_gain` without any domain
//!   dropping more than `evolve.max_domain_drop` or the tokens per success rising more than
//!   `evolve.max_token_increase`, measured with at least two repeats. Promotion records the
//!   values it replaced, so `evolve rollback` restores them exactly.
//!
//! The proposing model never calls tools and never sees credentials: it gets the variant,
//! the scores and the failed checks, and answers with a JSON change.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value, json};

use clite_core::{Config, Paths};

use crate::evals::EvalError;
use crate::suite::{AttemptRunner, Case, now, round_to, run_suite, write_json_atomic};

/// The type and range of a tuning knob.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Knob {
    Int(i64, i64),
    Float(f64, f64),
    Bool,
    Choice(&'static [&'static str]),
}

/// The settings a variant may change.
pub const TUNABLE: &[(&str, Knob)] = &[
    ("autonomy.max_steps_per_task", Knob::Int(10, 150)),
    ("autonomy.clarify_below", Knob::Float(0.0, 0.9)),
    ("autonomy.assess", Knob::Bool),
    ("autonomy.planning", Knob::Bool),
    ("autonomy.critic", Knob::Bool),
    ("memory.recall_limit", Knob::Int(0, 10)),
    ("memory.recall_max_chars", Knob::Int(300, 4000)),
    ("memory.vault_recall_limit", Knob::Int(0, 10)),
    ("agent.reasoning_effort", Knob::Choice(&["", "low", "medium", "high"])),
];

/// Settings self-improvement must never change (`core/constitution.py`).
pub const LOCKED_SETTINGS: &[&str] = &[
    "approvals",
    "command_allowlist",
    "autonomy.enabled",
    "autonomy.mode",
    "autonomy.auto_approve",
    "autonomy.escalate_to",
    "autonomy.fallback_channels",
    "autonomy.max_tokens_per_day",
    "autonomy.max_cost_per_day",
    "autonomy.tripwire_failures",
    "autonomy.tripwire_denials",
    "autonomy.terminal_backend",
    "autonomy.workspace",
    "autonomy.toolsets",
    "autonomy.approval_timeout_minutes",
    "terminal",
    "gateway",
    "judging",
    "hosts",
    "browser",
    "embeddings",
    "evolve",
    "mcp_servers",
    "plugins",
    "hooks",
    "auxiliary",
];

/// `(key, lowest, highest, default)` of the promotion gates, clamped like the Python build's
/// `safety_setting`: a promotion always needs a measured gain.
const GATES: &[(&str, f64, f64, f64)] = &[
    ("evolve.min_gain", 0.02, 0.5, 0.05),
    ("evolve.max_domain_drop", 0.0, 0.2, 0.1),
    ("evolve.max_token_increase", 0.05, 1.0, 0.25),
];

pub const PROMPT_KEY: &str = "platform_hints.cron.append";
pub const MAX_PROMPT_CHARS: usize = 2000;
pub const MAX_SKILLS: usize = 3;
pub const MAX_SKILL_CHARS: usize = 6000;
static SKILL_NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{2,48}$").unwrap());
static JSON_OBJECT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)\{.*\}").unwrap());
static ARCHIVE_LOCK: Mutex<()> = Mutex::new(());

fn eerr<T>(message: impl Into<String>) -> Result<T, EvalError> {
    Err(EvalError(message.into()))
}

/// Whether self-improvement must never change the setting `key`.
pub fn locked(key: &str) -> bool {
    LOCKED_SETTINGS.iter().any(|prefix| key == *prefix || key.starts_with(&format!("{prefix}.")))
}

/// A promotion gate from the live config, within its fixed bounds (an unreadable value
/// becomes the stricter bound).
pub fn gate_setting(config: &Config, key: &str) -> f64 {
    let Some((_, low, high, default)) = GATES.iter().find(|(k, ..)| *k == key) else { return 0.0 };
    let value = match config.get(key) {
        None | Some(serde_yaml::Value::Null) => *default,
        Some(v) => v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(*low),
    };
    value.clamp(*low, *high)
}

/// A Python `repr()` of a JSON value, for messages that quote one.
fn repr(value: &Value) -> String {
    match value {
        Value::String(s) => clite_providers::wire::py_repr(s),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

fn float_text(value: f64) -> String {
    if value.fract() == 0.0 { format!("{value:.1}") } else { value.to_string() }
}

fn knob_range(knob: &Knob) -> String {
    match knob {
        Knob::Int(low, high) => format!("{low}..{high}"),
        Knob::Float(low, high) => format!("{}..{}", float_text(*low), float_text(*high)),
        Knob::Bool => "true/false".into(),
        Knob::Choice(choices) => format!(
            "one of [{}]",
            choices.iter().map(|c| clite_providers::wire::py_repr(c)).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn coerce(key: &str, value: &Value, knob: &Knob) -> Result<Value, EvalError> {
    let refused = || EvalError(format!("{key} must be {} (got {})", knob_range(knob), repr(value)));
    let number = |v: &Value| -> Option<f64> {
        match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    };
    match knob {
        Knob::Bool => value.as_bool().map(Value::Bool).ok_or_else(refused),
        Knob::Choice(choices) => {
            let text = match value {
                Value::String(s) => s.clone(),
                other => repr(other),
            };
            choices.contains(&text.as_str()).then(|| Value::String(text)).ok_or_else(refused)
        }
        Knob::Int(low, high) => {
            let n = match value {
                Value::String(s) => s.trim().parse::<i64>().ok(),
                other => number(other).map(|f| f.trunc() as i64),
            }
            .ok_or_else(refused)?;
            if (*low..=*high).contains(&n) { Ok(json!(n)) } else { Err(refused()) }
        }
        Knob::Float(low, high) => {
            let n = number(value).ok_or_else(refused)?;
            if n >= *low && n <= *high { Ok(json!(n)) } else { Err(refused()) }
        }
    }
}

fn scan(text: &str, place: &str) -> Result<(), EvalError> {
    let threats = clite_state::threats::scan_text(text);
    if threats.is_empty() {
        Ok(())
    } else {
        eerr(format!(
            "{place} was rejected by the security scan ({})",
            clite_state::threats::describe(&threats)
        ))
    }
}

/// A new skill goes through the same scanner as a skill installed from outside: its
/// `SKILL.md`, as it would be written, must not be blocked.
fn scan_bundle(skill: &Skill) -> Result<(), EvalError> {
    let files = std::collections::BTreeMap::from([("SKILL.md".to_string(), skill_text(skill).into_bytes())]);
    if clite_ext::skills::scanner::scan_bundle(&files).blocked() {
        return eerr(format!("skill {} was rejected by the skill scanner", skill.name));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
}

/// What a variant changes: tuning knobs, extra instructions, new skills.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Variant {
    /// Dotted setting -> value, in the order given.
    pub config: Map<String, Value>,
    pub prompt_append: String,
    pub skills: Vec<Skill>,
}

impl Variant {
    /// A validated variant; refused for anything outside the box.
    pub fn from_value(data: &Value) -> Result<Variant, EvalError> {
        let Some(data) = data.as_object() else { return eerr("a variant is a JSON object") };
        let mut config = Map::new();
        match data.get("config") {
            None | Some(Value::Null) => {}
            Some(Value::Object(settings)) => {
                for (key, value) in settings {
                    let knob = TUNABLE.iter().find(|(k, _)| k == key).map(|(_, knob)| knob);
                    let Some(knob) = knob.filter(|_| !locked(key)) else {
                        return eerr(format!("{key} is not a setting self-improvement may change"));
                    };
                    config.insert(key.clone(), coerce(key, value, knob)?);
                }
            }
            Some(_) => return eerr("config must be an object of settings"),
        }
        let prompt = data.get("prompt_append").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if prompt.chars().count() > MAX_PROMPT_CHARS {
            return eerr(format!("prompt_append is longer than {MAX_PROMPT_CHARS} characters"));
        }
        scan(&prompt, "prompt_append")?;
        let mut skills = Vec::new();
        let raw: Vec<Value> = data.get("skills").and_then(Value::as_array).cloned().unwrap_or_default();
        for skill in raw.iter().take(MAX_SKILLS + 1) {
            let Some(skill) = skill.as_object() else {
                return eerr("each skill is an object with name, description and body");
            };
            let field = |key: &str| skill.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            let name = field("name").trim().to_lowercase();
            let body = field("body").trim().to_string();
            let description: String = field("description")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect();
            if !SKILL_NAME.is_match(&name) {
                return eerr(format!(
                    "skill name {} must be 3-49 lowercase letters, digits or dashes",
                    clite_providers::wire::py_repr(&name)
                ));
            }
            if body.is_empty() || description.is_empty() || body.chars().count() > MAX_SKILL_CHARS {
                return eerr(format!(
                    "skill {name} needs a description and a body under {MAX_SKILL_CHARS} characters"
                ));
            }
            scan(&format!("{body}\n{description}"), &format!("skill {name}"))?;
            let skill = Skill { name, description, body };
            scan_bundle(&skill)?;
            skills.push(skill);
        }
        if skills.len() > MAX_SKILLS {
            return eerr(format!("at most {MAX_SKILLS} skills per variant"));
        }
        Ok(Variant { config, prompt_append: prompt, skills })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "config": Value::Object(self.config.clone()),
            "prompt_append": self.prompt_append,
            "skills": self.skills.iter().map(|s| json!({"name": s.name, "description": s.description, "body": s.body})).collect::<Vec<_>>(),
        })
    }
}

/// `json.dumps(text)`: a JSON string with everything outside ASCII escaped.
fn json_ascii(text: &str) -> String {
    let mut out = String::new();
    for ch in serde_json::to_string(text).unwrap_or_default().chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// A skill's `SKILL.md`.
pub fn skill_text(skill: &Skill) -> String {
    format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}\n",
        skill.name,
        json_ascii(&skill.description),
        skill.body
    )
}

// ── config files ─────────────────────────────────────────────────────────────────────────

fn read_yaml(path: &Path) -> anyhow::Result<serde_yaml::Value> {
    let empty = || serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => {
            let value: serde_yaml::Value = serde_yaml::from_str(&text)
                .map_err(|e| anyhow::anyhow!("{}: invalid YAML: {e}", path.display()))?;
            Ok(if value.is_mapping() { value } else { empty() })
        }
        Ok(_) => Ok(empty()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(empty()),
        Err(e) => Err(anyhow::anyhow!("{}: {e}", path.display())),
    }
}

fn write_yaml(path: &Path, root: &serde_yaml::Value) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, serde_yaml::to_string(root)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn set_path(root: &mut serde_yaml::Value, dotted: &str, value: serde_yaml::Value) {
    let parts: Vec<&str> = dotted.split('.').collect();
    let mut node = root;
    for (i, part) in parts.iter().enumerate() {
        if !node.is_mapping() {
            *node = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
        }
        let map = node.as_mapping_mut().expect("a mapping");
        let key = serde_yaml::Value::String(part.to_string());
        if i == parts.len() - 1 {
            map.insert(key, value);
            return;
        }
        node = map.entry(key).or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    }
}

fn get_path<'a>(root: &'a serde_yaml::Value, dotted: &str) -> Option<&'a serde_yaml::Value> {
    dotted.split('.').try_fold(root, |node, part| node.get(part))
}

/// Remove a dotted key and the sections it leaves empty; whether it was set.
fn unset_path(root: &mut serde_yaml::Value, dotted: &str) -> bool {
    fn remove(node: &mut serde_yaml::Value, parts: &[&str]) -> bool {
        let Some(map) = node.as_mapping_mut() else { return false };
        match parts {
            [] => false,
            [last] => map.remove(*last).is_some(),
            [head, rest @ ..] => {
                let Some(child) = map.get_mut(*head) else { return false };
                let removed = remove(child, rest);
                if removed && child.as_mapping().is_some_and(|m| m.is_empty()) {
                    map.remove(*head);
                }
                removed
            }
        }
    }
    let parts: Vec<&str> = dotted.split('.').collect();
    remove(root, &parts)
}

fn to_yaml(value: &Value) -> serde_yaml::Value {
    serde_yaml::to_value(value).unwrap_or(serde_yaml::Value::Null)
}

/// Apply `variant` to a throwaway eval home: its seeded `config.yaml` and its skills.
pub fn overlay_for(variant: &Variant) -> impl Fn(&Path) -> anyhow::Result<()> + Send + Sync + use<> {
    let variant = variant.clone();
    move |home: &Path| {
        let path = home.join("config.yaml");
        let mut data = read_yaml(&path)?;
        for (key, value) in &variant.config {
            set_path(&mut data, key, to_yaml(value));
        }
        if !variant.prompt_append.is_empty() {
            set_path(&mut data, PROMPT_KEY, serde_yaml::Value::String(variant.prompt_append.clone()));
        }
        write_yaml(&path, &data)?;
        for skill in &variant.skills {
            let target = home.join("skills").join(&skill.name).join("SKILL.md");
            std::fs::create_dir_all(target.parent().expect("a parent"))?;
            std::fs::write(&target, skill_text(skill))?;
        }
        Ok(())
    }
}

// ── the archive ──────────────────────────────────────────────────────────────────────────

pub fn archive_path(paths: &Paths) -> PathBuf {
    paths.home.join("evolve").join("archive.json")
}

/// Every archived variant, oldest first.
pub fn load_archive(paths: &Paths) -> Vec<Value> {
    std::fs::read_to_string(archive_path(paths))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_array().cloned())
        .map(|entries| entries.into_iter().filter(Value::is_object).collect())
        .unwrap_or_default()
}

/// Add or replace (by id) an entry, under a lock shared with other processes.
pub fn save_entry(paths: &Paths, entry: &Value) -> Result<(), EvalError> {
    let path = archive_path(paths);
    let directory = path.parent().expect("a parent").to_path_buf();
    std::fs::create_dir_all(&directory).map_err(|e| EvalError(format!("{}: {e}", directory.display())))?;
    let _guard = ARCHIVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _lock = clite_state::FileLock::acquire(&directory.join(".archive.lock"))
        .map_err(|e| EvalError(format!("cannot lock the archive: {e}")))?;
    let mut entries: Vec<Value> =
        load_archive(paths).into_iter().filter(|e| e["id"] != entry["id"]).collect();
    entries.push(entry.clone());
    write_json_atomic(&path, &Value::Array(entries))
}

/// The entry whose id starts with `variant_id` (exactly one).
pub fn get_entry(paths: &Paths, variant_id: &str) -> Result<Value, EvalError> {
    let matches: Vec<Value> = load_archive(paths)
        .into_iter()
        .filter(|e| e["id"].as_str().is_some_and(|id| id.starts_with(variant_id)))
        .collect();
    if matches.len() != 1 {
        let count = if matches.is_empty() { "no" } else { "more than one" };
        return eerr(format!("{count} variant matches '{variant_id}'"));
    }
    Ok(matches.into_iter().next().expect("one"))
}

/// A small seedable generator (xorshift64*), enough to pick a parent.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn seeded(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn from_time() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        Rng::seeded(nanos ^ u64::from(std::process::id()))
    }
    /// Uniform in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn pass_rate(entry: &Value) -> f64 {
    entry["summary"]["pass_rate"].as_f64().unwrap_or(0.0)
}

fn has_summary(entry: &Value) -> bool {
    entry["summary"].as_object().is_some_and(|s| !s.is_empty())
}

/// Pick a variant to branch from: better scores weigh more, crowded parents less, so the
/// archive keeps exploring from good but not only the best variants.
pub fn choose_parent(entries: &[Value], rng: &mut Rng) -> Result<Value, EvalError> {
    let scored: Vec<&Value> = entries
        .iter()
        // A code patch is not a set of settings: nothing can branch from it here.
        .filter(|e| matches!(e["status"].as_str(), Some("evaluated" | "promoted")) && has_summary(e))
        .filter(|e| e["kind"] != "code")
        .collect();
    if scored.is_empty() {
        return eerr("no evaluated variant to branch from");
    }
    let children = |id: &Value| entries.iter().filter(|e| e["parent"] == *id && !id.is_null()).count();
    let weights: Vec<f64> =
        scored.iter().map(|e| (0.05 + pass_rate(e)) / (1 + children(&e["id"])) as f64).collect();
    let total: f64 = weights.iter().sum();
    let mut point = rng.next_f64() * total;
    for (entry, weight) in scored.iter().zip(&weights) {
        if point < *weight {
            return Ok((*entry).clone());
        }
        point -= weight;
    }
    Ok((*scored.last().expect("one")).clone())
}

// ── one generation ───────────────────────────────────────────────────────────────────────

/// Asks a model for a change; never gets tools.
#[async_trait]
pub trait Proposer: Send + Sync {
    async fn ask(&self, prompt: &str) -> anyhow::Result<String>;
}

fn knob_listing() -> String {
    TUNABLE
        .iter()
        .map(|(key, knob)| match knob {
            Knob::Int(low, high) => format!("- {key}: int ({low}, {high})"),
            Knob::Float(low, high) => format!("- {key}: float ({}, {})", float_text(*low), float_text(*high)),
            Knob::Bool => format!("- {key}: bool "),
            Knob::Choice(_) => format!("- {key}: str {}", knob_range(knob).trim_start_matches("one of ")),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A Python-like rendering of a summary group, `{'code': 0.5}`.
fn group_text(value: &Value) -> String {
    match value.as_object() {
        Some(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", clite_providers::wire::py_repr(k), repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => "None".into(),
    }
}

/// The failed attempts of an archived run, one line each.
pub fn failures_of(run: &Value, limit: usize) -> String {
    let mut lines = Vec::new();
    for result in run["results"].as_array().into_iter().flatten() {
        if result["passed"].as_bool().unwrap_or(false) {
            continue;
        }
        let failed: Vec<&str> = result["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| !c["passed"].as_bool().unwrap_or(false))
            .filter_map(|c| c["detail"].as_str())
            .collect();
        let reason = result["error"]
            .as_str()
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| if failed.is_empty() { "failed".into() } else { failed.join("; ") });
        let answer: String = result["answer"].as_str().unwrap_or("").chars().take(160).collect();
        lines.push(format!(
            "- {} ({}): {} | answer: {}",
            result["case_id"].as_str().unwrap_or("?"),
            result["domain"].as_str().unwrap_or("?"),
            reason.chars().take(200).collect::<String>(),
            clite_providers::wire::py_repr(&answer)
        ));
        if lines.len() >= limit {
            break;
        }
    }
    if lines.is_empty() { "(none)".into() } else { lines.join("\n") }
}

/// The request the proposing model gets for a child of `parent`.
pub fn proposal_prompt(parent: &Value) -> String {
    let variant: String = parent["variant"].to_string().chars().take(6000).collect();
    let summary = &parent["summary"];
    format!(
        "You improve an AI agent's harness: the settings, extra instructions and skills it runs
with. You cannot change its code or its safety rules. Study the evaluation of the current variant,
especially the failed checks, and propose ONE change you expect to raise the pass rate without
hurting any domain. Answer with ONE JSON object only:

{{\"rationale\": \"<why this should help, citing the failures>\",
  \"config\": {{<only keys from the list below>}},
  \"prompt_append\": \"<extra instructions for unattended runs, or empty>\",
  \"skills\": [{{\"name\": \"<lowercase-dashed>\", \"description\": \"<when to use it>\", \"body\": \"<markdown>\"}}]}}

Settings you may change (type and range):
{}

Current variant:
{variant}

Its evaluation: pass rate {}, by domain {}.
Failed checks:
{}
",
        knob_listing(),
        summary["pass_rate"].as_f64().map(float_text).unwrap_or_else(|| "None".into()),
        group_text(&summary["by_domain"]),
        failures_of(&parent["run"], 12),
    )
}

/// The validated child the proposal describes, merged over `parent`'s variant, and its
/// rationale. The error is why it is not a valid variant.
pub fn child_from_answer(parent: &Value, answer: &str) -> Result<(Variant, String), EvalError> {
    let Some(found) = JSON_OBJECT.find(answer) else { return eerr("the proposal was not a JSON object") };
    let data: Value = serde_json::from_str(found.as_str())
        .map_err(|e| EvalError(format!("the proposal was not valid JSON: {e}")))?;
    let Some(data) = data.as_object() else { return eerr("the proposal was not a JSON object") };
    let merged = &parent["variant"];
    let mut config = merged["config"].as_object().cloned().unwrap_or_default();
    match data.get("config") {
        Some(Value::Object(changes)) => config.extend(changes.clone()),
        None | Some(Value::Null) => {}
        Some(_) => return eerr("config must be an object of settings"),
    }
    let prompt = if data.contains_key("prompt_append") {
        data["prompt_append"].clone()
    } else {
        merged["prompt_append"].clone()
    };
    let skills = match data.get("skills") {
        Some(Value::Array(s)) if !s.is_empty() => Value::Array(s.clone()),
        _ => merged["skills"].clone(),
    };
    let child = Variant::from_value(&json!({"config": config, "prompt_append": prompt, "skills": skills}))?;
    let rationale: String =
        data.get("rationale").and_then(Value::as_str).unwrap_or("").chars().take(1000).collect();
    Ok((child, rationale))
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect()
}

/// What one search runs.
pub struct Search<'a> {
    pub paths: &'a Paths,
    pub cases: &'a [Case],
    pub suite: &'a str,
    pub repeat: u32,
    pub runner: &'a dyn AttemptRunner,
}

/// Run the suite with `variant` applied to every attempt's home and archive the result.
pub async fn evaluate(
    search: &Search<'_>,
    variant: &Variant,
    parent: Option<&str>,
    rationale: &str,
) -> Result<Value, EvalError> {
    let mut entry = json!({
        "id": new_id(),
        "parent": parent,
        "variant": variant.to_value(),
        "rationale": rationale,
        "suite": search.suite,
        "repeat": search.repeat,
        "status": "evaluating",
        "created_at": now(),
    });
    save_entry(search.paths, &entry)?;
    let overlay = overlay_for(variant);
    let run = run_suite(
        search.cases,
        search.suite,
        search.repeat,
        &search.paths.home,
        search.runner,
        Some(&overlay),
        &mut |_| {},
    )
    .await;
    let data = run.to_value();
    entry["status"] = json!("evaluated");
    entry["summary"] = data["summary"].clone();
    entry["run"] = json!({"results": data["results"]});
    entry["model"] = json!(run.model);
    save_entry(search.paths, &entry)?;
    Ok(entry)
}

/// Evaluate the baseline once (unless archived), then propose and evaluate `generations`
/// children. Stops early when the cost of this search passes `evolve.max_cost_usd`.
pub async fn evolve(
    search: &Search<'_>,
    config: &Config,
    generations: u32,
    proposer: &dyn Proposer,
    rng: &mut Rng,
    on_entry: &mut (dyn FnMut(&Value) + Send),
) -> Result<Vec<Value>, EvalError> {
    let mut made = Vec::new();
    let budget = config.get_f64("evolve.max_cost_usd").unwrap_or(2.0);
    let mut spent = 0.0;
    let cost = |entry: &Value| entry["summary"]["cost_usd"].as_f64().unwrap_or(0.0);
    let root = load_archive(search.paths)
        .into_iter()
        .find(|e| e["parent"].is_null() && e["suite"] == search.suite && has_summary(e));
    if root.is_none() {
        let root = evaluate(search, &Variant::default(), None, "baseline").await?;
        spent += cost(&root);
        on_entry(&root);
        made.push(root);
    }
    for _ in 0..generations {
        if budget > 0.0 && spent >= budget {
            tracing::info!("evolve stopped: {spent:.2} USD spent of {budget:.2}");
            break;
        }
        let pool: Vec<Value> =
            load_archive(search.paths).into_iter().filter(|e| e["suite"] == search.suite).collect();
        let parent = choose_parent(&pool, rng)?;
        let parent_id = parent["id"].as_str().unwrap_or("").to_string();
        let proposal = match proposer.ask(&proposal_prompt(&parent)).await {
            Ok(answer) => child_from_answer(&parent, &answer),
            Err(e) => Err(EvalError(format!("the proposal could not be made: {e:#}"))),
        };
        let entry = match proposal {
            Ok((child, rationale)) => {
                let entry = evaluate(search, &child, Some(&parent_id), &rationale).await?;
                spent += cost(&entry);
                entry
            }
            Err(e) => {
                let rejected = json!({
                    "id": new_id(),
                    "parent": parent_id,
                    "suite": search.suite,
                    "status": "invalid",
                    "error": e.0.chars().take(500).collect::<String>(),
                    "created_at": now(),
                });
                save_entry(search.paths, &rejected)?;
                rejected
            }
        };
        on_entry(&entry);
        made.push(entry);
    }
    Ok(made)
}

// ── promotion: a person's decision, behind measured gates ────────────────────────────────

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

/// Reasons `candidate` may not be promoted over `baseline` (empty when it may).
pub fn gate(candidate: &Value, baseline: &Value, config: &Config) -> Vec<String> {
    let mut problems = Vec::new();
    let status = candidate["status"].as_str().unwrap_or("None");
    if status != "evaluated" {
        problems.push(format!("the variant is {status}, not evaluated"));
        return problems;
    }
    let repeat = |e: &Value| e["repeat"].as_u64().unwrap_or(1);
    if repeat(candidate) < 2 || repeat(baseline) < 2 {
        problems.push("both runs need at least 2 repeats (one run is not evidence)".into());
    }
    let (a, b) = (&baseline["summary"], &candidate["summary"]);
    let (before, after) = (a["pass_rate"].as_f64().unwrap_or(0.0), b["pass_rate"].as_f64().unwrap_or(0.0));
    let min_gain = gate_setting(config, "evolve.min_gain");
    if round_to(after - before, 9) < min_gain {
        problems.push(format!("pass rate {after:.2} vs baseline {before:.2}: gain below {min_gain:.2}"));
    }
    // A gain bought with many more tokens per success is a trade, not progress.
    let max_rise = gate_setting(config, "evolve.max_token_increase");
    let (cost_before, cost_after) = (a["tokens_per_success"].as_f64(), b["tokens_per_success"].as_f64());
    if let (Some(x), Some(y)) = (cost_before, cost_after)
        && max_rise > 0.0
        && x > 0.0
        && y > 0.0
        && y > x * (1.0 + max_rise)
    {
        problems.push(format!(
            "tokens per success {} vs baseline {}: more than {:.0}% higher",
            commas(y as u64),
            commas(x as u64),
            max_rise * 100.0
        ));
    }
    let max_drop = gate_setting(config, "evolve.max_domain_drop");
    for (domain, was) in a["by_domain"].as_object().into_iter().flatten() {
        let was = was.as_f64().unwrap_or(0.0);
        let now = b["by_domain"][domain].as_f64().unwrap_or(0.0);
        if round_to(was - now, 9) > max_drop {
            problems.push(format!("domain {domain} dropped {was:.2} -> {now:.2}"));
        }
    }
    problems
}

/// The newest baseline run of `candidate`'s suite.
pub fn baseline_for(paths: &Paths, candidate: &Value) -> Result<Value, EvalError> {
    load_archive(paths)
        .into_iter()
        .rfind(|e| e["parent"].is_null() && e["suite"] == candidate["suite"] && has_summary(e))
        .ok_or_else(|| EvalError("no baseline run for this suite".into()))
}

/// Every change to the agent itself, with what changed and the scores before and after, in
/// the autonomy audit log.
fn audit_change(paths: &Paths, config: &Config, event: &str, entry: &Value) {
    let before = baseline_for(paths, entry).ok().map(|b| b["summary"]["pass_rate"].clone());
    let mut changed: Vec<String> =
        entry["variant"]["config"].as_object().map(|c| c.keys().cloned().collect()).unwrap_or_default();
    changed.sort();
    let guard = clite_cron::guard::Guard::for_home(paths, config);
    let _ = std::fs::create_dir_all(&guard.directory);
    guard.audit(
        event,
        now(),
        json!({
            "variant": entry["id"],
            "changed": changed,
            "skills": entry.get("skills_written").cloned().unwrap_or_else(|| json!([])),
            "pass_rate_before": before,
            "pass_rate_after": entry["summary"]["pass_rate"],
            "tokens_per_success": entry["summary"]["tokens_per_success"],
            "by": "cli",
        }),
    );
}

/// Apply a variant to the real setup, remembering what it replaced.
pub fn promote(paths: &Paths, config: &Config, variant_id: &str) -> Result<Value, EvalError> {
    let mut entry = get_entry(paths, variant_id)?;
    if entry["kind"] == "code" {
        return eerr(format!(
            "code variants are not promoted; hand one over for review with `clite-rust evolve export {}`",
            entry["id"].as_str().unwrap_or("?")
        ));
    }
    let problems = gate(&entry, &baseline_for(paths, &entry)?, config);
    if !problems.is_empty() {
        return eerr(format!("not promoted: {}", problems.join("; ")));
    }
    // Validated again: the archive file may have been edited.
    let variant = Variant::from_value(&entry["variant"])?;
    let fail = |e: anyhow::Error| EvalError(format!("{e:#}"));
    let config_file = paths.config_file();
    let mut raw = read_yaml(&config_file).map_err(fail)?;
    // What the user's own file says (null: not set there), so rollback can unset it again.
    let mut previous = Map::new();
    let mut keys: Vec<&str> = variant.config.keys().map(String::as_str).collect();
    if !variant.prompt_append.is_empty() {
        keys.push(PROMPT_KEY);
    }
    for key in keys {
        let value = get_path(&raw, key).map(|v| serde_json::to_value(v).unwrap_or(Value::Null));
        previous.insert(key.to_string(), value.unwrap_or(Value::Null));
    }
    for skill in &variant.skills {
        if paths.skills_dir().join(&skill.name).join("SKILL.md").exists() {
            return eerr(format!("a skill named {} already exists; not overwritten", skill.name));
        }
    }
    for (key, value) in &variant.config {
        set_path(&mut raw, key, to_yaml(value));
    }
    if !variant.prompt_append.is_empty() {
        set_path(&mut raw, PROMPT_KEY, serde_yaml::Value::String(variant.prompt_append.clone()));
    }
    write_yaml(&config_file, &raw).map_err(fail)?;
    let mut written = Vec::new();
    for skill in &variant.skills {
        let target = paths.skills_dir().join(&skill.name).join("SKILL.md");
        let saved = std::fs::create_dir_all(target.parent().expect("a parent"))
            .and_then(|_| std::fs::write(&target, skill_text(skill)));
        saved.map_err(|e| EvalError(format!("{}: {e}", target.display())))?;
        written.push(skill.name.clone());
    }
    entry["status"] = json!("promoted");
    entry["promoted_at"] = json!(now());
    entry["previous"] = Value::Object(previous);
    entry["skills_written"] = json!(written);
    save_entry(paths, &entry)?;
    audit_change(paths, config, "evolve_promote", &entry);
    Ok(entry)
}

/// Undo a promotion: restore the replaced values and remove the skills it added.
pub fn rollback(paths: &Paths, config: &Config, variant_id: &str) -> Result<Value, EvalError> {
    let mut entry = get_entry(paths, variant_id)?;
    if entry["status"] != "promoted" {
        return eerr(format!(
            "variant {} is {}, not promoted",
            entry["id"].as_str().unwrap_or("?"),
            entry["status"].as_str().unwrap_or("None")
        ));
    }
    let fail = |e: anyhow::Error| EvalError(format!("{e:#}"));
    let config_file = paths.config_file();
    let mut raw = read_yaml(&config_file).map_err(fail)?;
    for (key, value) in entry["previous"].as_object().into_iter().flatten() {
        if value.is_null() {
            unset_path(&mut raw, key);
        } else {
            set_path(&mut raw, key, to_yaml(value));
        }
    }
    write_yaml(&config_file, &raw).map_err(fail)?;
    for name in entry["skills_written"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        // Only a plain skill name: the archive file may have been edited.
        if SKILL_NAME.is_match(name) {
            let _ = std::fs::remove_dir_all(paths.skills_dir().join(name));
        }
    }
    entry["status"] = json!("rolled_back");
    entry["rolled_back_at"] = json!(now());
    save_entry(paths, &entry)?;
    audit_change(paths, config, "evolve_rollback", &entry);
    Ok(entry)
}

/// One archive entry as `evolve list` prints it.
pub fn entry_line(entry: &Value) -> String {
    let score =
        if has_summary(entry) { format!("{:5.1}%", pass_rate(entry) * 100.0) } else { "   -  ".to_string() };
    let variant = &entry["variant"];
    let changed: Vec<String> = variant["config"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}={s}"),
            other => format!("{k}={}", repr(other)),
        })
        .collect();
    let mut parts = vec![changed.join(", ")];
    if variant["prompt_append"].as_str().is_some_and(|p| !p.is_empty()) {
        parts.push("+prompt".into());
    }
    if let Some(skills) = variant["skills"].as_array().filter(|s| !s.is_empty()) {
        parts.push(format!("+{} skill(s)", skills.len()));
    }
    if entry["kind"] == "code" {
        let count = entry["paths"].as_array().map_or(0, Vec::len);
        parts = vec![format!("code patch, {count} file(s)")];
    }
    let detail = match entry["error"].as_str().filter(|e| !e.is_empty()) {
        Some(error) => error.to_string(),
        None => {
            let joined = parts.join(" ").trim().to_string();
            if joined.is_empty() { "baseline".into() } else { joined }
        }
    };
    format!(
        "{}  {:<11} {score}  parent {:<8}  {}",
        entry["id"].as_str().unwrap_or("?"),
        entry["status"].as_str().unwrap_or("?"),
        entry["parent"].as_str().unwrap_or("-"),
        detail.chars().take(90).collect::<String>()
    )
}

#[cfg(test)]
#[path = "evolve_tests.rs"]
mod tests;
