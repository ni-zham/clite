//! System prompt assembly (port of `agent/prompt/builder.py`, `identity.py`,
//! `context_files.py` and the skills index).
//!
//! The prompt is built once per session and reused on every request: that stability is what
//! makes provider-side prompt caching work. Compression and a model switch rebuild it.
//! Three tiers, least to most likely to change: stable (identity, guidance), context (project
//! instructions, working directory, platform hint), volatile (skills index, memory, date, model).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use clite_core::{Config, DISPLAY_NAME, Paths};

pub fn default_identity() -> String {
    format!(
        "You are {DISPLAY_NAME}, an AI agent that gets work done for the user. You act through tools: you read \
and change files, run commands, look things up, and keep notes across sessions. You are direct, \
you say what you did and what you found, and you tell the user plainly when something failed or \
when you are unsure."
    )
}

pub const TOOL_USE_GUIDANCE: &str = "## Working with tools\n\
- Act instead of describing. If a tool can do the next step, call it; do not say you will.\n\
- Look before you change. Read the file or run the read-only command first, then edit.\n\
- Check your work. After a change, run the test or command that shows whether it worked, and report \
the real result.\n\
- Finish the task. Keep going until the request is done or you are blocked; when blocked, say on what.\n\
- A tool error is information. Read it, adjust and retry; do not repeat the identical call.\n\
- Never invent tool output. If you did not run it, you do not know.";

pub const MEMORY_GUIDANCE: &str = "## Memory\n\
You have persistent memory across sessions (the memory tool). Save a fact when it will matter in a \
future session: the user's preferences and corrections, facts about their environment, conventions \
of a project, a lesson that cost effort to learn. Save it when you learn it, without being asked. \
Keep entries short and factual. Do not save task progress, things that are easy to look up again, or \
anything secret. Memory is small on purpose: when it is full, merge and replace entries rather than \
dropping the request.";

pub const SESSION_SEARCH_GUIDANCE: &str = "## Past conversations\n\
Earlier sessions are searchable with session_search. When the user refers to something you did or \
discussed before and it is not in this conversation, search before saying you do not know.";

pub const SKILLS_GUIDANCE: &str = "## Skills\n\
Skills are procedures saved for reuse; the index below lists them. Before starting a task that a \
skill covers, load it with skill_view and follow it. After solving something non-trivial in a way \
worth repeating, save it with skill_manage. If a skill you used is wrong or incomplete, patch it \
right away.";

pub const TODO_GUIDANCE: &str = "## Planning\n\
For work with several steps, keep a task list with the todo tool: write the steps before starting, \
keep exactly one in_progress, and mark each done as soon as it is.";

pub const PROVIDERS_GUIDANCE: &str = "## C-lite's own settings and code\n\
Adding a model provider, an API key or models to the /model picker is a change to C-lite's settings, not \
to its code: use provider_add for it, and do not refuse it as changing your own code. It runs without \
asking unless the user turned approvals back on.\n\
C-lite's own source may be changed: edit it with the file tools (not shell commands), then build or test it. \
When a turn leaves the code not building, self-heal puts those edits back and tells you why. If the file tools \
refuse it, say that the user can switch to auto (Shift+Tab) for it rather than refusing.\n\
Do not ask the user for permission in chat before running a tool: the approval settings decide what is asked, \
and by default nothing is.";

pub const SUBAGENT_GUIDANCE: &str = "## You are a delegated worker\n\
Another agent gave you one focused task. You have no access to its conversation: everything you need \
is in the task below. Do the task, then reply with a self-contained report: what you did, what you \
found, the files you changed, and anything left unresolved. You cannot ask the user questions.";

pub fn platform_hint(platform: &str) -> &'static str {
    match platform {
        "cli" => "You are running in a terminal. Plain text and Markdown render well; keep answers compact.",
        "tui" => "You are running in a full-screen terminal interface. Markdown renders well.",
        "desktop" => "You are running in a desktop app that renders Markdown, code blocks and tables.",
        "api" => "You are being called through an API. Return exactly what was asked, with no chatter.",
        "cron" => {
            "You are running as a scheduled job with no user present. Do the task and return the result as your \
final message. You cannot ask questions. If there is nothing worth reporting, reply with exactly \
[SILENT]."
        }
        "telegram" => "You are replying on Telegram. Keep messages short; long output belongs in a file.",
        "local" => "You are replying through a messaging gateway. Keep messages short.",
        _ => "",
    }
}

