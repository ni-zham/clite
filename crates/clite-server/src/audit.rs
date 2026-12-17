//! The audit trail of a reachable server (port of `server/audit.py`).
//!
//! One line per event, appended to `<home>/logs/audit.log`: who connected, with which named
//! token, and which dangerous command a person approved. It never holds a token value, only
//! the name it belongs to. Off with `server.audit_log: false`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug)]
pub struct Audit {
    path: Option<PathBuf>,
    lock: Mutex<()>,
}

impl Audit {
    pub fn new(path: Option<PathBuf>) -> Self {
        Audit { path, lock: Mutex::new(()) }
    }
    pub fn off() -> Self {
        Audit::new(None)
    }
    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    /// Append one line. Never fails: a broken audit write must not fail a request.
    pub fn record(&self, event: &str, fields: &[(&str, &str)]) {
        let Some(path) = &self.path else { return };
        let mut line = format!("{} {event}", chrono::Local::now().format("%Y-%m-%dT%H:%M:%S"));
        for (key, value) in fields {
            if value.is_empty() {
                continue;
            }
            let clean: String = value.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
            line.push_str(&format!(" {key}={clean}"));
        }
        line.push('\n');
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let written = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(path)?.write_all(line.as_bytes())
        })();
        if let Err(e) = written {
            tracing::warn!("could not write the audit log: {e}");
        }
    }
}
