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
        // Credentials never reach a file that every later prompt is built from.
        let (action, target_name, content, old_text) =
            (s("action"), s("target"), clite_tools::gate::redact(&s("content")), s("old_text"));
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
                self.manager.mirror_to_vault(&action, target, &content, &old_text);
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

/// `recall`: search long-term memory (the vault) on purpose, beyond what was attached.
pub struct RecallTool {
    pub manager: Arc<MemoryManager>,
    /// The configured embedding provider, when there is one: its space joins the search
    /// once the vault has vectors there.
    embedder: tokio::sync::Mutex<Option<clite_providers::embeddings::ProviderEmbedder>>,
}

impl RecallTool {
    pub fn new(manager: Arc<MemoryManager>, paths: &clite_core::Paths, config: &clite_core::Config) -> Self {
        let embedder = clite_providers::embeddings::provider_embedder(paths, config)
            .map(|e| e.with_redactor(Arc::new(clite_tools::gate::redact)));
        RecallTool { manager, embedder: tokio::sync::Mutex::new(embedder) }
    }
}

const RECALL_DESCRIPTION: &str = "Search long-term memory: facts learned in earlier sessions, short notes of past sessions \
(episodes), lessons from past tasks, and things promised for later (open loops). Matches synonyms and \
Indonesian/English. Relevant facts are already attached to each message; use this to look deeper or for a \
different angle. For the exact words of a past conversation, use session_search.";

/// One vault item as the `recall` tool reports it.
pub fn recall_entry(item: &clite_memory::Item) -> Value {
    let day = |stamp: Option<f64>| stamp.filter(|s| *s != 0.0).map(|s| clite_memory::vault::day(Some(s)));
    let mut entry =
        json!({"id": item.id, "kind": item.kind, "text": item.text, "confidence": item.confidence});
    if !item.origin.is_empty() {
        entry["origin"] = json!(item.origin);
    }
    if item.kind == "fact" {
        entry["holds"] = json!(item.status == "active");
        entry["since"] = json!(day(item.valid_from));
        if let Some(until) = day(item.valid_to) {
            entry["until"] = json!(until);
        }
    }
    entry
}

#[async_trait]
impl Tool for RecallTool {
    fn name(&self) -> &str {
        "recall"
    }
    fn toolset(&self) -> &str {
        "memory"
    }
    fn description(&self) -> &str {
        RECALL_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "What to look for, in any words."},
                "kinds": {
                    "type": "array",
                    "items": {"type": "string", "enum": ["fact", "episode", "lesson", "open_loop"]},
                    "description": "Only these kinds (default: all)."
                },
                "limit": {"type": "integer", "description": "Maximum results (default 8)."},
                "include_past": {
                    "type": "boolean",
                    "description": "Also what no longer holds (changed or ended facts), for 'how was it before'."
                }
            },
            "required": ["query"]
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if query.is_empty() {
            return tool_error("query is required");
        }
        let limit = match args.get("limit") {
            None | Some(Value::Null) => 8,
            Some(v) => match v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())) {
                Some(n) => n.clamp(1, 25) as usize,
                None => return tool_error("limit must be an integer"),
            },
        };
        let Some(vault) = self.manager.vault() else {
            return tool_error("Long-term memory is not available in this session.");
        };
        let kinds: Vec<String> = args
            .get("kinds")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let past = args.get("include_past").and_then(Value::as_bool).unwrap_or(false)
            || clite_memory::vault::asks_about_past(&query);
        let mut options = clite_memory::SearchOptions::new(limit).past(past);
        options.kinds = kinds;
        let mut embedder = self.embedder.lock().await;
        let found = vault.search_with_provider(&query, &options, embedder.as_mut(), &ctx.cancel).await;
        tool_result(json!({
            "query": query,
            "results": found.iter().map(recall_entry).collect::<Vec<_>>(),
            "count": found.len(),
        }))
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clite_core::{Config, Paths, Tool, ToolContext};
    use clite_memory::{MemoryVault, NewItem};
    use serde_json::{Value, json};

    use super::*;
    use crate::memory::{FileMemory, MemoryApi};

    fn setup() -> (tempfile::TempDir, Arc<MemoryManager>, Arc<MemoryVault>, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        let memories = paths.memories_dir();
        let vault = Arc::new(MemoryVault::open_in(&memories, 256).unwrap());
        let api: Arc<dyn MemoryApi> = Arc::new(FileMemory::open(&memories, 2200, 1375));
        let config = Config::from_yaml("").unwrap();
        let manager =
            Arc::new(MemoryManager::new(&config, Some(api), Some(memories)).with_vault(Some(vault.clone())));
        let ctx = ToolContext::for_test(dir.path().to_path_buf(), paths);
        (dir, manager, vault, ctx)
    }

    async fn call(tool: &dyn Tool, args: Value, ctx: &ToolContext) -> Value {
        serde_json::from_str(&tool.call(args, ctx).await).unwrap()
    }

    #[tokio::test]
    async fn recall_searches_the_vault() {
        let (_dir, manager, vault, ctx) = setup();
        let tool = RecallTool::new(manager, &ctx.paths, &Config::from_yaml("").unwrap());
        let (old, _) = vault.add(NewItem::new("fact", "Backups run nightly to the NAS").at(1.0)).unwrap();
        vault.supersede(old, "Backups run nightly to Backblaze", "", "", Some(5.0), Some(5.0)).unwrap();
        vault.add(NewItem::new("open_loop", "Check the backups restore test on Monday")).unwrap();
        let out = call(&tool, json!({"query": "where do backups go"}), &ctx).await;
        assert_eq!(out["count"], 2, "{out}");
        let fact = out["results"].as_array().unwrap().iter().find(|r| r["kind"] == "fact").unwrap().clone();
        assert_eq!(fact["holds"], true);
        assert!(fact["since"].is_string());
        let only = call(&tool, json!({"query": "backups", "kinds": ["open_loop"], "limit": "1"}), &ctx).await;
        assert_eq!(only["count"], 1);
        assert_eq!(only["results"][0]["kind"], "open_loop");
        let past = call(&tool, json!({"query": "backups nas", "include_past": true}), &ctx).await;
        assert!(
            past["results"].as_array().unwrap().iter().any(|r| r["holds"] == false && r["until"].is_string())
        );
        assert!(call(&tool, json!({"query": " "}), &ctx).await["error"].is_string());
        assert!(call(&tool, json!({"query": "x", "limit": "many"}), &ctx).await["error"].is_string());
    }

    #[tokio::test]
    async fn the_memory_tool_redacts_and_mirrors() {
        let (_dir, manager, vault, ctx) = setup();
        let tool = MemoryTool { manager: manager.clone() };
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let out = call(
            &tool,
            json!({"action": "add", "target": "memory", "content": format!("CI token is {secret}")}),
            &ctx,
        )
        .await;
        assert_eq!(out["success"], true, "{out}");
        let entries = manager.api.as_ref().unwrap().entries(MemoryTarget::Memory);
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].contains(secret), "{entries:?}");
        let facts = vault.items(&["fact"], "active", 5);
        assert_eq!(facts.len(), 1);
        assert!(!facts[0].text.contains(secret));
        assert_eq!(facts[0].source, "memory_tool");
    }
}
