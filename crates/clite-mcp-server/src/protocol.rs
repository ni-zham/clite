//! JSON-RPC handling shared by both transports: protocol negotiation, discovery, validated
//! tool calls, the skill resources and the `clite_task` prompt.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::service::{ChatError, McpService, chat_result};

/// Protocol versions this server speaks, newest first.
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const SERVER_NAME: &str = "c-lite";
pub const INSTRUCTIONS: &str = "Delegate tasks to C-lite or find and read its available skills.";
pub const CATALOG_URI: &str = "clite://skills/catalog";
const CATALOG_LIMIT: u64 = clite_tools::tools::skills::DEFAULT_LIST_LIMIT as u64;

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;

/// A JSON-RPC error reply.
pub fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Whether the message is a request (has a method and an id).
pub fn is_request(message: &Value) -> bool {
    message.get("method").is_some() && message.get("id").is_some_and(|id| !id.is_null())
}

/// The tools this server offers.
pub fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "clite_chat",
            "description": "Run a task with the configured C-lite agent. Reuse its session_id to continue.",
            "inputSchema": {
                "additionalProperties": false,
                "properties": {
                    "prompt": {"maxLength": 100_000, "minLength": 1, "title": "Prompt", "type": "string"},
                    "session_id": {
                        "anyOf": [{"maxLength": 128, "minLength": 1, "type": "string"}, {"type": "null"}],
                        "default": null,
                        "title": "Session Id",
                    },
                },
                "required": ["prompt"],
                "title": "ChatInput",
                "type": "object",
            },
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": true},
        }),
        json!({
            "name": "clite_skills_search",
            "description": "Search C-lite's available skills; an empty query gives the catalog overview.",
            "inputSchema": {
                "additionalProperties": false,
                "properties": {
                    "query": {"default": "", "maxLength": 2048, "title": "Query", "type": "string"},
                    "limit": {"default": 10, "maximum": 50, "minimum": 1, "title": "Limit", "type": "integer"},
                    "category": {"default": "", "maxLength": 256, "title": "Category", "type": "string"},
                },
                "title": "SearchInput",
                "type": "object",
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "clite_skill_read",
            "description": "Read an available skill's instructions or one of its supporting files.",
            "inputSchema": {
                "additionalProperties": false,
                "properties": {
                    "name": {"maxLength": 64, "minLength": 1, "title": "Name", "type": "string"},
                    "file_path": {
                        "anyOf": [{"maxLength": 1024, "type": "string"}, {"type": "null"}],
                        "default": null,
                        "title": "File Path",
                    },
                },
                "required": ["name"],
                "title": "ReadInput",
                "type": "object",
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
        }),
    ]
}

// ── argument checks (strict: no extra keys, no coercion) ─────────────────────────────────

struct Args<'a> {
    map: &'a Map<String, Value>,
    problems: Vec<String>,
}

impl<'a> Args<'a> {
    fn new(value: &'a Value, allowed: &[&str]) -> Result<Self, String> {
        let Some(map) = value.as_object() else {
            return Err("arguments must be an object".into());
        };
        let problems = map
            .keys()
            .filter(|k| !allowed.contains(&k.as_str()))
            .map(|k| format!("{k}: extra inputs are not permitted"))
            .collect();
        Ok(Args { map, problems })
    }

    /// A string between `min` and `max` characters; `None` when absent (or null and `nullable`).
    fn string(&mut self, key: &str, min: usize, max: usize, nullable: bool) -> Option<String> {
        match self.map.get(key) {
            None => None,
            Some(Value::Null) if nullable => None,
            Some(Value::String(s)) => {
                let n = s.chars().count();
                if n < min {
                    self.problems.push(format!("{key}: should have at least {min} character(s)"));
                } else if n > max {
                    self.problems.push(format!("{key}: should have at most {max} characters"));
                }
                Some(s.clone())
            }
            Some(_) => {
                self.problems.push(format!("{key}: input should be a valid string"));
                None
            }
        }
    }

