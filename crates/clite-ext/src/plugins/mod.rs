//! Plugins and shell hooks (port of `plugins/manifest.py`, `manager.py`, `hub.py` and
//! `shell_hooks.py`). Both register on the hook bus of [`clite_core::hooks`].

pub mod discoverers;
pub mod hub;
pub mod manager;
pub mod manifest;
pub mod pages;
pub mod shell_hooks;

pub use manager::{
    CheckReport, PluginInfo, check_plugin, discover, ensure_loaded, install_plugin, list_plugins, load_all,
    new_plugin, pending_shell_hooks, plugin_skill_dirs, plugins_dir, remove_plugin, set_plugin_enabled,
};
pub use manifest::{ManifestError, PluginManifest, load_manifest, parse_manifest, validate_plugin_name};
pub use pages::{DashboardPage, dashboard_pages, find_page, resolve_asset};
pub use shell_hooks::{
    HookRun, ShellHook, approve_hooks, configured_hooks, evaluate, is_approved, register_shell_hooks,
    revoke_hooks, run_hook,
};

#[cfg(test)]
mod hub_tests;
#[cfg(test)]
mod tests;
