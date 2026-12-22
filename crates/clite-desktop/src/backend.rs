//! Starting and stopping `clite-rust serve` for the app.
//!
//! The contract with `serve` (see `crates/clite-server/src/run.rs`):
//!
//! - the session token goes in the environment, never on the command line, so it does not
//!   show in a process listing;
//! - once listening, the server prints one line, `CLITE_BACKEND_READY port=<n>`, to stdout.
//!   With `--port 0` that line is how the app learns the port;
//! - it stops when its standard input closes, which happens too when the app dies.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;

pub const READY_SENTINEL: &str = "CLITE_BACKEND_READY";
pub const TOKEN_ENV: &str = "CLITE_SESSION_TOKEN";
/// Tells the server to stop when its standard input closes.
pub const UNTIL_STDIN_ENV: &str = "CLITE_SERVE_UNTIL_STDIN_CLOSES";
/// A full command line that replaces the `clite-rust` executable (development).
pub const BACKEND_ENV: &str = "CLITE_DESKTOP_BACKEND";
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(30);
const STDERR_LINES: usize = 40;
/// How long a stopped server gets before it is killed: it gives the turns that run 15 seconds
/// to end their commands and store what they did. A server without any ends at once.
const STOP_GRACE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);

#[cfg(windows)]
const CLI_NAME: &str = "clite-rust.exe";
#[cfg(not(windows))]
const CLI_NAME: &str = "clite-rust";

/// A program and its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct BackendCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// The port from a ready line, or None for any other line.
pub fn parse_ready_line(line: &str) -> Option<u16> {
    let port = line.trim_end().strip_prefix(READY_SENTINEL)?.strip_prefix(" port=")?;
    if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port.parse::<u16>().ok().filter(|p| *p > 0)
}

/// 32 random bytes, URL-safe: a token for this run only.
pub fn create_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("the OS random source failed");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The dashboard with the token in the fragment, which never reaches a server or a log.
pub fn dashboard_url(port: u16, token: &str) -> String {
    format!("http://127.0.0.1:{port}/#token={}", percent_encode(token))
}

/// How to run the CLI itself (no subcommand): `CLITE_DESKTOP_BACKEND` when set, else
/// `clite-rust` next to this executable, else `clite-rust` from PATH.
pub fn resolve_cli_command(override_line: Option<&str>, exe_dir: Option<&Path>) -> BackendCommand {
    if let Some(line) = override_line.map(str::trim).filter(|l| !l.is_empty()) {
        let mut words = line.split_whitespace().map(OsString::from);
        let program = words.next().unwrap_or_else(|| CLI_NAME.into());
        return BackendCommand { program, args: words.collect() };
    }
    let beside = exe_dir.map(|d| d.join(CLI_NAME)).filter(|p| p.is_file());
    BackendCommand {
        program: beside.map_or_else(|| CLI_NAME.into(), PathBuf::into_os_string),
        args: Vec::new(),
    }
}

/// `serve` on a free loopback port, for one profile (`None`: the default one).
pub fn serve_command(cli: BackendCommand, profile: Option<&str>) -> BackendCommand {
    let mut args = cli.args;
    if let Some(profile) = profile.filter(|p| !p.is_empty()) {
        args.extend(["--profile".into(), profile.into()]);
    }
    args.extend(["serve", "--host", "127.0.0.1", "--port", "0"].map(OsString::from));
    BackendCommand { program: cli.program, args }
}

/// The command this app runs, from its environment and location.
pub fn default_command(profile: Option<&str>) -> BackendCommand {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    serve_command(
        resolve_cli_command(std::env::var(BACKEND_ENV).ok().as_deref(), exe_dir.as_deref()),
        profile,
    )
}

/// A server that printed its ready line.
#[derive(Debug)]
pub struct RunningBackend {
    pub port: u16,
    pub token: String,
    /// `http://127.0.0.1:<port>`
    pub origin: String,
    /// The dashboard, token included.
    pub url: String,
    child: Option<Child>,
}

impl RunningBackend {
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Whether the server is still running.
    pub fn is_running(&mut self) -> bool {
        self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Stop the server and wait until it is gone.
    pub fn stop(&mut self) {
        if let Some(child) = self.child.take() {
            end(child);
        }
    }
}

impl Drop for RunningBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The server of the window: its start and its stop come from different threads, and the user may
/// close the window before it is up.
#[derive(Debug, Default)]
pub struct Backend {
    leaving: AtomicBool,
    /// Locked for as long as the start takes, so that a stop waits for its end.
    running: Mutex<Option<RunningBackend>>,
}

/// Where the server answers.
#[derive(Debug, Clone, PartialEq)]
pub struct Address {
    pub origin: String,
    pub token: String,
    pub url: String,
}

impl Backend {
    /// [`start_backend`], given up when [`Backend::stop`] is called.
    pub fn start(
        &self,
        command: &BackendCommand,
        cwd: Option<&Path>,
        timeout: Duration,
    ) -> Result<Address, String> {
        let mut running = self.running.lock().unwrap();
        let server = start_backend(command, cwd, timeout, &self.leaving)?;
        let address =
            Address { origin: server.origin.clone(), token: server.token.clone(), url: server.url.clone() };
        *running = Some(server);
        Ok(address)
    }

