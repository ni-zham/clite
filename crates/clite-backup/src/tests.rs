//! Backups made and put back in temporary homes, and the Drive calls against a fake Drive.

use std::sync::{Arc, OnceLock};

use clite_core::{Config, Paths};
use clite_tools::environments::credentials::{MemoryKeyring, Secret, set_keyring_backend};
use serde_json::json;

use super::*;

const ROUNDS: u32 = 1_000;

/// One keyring for the test binary, and one test at a time where the passphrase matters.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn memory_keyring() {
    static KEYRING: OnceLock<()> = OnceLock::new();
    KEYRING.get_or_init(|| set_keyring_backend(Arc::new(MemoryKeyring::new())));
}

fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    memory_keyring();
    SERIAL.blocking_lock()
}

async fn serial_async() -> tokio::sync::MutexGuard<'static, ()> {
    memory_keyring();
    SERIAL.lock().await
}

fn home(files: &[(&str, &str)]) -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("home"));
    paths.ensure().unwrap();
    for (name, text) in files {
        std::fs::write(paths.home.join(name), text).unwrap();
    }
    (dir, paths)
}

fn read(paths: &Paths, name: &str) -> String {
    std::fs::read_to_string(paths.home.join(name)).unwrap()
}

const CONFIG: &str = "# mine\nmodel:\n  provider: deepseek\n  default: deepseek-chat\n";
const SOUL: &str = "You are a careful assistant.\n";
const ENV: &str = "DEEPSEEK_API_KEY=sk-deep-1234567890\nTAVILY_API_KEY=tvly-abcdefghij\n";

#[test]
fn a_backup_puts_back_what_it_took_and_keeps_a_copy_of_what_it_replaced() {
    let (_a, source) = home(&[("config.yaml", CONFIG), ("SOUL.md", SOUL), (".env", ENV)]);
    let (archive, taken) = archive::collect(&source, true, Some("a long passphrase"), ROUNDS).unwrap();
    assert_eq!(taken, SecretsTaken::Sealed(2));
    let bytes = archive.to_bytes().unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(text.contains("deepseek-chat") && !text.contains("sk-deep") && !text.contains("tvly-"), "{text}");
    let archive = Archive::from_bytes(&bytes).unwrap();

    let (_b, target) = home(&[
        ("config.yaml", "model:\n  provider: openai\n"),
        (".env", "DEEPSEEK_API_KEY=old-key-value\nONLY_HERE=keep-this-value\n"),
    ]);
    let plan = archive::plan(&target, &archive).unwrap();
    assert_eq!(
        plan.files,
        vec![("SOUL.md".to_string(), Change::New), ("config.yaml".to_string(), Change::Replace)]
    );
    let secrets = plan.secrets.clone().unwrap();
    assert_eq!(
        (secrets.replace, secrets.add, secrets.kept),
        (vec!["DEEPSEEK_API_KEY".into()], vec!["TAVILY_API_KEY".into()], 1)
    );
    assert!(plan.changes_anything());
    let lines = describe_plan(&plan, true).join("\n");
    assert!(lines.contains("2 keys set from the backup (1 new); 1 keys only here stay"), "{lines}");

    assert!(archive.open_secrets("the wrong passphrase").is_err());
    let env = archive.open_secrets("a long passphrase").unwrap();
    let applied = archive::apply(&target, &archive, env.as_deref()).unwrap();
    assert_eq!(read(&target, "config.yaml"), CONFIG, "written as it was, comments too");
    assert_eq!(read(&target, "SOUL.md"), SOUL);
    let restored = target.load_secrets();
    let value = |k: &str| restored.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    assert_eq!(value("DEEPSEEK_API_KEY").as_deref(), Some("sk-deep-1234567890"));
    assert_eq!(value("TAVILY_API_KEY").as_deref(), Some("tvly-abcdefghij"));
    assert_eq!(value("ONLY_HERE").as_deref(), Some("keep-this-value"));
    assert_eq!(applied.keys_set, 2);
    let copy = applied.kept_copy.unwrap();
    assert!(copy.starts_with(target.home.join("backups")));
    assert_eq!(std::fs::read_to_string(copy.join("config.yaml")).unwrap(), "model:\n  provider: openai\n");
    assert!(std::fs::read_to_string(copy.join(".env")).unwrap().contains("old-key-value"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&copy), 0o700);
        assert_eq!(mode(&copy.join(".env")), 0o600);
    }

    // Once restored, the same backup changes nothing more.
    let again = archive::plan(&target, &archive).unwrap();
    assert!(again.files.iter().all(|(_, c)| *c == Change::Same));
    let second = archive::apply(&target, &archive, env.as_deref()).unwrap();
    assert_eq!((second.kept_copy, second.keys_set), (None, 0));
}

