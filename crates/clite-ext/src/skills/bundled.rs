//! The skills shipped inside the binary (C-lite's `bundled/skills`).
//!
//! C-lite reads its bundled skills in place, as the lowest tier. A binary has no package
//! directory, so the embedded files are written out to `<home>/bundled/skills` on the first
//! run, and again whenever the embedded set changes (a new version); the directory is
//! replaced as a whole, never edited. Skill discovery reads it as the `bundled` tier, below
//! project, local and external skills, so a local skill of the same name wins. Editing a
//! bundled skill means installing it into the local tier: `skills install <name>`.
//!
//! Only skills that work without the Python package are shipped: Markdown instructions and
//! references, no helper scripts.

use std::path::{Path, PathBuf};

use clite_core::Paths;
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use super::sources::{Bundle, Files, SOURCE_BUNDLED, bundle_digest};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/bundled_skills.rs"));
}

/// `(path relative to bundled/skills, bytes)`, sorted by path.
pub fn files() -> &'static [(&'static str, &'static [u8])] {
    embedded::FILES
}

static DIGEST: Lazy<String> = Lazy::new(|| {
    let files: Files = files().iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
    bundle_digest(&files)
});

/// The digest of everything embedded: the stamp that says the written copy is current.
pub fn digest() -> &'static str {
    &DIGEST
}

pub fn bundled_dir(paths: &Paths) -> PathBuf {
    clite_tools::tools::skills::bundled_skills_dir(paths)
}

fn stamp_path(paths: &Paths) -> PathBuf {
    paths.home.join("bundled").join(".skills-stamp")
}

/// The skill directories embedded, as `<category>/<name>` (the identifier of the `bundled`
/// source), in order.
pub fn skill_ids() -> Vec<String> {
    files()
        .iter()
        .filter_map(|(p, _)| p.strip_suffix("/SKILL.md"))
        .filter(|id| id.split('/').count() == 2)
        .map(str::to_string)
        .collect()
}

/// One bundled skill as a bundle, by `<category>/<name>` or by its bare name.
pub fn fetch(identifier: &str) -> anyhow::Result<Bundle> {
    let wanted = identifier.trim().trim_matches('/');
    let id = skill_ids()
        .into_iter()
        .find(|id| id == wanted || id.rsplit('/').next() == Some(wanted))
        .ok_or_else(|| anyhow::anyhow!("no bundled skill named {wanted:?}"))?;
    let prefix = format!("{id}/");
    let files: Files = files()
        .iter()
        .filter_map(|(p, b)| p.strip_prefix(&prefix).map(|rel| (rel.to_string(), b.to_vec())))
        .collect();
    Ok(Bundle {
        name: id.rsplit('/').next().unwrap_or(&id).to_string(),
        files,
        source: SOURCE_BUNDLED.into(),
        identifier: id,
        ..Default::default()
    })
}

/// Write the embedded skills to `<home>/bundled/skills` unless the copy there is current.
/// Returns true when it wrote them.
pub fn sync(paths: &Paths) -> std::io::Result<bool> {
    let target = bundled_dir(paths);
    let stamp = stamp_path(paths);
    if target.is_dir() && std::fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == digest()) {
        return Ok(false);
    }
    let parent = target.parent().map(Path::to_path_buf).unwrap_or_else(|| paths.home.clone());
    std::fs::create_dir_all(&parent)?;
    let staged = parent.join(format!(".skills-new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staged);
    for (relative, content) in files() {
        let path = staged.join(relative);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, content)?;
    }
    let previous = parent.join(format!(".skills-old-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&previous);
    if target.exists() {
        std::fs::rename(&target, &previous)?;
    }
    if let Err(e) = std::fs::rename(&staged, &target) {
        let _ = std::fs::rename(&previous, &target);
        let _ = std::fs::remove_dir_all(&staged);
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(&previous);
    clite_core::io::atomic_write(&stamp, digest().as_bytes())?;
    Ok(true)
}

fn frontmatter_field(text: &str, key: &str) -> String {
    super::hub::frontmatter(text)
        .and_then(|m| m.get(key).cloned())
        .map(|v| match v {
            serde_yaml::Value::String(s) => s,
            serde_yaml::Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default()
}

/// The index of the bundled skills, in the skill index format (source `bundled`), so a search
/// has something to answer with on a fresh install.
pub fn index() -> Value {
    let mut entries = Vec::new();
    for id in skill_ids() {
        let Ok(bundle) = fetch(&id) else { continue };
        let text =
            String::from_utf8_lossy(bundle.files.get("SKILL.md").map(Vec::as_slice).unwrap_or_default())
                .into_owned();
        let Ok((name, description, category, _, _)) =
            clite_tools::tools::skills::parse_skill(&text, Some(&bundle.name))
        else {
            continue;
        };
        let category =
            if category.is_empty() { id.split('/').next().unwrap_or("").to_string() } else { category };
        entries.push(json!({
            "name": name,
            "description": description,
            "category": category,
            "source": SOURCE_BUNDLED,
            "identifier": id,
            "version": frontmatter_field(&text, "version"),
            "hash": bundle_digest(&bundle.files),
        }));
    }
    json!({"version": super::hub::INDEX_VERSION, "skills": entries})
}
