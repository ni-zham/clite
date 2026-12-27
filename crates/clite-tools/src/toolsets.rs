//! Toolsets: named groups of tools, composable through `includes` (port of `toolsets.py`).
//!
//! A platform gets a composite toolset (`clite-cli`, `clite-gateway`, ...). A name that is
//! not listed here still resolves to the tools whose own `toolset()` is that name (agent-level
//! tools, MCP servers, plugins).

use std::collections::HashSet;
use std::sync::Arc;

use clite_core::{Config, Tool};

/// Tools that only read: never gated by the autonomy modes.
pub const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "search_files",
    "web_fetch",
    "web_search",
    "vision_analyze",
    "session_search",
    "recall",
    "skill_view",
    "skills_list",
    "todo",
    "clarify",
];

pub const ALL_ALIASES: &[&str] = &["all", "*"];
pub const PLATFORM_PREFIX: &str = "clite-";
pub const MCP_PREFIX: &str = "mcp-";

/// One static toolset.
pub struct ToolsetSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub tools: &'static [&'static str],
    pub includes: &'static [&'static str],
}

const CLI_INCLUDES: &[&str] = &[
    "terminal",
    "file",
    "web",
    "vision",
    "todo",
    "memory",
    "skills",
    "session_search",
    "clarify",
    "delegation",
    "cronjob",
    "autonomy",
    "browser",
    "messaging",
    "computer",
    "agents",
    "providers",
];
const CRON_INCLUDES: &[&str] = &[
    "terminal",
    "file",
    "web",
    "vision",
    "todo",
    "memory",
    "skills",
    "session_search",
    "delegation",
    "autonomy",
];

pub const TOOLSETS: &[ToolsetSpec] = &[
    ToolsetSpec {
        name: "terminal",
        description: "Run shell commands, Python snippets and background processes",
        tools: &["terminal", "process", "execute_code"],
        includes: &[],
    },
    ToolsetSpec {
        name: "file",
        description: "Read, write, patch and search files",
        tools: &["read_file", "write_file", "patch", "search_files"],
        includes: &[],
    },
    ToolsetSpec {
        name: "web",
        description: "Search and fetch web pages as text",
        tools: &["web_fetch", "web_search"],
        includes: &[],
    },
    ToolsetSpec {
        name: "browser",
        description: "Drive a real browser: open, read, click, type",
        tools: &["browser"],
        includes: &[],
    },
    ToolsetSpec {
        name: "vision",
        description: "Look at images through a helper model",
        tools: &["vision_analyze", "image_generate"],
        includes: &[],
    },
    ToolsetSpec {
        name: "todo",
        description: "Task list for multi-step work",
        tools: &["todo"],
        includes: &[],
    },
    ToolsetSpec {
        name: "memory",
        description: "Persistent notes across sessions",
        tools: &["memory", "recall", "memory_graph"],
        includes: &[],
    },
    ToolsetSpec {
        name: "skills",
        description: "List, read and maintain skills",
        tools: &["skills_list", "skill_view", "skill_manage"],
        includes: &[],
    },
    ToolsetSpec {
        name: "session_search",
        description: "Search past conversations",
        tools: &["session_search"],
        includes: &[],
    },
    ToolsetSpec {
        name: "clarify",
        description: "Ask the user a question",
        tools: &["clarify"],
        includes: &[],
    },
    ToolsetSpec {
        name: "delegation",
        description: "Spawn subagents with isolated context",
        tools: &["delegate_task"],
        includes: &[],
    },
    ToolsetSpec {
        name: "cronjob",
        description: "Schedule recurring or one-off agent tasks",
        tools: &["cronjob"],
        includes: &[],
    },
    ToolsetSpec {
        name: "autonomy",
        description: "Queue unattended work with priority, retry, verification and escalation",
        tools: &["a2a_task"],
        includes: &[],
    },
    ToolsetSpec {
        name: "messaging",
        description: "Send messages and files to connected chat platforms, and speak",
        tools: &["send_message", "send_file", "text_to_speech"],
        includes: &[],
    },
    // In the CLI and gateway toolsets, but available only with `tools.computer.enabled: true`.
    ToolsetSpec {
        name: "computer",
        description: "See and control this computer's screen: screenshots, mouse and keyboard",
        tools: &["computer"],
        includes: &[],
    },
    // In the CLI and gateway toolsets, but available only with `agents.enabled: true` and peers.
    ToolsetSpec {
        name: "agents",
        description: "Pass work to other AI agents over A2A (Hermes, a hub such as Nexa)",
        tools: &["a2a_list", "a2a_send", "a2a_task", "a2a_cancel"],
        includes: &[],
    },
    // In the CLI and gateway toolsets; a gateway session may use it only with
    // `provider_add.allow_remote: true`. Not for cron runs or subagents.
    ToolsetSpec {
        name: "providers",
        description: "Add a model provider and its API key to C-lite's settings (the /model picker)",
        tools: &["provider_add"],
        includes: &[],
    },
    // Not in any platform toolset: enable it with `toolsets: [..., mikrotik]`.
    ToolsetSpec {
        name: "mikrotik",
        description: "Run RouterOS commands on configured MikroTik routers (API or REST)",
        tools: &["mikrotik"],
        includes: &[],
    },
    // Not in any platform toolset: enable it with `toolsets: [..., artex]`.
    ToolsetSpec {
        name: "artex",
        description: "Call the ARTEX executor over its HTTP API (health, tasks, retest)",
        tools: &["artex_health", "artex_list_tasks", "artex_get_task", "artex_create_task", "artex_retest"],
        includes: &[],
    },
    ToolsetSpec {
        name: "clite-cli",
        description: "Everything, for the interactive terminal",
        tools: &[],
        includes: CLI_INCLUDES,
    },
    ToolsetSpec {
        name: "clite-gateway",
        description: "Messaging platforms",
        tools: &[],
        includes: CLI_INCLUDES,
    },
    // A cron run has no user to ask and must not schedule more cron jobs.
    ToolsetSpec { name: "clite-cron", description: "Scheduled runs", tools: &[], includes: CRON_INCLUDES },
    // A subagent cannot delegate further, ask the user, write shared memory or schedule work.
    ToolsetSpec {
        name: "clite-subagent",
        description: "Delegated workers",
        tools: &[],
        includes: &["terminal", "file", "web", "todo", "skills", "session_search"],
    },
];

