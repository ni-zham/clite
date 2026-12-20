//! `clarify`: ask the user a question and wait for the answer (port of `builtin/clarify.py`).

use async_trait::async_trait;
use clite_core::{ClarifyChoice, Tool, ToolContext};
use serde_json::{Value, json};

use crate::util::{arg_str, error};

pub const MAX_CHOICES: usize = 4;
/// A label longer than this is cut: it has to fit on a button.
pub const MAX_LABEL_CHARS: usize = 80;
pub const MAX_DESCRIPTION_CHARS: usize = 200;

fn cut(text: &str, max: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        format!("{}…", one_line.chars().take(max - 1).collect::<String>())
    }
}

/// The suggested answers: plain strings, or `{label, description}` objects.
pub fn parse_choices(value: Option<&Value>) -> Vec<ClarifyChoice> {
    let Some(Value::Array(items)) = value else { return Vec::new() };
    let mut out: Vec<ClarifyChoice> = Vec::new();
    for item in items {
        let (label, description) = match item {
            Value::String(s) => (s.clone(), String::new()),
            Value::Object(map) => {
                let text = |k: &str| map.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
                let label = ["label", "text", "title", "value"]
                    .iter()
                    .map(|k| text(k))
                    .find(|s| !s.trim().is_empty());
                (label.unwrap_or_default(), text("description"))
            }
            Value::Null => continue,
            other => (other.to_string(), String::new()),
        };
        let label = cut(&label, MAX_LABEL_CHARS);
        if label.is_empty() || out.iter().any(|c| c.label == label) {
            continue;
        }
        out.push(ClarifyChoice::with_description(label, cut(&description, MAX_DESCRIPTION_CHARS)));
        if out.len() == MAX_CHOICES {
            break;
        }
    }
    out
}

pub struct ClarifyTool;

#[async_trait]
impl Tool for ClarifyTool {
    fn name(&self) -> &str {
        "clarify"
    }
    fn toolset(&self) -> &str {
        "clarify"
    }
    fn description(&self) -> &str {
        "Ask the user a question when you cannot proceed without their decision: the request is ambiguous \
         in a way that changes the work, or a choice is theirs to make. Offer up to 4 choices when the \
         options are known, each a short label with an optional one-line description; the user picks one \
         or types their own answer. Do not use it for things you can \
         find out yourself, or to ask permission for routine steps."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "description": "The question, phrased so it can be answered briefly."},
                "choices": {
                    "type": "array",
                    "description": "Up to 4 suggested answers. The user can always type another answer instead.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": {"type": "string", "description": "The answer, a few words."},
                            "description": {"type": "string", "description": "Optional: what choosing it means."},
                        },
                        "required": ["label"],
                    },
                },
            },
            "required": ["question"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let question = arg_str(&args, "question").unwrap_or_default().trim().to_string();
        if question.is_empty() {
            return error("question is required");
        }
        let choices = parse_choices(args.get("choices"));
        if ctx.unattended() {
            // An unattended run's approver may take the question for a person to answer later
            // (the autonomous loop escalates it); the plain unattended approver takes none.
            if let Some(note) = ctx.approver.clarify(question.clone(), choices).await {
                return json!({"question": question, "answer": "", "note": note}).to_string();
            }
            return error(
                "There is no user to ask in this context. Choose the most reasonable option yourself, \
                 say which one you chose, and continue.",
            );
        }
        match ctx.approver.clarify(question.clone(), choices).await {
            Some(answer) if !answer.trim().is_empty() => {
                json!({"question": question, "answer": answer.trim()}).to_string()
            }
            _ => json!({
                "question": question,
                "answer": "",
                "note": "The user did not answer. Use your best judgment.",
            })
            .to_string(),
        }
    }
}
