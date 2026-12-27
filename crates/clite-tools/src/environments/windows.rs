//! A Windows machine of the `hosts` inventory: commands in PowerShell (or cmd) and the file
//! tools' operations as small PowerShell scripts, over WinRM or over Windows' own OpenSSH
//! server (`os: windows`).
//!
//! Both transports run the same thing: `powershell.exe -EncodedCommand <bootstrap>`, with the
//! real script, base64-encoded, on the first line of stdin and any data (a file being written)
//! on the lines after it. The command line stays short whatever is sent (cmd.exe and WinRM cap
//! it near 8 KB), and nothing is spliced into it: the user's command reaches PowerShell as
//! base64 and is parsed there with `[ScriptBlock]::Create`. A file script prints
//! [`ANSWER_MARKER`] before its answer, as the SSH file scripts do, and a failure as
//! `clite-error: <message>` on stderr with exit code 1.
//!
//! Paths are Windows paths (`C:\work\a.txt`, `\\server\share`, or relative to the host's
//! `cwd`, else the login directory); PowerShell resolves them, `~` included.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clite_core::CancellationToken;

use super::client::{self, ClientRun};
use super::ssh::{DirEntry, FileInfo, SshEnvironment};
use super::winrm::{self, RunError, WinRmClient};
use crate::checkpoints::{Before, RemoteRef};
use crate::edits::{Files, too_large};
use crate::env::ExecResult;
use crate::tools::file::FileRead;

/// The line before a file script's answer.
pub const ANSWER_MARKER: &str = "clite-answer";
const ERROR_MARKER: &str = "clite-error: ";
/// How long looking at a file may take, and how long moving its content.
const LOOK_LIMIT: Duration = Duration::from_secs(60);
const TRANSFER_LIMIT: Duration = Duration::from_secs(300);
/// Data lines on stdin are cut at this many characters.
const DATA_LINE: usize = 65_536;
/// Output kept from a file script (a read answer is base64 of at most 8 MB).
const SCRIPT_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Reads stdin, decodes and runs the script on its first line with the rest as
/// `$global:CliteData`, and exits with `$global:CliteExit`.
const BOOTSTRAP: &str = "$ProgressPreference='SilentlyContinue';\
try{[Console]::OutputEncoding=New-Object Text.UTF8Encoding $false}catch{};\
$l=@($input);\
$global:CliteData=if($l.Count -gt 1){-join $l[1..($l.Count-1)]}else{''};\
$global:CliteExit=0;\
try{. ([ScriptBlock]::Create([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($l[0]))))}\
catch{[Console]::Error.WriteLine('clite-error: '+$_.Exception.Message);exit 1};\
exit $global:CliteExit";

/// The shell a Windows machine's commands are written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    PowerShell,
    Cmd,
}

/// How the scripts reach the machine.
#[derive(Debug, Clone)]
pub enum Transport {
    WinRm(Arc<WinRmClient>),
    Ssh(SshEnvironment),
}

/// One Windows machine of the inventory.
#[derive(Debug, Clone)]
pub struct WindowsEnvironment {
    /// The inventory name.
    pub name: String,
    pub transport: Transport,
    pub shell: Shell,
    cwd: String,
    timeout: u64,
}

/// `powershell.exe` with the bootstrap: the program and its arguments.
pub fn powershell_argv() -> (String, Vec<String>) {
    let utf16: Vec<u8> = BOOTSTRAP.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let arguments =
        ["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand"]
            .iter()
            .map(|a| a.to_string())
            .chain([BASE64.encode(utf16)])
            .collect();
    ("powershell.exe".to_string(), arguments)
}

/// What goes on stdin: the script, then the data, base64, a line each (data in pieces).
pub fn stdin_payload(script: &str, data: Option<&[u8]>) -> Vec<u8> {
    let mut payload = BASE64.encode(script.as_bytes()).into_bytes();
    payload.push(b'\n');
    if let Some(data) = data {
        let encoded = BASE64.encode(data);
        for piece in encoded.as_bytes().chunks(DATA_LINE) {
            payload.extend_from_slice(piece);
            payload.push(b'\n');
        }
    }
    payload
}

