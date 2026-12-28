//! Where the password of a remote host (WinRM / Windows) comes from.
//!
//! Host credentials belong to the user. They are never written in plaintext to
//! `config.yaml`, a `.env` file, a log or memory. A password is held only for
//! the running session, in one of these places:
//!
//! * [`Source::Env`]: the process environment the user exported before starting
//!   (`export CLITE_HOST_<NAME>_PASSWORD=...`). A `.env` file is never read.
//! * [`Source::Keyring`]: the OS keyring, when the user chose it with
//!   `clite-rust hosts login <name>`. Windows uses the Credential Manager, macOS
//!   the Keychain and Linux the Secret Service (gnome-keyring, KWallet,
//!   KeePassXC) over a pure-Rust D-Bus stack.
//!
//! Passwords read from the keyring are kept in a per-process in-memory cache so
//! the keyring is asked once per session; [`forget`] drops them. Every password
//! travels as a [`Secret`], which prints as `[REDACTED]` and is zeroized when
//! dropped. Error texts name where a lookup looked and how to provide the
//! password, never the value.
//!
//! The keyring functions block. Async callers run them in
//! `tokio::task::spawn_blocking`. Each OS keyring call runs on a short-lived
//! thread of its own, so even a direct call from a tokio worker does not hit
//! the Linux D-Bus client's "runtime within a runtime" panic (it still blocks
//! that worker, so prefer `spawn_blocking`).
//!
//! Tests swap the OS keyring for a [`MemoryKeyring`] with
//! [`set_keyring_backend`], so they never touch the real keyring.

use std::collections::HashMap;
use std::fmt;
use std::io::IsTerminal;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

use zeroize::Zeroize;

/// The keyring service name every host entry is stored under.
pub const KEYRING_SERVICE: &str = "clite-rust";

/// Where a host's password comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// The process environment (the user exported the variable before starting).
    Env,
    /// The OS keyring (`clite-rust hosts login <name>`).
    Keyring,
}

impl Source {
    /// Parse the `password_source` config value: `""` or `"env"` is [`Source::Env`],
    /// `"keyring"` is [`Source::Keyring`] (case-insensitive, surrounding blanks ignored).
    pub fn parse(text: &str) -> Result<Source, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "env" => Ok(Source::Env),
            "keyring" => Ok(Source::Keyring),
            other => Err(format!("unknown password_source `{other}`: expected `env` or `keyring`")),
        }
    }

    /// The config spelling of this source.
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Env => "env",
            Source::Keyring => "keyring",
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A password that never prints: `Debug` and `Display` show `[REDACTED]`, and
/// the bytes are zeroized when it is dropped.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wrap a password. The `String` is moved in, so no copy is left behind.
    pub fn new(value: String) -> Secret {
        Secret(value)
    }

    /// The password itself, for handing to the WinRM client. Do not log it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the password is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// The default environment variable for host `name`:
/// `CLITE_HOST_<NAME>_PASSWORD`, the name upper-cased and every
/// non-alphanumeric character replaced by `_`.
pub fn default_env_name(host: &str) -> String {
    let name: String =
        host.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("CLITE_HOST_{name}_PASSWORD")
}

/// The keyring account for a host and user: `host:<name>:<user>`
/// (stored under service [`KEYRING_SERVICE`]).
pub fn keyring_account(host: &str, user: &str) -> String {
    format!("host:{host}:{user}")
}

/// Why a keyring backend call failed. Neither variant ever carries a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyringError {
    /// The keyring cannot be reached at all (no Secret Service, locked, denied).
    Unavailable(String),
    /// Any other failure reported by the keyring.
    Failed(String),
}

impl fmt::Display for KeyringError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyringError::Unavailable(text) => write!(f, "OS keyring unavailable: {text}"),
            KeyringError::Failed(text) => write!(f, "OS keyring error: {text}"),
        }
    }
}

/// A place that stores passwords by (service, account). [`OsKeyring`] is the
/// real one; [`MemoryKeyring`] is for tests. All calls may block.
pub trait KeyringBackend: Send + Sync {
    /// The stored password, or `None` when there is no entry.
    fn get(&self, service: &str, account: &str) -> Result<Option<Secret>, KeyringError>;
    /// Store (or replace) a password.
    fn set(&self, service: &str, account: &str, password: &Secret) -> Result<(), KeyringError>;
    /// Delete an entry; `Ok(false)` when there was none.
    fn delete(&self, service: &str, account: &str) -> Result<bool, KeyringError>;
}