    /// Stop the server, also one that is still starting, and wait until it is gone.
    pub fn stop(&self) {
        self.leaving.store(true, Ordering::SeqCst);
        if let Some(mut server) = self.running.lock().unwrap().take() {
            server.stop();
        }
    }
}

/// Ask `child` to stop, which it does by closing its sessions, and kill it when it does not.
fn end(mut child: Child) {
    // Once it is known to be over, its id may name another process.
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    ask_to_stop(&mut child);
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(POLL);
    }
    kill_tree(&child);
    let _ = child.kill();
    let _ = child.wait();
}

/// SIGTERM. Not Ctrl-C's signal: a program started in the background of a script ignores that
/// one, and so does all it starts.
#[cfg(unix)]
fn ask_to_stop(child: &mut Child) {
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Without a console there is no signal to send; the closed standard input says it.
#[cfg(not(unix))]
fn ask_to_stop(child: &mut Child) {
    drop(child.stdin.take());
}

/// End the server and everything it started (tool commands, MCP servers), which a plain kill
/// would leave.
#[cfg(windows)]
fn kill_tree(child: &Child) {
    use std::os::windows::process::CommandExt;
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &child.id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(not(windows))]
fn kill_tree(_child: &Child) {}

/// `CREATE_NO_WINDOW`: the server and the commands it runs share a console that has no
/// window, so none flashes up beside the app.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The origin the backend serves plugin dashboard pages from, read from its
/// `/api/plugin-pages`; None when no plugin has a page or the backend does not answer.
///
/// The window lets frames load from there (see [`crate::policy::decide_navigation_with`]):
/// the webview's navigation check cannot tell a frame from the window itself.
pub fn plugin_page_origin(backend_origin: &str, token: &str) -> Option<String> {
    use std::io::{Read, Write};
    let authority = backend_origin.strip_prefix("http://")?;
    let address = std::net::ToSocketAddrs::to_socket_addrs(authority).ok()?.next()?;
    let mut stream = std::net::TcpStream::connect_timeout(&address, PAGES_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(PAGES_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(PAGES_TIMEOUT)).ok()?;
    let request = format!(
        "GET /api/plugin-pages HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {token}\r\n\
         Accept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = Vec::new();
    stream.take(1 << 20).read_to_end(&mut answer).ok()?;
    let answer = String::from_utf8_lossy(&answer);
    let (head, body) = answer.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") {
        return None;
    }
    let pages: serde_json::Value = serde_json::from_str(body).ok()?;
    pages["plugins"]
        .as_array()?
        .iter()
        .filter_map(|page| page["url"].as_str())
        .find_map(crate::policy::origin_of)
        .filter(|origin| *origin != crate::policy::origin_of(backend_origin).unwrap_or_default())
}

/// How long the window waits for `/api/plugin-pages`.
const PAGES_TIMEOUT: Duration = Duration::from_secs(2);

/// Start the server and wait for its ready line. On failure the message carries the last
/// lines the server wrote to stderr. Given up as soon as `leaving` is set.
pub fn start_backend(
    command: &BackendCommand,
    cwd: Option<&Path>,
    timeout: Duration,
    leaving: &AtomicBool,
) -> Result<RunningBackend, String> {
    let gone = || "the app was closed before the backend was ready".to_string();
    if leaving.load(Ordering::SeqCst) {
        return Err(gone());
    }
    let token = create_token();
    let mut cmd = Command::new(&command.program);
    // The write end of its standard input is ours, and closes with us however we end.
    cmd.args(&command.args)
        .env(TOKEN_ENV, &token)
        .env(UNTIL_STDIN_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    // Ctrl-C in our terminal is for us: we stop the server then. Asked twice, it would not take
    // the time to close its sessions.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
    let program = command.program.to_string_lossy().to_string();
    let mut child = cmd.spawn().map_err(|e| format!("could not start the backend ({program}): {e}"))?;

    let stderr_lines = Arc::new(Mutex::new(VecDeque::new()));
    let stderr = child.stderr.take().expect("stderr is piped");
    let (stderr_tx, stderr_done) = mpsc::channel::<()>();
    {
        let lines = stderr_lines.clone();
        std::thread::spawn(move || {
            each_line(stderr, |line| {
                let mut lines = lines.lock().unwrap();
                lines.push_back(line.trim_end().to_string());
                while lines.len() > STDERR_LINES {
                    lines.pop_front();
                }
            });
            let _ = stderr_tx.send(());
        });
    }
    let (tx, ready) = mpsc::channel();
    let stdout = child.stdout.take().expect("stdout is piped");
    std::thread::spawn(move || {
        each_line(stdout, |line| {
            if let Some(port) = parse_ready_line(line) {
                let _ = tx.send(port);
            }
        })
    });

    let deadline = Instant::now() + timeout;
    let why = loop {
        if leaving.load(Ordering::SeqCst) {
            break gone();
        }
        match ready.recv_timeout(POLL) {
            Ok(port) => {
                let origin = format!("http://127.0.0.1:{port}");
                let url = dashboard_url(port, &token);
                return Ok(RunningBackend { port, token, origin, url, child: Some(child) });
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(RecvTimeoutError::Timeout) => {
                break format!("the backend did not become ready within {}s", timeout.as_secs());
            }
            // It closed its output: it is ending, or it will not say its port any more.
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(POLL);
                break match child.try_wait() {
                    Ok(Some(status)) => match status.code() {
                        Some(code) => format!("the backend exited with code {code} before it was ready"),
                        None => "the backend exited with a signal before it was ready".to_string(),
                    },
                    _ => "the backend closed its output before it was ready".to_string(),
                };
            }
        }
    };
    end(child);
    // A grandchild may hold stderr open; what arrived within a moment is enough.
    let _ = stderr_done.recv_timeout(Duration::from_millis(500));
    let said = stderr_lines.lock().unwrap().iter().cloned().collect::<Vec<String>>().join("\n");
    Err(if said.is_empty() { why } else { format!("{why}\n{said}") })
}

/// Hand every line of `output` to `see` until it closes. Whatever is in it, it is read to the
/// end: a pipe that nobody reads fills up and stalls the server.
fn each_line(output: impl Read, mut see: impl FnMut(&str)) {
    let mut reader = BufReader::new(output);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        see(&String::from_utf8_lossy(&line));
        line.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_lines_give_the_port_and_nothing_else_does() {
        assert_eq!(parse_ready_line("CLITE_BACKEND_READY port=43123\n"), Some(43123));
        assert_eq!(parse_ready_line("CLITE_BACKEND_READY port=1"), Some(1));
        for line in [
            "CLITE_BACKEND_READY port=0",
            "CLITE_BACKEND_READY port=65536",
            "CLITE_BACKEND_READY port=123456",
            "CLITE_BACKEND_READY port=",
            "CLITE_BACKEND_READY port=12a",
            "  CLITE_BACKEND_READY port=5",
            "serving on http://127.0.0.1:5",
        ] {
            assert_eq!(parse_ready_line(line), None, "{line}");
        }
    }

    #[test]
    fn tokens_are_fresh_and_ride_in_the_fragment() {
        let (a, b) = (create_token(), create_token());
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
        assert_eq!(dashboard_url(5, "a+b/c"), "http://127.0.0.1:5/#token=a%2Bb%2Fc");
        assert_eq!(dashboard_url(5, &a), format!("http://127.0.0.1:5/#token={a}"));
    }

    #[test]
    fn the_command_prefers_the_override_then_the_binary_beside_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let none = resolve_cli_command(None, Some(dir.path()));
        assert_eq!(none.program, OsString::from(CLI_NAME));
        std::fs::write(dir.path().join(CLI_NAME), "").unwrap();
        let beside = resolve_cli_command(Some("  "), Some(dir.path()));
        assert_eq!(beside.program, dir.path().join(CLI_NAME).into_os_string());
        let dev = resolve_cli_command(Some("cargo run -q -p clite-cli --"), Some(dir.path()));
        assert_eq!(dev.program, OsString::from("cargo"));
        let serve = serve_command(dev, Some("work"));
        let args: Vec<String> = serve.args.iter().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(
            args,
            [
                "run",
                "-q",
                "-p",
                "clite-cli",
                "--",
                "--profile",
                "work",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "0"
            ]
        );
        assert!(!args.iter().any(|a| a.contains("token")), "the token never goes on the command line");
    }

    /// Nobody closes the app.
    #[cfg(unix)]
    static STAYS: AtomicBool = AtomicBool::new(false);

    #[cfg(unix)]
    fn sh(script: &str) -> BackendCommand {
        BackendCommand { program: "sh".into(), args: vec!["-c".into(), script.into()] }
    }

    #[cfg(unix)]
    #[test]
    fn a_backend_that_prints_its_port_is_running_until_stopped() {
        // The token arrives in the environment; the fake server writes it where the test can see.
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("token");
        let script = format!(
            "trap 'echo asked > \"$0.end\"; exit 0' TERM; printf '%s' \"${TOKEN_ENV}\" > \"$0\"; \
             echo starting; echo 'CLITE_BACKEND_READY port=4321'; while true; do sleep 0.05; done"
        );
        let mut command = sh(&script);
        command.args.push(seen.clone().into());
        let mut backend = start_backend(&command, None, Duration::from_secs(10), &STAYS).unwrap();
        assert_eq!(backend.port, 4321);
        assert_eq!(backend.origin, "http://127.0.0.1:4321");
        assert!(backend.url.ends_with(&format!("#token={}", backend.token)));
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), backend.token);
        assert!(backend.is_running());
        let started = Instant::now();
        backend.stop();
        assert!(!backend.is_running());
        assert!(started.elapsed() < STOP_GRACE, "it should stop without the kill");
        assert!(dir.path().join("token.end").exists(), "it was asked");
    }

    #[cfg(unix)]
    #[test]
    fn closing_the_app_stops_a_backend_that_is_still_starting() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let mut command = sh("echo $$ > \"$0.new\"; mv \"$0.new\" \"$0\"; exec sleep 60");
        command.args.push(pid.clone().into());
        let backend = Arc::new(Backend::default());
        let start = {
            let backend = backend.clone();
            std::thread::spawn(move || backend.start(&command, None, Duration::from_secs(60)))
        };
        while !pid.exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
        backend.stop();
        let pid = std::fs::read_to_string(&pid).unwrap();
        let alive = Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap();
        assert!(!alive.success(), "nothing is left behind");
        assert!(start.join().unwrap().unwrap_err().contains("closed before"));
        // A start after the stop starts nothing.
        let err = backend.start(&sh("exit 1"), None, Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("closed before"), "{err}");
    }

    /// The server's output is read to the end, whatever bytes it holds: nobody else empties it.
    #[cfg(unix)]
    #[test]
    fn output_that_is_not_text_does_not_stall_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        let mut command =
            sh("printf '\\377\\n' >&2; printf '\\377\\n'; echo 'CLITE_BACKEND_READY port=4321'; \
             head -c 300000 /dev/zero >&2; head -c 300000 /dev/zero; touch \"$0\"; exec sleep 60");
        command.args.push(done.clone().into());
        let mut backend = start_backend(&command, None, Duration::from_secs(10), &STAYS).unwrap();
        let since = Instant::now();
        while !done.exists() && since.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done.exists(), "it could not write any more");
        backend.stop();
    }

    #[cfg(unix)]
    #[test]
    fn a_backend_that_dies_or_hangs_says_why() {
        let died = sh("echo 'no provider set' >&2; exit 3");
        let died = start_backend(&died, None, Duration::from_secs(10), &STAYS).unwrap_err();
        assert!(died.contains("exited with code 3"), "{died}");
        assert!(died.contains("no provider set"), "{died}");

        let hung = sh("echo waiting >&2; exec sleep 30");
        let hung = start_backend(&hung, None, Duration::from_millis(300), &STAYS).unwrap_err();
        assert!(hung.contains("did not become ready"), "{hung}");
        assert!(hung.contains("waiting"), "{hung}");

        let missing = BackendCommand { program: "/nonexistent/clite-rust".into(), args: Vec::new() };
        let err = start_backend(&missing, None, Duration::from_secs(1), &STAYS).unwrap_err();
        assert!(err.contains("could not start the backend"), "{err}");
    }

    #[test]
    fn the_plugin_page_origin_is_read_from_the_backend() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for body in [
                r#"{"plugins":[{"name":"board","title":"Board","url":"http://127.0.0.1:5123/board/index.html"}]}"#,
                r#"{"plugins":[{"name":"board","title":"Board","url":""}]}"#,
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 1024];
                let n = stream.read(&mut request).unwrap();
                seen.push(String::from_utf8_lossy(&request[..n]).into_owned());
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(answer.as_bytes()).unwrap();
            }
            seen
        });
        assert_eq!(plugin_page_origin(&backend, "fake-token-not-real"), Some("http://127.0.0.1:5123".into()));
        assert_eq!(plugin_page_origin(&backend, "fake-token-not-real"), None, "no listener, no origin");
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("GET /api/plugin-pages HTTP/1.1\r\n"));
        assert!(seen[0].contains("Authorization: Bearer fake-token-not-real\r\n"));
        assert_eq!(plugin_page_origin("http://127.0.0.1:1", "t"), None, "nobody there");
    }
}