/// A PowerShell single-quoted literal of `text` (PowerShell also ends a literal at the
/// typographic single quotes, so those are doubled too).
pub fn ps_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Whether `path` is absolute on Windows (`C:\`, `C:/`, `\\server`, `\x` or `/x`), or starts
/// at the home directory (`~`).
pub fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/'))
        || path.starts_with('\\')
        || path.starts_with('/')
        || path == "~"
        || path.starts_with("~\\")
        || path.starts_with("~/")
}

/// `name` in `base` with a backslash (an absolute `name` stands alone; `.` adds nothing).
pub fn join(base: &str, name: &str) -> String {
    if is_absolute(name) || base.is_empty() || base == "." {
        return name.to_string();
    }
    if name.is_empty() || name == "." {
        return base.to_string();
    }
    format!("{}\\{}", base.trim_end_matches(['\\', '/']), name.trim_start_matches(".\\"))
}

/// The directory holding `path` (`C:\` for `C:\x`, `.` for a bare name).
pub fn parent(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    match trimmed.rfind(['\\', '/']) {
        Some(2) if trimmed.as_bytes().get(1) == Some(&b':') => trimmed[..3].to_string(),
        Some(0) => trimmed[..1].to_string(),
        Some(i) => trimmed[..i].to_string(),
        None if trimmed.len() == 2 && trimmed.ends_with(':') => format!("{trimmed}\\"),
        None => ".".to_string(),
    }
}

/// The last part of `path`.
pub fn file_name(path: &str) -> String {
    path.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

/// The script that runs `command` (base64 inside, so its text cannot change the script) in
/// `workdir`, its errors folded into its output, and sets the exit code: the last native
/// program's, else 1 when a PowerShell error was written, else 0.
pub fn command_script(command: &str, workdir: &str, shell: Shell) -> String {
    let encoded = BASE64.encode(command.as_bytes());
    let decode = format!("$c=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'))");
    let fold = "ForEach-Object{if($_ -is [Management.Automation.ErrorRecord]){$_.Exception.Message}else{$_}}\
                |Out-String -Stream -Width 4096";
    match shell {
        Shell::PowerShell => format!(
            "{decode}\n$d={dir};if($d -and $d -ne '.'){{Set-Location -LiteralPath $d -ErrorAction SilentlyContinue}}\n\
             $global:LASTEXITCODE=$null;$e=$Error.Count\n\
             try{{& ([ScriptBlock]::Create($c)) 2>&1|{fold}}}catch{{$_.Exception.Message;$global:CliteExit=1;return}}\n\
             $global:CliteExit=if($null -ne $LASTEXITCODE){{$LASTEXITCODE}}elseif($Error.Count -gt $e){{1}}else{{0}}",
            dir = ps_quote(workdir)
        ),
        Shell::Cmd => format!(
            "{decode}\n$d={dir};$t=Join-Path ([IO.Path]::GetTempPath()) ('clite-'+[guid]::NewGuid().ToString('N')+'.cmd')\n\
             $b=\"@echo off`r`nchcp 65001 >nul`r`n\";if($d -and $d -ne '.'){{$b+=\"cd /d `\"$d`\"`r`n\"}}\n\
             [IO.File]::WriteAllText($t,$b+$c+\"`r`n\",(New-Object Text.UTF8Encoding $false))\n\
             try{{& $env:ComSpec /d /c $t 2>&1|{fold};$global:CliteExit=$LASTEXITCODE}}\
             finally{{Remove-Item -LiteralPath $t -Force -ErrorAction SilentlyContinue}}",
            dir = ps_quote(workdir)
        ),
    }
}

/// The start every file script shares: stop on the first error, resolve paths as PowerShell
/// does, announce the answer.
fn file_script(body: &str) -> String {
    format!(
        "$ErrorActionPreference='Stop'\nfunction P($x){{$ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($x)}}\n\
         '{ANSWER_MARKER}'\n{body}"
    )
}

fn stat_script(path: &str) -> String {
    file_script(&format!(
        "$p=P {}\nif([IO.Directory]::Exists($p)){{'dir'}}elseif([IO.File]::Exists($p)){{'file '+(New-Object IO.FileInfo $p).Length}}\
         elseif(Test-Path -LiteralPath $p){{'other'}}else{{'missing'}}",
        ps_quote(path)
    ))
}

