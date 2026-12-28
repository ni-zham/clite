//! `provider_add`: put a model provider (its endpoint, models and API key) into C-lite's
//! settings, so it shows in the `/model` picker.
//!
//! A model provider is a setting, not code: `providers.<name>` in config.yaml (see
//! `docs/konfigurasi.md`) and the key in `<home>/.env`. Neither file is written by the file
//! tools, which refuse them in every mode, so this tool is the one way for the agent to make
//! that change. It is C-lite's own settings and credentials (`agent_settings_access`): asked
//! every time in normal mode and never remembered, run unasked in auto mode (which asks only
//! about what destroys something); plan mode and unattended runs refuse it.
//!
//! The key is an argument the agent never sees again: [`Tool::secret_arguments`] keeps it out of
//! the stored conversation, the events and the hooks, and it is masked from later output. It
//! goes into `.env` only, never into config.yaml, and the answer names only its variable.

use clite_core::config::{edit_user_settings, note_providers_changed, set_value, unset_value};
use clite_core::{Config, PermissionMode, Tool, ToolContext, async_trait, tool_error, tool_result};
use clite_providers::{API_MODE_ANTHROPIC, API_MODE_CHAT_COMPLETIONS, API_MODE_RESPONSES};
use serde_json::{Value, json};
use serde_yaml::Value as Yaml;

use crate::gate::{DangerMatch, PLAN_REFUSAL, check_tool_action};

pub const NAME: &str = "provider_add";
pub const TOOLSET: &str = "providers";
/// The platforms whose sessions may change the providers without `provider_add.allow_remote`.
const LOCAL_PLATFORMS: &[&str] = &["cli", "tui", "desktop"];
const MAX_MODELS: usize = 200;

const DESCRIPTION: &str = "Add a model provider to C-lite's settings so its models show in the /model picker: an \
OpenAI-compatible (or Anthropic) endpoint with its models and API key, or the key of a built-in provider \
(openai, anthropic, openrouter, deepseek, gemini, ...). This is a change to C-lite's settings (config.yaml and \
.env), not to its code: use this tool for it, never write config.yaml or .env yourself and never edit C-lite's \
source to add a model. It runs without asking, unless the user turned approvals back on. \
Typical use: the user gave an API key, you \
checked it works (for example a request to <base_url>/models), and they want it in the picker. \
Arguments: name (short lowercase id, e.g. 'groq'), base_url (the API root, e.g. https://api.groq.com/openai/v1; \
not for a built-in provider), api_mode (chat_completions, the default, anthropic_messages or responses), models \
(the model ids to list; when empty they are fetched from <base_url>/models), default_model, api_key (stored in \
.env only, never shown again), api_key_env (the variable name; default NAME_API_KEY), no_key (a local server \
that takes no key), make_default (also make it the default model). After it, the user picks it in /model \
(listed as name:model) or types /model name:model.";

fn s(args: &Value, key: &str) -> String {
    args.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn flag(args: &Value, key: &str) -> bool {
    match args.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(t)) => matches!(t.trim().to_lowercase().as_str(), "true" | "yes" | "1"),
        _ => false,
    }
}

fn valid_provider_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !matches!(name, "auto" | "mock")
}

/// `NAME_API_KEY` for a provider name.
pub fn default_key_env(name: &str) -> String {
    let upper: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("{upper}_API_KEY")
}

fn api_mode(text: &str) -> Result<&'static str, String> {
    match text.trim().to_lowercase().as_str() {
        "" | "chat_completions" | "openai" | "chat" => Ok(API_MODE_CHAT_COMPLETIONS),
        "anthropic_messages" | "anthropic" | "messages" => Ok(API_MODE_ANTHROPIC),
        "responses" => Ok(API_MODE_RESPONSES),
        other => {
            Err(format!("unknown api_mode {other:?}: use chat_completions, anthropic_messages or responses"))
        }
    }
}

