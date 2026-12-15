//! Writing `.env` (credentials). Values are never read back to a client.

use std::io::Write;

use clite_core::Paths;

fn valid_name(name: &str) -> bool {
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

fn write(paths: &Paths, lines: &[String]) -> anyhow::Result<()> {
    let file = paths.env_file();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("env.tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut f = options.open(&tmp)?;
        let mut text = lines.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        f.write_all(text.as_bytes())?;
    }
    std::fs::rename(&tmp, &file)?;
    Ok(())
}

/// Store `name=value` in the profile's `.env`, replacing an earlier value.
pub fn save_secret(paths: &Paths, name: &str, value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(valid_name(name), "{name:?} is not a valid variable name");
    anyhow::ensure!(!value.contains(['\n', '\r', '\0']), "a credential must be one line");
    let text = std::fs::read_to_string(paths.env_file()).unwrap_or_default();
    let quoted = if value.contains([' ', '#', '"', '\'']) {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    };
    let mut lines: Vec<String> =
        text.lines().filter(|l| line_key(l) != Some(name)).map(str::to_string).collect();
    lines.push(format!("{name}={quoted}"));
    write(paths, &lines)
}

/// Remove `name` from `.env`. False when it was not there.
pub fn remove_secret(paths: &Paths, name: &str) -> anyhow::Result<bool> {
    let Ok(text) = std::fs::read_to_string(paths.env_file()) else { return Ok(false) };
    let kept: Vec<String> = text.lines().filter(|l| line_key(l) != Some(name)).map(str::to_string).collect();
    if kept.len() == text.lines().count() {
        return Ok(false);
    }
    write(paths, &kept)?;
    Ok(true)
}
