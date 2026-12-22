//! Processes: being asked to stop, and running other programs.
//!
//! On Unix every command clite-rust starts leads its own process group, and stopping it signals
//! that group. Windows has neither: a command gets its own console process group instead (so the
//! console's Ctrl+C does not reach it), and stopping it ends its whole process tree.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

/// How long after a program ended its last output is waited for. It is at its end at once,
/// unless something the program left running still holds it open.
const LAST_OUTPUT: Duration = Duration::from_secs(2);
/// A program that writes more than this is ended.
const MAX_OUTPUT: usize = 64 * 1024 * 1024;

/// This program's file. It is asked for at the start and remembered: once an update has put
/// another file in its place, Linux names the old one, `<path> (deleted)`.
pub fn own_program() -> io::Result<PathBuf> {
    static OWN: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = OWN.get() {
        return Ok(path.clone());
    }
    let path = std::env::current_exe()?;
    Ok(OWN.get_or_init(|| path).clone())
}

/// Wait until this process is asked to stop: Ctrl+C, or SIGTERM where there is one (what a
/// service manager and `kill` send).
pub async fn stop_requested() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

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

/// Let `command` lead its own process group: it can be ended with everything it started, and
/// the terminal's Ctrl+C does not reach it.
pub fn own_group(command: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, CREATE_NEW_PROCESS_GROUP);
}

/// Ask the process group `pid` leads to end or, with `force`, end it. The leader must not have
/// been waited for long ago: its number could be another program's by now.
pub fn kill_group(pid: u32, force: bool) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    // SAFETY: killpg only sends a signal; a group that is gone fails with ESRCH, which is ignored.
    unsafe {
        libc::killpg(pid as libc::pid_t, if force { libc::SIGKILL } else { libc::SIGTERM });
    }
    // Windows has no process-group signals, and no gentle stop for a console program.
    #[cfg(windows)]
    kill_tree(pid);
    #[cfg(not(unix))]
    let _ = force;
}

/// Ends the process group `pid` leads when dropped, unless it was let go.
#[derive(Debug)]
pub struct EndGroup(u32);

impl EndGroup {
    pub fn new(pid: u32) -> Self {
        EndGroup(pid)
    }

    /// The program ended by itself; what it left running goes on.
    pub fn let_go(&mut self) {
        self.0 = 0;
    }
}

impl Drop for EndGroup {
    fn drop(&mut self) {
        kill_group(self.0, true);
    }
}

/// Start `command`. A program file written a moment ago can still be open in a process that
/// another thread is just starting, and the system refuses it then ("text file busy"): that is
/// over in milliseconds, so it is tried again.
pub fn start(command: &mut Command) -> io::Result<Child> {
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        match command.spawn() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(5));
            }
            started => return started,
        }
    }
}

/// How a program ended, and what it wrote.
#[derive(Debug, Default)]
pub struct Finished {
    /// `None`: it was ended, at the time limit or because nobody waited for it any more.
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Finished {
    pub fn success(&self) -> bool {
        self.status.is_some_and(|s| s.success())
    }
}

/// Run `command` to its end, feed it `input` and collect what it writes. After `limit` it is
/// ended with everything it started. A program it leaves running in the background goes on and
/// holds nothing up.
pub fn run(command: &mut Command, input: Option<Vec<u8>>, limit: Duration) -> io::Result<Finished> {
    run_until(command, input, limit, &CancellationToken::new())
}

/// [`run`], which also ends the program when `stop` fires.
pub fn run_until(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limit: Duration,
    stop: &CancellationToken,
) -> io::Result<Finished> {
    own_group(command);
    command
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let deadline = Instant::now() + limit;
    let mut child = start(command)?;
    let result = attend(&mut child, input, deadline, stop);
    if !matches!(&result, Ok(finished) if finished.status.is_some()) {
        end(&mut child);
    }
    result
}

/// Wait for `child` until `deadline`; the caller ends one that has not ended by then.
fn attend(
    child: &mut Child,
    input: Option<Vec<u8>>,
    deadline: Instant,
    stop: &CancellationToken,
) -> io::Result<Finished> {
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        // On its own thread: a program that does not read its input must not hold up the limit.
        std::thread::Builder::new().name("program-input".into()).spawn(move || {
            let _ = pipe.write_all(&input);
        })?;
    }
    let stdout = child.stdout.take().map(Output::read).transpose()?;
    let stderr = child.stderr.take().map(Output::read).transpose()?;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if stop.is_cancelled() || Instant::now() >= deadline {
            end(child);
            break None;
        }
        if [&stdout, &stderr].into_iter().flatten().any(Output::too_long) {
            return Err(io::Error::other(format!("it wrote more than {} MB", MAX_OUTPUT >> 20)));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    };
    let until = Instant::now() + LAST_OUTPUT;
    let written = |output: Option<Output>| output.map(|o| o.take(until)).unwrap_or_default();
    Ok(Finished { status, stdout: written(stdout), stderr: written(stderr) })
}

