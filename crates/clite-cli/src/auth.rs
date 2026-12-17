//! `clite-rust auth`: log in to, inspect and log out of OAuth model providers (port of
//! `clite/cli/subcommands/auth.py`). Tokens live in `<home>/auth.json`, owner-only.

use clite_core::{Config, Paths};
use clite_providers::oauth;

use crate::cli::AuthAction;

pub async fn command(paths: &Paths, config: &Config, action: Option<AuthAction>) -> anyhow::Result<i32> {
    match action.unwrap_or(AuthAction::Status { json: false }) {
        AuthAction::Login { provider, flow, no_browser } => {
            login(paths, config, &provider, flow, no_browser).await
        }
        AuthAction::Status { json } => {
            status(paths, json);
            Ok(0)
        }
        AuthAction::Logout { provider } => {
            let name = provider.trim();
            anyhow::ensure!(!name.is_empty(), "provider name is required");
            let name = clite_providers::get_profile(name, config)
                .map(|p| p.name)
                .unwrap_or_else(|| name.to_string());
            if oauth::delete_provider_tokens(&paths.home, &name)? {
                println!("Logged out from {name}.");
            } else {
                println!("Provider '{name}' was not logged in.");
            }
            Ok(0)
        }
    }
}

async fn login(
    paths: &Paths,
    config: &Config,
    provider: &str,
    flow: Option<String>,
    no_browser: bool,
) -> anyhow::Result<i32> {
    let name = provider.trim();
    anyhow::ensure!(!name.is_empty(), "provider name is required");
    let profile = clite_providers::get_profile(name, config)
        .ok_or_else(|| anyhow::anyhow!("Unknown provider '{name}'. `clite-rust providers` lists them."))?;
    let shown = profile.name.clone();
    let on_url = move |url: &str| {
        if no_browser {
            println!("Open this address to authorize clite-rust:\n  {url}\n");
        } else {
            println!("Opening a browser for authorization. If it does not open, visit:\n  {url}\n");
            open_browser(url);
        }
    };
    let on_prompt = move |uri: &str, code: &str, complete: &str| {
        println!("\nTo authenticate with {shown}:");
        println!("  1. Visit: {uri}");
        println!("  2. Enter code: {code}\n");
        if !complete.is_empty() {
            println!("Or open directly: {complete}\n");
        }
        if !no_browser {
            open_browser(if complete.is_empty() { uri } else { complete });
        }
    };
    let options =
        oauth::LoginOptions { on_auth_url: &on_url, on_device_prompt: &on_prompt, ..Default::default() };
    oauth::login(&paths.home, &profile, flow.as_deref(), &options)
        .await
        .map_err(|e| anyhow::anyhow!("Authentication failed: {e}"))?;
    println!("Successfully authenticated with {}!", profile.name);
    Ok(0)
}

fn status(paths: &Paths, json: bool) {
    let statuses = oauth::list_auth_statuses(&paths.home);
    if json {
        println!("{}", serde_json::to_string_pretty(&statuses).unwrap_or_else(|_| "{}".into()));
        return;
    }
    if statuses.is_empty() {
        println!("No OAuth providers authenticated.");
        println!("Use `clite-rust auth login <provider>` to log in.");
        return;
    }
    println!("Authenticated OAuth providers:");
    for (name, info) in statuses {
        let state = if info["expired"].as_bool() == Some(true) { "expired" } else { "logged in" };
        let refresh = if info["has_refresh_token"].as_bool() == Some(true) {
            "refresh token available"
        } else {
            "no refresh token"
        };
        println!("  {name}: {state} ({refresh})");
    }
}

pub(crate) fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}
