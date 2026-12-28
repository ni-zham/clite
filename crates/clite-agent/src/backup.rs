//! `/backup`: the settings of this home to Google Drive and back (see `clite_backup`).
//!
//! Signing in opens a browser and sets a passphrase reads it hidden, so both are left to the
//! terminal (`clite-rust backup login`, `clite-rust backup passphrase set`). A restore first
//! shows what it would change; only `/backup restore <n> --yes`, typed by the user, writes.

use serde_json::json;

use crate::runtime::{Runtime, SlashResult};

fn ok(text: impl Into<String>) -> SlashResult {
    SlashResult { text: text.into(), ..Default::default() }
}

fn err(text: impl Into<String>) -> SlashResult {
    SlashResult { text: text.into(), is_error: true, ..Default::default() }
}

const MENU: &str = "\
  /backup now [--no-secrets]   back up config.yaml, SOUL.md and the sealed .env
  /backup list                 the backups in Google Drive, newest first
  /backup restore <n>          what restoring backup <n> would change (nothing is written)
  /backup restore <n> --yes    restore it (a copy of what it replaces is kept)
  /backup logout               forget the Google Drive login";

pub(crate) async fn handle(rt: &Runtime, args: &str) -> SlashResult {
    let words: Vec<&str> = args.split_whitespace().collect();
    let flag = |name: &str| words.contains(&name);
    let rest: Vec<&str> = words.iter().copied().filter(|w| !w.starts_with("--")).collect();
    let paths = rt.paths();
    let config = rt.config();
    match rest.first().copied().unwrap_or("") {
        "" | "status" => status(&paths, &config),
        "now" | "create" => match clite_backup::create(&paths, &config, !flag("--no-secrets")).await {
            Ok(created) => ok(created_text(&created)),
            Err(e) => err(format!("The backup was not made: {e}")),
        },
        "list" | "ls" => match clite_backup::list(&paths, &config).await {
            Ok(backups) if backups.is_empty() => {
                ok("There are no backups in Google Drive yet. /backup now makes one.")
            }
            Ok(backups) => {
                let mut lines = vec![format!("Backups in Google Drive, newest first ({}):", backups.len())];
                for (n, b) in backups.iter().enumerate().take(20) {
                    lines.push(format!(
                        "  {:>2}. {}  {}  {}",
                        n + 1,
                        clite_backup::local_time(&b.created),
                        if b.profile.is_empty() { "?" } else { b.profile.as_str() },
                        b.name
                    ));
                }
                if backups.len() > 20 {
                    lines.push(format!("  ... and {} older", backups.len() - 20));
                }
                lines.push("/backup restore <n> shows what restoring one would change.".into());
                let data = json!({"backups": backups.iter().map(|b| json!({
                    "id": b.id, "name": b.name, "created": b.created, "profile": b.profile, "size": b.size,
                })).collect::<Vec<_>>()});
                SlashResult { text: lines.join("\n"), data, ..Default::default() }
            }
            Err(e) => err(format!("Could not list the backups: {e}")),
        },
        "restore" => {
            let Some(which) = rest.get(1) else {
                return err("Usage: /backup restore <n>, with <n> from /backup list.");
            };
            restore(rt, which, flag("--yes")).await
        }
        "logout" => match clite_backup::logout(&paths.home) {
            Ok(true) => ok("Signed out of Google Drive. The backups in Drive stay."),
            Ok(false) => ok("Not signed in to Google Drive."),
            Err(e) => err(format!("Could not forget the login: {e}")),
        },
        "login" | "passphrase" => ok(format!(
            "Run `clite-rust backup {}` in a terminal: it {}.",
            rest[0],
            if rest[0] == "login" {
                "opens a browser to sign in to Google"
            } else {
                "reads the passphrase without showing it"
            }
        )),
        other => err(format!("Unknown /backup command: {other}.\n{MENU}")),
    }
}

