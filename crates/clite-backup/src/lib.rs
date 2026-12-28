//! Backups of clite-rust's settings to Google Drive: `clite-rust backup` on the command line,
//! `/backup` in the TUI and the other front-ends.
//!
//! * What goes in: `config.yaml` and `SOUL.md` of the active home as they are, and its `.env`
//!   sealed with the user's passphrase ([`sealed`]). Without a passphrase the `.env` stays out,
//!   and the backup says so. Sessions, memory, logs and OAuth logins never go in ([`archive`]).
//! * Where: a folder "C-lite backups" in the user's own Drive, one JSON file per backup.
//! * The login: Google OAuth with the user's own OAuth client (Google Cloud console, type
//!   "Desktop app", or "TVs and Limited Input devices" for `--device`), asking only for
//!   `drive.file`, so clite-rust sees nothing in Drive but what it made. Its tokens are kept
//!   like every other OAuth login, in `<home>/auth.json` (owner-only) under `google-drive`,
//!   and are masked in every transcript and log; never in config.yaml, `.env`, memory or a
//!   backup.
//! * The passphrase: from the process environment (`CLITE_BACKUP_PASSPHRASE`) or the OS
//!   keyring (`clite-rust backup passphrase set`); never in a file.
//! * A restore says what it would change and waits for the user to say yes; it keeps a copy of
//!   what it replaces. The approval gate treats `clite-rust backup restore` as an overwrite,
//!   asked about in auto mode too.

pub mod archive;
pub mod drive;
pub mod sealed;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::path::Path;

use clite_core::{Config, Paths};
use clite_providers::oauth::{self, LoginOptions, OAuthConfig};
use clite_providers::registry::Profile;
use clite_tools::environments::credentials::{self, Secret};

pub use archive::{Applied, Archive, Change, Plan, SecretsPlan, SecretsTaken};
pub use drive::{Drive, RemoteBackup};

/// Where the Drive login is kept in `auth.json`.
pub const TOKEN_NAME: &str = "google-drive";
/// Only the files clite-rust makes itself.
pub const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
pub const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DEVICE_URL: &str = "https://oauth2.googleapis.com/device/code";
/// The variables (environment or `.env`) of the user's OAuth client.
pub const CLIENT_ID_ENV: &str = "GDRIVE_CLIENT_ID";
pub const CLIENT_SECRET_ENV: &str = "GDRIVE_CLIENT_SECRET";
/// The passphrase, from the process environment only (never a `.env` file: that is what it
/// seals).
pub const PASSPHRASE_ENV: &str = "CLITE_BACKUP_PASSPHRASE";
/// The passphrase's entry in the OS keyring (service `clite-rust`).
pub const PASSPHRASE_ACCOUNT: &str = "backup:passphrase";
pub const MIN_PASSPHRASE_CHARS: usize = 10;

/// What to do when the OAuth client is missing.
pub const CLIENT_HELP: &str = "No Google OAuth client is set for backups. In the Google Cloud console: make a project, \
turn on the Google Drive API, set up the OAuth consent screen (add yourself as a test user), and create an OAuth \
client of type \"Desktop app\". Then put its id and secret in <home>/.env as GDRIVE_CLIENT_ID=... and \
GDRIVE_CLIENT_SECRET=..., and run `clite-rust backup login`.";

// ── settings ────────────────────────────────────────────────────────────────────────────

fn setting(config: &Config, key: &str, default: &str) -> String {
    let value = config.get_str(key);
    if value.trim().is_empty() { default.to_string() } else { value.trim().to_string() }
}

/// The folder name a new backup folder gets (`backup.gdrive.folder`).
pub fn folder_name(config: &Config) -> String {
    setting(config, "backup.gdrive.folder", drive::DEFAULT_FOLDER)
}

/// Whether `.env` goes into a backup (sealed) when a passphrase is set (`backup.secrets`).
pub fn includes_secrets(config: &Config) -> bool {
    config.get_bool("backup.secrets", true)
}

fn client_id(paths: &Paths, config: &Config) -> Option<String> {
    let id = config.get_str("backup.gdrive.client_id");
    let id = if id.trim().is_empty() { paths.secret(CLIENT_ID_ENV).unwrap_or_default() } else { id };
    let id = id.trim().to_string();
    (!id.is_empty()).then_some(id)
}

/// The OAuth "provider" of the Drive login. An error with [`CLIENT_HELP`] when no client is set.
pub fn drive_profile(paths: &Paths, config: &Config) -> anyhow::Result<Profile> {
    let client_id = client_id(paths, config).ok_or_else(|| anyhow::anyhow!(CLIENT_HELP))?;
    let oauth = OAuthConfig {
        flow: "pkce".into(),
        client_id,
        client_secret_env: setting(config, "backup.gdrive.client_secret_env", CLIENT_SECRET_ENV),
        authorize_url: setting(config, "backup.gdrive.authorize_url", AUTHORIZE_URL),
        token_url: setting(config, "backup.gdrive.token_url", TOKEN_URL),
        device_code_url: setting(config, "backup.gdrive.device_code_url", DEVICE_URL),
        scopes: vec![SCOPE.into()],
        redirect_path: "/callback".into(),
        // Without these Google gives no refresh token, and the login ends within the hour.
        extra_auth_params: vec![
            ("access_type".into(), "offline".into()),
            ("prompt".into(), "consent".into()),
        ],
        ..OAuthConfig::default()
    };
    Ok(Profile::oauth_only(TOKEN_NAME, "Google Drive", oauth))
}