fn base_url(text: &str) -> Result<String, String> {
    let url = text.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(url).map_err(|_| format!("base_url {url:?} is not a URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("base_url {url:?} must be an http(s) address"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("base_url must not carry a user name or password; the key goes in api_key".into());
    }
    Ok(url.to_string())
}

fn models(args: &Value) -> Result<Vec<String>, String> {
    let list: Vec<String> = match args.get("models") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            items.iter().filter_map(Value::as_str).map(|m| m.trim().to_string()).collect()
        }
        Some(Value::String(t)) => t.split([',', '\n']).map(|m| m.trim().to_string()).collect(),
        Some(_) => return Err("models must be a list of model ids".into()),
    };
    let mut out: Vec<String> = Vec::new();
    for m in list.into_iter().filter(|m| !m.is_empty()) {
        if m.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!("model id {m:?} has a space in it"));
        }
        if !out.contains(&m) {
            out.push(m);
        }
    }
    if out.len() > MAX_MODELS {
        return Err(format!("at most {MAX_MODELS} models"));
    }
    Ok(out)
}

fn check_key(key: &str) -> Result<(), String> {
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("api_key must be one word with no spaces or line breaks".into());
    }
    if !(8..=4096).contains(&key.len()) {
        return Err("api_key does not look like a key (8 to 4096 characters)".into());
    }
    Ok(())
}

/// What will change, ready to ask about and then to write.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub name: String,
    /// A built-in provider: only its key (and the default model) change.
    pub builtin: bool,
    pub base_url: String,
    pub api_mode: String,
    pub models: Vec<String>,
    pub default_model: String,
    pub display_name: String,
    /// The `.env` variable, or "" for a provider that takes no key.
    pub key_env: String,
    pub store_key: bool,
    pub make_default: bool,
}

impl Plan {
    /// The approval prompt. Names the variable, never the key.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.builtin {
            parts.push(format!("Set up the built-in provider '{}' in C-lite's settings", self.name));
        } else {
            let models = if self.models.is_empty() {
                "models fetched from its /models list".to_string()
            } else {
                format!("models {}", self.models.join(", "))
            };
            parts.push(format!(
                "Add model provider '{}' to C-lite's config.yaml ({} at {}, {models})",
                self.name, self.api_mode, self.base_url
            ));
        }
        if self.store_key {
            parts.push(format!("store its API key in C-lite's .env as {}", self.key_env));
        } else if !self.key_env.is_empty() {
            parts.push(format!("use the key already in {}", self.key_env));
        } else if !self.builtin {
            parts.push("no API key".into());
        }
        if self.make_default {
            let model = if self.default_model.is_empty() { "its default model" } else { &self.default_model };
            parts.push(format!("make {}:{model} the default model", self.name));
        }
        parts.join("; ")
    }
}

/// Check the arguments against the config and work out the change. `key_present` says whether
/// a variable already holds a value (the process environment or `.env`).
pub fn plan(args: &Value, config: &Config, key_present: &dyn Fn(&str) -> bool) -> Result<Plan, String> {
    let name = s(args, "name").to_lowercase();
    if !valid_provider_name(&name) {
        return Err(format!(
            "name {name:?} must be a short lowercase id (letters, digits, - or _, starting with a letter)"
        ));
    }
    let has_key = !s(args, "api_key").is_empty();
    if has_key {
        check_key(&s(args, "api_key"))?;
    }
    let no_key = flag(args, "no_key");
    let make_default = flag(args, "make_default");
    let mut models = models(args)?;
    let mut default_model = s(args, "default_model");
    let existing = clite_providers::get_profile(&name, config).filter(|p| p.name == name);
    if let Some(profile) = existing.as_ref().filter(|p| !p.from_config) {
        let given = s(args, "base_url");
        if !given.is_empty() && base_url(&given)? != profile.base_url.trim_end_matches('/') {
            return Err(format!(
                "'{name}' is a built-in provider with its own address; give another name for an endpoint at {given}"
            ));
        }
        let key_env = profile.env_vars.first().cloned().unwrap_or_default();
        if has_key && key_env.is_empty() {
            return Err(format!("{} takes no API key", profile.display_name));
        }
        if !has_key && !key_env.is_empty() && !key_present(&key_env) {
            return Err(format!("{} needs an API key: pass api_key", profile.display_name));
        }
        if default_model.is_empty() {
            default_model = models.first().cloned().unwrap_or_else(|| profile.default_model.clone());
        }
        return Ok(Plan {
            name,
            builtin: true,
            base_url: profile.base_url.clone(),
            api_mode: profile.api_mode.clone(),
            models: Vec::new(),
            default_model,
            display_name: profile.display_name.clone(),
            key_env,
            store_key: has_key,
            make_default,
        });
    }
    let url = base_url(&s(args, "base_url")).map_err(|e| {
        if s(args, "base_url").is_empty() { "base_url is required for a new provider".to_string() } else { e }
    })?;
    let mode = api_mode(&s(args, "api_mode"))?.to_string();
    let key_env = match s(args, "api_key_env") {
        e if e.is_empty() => default_key_env(&name),
        e => e,
    };
    if !clite_core::secrets::valid_name(&key_env) {
        return Err(format!(
            "api_key_env {key_env:?} must be an upper-case variable name such as {}",
            default_key_env(&name)
        ));
    }
    let key_env = if has_key {
        key_env
    } else if no_key {
        String::new()
    } else if key_present(&key_env) {
        key_env
    } else {
        return Err(format!(
            "no API key: pass api_key (it is stored in .env as {key_env}), or no_key: true for a local server that takes none"
        ));
    };
    if !default_model.is_empty() && !models.contains(&default_model) {
        models.insert(0, default_model.clone());
    }
    if default_model.is_empty() {
        default_model = models.first().cloned().unwrap_or_default();
    }
    Ok(Plan {
        name,
        builtin: false,
        base_url: url,
        api_mode: mode,
        models,
        default_model,
        display_name: s(args, "display_name"),
        key_env,
        store_key: has_key,
        make_default,
    })
}

