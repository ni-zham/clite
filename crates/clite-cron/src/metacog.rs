//! Metacognition for autonomous tasks: think about the task before and after doing it (port
//! of `cron/metacog.py`).
//!
//! Built in the harness because models are poorly calibrated about themselves, and telling
//! them so does not fix it; structure around the model does:
//!
//! * **Assessment** before a run (a cheap model): difficulty, the probability of getting it
//!   right, whether the request lacks something only the user can supply, and whether it
//!   needs a plan. The loop uses it to choose the model and step budget, to ask *before*
//!   spending a run on an underspecified request, and to switch to planning.
//! * **Critic** after a run: a cheap model judges whether the answer actually accomplishes the
//!   task (the deterministic verifier only catches broken shapes). A broken critic is a
//!   warning, never a crash.
//! * **Calibration log**: every assessed run's predicted confidence next to its verified
//!   outcome, summarised as a Brier score and expected calibration error
//!   (`clite-rust cron tasks calibration`).
//!
//! The planning prompt and its parser live in [`crate::task_prompt`] (`plan_instructions`,
//! `parse_plan`), as does the step budget.

use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::scheduler::SideModel;
use crate::tasks::{Task, clip, id, text};

pub const DIFFICULTIES: &[&str] = &["easy", "medium", "hard"];
const CALIBRATION_KEEP: usize = 500;

static OBJECT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)\{.*\}").unwrap());

/// The first `{...}` in `text` (greedy, as `re.search(r"\{.*\}", text, re.DOTALL)`), parsed.
pub fn json_object(text: &str) -> Result<Map<String, Value>, String> {
    let found = OBJECT.find(text).ok_or("no JSON object in the answer")?;
    match serde_json::from_str::<Value>(found.as_str()) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err("not a JSON object".into()),
        Err(e) => Err(e.to_string()),
    }
}

// ── assessment ───────────────────────────────────────────────────────────────────────────

/// What a cheap model thinks of a task before it runs. Stored on the task as `assessment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Assessment {
    pub difficulty: String,
    pub confidence: f64,
    pub ambiguous: bool,
    pub question: String,
    pub needs_plan: bool,
    pub reason: String,
    /// A decision that is the user's to make (see [`OWNER_CATEGORIES`]); empty when none.
    pub owner_decision: String,
    pub known: String,
    pub unknown: String,
    pub options: Option<Vec<String>>,
    pub recommendation: String,
    pub risk: String,
}

impl Default for Assessment {
    fn default() -> Self {
        Assessment {
            difficulty: "medium".into(),
            confidence: 0.5,
            ambiguous: false,
            question: String::new(),
            needs_plan: false,
            reason: String::new(),
            owner_decision: String::new(),
            known: String::new(),
            unknown: String::new(),
            options: None,
            recommendation: String::new(),
            risk: String::new(),
        }
    }
}

impl Assessment {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The assessment a task already carries, if any.
    pub fn of_task(task: &Task) -> Option<Assessment> {
        let stored = task.get("assessment").filter(|a| a.is_object())?;
        serde_json::from_value(stored.clone()).ok()
    }

    /// The escalation for an owner decision: a summary of choices, not an open question.
    pub fn owner_brief(&self) -> String {
        let mut lines =
            vec![format!("This is your decision ({}), so I have not started on it.", self.owner_decision)];
        if !self.known.is_empty() {
            lines.push(format!("What I know: {}", self.known));
        }
        if !self.unknown.is_empty() {
            lines.push(format!("What I do not know: {}", self.unknown));
        }
        for (index, option) in self.options.iter().flatten().enumerate() {
            lines.push(format!("Option {}: {option}", index + 1));
        }
        if !self.recommendation.is_empty() {
            lines.push(format!("My recommendation: {}", self.recommendation));
        }
        if !self.risk.is_empty() {
            lines.push(format!("Risk: {}", self.risk));
        }
        lines.push("Reply with the option (or your own instruction) and I will carry it out.".into());
        lines.join("\n")
    }
}

/// Decisions that always belong to the user: the loop escalates them before trying, with a
/// summary of choices. Fixed in code, like the destructive catalogue.
pub const OWNER_CATEGORIES: &[&str] = &[
    "money (paying, buying, refunds, subscriptions, transfers, pricing)",
    "legal (contracts, terms, licences, compliance, anything signed or agreed to)",
    "personal relationships (writing to or about people in the user's name on personal matters)",
    "production systems (changing what live users or customers depend on)",
    "anything irreversible (that cannot be undone or rolled back)",
];

