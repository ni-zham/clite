//! What one backup holds, and how it is put back.
//!
//! A backup is one JSON file: the settings files of the active home as text (`config.yaml`,
//! `SOUL.md`), and its `.env` sealed with the user's passphrase ([`crate::sealed`]). Sessions,
//! memory, logs and OAuth logins (`auth.json`, `mcp-auth.json`) stay out: a login belongs to one
//! machine, and the others are not settings.
//!
//! A restore never starts by writing. [`plan`] says what would change; [`apply`] first keeps
//! a copy of every file it is about to replace in `<home>/backups/pre-restore-<time>/`, then
//! writes `config.yaml` and `SOUL.md` as they are in the backup, and sets the backup's keys in
//! `.env`. Keys that are only in the local `.env` stay.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clite_core::Paths;
use serde::{Deserialize, Serialize};

use crate::sealed::{self, Sealed};

pub const FORMAT: &str = "clite-backup";
pub const VERSION: u32 = 1;
/// The settings files a backup carries, as they are named in the home.
pub const FILES: &[&str] = &["config.yaml", "SOUL.md"];
pub const ENV_FILE: &str = ".env";
/// The largest backup that is read back (the settings are a few kilobytes).
pub const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Archive {
    pub format: String,
    pub version: u32,
    /// RFC 3339, UTC.
    pub created_at: String,
    pub clite_version: String,
    /// The profile it was made from ("default" for the root home).
    pub profile: String,
    /// Settings files by name, as text.
    pub files: BTreeMap<String, String>,
    /// The `.env`, sealed; None when it was left out.
    #[serde(default)]
    pub secrets: Option<Sealed>,
}

/// The profile a home belongs to: the name under `profiles/`, else "default".
pub fn profile_name(paths: &Paths) -> String {
    let home = &paths.home;
    match home.parent().and_then(|p| p.file_name()) {
        Some(parent) if parent == "profiles" => {
            home.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "default".into())
        }
        _ => "default".into(),
    }
}

fn read_text(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("{} is not UTF-8 text", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("{}: {e}", path.display())),
    }
}

/// The names of the variables in a `.env` text, in order, each once.
pub fn env_keys(text: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for (key, _) in clite_core::paths::parse_env(text) {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// What happened to the `.env` when a backup was made.
#[derive(Debug, Clone, PartialEq)]
pub enum SecretsTaken {
    /// Sealed with the passphrase: this many keys.
    Sealed(usize),
    /// Left out: no passphrase was set. This many keys stayed behind.
    NoPassphrase(usize),
    /// Left out on purpose (`--no-secrets`, `backup.secrets: false`).
    Skipped(usize),
    /// There is no `.env`, or it holds no key.
    Nothing,
}

/// Make the backup of `paths`' home. The `.env` goes in, sealed, only when `include_secrets`
/// and a `passphrase` is given.
pub fn collect(
    paths: &Paths,
    include_secrets: bool,
    passphrase: Option<&str>,
    iterations: u32,
) -> anyhow::Result<(Archive, SecretsTaken)> {
    let mut files = BTreeMap::new();
    for name in FILES {
        if let Some(text) = read_text(&paths.home.join(name))? {
            files.insert((*name).to_string(), text);
        }
    }
    let env = read_text(&paths.env_file())?.unwrap_or_default();
    let keys = env_keys(&env);
    let (secrets, taken) = match (keys.is_empty(), include_secrets, passphrase) {
        (true, _, _) => (None, SecretsTaken::Nothing),
        (false, false, _) => (None, SecretsTaken::Skipped(keys.len())),
        (false, true, None) => (None, SecretsTaken::NoPassphrase(keys.len())),
        (false, true, Some(passphrase)) => {
            let count = keys.len();
            (Some(sealed::seal(env.as_bytes(), passphrase, iterations, keys)?), SecretsTaken::Sealed(count))
        }
    };
    let archive = Archive {
        format: FORMAT.into(),
        version: VERSION,
        created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        clite_version: clite_core::VERSION.to_string(),
        profile: profile_name(paths),
        files,
        secrets,
    };
    Ok((archive, taken))
}

impl Archive {
    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(self)?)
    }

    /// Read a backup back; anything that is not one of this format and version is refused.
    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Archive> {
        anyhow::ensure!(bytes.len() <= MAX_BYTES, "the backup is larger than {MAX_BYTES} bytes");
        let archive: Archive =
            serde_json::from_slice(bytes).map_err(|e| anyhow::anyhow!("not a clite-rust backup: {e}"))?;
        anyhow::ensure!(archive.format == FORMAT, "not a clite-rust backup");
        anyhow::ensure!(
            archive.version == VERSION,
            "the backup is of version {}; this clite-rust reads version {VERSION}",
            archive.version
        );
        for name in archive.files.keys() {
            anyhow::ensure!(FILES.contains(&name.as_str()), "the backup holds an unexpected file: {name:?}");
        }
        Ok(archive)
    }

    /// The `.env` text inside, when `passphrase` opens it.
    pub fn open_secrets(&self, passphrase: &str) -> anyhow::Result<Option<String>> {
        let Some(sealed) = &self.secrets else { return Ok(None) };
        let plain = sealed::open(sealed, passphrase)?;
        String::from_utf8(plain).map(Some).map_err(|_| anyhow::anyhow!("the sealed .env is not text"))
    }
}

