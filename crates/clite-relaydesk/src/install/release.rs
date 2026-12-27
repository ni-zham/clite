//! The RelayDesk release C-lite installs: which file each PC gets, where it comes from, and the
//! checksum it must match before it is sent anywhere.
//!
//! The release is pinned (`relaydesk.install.release`, `v0.1.0-preview.3` by default): a new
//! RelayDesk is installed only when the owner names it. Its files come from the GitHub release
//! of RelayDesk, or from a folder on this machine (`relaydesk.install.source: /path`) holding
//! the same files and their `SHA256SUMS`. Each file is checked against `SHA256SUMS` here,
//! before it is sent, and again on the PC, before it is run.
//!
//! `SHA256SUMS` comes from the same release, so a match proves the file arrived whole and is
//! the one that release lists; it does not prove who published the release (RelayDesk's own
//! README says the same).

use std::path::PathBuf;

use clite_core::{Config, async_trait};
use sha2::{Digest, Sha256};

pub const DEFAULT_RELEASE: &str = "v0.1.0-preview.3";
pub const DEFAULT_SOURCE: &str = "https://github.com/firefuck/connector-for-agent/releases/download";
pub const SUMS: &str = "SHA256SUMS";
/// No RelayDesk file is near this; a larger answer is not one.
const MAX_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;

/// The file a PC gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asset {
    /// The Debian/Ubuntu package (`relaydesk_<version>_amd64.deb`), installed with apt.
    Deb,
    /// The portable Linux binary (`relaydesk-linux-amd64`).
    LinuxBinary,
    /// The portable Windows executable (`relaydesk.exe`, unsigned).
    WindowsExe,
}

impl Asset {
    /// Whether `name` (a line of `SHA256SUMS`) is this asset.
    fn matches(self, name: &str) -> bool {
        match self {
            Asset::Deb => {
                name.starts_with("relaydesk_") && name.ends_with("_amd64.deb") && !name.contains('/')
            }
            Asset::LinuxBinary => name == "relaydesk-linux-amd64",
            Asset::WindowsExe => name == "relaydesk.exe",
        }
    }
}

/// One file of the release, checked.
#[derive(Debug, Clone)]
pub struct Checked {
    pub name: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
}

/// Where release files come from.
#[async_trait]
pub trait Fetch: Send + Sync {
    /// Where, for the plan and the report.
    fn describe(&self) -> String;
    async fn get(&self, name: &str) -> Result<Vec<u8>, String>;
}

/// The release on the web, over https only.
pub struct HttpFetch {
    base: String,
    client: reqwest::Client,
}

impl HttpFetch {
    pub fn new(source: &str, release: &str) -> Result<HttpFetch, String> {
        let source = source.trim_end_matches('/');
        if !source.starts_with("https://") {
            return Err(format!(
                "relaydesk.install.source {source} is not https; release files are downloaded over https only, \
                 or read from a folder on this machine"
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(HttpFetch { base: format!("{source}/{release}"), client })
    }
}

#[async_trait]
impl Fetch for HttpFetch {
    fn describe(&self) -> String {
        self.base.clone()
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        let url = format!("{}/{name}", self.base);
        let answer = self.client.get(&url).send().await.map_err(|e| format!("{url}: {e}"))?;
        if !answer.status().is_success() {
            return Err(format!("{url}: {}", answer.status()));
        }
        if answer.content_length().is_some_and(|n| n as usize > MAX_DOWNLOAD_BYTES) {
            return Err(format!("{url}: larger than any RelayDesk file"));
        }
        let bytes = answer.bytes().await.map_err(|e| format!("{url}: {e}"))?;
        if bytes.len() > MAX_DOWNLOAD_BYTES {
            return Err(format!("{url}: larger than any RelayDesk file"));
        }
        Ok(bytes.to_vec())
    }
}

/// A folder on this machine holding the release files and their `SHA256SUMS`.
pub struct DirFetch(pub PathBuf);

#[async_trait]
impl Fetch for DirFetch {
    fn describe(&self) -> String {
        self.0.display().to_string()
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        if name.contains(['/', '\\']) || name.starts_with('.') {
            return Err(format!("{name} is not a release file name"));
        }
        let path = self.0.join(name);
        tokio::fs::read(&path).await.map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// The release named by the config, and where its files come from.
pub fn from_config(config: &Config) -> Result<(String, Box<dyn Fetch>), String> {
    let release = Some(config.get_str("relaydesk.install.release").trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE.to_string());
    if !release.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
        return Err(format!("relaydesk.install.release {release:?} is not a release tag"));
    }
    let source = config.get_str("relaydesk.install.source").trim().to_string();
    let fetch: Box<dyn Fetch> = if source.is_empty() {
        Box::new(HttpFetch::new(DEFAULT_SOURCE, &release)?)
    } else if source.contains("://") {
        Box::new(HttpFetch::new(&source, &release)?)
    } else {
        Box::new(DirFetch(PathBuf::from(clite_tools::environments::client::expand_user(&source))))
    };
    Ok((release, fetch))
}

/// `SHA256SUMS`: `(hash, name)` pairs (`<hex>  <name>` or `<hex> *<name>`).
pub fn parse_sums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (hash, name) = line.trim().split_once(char::is_whitespace)?;
            let name = name.trim().trim_start_matches('*').trim();
            let hash = hash.to_ascii_lowercase();
            (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) && !name.is_empty())
                .then(|| (hash, name.to_string()))
        })
        .collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Download `asset` and its checksum list, and keep the file only if it matches.
pub async fn fetch_checked(fetch: &dyn Fetch, asset: Asset) -> Result<Checked, String> {
    let sums = fetch.get(SUMS).await.map_err(|e| format!("could not get {SUMS}: {e}"))?;
    let sums = String::from_utf8_lossy(&sums).to_string();
    let entries = parse_sums(&sums);
    let found: Vec<&(String, String)> = entries.iter().filter(|(_, n)| asset.matches(n)).collect();
    let (hash, name) = match found.as_slice() {
        [one] => (*one).clone(),
        [] => return Err(format!("{SUMS} of this release lists no file for {asset:?}")),
        _ => return Err(format!("{SUMS} of this release lists more than one file for {asset:?}")),
    };
    let bytes = fetch.get(&name).await.map_err(|e| format!("could not get {name}: {e}"))?;
    let got = sha256_hex(&bytes);
    if got != hash {
        return Err(format!(
            "{name} does not match {SUMS} (expected {hash}, got {got}); it was not sent anywhere"
        ));
    }
    Ok(Checked { name, sha256: hash, bytes })
}