/// Reads up to `max` bytes: the size, then the bytes as base64. `look` adds the kind first.
fn read_body(max: u64) -> String {
    format!(
        "$n=$f.Length;$m=[long][Math]::Min($n,{max});$b=New-Object byte[] $m;$r=0\n\
         while($r -lt $m){{$k=$f.Read($b,$r,$m-$r);if($k -le 0){{break}};$r+=$k}}"
    )
}

fn read_script(path: &str, max: u64) -> String {
    file_script(&format!(
        "$p=P {}\n$f=[IO.File]::Open($p,'Open','Read','ReadWrite')\ntry{{{}\n\"$n\";[Convert]::ToBase64String($b,0,$r)}}finally{{$f.Dispose()}}",
        ps_quote(path),
        read_body(max)
    ))
}

fn look_script(path: &str, limit: u64) -> String {
    file_script(&format!(
        "$p=P {}\nif([IO.Directory]::Exists($p)){{throw 'it is a directory'}}\n\
         if(-not [IO.File]::Exists($p)){{if(Test-Path -LiteralPath $p){{throw 'it is not a regular file'}};'missing';return}}\n\
         try{{$f=[IO.File]::Open($p,'Open','Read','ReadWrite')}}catch [UnauthorizedAccessException]{{'unreadable';return}}\n\
         try{{\"file $($f.Length)\";if($f.Length -le {limit}){{{}\n[Convert]::ToBase64String($b,0,$r)}}}}finally{{$f.Dispose()}}",
        ps_quote(path),
        read_body(limit)
    ))
}

fn list_script(path: &str) -> String {
    file_script(&format!(
        "$p=P {}\nforeach($i in (New-Object IO.DirectoryInfo $p).GetFileSystemInfos()){{\
         if($i -is [IO.DirectoryInfo]){{\"d`t0`t\"+$i.Name}}else{{\"f`t\"+$i.Length+\"`t\"+$i.Name}}}}",
        ps_quote(path)
    ))
}

/// Writes `$global:CliteData` (base64 of `size` bytes) through a temporary file beside the
/// target: a cut-off transfer never replaces a good file. A read-only file stays read-only.
fn write_script(path: &str, size: usize) -> String {
    file_script(&format!(
        "$p=P {}\n$b=[Convert]::FromBase64String($global:CliteData)\n\
         if($b.Length -ne {size}){{throw 'the file did not arrive whole'}}\n\
         if([IO.Directory]::Exists($p)){{throw 'it is a directory'}}\n\
         $dir=[IO.Path]::GetDirectoryName($p);if($dir){{[void][IO.Directory]::CreateDirectory($dir)}}\n\
         $t=[IO.Path]::Combine($dir,'.clite-write-'+[guid]::NewGuid().ToString('N'))\n\
         try{{[IO.File]::WriteAllBytes($t,$b)\n\
         if([IO.File]::Exists($p)){{$a=[IO.File]::GetAttributes($p);$ro=($a -band [IO.FileAttributes]::ReadOnly) -ne 0\n\
         if($ro){{[IO.File]::SetAttributes($p,$a -bxor [IO.FileAttributes]::ReadOnly)}}\n\
         [IO.File]::Replace($t,$p,$null);if($ro){{[IO.File]::SetAttributes($p,[IO.File]::GetAttributes($p) -bor [IO.FileAttributes]::ReadOnly)}}}}\
         else{{[IO.File]::Move($t,$p)}}}}finally{{if([IO.File]::Exists($t)){{[IO.File]::Delete($t)}}}}\n'ok'",
        ps_quote(path)
    ))
}

fn remove_script(path: &str) -> String {
    file_script(&format!(
        "$p=P {}\nif([IO.Directory]::Exists($p)){{throw 'it is a directory'}}\nif([IO.File]::Exists($p)){{[IO.File]::Delete($p)}}\n'ok'",
        ps_quote(path)
    ))
}

