//! Exporting a session: Markdown for people, JSON for tools.

use anyhow::Result;
use clite_core::{Message, Role};
use serde_json::{Value, json};

use crate::db::{SessionDb, StoredMessage};
use crate::{SessionInfo, StateError};

/// Format version of [`SessionDb::export_json`].
pub const EXPORT_FORMAT_VERSION: u32 = 1;

impl SessionDb {
    fn export_parts(&self, id: &str) -> Result<(SessionInfo, Vec<StoredMessage>)> {
        let info = self.get_session(id)?.ok_or_else(|| StateError::SessionNotFound(id.to_string()))?;
        let rows = self.load_stored_messages(id, false)?;
        Ok((info, rows))
    }

    /// The active transcript as a Markdown document.
    pub fn export_markdown(&self, id: &str) -> Result<String> {
        let (info, rows) = self.export_parts(id)?;
        Ok(render_markdown(&info, &rows))
    }

    /// The session and its active transcript as pretty JSON:
    /// `{"format": 1, "session": {...}, "messages": [{...message, "timestamp": 1.0}]}`.
    pub fn export_json(&self, id: &str) -> Result<String> {
        let (info, rows) = self.export_parts(id)?;
        let messages: Vec<Value> = rows
            .iter()
            .map(|row| {
                let mut value = serde_json::to_value(&row.message)?;
                if let Value::Object(map) = &mut value {
                    map.insert("timestamp".into(), json!(row.timestamp));
                }
                Ok(value)
            })
            .collect::<Result<_, serde_json::Error>>()?;
        let document = json!({
            "format": EXPORT_FORMAT_VERSION,
            "session": info,
            "messages": messages,
        });
        Ok(serde_json::to_string_pretty(&document)?)
    }
}

fn iso(seconds: f64) -> String {
    chrono::DateTime::from_timestamp_millis((seconds * 1000.0) as i64)
        .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_default()
}

/// A fence longer than any backtick run inside `text`, so the block cannot be closed early.
fn fence_for(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

fn fenced(text: &str, lang: &str) -> String {
    let fence = fence_for(text);
    format!("{fence}{lang}\n{}\n{fence}", text.trim_end_matches('\n'))
}

fn pretty_arguments(raw: &str) -> String {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| raw.to_string())
}

fn render_message(out: &mut String, message: &Message) {
    let heading = match message.role {
        Role::System => "System".to_string(),
        Role::User => "User".to_string(),
        Role::Assistant => "Assistant".to_string(),
        Role::Tool => match &message.name {
            Some(name) => format!("Tool result: `{name}`"),
            None => "Tool result".to_string(),
        },
    };
    out.push_str(&format!("## {heading}\n\n"));
    if let Some(reasoning) = message.reasoning.as_deref().filter(|r| !r.trim().is_empty()) {
        out.push_str("<details><summary>Reasoning</summary>\n\n");
        out.push_str(reasoning.trim_end());
        out.push_str("\n\n</details>\n\n");
    }
    let text = message.text();
    if !text.is_empty() {
        if message.role == Role::Tool {
            out.push_str(&fenced(text, ""));
        } else {
            out.push_str(text.trim_end());
        }
        out.push_str("\n\n");
    }
    if let Some(parts) = &message.parts {
        let images = parts.iter().filter(|p| p.get("type").and_then(Value::as_str) != Some("text")).count();
        if images > 0 {
            out.push_str(&format!("_[{images} attachment{}]_\n\n", if images == 1 { "" } else { "s" }));
        }
    }
    for call in &message.tool_calls {
        out.push_str(&format!("**Tool call** `{}`\n\n", call.name));
        out.push_str(&fenced(&pretty_arguments(&call.arguments), "json"));
        out.push_str("\n\n");
    }
}

fn render_markdown(info: &SessionInfo, rows: &[StoredMessage]) -> String {
    let title = if info.title.is_empty() { info.id.as_str() } else { info.title.as_str() };
    let mut out = format!("# {title}\n\n");
    out.push_str(&format!("- Session: `{}`\n", info.id));
    if !info.source.is_empty() {
        out.push_str(&format!("- Source: {}\n", info.source));
    }
    if !info.model.is_empty() {
        out.push_str(&format!("- Model: {}\n", info.model));
    }
    if let Some(parent) = &info.parent_id {
        out.push_str(&format!("- Branched from: `{parent}`\n"));
    }
    out.push_str(&format!("- Created: {}\n", iso(info.created_at)));
    out.push_str(&format!("- Updated: {}\n", iso(info.updated_at)));
    out.push_str(&format!("- Messages: {}\n", rows.len()));
    let usage = &info.usage;
    if usage.total_tokens() > 0 {
        out.push_str(&format!(
            "- Tokens: {} in, {} out, {} cache read, {} cache write\n",
            usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_write_tokens
        ));
    }
    out.push_str("\n---\n\n");
    for row in rows {
        render_message(&mut out, &row.message);
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fences_outgrow_backtick_runs() {
        assert_eq!(fence_for("plain"), "```");
        assert_eq!(fence_for("has ```` four"), "`````");
    }
}
