//! Writing `.env` (credentials). Values are never read back to a client or the model.
//!
//! Shared by the clients (`setup.apply`, `secrets.set`) and the `provider_add` tool.

use crate::{FileLock, Paths};

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

fn line_key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let line = line.strip_prefix("export ").unwrap_or(line);
    if line.starts_with('#') {
        return None;
    }
    line.split_once('=').map(|(k, _)| k.trim())
}

/// Change the lines of the profile's `.env` under its lock, writing them back when `change` says
/// so. A file that cannot be read is an error: taken for empty, every key in it would be lost.
fn edit<R>(paths: &Paths, change: impl FnOnce(&mut Vec<String>) -> (R, bool)) -> anyhow::Result<R> {
    let file = paths.env_file();
    let _lock = FileLock::acquire(&paths.home.join(".env.lock"))?;
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(anyhow::anyhow!("{}: {e}", file.display())),
    };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let (result, changed) = change(&mut lines);
    if changed {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        crate::io::atomic_write_private(&file, text.as_bytes())?;
    }
    Ok(result)
}

/// Store `name=value` in the profile's `.env`, replacing an earlier value.
pub fn save_secret(paths: &Paths, name: &str, value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(valid_name(name), "{name:?} is not a valid variable name");
    anyhow::ensure!(!value.contains(['\n', '\r', '\0']), "a credential must be one line");
    let quoted = if value.contains([' ', '#', '"', '\'']) {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    };
    edit(paths, |lines| {
        lines.retain(|line| line_key(line) != Some(name));
        lines.push(format!("{name}={quoted}"));
        ((), true)
    })
}

/// Remove `name` from `.env`. False when it was not there.
pub fn remove_secret(paths: &Paths, name: &str) -> anyhow::Result<bool> {
    edit(paths, |lines| {
        let before = lines.len();
        lines.retain(|line| line_key(line) != Some(name));
        let removed = lines.len() < before;
        (removed, removed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_comes_back_as_it_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let values =
            ["plain", "two words", "a#b", r#"q"uote"#, r"back\slash", r#"C:\a b\"c""#, "'single'", "a='b'"];
        for (n, value) in values.iter().enumerate() {
            save_secret(&paths, &format!("KEY_{n}"), value).unwrap();
        }
        let stored: Vec<String> = paths.load_secrets().into_iter().map(|(_, v)| v).collect();
        assert_eq!(stored, values);
        assert!(remove_secret(&paths, "KEY_0").unwrap());
        assert!(!remove_secret(&paths, "KEY_0").unwrap());
        assert_eq!(paths.load_secrets().len(), values.len() - 1);
    }

    #[test]
    fn a_file_that_cannot_be_read_keeps_its_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        // Not UTF-8: it cannot be read as text.
        let bytes = b"OPENAI_API_KEY=sk-1\n# caf\xe9\n";
        std::fs::write(paths.env_file(), bytes).unwrap();
        assert!(save_secret(&paths, "OTHER", "x").is_err());
        assert_eq!(std::fs::read(paths.env_file()).unwrap(), bytes);
    }

    #[test]
    fn keys_saved_at_the_same_time_all_stay() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        std::thread::scope(|scope| {
            for n in 0..16 {
                let paths = &paths;
                scope.spawn(move || save_secret(paths, &format!("KEY_{n}"), "x").unwrap());
            }
        });
        assert_eq!(paths.load_secrets().len(), 16);
    }
}