fn drive_urls(config: &Config) -> (String, String) {
    (
        setting(config, "backup.gdrive.api_url", drive::API_URL),
        setting(config, "backup.gdrive.upload_url", drive::UPLOAD_URL),
    )
}

// ── the login ───────────────────────────────────────────────────────────────────────────

/// Sign in to Google Drive: `device` for the code-on-another-device flow, else a browser and a
/// listener on 127.0.0.1.
pub async fn login(
    paths: &Paths,
    config: &Config,
    device: bool,
    options: &LoginOptions<'_>,
) -> anyhow::Result<()> {
    let profile = drive_profile(paths, config)?;
    let flow = if device { "device_code" } else { "pkce" };
    let tokens = oauth::login(&paths.home, &profile, Some(flow), options)
        .await
        .map_err(|e| anyhow::anyhow!("The Google sign-in did not finish: {e}"))?;
    if tokens.get("refresh_token").and_then(|t| t.as_str()).is_none_or(str::is_empty) {
        tracing::warn!("Google gave no refresh token: the Drive login lasts until its token expires");
    }
    Ok(())
}

/// Whether a Drive login is stored.
pub fn signed_in(home: &Path) -> bool {
    oauth::provider_tokens(home, TOKEN_NAME).is_some()
}

/// Forget the Drive login. True when there was one.
pub fn logout(home: &Path) -> std::io::Result<bool> {
    oauth::delete_provider_tokens(home, TOKEN_NAME)
}

/// A usable Drive token, refreshed when it is about to expire.
pub async fn access_token(paths: &Paths, config: &Config) -> anyhow::Result<String> {
    let not_in =
        || anyhow::anyhow!("Not signed in to Google Drive. Run `clite-rust backup login` in a terminal.");
    let (token, needs_refresh) = oauth::stored_token(&paths.home, TOKEN_NAME).ok_or_else(not_in)?;
    if !needs_refresh {
        return Ok(token);
    }
    let profile = drive_profile(paths, config)?;
    oauth::refresh_token(&paths.home, &profile).await.map_err(|e| {
        let text =
            e.message.replace(&format!("clite-rust auth login {TOKEN_NAME}"), "clite-rust backup login");
        anyhow::anyhow!(text)
    })
}

// ── the passphrase ──────────────────────────────────────────────────────────────────────

/// Where the passphrase was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassphraseSource {
    Env,
    Keyring,
}

impl PassphraseSource {
    pub fn describe(self) -> &'static str {
        match self {
            PassphraseSource::Env => "from CLITE_BACKUP_PASSPHRASE",
            PassphraseSource::Keyring => "in the OS keyring",
        }
    }
}

/// The passphrase, if one is set: the environment first, then the OS keyring. A keyring that
/// cannot be reached counts as none (the reason is logged, never a value).
pub fn passphrase() -> Option<(Secret, PassphraseSource)> {
    if let Ok(value) = std::env::var(PASSPHRASE_ENV)
        && !value.is_empty()
    {
        return Some((Secret::new(value), PassphraseSource::Env));
    }
    match credentials::keyring_get(PASSPHRASE_ACCOUNT) {
        Ok(Some(secret)) if !secret.is_empty() => Some((secret, PassphraseSource::Keyring)),
        Ok(_) => None,
        Err(e) => {
            tracing::debug!("backup passphrase: {e}");
            None
        }
    }
}

/// Store the passphrase in the OS keyring.
pub fn save_passphrase(secret: &Secret) -> anyhow::Result<()> {
    anyhow::ensure!(
        secret.expose().chars().count() >= MIN_PASSPHRASE_CHARS,
        "use a passphrase of at least {MIN_PASSPHRASE_CHARS} characters"
    );
    credentials::keyring_set(PASSPHRASE_ACCOUNT, secret)
        .map_err(|e| anyhow::anyhow!("{e}. Export {PASSPHRASE_ENV} before starting clite-rust instead."))
}

/// Remove the passphrase from the OS keyring. True when it was there.
pub fn forget_passphrase() -> anyhow::Result<bool> {
    credentials::keyring_delete(PASSPHRASE_ACCOUNT).map_err(|e| anyhow::anyhow!("{e}"))
}

// ── what the front-ends call ────────────────────────────────────────────────────────────

/// What `/backup` shows without asking Drive anything.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub client_set: bool,
    pub signed_in: bool,
    pub passphrase: Option<PassphraseSource>,
    pub secrets: bool,
    pub folder: String,
    pub profile: String,
}

