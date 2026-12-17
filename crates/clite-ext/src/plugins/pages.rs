//! The dashboard page a plugin ships, and the files around it (port of `plugins/pages.py`).
//!
//! A plugin may declare a page in its manifest:
//!
//! ```yaml
//! dashboard:
//!   title: Deploy board
//!   page: dashboard/index.html
//! ```
//!
//! The server hands it out from **its own origin**: a second loopback listener on a port of its
//! own, started only when a loaded plugin has a page. A plugin's HTML and JS then run in a frame
//! that shares nothing with the dashboard: it cannot read the dashboard's DOM, its storage or
//! the session token, and the WebSocket it would need is refused by the origin check.
//!
//! What a page can read is the plugin's own files. [`resolve_asset`] is the only way from a URL
//! path to a file, and it refuses anything that leaves the plugin directory, any dotfile and any
//! suffix that is not a web asset. Opt-in still governs: only a loaded plugin has a page.

use std::path::{Path, PathBuf};

use clite_core::Paths;

use super::manager::list_plugins;

/// Suffixes the page listener hands out. Everything else is a 404, so a plugin's scripts, its
/// manifest and any secret kept next to them stay out of the browser.
pub const ASSET_SUFFIXES: [&str; 12] =
    ["html", "css", "js", "mjs", "json", "svg", "png", "jpg", "jpeg", "gif", "webp", "woff2"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardPage {
    pub plugin: String,
    pub title: String,
    /// The plugin's own directory: the root the page may read.
    pub directory: PathBuf,
    /// The page file's path inside it.
    pub entry: String,
}

impl DashboardPage {
    /// The page's path on the plugin origin. Plugin names are `[a-z0-9_-]`, so it needs no
    /// escaping.
    pub fn url_path(&self) -> String {
        format!("/{}/{}", self.plugin, self.entry)
    }

    /// The absolute URL for a frame, or "" when the listener is not running (`origin` empty).
    pub fn url(&self, origin: &str) -> String {
        let origin = origin.trim_end_matches('/');
        if origin.is_empty() { String::new() } else { format!("{origin}{}", self.url_path()) }
    }
}

/// The pages of the plugins loaded right now, in plugin order.
pub fn dashboard_pages(paths: &Paths, cwd: &Path) -> Vec<DashboardPage> {
    list_plugins(paths, cwd)
        .into_iter()
        .filter(|info| info.status == "loaded" && !info.manifest.dashboard_page.is_empty())
        .map(|info| DashboardPage {
            title: if info.manifest.dashboard_title.is_empty() {
                info.name().to_string()
            } else {
                info.manifest.dashboard_title.clone()
            },
            plugin: info.name().to_string(),
            directory: info.path.clone(),
            entry: info.manifest.dashboard_page.clone(),
        })
        .collect()
}

pub fn find_page(paths: &Paths, cwd: &Path, plugin: &str) -> Option<DashboardPage> {
    dashboard_pages(paths, cwd).into_iter().find(|page| page.plugin == plugin)
}

/// The file `relative` names inside the page's directory, or None when it is not one.
///
/// "" means the page's own entry. A path that climbs out (`..`), a symlink pointing outside,
/// a dotfile, and a suffix that is not a web asset are all None: the caller answers 404
/// without saying which it was.
pub fn resolve_asset(page: &DashboardPage, relative: &str) -> Option<PathBuf> {
    let relative = relative.replace('\\', "/");
    let relative = relative.trim_matches('/');
    let parts: Vec<&str> = relative.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.iter().any(|p| p.starts_with('.')) {
        return None;
    }
    let root = page.directory.canonicalize().ok()?;
    let wanted = if parts.is_empty() { page.entry.clone() } else { parts.join("/") };
    let candidate = page.directory.join(&wanted).canonicalize().ok()?;
    if candidate == root || !candidate.starts_with(&root) || !candidate.is_file() {
        return None;
    }
    let suffix = candidate.extension()?.to_str()?.to_ascii_lowercase();
    ASSET_SUFFIXES.contains(&suffix.as_str()).then_some(candidate)
}