const ASSESS_PROMPT: &str = r#"Before an autonomous agent starts a task, assess it. The agent has tools (files,
terminal, web, memory) but nobody to ask during the run. Answer with ONE JSON object only:

{"difficulty": "easy|medium|hard",
  "confidence": <probability 0.0-1.0 that the agent completes it correctly>,
  "ambiguous": <true only if essential information is missing that ONLY the user can give>,
  "question": "<the one question to ask the user when ambiguous, else empty>",
  "needs_plan": <true if it has several dependent stages worth doing as separate sub-tasks>,
  "reason": "<one short sentence>",
  "owner_decision": "<the category below when the task needs a decision that is the user's to
     make, else empty>",
  "known": "<when owner_decision: what you already know that bears on it>",
  "unknown": "<when owner_decision: what you do not know>",
  "options": ["<when owner_decision: 2-4 concrete choices>"],
  "recommendation": "<when owner_decision: which option you recommend and why>",
  "risk": "<when owner_decision: what can go wrong>"}

Decisions that are ALWAYS the user's, however capable the agent is: {owner_categories}. Doing
routine work in those areas that the user already decided on (e.g. checking a server they
asked to keep healthy) is not a new decision; choosing, committing or changing them is.

Be honest: a vague or open-ended task is not "easy", and things the agent can look up are not
"ambiguous".

Task: {title}
{prompt}
"#;

fn str_of(data: &Map<String, Value>, key: &str, limit: usize) -> String {
    let value = match data.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(false)) => String::new(),
        Some(other) => other.to_string(),
    };
    clip(&value, limit)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// An [`Assessment`] from the model's answer; `Err` when it holds no usable JSON object.
pub fn parse_assessment(answer: &str) -> Result<Assessment, String> {
    let data = json_object(answer)?;
    let difficulty = str_of(&data, "difficulty", 100).to_lowercase();
    let confidence = match data.get("confidence") {
        None => 0.5,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.5),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.5),
        Some(_) => 0.5,
    };
    let options: Vec<String> = data
        .get("options")
        .and_then(Value::as_array)
        .map(|l| {
            l.iter()
                .map(|o| o.as_str().map(str::to_string).unwrap_or_else(|| o.to_string()))
                .filter(|o| !o.trim().is_empty())
                .map(|o| clip(&o, 300))
                .take(4)
                .collect()
        })
        .unwrap_or_default();
    Ok(Assessment {
        difficulty: if DIFFICULTIES.contains(&difficulty.as_str()) { difficulty } else { "medium".into() },
        confidence: confidence.clamp(0.0, 1.0),
        ambiguous: truthy(data.get("ambiguous")),
        question: str_of(&data, "question", 500),
        needs_plan: truthy(data.get("needs_plan")),
        reason: str_of(&data, "reason", 300),
        owner_decision: str_of(&data, "owner_decision", 120),
        known: str_of(&data, "known", 600),
        unknown: str_of(&data, "unknown", 600),
        options: (!options.is_empty()).then_some(options),
        recommendation: str_of(&data, "recommendation", 400),
        risk: str_of(&data, "risk", 400),
    })
}

/// A cheap model's assessment of a task (`title`, `prompt`), or `None` when it cannot be had.
pub async fn assess(task: &Task, side: &dyn SideModel) -> Option<Assessment> {
    let prompt = ASSESS_PROMPT
        .replace("{owner_categories}", &OWNER_CATEGORIES.join("; "))
        .replace("{title}", &text(task, "title"))
        .replace("{prompt}", &clip(&text(task, "prompt"), 4000));
    let reply = match side.complete("assess", &prompt, 300, 0.0).await {
        Ok(reply) => reply,
        Err(e) => {
            tracing::info!("assessment of task {} failed: {e}", id(task));
            return None;
        }
    };
    parse_assessment(&reply.text)
        .map_err(|e| tracing::info!("assessment of task {} failed: {e}", id(task)))
        .ok()
}

// ── critic ───────────────────────────────────────────────────────────────────────────────

const CRITIC_PROMPT: &str = r#"You check an autonomous agent's final answer. Decide whether it actually
accomplishes the task, judging only from the answer itself. Fail it when it: does something other
than what was asked, leaves part of the task undone, claims results without showing evidence
(what was run, what was found), or asks the user to do the work. Pass it when the task is done
or honestly reported as impossible with the exact blocker.