#[test]
fn without_a_passphrase_the_env_stays_out() {
    let (_a, source) = home(&[("config.yaml", CONFIG), (".env", ENV)]);
    let (archive, taken) = archive::collect(&source, true, None, ROUNDS).unwrap();
    assert_eq!((taken, archive.secrets.is_none()), (SecretsTaken::NoPassphrase(2), true));
    let (archive, taken) = archive::collect(&source, false, Some("a long passphrase"), ROUNDS).unwrap();
    assert_eq!((taken, archive.secrets.is_none()), (SecretsTaken::Skipped(2), true));
    let (_b, empty) = home(&[("config.yaml", CONFIG)]);
    assert_eq!(archive::collect(&empty, true, None, ROUNDS).unwrap().1, SecretsTaken::Nothing);
    // Restoring it leaves the local .env alone.
    let (_c, target) = home(&[(".env", "A_KEY=stays-as-it-is\n")]);
    let plan = archive::plan(&target, &archive).unwrap();
    assert!(plan.secrets.is_none());
    assert!(describe_plan(&plan, false).join("\n").contains("not in this backup"));
    archive::apply(&target, &archive, None).unwrap();
    assert_eq!(read(&target, ".env"), "A_KEY=stays-as-it-is\n");
}

#[test]
fn what_is_not_a_backup_is_refused_and_a_broken_config_writes_nothing() {
    assert!(Archive::from_bytes(b"{\"format\": \"other\"}").is_err());
    let (_a, source) = home(&[("config.yaml", CONFIG)]);
    let (mut archive, _) = archive::collect(&source, true, None, ROUNDS).unwrap();
    let mut odd = archive.clone();
    odd.files.insert("../../.bashrc".into(), "rm -rf ~".into());
    let refused = Archive::from_bytes(&odd.to_bytes().unwrap()).unwrap_err().to_string();
    assert!(refused.contains("unexpected file"), "{refused}");
    let mut later = archive.clone();
    later.version = 99;
    assert!(Archive::from_bytes(&later.to_bytes().unwrap()).unwrap_err().to_string().contains("version 99"));

    archive.files.insert("config.yaml".into(), "model: [unclosed\n".into());
    let (_b, target) = home(&[("config.yaml", "model:\n  provider: openai\n")]);
    assert!(archive::apply(&target, &archive, None).is_err());
    assert_eq!(read(&target, "config.yaml"), "model:\n  provider: openai\n");
    assert!(!target.home.join("backups").exists());
}

#[test]
fn a_profile_home_is_named_after_its_profile() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(archive::profile_name(&Paths::at(dir.path().join("profiles").join("work"))), "work");
    assert_eq!(archive::profile_name(&Paths::at(dir.path().join(".clite-rust"))), "default");
}

#[test]
fn the_login_asks_google_for_drive_files_only_and_a_refresh_token() {
    let (_a, paths) = home(&[]);
    let config = Config::default();
    let missing = drive_profile(&paths, &config).unwrap_err().to_string();
    assert!(missing.contains("Desktop app") && missing.contains("GDRIVE_CLIENT_ID"), "{missing}");
    std::fs::write(paths.env_file(), "GDRIVE_CLIENT_ID=123.apps.googleusercontent.com\n").unwrap();
    let profile = drive_profile(&paths, &config).unwrap();
    let oauth = profile.oauth.clone().unwrap();
    assert_eq!(oauth.scopes, vec![SCOPE.to_string()]);
    assert_eq!(oauth.client_secret_env, CLIENT_SECRET_ENV);
    let url = clite_providers::oauth::authorize_url(&oauth, "http://127.0.0.1:5/callback", "c", "s");
    for part in ["access_type=offline", "prompt=consent", "drive.file", "client_id=123.apps"] {
        assert!(url.contains(part), "{part} in {url}");
    }
    assert!(!profile.auto_select);
}

