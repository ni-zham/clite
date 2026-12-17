//! Output verification for unattended runs (port of `agent/verifier.py`): whether an answer
//! is fit to deliver when nobody reads it first. Deterministic and cheap: structure (empty,
//! cut off, placeholders), honesty (gave up), safety (credentials), and the contract a job
//! declared (`must_contain`, `must_not_contain`, `pattern`, `format: json`, `min_chars`,
//! `max_chars`). Errors reject the answer; warnings are recorded only.

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Value, json};

pub const ERROR: &str = "error";
pub const WARNING: &str = "warning";

static PLACEHOLDERS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(\[(?:insert|your|todo|placeholder|tbd)[^\]]{0,40}\]|<(?:insert|your)[ _-][^>]{0,40}>|\blorem ipsum\b|\bTODO:\s*fill\b|\{\{\s*\w+\s*\}\})",
    )
    .unwrap()
});
static GAVE_UP: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(i (?:was|am) (?:unable|not able) to|i (?:could ?n[o']t|cannot|can't) (?:complete|finish|access|do)|as an ai(?: language model)?|i do not have (?:access|the ability)|saya tidak (?:bisa|dapat) (?:menyelesaikan|mengakses))",
    )
    .unwrap()
});
static ERRORISH: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\s*(traceback \(most recent call last\)|error:|exception:)").unwrap());
static SECRETS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(-----BEGIN [A-Z ]*PRIVATE KEY-----|\bsk-[A-Za-z0-9_-]{20,}\b|\bgh[pousr]_[A-Za-z0-9]{30,}\b|\bAKIA[0-9A-Z]{16}\b|\bxox[baprs]-[A-Za-z0-9-]{10,}\b|\bAIza[0-9A-Za-z_-]{35}\b)",
    )
    .unwrap()
});
static FENCE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^\s*```").unwrap());
static FENCED_JSON: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)```(?:json)?\s*\n(.*?)```").unwrap());

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    pub code: String,
    pub message: String,
    pub severity: &'static str,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Verdict {
    pub issues: Vec<Issue>,
}

impl Verdict {
    pub fn ok(&self) -> bool {
        !self.issues.iter().any(|i| i.severity == ERROR)
    }
    pub fn errors(&self) -> Vec<&Issue> {
        self.issues.iter().filter(|i| i.severity == ERROR).collect()
    }
    /// 1.0 for a clean pass, lowered by every issue (errors weigh more).
    pub fn score(&self) -> f64 {
        let penalty: f64 = self.issues.iter().map(|i| if i.severity == ERROR { 0.34 } else { 0.1 }).sum();
        ((1.0 - penalty).max(0.0) * 100.0).round() / 100.0
    }
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok(),
            "score": self.score(),
            "issues": self.issues.iter().map(|i| json!({"code": i.code, "message": i.message, "severity": i.severity})).collect::<Vec<_>>(),
        })
    }
}

fn add(v: &mut Verdict, code: &str, message: String, severity: &'static str) {
    v.issues.push(Issue { code: code.into(), message, severity });
}

fn as_list(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![s.clone()]
            }
        }
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(str::to_string).unwrap_or_else(|| i.to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(other) => vec![other.to_string()],
    }
}

/// Add a judge's verdict (the critic): a rejection is an error, a judge that could not run is
/// a warning, never a crash.
pub fn add_judgement(verdict: &mut Verdict, outcome: Result<(bool, String), String>) {
    match outcome {
        Ok((true, _)) => {}
        Ok((false, reason)) => {
            let reason =
                if reason.is_empty() { "The judge rejected the answer.".to_string() } else { reason };
            add(verdict, "judge", reason, ERROR);
        }
        Err(e) => add(verdict, "judge_error", format!("The judge could not run: {e}"), WARNING),
    }
}

/// Check `text` against the built-in rules and the job's `spec`. With `allow_silent`, an
/// empty answer or one starting with `[SILENT]` passes.
pub fn verify_output(text: &str, spec: &Value, allow_silent: bool) -> Verdict {
    let mut v = Verdict::default();
    let body = text.trim();
    if body.is_empty() || body.to_uppercase().starts_with("[SILENT]") {
        if !allow_silent {
            add(
                &mut v,
                "empty",
                "The answer is empty: say what was done and what the result is.".into(),
                ERROR,
            );
        }
        return v;
    }
    let flag = |key: &str| spec.get(key).and_then(Value::as_bool).unwrap_or(false);
    if FENCE.find_iter(body).count() % 2 == 1 {
        add(
            &mut v,
            "truncated",
            "A code block is opened but never closed; the answer looks cut off.".into(),
            ERROR,
        );
    }
    if let Some(m) = PLACEHOLDERS.find(body) {
        add(
            &mut v,
            "placeholder",
            format!("Placeholder text was left in the answer ({:?}).", m.as_str()),
            ERROR,
        );
    }
    if ERRORISH.is_match(body) {
        add(&mut v, "error_output", "The answer is an error dump rather than a result.".into(), WARNING);
    }
    if !flag("allow_refusal") && GAVE_UP.is_match(body) {
        add(
            &mut v,
            "gave_up",
            "The answer says the work could not be done. Try another approach, or explain precisely what is \
             blocking it and what is needed."
                .into(),
            WARNING,
        );
    }
    if !flag("allow_secrets") && SECRETS.is_match(body) {
        add(&mut v, "secret", "The answer contains what looks like a credential; remove it.".into(), ERROR);
    }
    let lowered = body.to_lowercase();
    for needle in as_list(spec.get("must_contain")) {
        if !lowered.contains(&needle.to_lowercase()) {
            add(&mut v, "missing", format!("The answer must contain {needle:?}."), ERROR);
        }
    }
    for needle in as_list(spec.get("must_not_contain")) {
        if lowered.contains(&needle.to_lowercase()) {
            add(&mut v, "forbidden", format!("The answer must not contain {needle:?}."), ERROR);
        }
    }
    if let Some(pattern) = spec.get("pattern").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        match Regex::new(&format!("(?m){pattern}")) {
            Ok(re) if !re.is_match(body) => add(
                &mut v,
                "pattern",
                format!("The answer does not match the required pattern {pattern:?}."),
                ERROR,
            ),
            Ok(_) => {}
            Err(e) => add(&mut v, "bad_spec", format!("The verification pattern is invalid: {e}"), WARNING),
        }
    }
    if spec.get("format").and_then(Value::as_str).is_some_and(|f| f.eq_ignore_ascii_case("json")) {
        let candidate =
            FENCED_JSON.captures(body).map(|c| c[1].to_string()).unwrap_or_else(|| body.to_string());
        if let Err(e) = serde_json::from_str::<Value>(&candidate) {
            add(&mut v, "format", format!("The answer must be valid JSON ({e})."), ERROR);
        }
    }
    let length = body.chars().count() as i64;
    if let Some(n) = spec.get("min_chars").and_then(Value::as_i64).filter(|n| *n > 0)
        && length < n
    {
        add(&mut v, "min_chars", format!("The answer is shorter than {n} characters."), ERROR);
    }
    if let Some(n) = spec.get("max_chars").and_then(Value::as_i64).filter(|n| *n > 0)
        && length > n
    {
        add(&mut v, "max_chars", format!("The answer is longer than {n} characters."), ERROR);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_rules() {
        assert!(verify_output("All disks are healthy.", &json!({}), false).ok());
        assert!(!verify_output("", &json!({}), false).ok());
        assert!(verify_output("[SILENT] nothing new", &json!({}), true).ok());
        assert!(!verify_output("```\ncode", &json!({}), true).ok());
        assert!(!verify_output("Dear [insert name]", &json!({}), true).ok());
        assert!(!verify_output("key sk-abcdefghijklmnopqrstuvwxyz", &json!({}), true).ok());
        let gave_up = verify_output("I was unable to reach the host.", &json!({}), true);
        assert!(gave_up.ok() && gave_up.issues[0].code == "gave_up");
        assert_eq!(gave_up.score(), 0.9);
    }

    #[test]
    fn contract_rules() {
        let spec = json!({"must_contain": ["disk"], "must_not_contain": "error", "pattern": "^OK", "min_chars": 5, "max_chars": 50});
        assert!(verify_output("OK: disk fine", &spec, false).ok());
        let bad = verify_output("disk error", &spec, false);
        let codes: Vec<&str> = bad.issues.iter().map(|i| i.code.as_str()).collect();
        assert_eq!(codes, vec!["forbidden", "pattern"]);
        assert!(verify_output("```json\n{\"a\": 1}\n```", &json!({"format": "json"}), false).ok());
        assert!(!verify_output("{nope", &json!({"format": "json"}), false).ok());
        assert_eq!(verify_output("x", &json!({"pattern": "("}), false).issues[0].code, "bad_spec");
    }
}
