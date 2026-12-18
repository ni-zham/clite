//! Starting and stopping `clite-rust serve` for the app.
//!
//! The contract with `serve` (see `crates/clite-server/src/run.rs`):
//!
//! - the session token goes in the environment, never on the command line, so it does not
//!   show in a process listing;
//! - once listening, the server prints one line, `CLITE_BACKEND_READY port=<n>`, to stdout.
//!   With `--port 0` that line is how the app learns the port.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;

pub const READY_SENTINEL: &str = "CLITE_BACKEND_READY";
pub const TOKEN_ENV: &str = "CLITE_SESSION_TOKEN";
/// A full command line that replaces the `clite-rust` executable (development).
pub const BACKEND_ENV: &str = "CLITE_DESKTOP_BACKEND";
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(30);
const STDERR_LINES: usize = 40;
/// How long a stopped server gets to close its sessions before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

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

    /// Ask the server to stop (Ctrl-C, which it handles by closing its sessions; on Windows its
    /// process tree is ended), and kill it if it has not stopped after a few seconds.
    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        interrupt(&child);
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for RunningBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
fn interrupt(child: &Child) {
    let _ = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// A server started without a console gets no Ctrl-C on Windows: end it and everything it
/// started (tool commands, MCP servers) with `taskkill /T /F`, which a plain kill would leave.
#[cfg(windows)]
fn interrupt(child: &Child) {
    use std::os::windows::process::CommandExt;
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &child.id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(not(any(unix, windows)))]
fn interrupt(_child: &Child) {
    // No signal to send: `stop` kills it after the grace.
}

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
/// lines the server wrote to stderr.
pub fn start_backend(
    command: &BackendCommand,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<RunningBackend, String> {
    let token = create_token();
    let mut cmd = Command::new(&command.program);
    cmd.args(&command.args)
        .env(TOKEN_ENV, &token)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let program = command.program.to_string_lossy().to_string();
    let mut child = cmd.spawn().map_err(|e| format!("could not start the backend ({program}): {e}"))?;

    let stderr_lines = Arc::new(Mutex::new(VecDeque::new()));
    let stderr = child.stderr.take().expect("stderr is piped");
    let (stderr_tx, stderr_done) = mpsc::channel::<()>();
    {
        let lines = stderr_lines.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut lines = lines.lock().unwrap();
                lines.push_back(line);
                while lines.len() > STDERR_LINES {
                    lines.pop_front();
                }
            }
            let _ = stderr_tx.send(());
        });
    }
    let (tx, rx) = mpsc::channel();
    let stdout = child.stdout.take().expect("stdout is piped");
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut sent = false;
        // Keep reading after the ready line so the pipe never fills and stalls the server.
        while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
            if !sent && let Some(port) = parse_ready_line(&line) {
                let _ = tx.send(Some(port));
                sent = true;
            }
            line.clear();
        }
        if !sent {
            let _ = tx.send(None);
        }
    });

    let fail = |mut child: Child, message: String| -> String {
        let _ = child.kill();
        let _ = child.wait();
        // A grandchild may hold stderr open; what arrived within a moment is enough.
        let _ = stderr_done.recv_timeout(Duration::from_millis(500));
        let lines = stderr_lines.lock().unwrap();
        if lines.is_empty() {
            message
        } else {
            format!("{message}\n{}", lines.iter().cloned().collect::<Vec<_>>().join("\n"))
        }
    };
    match rx.recv_timeout(timeout) {
        Ok(Some(port)) => {
            let origin = format!("http://127.0.0.1:{port}");
            let url = dashboard_url(port, &token);
            Ok(RunningBackend { port, token, origin, url, child: Some(child) })
        }
        Ok(None) => {
            let code = child.wait().ok().and_then(|s| s.code());
            let code = code.map_or_else(|| "a signal".to_string(), |c| format!("code {c}"));
            Err(fail(child, format!("the backend exited with {code} before it was ready")))
        }
        Err(_) => Err(fail(child, format!("the backend did not become ready within {}s", timeout.as_secs()))),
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
            "printf '%s' \"${TOKEN_ENV}\" > '{}'; echo starting; echo 'CLITE_BACKEND_READY port=4321'; \
             trap 'exit 0' INT; while true; do sleep 0.05; done",
            seen.display()
        );
        let mut backend = start_backend(&sh(&script), None, Duration::from_secs(10)).unwrap();
        assert_eq!(backend.port, 4321);
        assert_eq!(backend.origin, "http://127.0.0.1:4321");
        assert!(backend.url.ends_with(&format!("#token={}", backend.token)));
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), backend.token);
        assert!(backend.is_running());
        let started = Instant::now();
        backend.stop();
        assert!(!backend.is_running());
        assert!(started.elapsed() < STOP_GRACE, "Ctrl-C should stop it without the kill");
    }

    #[cfg(unix)]
    #[test]
    fn a_backend_that_dies_or_hangs_says_why() {
        let died = start_backend(&sh("echo 'no provider set' >&2; exit 3"), None, Duration::from_secs(10))
            .unwrap_err();
        assert!(died.contains("exited with code 3"), "{died}");
        assert!(died.contains("no provider set"), "{died}");

        let hung =
            start_backend(&sh("echo waiting >&2; sleep 30"), None, Duration::from_millis(300)).unwrap_err();
        assert!(hung.contains("did not become ready"), "{hung}");
        assert!(hung.contains("waiting"), "{hung}");

        let missing = BackendCommand { program: "/nonexistent/clite-rust".into(), args: Vec::new() };
        let err = start_backend(&missing, None, Duration::from_secs(1)).unwrap_err();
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
