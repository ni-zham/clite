//! The configuration every unattended run (a cron job, an autonomous task) runs under (port of
//! `cron/sandbox.py`).
//!
//! `autonomy.terminal_backend: docker` puts the run's commands, `execute_code` and its file
//! tools in the strict sandbox (`clite-tools`' docker backend): a dedicated workspace
//! (`<home>/workspace`), no mount of clite's code, the agent's home or credentials, no
//! privileges to gain. Strictness is forced here, whatever `terminal.docker.strict` says,
//! because nobody watches these runs.
//!
//! `full` autonomy (nothing asks the operator) is only allowed inside that sandbox; without it
//! the loop runs as `auto` (see [`crate::settings::AutonomySettings::mode`]).
//!
//! clite-rust addition: the permission mode of an unattended run. Its commands go through the
//! same approval gate as an interactive session (the operator channel answers what the gate
//! would ask); `approvals.mode: plan` keeps it read-only, and bypass is never reachable,
//! because bypass only comes from a start flag and an unattended run has none.

use std::path::PathBuf;

use clite_core::approval::PermissionMode;
use clite_core::{Config, Paths};
use serde_yaml::Value;

/// `autonomy.terminal_backend` as configured.
pub fn terminal_backend(config: &Config) -> String {
    config.get_str("autonomy.terminal_backend").trim().to_string()
}

/// Whether unattended runs execute in the strict Docker sandbox.
pub fn sandboxed(config: &Config) -> bool {
    terminal_backend(config) == "docker"
}

/// The sandbox's working directory: `<home>/workspace`.
pub fn sandbox_workspace(paths: &Paths) -> PathBuf {
    paths.home.join("workspace")
}

/// A copy of `config` with the unattended sandbox applied.
pub fn unattended_config(paths: &Paths, config: &Config) -> Config {
    let mut result = config.clone();
    let backend = terminal_backend(config);
    if !backend.is_empty() {
        result.set("terminal.backend", Value::from(backend.clone()));
        if backend == "docker" {
            result.set("terminal.docker.strict", Value::from(true));
            result.set("terminal.cwd", Value::from(sandbox_workspace(paths).to_string_lossy().into_owned()));
        }
    }
    result
}

/// The working directory an unattended run starts in: the sandbox workspace when sandboxed
/// (whatever the caller asked for), else `requested`.
pub fn unattended_cwd(paths: &Paths, config: &Config, requested: Option<PathBuf>) -> Option<PathBuf> {
    if sandboxed(config) {
        let workspace = sandbox_workspace(paths);
        let _ = std::fs::create_dir_all(&workspace);
        return Some(workspace);
    }
    requested
}

/// The permission mode an unattended run starts in: `approvals.mode` from the config, never
/// bypass. `plan` stays plan (read only); everything the gate would ask goes to the run's
/// approver (the operator channel, or nobody).
pub fn unattended_mode(config: &Config) -> PermissionMode {
    match PermissionMode::from_setting(&config.get_str("approvals.mode")) {
        PermissionMode::Bypass => PermissionMode::Normal,
        mode => mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(yaml: &str) -> (tempfile::TempDir, Paths, Config) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        std::fs::write(paths.config_file(), yaml).unwrap();
        let config = Config::load(&paths.config_file()).unwrap();
        (dir, paths, config)
    }

    #[test]
    fn unattended_runs_get_the_strict_sandbox_whatever_the_settings() {
        let (_d, paths, config) = home(
            "autonomy:\n  terminal_backend: docker\nterminal:\n  docker:\n    image: python:3.12-slim\n    strict: false\n",
        );
        assert!(sandboxed(&config));
        let c = unattended_config(&paths, &config);
        assert_eq!(c.get_str("terminal.backend"), "docker");
        assert!(c.get_bool("terminal.docker.strict", false));
        assert_eq!(c.get_str("terminal.docker.image"), "python:3.12-slim");
        assert_eq!(PathBuf::from(c.get_str("terminal.cwd")), paths.home.join("workspace"));
        let cwd = unattended_cwd(&paths, &config, Some(PathBuf::from("/somewhere/else"))).unwrap();
        assert_eq!(cwd, paths.home.join("workspace"));
        assert!(cwd.is_dir());
    }

    #[test]
    fn without_a_backend_the_config_is_unchanged() {
        let (_d, paths, config) = home("terminal:\n  backend: local\n");
        assert!(!sandboxed(&config));
        let c = unattended_config(&paths, &config);
        assert_eq!(c.get_str("terminal.backend"), "local");
        assert_eq!(c.get_str("terminal.cwd"), config.get_str("terminal.cwd"));
        assert_eq!(unattended_cwd(&paths, &config, Some("/x".into())), Some(PathBuf::from("/x")));
        let (_d, paths, config) = home("autonomy:\n  terminal_backend: ssh\n");
        assert_eq!(unattended_config(&paths, &config).get_str("terminal.backend"), "ssh");
        assert!(!unattended_config(&paths, &config).get_bool("terminal.docker.strict", false));
    }

    #[test]
    fn unattended_runs_keep_plan_mode_and_never_bypass() {
        let (_d, _p, config) = home("approvals:\n  mode: plan\n");
        assert_eq!(unattended_mode(&config), PermissionMode::Plan);
        for setting in ["bypass", "yolo", "off", "nonsense", ""] {
            let (_d, _p, config) = home(&format!("approvals:\n  mode: '{setting}'\n"));
            assert_eq!(unattended_mode(&config), PermissionMode::Normal, "{setting}");
        }
        let (_d, _p, config) = home("approvals:\n  mode: auto\n");
        assert_eq!(unattended_mode(&config), PermissionMode::Auto);
    }
}
