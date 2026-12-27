//! Tools and the approval gate.
//!
//! Built-in tools (port of C-lite's `tools/builtin/*`): `read_file`, `write_file`, `patch`,
//! `search_files`, `terminal`, `process`, `execute_code`, `todo`, `clarify`, `delegate_task`,
//! `web_fetch`, `web_search`, `skills_list`, `skill_view`, `mikrotik` (off until its toolset
//! is enabled), the `artex_*` tools (off until the `artex` toolset is enabled), and `computer`
//! (off until `tools.computer.enabled`), and the `a2a_*` tools (off until `agents.enabled`). Each one reaches the approval gate (`gate`) through `guard`.

pub mod agents;
pub mod artex;
pub mod checkpoints;
mod edits;
pub mod env;
pub mod environments;
pub mod gate;
mod guard;
pub mod media;
pub mod mikrotik;
pub mod patching;
pub mod self_heal;
pub mod tools;
pub mod toolsets;
mod util;

use std::sync::Arc;

use clite_core::{Config, Tool};
use serde_json::Value;

pub use env::{reset_environment, resolve_path, session_cwd};
pub use tools::todo::{format_active as todo_format_active, todo_items};
pub use toolsets::{READ_ONLY_TOOLS, resolve_enabled, resolve_toolset, resolve_toolsets};

/// Every built-in tool in this crate (file, terminal, execute_code, todo, clarify,
/// delegate_task, web ...), unfiltered. Agent-level tools (memory, session_search) are added
/// by clite-agent.
pub fn builtin_tools() -> Vec<Arc<dyn Tool>> {
    use tools::*;
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(file::ReadFileTool),
        Arc::new(file::WriteFileTool),
        Arc::new(file::PatchTool),
        Arc::new(search::SearchFilesTool),
        Arc::new(terminal::TerminalTool),
        Arc::new(process::ProcessTool),
        Arc::new(code::ExecuteCodeTool),
        Arc::new(todo::TodoTool),
        Arc::new(providers::ProviderAddTool),
        Arc::new(clarify::ClarifyTool),
        Arc::new(delegate::DelegateTaskTool),
        Arc::new(web::WebFetchTool),
        Arc::new(web_search::WebSearchTool),
        Arc::new(skills::SkillsListTool),
        Arc::new(skills::SkillViewTool),
        Arc::new(messaging::SendMessageTool),
        Arc::new(messaging::SendFileTool),
        Arc::new(crate::media::speech::TextToSpeechTool),
        Arc::new(crate::media::image::ImageGenerateTool),
        Arc::new(crate::media::vision::VisionAnalyzeTool),
        Arc::new(crate::media::browser::BrowserTool),
        Arc::new(crate::mikrotik::MikrotikTool),
        Arc::new(computer::ComputerTool::native()),
        Arc::new(clite_cron::tool::CronjobTool),
        Arc::new(clite_cron::tool::AgentTaskTool),
    ];
    tools.extend(crate::artex::artex_tools());
    tools.extend(crate::agents::agent_tools());
    tools
}

/// The tools enabled by `toolsets` / `disabled_toolsets` in `config`, plus availability.
pub fn enabled_tools(config: &Config, all: &[Arc<dyn Tool>]) -> Vec<Arc<dyn Tool>> {
    toolsets::enabled_tools(config, all)
}

/// Cap a tool result for the conversation (port of `dispatch.cap_result` with
/// `tool_result_max_chars`): keep 60% head and 30% tail and say how much was dropped.
pub fn truncate_output(text: &str, config: &Config) -> String {
    let limit = config.get_u64("tool_result_max_chars").unwrap_or(100_000) as usize;
    cap_result(text, limit)
}

/// `cap_result(result, limit)`; a `limit` of 0 means no cap.
pub fn cap_result(text: &str, limit: usize) -> String {
    if limit == 0 || util::char_len(text) <= limit {
        return text.to_string();
    }
    let head = limit * 6 / 10;
    let tail = limit * 3 / 10;
    let dropped = util::char_len(text) - head - tail;
    format!(
        "{}\n\n[... {dropped} characters truncated. Narrow the request (offset/limit, a more specific \
         query) to see the rest ...]\n\n{}",
        util::take_chars(text, head),
        util::last_chars(text, tail)
    )
}

/// Repair common argument shape mistakes against a tool's schema (port of
/// `dispatch.coerce_args`): `"5"` for an integer, `"true"` for a boolean, a JSON string where
/// an array or object was declared.
pub fn coerce_args(parameters: &Value, args: Value) -> Value {
    let Value::Object(mut map) = args else { return args };
    let Some(props) = parameters.get("properties").and_then(Value::as_object) else {
        return Value::Object(map);
    };
    for (key, value) in map.iter_mut() {
        let Value::String(text) = value else { continue };
        let Some(declared) = props.get(key).and_then(|p| p.get("type")).and_then(Value::as_str) else {
            continue;
        };
        let t = text.trim();
        let replacement = match declared {
            "integer" => t.parse::<i64>().ok().map(Value::from),
            "number" => t.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number),
            "boolean" => match t.to_ascii_lowercase().as_str() {
                "true" => Some(Value::Bool(true)),
                "false" => Some(Value::Bool(false)),
                _ => None,
            },
            "array" => serde_json::from_str::<Value>(t).ok().filter(Value::is_array),
            "object" => serde_json::from_str::<Value>(t).ok().filter(Value::is_object),
            _ => None,
        };
        if let Some(r) = replacement {
            *value = r;
        }
    }
    Value::Object(map)
}

/// Kill every background process the tools started (call at shutdown).
pub fn shutdown() {
    tools::process::clear();
    environments::cleanup_all();
}

#[cfg(test)]
mod tests;