/// Every file under `root`, a directory's files by name then its subdirectories, skipping
/// `skip` names and links (which could loop), at most `max_files`.
fn walk_script(root: &str, skip: &[String], max_depth: usize, max_files: usize) -> String {
    let skip: Vec<String> = skip.iter().map(|s| ps_quote(s)).collect();
    file_script(&format!(
        "$root=P {}\n$skip=@({});$out=New-Object Collections.Generic.List[string];$st=New-Object Collections.Stack\n\
         $st.Push(@($root,0))\nwhile($st.Count -gt 0 -and $out.Count -le {max_files}){{$e=$st.Pop()\n\
         try{{$items=(New-Object IO.DirectoryInfo $e[0]).GetFileSystemInfos()|Sort-Object Name}}catch{{continue}}\n\
         $subs=@();foreach($i in $items){{if($i -is [IO.DirectoryInfo]){{\
         if(($skip -notcontains $i.Name) -and $e[1] -lt {max_depth} -and -not ($i.Attributes -band [IO.FileAttributes]::ReparsePoint)){{$subs+=$i.FullName}}}}\
         else{{$out.Add($i.FullName)}}}}\n\
         for($k=$subs.Count-1;$k -ge 0;$k--){{$st.Push(@($subs[$k],$e[1]+1))}}}}\n$out",
        ps_quote(root),
        skip.join(",")
    ))
}

/// The answer after the marker, or why the script failed.
fn answer_of(code: i32, stdout: &[u8], stderr: &[u8], machine: &str) -> Result<String, String> {
    let stdout = String::from_utf8_lossy(stdout).replace("\r\n", "\n").replace('\u{feff}', "");
    let stderr = winrm::soap::clean_clixml(&String::from_utf8_lossy(stderr));
    if let Some(message) = stderr.lines().find_map(|l| l.trim().strip_prefix(ERROR_MARKER.trim_end())) {
        return Err(message.trim().to_string());
    }
    let answer = stdout.split_once(&format!("{ANSWER_MARKER}\n")).map(|(_, a)| a.to_string());
    match answer {
        Some(answer) if code == 0 => Ok(answer),
        _ => {
            let said = [stderr.trim(), stdout.trim()].into_iter().find(|s| !s.is_empty()).map(String::from);
            Err(said.unwrap_or_else(|| format!("{machine} ended with exit code {code}")))
        }
    }
}

fn decode(lines: &str) -> Result<Vec<u8>, String> {
    let compact: String = lines.split_whitespace().collect();
    BASE64.decode(compact).map_err(|e| format!("it did not arrive whole: {e}"))
}

impl WindowsEnvironment {
    /// `cwd` empty: the login directory.
    pub fn new(name: &str, transport: Transport, shell: Shell, cwd: &str, timeout: u64) -> Self {
        WindowsEnvironment {
            name: name.to_string(),
            transport,
            shell,
            cwd: if cwd.trim().is_empty() { ".".into() } else { cwd.trim().to_string() },
            timeout,
        }
    }

    pub fn cwd(&self) -> String {
        self.cwd.clone()
    }

    pub fn default_timeout(&self) -> u64 {
        self.timeout
    }

