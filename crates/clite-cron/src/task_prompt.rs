//! The prompt an autonomous run is given, and the directives its answer may carry back (port
//! of `cron/task_prompt.py` and the planning part of `cron/metacog.py`):
//! `FOLLOWUP[priority]: title :: what to do`, `ESCALATE: question` and `DEFAULT: what happens
//! without an answer`, and the plan JSON a planning run answers with.

use std::collections::{HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use crate::tasks::{PlanStep, Task, int_or, parse_priority, priority_name, text};

pub const MAX_FOLLOWUPS_PER_RUN: usize = 3;
pub const MAX_PLAN_STEPS: usize = 6;

static FOLLOWUP_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?m)^\s*FOLLOWUP(?:\[(?P<priority>\w+)\])?\s*:\s*(?P<title>.+?)\s*(?:::\s*(?P<prompt>.+))?\s*$",
    )
    .unwrap()
});
static ESCALATE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?m)^\s*ESCALATE\s*:\s*(?P<question>.+?)\s*$").unwrap());
static DEFAULT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?m)^\s*DEFAULT\s*:\s*(?P<default>.+?)\s*$").unwrap());
/// A directive whose text is still a template placeholder (`<short title>`) is not one.
static PLACEHOLDER: Lazy<Regex> = Lazy::new(|| Regex::new(r"^<[^>]*>$|^`").unwrap());

#[derive(Debug, Clone, PartialEq)]
pub struct Followup {
    pub title: String,
    pub prompt: String,
    pub priority: i64,
}

/// The follow-ups and the escalation question the agent wrote at the end of its answer.
pub fn parse_directives(answer: &str) -> (Vec<Followup>, Option<String>) {
    let mut followups = Vec::new();
    for caps in FOLLOWUP_RE.captures_iter(answer) {
        let title = caps["title"].trim().to_string();
        if PLACEHOLDER.is_match(&title) {
            continue;
        }
        let prompt = caps.name("prompt").map_or(title.clone(), |p| p.as_str().trim().to_string());
        let priority = caps
            .name("priority")
            .map_or(Ok(1), |p| parse_priority(&Value::String(p.as_str().to_string())))
            .unwrap_or(1);
        followups.push(Followup { title, prompt, priority });
    }
    followups.truncate(MAX_FOLLOWUPS_PER_RUN);
    let question = ESCALATE_RE
        .captures_iter(answer)
        .map(|c| c["question"].trim().to_string())
        .find(|q| !q.is_empty() && !PLACEHOLDER.is_match(q));
    (followups, question)
}

/// The `DEFAULT:` the run gave for its question, or `""`.
pub fn parse_default(answer: &str) -> String {
    let value = DEFAULT_RE.captures(answer).map(|c| c["default"].trim().to_string()).unwrap_or_default();
    if PLACEHOLDER.is_match(&value) { String::new() } else { value }
}

pub fn strip_directives(answer: &str) -> String {
    let once = FOLLOWUP_RE.replace_all(answer, "");
    let twice = ESCALATE_RE.replace_all(&once, "");
    DEFAULT_RE.replace_all(&twice, "").trim().to_string()
}

const METHOD: &str = "## How to solve it\n\
1. Understand: restate the goal and what \"done\" looks like. Gather facts with your tools \
(files, terminal, web, past sessions via session_search, memory) before deciding.\n\
2. Plan: pick the most direct approach; split independent sub-problems and hand them to \
delegate_task when that is faster.\n\
3. Act: use whichever tools fit, combining them (search → read → change → run).\n\
4. Verify with tools, not by assumption: run the test, re-read the file, re-fetch the page.\n\
5. If an approach fails, diagnose why and switch approach; do not repeat what already failed. \
A command refused by approval rules will stay refused: find another way or escalate.\n\
6. If only a person can unblock it (a decision, credential, payment, risky action), ask with \
clarify or end with ESCALATE.";

/// What the runner knows about the run's tools, for the prompt.
#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    /// `(toolset, tool names)`, sorted.
    pub inventory: Vec<(String, Vec<String>)>,
    /// The machines `terminal` can reach (`hosts` config), one per line; empty when none.
    pub machines: String,
    pub lessons: Vec<String>,
}

impl PromptContext {
    fn has_tool(&self, name: &str) -> bool {
        self.inventory.iter().any(|(_, names)| names.iter().any(|n| n == name))
    }
}

