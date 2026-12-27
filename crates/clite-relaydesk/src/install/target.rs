//! Where RelayDesk is installed: this machine, or a machine of the `hosts` inventory reached
//! over SSH or WinRM. The installer only needs two things of it: run a script it wrote, with a
//! secret on stdin rather than on the command line, and put a file there.

use std::sync::Arc;

use clite_core::{CancellationToken, async_trait};
use clite_tools::environments::Remote;

/// Output kept from one installer script.
const MAX_OUTPUT_CHARS: usize = 64 * 1024;

/// What a script answered: its exit code and its output (stdout and stderr merged), redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub code: i32,
    pub output: String,
}

impl Ran {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// A machine to provision.
#[async_trait]
pub trait Target: Send + Sync {
    /// How the report names it: the host's name, or "this machine".
    fn label(&self) -> String;
    /// Whether it is this machine (where C-lite runs).
    fn is_local(&self) -> bool;
    /// Whether scripts for it are PowerShell (Windows) rather than `sh`.
    fn is_windows(&self) -> bool;
    /// Run `script`. On POSIX `input` is the script's stdin; on Windows it is
    /// `$global:CliteData`, base64. A secret travels this way, never in the script's text.
    async fn run(&self, script: &str, input: Option<&str>, timeout: u64) -> Ran;
    /// Put `bytes` at the absolute `path` there, through a temporary file beside it.
    async fn upload(&self, path: &str, bytes: Vec<u8>) -> Result<(), String>;
    /// Close the connection (once the install is over).
    fn close(&self) {}
}

fn redacted(code: i32, output: &str) -> Ran {
    Ran { code, output: clite_tools::gate::redact(output) }
}

// ── another machine ──────────────────────────────────────────────────────────────────────

/// A machine of the inventory, over the same SSH or WinRM transport as the `terminal` tool's
/// `host` argument (one connection for the whole install).
pub struct RemoteTarget {
    name: String,
    remote: Arc<Remote>,
    cancel: CancellationToken,
}

impl RemoteTarget {
    pub fn new(name: &str, remote: Remote, cancel: CancellationToken) -> RemoteTarget {
        RemoteTarget { name: name.to_string(), remote: Arc::new(remote), cancel }
    }
}

#[async_trait]
impl Target for RemoteTarget {
    fn label(&self) -> String {
        self.name.clone()
    }
    fn is_local(&self) -> bool {
        false
    }
    fn is_windows(&self) -> bool {
        self.remote.as_windows().is_some()
    }
    async fn run(&self, script: &str, input: Option<&str>, timeout: u64) -> Ran {
        let result = self.remote.run_script(script, input, timeout, MAX_OUTPUT_CHARS, &self.cancel).await;
        redacted(result.exit_code, &result.output)
    }
    async fn upload(&self, path: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.remote.upload(path, bytes).await.map_err(|e| clite_tools::gate::redact(&e))
    }
    fn close(&self) {
        let remote = self.remote.clone();
        // Closing an SSH master or a WinRM shell blocks; it must not hold up the runtime.
        std::thread::spawn(move || remote.cleanup());
    }
}

// ── this machine ─────────────────────────────────────────────────────────────────────────

/// The machine C-lite runs on: `sh` on Linux, PowerShell on Windows.
pub struct LocalTarget {
    cancel: CancellationToken,
}

impl LocalTarget {
    pub fn new(cancel: CancellationToken) -> LocalTarget {
        LocalTarget { cancel }
    }
}

#[async_trait]
impl Target for LocalTarget {
    fn label(&self) -> String {
        "this machine".into()
    }
    fn is_local(&self) -> bool {
        true
    }
    fn is_windows(&self) -> bool {
        cfg!(windows)
    }
    async fn run(&self, script: &str, input: Option<&str>, timeout: u64) -> Ran {
        use base64::Engine;
        use tokio::io::AsyncWriteExt;

        // A secret goes on stdin, never on a command line. On Windows the script goes there
        // too, with the secret in `$global:CliteData`; with `sh -c` the script (which holds no
        // secret) is the argument and stdin is the input alone.
        let (mut command, stdin) = if cfg!(windows) {
            let data = base64::engine::general_purpose::STANDARD.encode(input.unwrap_or_default());
            let mut c = tokio::process::Command::new("powershell.exe");
            c.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "-",
            ]);
            let text = format!(
                "$ProgressPreference='SilentlyContinue'\n$global:CliteData='{data}'\n$global:CliteExit=0\n\
                 {script}\nexit $global:CliteExit\n"
            );
            (c, text)
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(script);
            (c, input.map(|i| format!("{i}\n")).unwrap_or_default())
        };
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => return redacted(126, &format!("could not start the shell: {e}")),
        };
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(stdin.as_bytes()).await;
        }
        let waited = tokio::select! {
            out = child.wait_with_output() => out,
            _ = tokio::time::sleep(std::time::Duration::from_secs(timeout)) => {
                return redacted(124, &format!("timed out after {timeout}s"));
            }
            _ = self.cancel.cancelled() => return redacted(130, "interrupted"),
        };
        match waited {
            Ok(out) => {
                let mut text = String::from_utf8_lossy(&out.stdout).to_string();
                text.push_str(&String::from_utf8_lossy(&out.stderr));
                let text: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
                redacted(out.status.code().unwrap_or(1), &text)
            }
            Err(e) => redacted(126, &format!("the shell failed: {e}")),
        }
    }
    async fn upload(&self, path: &str, bytes: Vec<u8>) -> Result<(), String> {
        let path = std::path::PathBuf::from(path);
        tokio::task::spawn_blocking(move || {
            let dir = path.parent().ok_or("the path has no folder")?;
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let temp = dir.join(format!(".clite-upload-{}", std::process::id()));
            std::fs::write(&temp, &bytes).map_err(|e| format!("{}: {e}", temp.display()))?;
            std::fs::rename(&temp, &path).map_err(|e| {
                let _ = std::fs::remove_file(&temp);
                format!("{}: {e}", path.display())
            })
        })
        .await
        .map_err(|e| format!("the copy stopped: {e}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_script_reads_its_input_and_the_input_is_not_in_the_script() {
        let target = LocalTarget::new(CancellationToken::new());
        let ran = target
            .run("IFS= read -r secret; echo \"got ${#secret} chars\"; exit 3", Some("abc123"), 10)
            .await;
        assert_eq!(ran.code, 3);
        assert!(ran.output.contains("got 6 chars"), "{}", ran.output);
        let ran = target.run("echo plain", None, 10).await;
        assert_eq!((ran.code, ran.output.trim()), (0, "plain"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_upload_lands_whole_and_makes_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/relaydesk");
        let target = LocalTarget::new(CancellationToken::new());
        target.upload(&path.to_string_lossy(), b"binary".to_vec()).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"binary");
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_script_that_runs_too_long_is_stopped() {
        let target = LocalTarget::new(CancellationToken::new());
        let ran = target.run("sleep 5", None, 1).await;
        assert_eq!(ran.code, 124);
    }
}
