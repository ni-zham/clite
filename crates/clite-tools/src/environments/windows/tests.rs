//! Windows machines: the path rules, the scripts' framing, and the terminal and file tools
//! end to end against the mock WinRM host (`winrm::mock`), which keeps its files in memory.

use std::sync::Arc;

use clite_core::{ApprovalChoice, ApprovalRequest, Approver, Config, Paths, Tool, ToolContext};
use serde_json::{Value, json};

use super::*;
use crate::environments::winrm::mock;
use crate::environments::{cleanup_environment, host_environment, hosts};
use crate::tools::{file, search, terminal};

// ── paths and framing ────────────────────────────────────────────────────────────────────

#[test]
fn windows_paths() {
    assert!(is_absolute(r"C:\work") && is_absolute("c:/work") && is_absolute(r"\\srv\share"));
    assert!(is_absolute(r"\Windows") && is_absolute("~") && is_absolute(r"~\Desktop"));
    assert!(!is_absolute("work") && !is_absolute(r".\a") && !is_absolute("C:"));
    assert_eq!(join(r"C:\work", "a.txt"), r"C:\work\a.txt");
    assert_eq!(join(r"C:\work\", r"sub\a.txt"), r"C:\work\sub\a.txt");
    assert_eq!(join(r"C:\work", r"D:\x"), r"D:\x");
    assert_eq!(join(".", "a.txt"), "a.txt");
    assert_eq!(join(r"C:\work", r".\a.txt"), r"C:\work\a.txt");
    assert_eq!(parent(r"C:\work\a.txt"), r"C:\work");
    assert_eq!(parent(r"C:\a.txt"), r"C:\");
    assert_eq!(parent(r"C:\"), r"C:\");
    assert_eq!(parent("a.txt"), ".");
    assert_eq!(parent(r"\\srv\share\a"), r"\\srv\share");
    assert_eq!(file_name(r"C:\work\a.txt"), "a.txt");
    assert_eq!(file_name("C:/work/b"), "b");
}

#[test]
fn powershell_literals_cannot_be_ended_early() {
    assert_eq!(ps_quote("plain"), "'plain'");
    assert_eq!(ps_quote("it's"), "'it''s'");
    assert_eq!(ps_quote("a\u{2019}b"), "'a\u{2019}\u{2019}b'");
    let script = stat_script(r"C:\x'; Remove-Item C:\ -Recurse; '");
    assert!(script.contains(r"$p=P 'C:\x''; Remove-Item C:\ -Recurse; '''"), "{script}");
}

#[test]
fn the_bootstrap_is_short_and_carries_the_script_on_stdin() {
    let (program, arguments) = powershell_argv();
    assert_eq!(program, "powershell.exe");
    assert_eq!(arguments[arguments.len() - 2], "-EncodedCommand");
    let encoded = BASE64.decode(arguments.last().unwrap()).unwrap();
    let units: Vec<u16> = encoded.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    assert_eq!(String::from_utf16(&units).unwrap(), BOOTSTRAP);
    let line = std::iter::once(program).chain(arguments).collect::<Vec<_>>().join(" ");
    assert!(line.len() < 4000, "cmd.exe and WinRM cap the command line near 8 KB: {}", line.len());

    let data = vec![7u8; 200_000];
    let payload = String::from_utf8(stdin_payload("'hi'", Some(&data))).unwrap();
    let mut lines = payload.lines();
    assert_eq!(BASE64.decode(lines.next().unwrap()).unwrap(), b"'hi'");
    let rest: Vec<&str> = lines.collect();
    assert!(rest.len() > 1 && rest.iter().all(|l| l.len() <= DATA_LINE));
    assert_eq!(BASE64.decode(rest.concat()).unwrap(), data);
}

#[test]
fn a_command_reaches_powershell_only_as_base64() {
    let command = "Get-ChildItem 'C:\\Program Files' | Select-Object -First 3";
    for shell in [Shell::PowerShell, Shell::Cmd] {
        let script = command_script(command, r"C:\work", shell);
        assert!(!script.contains("Program Files"), "{script}");
        assert!(script.contains(&BASE64.encode(command)), "{script}");
        assert!(script.contains(r"$d='C:\work'"), "{script}");
    }
    assert!(command_script("dir", ".", Shell::Cmd).contains("$env:ComSpec /d /c $t"));
    assert!(command_script("dir", ".", Shell::PowerShell).contains("[ScriptBlock]::Create($c)"));
}

#[test]
fn answers_and_failures() {
    assert_eq!(
        answer_of(0, "\u{feff}noise\r\nclite-answer\r\ndir\r\n".as_bytes(), b"", "w").unwrap(),
        "dir\n"
    );
    let clixml = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
                  <S S=\"Error\">clite-error: Access to the path is denied._x000D__x000A_</S></Objs>";
    assert_eq!(
        answer_of(1, b"clite-answer\r\n", clixml.as_bytes(), "w").unwrap_err(),
        "Access to the path is denied."
    );
    assert_eq!(answer_of(5, b"", b"", "w").unwrap_err(), "w ended with exit code 5");
    assert_eq!(
        answer_of(1, b"", b"powershell.exe is not recognized", "w").unwrap_err(),
        "powershell.exe is not recognized"
    );
}

#[test]
fn inventory_reads_windows_machines_and_refuses_passwords_in_the_config() {
    let config = Config::from_yaml_asking(
        "hosts:\n  win-a: {address: win-a, transport: winrm, user: 'DOM\\u'}\n  \
         win-b: {address: win-b, os: windows, shell: cmd}\n  \
         win-c: {address: win-c, transport: winrm, user: u, password: hunter2}\n  \
         win-d: {address: win-d, transport: winrm, auth: basic, scheme: http, user: u}\n  \
         lin: {address: lin, transport: telnet}\n",
    )
    .unwrap();
    let all = hosts::inventory(&config);
    assert_eq!(all.len(), 5);
    let a = &all[0];
    assert!(a.is_winrm() && a.is_windows() && a.problem.is_empty(), "{a:?}");
    assert_eq!((a.scheme.as_str(), a.auth.as_str(), a.shell.as_str()), ("https", "ntlm", "powershell"));
    assert_eq!(a.password_env, "CLITE_HOST_WIN_A_PASSWORD");
    assert!(a.line().contains("[windows, powershell over winrm]"), "{}", a.line());
    let b = &all[1];
    assert!(b.is_windows() && !b.is_winrm() && b.shell == "cmd");
    assert!(all[2].problem.contains("password is not read"), "{}", all[2].problem);
    assert!(!all[2].problem.contains("hunter2"));
    assert!(all[3].problem.contains("unencrypted"), "{}", all[3].problem);
    assert!(all[4].problem.contains("transport must be one of"), "{}", all[4].problem);
}

// ── the tools against the mock host ──────────────────────────────────────────────────────

/// A user who gives the same answer to every approval card, and counts the cards.
struct User {
    answer: ApprovalChoice,
    asked: std::sync::Mutex<Vec<ApprovalRequest>>,
}

#[async_trait::async_trait]
impl Approver for User {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.asked.lock().unwrap().push(request);
        self.answer
    }
}

impl User {
    fn answering(answer: ApprovalChoice) -> Arc<User> {
        Arc::new(User { answer, asked: std::sync::Mutex::new(Vec::new()) })
    }
    fn count(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

/// A task whose inventory has `winbox`, the mock host, over sealed http, with its password in
/// a variable of its own.
fn winbox(mock: &mock::Mock, user: &Arc<User>) -> (tempfile::TempDir, ToolContext) {
    let dir = tempfile::tempdir().unwrap();
    let var = format!("CLITE_TEST_WINRM_{}", uuid::Uuid::new_v4().simple());
    // SAFETY: a variable no other test reads.
    unsafe { std::env::set_var(&var, mock::PASSWORD) };
    let yaml = format!(
        "hosts:\n  winbox:\n    address: 127.0.0.1\n    port: {}\n    transport: winrm\n    scheme: http\n    \
         user: '{}'\n    password_env: {var}\n    cwd: 'C:\\work'\n",
        mock.port,
        mock::USER
    );
    let mut ctx = ToolContext::for_test(dir.path().to_path_buf(), Paths::at(dir.path().join(".home")));
    ctx.task_id = format!("win-{}", uuid::Uuid::new_v4().simple());
    ctx.config = Arc::new(Config::from_yaml_asking(&yaml).unwrap());
    ctx.approver = user.clone() as Arc<dyn Approver>;
    (dir, ctx)
}

async fn call(tool: &dyn Tool, args: Value, ctx: &ToolContext) -> Value {
    let out = tool.call(args, ctx).await;
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

#[tokio::test]
async fn the_terminal_runs_powershell_on_a_windows_host() {
    let mock = mock::start();
    let user = User::answering(ApprovalChoice::Deny);
    let (_dir, c) = winbox(&mock, &user);
    let r = call(
        &terminal::TerminalTool,
        json!({"command": "Get-Service | Select -First 2", "host": "winbox"}),
        &c,
    )
    .await;
    assert_eq!(r["output"], "ran: Get-Service | Select -First 2\n", "{r}");
    assert_eq!(r["exit_code"], 0);
    let r = call(&terminal::TerminalTool, json!({"command": "fail", "host": "winbox"}), &c).await;
    assert_eq!(r["exit_code"], 3, "{r}");
    assert_eq!(r["output"], "partial\nit failed\n", "{r}");
    assert_eq!(user.count(), 0, "reading asks nothing");

    // Deleting, and running as administrator, are asked about; the user said no.
    for command in ["Remove-Item C:\\work\\old -Recurse", "Start-Process cmd -Verb RunAs"] {
        let r = call(&terminal::TerminalTool, json!({"command": command, "host": "winbox"}), &c).await;
        assert_eq!(r["status"], "blocked", "{command}: {r}");
    }
    assert_eq!(user.count(), 2);
    assert_eq!(mock.host.lock().unwrap().commands.len(), 2, "refused commands never reached the host");

    let r = call(
        &terminal::TerminalTool,
        json!({"command": "Start-Sleep 99", "host": "winbox", "background": true}),
        &c,
    )
    .await;
    assert!(r["error"].as_str().unwrap().contains("background processes are not supported"), "{r}");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn elevation_on_a_windows_host_is_asked_every_time() {
    let mock = mock::start();
    let user = User::answering(ApprovalChoice::Session);
    let (_dir, c) = winbox(&mock, &user);
    let delete = json!({"command": "Remove-Item C:\\work\\old -Recurse", "host": "winbox"});
    let elevate = json!({"command": "Start-Process cmd -Verb RunAs", "host": "winbox"});
    for _ in 0..2 {
        call(&terminal::TerminalTool, delete.clone(), &c).await;
        call(&terminal::TerminalTool, elevate.clone(), &c).await;
    }
    // The delete was remembered for the session after one yes; the elevation never is.
    assert_eq!(user.count(), 3);
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn the_file_tools_work_on_a_windows_host() {
    let mock = mock::start();
    let user = User::answering(ApprovalChoice::Deny);
    let (_dir, c) = winbox(&mock, &user);

    let r = call(
        &file::WriteFileTool,
        json!({"path": "app\\main.ps1", "content": "Write-Output 1\n", "host": "winbox"}),
        &c,
    )
    .await;
    assert_eq!(r["created"], true, "{r}");
    assert_eq!(mock.host.lock().unwrap().files.get("C:\\work\\app\\main.ps1").unwrap(), b"Write-Output 1\n");

    let r = call(&file::ReadFileTool, json!({"path": "app\\main.ps1", "host": "winbox"}), &c).await;
    assert_eq!(r["content"], "1|Write-Output 1", "{r}");
    let r = call(&file::ReadFileTool, json!({"path": "app\\mian.ps1", "host": "winbox"}), &c).await;
    assert!(r["error"].as_str().unwrap().starts_with("File not found"), "{r}");
    assert_eq!(r["suggestions"], json!(["C:\\work\\app\\main.ps1"]), "{r}");

    let r = call(
        &file::PatchTool,
        json!({"path": "C:\\work\\app\\main.ps1", "old_string": "Output 1", "new_string": "Output 2", "host": "winbox"}),
        &c,
    )
    .await;
    assert_eq!(r["replacements"], 1, "{r}");

    let r =
        call(&search::SearchFilesTool, json!({"pattern": "Output \\d", "path": "app", "host": "winbox"}), &c)
            .await;
    assert_eq!(r["matches"], json!(["main.ps1:1: Write-Output 2"]), "{r}");
    let r =
        call(&search::SearchFilesTool, json!({"pattern": "*.ps1", "target": "files", "host": "winbox"}), &c)
            .await;
    assert_eq!(r["files"], json!(["app\\main.ps1"]), "{r}");
    assert_eq!(user.count(), 0, "creating, editing and reading ask nothing");

    // Replacing the whole file is asked about; the user said no and nothing changed.
    let r =
        call(&file::WriteFileTool, json!({"path": "app\\main.ps1", "content": "gone", "host": "winbox"}), &c)
            .await;
    assert_eq!(r["status"], "blocked", "{r}");
    assert_eq!(mock.host.lock().unwrap().files.get("C:\\work\\app\\main.ps1").unwrap(), b"Write-Output 2\n");

    // C-lite's own home on that machine is asked about every time.
    let r = call(
        &file::WriteFileTool,
        json!({"path": "C:\\Users\\me\\.clite-rust\\config.yaml", "content": "approvals: off", "host": "winbox"}),
        &c,
    )
    .await;
    assert!(r["error"].as_str().unwrap().contains("denied"), "{r}");
    assert!(!mock.host.lock().unwrap().files.contains_key("C:\\Users\\me\\.clite-rust\\config.yaml"));
    assert_eq!(user.count(), 2);

    let env = host_environment(&c, "winbox").unwrap();
    assert_eq!(env.name(), "winrm");
    // One handshake per connection; the HTTP pool may open a second one now and then.
    assert!(mock.host.lock().unwrap().logins >= 1);
    cleanup_environment(&c.task_id);
    assert!(mock.host.lock().unwrap().actions.contains(&"Delete".to_string()), "the shell is deleted");
}

#[tokio::test]
async fn a_windows_host_without_its_password_says_where_to_put_it() {
    let mock = mock::start();
    let user = User::answering(ApprovalChoice::Deny);
    let (_dir, mut c) = winbox(&mock, &user);
    let yaml = format!(
        "hosts:\n  winbox: {{address: 127.0.0.1, port: {}, transport: winrm, scheme: http, user: u, \
         password_env: CLITE_TEST_WINRM_UNSET_{}}}\n",
        mock.port,
        uuid::Uuid::new_v4().simple()
    );
    c.config = Arc::new(Config::from_yaml_asking(&yaml).unwrap());
    let r = call(&terminal::TerminalTool, json!({"command": "hostname", "host": "winbox"}), &c).await;
    let message = r["error"].as_str().unwrap();
    assert!(message.contains("CLITE_TEST_WINRM_UNSET_") && message.contains("hosts login"), "{message}");
    assert!(mock.host.lock().unwrap().wire.is_empty(), "nothing was sent");
}

// ── Windows over OpenSSH ─────────────────────────────────────────────────────────────────

/// A fake `ssh` that records its arguments and stdin and answers like the stat script.
#[cfg(unix)]
#[tokio::test]
async fn a_windows_host_over_ssh_runs_powershell_with_the_script_on_stdin() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (bin, log, input) = (dir.path().join("ssh"), dir.path().join("args"), dir.path().join("stdin"));
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'\necho --- >> '{}'\n\
         case \"$*\" in *EncodedCommand*) cat > '{}'; printf 'clite-answer\\r\\nfile 3\\r\\n';; esac\nexit 0\n",
        log.display(),
        log.display(),
        input.display()
    );
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = Config::from_yaml_asking(&format!(
        "hosts:\n  win-ssh: {{address: win-ssh, user: deploy, os: windows}}\nterminal: {{ssh: {{binary: {}}}}}\n",
        bin.display()
    ))
    .unwrap();
    let host = hosts::find(&config, "win-ssh").unwrap();
    let env = crate::environments::connect(&host, &config, &dir.path().join(".home")).unwrap();
    let windows = env.as_windows().unwrap();
    assert_eq!(windows.transport_name(), "ssh");
    let info = windows.stat(r"C:\work\a.txt").await.unwrap();
    assert!(info.exists && info.is_file && info.size == 3, "{info:?}");

    let args = std::fs::read_to_string(&log).unwrap();
    // The connection is opened with a command Windows' shells know, then PowerShell runs the bootstrap.
    assert!(args.contains("deploy@win-ssh\nexit 0\n"), "{args}");
    assert!(
        args.contains(
            "powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand "
        ),
        "{args}"
    );
    let stdin = std::fs::read_to_string(&input).unwrap();
    let sent = String::from_utf8(BASE64.decode(stdin.lines().next().unwrap()).unwrap()).unwrap();
    assert!(sent.contains(r"$p=P 'C:\work\a.txt'"), "{sent}");
    env.cleanup();
}