    /// `winrm` or `ssh`.
    pub fn transport_name(&self) -> &'static str {
        match self.transport {
            Transport::WinRm(_) => "winrm",
            Transport::Ssh(_) => "ssh",
        }
    }

    /// `path` made absolute against the working directory.
    pub fn resolve_path(&self, path: &str) -> String {
        join(&self.cwd, path)
    }

    /// Run a script with optional data and return the exit code, stdout and stderr.
    pub async fn run_script(
        &self,
        script: &str,
        data: Option<&[u8]>,
        timeout: Duration,
        max_output: usize,
        cancel: &CancellationToken,
    ) -> Result<(i32, Vec<u8>, Vec<u8>), ExecResult> {
        let payload = stdin_payload(script, data);
        let (program, arguments) = powershell_argv();
        match &self.transport {
            Transport::WinRm(client) => {
                let (client, stop) = (client.clone(), cancel.clone());
                let ran = winrm::on_runtime(async move {
                    client.run(&program, &arguments, Some(payload), timeout, max_output, &stop).await
                })
                .await;
                match ran {
                    Ok(Ok(out)) => Ok((out.exit_code, out.stdout, out.stderr)),
                    Ok(Err(RunError::TimedOut)) => Err(ExecResult {
                        timed_out: true,
                        ..client::result(format!("command timed out after {}s", timeout.as_secs()), 124)
                    }),
                    Ok(Err(RunError::Interrupted)) => Err(client::interrupted()),
                    Ok(Err(RunError::Failed(message))) | Err(message) => Err(client::result(message, 126)),
                }
            }
            Transport::Ssh(ssh) => {
                let (ssh, stop) = (ssh.clone(), cancel.clone());
                let command = std::iter::once(program).chain(arguments).collect::<Vec<_>>().join(" ");
                let ran = tokio::task::spawn_blocking(move || {
                    ssh.start_with("exit 0", &stop).map_err(|m| client::result(m, 126))?;
                    let argv = ssh.command_argv(&command);
                    client::run_apart(ClientRun {
                        label: "ssh",
                        argv: &argv,
                        env: None,
                        stdin: Some(&payload),
                        timeout,
                        stop: &stop,
                    })
                })
                .await;
                match ran {
                    Ok(result) => result,
                    Err(e) => Err(client::result(format!("could not run ssh: {e}"), 126)),
                }
            }
        }
    }

    /// Run `command` in `workdir` (else the working directory): output merged and capped.
    pub async fn execute(
        &self,
        command: &str,
        workdir: Option<&str>,
        timeout: u64,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        let dir = workdir.map(|w| self.resolve_path(w)).unwrap_or_else(|| self.cwd.clone());
        let script = command_script(command, &dir, self.shell);
        self.execute_powershell(&script, None, timeout, max_output_chars, cancel).await
    }

    /// Run a PowerShell script as it is (not in the host's `shell`), with `data` as base64 in
    /// `$global:CliteData`: output merged and capped like [`WindowsEnvironment::execute`].
    pub async fn execute_powershell(
        &self,
        script: &str,
        data: Option<&[u8]>,
        timeout: u64,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        let ran = self
            .run_script(
                script,
                data,
                Duration::from_secs(timeout),
                max_output_chars.saturating_mul(4),
                cancel,
            )
            .await;
        let (code, stdout, stderr) = match ran {
            Ok(ran) => ran,
            Err(result) => return result,
        };
        let mut output = String::from_utf8_lossy(&stdout).replace("\r\n", "\n");
        let stderr = winrm::soap::clean_clixml(&String::from_utf8_lossy(&stderr)).replace("\r\n", "\n");
        if !stderr.trim().is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&stderr);
        }
        let truncated = output.chars().count() > max_output_chars;
        if truncated {
            output = output.chars().take(max_output_chars).collect();
            output.push_str("\n[output truncated]");
        }
        ExecResult { output, exit_code: code, timed_out: false, interrupted: false, truncated }
    }

    /// Run a file script and return its answer.
    async fn ask(&self, script: String, data: Option<Vec<u8>>, limit: Duration) -> Result<String, String> {
        let stop = CancellationToken::new();
        let ran = self.run_script(&script, data.as_deref(), limit, SCRIPT_OUTPUT_BYTES, &stop).await;
        match ran {
            Ok((code, stdout, stderr)) => answer_of(code, &stdout, &stderr, &self.name),
            Err(failed) => Err(failed.output),
        }
    }

    /// [`WindowsEnvironment::ask`] for a blocking caller (any thread).
    fn ask_blocking(&self, script: String, data: Option<Vec<u8>>, limit: Duration) -> Result<String, String> {
        let me = self.clone();
        match &self.transport {
            Transport::WinRm(_) => winrm::block_on_runtime(async move { me.ask(script, data, limit).await })?,
            Transport::Ssh(ssh) => {
                let stop = CancellationToken::new();
                ssh.start_with("exit 0", &stop)?;
                let (program, arguments) = powershell_argv();
                let command = std::iter::once(program).chain(arguments).collect::<Vec<_>>().join(" ");
                let argv = ssh.command_argv(&command);
                let payload = stdin_payload(&script, data.as_deref());
                let run = ClientRun {
                    label: "ssh",
                    argv: &argv,
                    env: None,
                    stdin: Some(&payload),
                    timeout: limit,
                    stop: &stop,
                };
                let (code, stdout, stderr) = client::run_apart(run).map_err(|failed| failed.output)?;
                answer_of(code, &stdout, &stderr, &self.name)
            }
        }
    }

    /// Whether `path` exists and what it is.
    pub async fn stat(&self, path: &str) -> Result<FileInfo, String> {
        let answer = self.ask(stat_script(path), None, LOOK_LIMIT).await?;
        let mut words = answer.split_whitespace();
        let kind = words.next().unwrap_or_default();
        Ok(FileInfo {
            exists: kind != "missing",
            is_dir: kind == "dir",
            is_file: kind == "file",
            size: words.next().and_then(|size| size.parse().ok()).unwrap_or(0),
        })
    }

    /// Read `path` as text, its first `max_bytes` bytes.
    pub(crate) async fn read_file(&self, path: &str, max_bytes: u64) -> Result<FileRead, String> {
        let answer = self.ask(read_script(path, max_bytes), None, TRANSFER_LIMIT).await?;
        let (size, content) = answer.split_once('\n').unwrap_or((answer.as_str(), ""));
        Ok(FileRead::of(&decode(content)?, size.trim().parse().unwrap_or(0)))
    }

    /// Direct children of the directory `path`.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>, String> {
        let answer = self.ask(list_script(path), None, LOOK_LIMIT).await?;
        let entry = |line: &str| {
            let mut parts = line.splitn(3, '\t');
            let (kind, size, name) = (parts.next()?, parts.next()?, parts.next()?);
            Some(DirEntry {
                name: name.to_string(),
                is_dir: kind == "d",
                is_file: kind == "f",
                size: size.trim().parse().ok()?,
            })
        };
        Ok(answer.lines().filter_map(entry).collect())
    }

    /// Every file under `root` in one call.
    pub async fn walk(
        &self,
        root: &str,
        skip: &[String],
        max_depth: usize,
        max_files: usize,
    ) -> Result<Vec<String>, String> {
        let answer = self.ask(walk_script(root, skip, max_depth, max_files), None, TRANSFER_LIMIT).await?;
        Ok(answer.lines().map(str::trim_end).filter(|l| !l.is_empty()).map(String::from).collect())
    }

    /// Delete the WinRM shell, or close the SSH connection (blocking).
    pub fn cleanup(&self) {
        match &self.transport {
            Transport::WinRm(client) => {
                let client = client.clone();
                let _ = winrm::block_on_runtime(async move { client.close().await });
            }
            Transport::Ssh(ssh) => ssh.cleanup(),
        }
    }
}