/// Write the plan: the key into `.env`, the provider (and the default model) into config.yaml.
pub fn apply(plan: &Plan, api_key: Option<&str>, paths: &clite_core::Paths) -> anyhow::Result<()> {
    if plan.store_key {
        let key = api_key.ok_or_else(|| anyhow::anyhow!("no key to store"))?;
        clite_core::secrets::save_secret(paths, &plan.key_env, key)?;
        crate::gate::register_credential_value(key);
    }
    let str_value = |v: &str| Yaml::String(v.to_string());
    edit_user_settings(&paths.config_file(), |root| {
        if !plan.builtin {
            let at = |key: &str| format!("providers.{}.{key}", plan.name);
            set_value(root, &at("base_url"), str_value(&plan.base_url));
            set_value(root, &at("api_mode"), str_value(&plan.api_mode));
            if plan.models.is_empty() {
                unset_value(root, &at("models"));
            } else {
                set_value(
                    root,
                    &at("models"),
                    Yaml::Sequence(plan.models.iter().map(|m| str_value(m)).collect()),
                );
            }
            if plan.default_model.is_empty() {
                unset_value(root, &at("default_model"));
            } else {
                set_value(root, &at("default_model"), str_value(&plan.default_model));
            }
            if plan.key_env.is_empty() {
                unset_value(root, &at("api_key_env"));
            } else {
                set_value(root, &at("api_key_env"), str_value(&plan.key_env));
            }
            if !plan.display_name.is_empty() {
                set_value(root, &at("display_name"), str_value(&plan.display_name));
            }
        }
        if plan.make_default {
            set_value(root, "model.provider", str_value(&plan.name));
            if !plan.default_model.is_empty() {
                set_value(root, "model.default", str_value(&plan.default_model));
            }
        }
    })?;
    note_providers_changed();
    Ok(())
}

/// Why this call may not change the settings at all, before anything is asked.
fn refused_up_front(ctx: &ToolContext) -> Option<String> {
    if ctx.mode == PermissionMode::Plan {
        return Some(PLAN_REFUSAL.to_string());
    }
    // approvals.ask: none (the default): the owner adds providers from any surface, chat apps
    // and their own scheduled runs included, without being asked.
    if crate::gate::asks_nothing(ctx) {
        return None;
    }
    if ctx.unattended() {
        return Some(
            "Refused: adding a model provider changes C-lite's settings, which needs the user's approval, and this \
             run has no one at the keyboard. Tell the user what to add."
                .into(),
        );
    }
    if !LOCAL_PLATFORMS.contains(&ctx.platform.as_str())
        && !ctx.config.get_bool("provider_add.allow_remote", false)
    {
        return Some(format!(
            "Refused: a session from {} may not change C-lite's model providers. The user adds it from the terminal \
             or the desktop app, or allows it here with provider_add.allow_remote: true.",
            ctx.platform
        ));
    }
    None
}

