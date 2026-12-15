//! `todo`: the agent's task list for multi-step work (port of `builtin/todo.py` and
//! `agent/todo.py`). The list lives in the session's shared state under the key `"todo"`.

use async_trait::async_trait;
use clite_core::{SessionState, Tool, ToolContext};
use serde_json::{Map, Value, json};

use crate::util::{arg_bool, error};

pub const STATE_KEY: &str = "todo";
pub const STATUSES: [&str; 4] = ["pending", "in_progress", "completed", "cancelled"];
pub const MAX_ITEMS: usize = 100;

fn mark(status: &str) -> &'static str {
    match status {
        "in_progress" => "[>]",
        "completed" => "[x]",
        "cancelled" => "[~]",
        _ => "[ ]",
    }
}

/// Python's `str()` of a JSON value.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn items_of(value: Option<Value>) -> Vec<Map<String, Value>> {
    match value {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The session's todo items as `(id, content, status)`, in order (for `/tasks`).
pub fn todo_items(state: &SessionState) -> Vec<(String, String, String)> {
    items_of(state.get(STATE_KEY))
        .into_iter()
        .map(|m| {
            let get = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
            (get("id"), get("content"), get("status"))
        })
        .collect()
}

/// Unfinished items as text, re-attached after a context compression so the plan survives it.
/// Empty when nothing is pending or in progress.
pub fn format_active(state: &SessionState) -> String {
    let active: Vec<String> = todo_items(state)
        .into_iter()
        .filter(|(_, _, s)| s == "pending" || s == "in_progress")
        .map(|(id, content, status)| format!("- {} {id}. {content}", mark(&status)))
        .collect();
    if active.is_empty() {
        return String::new();
    }
    format!("[Your task list was preserved across the context summary:]\n{}", active.join("\n"))
}

fn clean(item: &Value, index: usize) -> Result<Map<String, Value>, String> {
    let Value::Object(obj) = item else {
        return Err("each todo must be an object with id, content and status".into());
    };
    let truthy = |k: &str| crate::util::truthy(obj.get(k));
    let content = if truthy("content") { py_str(&obj["content"]).trim().to_string() } else { String::new() };
    if content.is_empty() {
        return Err("each todo needs content".into());
    }
    let status = if truthy("status") { py_str(&obj["status"]) } else { "pending".to_string() };
    if !STATUSES.contains(&status.as_str()) {
        return Err(format!(
            "invalid status {}; use one of {}",
            crate::patching::py_repr(&status),
            STATUSES.join(", ")
        ));
    }
    let id = if truthy("id") { py_str(&obj["id"]) } else { (index + 1).to_string() };
    let mut m = Map::new();
    m.insert("id".into(), json!(id));
    m.insert("content".into(), json!(content));
    m.insert("status".into(), json!(status));
    Ok(m)
}

/// Replace the list, or with `merge` update items by id and append new ones.
pub fn write_todos(state: &SessionState, todos: &[Value], merge: bool) -> Result<Vec<Value>, String> {
    let cleaned = todos.iter().enumerate().map(|(i, t)| clean(t, i)).collect::<Result<Vec<_>, _>>()?;
    Ok(state.update(STATE_KEY, |value| {
        let mut items = items_of(Some(value.take()));
        if merge {
            let known: Vec<String> = items
                .iter()
                .map(|m| m.get("id").and_then(Value::as_str).unwrap_or_default().to_string())
                .collect();
            for item in cleaned {
                let id = item["id"].as_str().unwrap_or_default().to_string();
                if let Some(pos) = known.iter().position(|k| *k == id) {
                    for (k, v) in item {
                        items[pos].insert(k, v);
                    }
                } else {
                    items.push(item);
                }
            }
        } else {
            items = cleaned;
        }
        items.truncate(MAX_ITEMS);
        let list: Vec<Value> = items.into_iter().map(Value::Object).collect();
        *value = Value::Array(list.clone());
        list
    }))
}

fn summary(state: &SessionState) -> Value {
    let items = todo_items(state);
    let mut m = Map::new();
    for s in STATUSES {
        m.insert(s.into(), json!(items.iter().filter(|(_, _, st)| st == s).count()));
    }
    m.insert("total".into(), json!(items.len()));
    Value::Object(m)
}

fn read(state: &SessionState) -> Value {
    Value::Array(items_of(state.get(STATE_KEY)).into_iter().map(Value::Object).collect())
}

pub struct TodoTool;

#[async_trait]
impl Tool for TodoTool {
    fn name(&self) -> &str {
        "todo"
    }
    fn toolset(&self) -> &str {
        "todo"
    }
    fn description(&self) -> &str {
        "Read or update your task list for the current session. Call with no arguments to read it. \
         Pass todos to write it: by default the list is replaced; with merge=true items are updated by id \
         and new ones appended. Use it for any task with three or more steps: write the plan first, keep \
         exactly one item in_progress, and mark items completed as you finish them."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The task items to write.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string", "description": "Short unique id, e.g. '1'."},
                            "content": {"type": "string", "description": "What to do."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"]},
                        },
                        "required": ["id", "content", "status"],
                    },
                },
                "merge": {"type": "boolean", "description": "Update by id instead of replacing the whole list."},
            },
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let state = &ctx.session_state;
        match args.get("todos") {
            None | Some(Value::Null) => json!({"todos": read(state), "summary": summary(state)}).to_string(),
            Some(Value::Array(todos)) => match write_todos(state, todos, arg_bool(&args, "merge")) {
                Ok(items) => json!({"todos": items, "summary": summary(state)}).to_string(),
                Err(e) => error(e),
            },
            Some(_) => error("todos must be a list of {id, content, status} objects"),
        }
    }
}