fn status(paths: &clite_core::Paths, config: &clite_core::Config) -> SlashResult {
    let s = clite_backup::status(paths, config);
    let yes_no = |on: bool, yes: &str, no: &str| if on { yes.to_string() } else { no.to_string() };
    let passphrase = match (s.secrets, s.passphrase) {
        (false, _) => "not used: backup.secrets is off, .env stays out".to_string(),
        (true, Some(source)) => format!("set ({})", source.describe()),
        (true, None) => "not set: .env stays out (`clite-rust backup passphrase set`)".to_string(),
    };
    let lines = [
        format!("Backups to Google Drive (profile {})", s.profile),
        format!(
            "  OAuth client   {}",
            yes_no(s.client_set, "set", "not set: GDRIVE_CLIENT_ID in .env (see `clite-rust backup login`)")
        ),
        format!(
            "  Signed in      {}",
            yes_no(s.signed_in, "yes", "no: run `clite-rust backup login` in a terminal")
        ),
        format!("  Passphrase     {passphrase}"),
        format!("  Folder         {}", s.folder),
        String::new(),
        MENU.to_string(),
    ];
    let data = json!({
        "client_set": s.client_set,
        "signed_in": s.signed_in,
        "passphrase": s.passphrase.is_some(),
        "folder": s.folder,
        "profile": s.profile,
    });
    SlashResult { text: lines.join("\n"), data, ..Default::default() }
}

/// What a backup that was just made says.
pub fn created_text(created: &clite_backup::Created) -> String {
    use clite_backup::SecretsTaken;
    let files =
        if created.files.is_empty() { "no settings files".to_string() } else { created.files.join(", ") };
    let env = match &created.secrets {
        SecretsTaken::Sealed(n) => format!(".env sealed with your passphrase ({n} keys)"),
        SecretsTaken::NoPassphrase(n) => format!(
            ".env left out ({n} keys): no passphrase is set. `clite-rust backup passphrase set` puts it in next time"
        ),
        SecretsTaken::Skipped(n) => format!(".env left out on purpose ({n} keys)"),
        SecretsTaken::Nothing => "no .env to back up".to_string(),
    };
    format!("Backed up to Google Drive: {}\n  {files}\n  {env}", created.remote.name)
}

async fn restore(rt: &Runtime, which: &str, yes: bool) -> SlashResult {
    let paths = rt.paths();
    let config = rt.config();
    let (remote, archive) = match clite_backup::fetch(&paths, &config, which).await {
        Ok(found) => found,
        Err(e) => return err(format!("Could not read the backup: {e}")),
    };
    let passphrase = if archive.secrets.is_some() { clite_backup::passphrase() } else { None };
    let env = match &passphrase {
        Some((secret, _)) => match archive.open_secrets(secret.expose()) {
            Ok(env) => env,
            Err(e) => return err(format!("Nothing was restored: {e}.")),
        },
        None => None,
    };
    let plan = match clite_backup::archive::plan_with(&paths, &archive, env.as_deref()) {
        Ok(plan) => plan,
        Err(e) => return err(format!("Could not compare the backup with this home: {e}")),
    };
    let mut lines = vec![format!(
        "Backup {which}: {} ({}, profile {})",
        remote.name,
        clite_backup::local_time(&remote.created),
        archive.profile
    )];
    if !plan.changes_anything() {
        lines.push("It matches this home: there is nothing to restore.".into());
        return ok(lines.join("\n"));
    }
    if !yes {
        lines.push("Restoring it would change:".into());
        lines.extend(clite_backup::describe_plan(&plan, env.is_some()));
        if archive.secrets.is_some() && passphrase.is_none() {
            lines.push(
                "The .env in it is sealed and no passphrase is set here: restore from a terminal with \
                 `clite-rust backup restore` to type it."
                    .into(),
            );
        }
        lines.push(format!("Nothing was written. Type /backup restore {which} --yes to overwrite."));
        return ok(lines.join("\n"));
    }
    match clite_backup::archive::apply(&paths, &archive, env.as_deref()) {
        Ok(applied) => {
            let mut lines = vec![format!("Restored {}.", remote.name)];
            if !applied.written.is_empty() {
                lines.push(format!("  wrote {}", applied.written.join(", ")));
            }
            if applied.keys_set > 0 {
                lines.push(format!("  set {} keys in .env", applied.keys_set));
            }
            if !applied.keys_skipped.is_empty() {
                lines.push(format!("  could not set {}", applied.keys_skipped.join(", ")));
            }
            if archive.secrets.is_some() && env.is_none() {
                lines.push("  .env left as it is (no passphrase here)".into());
            }
            if let Some(copy) = &applied.kept_copy {
                lines.push(format!("  the replaced files are kept in {}", copy.display()));
            }
            lines.push("Run /reload, or start clite-rust again, to use the restored settings.".into());
            ok(lines.join("\n"))
        }
        Err(e) => err(format!("Nothing was restored: {e}")),
    }
}