/// The toolsets a subagent gets by default (`agent/delegation.py`).
pub const DEFAULT_CHILD_TOOLSETS: &[&str] = &["terminal", "file", "web", "skills", "session_search", "todo"];

pub fn spec(name: &str) -> Option<&'static ToolsetSpec> {
    TOOLSETS.iter().find(|t| t.name == name)
}

/// Whether `name` is a toolset: static, an alias for all, or the toolset of a known tool.
pub fn toolset_exists(name: &str, all: &[Arc<dyn Tool>]) -> bool {
    ALL_ALIASES.contains(&name) || spec(name).is_some() || all.iter().any(|t| t.toolset() == name)
}

fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_string());
    }
}

fn resolve_into(name: &str, all: &[Arc<dyn Tool>], visiting: &mut Vec<String>, out: &mut Vec<String>) {
    if ALL_ALIASES.contains(&name) {
        let mut names: Vec<&str> = all.iter().map(|t| t.name()).collect();
        names.sort();
        for n in names {
            push_unique(out, n);
        }
        return;
    }
    if visiting.iter().any(|v| v == name) {
        return;
    }
    visiting.push(name.to_string());
    if let Some(spec) = spec(name) {
        for t in spec.tools {
            push_unique(out, t);
        }
        for inc in spec.includes {
            resolve_into(inc, all, visiting, out);
        }
        if name.starts_with(PLATFORM_PREFIX) {
            // A platform toolset carries every connected MCP server.
            let mut mcp: Vec<&str> =
                all.iter().filter(|t| t.toolset().starts_with(MCP_PREFIX)).map(|t| t.name()).collect();
            mcp.sort();
            for n in mcp {
                push_unique(out, n);
            }
        }
    }
    let mut own: Vec<&str> = all.iter().filter(|t| t.toolset() == name).map(|t| t.name()).collect();
    own.sort();
    for n in own {
        push_unique(out, n);
    }
    visiting.pop();
}

/// Tool names in toolset `name`, following `includes`. Unknown names resolve to the tools
/// registered under that toolset name, else to nothing.
pub fn resolve_toolset(name: &str, all: &[Arc<dyn Tool>]) -> Vec<String> {
    let mut out = Vec::new();
    resolve_into(name, all, &mut Vec::new(), &mut out);
    out
}

/// Tool names in all of `names`, deduplicated, in order.
pub fn resolve_toolsets<S: AsRef<str>>(names: &[S], all: &[Arc<dyn Tool>]) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        for t in resolve_toolset(n.as_ref(), all) {
            push_unique(&mut out, &t);
        }
    }
    out
}

/// Names of the enabled tools for these toolsets: `disabled` subtracted last (it always wins),
/// unavailable tools dropped, sorted by name.
pub fn resolve_enabled<S: AsRef<str>>(
    enabled: &[S],
    disabled: &[S],
    config: &Config,
    all: &[Arc<dyn Tool>],
) -> Vec<String> {
    let blocked: HashSet<String> = resolve_toolsets(disabled, all).into_iter().collect();
    let mut names: Vec<String> = resolve_toolsets(enabled, all)
        .into_iter()
        .filter(|n| !blocked.contains(n))
        .filter(|n| all.iter().any(|t| t.name() == n && t.is_available(config)))
        .collect();
    names.sort();
    names
}

/// The tools enabled by `toolsets` / `disabled_toolsets` in `config`, plus availability,
/// sorted by name so the request prefix is stable.
pub fn enabled_tools(config: &Config, all: &[Arc<dyn Tool>]) -> Vec<Arc<dyn Tool>> {
    let enabled = config.get_list("toolsets");
    let disabled = config.get_list("disabled_toolsets");
    let names = resolve_enabled(&enabled, &disabled, config, all);
    names.iter().filter_map(|n| all.iter().find(|t| t.name() == n).cloned()).collect()
}

/// Static toolsets plus any toolset that exists only because a tool declares it:
/// `(name, description)`, sorted by name.
pub fn all_toolsets(all: &[Arc<dyn Tool>]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> =
        TOOLSETS.iter().map(|t| (t.name.to_string(), t.description.to_string())).collect();
    for t in all {
        if !out.iter().any(|(n, _)| n == t.toolset()) {
            out.push((t.toolset().to_string(), "Registered by an extension".to_string()));
        }
    }
    out.sort();
    out
}