/// What a restore would do to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Not there yet: it would be made.
    New,
    /// The same as in the backup: left alone.
    Same,
    /// Different: it would be replaced (a copy is kept first).
    Replace,
}

/// What a restore would do to `.env`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SecretsPlan {
    /// Keys of the backup that are in `.env` already (their value set from the backup).
    pub replace: Vec<String>,
    /// Keys of the backup that are not in `.env` yet.
    pub add: Vec<String>,
    /// How many keys are only in the local `.env`: they stay.
    pub kept: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub files: Vec<(String, Change)>,
    /// None when the backup has no sealed `.env`.
    pub secrets: Option<SecretsPlan>,
}

impl Plan {
    /// Whether the restore would change anything at all (keys are counted as changes: without
    /// the passphrase their values cannot be compared).
    pub fn changes_anything(&self) -> bool {
        self.files.iter().any(|(_, c)| *c != Change::Same)
            || self.secrets.as_ref().is_some_and(|s| !s.replace.is_empty() || !s.add.is_empty())
    }
}

/// What restoring `archive` into `paths`' home would change. Nothing is written. Without the
/// opened `.env` its keys are compared by name only; see [`plan_with`].
pub fn plan(paths: &Paths, archive: &Archive) -> anyhow::Result<Plan> {
    plan_with(paths, archive, None)
}

/// [`plan`], with `env_text` the opened `.env` of the backup: keys whose value is the same here
/// are left out of the plan.
pub fn plan_with(paths: &Paths, archive: &Archive, env_text: Option<&str>) -> anyhow::Result<Plan> {
    let mut files = Vec::new();
    for (name, text) in &archive.files {
        let change = match read_text(&paths.home.join(name))? {
            None => Change::New,
            Some(current) if &current == text => Change::Same,
            Some(_) => Change::Replace,
        };
        files.push((name.clone(), change));
    }
    let secrets = match &archive.secrets {
        None => None,
        Some(sealed) => {
            let local_text = read_text(&paths.env_file())?.unwrap_or_default();
            let local = env_keys(&local_text);
            let opened = env_text.map(clite_core::paths::parse_env);
            let current = clite_core::paths::parse_env(&local_text);
            let same = |key: &String| {
                let value = |pairs: &[(String, String)]| {
                    pairs.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.clone())
                };
                opened.as_ref().is_some_and(|o| value(o).is_some() && value(o) == value(&current))
            };
            let (replace, add): (Vec<String>, Vec<String>) =
                sealed.keys.iter().filter(|k| !same(k)).cloned().partition(|k| local.contains(k));
            let kept = local.iter().filter(|k| !sealed.keys.contains(k)).count();
            Some(SecretsPlan { replace, add, kept })
        }
    };
    Ok(Plan { files, secrets })
}