/// The whole first message of a task's run.
pub fn build_task_prompt(
    task: &Task,
    context: &PromptContext,
    prerequisites: &[(String, String)],
    subresults: &[(String, String)],
) -> String {
    let short = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let mut parts = vec![
        format!(
            "You are working autonomously on queued task {} (priority {}, attempt {} of {}). Nobody is watching \
             this run. Do the work with your tools, verify it, and finish with a self-contained answer: what you \
             did, what you found, and the result.",
            text(task, "id"),
            priority_name(int_or(task, "priority", 1)),
            int_or(task, "attempts", 1),
            int_or(task, "max_attempts", 1),
        ),
        format!("## Task: {}\n{}", text(task, "title"), text(task, "prompt")),
    ];
    if !prerequisites.is_empty() {
        let body: Vec<String> =
            prerequisites.iter().map(|(t, r)| format!("### {t}\n{}", short(r, 1500))).collect();
        parts.push(format!("## Results of the steps this one depends on\n{}", body.join("\n\n")));
    }
    if !subresults.is_empty() {
        let body: Vec<String> =
            subresults.iter().map(|(t, r)| format!("### {t}\n{}", short(r, 2000))).collect();
        parts.push(format!(
            "## Your plan's sub-tasks are done; combine their results into the final answer\n{}",
            body.join("\n\n")
        ));
    }
    let reply = text(task, "human_reply");
    if !reply.is_empty() {
        let question = match text(task, "escalation") {
            q if q.is_empty() => "(not recorded)".to_string(),
            q => q,
        };
        parts.push(format!(
            "## A person answered your earlier escalation\nYour question: {question}\nTheir answer: {reply}"
        ));
    }
    if !context.inventory.is_empty() {
        let lines: Vec<String> =
            context.inventory.iter().map(|(set, names)| format!("- {set}: {}", names.join(", "))).collect();
        parts.push(format!("## Tools available in this run\n{}", lines.join("\n")));
    }
    if !context.machines.is_empty() && (context.inventory.is_empty() || context.has_tool("terminal")) {
        parts.push(format!(
            "## Machines you can run commands on\n{}\nUse terminal with host=<name>. The same approval rules apply there.",
            context.machines
        ));
    }
    parts.push(METHOD.to_string());
    if !context.lessons.is_empty() {
        let lines: Vec<String> = context.lessons.iter().map(|l| format!("- {l}")).collect();
        parts.push(format!("## Lessons from similar past tasks\n{}", lines.join("\n")));
    }
    if let Some(log) = task.get("attempt_log").and_then(Value::as_array).filter(|l| !l.is_empty()) {
        let lines: Vec<String> = log
            .iter()
            .map(|e| {
                let attempt = e.get("attempt").map(|a| a.to_string()).unwrap_or_else(|| "None".into());
                format!("- attempt {attempt}: {}", e.get("note").and_then(Value::as_str).unwrap_or(""))
            })
            .collect();
        parts.push(format!("## Approaches already tried (do something different)\n{}", lines.join("\n")));
    }
    let feedback = text(task, "feedback");
    if !feedback.is_empty() {
        parts.push(format!("## Your previous attempt was not accepted\n{feedback}"));
    }
    if let Some(verify) = task.get("verify").and_then(Value::as_object).filter(|v| !v.is_empty()) {
        let rules: Vec<String> =
            verify.iter().map(|(k, v)| format!("{k}={}", crate::guard::py_json(v, false))).collect();
        parts.push(format!("## Your answer will be checked against: {}", rules.join(", ")));
    }
    parts.push(format!(
        // The examples sit mid-line on purpose: the parser only reads directives that start a
        // line, so a model (or the offline mock) quoting these instructions never triggers one.
        "## Protocol (optional lines at the very end of your answer)\n\
         - To queue follow-up work, add a line `FOLLOWUP[low|normal|high]: short title :: what to do` (at most \
         {MAX_FOLLOWUPS_PER_RUN}).\n\
         - Only when you need a person's decision, approval or credential to continue, add a line \
         `ESCALATE: one precise question` and stop. Add a line `DEFAULT: what you will do if nobody answers` \
         when there is a safe default; without one, the task waits for the answer."
    ));
    parts.join("\n\n")
}