/// The machine's files, over its transport.
impl Files for WindowsEnvironment {
    fn machine(&self) -> &str {
        &self.name
    }

    fn look(&self, path: &Path, limit: u64) -> Result<Before, String> {
        let answer = self.ask_blocking(look_script(&path.to_string_lossy(), limit), None, TRANSFER_LIMIT)?;
        let (about, content) = answer.split_once('\n').unwrap_or((answer.as_str(), ""));
        let bytes = match about.trim().split_once(' ') {
            None if about.trim() == "missing" => Ok(None),
            None if about.trim() == "unreadable" => Err("permission denied".to_string()),
            Some(("file", size)) => match size.trim().parse::<u64>() {
                Ok(size) if size > limit => Err(too_large(size, limit)),
                Ok(size) => match decode(content) {
                    Ok(bytes) if bytes.len() as u64 == size => Ok(Some(bytes)),
                    Ok(_) => Err("it changed while it was read".into()),
                    Err(e) => Err(e),
                },
                Err(e) => return Err(e.to_string()),
            },
            _ => return Err(format!("unexpected answer from {}: {about}", self.name)),
        };
        Ok(Before { path: path.to_path_buf(), bytes, remote: Some(RemoteRef::windows(self)) })
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        let script = write_script(&path.to_string_lossy(), bytes.len());
        self.ask_blocking(script, Some(bytes.to_vec()), TRANSFER_LIMIT).map(drop)
    }

    fn remove(&self, path: &Path) -> Result<(), String> {
        self.ask_blocking(remove_script(&path.to_string_lossy()), None, LOOK_LIMIT).map(drop)
    }
}

#[cfg(test)]
mod tests;
