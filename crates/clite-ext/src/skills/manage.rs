//! `skill_manage`: the agent keeps its own procedural memory (port of `skills/manager.py` and
//! the `skill_manage` half of `builtin/skills.py`).
//!
//! Every write is validated first and written atomically, and only the local tier
//! (`<home>/skills`) is writable: editing a skill from a read-only tier copies it there first.
//! What would be written goes through the bundle scanner of the skills hub, so an agent cannot
//! save a skill the hub would refuse to install. Each change is told to `on_skill_lifecycle`
//! listeners with the action, the skill's name and who made it.
//!
//! Deleting a skill or one of its files is the destructive part: in an unattended run it waits
//! for the approver (the operator, where there is one), as the Python build's operator does.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use clite_core::{ApprovalChoice, ApprovalRequest, Tool, ToolContext};
use clite_tools::tools::skills::{Skill, discover_skills, parse_skill};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::hub::safe_local_path;
use super::scanner::scan_bundle;

const SKILL_FILE: &str = "SKILL.md";
const LINKED_DIRS: [&str; 4] = ["references", "templates", "scripts", "assets"];
const MAX_SUPPORT_FILE_CHARS: usize = 1_000_000;
const MAX_NAME_LENGTH: usize = 64;
/// Who makes the changes this tool makes.
const ORIGIN: &str = "agent";

static NAME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]*$").unwrap());

type Outcome = Result<Map<String, Value>, String>;

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("skill name is required".into());
    }
    if name.len() > MAX_NAME_LENGTH {
        return Err(format!("skill name is longer than {MAX_NAME_LENGTH} characters"));
    }
    if !NAME_RE.is_match(name) {
        return Err(format!(
            "invalid skill name {name:?}: use lowercase letters, digits, dots, hyphens and underscores, \
             starting with a letter or digit"
        ));
    }
    Ok(())
}

/// Refuse what the hub's scanner would refuse to install.
fn scan(path: &str, content: &str, what: &str) -> Result<(), String> {
    let files = BTreeMap::from([(path.to_string(), content.as_bytes().to_vec())]);
    let report = scan_bundle(&files);
    if report.blocked() {
        let found: Vec<String> = report
            .threats
            .values()
            .cloned()
            .chain(report.binaries.iter().map(|_| "not a text file".to_string()))
            .collect();
        return Err(format!("{what} was rejected by the security scan ({})", found.join("; ")));
    }
    Ok(())
}

fn check_content(content: &str, name: &str) -> Result<(), String> {
    parse_skill(content, Some(name))?;
    scan(SKILL_FILE, content, "skill content")
}

fn check_support_content(path: &str, content: &str) -> Result<(), String> {
    if content.chars().count() > MAX_SUPPORT_FILE_CHARS {
        return Err(format!("supporting file is larger than {MAX_SUPPORT_FILE_CHARS} characters"));
    }
    scan(path, content, "file content")
}