// ── planning (cron/metacog.py) ───────────────────────────────────────────────────────────

pub fn plan_instructions() -> String {
    format!(
        "## Plan this task, do not do it yet\n\
Investigate only as much as you need (read files, list directories), then answer with ONE JSON\n\
object as your final message and nothing else:\n\n\
{{\"steps\": [{{\"key\": \"s1\", \"title\": \"<short>\", \"prompt\": \"<complete, self-contained instructions,\n  \
including how to know the step is done>\", \"depends_on\": [\"<keys of steps that must finish first>\"]}}]}}\n\n\
Use 2 to {MAX_PLAN_STEPS} steps. Each step runs later as its own unattended task that sees only its\n\
prompt and the results of the steps it depends on, so write every prompt to stand on its own.\n\
Steps without a dependency between them can run in parallel."
    )
}

/// The first `{...}` object in a model's answer.
pub fn json_object(answer: &str) -> Result<serde_json::Map<String, Value>, String> {
    let (Some(start), Some(end)) = (answer.find('{'), answer.rfind('}')) else {
        return Err("no JSON object in the answer".into());
    };
    if end < start {
        return Err("no JSON object in the answer".into());
    }
    match serde_json::from_str::<Value>(&answer[start..=end]) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err("not a JSON object".into()),
        Err(e) => Err(format!("the plan is not valid JSON: {e}")),
    }
}

/// Valid plan steps from a planning run's answer; an error when the plan is unusable.
pub fn parse_plan(answer: &str) -> Result<Vec<PlanStep>, String> {
    let data = json_object(answer)?;
    let steps = data
        .get("steps")
        .and_then(Value::as_array)
        .ok_or(format!("a plan needs 2 to {MAX_PLAN_STEPS} steps"))?;
    if !(2..=MAX_PLAN_STEPS).contains(&steps.len()) {
        return Err(format!("a plan needs 2 to {MAX_PLAN_STEPS} steps"));
    }
    let keys: Vec<String> = steps
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_object())
        .map(|(i, s)| match s.get("key") {
            Some(Value::String(k)) if !k.is_empty() => k.clone(),
            Some(v) if !v.is_null() && v != &Value::Bool(false) => v.to_string(),
            _ => format!("s{}", i + 1),
        })
        .collect();
    if keys.len() != steps.len() || keys.iter().collect::<HashSet<_>>().len() != keys.len() {
        return Err("every step needs a unique key".into());
    }
    let mut clean = Vec::new();
    for (key, step) in keys.iter().zip(steps) {
        let prompt = step.get("prompt").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if prompt.is_empty() {
            return Err(format!("step {key} has no prompt"));
        }
        let deps: Vec<String> = step
            .get("depends_on")
            .and_then(Value::as_array)
            .map(|d| {
                d.iter()
                    .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                    .filter(|d| keys.contains(d) && d != key)
                    .collect()
            })
            .unwrap_or_default();
        let title = match step.get("title").and_then(Value::as_str) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => prompt.clone(),
        };
        clean.push(PlanStep {
            key: key.clone(),
            title: title.chars().take(120).collect(),
            prompt,
            depends_on: deps,
        });
    }
    check_acyclic(&clean)?;
    Ok(clean)
}

fn check_acyclic(steps: &[PlanStep]) -> Result<(), String> {
    let mut graph: HashMap<&str, HashSet<&str>> =
        steps.iter().map(|s| (s.key.as_str(), s.depends_on.iter().map(String::as_str).collect())).collect();
    let mut done: HashSet<&str> = HashSet::new();
    while !graph.is_empty() {
        let ready: Vec<&str> =
            graph.iter().filter(|(_, deps)| deps.is_subset(&done)).map(|(k, _)| *k).collect();
        if ready.is_empty() {
            return Err("the plan's dependencies form a cycle".into());
        }
        for key in ready {
            done.insert(key);
            graph.remove(key);
        }
    }
    Ok(())
}

