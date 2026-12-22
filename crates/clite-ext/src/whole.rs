//! Directories that change as a whole (an installed skill, an installed plugin): whoever looks
//! finds the old one or the new one, never half of either, and neither does a crash leave half.

use std::path::Path;

use anyhow::Context;

use crate::skills::sources::{Files, TempDir, scratch_dir, write_files};

/// Put `files` at `directory`, replacing what is there: written next to it, then the two
/// change places, so there is always one whole copy in place.
pub(crate) fn replace_directory(directory: &Path, files: &Files) -> anyhow::Result<()> {
    let staged = staging(directory, "update")?;
    write_files(&staged.0.join("next"), files)?;
    clite_core::io::swap_dir(&staged.0.join("next"), directory)?;
    Ok(())
}

/// Copy the directory `from` to `to`, which is not there yet; it appears whole. Symlinks are
/// left out: a skill or a plugin cannot reach outside what it ships.
pub(crate) fn copy_directory(from: &Path, to: &Path) -> anyhow::Result<()> {
    let staged = staging(to, "copy")?;
    copy_dir(from, &staged.0.join("next"))?;
    clite_core::io::swap_dir(&staged.0.join("next"), to)?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let kind = entry.file_type()?;
        let target = to.join(&name);
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Delete `directory`. It disappears whole: what is left when deleting fails halfway is not
/// found as a skill or a plugin.
pub(crate) fn remove_directory(directory: &Path) -> anyhow::Result<()> {
    let away = staging(directory, "removed")?;
    std::fs::rename(directory, away.0.join("old"))?;
    Ok(())
}

/// A hidden directory next to `directory`, deleted when dropped.
fn staging(directory: &Path, what: &str) -> anyhow::Result<TempDir> {
    let parent = directory.parent().with_context(|| format!("{} has no parent", directory.display()))?;
    let name = directory.file_name().unwrap_or_default().to_string_lossy();
    Ok(TempDir(scratch_dir(parent, &format!("{name}.{what}"))?))
}