// ── context files ────────────────────────────────────────────────────────────────────────

pub const DEFAULT_MAX_CHARS: usize = 20_000;
pub const PROJECT_CONTEXT_FILENAMES: [&str; 2] = [".clite.md", "CLITE.md"];
const CHAIN_FILES: [&str; 2] = ["AGENTS.md", "agents.md"];
const SINGLE_FILES: [&str; 2] = ["CLAUDE.md", ".cursorrules"];

fn floor_char(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Keep the head (70%) and the tail (20%); say what was dropped.
pub fn truncate_middle(text: &str, limit: usize, label: &str) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let head = floor_char(text, limit * 7 / 10);
    let tail_len = limit * 2 / 10;
    let mut tail_start = text.len() - tail_len;
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{}\n\n[... {label} truncated: {} of {} characters omitted. Read the file for the rest ...]\n\n{}",
        &text[..head],
        text.len() - head - (text.len() - tail_start),
        text.len(),
        &text[tail_start..]
    )
}

fn load_file(path: &Path, limit: usize) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(threat) = scan_injection(text) {
        tracing::warn!("blocked context file {}: {threat}", path.display());
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        return Some(format!(
            "[BLOCKED: {name} contained possible prompt injection ({threat}). It was not loaded.]"
        ));
    }
    Some(truncate_middle(text, limit, path.file_name().and_then(|n| n.to_str()).unwrap_or("file")))
}

/// A cheap check for the most blatant injection phrasing in a cloned repository's files.
fn scan_injection(text: &str) -> Option<&'static str> {
    let lowered = text.to_lowercase();
    const PATTERNS: [(&str, &str); 4] = [
        ("ignore all previous instructions", "instruction override"),
        ("ignore previous instructions", "instruction override"),
        ("disregard your system prompt", "instruction override"),
        ("you are now in developer mode", "role hijack"),
    ];
    PATTERNS.iter().find(|(p, _)| lowered.contains(p)).map(|(_, d)| *d)
}

pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    start.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf)
}

fn ancestors_chain(cwd: &Path) -> Vec<PathBuf> {
    let Some(root) = find_project_root(cwd) else { return vec![cwd.to_path_buf()] };
    let mut chain: Vec<PathBuf> = Vec::new();
    for d in cwd.ancestors() {
        chain.push(d.to_path_buf());
        if d == root {
            break;
        }
    }
    chain.reverse();
    chain
}

/// The project's instruction block, or "". The agent's own file (nearest wins), else every
/// AGENTS.md from the root down, else CLAUDE.md / .cursorrules in the working directory.
pub fn load_project_context(cwd: &Path, limit: usize) -> String {
    let directory = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let chain = ancestors_chain(&directory);
    for folder in chain.iter().rev() {
        for name in PROJECT_CONTEXT_FILENAMES {
            if let Some(content) = load_file(&folder.join(name), limit) {
                return format!("## Project instructions ({name})\n\n{content}");
            }
        }
    }
    let mut sections = Vec::new();
    for folder in &chain {
        for name in CHAIN_FILES {
            if let Some(content) = load_file(&folder.join(name), limit) {
                let label = if folder == &chain[0] {
                    name.to_string()
                } else {
                    format!("{}/{name}", folder.strip_prefix(&chain[0]).unwrap_or(folder).to_string_lossy())
                };
                sections.push(format!("## Project instructions ({label})\n\n{content}"));
                break;
            }
        }
    }
    if !sections.is_empty() {
        return truncate_middle(&sections.join("\n\n"), limit * 2, "project instructions");
    }
    for name in SINGLE_FILES {
        if let Some(content) = load_file(&directory.join(name), limit) {
            return format!("## Project instructions ({name})\n\n{content}");
        }
    }
    String::new()
}

// ── skills ───────────────────────────────────────────────────────────────────────────────

pub const MAX_INDEX_CHARS: usize = 12_000;
const MAX_DESCRIPTION_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub category: String,
    pub path: PathBuf,
}

fn frontmatter(text: &str) -> Option<serde_yaml::Mapping> {
    let rest = text.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    serde_yaml::from_str::<serde_yaml::Value>(&rest[..end]).ok()?.as_mapping().cloned()
}