    fn integer(&mut self, key: &str, min: i64, max: i64) -> Option<i64> {
        match self.map.get(key) {
            None => None,
            Some(Value::Number(n)) if n.is_i64() => {
                let v = n.as_i64().unwrap_or_default();
                if v < min || v > max {
                    self.problems.push(format!("{key}: should be between {min} and {max}"));
                }
                Some(v)
            }
            Some(_) => {
                self.problems.push(format!("{key}: input should be a valid integer"));
                None
            }
        }
    }

    fn require(&mut self, key: &str, value: &Option<String>) {
        if value.is_none() && !self.map.contains_key(key) {
            self.problems.push(format!("{key}: field required"));
        }
    }

    fn finish(self, what: &str) -> Result<(), String> {
        if self.problems.is_empty() {
            Ok(())
        } else {
            Err(format!("Invalid arguments for {what}: {}", self.problems.join("; ")))
        }
    }
}

fn tool_result(result: Value, failed: bool) -> Value {
    let text = serde_json::to_string(&result).unwrap_or_default();
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": result,
        "isError": failed,
    })
}

/// `tools/call`: tool failures are results with `isError`, never protocol errors.
pub async fn call_tool(service: &Arc<McpService>, name: &str, arguments: &Value) -> Value {
    let empty = json!({});
    let arguments = if arguments.is_null() { &empty } else { arguments };
    let outcome: Result<(Value, bool), String> = async {
        match name {
            "clite_chat" => {
                let mut args = Args::new(arguments, &["prompt", "session_id"])?;
                let prompt = args.string("prompt", 1, 100_000, false);
                args.require("prompt", &prompt);
                let session_id = args.string("session_id", 1, 128, true);
                if prompt.as_deref().is_some_and(|p| !p.is_empty() && p.trim().is_empty()) {
                    args.problems.push("prompt: prompt must not be blank".into());
                }
                args.finish("clite_chat")?;
                match service.chat(prompt.unwrap_or_default(), session_id).await {
                    Ok(turn) => Ok((chat_result(&turn), !turn.report.completed)),
                    Err(ChatError::Timeout) => Ok((json!({"error": ChatError::Timeout.to_string()}), true)),
                    Err(ChatError::Failed(e)) => Err(e),
                }
            }
            "clite_skills_search" => {
                let mut args = Args::new(arguments, &["query", "limit", "category"])?;
                let query = args.string("query", 0, 2048, false).unwrap_or_default();
                let limit = args.integer("limit", 1, 50).unwrap_or(10);
                let category = args.string("category", 0, 256, false).unwrap_or_default();
                args.finish("clite_skills_search")?;
                Ok((service.search(&query, limit as u64, &category).await?, false))
            }
            "clite_skill_read" => {
                let mut args = Args::new(arguments, &["name", "file_path"])?;
                let skill = args.string("name", 1, 64, false);
                args.require("name", &skill);
                let file_path = args.string("file_path", 0, 1024, true);
                args.finish("clite_skill_read")?;
                Ok((service.read(&skill.unwrap_or_default(), file_path.as_deref()).await?, false))
            }
            other => Err(format!("Unknown tool: {other}")),
        }
    }
    .await;
    match outcome {
        Ok((result, failed)) => tool_result(result, failed),
        Err(e) => tool_result(json!({"error": clite_tools::gate::redact(&e)}), true),
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `resources/read` of `clite://skills/catalog` or `clite://skills/{name}/{file_path}`.
pub async fn read_resource(service: &McpService, uri: &str) -> Result<Value, String> {
    let rest = uri
        .strip_prefix("clite://skills")
        .filter(|r| r.is_empty() || r.starts_with('/'))
        .filter(|_| !uri.contains('?') && !uri.contains('#'))
        .ok_or("Unknown C-lite resource URI")?;
    let path = percent_decode(rest);
    let path = path.trim_start_matches('/');
    let result = if path == "catalog" {
        service.search("", CATALOG_LIMIT, "").await?
    } else {
        match path.split_once('/') {
            Some((name, file)) if !file.is_empty() => {
                service.read(name, if file == "SKILL.md" { None } else { Some(file) }).await?
            }
            _ => return Err("Skill URI requires a name and file path".into()),
        }
    };
    Ok(json!({"contents": [{
        "uri": uri,
        "mimeType": "application/json",
        "text": serde_json::to_string(&result).unwrap_or_default(),
    }]}))
}

/// `prompts/get` of `clite_task`.
pub async fn get_prompt(service: &McpService, name: &str, arguments: &Value) -> Result<Value, String> {
    if name != "clite_task" {
        return Err("Unknown C-lite prompt".into());
    }
    let empty = json!({});
    let arguments = if arguments.is_null() { &empty } else { arguments };
    let mut args = Args::new(arguments, &["task", "skill"])?;
    let task = args.string("task", 1, 100_000, false);
    args.require("task", &task);
    let skill = args.string("skill", 1, 64, true);
    args.finish("clite_task")?;
    let mut content =
        format!("Use C-lite's clite_chat tool to perform this task:\n\n{}", task.unwrap_or_default());
    if let Some(skill) = skill {
        let found = service.read(&skill, None).await?;
        content.push_str("\n\nSkill instructions:\n");
        content.push_str(&serde_json::to_string(&found).unwrap_or_default());
    }
    Ok(json!({"messages": [{"role": "user", "content": {"type": "text", "text": content}}]}))
}

fn initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
    let version = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { SUPPORTED_VERSIONS[0] };
    json!({
        "protocolVersion": version,
        "capabilities": {
            "prompts": {"listChanged": false},
            "resources": {"subscribe": false, "listChanged": false},
            "tools": {"listChanged": false},
        },
        "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

/// Answer one request: `Ok(result)` or `Err((code, message))`.
pub async fn dispatch(
    service: &Arc<McpService>,
    method: &str,
    params: &Value,
) -> Result<Value, (i64, String)> {
    let failed = |e: String| (0, clite_tools::gate::redact(&e));
    match method {
        "initialize" => Ok(initialize(params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Err((INVALID_PARAMS, "tools/call needs a tool name".into()));
            };
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            Ok(call_tool(service, name, &arguments).await)
        }
        "resources/list" => Ok(json!({"resources": [{
            "uri": CATALOG_URI,
            "name": "skill-catalog",
            "description": "Available skill catalog and categories; use clite_skills_search to search.",
            "mimeType": "application/json",
        }]})),
        "resources/templates/list" => Ok(json!({"resourceTemplates": [{
            "uriTemplate": "clite://skills/{name}/{file_path}",
            "name": "skill-files",
            "description": "Read SKILL.md or a supporting file of an available skill.",
            "mimeType": "application/json",
        }]})),
        "resources/read" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                return Err((INVALID_PARAMS, "resources/read needs a uri".into()));
            };
            read_resource(service, uri).await.map_err(failed)
        }
        "prompts/list" => Ok(json!({"prompts": [{
            "name": "clite_task",
            "description": "Prepare a task for C-lite, optionally with an available skill.",
            "arguments": [
                {"name": "task", "description": "The task to perform", "required": true},
                {"name": "skill", "description": "Optional available skill name"},
            ],
        }]})),
        "prompts/get" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Err((INVALID_PARAMS, "prompts/get needs a prompt name".into()));
            };
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            get_prompt(service, name, &arguments).await.map_err(failed)
        }
        "logging/setLevel" => Ok(json!({})),
        _ => Err((METHOD_NOT_FOUND, "Method not found".into())),
    }
}

/// Handle one incoming message; the reply for a request, `None` for a notification or a
/// response.
pub async fn handle(service: &Arc<McpService>, message: Value) -> Option<Value> {
    if !message.is_object() {
        return Some(error_reply(Value::Null, INVALID_REQUEST, "Invalid request"));
    }
    if !is_request(&message) {
        return None;
    }
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Some(error_reply(id, INVALID_REQUEST, "Invalid request"));
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    Some(match dispatch(service, method, &params).await {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, text)) => error_reply(id, code, &text),
    })
}
