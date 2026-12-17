//! `clarify`: ask the user a question and wait for the answer (port of `builtin/clarify.py`).

use async_trait::async_trait;
use clite_core::{Tool, ToolContext};
use serde_json::{Value, json};

use crate::util::{arg_str, error};

pub const MAX_CHOICES: usize = 4;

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
         options are known; the user can always type their own answer. Do not use it for things you can \
         find out yourself, or to ask permission for routine steps."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "description": "The question, phrased so it can be answered briefly."},
                "choices": {"type": "array", "items": {"type": "string"}, "description": "Up to 4 suggested answers."},
            },
            "required": ["question"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let question = arg_str(&args, "question").unwrap_or_default().trim().to_string();
        if question.is_empty() {
            return error("question is required");
        }
        let choices: Vec<String> = match args.get("choices") {
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .filter(|s| !s.trim().is_empty())
                .take(MAX_CHOICES)
                .collect(),
            _ => Vec::new(),
        };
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