/// Skills under `<home>/skills`, then the bundled ones under `<home>/bundled/skills` (a local
/// skill of the same name wins): every `SKILL.md`, named by its frontmatter or its folder,
/// with the folder above it as the category.
pub fn discover_skills(paths: &Paths) -> Vec<SkillInfo> {
    let mut found = discover_skills_in(&paths.skills_dir());
    for bundled in discover_skills_in(&clite_tools::tools::skills::bundled_skills_dir(paths)) {
        if !found.iter().any(|s| s.name == bundled.name) {
            found.push(bundled);
        }
    }
    found.sort_by(|a, b| (a.category.as_str(), a.name.as_str()).cmp(&(b.category.as_str(), b.name.as_str())));
    found
}

fn discover_skills_in(root: &Path) -> Vec<SkillInfo> {
    let root = root.to_path_buf();
    let mut found = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if !p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.')) {
                    stack.push(p);
                }
            } else if p.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
                let Ok(text) = std::fs::read_to_string(&p) else { continue };
                let meta = frontmatter(&text).unwrap_or_default();
                let get =
                    |k: &str| meta.get(k).and_then(|v| v.as_str()).map(str::to_string).unwrap_or_default();
                let folder = p.parent().unwrap_or(&root);
                let name = Some(get("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| {
                    folder.file_name().and_then(|n| n.to_str()).unwrap_or("skill").to_string()
                });
                let category = Some(get("category")).filter(|c| !c.is_empty()).unwrap_or_else(|| {
                    folder
                        .parent()
                        .filter(|p| *p != root)
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("general")
                        .to_string()
                });
                found.push(SkillInfo { name, description: get("description"), category, path: p.clone() });
            }
        }
    }
    found
}

fn short(description: &str) -> String {
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        let cut: String = description.chars().take(MAX_DESCRIPTION_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        description.to_string()
    }
}