#[test]
fn the_passphrase_comes_from_the_keyring_and_must_be_long_enough() {
    let _one = serial();
    let _ = forget_passphrase();
    assert!(save_passphrase(&Secret::new("short".into())).is_err());
    save_passphrase(&Secret::new("long enough phrase".into())).unwrap();
    let (secret, source) = passphrase().unwrap();
    assert_eq!((secret.expose(), source), ("long enough phrase", PassphraseSource::Keyring));
    assert!(forget_passphrase().unwrap());
    assert!(passphrase().is_none());
}

// ── against a fake Drive ────────────────────────────────────────────────────────────────

use crate::testing::{TOKEN, fake_drive, sign_in};

fn signed_in_home(base: &str) -> (tempfile::TempDir, Paths, Config) {
    let (dir, paths) = home(&[("config.yaml", CONFIG), ("SOUL.md", SOUL), (".env", ENV)]);
    sign_in(&paths.home);
    let config = Config::from_yaml(&crate::testing::config_yaml(base)).unwrap();
    (dir, paths, config)
}

#[tokio::test]
async fn backups_go_to_drive_and_come_back() {
    let _one = serial_async().await;
    let _ = forget_passphrase();
    let (base, fake) = fake_drive().await;
    let (_dir, paths, config) = signed_in_home(&base);
    assert!(status(&paths, &config).signed_in);

    // No passphrase: the settings go, the .env stays.
    let first = create_with(&paths, &config, true, ROUNDS).await.unwrap();
    assert_eq!(first.secrets, SecretsTaken::NoPassphrase(2));
    assert_eq!(first.files, vec!["SOUL.md".to_string(), "config.yaml".to_string()]);
    assert!(first.remote.name.starts_with("clite-default-") && first.remote.name.ends_with(".json"));

    save_passphrase(&Secret::new("long enough phrase".into())).unwrap();
    let second = create_with(&paths, &config, true, ROUNDS).await.unwrap();
    assert_eq!(second.secrets, SecretsTaken::Sealed(2));
    assert_eq!(fake.lock().unwrap().folders_made, 1, "the folder is made once and found after");
    let stored = String::from_utf8(fake.lock().unwrap().contents[&second.remote.id].clone()).unwrap();
    assert!(!stored.contains("sk-deep") && !stored.contains(TOKEN), "nothing secret in the clear");

    let listed = list(&paths, &config).await.unwrap();
    assert_eq!(
        listed.iter().map(|b| b.id.clone()).collect::<Vec<_>>(),
        vec![second.remote.id.clone(), first.remote.id.clone()]
    );
    assert_eq!(listed[0].profile, "default");
    let (remote, archive) = fetch(&paths, &config, "1").await.unwrap();
    assert_eq!(remote.id, second.remote.id);
    assert_eq!(archive.files["config.yaml"], CONFIG);
    assert!(archive.open_secrets("long enough phrase").unwrap().unwrap().contains("sk-deep-1234567890"));
    let (by_name, _) = fetch(&paths, &config, &first.remote.name).await.unwrap();
    assert_eq!(by_name.id, first.remote.id);
    let missing = fetch(&paths, &config, "9").await.unwrap_err().to_string();
    assert!(missing.contains("shows the 2"), "{missing}");
    assert!(fake.lock().unwrap().queries.iter().all(|q| q.contains("appProperties has")));
    forget_passphrase().unwrap();
}

#[tokio::test]
async fn a_refused_token_says_to_sign_in_again() {
    let (base, _fake) = fake_drive().await;
    let (_dir, paths, config) = signed_in_home(&base);
    let mut tokens = serde_json::Map::new();
    tokens.insert("access_token".into(), json!("ya29.not-the-right-one"));
    clite_providers::oauth::save_provider_tokens(&paths.home, TOKEN_NAME, tokens).unwrap();
    let refused = list(&paths, &config).await.unwrap_err().to_string();
    assert!(refused.contains("HTTP 401") && refused.contains("clite-rust backup login"), "{refused}");
    assert!(!refused.contains("ya29.not-the-right-one"));
    assert!(logout(&paths.home).unwrap());
    let out = list(&paths, &config).await.unwrap_err().to_string();
    assert!(out.contains("Not signed in"), "{out}");
}