Answer with ONE JSON object only: {"pass": true|false, "reason": "<one sentence>"}

Task: {title}
{prompt}

Answer:
{answer}
"#;

/// The critic's verdict on `answer`: `Ok((passed, reason))`, `Err` when it could not judge.
pub async fn critic(task: &Task, answer: &str, side: &dyn SideModel) -> Result<(bool, String), String> {
    let prompt = CRITIC_PROMPT
        .replace("{title}", &text(task, "title"))
        .replace("{prompt}", &clip(&text(task, "prompt"), 3000))
        .replace("{answer}", &clip(answer, 6000));
    let reply = side.complete("critic", &prompt, 200, 0.0).await.map_err(|e| e.to_string())?;
    let data = json_object(&reply.text)?;
    let reason = match str_of(&data, "reason", 2000) {
        r if r.is_empty() => "the critic rejected the answer".to_string(),
        r => r,
    };
    Ok((truthy(data.get("pass")), reason))
}

// ── calibration ──────────────────────────────────────────────────────────────────────────

/// `<cron>/autonomy/calibration.json`, for the autonomy directory `directory`.
pub fn calibration_path(directory: &Path) -> PathBuf {
    directory.join("calibration.json")
}

fn read_entries(directory: &Path) -> Vec<Value> {
    std::fs::read_to_string(calibration_path(directory))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().cloned())
        .map(|l| l.into_iter().filter(Value::is_object).collect())
        .unwrap_or_default()
}

/// Keep one assessed run's predicted confidence next to whether it succeeded.
pub fn record_calibration(directory: &Path, task_id: &str, assessment: &Assessment, success: bool, now: f64) {
    let entry = json!({
        "at": now,
        "task": task_id,
        "confidence": assessment.confidence,
        "difficulty": assessment.difficulty,
        "success": success,
    });
    let written = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(directory)?;
        let _lock = clite_state::FileLock::acquire(&directory.join(".calibration.lock"))?;
        let mut entries = read_entries(directory);
        entries.push(entry);
        let keep = entries.len().saturating_sub(CALIBRATION_KEEP);
        crate::write_json(&calibration_path(directory), &Value::Array(entries.split_off(keep)))
    })();
    if let Err(e) = written {
        tracing::debug!("could not record calibration: {e}");
    }
}