fn write(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    clite_core::io::atomic_write(path, content.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

fn outcome(pairs: Value) -> Map<String, Value> {
    pairs.as_object().cloned().unwrap_or_default()
}

/// The skill writes of one tool call.
struct Manager<'a> {
    ctx: &'a ToolContext,
}

impl Manager<'_> {
    fn root(&self) -> PathBuf {
        self.ctx.paths.skills_dir()
    }

    fn find(&self, name: &str) -> Option<Skill> {
        discover_skills(&self.ctx.cwd, &self.ctx.paths, &self.ctx.config, true, true)
            .into_iter()
            .find(|s| s.name == name)
    }

    fn require(&self, name: &str) -> Result<Skill, String> {
        self.find(name)
            .ok_or_else(|| format!("skill {name:?} does not exist; use skills_list to see what is available"))
    }

    /// No symlink anywhere from the skills root down, and nothing outside it.
    fn safe(&self, path: &Path) -> Result<(), String> {
        safe_local_path(&self.root(), path).map(|_| ()).map_err(|e| e.to_string())
    }

    /// The hard line every file tool keeps (the agent's own code, credentials, system paths).
    fn guard(&self, path: &Path) -> Result<(), String> {
        match clite_tools::gate::write_denied(path, self.ctx) {
            Some(reason) => Err(format!("cannot modify {}: {reason}", path.display())),
            None => Ok(()),
        }
    }

    fn local_dir(&self, name: &str, category: &str) -> Result<PathBuf, String> {
        if category.is_empty() {
            return Ok(self.root().join(name));
        }
        validate_name(category)?;
        Ok(self.root().join(category).join(name))
    }

    fn support_path(&self, skill: &Skill, file_path: &str) -> Result<PathBuf, String> {
        let relative = Path::new(file_path);
        let parts: Vec<Component> = relative.components().collect();
        let normal = parts.iter().all(|c| matches!(c, Component::Normal(_)));
        let first = parts.first().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
        if file_path.is_empty() || !normal || parts.len() < 2 || !LINKED_DIRS.contains(&first.as_str()) {
            return Err(format!("supporting files must live under one of: {}", LINKED_DIRS.join(", ")));
        }
        let target = skill.directory.join(relative);
        self.safe(&target)?;
        Ok(target)
    }

    /// `skill` in the local tier, copied there first when it lives in a read-only tier.
    fn writable(&self, skill: Skill, file_path: Option<&str>) -> Result<Skill, String> {
        if skill.tier == "local" {
            self.safe(&skill.directory)?;
            return Ok(skill);
        }
        let target = self.local_dir(&skill.name, &skill.category)?;
        self.safe(&target)?;
        let local = Skill { directory: target.clone(), tier: "local", ..skill.clone() };
        let first_write = match file_path {
            Some(path) => self.support_path(&local, path)?,
            None => target.join(SKILL_FILE),
        };
        self.guard(&first_write)?;
        if target.exists() {
            return Err(format!(
                "cannot copy {:?} to the local tier: {} already exists",
                skill.name,
                target.display()
            ));
        }
        crate::plugins::manager::copy_dir(&skill.directory, &target)
            .map_err(|e| format!("could not copy {:?} to the local tier: {e}", skill.name))?;
        tracing::info!("copied {} skill {} to the local tier for editing", skill.tier, skill.name);
        Ok(local)
    }

    async fn notify(&self, action: &str, name: &str) {
        clite_core::hooks::invoke_hook_async(
            &self.ctx.paths.home,
            "on_skill_lifecycle",
            clite_core::hooks::hook_args([
                ("action", json!(action)),
                ("skill_name", json!(name)),
                ("origin", json!(ORIGIN)),
            ]),
        )
        .await;
    }

    /// A delete in an unattended run waits for the approver; a person at the keyboard asked
    /// for it already.
    async fn confirm_delete(&self, what: String) -> Result<(), String> {
        if !self.ctx.unattended() {
            return Ok(());
        }
        let request = ApprovalRequest {
            command: what.clone(),
            description: "deletes a skill or one of its files".into(),
            pattern_keys: Vec::new(),
            choices: vec![ApprovalChoice::Once, ApprovalChoice::Deny],
            tool_name: "skill_manage".into(),
        };
        match self.ctx.approver.approve(request).await {
            ApprovalChoice::Deny => Err(format!("Refused: {what} was not approved.")),
            _ => Ok(()),
        }
    }

    async fn create(&self, name: &str, content: &str, category: &str) -> Outcome {
        validate_name(name)?;
        if self.find(name).is_some_and(|s| s.tier == "local") {
            return Err(format!("skill {name:?} already exists; use action='patch' or 'edit' to change it"));
        }
        check_content(content, name)?;
        let file = self.local_dir(name, category)?.join(SKILL_FILE);
        self.safe(&file)?;
        self.guard(&file)?;
        write(&file, content)?;
        clite_tools::tools::skill_usage::record_created(&self.ctx.paths, name, ORIGIN);
        self.notify("create", name).await;
        Ok(outcome(json!({"name": name, "path": file.display().to_string(), "created": true})))
    }

    async fn edit(&self, name: &str, content: &str) -> Outcome {
        let skill = self.writable(self.require(name)?, None)?;
        check_content(content, name)?;
        let file = skill.directory.join(SKILL_FILE);
        self.safe(&file)?;
        self.guard(&file)?;
        write(&file, content)?;
        self.notify("edit", name).await;
        Ok(outcome(json!({"name": name, "path": file.display().to_string(), "updated": true})))
    }

    async fn patch(&self, name: &str, old: &str, new: &str, file_path: &str, replace_all: bool) -> Outcome {
        if old.is_empty() {
            return Err("old_string is required".into());
        }
        let support = (!file_path.is_empty()).then_some(file_path);
        let skill = self.writable(self.require(name)?, support)?;
        let target = match support {
            Some(path) => self.support_path(&skill, path)?,
            None => skill.directory.join(SKILL_FILE),
        };
        self.safe(&target)?;
        self.guard(&target)?;
        if !target.is_file() {
            return Err(format!("{file_path:?} does not exist in skill {name:?}"));
        }
        let current = std::fs::read_to_string(&target).map_err(|e| e.to_string())?;
        let count = current.matches(old).count();
        if count == 0 {
            return Err("old_string was not found; view the skill again and copy the text exactly".into());
        }
        if count > 1 && !replace_all {
            return Err(format!(
                "old_string matches {count} places; add context to make it unique or set replace_all=true"
            ));
        }
        let updated = current.replace(old, new);
        match support {
            Some(path) => check_support_content(path, &updated)?,
            None => check_content(&updated, name)?,
        }
        write(&target, &updated)?;
        self.notify("patch", name).await;
        Ok(outcome(json!({"name": name, "path": target.display().to_string(), "replacements": count})))
    }

    async fn delete(&self, name: &str) -> Outcome {
        let skill = self.require(name)?;
        if skill.tier != "local" {
            return Err(format!(
                "skill {name:?} comes from the {} tier and cannot be deleted; add it to skills.disabled in \
                 config.yaml to hide it",
                skill.tier
            ));
        }
        self.safe(&skill.directory)?;
        self.guard(&skill.directory)?;
        self.confirm_delete(format!("delete the skill {name}")).await?;
        std::fs::remove_dir_all(&skill.directory)
            .map_err(|e| format!("could not delete {}: {e}", skill.directory.display()))?;
        self.notify("delete", name).await;
        Ok(outcome(json!({"name": name, "deleted": true})))
    }

    async fn write_file(&self, name: &str, file_path: &str, content: &str) -> Outcome {
        let skill = self.writable(self.require(name)?, Some(file_path))?;
        let target = self.support_path(&skill, file_path)?;
        self.guard(&target)?;
        check_support_content(file_path, content)?;
        write(&target, content)?;
        self.notify("write_file", name).await;
        Ok(outcome(json!({"name": name, "path": target.display().to_string(), "written": true})))
    }

    async fn remove_file(&self, name: &str, file_path: &str) -> Outcome {
        let skill = self.writable(self.require(name)?, Some(file_path))?;
        let target = self.support_path(&skill, file_path)?;
        self.guard(&target)?;
        if !target.is_file() {
            return Err(format!("{file_path:?} does not exist in skill {name:?}"));
        }
        self.confirm_delete(format!("remove {file_path} from the skill {name}")).await?;
        std::fs::remove_file(&target).map_err(|e| format!("could not remove {}: {e}", target.display()))?;
        self.notify("remove_file", name).await;
        Ok(outcome(json!({"name": name, "path": target.display().to_string(), "removed": true})))
    }
}