pub fn status(paths: &Paths, config: &Config) -> Status {
    Status {
        client_set: client_id(paths, config).is_some(),
        signed_in: signed_in(&paths.home),
        passphrase: passphrase().map(|(_, source)| source),
        secrets: includes_secrets(config),
        folder: folder_name(config),
        profile: archive::profile_name(paths),
    }
}

/// A backup that was just made.
#[derive(Debug, Clone, PartialEq)]
pub struct Created {
    pub remote: RemoteBackup,
    pub files: Vec<String>,
    pub secrets: SecretsTaken,
}

async fn drive(paths: &Paths, config: &Config) -> anyhow::Result<Drive> {
    let token = access_token(paths, config).await?;
    let (api, upload) = drive_urls(config);
    Drive::new(&api, &upload, token)
}

/// Back up the active home to Drive now. `include_secrets` false leaves `.env` out whatever
/// the settings say.
pub async fn create(paths: &Paths, config: &Config, include_secrets: bool) -> anyhow::Result<Created> {
    create_with(paths, config, include_secrets, sealed::DEFAULT_ITERATIONS).await
}

/// [`create`] with the number of key rounds (tests use few).
pub async fn create_with(
    paths: &Paths,
    config: &Config,
    include_secrets: bool,
    iterations: u32,
) -> anyhow::Result<Created> {
    // Signed in first: a backup that cannot be uploaded needs no passphrase.
    let drive = drive(paths, config).await?;
    let include = include_secrets && includes_secrets(config);
    let secret = if include { passphrase() } else { None };
    let (archive, secrets) =
        archive::collect(paths, include, secret.as_ref().map(|(s, _)| s.expose()), iterations)?;
    anyhow::ensure!(
        !archive.files.is_empty() || archive.secrets.is_some(),
        "There is nothing to back up yet: no config.yaml, SOUL.md or .env in {}.",
        paths.home.display()
    );
    let bytes = archive.to_bytes()?;
    let folder = drive.folder(&folder_name(config), true).await?.unwrap_or_default();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    // The short tag keeps two backups made within one second apart.
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..4];
    let name = format!("clite-{}-{stamp}-{tag}.json", archive.profile);
    let remote = drive.upload(&folder, &name, &archive.profile, &bytes).await?;
    Ok(Created { remote, files: archive.files.keys().cloned().collect(), secrets })
}

/// The backups in Drive, newest first.
pub async fn list(paths: &Paths, config: &Config) -> anyhow::Result<Vec<RemoteBackup>> {
    let drive = drive(paths, config).await?;
    match drive.folder(&folder_name(config), false).await? {
        Some(folder) => drive.list(&folder).await,
        None => Ok(Vec::new()),
    }
}

/// One backup, by its number in [`list`] (1 is the newest), its file id or its file name.
pub async fn fetch(paths: &Paths, config: &Config, which: &str) -> anyhow::Result<(RemoteBackup, Archive)> {
    let which = which.trim();
    anyhow::ensure!(!which.is_empty(), "Say which backup: its number in `/backup list`, or its name.");
    let drive = drive(paths, config).await?;
    let Some(folder) = drive.folder(&folder_name(config), false).await? else {
        anyhow::bail!("There are no backups in Google Drive yet.");
    };
    let backups = drive.list(&folder).await?;
    let found = match which.parse::<usize>() {
        Ok(n) if n >= 1 => backups.get(n - 1).cloned(),
        _ => backups.iter().find(|b| b.id == which || b.name == which).cloned(),
    };
    let Some(remote) = found else {
        anyhow::bail!("No backup {which:?}: `/backup list` shows the {} there are.", backups.len());
    };
    let archive = Archive::from_bytes(&drive.download(&remote.id).await?)?;
    Ok((remote, archive))
}

/// `2026-12-28T02:03:01.000Z` as local time, `2026-12-28 09:03`.
pub fn local_time(rfc3339: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| rfc3339.to_string())
}

/// The plan of a restore in a few lines, for both front-ends.
pub fn describe_plan(plan: &Plan, have_passphrase: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, change) in &plan.files {
        let what = match change {
            Change::New => "new (not there yet)",
            Change::Same => "unchanged",
            Change::Replace => "replaced (a copy of the current one is kept)",
        };
        lines.push(format!("  {name:<12} {what}"));
    }
    match &plan.secrets {
        None => lines.push(format!("  {:<12} not in this backup (left as it is)", archive::ENV_FILE)),
        Some(_) if !have_passphrase => {
            lines.push(format!("  {:<12} sealed; left as it is without the passphrase", archive::ENV_FILE))
        }
        Some(s) => {
            let mut what = format!("{} keys set from the backup", s.replace.len() + s.add.len());
            if !s.add.is_empty() {
                what.push_str(&format!(" ({} new)", s.add.len()));
            }
            if s.kept > 0 {
                what.push_str(&format!("; {} keys only here stay", s.kept));
            }
            lines.push(format!("  {:<12} {what}", archive::ENV_FILE));
        }
    }
    lines
}

#[cfg(test)]
mod tests;