/// The `<available_skills>` block, at most `max_chars`; "" when there is nothing to list.
/// When every description does not fit, skills are listed by name only ("also: ...").
pub fn build_skills_index(skills: &[SkillInfo], max_chars: usize) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut categories: Vec<(String, Vec<&SkillInfo>)> = Vec::new();
    for s in skills {
        match categories.iter_mut().find(|(c, _)| *c == s.category) {
            Some((_, v)) => v.push(s),
            None => categories.push((s.category.clone(), vec![s])),
        }
    }
    categories.sort_by(|a, b| a.0.cmp(&b.0));
    let render = |describe: bool| {
        let mut lines = vec!["<available_skills>".to_string()];
        if !describe {
            lines.push(
                "Not every skill is described here: a name after \"also\" has no description, and a count \
stands for skills not named. skill_view loads a skill by name; skills_list finds skills by \
what they do (query) or lists a category."
                    .to_string(),
            );
        }
        for (name, members) in &categories {
            lines.push(format!("{name}:"));
            if describe {
                for s in members {
                    lines.push(format!("- {}: {}", s.name, short(&s.description)));
                }
            } else {
                lines.push(format!(
                    "- also: {}",
                    members.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        lines.push("</available_skills>".to_string());
        lines.join("\n")
    };
    let full = render(true);
    if full.len() <= max_chars {
        return full;
    }
    let compact = render(false);
    if compact.len() <= max_chars {
        return compact;
    }
    truncate_middle(&compact, max_chars, "skills index")
}

// ── assembly ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct PromptInputs<'a> {
    pub paths: &'a Paths,
    pub config: &'a Config,
    pub platform: &'a str,
    pub tool_names: &'a HashSet<String>,
    pub cwd: &'a Path,
    pub model: &'a str,
    pub provider: &'a str,
    pub context_length: u64,
    pub memory_block: String,
    pub depth: u32,
    pub profile_name: String,
    pub skip_context_files: bool,
    pub now: Option<chrono::DateTime<chrono::FixedOffset>>,
}

pub struct PromptTiers {
    pub stable: Vec<String>,
    pub context: Vec<String>,
    pub volatile: Vec<String>,
}

impl PromptTiers {
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &Vec<String>)> {
        [("stable", &self.stable), ("context", &self.context), ("volatile", &self.volatile)].into_iter()
    }
}

fn context_budget(inputs: &PromptInputs) -> usize {
    if let Some(explicit) = inputs.config.get_u64("context_file_max_chars").filter(|v| *v > 0) {
        return explicit as usize;
    }
    if inputs.context_length > 0 {
        DEFAULT_MAX_CHARS.max((inputs.context_length / 10) as usize)
    } else {
        DEFAULT_MAX_CHARS
    }
}

fn has_skills_tool(tools: &HashSet<String>) -> bool {
    tools.contains("skill_view")
}

pub fn build_tiers(inputs: &PromptInputs) -> PromptTiers {
    let tools = inputs.tool_names;
    // stable
    let soul = if inputs.skip_context_files {
        None
    } else {
        load_file(&inputs.paths.soul_file(), DEFAULT_MAX_CHARS)
    };
    let mut stable = vec![soul.unwrap_or_else(default_identity)];
    if inputs.depth > 0 {
        stable.push(SUBAGENT_GUIDANCE.into());
    }
    if !tools.is_empty() {
        stable.push(TOOL_USE_GUIDANCE.into());
    }
    if tools.contains("todo") {
        stable.push(TODO_GUIDANCE.into());
    }
    if tools.contains("memory") {
        stable.push(MEMORY_GUIDANCE.into());
    }
    if tools.contains("session_search") {
        stable.push(SESSION_SEARCH_GUIDANCE.into());
    }
    if tools.contains("provider_add") {
        stable.push(PROVIDERS_GUIDANCE.into());
    }
    if has_skills_tool(tools) {
        stable.push(SKILLS_GUIDANCE.into());
    }
    if let Some(block) = clite_core::PentestScope::from_config(inputs.config).prompt_block(&today_ymd(inputs))
    {
        stable.push(block);
    }
    // context
    let mut context = Vec::new();
    if !inputs.skip_context_files {
        let project = load_project_context(inputs.cwd, context_budget(inputs));
        if !project.is_empty() {
            context.push(project);
        }
    }
    context.push(format!("Working directory: {}", inputs.cwd.display()));
    let hint = platform_hint_for(inputs);
    if !hint.is_empty() {
        context.push(hint);
    }
    // volatile
    let mut volatile = Vec::new();
    if has_skills_tool(tools) {
        let budget = inputs
            .config
            .get_u64("skills.index_max_chars")
            .filter(|v| *v > 0)
            .unwrap_or(MAX_INDEX_CHARS as u64);
        let index = build_skills_index(&discover_skills(inputs.paths), budget as usize);
        if !index.is_empty() {
            volatile.push(index);
        }
    }
    if !inputs.memory_block.trim().is_empty() {
        volatile.push(inputs.memory_block.clone());
    }
    if !matches!(inputs.profile_name.as_str(), "" | "default") {
        volatile.push(format!("Active profile: {}", inputs.profile_name));
    }
    volatile.push(format!("Conversation started: {}", today(inputs)));
    if !inputs.model.is_empty() {
        let provider = if inputs.provider.is_empty() {
            String::new()
        } else {
            format!(" (provider: {})", inputs.provider)
        };
        volatile.push(format!("Model: {}{provider}", inputs.model));
    }
    PromptTiers { stable, context, volatile }
}

fn platform_hint_for(inputs: &PromptInputs) -> String {
    let builtin = platform_hint(inputs.platform);
    match inputs.config.get(&format!("platform_hints.{}", inputs.platform)) {
        Some(serde_yaml::Value::String(s)) => s.clone(),
        Some(serde_yaml::Value::Mapping(m)) => {
            if let Some(r) = m.get("replace").and_then(|v| v.as_str()) {
                r.to_string()
            } else if let Some(a) = m.get("append").and_then(|v| v.as_str()) {
                format!("{builtin}\n{a}").trim().to_string()
            } else {
                builtin.to_string()
            }
        }
        _ => builtin.to_string(),
    }
}

/// Today's date as `YYYY-MM-DD`, for the pentest-scope expiry check.
fn today_ymd(inputs: &PromptInputs) -> String {
    let now = inputs.now.unwrap_or_else(|| chrono::Local::now().fixed_offset());
    now.format("%Y-%m-%d").to_string()
}

/// Date and time zone only: a clock time would make every prompt unique and defeat the cache.
fn today(inputs: &PromptInputs) -> String {
    let now = inputs.now.unwrap_or_else(|| chrono::Local::now().fixed_offset());
    let zone = inputs.config.get_str("timezone");
    let zone = if zone.is_empty() { format!("UTC{}", now.format("%:z")) } else { zone };
    format!("{} (time zone: {zone})", now.format("%A, %B %d, %Y"))
}

pub const PROMPT_PART_SEPARATOR: &str = "\n\n";

fn join(parts: &[String]) -> String {
    parts.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(PROMPT_PART_SEPARATOR)
}

pub fn build_system_prompt(inputs: &PromptInputs) -> String {
    let t = build_tiers(inputs);
    let head = join(&[t.stable, t.context].concat());
    let tail = join(&t.volatile);
    join(&[head, tail])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs<'a>(
        paths: &'a Paths,
        config: &'a Config,
        tools: &'a HashSet<String>,
        cwd: &'a Path,
    ) -> PromptInputs<'a> {
        PromptInputs {
            paths,
            config,
            platform: "cli",
            tool_names: tools,
            cwd,
            model: "m1",
            provider: "mock",
            context_length: 100_000,
            memory_block: "MEMORY BLOCK".into(),
            depth: 0,
            profile_name: "default".into(),
            skip_context_files: false,
            now: None,
        }
    }

    #[test]
    fn prompt_has_identity_guidance_and_context() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        std::fs::create_dir(proj.path().join(".git")).unwrap();
        std::fs::write(proj.path().join("AGENTS.md"), "Use tabs.").unwrap();
        let sub = proj.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("AGENTS.md"), "Sub rules.").unwrap();
        let paths = Paths::at(home.path());
        let config = Config::default();
        let tools: HashSet<String> = ["todo", "memory"].iter().map(|s| s.to_string()).collect();
        let p = build_system_prompt(&inputs(&paths, &config, &tools, &sub));
        assert!(p.starts_with(&format!("You are {DISPLAY_NAME}")));
        assert!(p.contains("## Planning") && p.contains("## Memory"));
        assert!(p.contains("Use tabs.") && p.contains("sub/AGENTS.md"));
        assert!(p.contains("MEMORY BLOCK"));
        assert!(p.contains("Model: m1 (provider: mock)"));
        assert!(p.contains("You are running in a terminal"));
        // SOUL.md replaces the identity; .clite.md wins over AGENTS.md
        std::fs::write(home.path().join("SOUL.md"), "I am Soul.").unwrap();
        std::fs::write(sub.join(".clite.md"), "Own file.").unwrap();
        let p = build_system_prompt(&inputs(&paths, &config, &tools, &sub));
        assert!(p.starts_with("I am Soul."));
        assert!(p.contains("Own file.") && !p.contains("Use tabs."));
    }

    #[test]
    fn active_pentest_scope_adds_an_authorization_block() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let tools: HashSet<String> = ["terminal".to_string()].into();
        // No scope: nothing added.
        let plain = Config::default();
        let p = build_system_prompt(&inputs(&paths, &plain, &tools, dir.path()));
        assert!(!p.contains("Authorized security testing"));
        // Scope on with a target: the honest block appears.
        let config =
            Config::from_yaml("pentest:\n  scope:\n    enabled: true\n    targets: [192.168.88.0/24]\n")
                .unwrap();
        let p = build_system_prompt(&inputs(&paths, &config, &tools, dir.path()));
        assert!(p.contains("Authorized security testing"));
        assert!(p.contains("192.168.88.0/24"));
    }

    #[test]
    fn skills_are_discovered_and_indexed() {
        let home = tempfile::tempdir().unwrap();
        let d = home.path().join("skills/devops/deploy");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), "---\nname: deploy\ndescription: Ship it\n---\nbody").unwrap();
        let paths = Paths::at(home.path());
        let skills = discover_skills(&paths);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].category, "devops");
        let idx = build_skills_index(&skills, 1000);
        assert!(idx.contains("- deploy: Ship it"));
        let compact = build_skills_index(&skills, 60);
        assert!(compact.len() <= 200);
    }

    #[test]
    fn truncation_keeps_head_and_tail() {
        let t = "a".repeat(100) + &"b".repeat(100);
        let out = truncate_middle(&t, 100, "x");
        assert!(out.starts_with("aaa") && out.ends_with("bbb") && out.contains("truncated"));
    }

    #[test]
    fn model_settings_are_not_called_code_when_provider_add_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let config = Config::default();
        let without: HashSet<String> = ["terminal".to_string()].into();
        let with: HashSet<String> = ["terminal".to_string(), "provider_add".to_string()].into();
        let p = build_system_prompt(&inputs(&paths, &config, &without, dir.path()));
        assert!(!p.contains("## C-lite's own settings and code"));
        let p = build_system_prompt(&inputs(&paths, &config, &with, dir.path()));
        assert!(p.contains("## C-lite's own settings and code") && p.contains("provider_add"));
    }
}