fn round(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

/// Brier score (lower is better), expected calibration error, and per-bin rows.
pub fn calibration_report(directory: &Path, bins: usize) -> Value {
    let entries: Vec<(f64, f64, String)> = read_entries(directory)
        .iter()
        .map(|e| {
            let success = match e.get("success") {
                Some(Value::Bool(b)) => f64::from(u8::from(*b)),
                Some(v) => v.as_f64().unwrap_or(0.0),
                None => 0.0,
            };
            (
                e.get("confidence").and_then(Value::as_f64).unwrap_or(0.0),
                success,
                e.get("difficulty").and_then(Value::as_str).unwrap_or("").to_string(),
            )
        })
        .collect();
    if entries.is_empty() {
        return json!({"n": 0});
    }
    let n = entries.len() as f64;
    let brier = entries.iter().map(|(c, s, _)| (c - s).powi(2)).sum::<f64>() / n;
    let (mut rows, mut ece) = (Vec::new(), 0.0);
    for index in 0..bins {
        let (low, high) = (index as f64 / bins as f64, (index + 1) as f64 / bins as f64);
        let group: Vec<&(f64, f64, String)> = entries
            .iter()
            .filter(|(c, _, _)| (low <= *c && *c < high) || (index == bins - 1 && *c == 1.0))
            .collect();
        if group.is_empty() {
            continue;
        }
        let size = group.len() as f64;
        let predicted = group.iter().map(|g| g.0).sum::<f64>() / size;
        let actual = group.iter().map(|g| g.1).sum::<f64>() / size;
        ece += size / n * (predicted - actual).abs();
        rows.push(json!({
            "range": format!("{low:.1}-{high:.1}"),
            "n": group.len(),
            "predicted": round(predicted, 3),
            "actual": round(actual, 3),
        }));
    }
    let mut by_difficulty = Map::new();
    for level in DIFFICULTIES {
        let group: Vec<_> = entries.iter().filter(|e| e.2 == *level).collect();
        if !group.is_empty() {
            let success = group.iter().map(|g| g.1).sum::<f64>() / group.len() as f64;
            by_difficulty.insert((*level).into(), json!({"n": group.len(), "success": round(success, 3)}));
        }
    }
    json!({
        "n": entries.len(),
        "brier": round(brier, 4),
        "ece": round(ece, 4),
        "bins": rows,
        "by_difficulty": by_difficulty,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scripted;

    fn task(title: &str, prompt: &str) -> Task {
        json!({"id": "t1", "title": title, "prompt": prompt}).as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn an_assessment_is_parsed_and_clamped() {
        let side = Scripted::new(&[
            "Sure: {\"difficulty\": \"HARD\", \"confidence\": 1.7, \"ambiguous\": false, \"needs_plan\": true, \"reason\": \"many steps\"}",
        ]);
        let a = assess(&task("Migrate the DB", "move it"), &side).await.unwrap();
        assert_eq!((a.difficulty.as_str(), a.confidence, a.needs_plan), ("hard", 1.0, true));
        let (kind, prompt) = side.prompts.lock().unwrap()[0].clone();
        assert_eq!(kind, "assess");
        assert!(prompt.contains("Task: Migrate the DB\nmove it"));
        assert!(prompt.contains("money (paying, buying"));
        assert!(assess(&task("x", "y"), &Scripted::new(&["no json here"])).await.is_none());
        assert!(assess(&task("x", "y"), &Scripted::new(&[])).await.is_none());
        let odd = parse_assessment(r#"{"difficulty": "weird", "confidence": "n/a"}"#).unwrap();
        assert_eq!((odd.difficulty.as_str(), odd.confidence), ("medium", 0.5));
    }

    #[test]
    fn an_owner_decision_reads_as_a_set_of_choices() {
        let a = parse_assessment(
            r#"{"owner_decision": "money", "known": "two plans", "options": ["cheap", "", "fast"],
                "recommendation": "cheap", "risk": "lock-in"}"#,
        )
        .unwrap();
        let brief = a.owner_brief();
        assert!(brief.starts_with("This is your decision (money), so I have not started on it."));
        assert!(brief.contains("Option 1: cheap\nOption 2: fast"));
        assert!(brief.contains("My recommendation: cheap\nRisk: lock-in"));
        assert!(brief.ends_with("I will carry it out."));
        let mut stored = task("x", "y");
        stored.insert("assessment".into(), a.to_json());
        assert_eq!(Assessment::of_task(&stored), Some(a));
    }

    #[tokio::test]
    async fn the_critic_passes_or_fails_an_answer() {
        let side = Scripted::new(&[r#"{"pass": false, "reason": "no evidence shown"}"#, r#"{"pass": true}"#]);
        let t = task("Check disks", "df -h on web1");
        assert_eq!(critic(&t, "fine", &side).await, Ok((false, "no evidence shown".into())));
        assert!(critic(&t, "40% used (df -h)", &side).await.unwrap().0);
        assert!(critic(&t, "x", &side).await.is_err());
        assert!(side.prompts.lock().unwrap()[0].1.contains("Answer:\nfine"));
    }

    #[test]
    fn calibration_reports_brier_and_ece() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(calibration_report(dir.path(), 5), json!({"n": 0}));
        let a = |c: f64, d: &str| Assessment { confidence: c, difficulty: d.into(), ..Assessment::default() };
        record_calibration(dir.path(), "a", &a(0.9, "easy"), true, 1.0);
        record_calibration(dir.path(), "b", &a(0.9, "easy"), false, 2.0);
        record_calibration(dir.path(), "c", &a(0.2, "hard"), false, 3.0);
        record_calibration(dir.path(), "d", &a(1.0, "hard"), true, 4.0);
        let r = calibration_report(dir.path(), 5);
        assert_eq!(r["n"], 4);
        // ((0.1)^2 + (0.9)^2 + (0.2)^2 + 0) / 4
        assert_eq!(r["brier"], 0.215);
        assert_eq!(r["by_difficulty"]["easy"], json!({"n": 2, "success": 0.5}));
        let bins = r["bins"].as_array().unwrap();
        assert_eq!(bins[0], json!({"range": "0.2-0.4", "n": 1, "predicted": 0.2, "actual": 0.0}));
        assert_eq!(bins.last().unwrap()["range"], "0.8-1.0");
        assert_eq!(bins.last().unwrap()["n"], 3);
        // |0.2-0| * 1/4 + |0.9333-0.6667| * 3/4
        assert_eq!(r["ece"], 0.25);
    }
}