/// The OS keyring through the `keyring` crate.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsKeyring;

fn map_keyring_error(err: keyring::Error) -> KeyringError {
    match err {
        keyring::Error::NoStorageAccess(inner) => KeyringError::Unavailable(inner.to_string()),
        keyring::Error::PlatformFailure(inner) => KeyringError::Unavailable(inner.to_string()),
        // The variant holds the stored bytes, so only say what is wrong.
        keyring::Error::BadEncoding(_) => KeyringError::Failed("stored password is not valid UTF-8".into()),
        other => KeyringError::Failed(other.to_string()),
    }
}

/// Run a keyring call on a short-lived thread of its own. On Linux the D-Bus
/// client blocks on a private tokio runtime, which panics ("Cannot start a
/// runtime from within a runtime") when the caller is a tokio worker thread;
/// a fresh thread has no runtime context, so the call works from anywhere.
fn on_own_thread<T: Send>(call: impl FnOnce() -> Result<T, KeyringError> + Send) -> Result<T, KeyringError> {
    std::thread::scope(|scope| {
        match std::thread::Builder::new().name("clite-keyring".into()).spawn_scoped(scope, call) {
            Ok(handle) => {
                handle.join().unwrap_or_else(|_| Err(KeyringError::Failed("keyring call panicked".into())))
            }
            Err(err) => Err(KeyringError::Failed(format!("could not start keyring thread: {err}"))),
        }
    })
}

impl KeyringBackend for OsKeyring {
    fn get(&self, service: &str, account: &str) -> Result<Option<Secret>, KeyringError> {
        on_own_thread(|| {
            let entry = keyring::Entry::new(service, account).map_err(map_keyring_error)?;
            match entry.get_password() {
                Ok(password) => Ok(Some(Secret::new(password))),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(err) => Err(map_keyring_error(err)),
            }
        })
    }

    fn set(&self, service: &str, account: &str, password: &Secret) -> Result<(), KeyringError> {
        on_own_thread(|| {
            let entry = keyring::Entry::new(service, account).map_err(map_keyring_error)?;
            entry.set_password(password.expose()).map_err(map_keyring_error)
        })
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool, KeyringError> {
        on_own_thread(|| {
            let entry = keyring::Entry::new(service, account).map_err(map_keyring_error)?;
            match entry.delete_credential() {
                Ok(()) => Ok(true),
                Err(keyring::Error::NoEntry) => Ok(false),
                Err(err) => Err(map_keyring_error(err)),
            }
        })
    }
}

/// An in-process keyring for tests (and for runs that must not touch the OS
/// keyring). Its contents live only as long as the process.
#[derive(Default)]
pub struct MemoryKeyring {
    entries: Mutex<HashMap<(String, String), Secret>>,
    reads: Mutex<HashMap<(String, String), usize>>,
}

impl MemoryKeyring {
    /// An empty keyring.
    pub fn new() -> MemoryKeyring {
        MemoryKeyring::default()
    }

    /// How many times `get` was called for this service and account.
    pub fn reads(&self, service: &str, account: &str) -> usize {
        lock(&self.reads).get(&(service.to_string(), account.to_string())).copied().unwrap_or(0)
    }

    /// Whether an entry exists (without counting as a read).
    pub fn contains(&self, service: &str, account: &str) -> bool {
        lock(&self.entries).contains_key(&(service.to_string(), account.to_string()))
    }
}

impl KeyringBackend for MemoryKeyring {
    fn get(&self, service: &str, account: &str) -> Result<Option<Secret>, KeyringError> {
        let key = (service.to_string(), account.to_string());
        *lock(&self.reads).entry(key.clone()).or_insert(0) += 1;
        Ok(lock(&self.entries).get(&key).cloned())
    }

