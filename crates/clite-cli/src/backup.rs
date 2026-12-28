//! `clite-rust backup`: the settings of this home to Google Drive and back (`clite_backup`).

use std::io::{BufRead, IsTerminal, Write};

use clite_core::{Config, Paths};
use clite_providers::oauth::LoginOptions;
use clite_tools::environments::credentials::{self, Secret};

use crate::cli::{BackupAction, PassphraseAction};

pub async fn command(paths: &Paths, config: &Config, action: Option<BackupAction>) -> anyhow::Result<i32> {
    match action.unwrap_or(BackupAction::Status) {
        BackupAction::Status => {
            status(paths, config);
            Ok(0)
        }
        BackupAction::Login { device, no_browser } => login(paths, config, device, no_browser).await,
        BackupAction::Logout => {
            if clite_backup::logout(&paths.home)? {
                println!("Signed out of Google Drive. The backups in Drive stay.");
            } else {
                println!("Not signed in to Google Drive.");
            }
            Ok(0)
        }
        BackupAction::Now { no_secrets } => {
            let created = clite_backup::create(paths, config, !no_secrets).await?;
            println!("{}", clite_agent::backup::created_text(&created));
            Ok(0)
        }
        BackupAction::List { json } => {
            let backups = clite_backup::list(paths, config).await?;
            if json {
                let list: Vec<serde_json::Value> = backups
                    .iter()
                    .map(|b| {
                        serde_json::json!({"id": b.id, "name": b.name, "created": b.created,
                                           "profile": b.profile, "size": b.size})
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if backups.is_empty() {
                println!("There are no backups in Google Drive yet. `clite-rust backup now` makes one.");
            } else {
                for (n, b) in backups.iter().enumerate() {
                    let profile = if b.profile.is_empty() { "?" } else { b.profile.as_str() };
                    println!(
                        "{:>3}. {}  {:<10} {}",
                        n + 1,
                        clite_backup::local_time(&b.created),
                        profile,
                        b.name
                    );
                }
            }
            Ok(0)
        }
        BackupAction::Restore { which, yes } => restore(paths, config, &which, yes).await,
        BackupAction::Passphrase { action: PassphraseAction::Set } => {
            let first = credentials::prompt_hidden("New backup passphrase: ")?;
            let second = credentials::prompt_hidden("The same again: ")?;
            anyhow::ensure!(first == second, "the two passphrases differ; nothing was saved");
            clite_backup::save_passphrase(&first)?;
            println!(
                "Saved in the OS keyring. Backups now carry .env sealed with it. Keep the passphrase \
                 somewhere safe as well: a backup's .env cannot be opened without it."
            );
            Ok(0)
        }
        BackupAction::Passphrase { action: PassphraseAction::Clear } => {
            if clite_backup::forget_passphrase()? {
                println!("Removed from the OS keyring. Backups now leave .env out.");
            } else {
                println!("No passphrase was in the OS keyring.");
            }
            Ok(0)
        }
    }
}

fn status(paths: &Paths, config: &Config) {
    let s = clite_backup::status(paths, config);
    println!("Backups to Google Drive (profile {})", s.profile);
    println!("  OAuth client   {}", if s.client_set { "set" } else { "not set (see below)" });
    println!("  Signed in      {}", if s.signed_in { "yes" } else { "no: `clite-rust backup login`" });
    let passphrase = match (s.secrets, s.passphrase) {
        (false, _) => "not used: backup.secrets is off, .env stays out".to_string(),
        (true, Some(source)) => format!("set ({})", source.describe()),
        (true, None) => "not set: .env stays out (`clite-rust backup passphrase set`)".to_string(),
    };
    println!("  Passphrase     {passphrase}");
    println!("  Folder         {}", s.folder);
    if !s.client_set {
        println!("\n{}", clite_backup::CLIENT_HELP);
    }
}

async fn login(paths: &Paths, config: &Config, device: bool, no_browser: bool) -> anyhow::Result<i32> {
    let on_url = move |url: &str| {
        if no_browser {
            println!("Open this address to let clite-rust keep backups in your Google Drive:\n  {url}\n");
        } else {
            println!("Opening a browser to sign in to Google. If it does not open, visit:\n  {url}\n");
            crate::auth::open_browser(url);
        }
    };
    let on_prompt = move |uri: &str, code: &str, _complete: &str| {
        println!("\nTo let clite-rust keep backups in your Google Drive:");
        println!("  1. Visit: {uri}");
        println!("  2. Enter code: {code}\n");
        if !no_browser {
            crate::auth::open_browser(uri);
        }
    };
    let options = LoginOptions { on_auth_url: &on_url, on_device_prompt: &on_prompt, ..Default::default() };
    clite_backup::login(paths, config, device, &options).await?;
    println!("Signed in to Google Drive. clite-rust can see only the files it makes there.");
    if clite_backup::passphrase().is_none() && clite_backup::includes_secrets(config) {
        println!("No backup passphrase is set yet, so .env stays out: `clite-rust backup passphrase set`.");
    }
    Ok(0)
}

fn ask_yes(question: &str) -> anyhow::Result<bool> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "yes" | "y"))
}

async fn restore(paths: &Paths, config: &Config, which: &str, yes: bool) -> anyhow::Result<i32> {
    let (remote, archive) = clite_backup::fetch(paths, config, which).await?;
    println!(
        "Backup {which}: {} ({}, profile {})",
        remote.name,
        clite_backup::local_time(&remote.created),
        archive.profile
    );
    let terminal = std::io::stdin().is_terminal();
    // The passphrase: the stored one, else typed here; none leaves .env as it is.
    let mut passphrase: Option<Secret> = None;
    if archive.secrets.is_some() {
        passphrase = clite_backup::passphrase().map(|(s, _)| s);
        if passphrase.is_none() && terminal {
            let typed =
                credentials::prompt_hidden("Passphrase of the backup's .env (empty: leave .env as it is): ")?;
            passphrase = (!typed.is_empty()).then_some(typed);
        }
    }
    let env = match &passphrase {
        Some(secret) => Some(archive.open_secrets(secret.expose())?.unwrap_or_default()),
        None => None,
    };
    let plan = clite_backup::archive::plan_with(paths, &archive, env.as_deref())?;
    if !plan.changes_anything() {
        println!("It matches this home: there is nothing to restore.");
        return Ok(0);
    }
    println!("Restoring it would change:");
    for line in clite_backup::describe_plan(&plan, env.is_some()) {
        println!("{line}");
    }
    if !yes {
        anyhow::ensure!(
            terminal,
            "Nothing was written. Run it in a terminal to answer, or add --yes to overwrite."
        );
        if !ask_yes("Overwrite these settings? Type yes to go ahead:")? {
            println!("Nothing was written.");
            return Ok(1);
        }
    }
    let applied = clite_backup::archive::apply(paths, &archive, env.as_deref())?;
    println!("Restored {}.", remote.name);
    if !applied.written.is_empty() {
        println!("  wrote {}", applied.written.join(", "));
    }
    if applied.keys_set > 0 {
        println!("  set {} keys in .env", applied.keys_set);
    }
    if !applied.keys_skipped.is_empty() {
        println!("  could not set {}", applied.keys_skipped.join(", "));
    }
    if let Some(copy) = &applied.kept_copy {
        println!("  the replaced files are kept in {}", copy.display());
    }
    Ok(0)
}
