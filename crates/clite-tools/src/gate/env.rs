//! The environment of a command the agent runs (port of `environments/local.build_child_env`
//! and `core/env.secret_names`).
//!
//! Known credentials (every name a `.env` defines, and every provider and platform key even
//! when it was exported in the shell) are removed unless the user listed them in
//! `terminal.env_passthrough`: an API key has no business in a build script's environment, and
//! one `env` call would otherwise put every credential into the transcript. An entry whose value
//! is a registered credential value goes too, whatever its name.

use std::collections::HashSet;

use clite_core::ToolContext;

use super::redact::{credential_values, register_env_entries, secret_names};

/// Every provider and platform key C-lite knows of.
pub const KNOWN_SECRET_NAMES: &[&str] = &[
    "AIRTABLE_API_KEY",
    "ANTHROPIC_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "CLITE_MCP_TOKEN",
    "CLITE_SESSION_TOKEN",
    "CLITE_TELEGRAM_WEBHOOK_SECRET",
    "CUSTOM_API_KEY",
    "DASHSCOPE_API_KEY",
    "DEEPSEEK_API_KEY",
    "DISCORD_BOT_TOKEN",
    "EMAIL_IMAP_PASSWORD",
    "EMAIL_SMTP_PASSWORD",
    "FIREWORKS_API_KEY",
    "GEMINI_API_KEY",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GOOGLE_API_KEY",
    "GOOGLE_WORKSPACE_CLI_TOKEN",
    "GROQ_API_KEY",
    "MATRIX_ACCESS_TOKEN",
    "MISTRAL_API_KEY",
    "MOONSHOT_API_KEY",
    "NVIDIA_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "SLACK_APP_TOKEN",
    "SLACK_BOT_TOKEN",
    "TAVILY_API_KEY",
    "TELEGRAM_BOT_TOKEN",
    "TOGETHER_API_KEY",
    "WHATSAPP_ACCESS_TOKEN",
    "WHATSAPP_APP_SECRET",
    "WHATSAPP_VERIFY_TOKEN",
    "XAI_API_KEY",
    "ZAI_API_KEY",
];

pub fn known_secret_names() -> &'static [&'static str] {
    KNOWN_SECRET_NAMES
}

/// `NAME_2` .. `NAME_9` for every name (the variants a credential pool reads).
pub fn numbered_names(names: &HashSet<String>) -> Vec<String> {
    names.iter().flat_map(|n| (2..10).map(move |i| format!("{n}_{i}"))).collect()
}

/// `vars` without the credentials: names in `secrets` and values in `values`.
pub fn scrub(
    vars: impl IntoIterator<Item = (String, String)>,
    secrets: &HashSet<String>,
    values: &HashSet<String>,
) -> Vec<(String, String)> {
    vars.into_iter().filter(|(k, v)| !secrets.contains(k) && !values.contains(v)).collect()
}

/// The parent environment minus every credential, plus the names in
/// `terminal.env_passthrough`.
pub fn scrubbed_env(ctx: &ToolContext) -> Vec<(String, String)> {
    let entries = ctx.paths.load_secrets();
    register_env_entries(&entries);
    let allowed: HashSet<String> = ctx.config.get_list("terminal.env_passthrough").into_iter().collect();
    let mut secrets = secret_names();
    secrets.extend(entries.iter().map(|(k, _)| k.clone()));
    let names_now: HashSet<String> = secrets.clone();
    secrets.extend(numbered_names(&names_now));
    secrets.retain(|n| !allowed.contains(n));
    let mut values = credential_values();
    // A passed-through credential keeps its value too.
    for name in &allowed {
        if let Ok(v) = std::env::var(name) {
            values.remove(&v);
        }
    }
    scrub(
        std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        &secrets,
        &values,
    )
}