/// The `skill_manage` tool.
pub struct SkillManageTool;

#[async_trait]
impl Tool for SkillManageTool {
    fn name(&self) -> &str {
        "skill_manage"
    }
    fn toolset(&self) -> &str {
        "skills"
    }
    fn description(&self) -> &str {
        "Create and maintain skills: your procedural memory. Save a skill after solving a non-trivial \
         task in a reusable way, and patch a skill the moment you find it wrong or incomplete. Actions: \
         'create' (name, content = full SKILL.md with frontmatter), 'patch' (name, old_string, new_string; \
         preferred for changes), 'edit' (name, content = full replacement), 'delete' (name), \
         'write_file' (name, file_path, file_content), 'remove_file' (name, file_path)."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "patch", "edit", "delete", "write_file", "remove_file"],
                },
                "name": {
                    "type": "string",
                    "description": "Skill name: lowercase letters, digits, dots, hyphens, underscores.",
                },
                "content": {
                    "type": "string",
                    "description": "Full SKILL.md text, starting with the --- frontmatter (name, description).",
                },
                "category": {"type": "string", "description": "For create: optional category directory."},
                "old_string": {"type": "string", "description": "For patch: exact text to replace."},
                "new_string": {"type": "string", "description": "For patch: replacement text."},
                "replace_all": {"type": "boolean", "description": "For patch: replace every occurrence."},
                "file_path": {
                    "type": "string",
                    "description": "Supporting file path under references/, templates/, scripts/ or assets/.",
                },
                "file_content": {"type": "string", "description": "For write_file: the file's content."},
            },
            "required": ["action", "name"],
        })
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let text = |k: &str| match args.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let action = text("action");
        let name = text("name");
        let m = Manager { ctx };
        let result = match action.as_str() {
            "create" => m.create(&name, &text("content"), text("category").trim()).await,
            "edit" => m.edit(&name, &text("content")).await,
            "patch" => {
                let replace_all = args.get("replace_all").is_some_and(crate::truthy);
                m.patch(&name, &text("old_string"), &text("new_string"), &text("file_path"), replace_all)
                    .await
            }
            "delete" => m.delete(&name).await,
            "write_file" => m.write_file(&name, &text("file_path"), &text("file_content")).await,
            "remove_file" => m.remove_file(&name, &text("file_path")).await,
            other => Err(format!(
                "Unknown action {:?}. Use create, patch, edit, delete, write_file or remove_file.",
                other
            )),
        };
        match result {
            Ok(mut map) => {
                map.insert("success".into(), json!(true));
                Value::Object(map).to_string()
            }
            Err(e) => json!({"error": e}).to_string(),
        }
    }
}

/// The tools this crate adds to every agent (beside the MCP servers' tools).
pub fn tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![std::sync::Arc::new(SkillManageTool)]
}