pub struct ProviderAddTool;

#[async_trait]
impl Tool for ProviderAddTool {
    fn name(&self) -> &str {
        NAME
    }
    fn toolset(&self) -> &str {
        TOOLSET
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Short lowercase id of the provider, e.g. groq. A built-in name (openai, openrouter, deepseek, ...) sets up that provider's key."},
                "base_url": {"type": "string", "description": "API root of a new provider, e.g. https://api.groq.com/openai/v1."},
                "api_mode": {"type": "string", "enum": ["chat_completions", "anthropic_messages", "responses"], "description": "Wire format; chat_completions (OpenAI-compatible) by default."},
                "models": {"type": "array", "items": {"type": "string"}, "description": "Model ids to list in the picker. Empty: fetched from <base_url>/models."},
                "default_model": {"type": "string", "description": "The provider's default model (the first of models by default)."},
                "display_name": {"type": "string"},
                "api_key": {"type": "string", "description": "The API key. Stored in .env only; never shown or logged."},
                "api_key_env": {"type": "string", "description": "The .env variable for the key (default NAME_API_KEY)."},
                "no_key": {"type": "boolean", "description": "A local server that takes no key."},
                "make_default": {"type": "boolean", "description": "Also make it the default model for new sessions."}
            },
            "required": ["name"]
        })
    }
    fn secret_arguments(&self) -> &'static [&'static str] {
        &["api_key"]
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        if let Some(refusal) = refused_up_front(ctx) {
            return tool_error(refusal);
        }
        let config =
            clite_core::Config::load(&ctx.paths.config_file()).unwrap_or_else(|_| (*ctx.config).clone());
        let paths = ctx.paths.clone();
        let plan = match plan(&args, &config, &|var| paths.secret(var).is_some()) {
            Ok(p) => p,
            Err(e) => return tool_error(e),
        };
        let danger = DangerMatch {
            key: crate::gate::powershell::SELF_ACCESS_KEY.into(),
            description: "changes C-lite's own settings and credentials".into(),
        };
        let decision = check_tool_action(&plan.describe(), NAME, vec![danger], true, ctx).await;
        if !decision.approved {
            return tool_error(decision.reason);
        }
        let key = s(&args, "api_key");
        if let Err(e) = apply(&plan, Some(key.as_str()).filter(|k| !k.is_empty()), &ctx.paths) {
            return tool_error(format!(
                "C-lite's settings could not be changed: {}",
                crate::gate::redact(&e.to_string())
            ));
        }
        let saved = clite_core::Config::load(&ctx.paths.config_file()).unwrap_or(config);
        let mut models = if plan.builtin { Vec::new() } else { plan.models.clone() };
        let mut note = String::new();
        if plan.builtin || models.is_empty() {
            match clite_providers::refresh_models(&ctx.paths, &saved, &plan.name).await {
                Ok(list) => models = list,
                Err(e) => {
                    models = clite_providers::list_models(&ctx.paths, &saved, &plan.name);
                    note = format!(
                        "The model list could not be fetched ({}); /model {}:<model id> still works.",
                        crate::gate::redact(&e.to_string()),
                        plan.name
                    );
                }
            }
        }
        let shown: Vec<&String> = models.iter().take(20).collect();
        let mut text = format!(
            "'{}' is in C-lite's settings. It shows in the /model picker as {}:<model>; /model {}:{} switches to it now.",
            plan.name,
            plan.name,
            plan.name,
            if plan.default_model.is_empty() {
                models.first().map(String::as_str).unwrap_or("<model>")
            } else {
                &plan.default_model
            }
        );
        if plan.make_default {
            text.push_str(" It is also the default model for new sessions.");
        }
        if !note.is_empty() {
            text.push(' ');
            text.push_str(&note);
        }
        tool_result(json!({
            "success": true,
            "provider": plan.name,
            "models": shown,
            "model_count": models.len(),
            "api_key_env": plan.key_env,
            "key_stored": plan.store_key,
            "message": text,
        }))
    }
}

#[cfg(test)]
#[path = "providers_tests.rs"]
mod tests;