    fn set(&self, service: &str, account: &str, password: &Secret) -> Result<(), KeyringError> {
        lock(&self.entries).insert((service.to_string(), account.to_string()), password.clone());
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool, KeyringError> {
        Ok(lock(&self.entries).remove(&(service.to_string(), account.to_string())).is_some())
    }
}

/// `None` means the OS keyring.
static BACKEND: RwLock<Option<Arc<dyn KeyringBackend>>> = RwLock::new(None);

/// Replace the keyring backend for this process (tests use a
/// [`MemoryKeyring`]) and clear the password cache.
pub fn set_keyring_backend(backend: Arc<dyn KeyringBackend>) {
    *BACKEND.write().unwrap_or_else(|e| e.into_inner()) = Some(backend);
    forget(None);
}

fn backend() -> Arc<dyn KeyringBackend> {
    match BACKEND.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(backend) => Arc::clone(backend),
        None => Arc::new(OsKeyring),
    }
}

/// Another secret of clite-rust's in the OS keyring (service [`KEYRING_SERVICE`]), such as
/// the passphrase of the encrypted backups (`backup:passphrase`). Blocking.
pub fn keyring_get(account: &str) -> Result<Option<Secret>, KeyringError> {
    backend().get(KEYRING_SERVICE, account)
}

/// Store (or replace) such a secret. Blocking.
pub fn keyring_set(account: &str, secret: &Secret) -> Result<(), KeyringError> {
    backend().set(KEYRING_SERVICE, account, secret)
}

/// Delete such a secret; `Ok(false)` when there was none. Blocking.
pub fn keyring_delete(account: &str) -> Result<bool, KeyringError> {
    backend().delete(KEYRING_SERVICE, account)
}

/// Cache key: (host, user, source).
type CacheKey = (String, String, Source);

/// Passwords read from the keyring this session.
fn cache() -> &'static Mutex<HashMap<CacheKey, Secret>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, Secret>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// Serialises keyring reads so concurrent first lookups ask the keyring once.
static FETCH: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn check_names(host: &str, user: &str) -> Result<(), String> {
    if host.trim().is_empty() {
        return Err("host name is empty".into());
    }
    if user.trim().is_empty() {
        return Err(format!("user name for host `{host}` is empty"));
    }
    Ok(())
}

fn cache_key(host: &str, user: &str, source: Source) -> CacheKey {
    (host.to_string(), user.to_string(), source)
}

/// Look up the password for `user` on `host`.
///
/// * [`Source::Env`] reads only the process environment variable `env_name`
///   (never a `.env` file). It is read on every call, so it is not cached.
/// * [`Source::Keyring`] reads the OS keyring entry (service
///   [`KEYRING_SERVICE`], account [`keyring_account`]) once per session and
///   then answers from the in-memory cache until [`forget`].
///
/// Blocking for `Keyring`; async code calls it inside `spawn_blocking`.
pub fn lookup(host: &str, user: &str, source: Source, env_name: &str) -> Result<Secret, String> {
    check_names(host, user)?;
    if let Some(held) = lock(held()).get(&(host.to_string(), user.to_string())) {
        return Ok(held.clone());
    }
    match source {
        Source::Env => lookup_env(host, env_name),
        Source::Keyring => lookup_keyring(host, user, env_name),
    }
}

fn lookup_env(host: &str, env_name: &str) -> Result<Secret, String> {
    let env_name = env_name.trim();
    if env_name.is_empty() || env_name.contains(['=', '\0']) {
        return Err(format!(
            "host `{host}`: invalid password environment variable name; the default is {}",
            default_env_name(host)
        ));
    }
    match std::env::var_os(env_name) {
        None => Err(format!(
            "host `{host}`: no password in environment variable {env_name}. Export it before starting \
             clite-rust (export {env_name}=...), or store it in the OS keyring with \
             `clite-rust hosts login {host}` and set password_source: keyring. \
             A .env file is never read for host passwords."
        )),
        Some(value) => match value.into_string() {
            Ok(text) if text.is_empty() => Err(format!(
                "host `{host}`: environment variable {env_name} is set but empty; \
                 export {env_name}=... with the password before starting clite-rust"
            )),
            Ok(text) => Ok(Secret::new(text)),
            Err(raw) => {
                raw.into_encoded_bytes().zeroize();
                Err(format!("host `{host}`: environment variable {env_name} is not valid UTF-8"))
            }
        },
    }
}

fn lookup_keyring(host: &str, user: &str, env_name: &str) -> Result<Secret, String> {
    let key = cache_key(host, user, Source::Keyring);
    if let Some(secret) = lock(cache()).get(&key) {
        return Ok(secret.clone());
    }
    let _fetching = lock(&FETCH);
    // Another thread may have filled the cache while this one waited.
    if let Some(secret) = lock(cache()).get(&key) {
        return Ok(secret.clone());
    }
    let account = keyring_account(host, user);
    let env_hint =
        if env_name.trim().is_empty() { default_env_name(host) } else { env_name.trim().to_string() };
    match backend().get(KEYRING_SERVICE, &account) {
        Ok(Some(secret)) => {
            lock(cache()).insert(key, secret.clone());
            Ok(secret)
        }
        Ok(None) => Err(format!(
            "host `{host}`: no password for user `{user}` in the OS keyring (service {KEYRING_SERVICE}, \
             account {account}). Store one with `clite-rust hosts login {host}`, or set \
             password_source: env and export {env_hint}=... before starting clite-rust."
        )),
        Err(err) => Err(keyring_failure(host, "read", &err, &env_hint)),
    }
}

fn keyring_failure(host: &str, action: &str, err: &KeyringError, env_hint: &str) -> String {
    let mut text = format!("host `{host}`: could not {action} the OS keyring: {err}.");
    if matches!(err, KeyringError::Unavailable(_)) {
        text.push_str(
            " On Linux this needs a running Secret Service (gnome-keyring, KWallet or KeePassXC) \
             on the session D-Bus; headless servers usually have none.",
        );
    }
    text.push_str(&format!(
        " Instead, set password_source: env and export {env_hint}=... before starting clite-rust."
    ));
    text
}

/// Passwords typed for this process only (a hidden prompt, never stored): (host, user).
fn held() -> &'static Mutex<HashMap<(String, String), Secret>> {
    static HELD: OnceLock<Mutex<HashMap<(String, String), Secret>>> = OnceLock::new();
    HELD.get_or_init(Mutex::default)
}