/// The run's step budget: fewer for easy work, more for hard.
pub fn step_budget(base: u32, difficulty: Option<&str>) -> u32 {
    let factor = match difficulty.unwrap_or("medium") {
        "easy" => 0.6,
        "hard" => 1.5,
        _ => 1.0,
    };
    ((base as f64 * factor) as u32).max(10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn directives_are_parsed_and_stripped() {
        let answer = "Done the first part.\n\
            FOLLOWUP[high]: Rotate logs :: compress /var/log older than 7 days\n\
            FOLLOWUP: Check backups\n\
            FOLLOWUP: <short title>\n\
            ESCALATE: <one precise question>\n\
            ESCALATE: Which bucket should I use?\n\
            DEFAULT: use the staging bucket\n";
        let (followups, question) = parse_directives(answer);
        assert_eq!(
            followups,
            vec![
                Followup {
                    title: "Rotate logs".into(),
                    prompt: "compress /var/log older than 7 days".into(),
                    priority: 2
                },
                Followup { title: "Check backups".into(), prompt: "Check backups".into(), priority: 1 },
            ]
        );
        assert_eq!(question.as_deref(), Some("Which bucket should I use?"));
        assert_eq!(parse_default(answer), "use the staging bucket");
        assert_eq!(strip_directives(answer), "Done the first part.");
        // The protocol text quotes the directives mid-line: it never triggers one.
        let prompt = build_task_prompt(
            &json!({"id": "t1", "prompt": "x"}).as_object().unwrap().clone(),
            &PromptContext::default(),
            &[],
            &[],
        );
        assert_eq!(parse_directives(&prompt), (vec![], None));
        assert_eq!(parse_default(&prompt), "");
        let many: String = (0..5).map(|n| format!("FOLLOWUP: t{n}\n")).collect();
        assert_eq!(parse_directives(&many).0.len(), MAX_FOLLOWUPS_PER_RUN);
    }

    #[test]
    fn the_prompt_carries_history_and_answers() {
        let task = json!({
            "id": "abc", "title": "Fix it", "prompt": "Fix the build", "priority": 2, "attempts": 2,
            "max_attempts": 3, "human_reply": "use clang", "escalation": "Which compiler?",
            "attempt_log": [{"attempt": 1, "note": "tried gcc"}], "feedback": "the answer had no evidence",
            "verify": {"must_contain": "OK"}
        });
        let context = PromptContext {
            inventory: vec![("terminal".into(), vec!["terminal".into()])],
            machines: "- db: ssh db.example".into(),
            lessons: vec!["check the lockfile".into()],
        };
        let prompt = build_task_prompt(
            task.as_object().unwrap(),
            &context,
            &[("Step A".into(), "a done".into())],
            &[],
        );
        for needle in [
            "queued task abc (priority high, attempt 2 of 3)",
            "## Task: Fix it\nFix the build",
            "### Step A\na done",
            "Your question: Which compiler?\nTheir answer: use clang",
            "- terminal: terminal",
            "## Machines you can run commands on",
            "- check the lockfile",
            "- attempt 1: tried gcc",
            "the answer had no evidence",
            "checked against: must_contain=\"OK\"",
        ] {
            assert!(prompt.contains(needle), "{needle}");
        }
    }

    #[test]
    fn plans_are_validated() {
        let good = r#"Here: {"steps": [{"key": "a", "title": "A", "prompt": "do a"},
            {"key": "b", "prompt": "do b", "depends_on": ["a", "zz", "b"]}]}"#;
        let steps = parse_plan(good).unwrap();
        assert_eq!(steps[1].depends_on, vec!["a"]);
        assert_eq!(steps[1].title, "do b");
        assert!(parse_plan("no json").is_err());
        assert!(parse_plan(r#"{"steps": [{"prompt": "x"}]}"#).unwrap_err().contains("2 to"));
        assert!(
            parse_plan(r#"{"steps": [{"key": "a", "prompt": "x"}, {"key": "a", "prompt": "y"}]}"#).is_err()
        );
        assert!(
            parse_plan(r#"{"steps": [{"key": "a", "prompt": ""}, {"key": "b", "prompt": "y"}]}"#).is_err()
        );
        let cycle = r#"{"steps": [{"key": "a", "prompt": "x", "depends_on": ["b"]}, {"key": "b", "prompt": "y", "depends_on": ["a"]}]}"#;
        assert!(parse_plan(cycle).unwrap_err().contains("cycle"));
        assert_eq!(step_budget(60, Some("easy")), 36);
        assert_eq!(step_budget(60, Some("hard")), 90);
        assert_eq!(step_budget(5, None), 10);
    }
}