/// What [`apply`] did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Applied {
    /// Where the files it replaced were copied first; None when it replaced nothing.
    pub kept_copy: Option<PathBuf>,
    /// The files it wrote.
    pub written: Vec<String>,
    /// How many keys of `.env` it set.
    pub keys_set: usize,
    /// Keys it could not set (a name `.env` does not take, a value of more than one line).
    pub keys_skipped: Vec<String>,
}

/// Put `archive` back into `paths`' home. `env_text` is the opened `.env` of the backup (see
/// [`Archive::open_secrets`]); None leaves `.env` as it is. The caller asks the user first:
/// this overwrites.
pub fn apply(paths: &Paths, archive: &Archive, env_text: Option<&str>) -> anyhow::Result<Applied> {
    // Refuse a config.yaml that would not load before anything is touched.
    if let Some(config) = archive.files.get("config.yaml") {
        let value: serde_yaml::Value = match config.trim() {
            "" => serde_yaml::Value::Null,
            _ => serde_yaml::from_str(config)
                .map_err(|e| anyhow::anyhow!("the backup's config.yaml does not read as YAML: {e}"))?,
        };
        anyhow::ensure!(
            matches!(value, serde_yaml::Value::Null | serde_yaml::Value::Mapping(_)),
            "the backup's config.yaml holds no settings"
        );
    }
    let plan = plan_with(paths, archive, env_text)?;
    let env_values: Vec<(String, String)> = env_text.map(clite_core::paths::parse_env).unwrap_or_default();
    let current_env = clite_core::paths::parse_env(&read_text(&paths.env_file())?.unwrap_or_default());
    let env_changes: Vec<&(String, String)> =
        env_values.iter().filter(|(k, v)| current_env.iter().all(|(ck, cv)| ck != k || cv != v)).collect();

    // A copy of everything about to change, first.
    let mut to_keep: Vec<&str> =
        plan.files.iter().filter(|(_, c)| *c == Change::Replace).map(|(name, _)| name.as_str()).collect();
    if !env_changes.is_empty() && paths.env_file().exists() {
        to_keep.push(ENV_FILE);
    }
    let mut applied = Applied::default();
    if !to_keep.is_empty() {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let dir = unique_dir(&paths.home.join("backups"), &format!("pre-restore-{stamp}"))?;
        for name in &to_keep {
            let bytes = std::fs::read(paths.home.join(name))?;
            clite_core::io::atomic_write_private(&dir.join(name), &bytes)?;
        }
        applied.kept_copy = Some(dir);
    }

    for (name, change) in &plan.files {
        if *change == Change::Same {
            continue;
        }
        let text = &archive.files[name];
        let path = paths.home.join(name);
        if name == "config.yaml" {
            clite_core::config::replace_user_settings_text(&path, text)?;
        } else {
            clite_core::io::atomic_write_private(&path, text.as_bytes())?;
        }
        applied.written.push(name.clone());
    }
    for (key, value) in env_changes {
        match clite_core::secrets::save_secret(paths, key, value) {
            Ok(()) => {
                clite_core::credentials::register(value);
                applied.keys_set += 1;
            }
            Err(_) => applied.keys_skipped.push(key.clone()),
        }
    }
    Ok(applied)
}

/// `<parent>/<name>`, made owner-only; `<name>-2`, `-3`, ... when it is taken.
fn unique_dir(parent: &Path, name: &str) -> anyhow::Result<PathBuf> {
    clite_core::io::private_dir(parent)?;
    for n in 1..1000 {
        let dir = if n == 1 { parent.join(name) } else { parent.join(format!("{name}-{n}")) };
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                clite_core::io::private_dir(&dir)?;
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow::anyhow!("{}: {e}", dir.display())),
        }
    }
    anyhow::bail!("no free name for a copy under {}", parent.display())
}