/// Hold a password the user typed (a hidden prompt) for this process only: [`lookup`] answers
/// with it before the environment or the keyring, and [`forget`] drops it. Nothing is written
/// anywhere, and the value is registered with the redactor.
pub fn hold_for_session(host: &str, user: &str, password: Secret) -> Result<(), String> {
    check_names(host, user)?;
    if password.is_empty() {
        return Err(format!("host `{host}`: the password is empty"));
    }
    crate::gate::register_credential_value(password.expose());
    lock(held()).insert((host.to_string(), user.to_string()), password);
    Ok(())
}

/// Forget cached passwords: all of them, or only those of one host.
pub fn forget(host: Option<&str>) {
    let mut cache = lock(cache());
    let mut held = lock(held());
    match host {
        None => {
            cache.clear();
            held.clear();
        }
        Some(host) => {
            cache.retain(|(cached_host, _, _), _| cached_host != host);
            held.retain(|(held_host, _), _| held_host != host);
        }
    }
}

/// Store the password in the OS keyring (`clite-rust hosts login`), replacing
/// any earlier one, and refresh the session cache. Blocking.
pub fn store(host: &str, user: &str, password: &Secret) -> Result<(), String> {
    check_names(host, user)?;
    if password.is_empty() {
        return Err(format!("host `{host}`: refusing to store an empty password"));
    }
    let account = keyring_account(host, user);
    let _fetching = lock(&FETCH);
    match backend().set(KEYRING_SERVICE, &account, password) {
        Ok(()) => {
            lock(cache()).insert(cache_key(host, user, Source::Keyring), password.clone());
            Ok(())
        }
        Err(err) => {
            lock(cache()).remove(&cache_key(host, user, Source::Keyring));
            Err(keyring_failure(host, "write to", &err, &default_env_name(host)))
        }
    }
}

/// Delete the password from the OS keyring (`clite-rust hosts logout`) and
/// from the session cache. Deleting an entry that does not exist is not an
/// error. Blocking.
pub fn delete(host: &str, user: &str) -> Result<(), String> {
    check_names(host, user)?;
    let account = keyring_account(host, user);
    let _fetching = lock(&FETCH);
    lock(cache()).remove(&cache_key(host, user, Source::Keyring));
    match backend().delete(KEYRING_SERVICE, &account) {
        Ok(_) => Ok(()),
        Err(err) => Err(keyring_failure(host, "delete from", &err, &default_env_name(host))),
    }
}