/// End `child` and everything in its group.
fn end(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    kill_group(child.id(), true);
    let _ = child.kill();
    // One that is stuck in the system (a dead network drive) ends when it can.
    let until = Instant::now() + LAST_OUTPUT;
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What a program writes to one of its pipes, read on a thread of its own.
struct Output {
    text: Arc<Mutex<Vec<u8>>>,
    /// Closed when the pipe is at its end.
    ended: mpsc::Receiver<()>,
}

impl Output {
    fn read(mut pipe: impl Read + Send + 'static) -> io::Result<Output> {
        let text = Arc::new(Mutex::new(Vec::new()));
        let (end, ended) = mpsc::channel();
        let into = Arc::downgrade(&text);
        std::thread::Builder::new().name("program-output".into()).spawn(move || {
            let _end = end;
            let mut chunk = [0u8; 16 * 1024];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    // Read on when nobody wants it any more: closing the pipe would end the
                    // program at its next word.
                    Ok(n) => {
                        if let Some(text) = into.upgrade() {
                            text.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&chunk[..n]);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        })?;
        Ok(Output { text, ended })
    }

    fn too_long(&self) -> bool {
        self.text.lock().unwrap_or_else(|p| p.into_inner()).len() > MAX_OUTPUT
    }

    /// Everything written, or what came until `until`.
    fn take(self, until: Instant) -> Vec<u8> {
        let _ = self.ended.recv_timeout(until.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *self.text.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

/// [`run`] for async code. Dropping the future ends the program.
pub async fn run_async(
    mut command: Command,
    input: Option<Vec<u8>>,
    limit: Duration,
) -> io::Result<Finished> {
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let _stop_when_dropped = stop.drop_guard();
    tokio::task::spawn_blocking(move || run_until(&mut command, input, limit, &stopped))
        .await
        .map_err(io::Error::other)?
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    fn run_sh(script: &str, input: Option<&str>, limit: f64) -> Finished {
        let input = input.map(|i| i.as_bytes().to_vec());
        run(&mut sh(script), input, crate::seconds(limit)).unwrap()
    }

    fn alive(pid: i32) -> bool {
        // A process that ended and was not collected yet does not count.
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        !state.is_empty() && !state.contains(") Z ")
    }

    /// The process number a program printed.
    fn pid(text: &[u8]) -> i32 {
        String::from_utf8_lossy(text).trim().parse().unwrap()
    }

    fn gone(pid: i32) -> bool {
        (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            !alive(pid)
        })
    }

    #[test]
    fn a_program_gets_its_input_and_both_outputs_come_back() {
        let done = run_sh("cat; echo note >&2; exit 3", Some("hello"), 20.0);
        assert_eq!(done.stdout, b"hello");
        assert_eq!(done.stderr, b"note\n");
        assert_eq!(done.status.unwrap().code(), Some(3));
        assert!(!done.success());
        // More than a pipe holds, both ways, by a program that never reads its input.
        let done = run_sh("head -c 300000 /dev/zero", Some(&"x".repeat(300_000)), 20.0);
        assert_eq!(done.stdout.len(), 300_000);
        assert!(done.success());
    }

    #[test]
    fn a_program_over_its_limit_is_ended_with_everything_it_started() {
        let started = Instant::now();
        let done = run_sh("sleep 60 & echo $!; wait", None, 0.3);
        assert!(done.status.is_none());
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
        assert!(gone(pid(&done.stdout)), "the command it started still runs");
    }

    #[test]
    fn what_a_program_leaves_running_goes_on_and_holds_nothing_up() {
        // It keeps the output open and writes to it after everybody stopped listening.
        let started = Instant::now();
        let done = run_sh("(sleep 3; echo late; sleep 60) & echo $!", None, 30.0);
        assert!(done.success());
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
        let left = pid(&done.stdout);
        std::thread::sleep(Duration::from_secs(2));
        assert!(alive(left), "it was ended by the closed output");
        // SAFETY: ends the group this test started.
        unsafe { libc::kill(left, libc::SIGKILL) };
    }

    #[tokio::test]
    async fn dropping_the_future_ends_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let script = format!("echo $$ > {}; sleep 60", file.display());
        let running = tokio::spawn(run_async(sh(&script), None, Duration::from_secs(60)));
        let mut id = String::new();
        while id.trim().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            id = std::fs::read_to_string(&file).unwrap_or_default();
        }
        running.abort();
        let _ = running.await;
        let id = pid(id.as_bytes());
        assert!(tokio::task::spawn_blocking(move || gone(id)).await.unwrap());
    }

    #[test]
    fn a_program_file_still_open_for_writing_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"#!/bin/sh\necho ran\n").unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o755)).unwrap();
        // As a process just being started by another thread holds it for a moment.
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(file);
        });
        let done = run(&mut Command::new(&path), None, Duration::from_secs(20)).unwrap();
        assert_eq!(done.stdout, b"ran\n");
        closing.join().unwrap();
    }
}
