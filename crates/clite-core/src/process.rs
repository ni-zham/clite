//! Process helpers for the platforms without Unix process groups and signals.
//!
//! On Unix every command clite-rust starts leads its own process group, and stopping it signals
//! that group. Windows has neither: a command gets its own console process group instead (so the
//! console's Ctrl+C does not reach it), and stopping it ends its whole process tree.

/// `CREATE_NO_WINDOW`: a console program started this way opens no window of its own.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `CREATE_NEW_PROCESS_GROUP`: the console's Ctrl+C does not reach the new process, as a Unix
/// command in its own process group does not get the terminal's SIGINT.
#[cfg(windows)]
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// End `pid` and every process below it (`taskkill /T /F`). The caller must still hold the
/// child's handle, so the pid cannot have been reused; a process that already exited makes
/// taskkill fail, which is ignored.
#[cfg(windows)]
pub fn kill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    if pid == 0 {
        return;
    }
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}