/// Read a password from the terminal without echo (for `hosts login`).
/// Fails when stdin is not a terminal, so piped input is never taken.
pub fn prompt_hidden(prompt: &str) -> std::io::Result<Secret> {
    if !std::io::stdin().is_terminal() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stdin is not a terminal: run `clite-rust hosts login` in an interactive terminal, \
             or export the password in the environment instead",
        ));
    }
    let password = rpassword::prompt_password(prompt)?;
    Ok(Secret::new(password))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Install one shared in-memory keyring for the whole test binary, so no
    /// test reaches the OS keyring. Tests use distinct host names.
    fn memory() -> Arc<MemoryKeyring> {
        static MEMORY: OnceLock<Arc<MemoryKeyring>> = OnceLock::new();
        Arc::clone(MEMORY.get_or_init(|| {
            let memory = Arc::new(MemoryKeyring::new());
            set_keyring_backend(memory.clone());
            memory
        }))
    }

    /// Tests that count keyring reads or clear the whole cache hold this.
    fn serial() -> MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        lock(&SERIAL)
    }

    #[test]
    fn default_env_name_cases() {
        assert_eq!(default_env_name("dc01"), "CLITE_HOST_DC01_PASSWORD");
        assert_eq!(default_env_name("file-server.lan"), "CLITE_HOST_FILE_SERVER_LAN_PASSWORD");
        assert_eq!(default_env_name("Win 11"), "CLITE_HOST_WIN_11_PASSWORD");
        assert_eq!(default_env_name("pc_kantor"), "CLITE_HOST_PC_KANTOR_PASSWORD");
        assert_eq!(default_env_name("gudang@2"), "CLITE_HOST_GUDANG_2_PASSWORD");
        assert_eq!(default_env_name("café"), "CLITE_HOST_CAF__PASSWORD");
        assert_eq!(default_env_name(""), "CLITE_HOST__PASSWORD");
    }

    #[test]
    fn keyring_account_format() {
        assert_eq!(keyring_account("dc01", "Administrator"), "host:dc01:Administrator");
        assert_eq!(keyring_account("pc", r"CORP\budi"), r"host:pc:CORP\budi");
        assert_eq!(KEYRING_SERVICE, "clite-rust");
    }

    #[test]
    fn source_parse() {
        assert_eq!(Source::parse(""), Ok(Source::Env));
        assert_eq!(Source::parse("env"), Ok(Source::Env));
        assert_eq!(Source::parse(" ENV "), Ok(Source::Env));
        assert_eq!(Source::parse("keyring"), Ok(Source::Keyring));
        assert_eq!(Source::parse("Keyring"), Ok(Source::Keyring));
        let err = Source::parse("dotenv").unwrap_err();
        assert!(err.contains("dotenv") && err.contains("env") && err.contains("keyring"), "{err}");
        assert!(Source::parse("plaintext").is_err());
        assert_eq!(Source::Keyring.to_string(), "keyring");
        assert_eq!(Source::parse(Source::Env.as_str()), Ok(Source::Env));
    }

    #[test]
    fn secret_never_prints() {
        let secret = Secret::new("hunter2-very-secret".to_string());
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(format!("{:?}", Some(secret.clone())), "Some([REDACTED])");
        assert_eq!(format!("{:#?}", (1, &secret)), "(\n    1,\n    [REDACTED],\n)");
        assert_eq!(secret.expose(), "hunter2-very-secret");
        let copy = secret.clone();
        drop(secret);
        assert_eq!(copy.expose(), "hunter2-very-secret");
    }

    #[test]
    fn lookup_from_env() {
        let var = "CLITE_TEST_CREDS_ENV_OK_7F3A_PASSWORD";
        // SAFETY: unique variable name, set once, read by this test only.
        unsafe { std::env::set_var(var, "s3cr3t-from-env") };
        let secret = lookup("envhost", "admin", Source::Env, var).unwrap();
        assert_eq!(secret.expose(), "s3cr3t-from-env");
        // Env is read fresh each call: a changed value is seen at once.
        unsafe { std::env::set_var(var, "rotated") };
        assert_eq!(lookup("envhost", "admin", Source::Env, var).unwrap().expose(), "rotated");
        unsafe { std::env::remove_var(var) };
    }

    #[test]
    fn lookup_env_with_default_name() {
        let host = "creds-test-default-env";
        let var = default_env_name(host);
        unsafe { std::env::set_var(&var, "pw-default") };
        assert_eq!(lookup(host, "u", Source::Env, &var).unwrap().expose(), "pw-default");
        unsafe { std::env::remove_var(&var) };
    }

    #[test]
    fn missing_env_is_helpful_and_secret_free() {
        let var = "CLITE_TEST_CREDS_ENV_MISSING_91B2_PASSWORD";
        unsafe { std::env::remove_var(var) };
        let err = lookup("dc01", "Administrator", Source::Env, var).unwrap_err();
        assert!(err.contains(var), "{err}");
        assert!(err.contains(&format!("export {var}=...")), "{err}");
        assert!(err.contains("clite-rust hosts login dc01"), "{err}");
        assert!(err.contains("dc01"), "{err}");

        let empty = "CLITE_TEST_CREDS_ENV_EMPTY_44C1_PASSWORD";
        unsafe { std::env::set_var(empty, "") };
        let err = lookup("dc01", "Administrator", Source::Env, empty).unwrap_err();
        assert!(err.contains("empty") && err.contains(empty), "{err}");
        unsafe { std::env::remove_var(empty) };

        assert!(lookup("dc01", "Administrator", Source::Env, "").is_err());
        assert!(lookup("dc01", "Administrator", Source::Env, "A=B").is_err());
    }

    #[test]
    fn env_lookup_never_reads_dotenv_file() {
        let dir = std::env::temp_dir().join(format!("clite-creds-dotenv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let var = "CLITE_TEST_CREDS_DOTENV_5D0E_PASSWORD";
        std::fs::write(dir.join(".env"), format!("{var}=from-dotenv\n")).unwrap();
        unsafe { std::env::remove_var(var) };
        // Even with a .env next to us, the value only comes from the process env.
        let err = lookup("dotenvhost", "u", Source::Env, var).unwrap_err();
        assert!(!err.contains("from-dotenv"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_host_or_user_rejected() {
        assert!(lookup("", "u", Source::Env, "X").is_err());
        assert!(lookup("h", " ", Source::Keyring, "X").is_err());
        assert!(store("", "u", &Secret::new("p".into())).is_err());
        assert!(delete("h", "").is_err());
    }

    #[test]
    fn keyring_store_lookup_delete_via_memory() {
        let memory = memory();
        let (host, user) = ("kr-roundtrip", "Administrator");
        let account = keyring_account(host, user);

        let err = lookup(host, user, Source::Keyring, "").unwrap_err();
        assert!(err.contains("clite-rust hosts login kr-roundtrip"), "{err}");
        assert!(err.contains(&account) && err.contains(KEYRING_SERVICE), "{err}");
        assert!(err.contains(&default_env_name(host)), "{err}");

        store(host, user, &Secret::new("kr-pass-1".into())).unwrap();
        assert!(memory.contains(KEYRING_SERVICE, &account));
        assert_eq!(lookup(host, user, Source::Keyring, "").unwrap().expose(), "kr-pass-1");

        // A new login replaces both the stored value and the cached one.
        store(host, user, &Secret::new("kr-pass-2".into())).unwrap();
        assert_eq!(lookup(host, user, Source::Keyring, "").unwrap().expose(), "kr-pass-2");

        delete(host, user).unwrap();
        assert!(!memory.contains(KEYRING_SERVICE, &account));
        let err = lookup(host, user, Source::Keyring, "").unwrap_err();
        assert!(!err.contains("kr-pass"), "{err}");
        // Logging out twice is fine.
        delete(host, user).unwrap();
    }

    #[test]
    fn keyring_users_are_separate() {
        memory();
        store("kr-users", "alice", &Secret::new("a-pw".into())).unwrap();
        store("kr-users", "bob", &Secret::new("b-pw".into())).unwrap();
        assert_eq!(lookup("kr-users", "alice", Source::Keyring, "").unwrap().expose(), "a-pw");
        assert_eq!(lookup("kr-users", "bob", Source::Keyring, "").unwrap().expose(), "b-pw");
        assert!(lookup("kr-users", "carol", Source::Keyring, "").is_err());
        // Keyring and env sources do not mix.
        let var = "CLITE_TEST_CREDS_NOT_SET_0A0A_PASSWORD";
        unsafe { std::env::remove_var(var) };
        assert!(lookup("kr-users", "alice", Source::Env, var).is_err());
    }

    #[test]
    fn store_rejects_empty_password() {
        memory();
        let err = store("kr-empty", "u", &Secret::new(String::new())).unwrap_err();
        assert!(err.contains("empty"), "{err}");
    }

    #[test]
    fn keyring_is_asked_once_per_session() {
        let memory = memory();
        let _serial = serial();
        let (host, user) = ("kr-cache", "admin");
        let account = keyring_account(host, user);
        memory.set(KEYRING_SERVICE, &account, &Secret::new("cached-pw".into())).unwrap();
        forget(Some(host));
        let before = memory.reads(KEYRING_SERVICE, &account);

        for _ in 0..5 {
            assert_eq!(lookup(host, user, Source::Keyring, "").unwrap().expose(), "cached-pw");
        }
        assert_eq!(memory.reads(KEYRING_SERVICE, &account), before + 1);

        // Forgetting one host makes the next lookup ask the keyring again.
        forget(Some("some-other-host"));
        lookup(host, user, Source::Keyring, "").unwrap();
        assert_eq!(memory.reads(KEYRING_SERVICE, &account), before + 1);
        forget(Some(host));
        lookup(host, user, Source::Keyring, "").unwrap();
        assert_eq!(memory.reads(KEYRING_SERVICE, &account), before + 2);

        // Forgetting everything does too.
        forget(None);
        lookup(host, user, Source::Keyring, "").unwrap();
        assert_eq!(memory.reads(KEYRING_SERVICE, &account), before + 3);

        // A failed lookup is not cached: once stored, it is found.
        let missing = keyring_account(host, "later");
        assert!(lookup(host, "later", Source::Keyring, "").is_err());
        store(host, "later", &Secret::new("now-here".into())).unwrap();
        assert_eq!(lookup(host, "later", Source::Keyring, "").unwrap().expose(), "now-here");
        assert_eq!(memory.reads(KEYRING_SERVICE, &missing), 1);
    }

    #[test]
    fn concurrent_first_lookups_ask_once() {
        let memory = memory();
        let _serial = serial();
        let (host, user) = ("kr-concurrent", "admin");
        let account = keyring_account(host, user);
        memory.set(KEYRING_SERVICE, &account, &Secret::new("race-pw".into())).unwrap();
        forget(Some(host));
        let before = memory.reads(KEYRING_SERVICE, &account);
        let threads: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(move || lookup(host, user, Source::Keyring, "").unwrap()))
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap().expose(), "race-pw");
        }
        assert_eq!(memory.reads(KEYRING_SERVICE, &account), before + 1);
    }

    #[test]
    fn unavailable_keyring_error_points_to_env() {
        struct Down;
        impl KeyringBackend for Down {
            fn get(&self, _: &str, _: &str) -> Result<Option<Secret>, KeyringError> {
                Err(KeyringError::Unavailable("no Secret Service on the session bus".into()))
            }
            fn set(&self, _: &str, _: &str, _: &Secret) -> Result<(), KeyringError> {
                Err(KeyringError::Unavailable("no Secret Service on the session bus".into()))
            }
            fn delete(&self, _: &str, _: &str) -> Result<bool, KeyringError> {
                Err(KeyringError::Failed("denied".into()))
            }
        }
        // Exercise the message builder directly so the shared backend stays put.
        let err = keyring_failure(
            "dc01",
            "read",
            &Down.get(KEYRING_SERVICE, "x").unwrap_err(),
            "CLITE_HOST_DC01_PASSWORD",
        );
        assert!(err.contains("Secret Service") && err.contains("headless"), "{err}");
        assert!(err.contains("export CLITE_HOST_DC01_PASSWORD=..."), "{err}");
        let err = keyring_failure("dc01", "delete from", &Down.delete("s", "a").unwrap_err(), "V");
        assert!(!err.contains("headless") && err.contains("denied"), "{err}");
        let secret = Secret::new("topsecret".into());
        assert!(Down.set("s", "a", &secret).is_err());
    }

    #[test]
    fn keyring_bad_encoding_error_hides_bytes() {
        let mapped = map_keyring_error(keyring::Error::BadEncoding(b"leaky\xff".to_vec()));
        let text = mapped.to_string();
        assert!(!text.contains("leaky") && text.contains("UTF-8"), "{text}");
        let mapped = map_keyring_error(keyring::Error::NoStorageAccess("locked".into()));
        assert!(matches!(mapped, KeyringError::Unavailable(_)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_and_lookup_from_spawn_blocking() {
        memory();
        let host = "kr-tokio";
        tokio::task::spawn_blocking(move || store(host, "svc", &Secret::new("tokio-pw".into())))
            .await
            .unwrap()
            .unwrap();
        let secret = tokio::task::spawn_blocking(move || lookup(host, "svc", Source::Keyring, ""))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(secret.expose(), "tokio-pw");
        let lookups: Vec<_> = (0..4)
            .map(|_| tokio::task::spawn_blocking(move || lookup(host, "svc", Source::Keyring, "")))
            .collect();
        for handle in lookups {
            assert_eq!(handle.await.unwrap().unwrap().expose(), "tokio-pw");
        }
        tokio::task::spawn_blocking(move || delete(host, "svc")).await.unwrap().unwrap();
        let err =
            tokio::task::spawn_blocking(move || lookup(host, "svc", Source::Keyring, "")).await.unwrap();
        assert!(err.is_err());
    }

    #[test]
    fn prompt_hidden_refuses_non_terminal_stdin() {
        if std::io::stdin().is_terminal() {
            return; // Only meaningful when the test runner has no terminal on stdin.
        }
        let err = prompt_hidden("Password: ").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// Talks to the real OS keyring (Credential Manager, Keychain or Secret
    /// Service) from `spawn_blocking` in a multi-threaded runtime, through
    /// [`OsKeyring`] directly so the shared test backend is untouched. Run with
    /// `cargo test -- --ignored` on a machine with a keyring; it writes and
    /// then deletes one test entry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "touches the real OS keyring"]
    async fn os_keyring_roundtrip_from_spawn_blocking() {
        let account = format!("host:clite-creds-selftest-{}:tester", std::process::id());
        let result = tokio::task::spawn_blocking(move || {
            let os = OsKeyring;
            os.set(KEYRING_SERVICE, &account, &Secret::new("os-roundtrip-pw".into()))?;
            let got = os.get(KEYRING_SERVICE, &account)?;
            let deleted = os.delete(KEYRING_SERVICE, &account)?;
            let after = os.get(KEYRING_SERVICE, &account)?;
            Ok::<_, KeyringError>((got, deleted, after))
        })
        .await
        .unwrap();
        let (got, deleted, after) = result.expect("OS keyring reachable");
        assert_eq!(got.unwrap().expose(), "os-roundtrip-pw");
        assert!(deleted);
        assert!(after.is_none());
    }

    /// With no keyring service reachable, the OS backend must return an error
    /// (not panic or hang) when called from `spawn_blocking`. Prints the text a
    /// user would see. Run with `--ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "touches the real OS keyring"]
    async fn os_keyring_error_from_spawn_blocking() {
        let result =
            tokio::task::spawn_blocking(|| OsKeyring.get(KEYRING_SERVICE, "host:clite-creds-probe:nobody"))
                .await
                .unwrap();
        match result {
            Ok(found) => assert!(found.is_none()),
            Err(err) => println!("{}", keyring_failure("probe", "read", &err, "CLITE_HOST_PROBE_PASSWORD")),
        }
    }

    /// A direct (wrong but possible) call on a tokio worker thread must not
    /// panic: the OS backend hops to its own thread. Touches the real keyring.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "touches the real OS keyring"]
    async fn os_keyring_direct_call_on_worker_does_not_panic() {
        let result = OsKeyring.get(KEYRING_SERVICE, "host:clite-creds-probe:direct");
        assert!(matches!(result, Ok(None) | Err(_)));
    }
}
