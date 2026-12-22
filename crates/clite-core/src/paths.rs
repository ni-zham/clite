//! Where clite-rust keeps its files.
//!
//! clite-rust has its own home so it never writes into the Python C-lite's database:
//! `$CLITE_RUST_HOME`, else `~/.clite-rust`. Profiles live under `<root>/profiles/<name>`.
//! It reads secrets from its own `.env` first and then, read-only, from the Python
//! C-lite home (`$CLITE_HOME` or `~/.clite`), so existing API keys keep working.

use std::path::{Path, PathBuf};

pub const HOME_ENV: &str = "CLITE_RUST_HOME";
pub const LEGACY_HOME_ENV: &str = "CLITE_HOME";
pub const HOME_DIRNAME: &str = ".clite-rust";
pub const LEGACY_HOME_DIRNAME: &str = ".clite";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Active home (profile-aware).
    pub home: PathBuf,
    /// The Python C-lite home, read-only fallback for secrets.
    pub legacy_home: Option<PathBuf>,
}

fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(h) = dirs::home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(p)
}

impl Paths {
    /// The default root (ignores profile selection).
    pub fn default_root() -> PathBuf {
        match std::env::var(HOME_ENV) {
            Ok(v) if !v.trim().is_empty() => expand(v.trim()),
            _ => dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(HOME_DIRNAME),
        }
    }

    fn legacy() -> Option<PathBuf> {
        let p = match std::env::var(LEGACY_HOME_ENV) {
            Ok(v) if !v.trim().is_empty() => expand(v.trim()),
            _ => dirs::home_dir()?.join(LEGACY_HOME_DIRNAME),
        };
        p.is_dir().then_some(p)
    }

    /// Resolve the home for `profile` (None/"default" = the root).
    pub fn resolve(profile: Option<&str>) -> Self {
        let root = Self::default_root();
        let home = match profile {
            None | Some("") | Some("default") => root,
            Some(name) => root.join("profiles").join(name),
        };
        Paths { home, legacy_home: Self::legacy() }
    }

    /// Paths rooted at an explicit directory (tests).
    pub fn at(home: impl Into<PathBuf>) -> Self {
        Paths { home: home.into(), legacy_home: None }
    }

    /// Create the home and its usual directories. A new home is the owner's alone: it holds
    /// the conversations and the credentials.
    pub fn ensure(&self) -> std::io::Result<()> {
        let mut new = std::fs::DirBuilder::new();
        new.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
        new.create(&self.home)?;
        for d in ["sessions", "logs", "memories", "skills", "cache"] {
            std::fs::create_dir_all(self.home.join(d))?;
        }
        Ok(())
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.yaml")
    }
    pub fn env_file(&self) -> PathBuf {
        self.home.join(".env")
    }
    pub fn state_db(&self) -> PathBuf {
        self.home.join("state.db")
    }
    /// The durable session journal (`journal.enabled`).
    pub fn journal_dir(&self) -> PathBuf {
        self.home.join("journal")
    }
    pub fn memories_dir(&self) -> PathBuf {
        self.home.join("memories")
    }
    pub fn skills_dir(&self) -> PathBuf {
        self.home.join("skills")
    }
    /// What the programs of this home log.
    pub fn log_file(&self) -> PathBuf {
        self.logs_dir().join("clite-rust.log")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.home.join("logs")
    }
    pub fn soul_file(&self) -> PathBuf {
        self.home.join("SOUL.md")
    }
    pub fn history_file(&self) -> PathBuf {
        self.home.join("tui_history")
    }

    /// True when `path` is inside this home or the legacy home (protected from tools).
    pub fn is_inside_home(&self, path: &Path) -> bool {
        path.starts_with(&self.home) || self.legacy_home.as_ref().is_some_and(|l| path.starts_with(l))
    }

    /// Read `KEY=VALUE` lines from the own `.env`, then the legacy one. Own wins.
    pub fn load_secrets(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut files = vec![self.env_file()];
        if let Some(l) = &self.legacy_home {
            files.push(l.join(".env"));
        }
        for f in files {
            let Ok(text) = std::fs::read_to_string(&f) else { continue };
            for (k, v) in parse_env(&text) {
                if !out.iter().any(|(ek, _)| ek == &k) {
                    out.push((k, v));
                }
            }
        }
        out
    }

    /// A secret: process environment first, then `.env` files.
    pub fn secret(&self, key: &str) -> Option<String> {
        if let Ok(v) = std::env::var(key)
            && !v.trim().is_empty()
        {
            return Some(v);
        }
        self.load_secrets().into_iter().find(|(k, _)| k == key).map(|(_, v)| v).filter(|v| !v.is_empty())
    }
}

/// Parse dotenv text: `KEY=VALUE`, optional `export `, quotes stripped, `#` comments.
pub fn parse_env(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        out.push((k.to_string(), unquote(v.trim())));
    }
    out
}

/// A value without its quotes. Within double quotes `\"` and `\\` stand for the character alone;
/// any other backslash is itself (`"C:\temp"`).
fn unquote(value: &str) -> String {
    let within = |quote| value.strip_prefix(quote).and_then(|v: &str| v.strip_suffix(quote));
    if let Some(inner) = within('\'') {
        return inner.to_string();
    }
    let Some(inner) = within('"') else { return value.to_string() };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(&next) if c == '\\' && matches!(next, '"' | '\\') => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn env_parsing() {
        let v = parse_env("# c\nexport A=1\nB = \"two\"\nbad line\nC='x y'\n");
        assert_eq!(v, vec![("A".into(), "1".into()), ("B".into(), "two".into()), ("C".into(), "x y".into())]);
        let value = |line: &str| parse_env(line).remove(0).1;
        assert_eq!(value(r#"A="say \"hi\" \\o/""#), r#"say "hi" \o/"#);
        assert_eq!(value(r#"A="C:\temp""#), r"C:\temp");
        assert_eq!(value(r"A='as \\ is'"), r"as \\ is");
        assert_eq!(value(r#"A=""#), r#"""#, "one quote is no pair");
    }
    #[cfg(unix)]
    #[test]
    fn a_new_home_is_private_and_an_old_one_stays_as_it_is() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let new = Paths::at(dir.path().join("home"));
        new.ensure().unwrap();
        assert_eq!(mode(&new.home), 0o700);
        std::fs::set_permissions(&new.home, std::fs::Permissions::from_mode(0o750)).unwrap();
        new.ensure().unwrap();
        assert_eq!(mode(&new.home), 0o750);
    }
}
