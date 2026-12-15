//! Agent-level tools: `memory` (MEMORY.md / USER.md) and `session_search` (earlier
//! sessions). Ports of `tools/builtin/memory.py` and `session_search.py`.

use std::sync::Arc;

use clite_core::{Tool, ToolContext, async_trait, tool_error, tool_result};
use clite_state::MemoryTarget;
use serde_json::{Value, json};

use crate::memory::MemoryManager;
use crate::store::Store;

pub struct MemoryTool {
    pub manager: Arc<MemoryManager>,
}

const MEMORY_DESCRIPTION: &str = "Save durable facts to persistent memory. They are added to the system prompt of future sessions. \
target 'memory' is for your own notes (environment facts, project conventions, lessons learned); \
target 'user' is for facts about the user (preferences, role, how they like things done). \
Actions: 'add' (content), 'replace' (old_text = a unique substring of the entry to replace, \
content = the new entry), 'remove' (old_text). There is no read action: current memory is already \
in your system prompt, and every write returns the updated entries. Memory is small. When a \
write would exceed the limit, merge or remove entries first.";

#[async_trait]
impl Tool for MemoryTool {
    fn name(&self) -> &str {
        "memory"
    }
    fn toolset(&self) -> &str {
        "memory"
    }
    fn description(&self) -> &str {
        MEMORY_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["add", "replace", "remove"]},
                "target": {"type": "string", "enum": ["memory", "user"]},
                "content": {"type": "string", "description": "The entry text, for add and replace."},
                "old_text": {"type": "string", "description": "A short unique substring of the entry, for replace and remove."}
            },
            "required": ["action", "target"]
        })
    }
    async fn call(&self, args: Value, _ctx: &ToolContext) -> String {
        let Some(api) = &self.manager.api else {
            return tool_error("Memory is not available in this session.");
        };
        let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let (action, target_name, content, old_text) =
            (s("action"), s("target"), s("content"), s("old_text"));
        let target = match target_name.as_str() {
            "memory" if self.manager.memory_enabled => MemoryTarget::Memory,
            "user" if self.manager.user_enabled => MemoryTarget::User,
            "memory" | "user" => {
                return tool_result(
                    json!({"success": false, "error": format!("The '{target_name}' store is disabled in config.")}),
                );
            }
            other => return tool_error(format!("Unknown target {other:?}. Use memory or user.")),
        };
        let result = match action.as_str() {
            "add" if content.trim().is_empty() => Err("content is required for add".to_string()),
            "add" => api.add(target, &content),
            "replace" if old_text.trim().is_empty() || content.trim().is_empty() => {
                Err("replace needs old_text and content".to_string())
            }
            "replace" => api.replace(target, &old_text, &content),
            "remove" if old_text.trim().is_empty() => Err("old_text is required for remove".to_string()),
            "remove" => api.remove(target, &old_text),
            other => {
                return tool_result(
                    json!({"success": false, "error": format!("Unknown action {other:?}. Use add, replace or remove.")}),
                );
            }
        };
        match result {
            Ok(message) => {
                self.manager.note_write();
                tool_result(json!({
                    "success": true,
                    "message": message,
                    "target": target_name,
                    "entries": api.entries(target),
                }))
            }
            Err(error) => tool_result(json!({"success": false, "error": error})),
        }
    }
}

pub struct SessionSearchTool {
    pub store: Arc<dyn Store>,
}

const SESSION_SEARCH_DESCRIPTION: &str = "Search past conversations (all sessions, including parts that were summarised away) by keyword. \
Use it when the user refers to earlier work that is not in the current context. Returns matching \
messages with their session and date. With no query, lists recent sessions.";

fn when(ts: f64) -> String {
    if ts <= 0.0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        "session_search"
    }
    fn toolset(&self) -> &str {
        "session_search"
    }
    fn description(&self) -> &str {
        SESSION_SEARCH_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Keywords to look for. Messages with all of them come first; when none has all, the best partial matches are returned (match: 'any')."},
                "limit": {"type": "integer", "description": "Maximum matches (default 10)."},
                "session_id": {"type": "string", "description": "Read the messages of this session instead of searching."}
            }
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let limit = match args.get("limit") {
            None | Some(Value::Null) => 10,
            Some(v) => match v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())) {
                Some(n) => n.clamp(1, 50) as usize,
                None => return tool_error("limit must be an integer"),
            },
        };
        if let Some(sid) = args.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let Ok(Some(id)) = self.store.resolve_session(sid) else { return tool_error("No such session.") };
            let messages = self.store.load_messages(&id).unwrap_or_default();
            let picked: Vec<&clite_core::Message> = messages
                .iter()
                .filter(|m| matches!(m.role, clite_core::Role::User | clite_core::Role::Assistant))
                .filter(|m| !m.text().trim().is_empty())
                .collect();
            let start = picked.len().saturating_sub(limit * 2);
            let shown: Vec<Value> = picked[start..]
                .iter()
                .map(|m| json!({"role": m.role.as_str(), "content": m.text().chars().take(2000).collect::<String>()}))
                .collect();
            return tool_result(json!({"session_id": id, "messages": shown}));
        }
        let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if query.is_empty() {
            let sessions = self.store.list_sessions(limit + 1, false).unwrap_or_default();
            let rows: Vec<Value> = sessions
                .iter()
                .filter(|s| s.id != ctx.session_id)
                .take(limit)
                .map(|s| json!({"session_id": s.id, "title": s.title, "source": s.source, "date": when(s.updated_at), "messages": s.message_count}))
                .collect();
            return tool_result(json!({"sessions": rows}));
        }
        let exclude = (!ctx.session_id.is_empty()).then_some(ctx.session_id.as_str());
        let mut hits = match self.store.search(&query, limit * 2, exclude) {
            Ok(h) => h,
            Err(e) => return tool_error(format!("search failed: {e}")),
        };
        let mut matched = "all";
        if hits.is_empty() && query.split_whitespace().count() > 1 {
            let any = query.split_whitespace().collect::<Vec<_>>().join(" OR ");
            hits = self.store.search(&any, limit * 2, exclude).unwrap_or_default();
            matched = "any";
        }
        let mut seen = std::collections::HashSet::new();
        let mut results = Vec::new();
        for hit in hits {
            if !seen.insert((hit.session_id.clone(), hit.snippet.clone())) {
                continue;
            }
            results.push(json!({
                "session_id": hit.session_id,
                "session_title": hit.title,
                "role": hit.role,
                "date": when(hit.timestamp),
                "snippet": hit.snippet,
            }));
            if results.len() >= limit {
                break;
            }
        }
        let count = results.len();
        tool_result(json!({"query": query, "results": results, "count": count, "match": matched}))
    }
}
