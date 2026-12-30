//! The Docker and SSH backends against fake `docker` and `ssh` clients: small shell scripts
//! that record their arguments and answer with canned output (or run the command right here,
//! standing in for the container or the remote host). No real Docker or SSH is needed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use clite_core::{Config, Paths, Tool, ToolContext};
use serde_json::{Value, json};

use super::client::quote;
use super::docker::{Protected, mount_refusal};
use super::ssh::{posix_join, posix_parent};
use super::*;
use crate::tools::{code, file, process, search, terminal};

const LOGGER: &str = r#"{ echo "---"; for a in "$@"; do printf '%s\n' "$a"; done; } >> "$FAKE_LOG""#;

/// A fake client in its own directory.
struct Fake {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    log: PathBuf,
}

impl Fake {
    fn new(name: &str, body: &str) -> Fake {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(format!("{name}.log"));
        let bin = dir.path().join(name);
        let script = format!("#!/bin/sh\nFAKE_LOG={}\n{LOGGER}\n{body}\n", quote(&log.to_string_lossy()));
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fake { _dir: dir, bin, log }
    }

    /// A `docker` that "runs" a container and executes `exec` commands here, in `-w`'s directory.
    fn docker() -> Fake {
        Fake::new(
            "docker",
            r#"case "$1" in
  run) echo "Status: Downloaded newer image for fake"; echo "0123456789abcdef"; exit 0;;
  exec) cd "$4" || exit 1; exec /bin/sh -c "$8";;
  rm) echo "$3"; exit 0;;
esac
exit 0"#,
        )
    }

    /// An `ssh` that runs the remote command here (`-O exit` and other bare calls succeed).
    fn ssh() -> Fake {
        Fake::new(
            "ssh",
            r#"while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
shift
[ "$#" -eq 0 ] && exit 0
exec /bin/sh -c "$1""#,
        )
    }

    fn path(&self) -> String {
        self.bin.to_string_lossy().into_owned()
    }

    /// Every invocation's arguments, oldest first.
    fn calls(&self) -> Vec<Vec<String>> {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        let mut calls: Vec<Vec<String>> = Vec::new();
        for line in text.lines() {
            if line == "---" {
                calls.push(Vec::new());
            } else if let Some(last) = calls.last_mut() {
                last.push(line.to_string());
            }
        }
        calls
    }
}

fn ctx(dir: &Path, yaml: &str) -> ToolContext {
    let mut ctx = ToolContext::for_test(dir.to_path_buf(), Paths::at(dir.join(".home")));
    ctx.task_id = format!("env-{}", uuid::Uuid::new_v4().simple());
    ctx.config = Arc::new(Config::from_yaml_asking(yaml).unwrap());
    ctx
}

async fn call(tool: &dyn Tool, args: Value, ctx: &ToolContext) -> Value {
    let out = tool.call(args, ctx).await;
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn docker_yaml(fake: &Fake, extra: &str) -> String {
    format!(
        "terminal:\n  backend: docker\n  docker:\n    image: python:3.12-slim\n    binary: {}\n{extra}",
        fake.path()
    )
}

fn ssh_yaml(fake: &Fake, extra: &str) -> String {
    format!("terminal:\n  backend: ssh\n  ssh:\n    host: me@build-box\n    binary: {}\n{extra}", fake.path())
}

// ── helpers ──────────────────────────────────────────────────────────────────────────────

#[test]
fn quote_matches_shlex() {
    assert_eq!(quote(""), "''");
    assert_eq!(quote("/srv/app-1.2_x"), "/srv/app-1.2_x");
    assert_eq!(quote("a b"), "'a b'");
    assert_eq!(quote("it's"), "'it'\"'\"'s'");
    assert_eq!(quote("$HOME"), "'$HOME'");
}

#[test]
fn posix_paths_join_like_pure_posix_path() {
    assert_eq!(posix_join(".", "a.txt"), "a.txt");
    assert_eq!(posix_join("/srv", "app/x.py"), "/srv/app/x.py");
    assert_eq!(posix_join("/srv/", "./x"), "/srv/x");
    assert_eq!(posix_join("/srv", "/etc/hosts"), "/etc/hosts");
    assert_eq!(posix_parent("/srv/app/x.py"), "/srv/app");
    assert_eq!(posix_parent("/x"), "/");
    assert_eq!(posix_parent("x"), ".");
}

#[test]
fn unknown_backend_is_named() {
    let d = tempfile::tempdir().unwrap();
    let c = ctx(d.path(), "terminal: {backend: podman}");
    let err = environment_for(&c).unwrap_err();
    assert_eq!(err, "unknown terminal.backend 'podman'; available: ['docker', 'local', 'ssh']");
    assert!(environment_for(&ctx(d.path(), "{}")).unwrap().is_none(), "local is the default");
}

// ── hosts ────────────────────────────────────────────────────────────────────────────────

const HOSTS: &str = r#"
hosts:
  vm-db:
    address: vm-db
    user: deploy
    role: PostgreSQL primary
    notes: backups at /srv/backup
    key: /keys/id_fake
    port: 2222
    cwd: /srv
  build: {address: 10.0.0.5}
  "bad name": {address: x}
  noaddress: {user: me}
  sneaky: {address: "-oProxyCommand=touch /tmp/pwned"}
"#;

#[test]
fn inventory_keeps_valid_machines_in_order() {
    let config = Config::from_yaml_asking(HOSTS).unwrap();
    let hosts = inventory(&config);
    let names: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["vm-db", "build"]);
    assert_eq!(hosts[0].target(), "deploy@vm-db");
    assert_eq!(hosts[0].port, "2222");
    assert_eq!(hosts[0].line(), "- vm-db (deploy@vm-db): PostgreSQL primary; backups at /srv/backup");
    assert_eq!(hosts[1].line(), "- build (10.0.0.5)");
    assert_eq!(
        describe(&config),
        "- vm-db (deploy@vm-db): PostgreSQL primary; backups at /srv/backup\n- build (10.0.0.5)"
    );
    assert!(inventory(&Config::default()).is_empty());
}

#[test]
fn terminal_schema_offers_the_hosts() {
    let plain = terminal::TerminalTool.parameters_for(&Config::default());
    assert!(plain["properties"].get("host").is_none());
    let schema = terminal::TerminalTool.parameters_for(&Config::from_yaml_asking(HOSTS).unwrap());
    assert_eq!(schema["properties"]["host"]["enum"], json!(["build", "vm-db"]));
    let description = schema["properties"]["host"]["description"].as_str().unwrap();
    assert!(description.contains("- vm-db (deploy@vm-db): PostgreSQL primary"), "{description}");
}

#[tokio::test]
async fn terminal_runs_on_a_named_host_over_ssh() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::ssh();
    let c = ctx(d.path(), &format!("{HOSTS}terminal: {{ssh: {{binary: {}}}}}", fake.path()));
    // The fake host runs the command here, where /srv may not exist: `cd` fails quietly.
    let r = call(&terminal::TerminalTool, json!({"command": "echo on-host", "host": "vm-db"}), &c).await;
    assert_eq!(r["exit_code"], 0, "{r}");
    assert_eq!(r["output"].as_str().unwrap().trim(), "on-host");

    let env = host_environment(&c, "vm-db").unwrap();
    let control = format!("ControlPath={}", env.as_ssh().unwrap().control_path());
    assert!(control.contains(d.path().join(".home").join("ssh").to_string_lossy().as_ref()));
    let base = strings(&[
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=auto",
        "-o",
        &control,
        "-o",
        "ControlPersist=600",
        "-p",
        "2222",
        "-i",
        "/keys/id_fake",
    ]);
    let with = |tail: &[&str]| [base.clone(), strings(tail)].concat();
    let calls = fake.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    // The first call only opens the shared connection.
    assert_eq!(calls[0], with(&["--", "deploy@vm-db", "true"]));
    assert_eq!(calls[1], with(&["--", "deploy@vm-db", "cd /srv 2>/dev/null; echo on-host"]));

    // Closing the task closes the master connection.
    cleanup_environment(&c.task_id);
    assert_eq!(fake.calls().last().unwrap(), &with(&["-O", "exit", "--", "deploy@vm-db"]));
}

#[tokio::test]
async fn an_unknown_host_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let c = ctx(d.path(), HOSTS);
    let r = call(&terminal::TerminalTool, json!({"command": "true", "host": "nope"}), &c).await;
    assert_eq!(r["error"], "unknown host 'nope'; known hosts: build, vm-db");
    let c = ctx(d.path(), "{}");
    let r = call(&terminal::TerminalTool, json!({"command": "true", "host": "nope"}), &c).await;
    assert_eq!(r["error"], "unknown host 'nope'; known hosts: none configured (hosts: in config.yaml)");
}

// ── docker ───────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn docker_starts_one_container_and_execs_in_it() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&fake, "    mounts: [\"/data:/data:ro\"]\n    memory: 1g\n"));
    let r = call(&terminal::TerminalTool, json!({"command": "echo inside"}), &c).await;
    assert_eq!(r["exit_code"], 0, "{r}");
    assert_eq!(r["output"].as_str().unwrap().trim(), "inside");
    let r = call(&terminal::TerminalTool, json!({"command": "pwd -P"}), &c).await;
    let real = std::fs::canonicalize(d.path()).unwrap();
    assert_eq!(r["output"].as_str().unwrap().trim(), real.to_string_lossy());

    let env = environment_for(&c).unwrap().unwrap();
    let Remote::Docker(docker) = env.as_ref() else { panic!("not docker") };
    let name = docker.container_name().to_string();
    assert!(name.starts_with("clite-") && name.len() == 18, "{name}");
    let cwd = d.path().to_string_lossy().into_owned();
    let calls = fake.calls();
    assert_eq!(calls.len(), 3, "one run, two execs: {calls:?}");
    let volume = format!("{cwd}:{cwd}");
    assert_eq!(
        calls[0],
        strings(&[
            "run",
            "-d",
            "--name",
            &name,
            "-v",
            "/data:/data:ro",
            "-v",
            &volume,
            "--memory",
            "1g",
            "--network",
            "none",
            "--entrypoint",
            "/bin/sh",
            "python:3.12-slim",
            "-c",
            "mkdir -p \"$1\" && exec sleep infinity",
            "sh",
            &cwd,
        ])
    );
    assert_eq!(calls[1], strings(&["exec", "-i", "-w", &cwd, &name, "/bin/sh", "-c", "echo inside"]));
    assert_eq!(calls[2], strings(&["exec", "-i", "-w", &cwd, &name, "/bin/sh", "-c", "pwd -P"]));

    cleanup_environment(&c.task_id);
    assert_eq!(fake.calls().last().unwrap(), &strings(&["rm", "-f", &name]));
}

#[tokio::test]
async fn docker_workdir_and_keep_container() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("sub")).unwrap();
    let fake = Fake::docker();
    let c = ctx(
        d.path(),
        &docker_yaml(&fake, "    keep_container: true\n    user: \"1000\"\n    network: bridge\n"),
    );
    let r = call(&terminal::TerminalTool, json!({"command": "pwd", "workdir": "sub"}), &c).await;
    assert!(r["output"].as_str().unwrap().trim().ends_with("/sub"), "{r}");
    let calls = fake.calls();
    let run = &calls[0];
    let at = |flag: &str| run[run.iter().position(|a| a == flag).unwrap() + 1].clone();
    assert_eq!(at("--user"), "1000");
    assert_eq!(at("--network"), "bridge");
    assert_eq!(calls[1][3], d.path().join("sub").to_string_lossy());
    cleanup_environment(&c.task_id);
    assert_eq!(fake.calls().len(), 2, "keep_container leaves it running");
}

#[tokio::test]
async fn docker_reports_a_missing_image_and_a_failed_start() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &format!("terminal:\n  backend: docker\n  docker:\n    binary: {}\n", fake.path()));
    let r = call(&terminal::TerminalTool, json!({"command": "true"}), &c).await;
    assert_eq!(r["exit_code"], 126);
    assert!(r["output"].as_str().unwrap().starts_with("terminal.docker.image is empty"), "{r}");
    assert!(fake.calls().is_empty());

    let broken = Fake::new("docker", "echo 'Unable to find image' >&2; exit 125");
    let c = ctx(d.path(), &docker_yaml(&broken, ""));
    let r = call(&terminal::TerminalTool, json!({"command": "true"}), &c).await;
    assert_eq!(r["exit_code"], 126);
    assert_eq!(r["output"], "could not start Docker container: Unable to find image");
}

/// A `docker` with a memory: its container has a name, and can be gone.
fn docker_with_state(dir: &Path) -> Fake {
    Fake::new(
        "docker",
        &format!(
            r#"up={dir}/up
case "$1" in
  run) [ -e "$up" ] && {{ echo 'Conflict. The container name is already in use' >&2; exit 125; }}
       touch "$up"; [ -e {dir}/fail ] && {{ echo 'no such image' >&2; exit 125; }}; echo id; exit 0;;
  inspect) [ -e "$up" ] && {{ echo true; exit 0; }}; echo 'No such object' >&2; exit 1;;
  exec) [ -e "$up" ] || {{ echo "Error response from daemon: No such container: $5" >&2; exit 1; }}
        cd "$4" || exit 1; exec /bin/sh -c "$8";;
  rm) rm -f "$up"; exit 0;;
esac
exit 0"#,
            dir = dir.display()
        ),
    )
}

#[tokio::test]
async fn docker_starts_again_after_a_failed_start_and_when_the_container_is_gone() {
    let d = tempfile::tempdir().unwrap();
    let fake = docker_with_state(d.path());
    let c = ctx(d.path(), &docker_yaml(&fake, ""));
    let runs = || fake.calls().iter().filter(|c| c[0] == "run").count();
    let echo = json!({"command": "echo here"});
    // Docker makes the container and then fails: its name must not stay taken.
    std::fs::write(d.path().join("fail"), "").unwrap();
    let r = call(&terminal::TerminalTool, echo.clone(), &c).await;
    assert!(r["output"].as_str().unwrap().contains("no such image"), "{r}");
    std::fs::remove_file(d.path().join("fail")).unwrap();
    let r = call(&terminal::TerminalTool, echo.clone(), &c).await;
    assert_eq!((r["output"].as_str().unwrap().trim(), runs()), ("here", 2), "{r}");
    // Removed from outside.
    std::fs::remove_file(d.path().join("up")).unwrap();
    let r = call(&terminal::TerminalTool, echo, &c).await;
    assert_eq!((r["output"].as_str().unwrap().trim(), runs()), ("here", 3), "{r}");
    // A program that only says so is not run a second time.
    let says = json!({"command": "echo again >> count; echo 'No such container: x'; exit 1"});
    let r = call(&terminal::TerminalTool, says, &c).await;
    assert_eq!((r["exit_code"].as_i64(), runs()), (Some(1), 3), "{r}");
    assert_eq!(std::fs::read_to_string(d.path().join("count")).unwrap(), "again\n");
    cleanup_environment(&c.task_id);
}

/// A call that is still under way when the session ends must not start another container, which
/// nobody would remove.
#[tokio::test]
async fn docker_starts_nothing_after_the_session_ended() {
    let d = tempfile::tempdir().unwrap();
    let fake = docker_with_state(d.path());
    let c = ctx(d.path(), &docker_yaml(&fake, ""));
    let environment = environment_for(&c).unwrap().unwrap();
    let r = call(&terminal::TerminalTool, json!({"command": "echo here"}), &c).await;
    assert_eq!(r["exit_code"], 0, "{r}");
    cleanup_environment(&c.task_id);
    let r = environment.execute("echo late", None, 5, None, 1000, &c.cancel).await;
    assert!(r.exit_code == 126 && r.output.contains("released"), "{}", r.output);
    assert_eq!(fake.calls().iter().filter(|c| c[0] == "run").count(), 1);
}

#[tokio::test]
async fn docker_client_gets_no_host_environment() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&fake, ""));
    let r = call(&terminal::TerminalTool, json!({"command": "env"}), &c).await;
    let keys: Vec<String> = r["output"]
        .as_str()
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, _)| k.to_string()))
        .collect();
    assert!(keys.contains(&"PATH".to_string()), "{keys:?}");
    for key in &keys {
        assert!(
            ["PATH", "PWD", "SHLVL", "_", "OLDPWD", "FAKE_LOG"].contains(&key.as_str())
                || key.starts_with("DOCKER_"),
            "{key} reached the docker client: {keys:?}"
        );
    }
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn docker_strict_sandbox_locks_the_container() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&fake, "    strict: true\n"));
    let r = call(&terminal::TerminalTool, json!({"command": "pwd -P"}), &c).await;
    assert_eq!(r["exit_code"], 0, "{r}");
    let workspace = std::fs::canonicalize(d.path().join(".home").join("workspace")).unwrap();
    let ws = workspace.to_string_lossy().into_owned();
    assert_eq!(r["output"].as_str().unwrap().trim(), ws);
    let run = &fake.calls()[0];
    // SAFETY: plain getters.
    let user = unsafe { format!("{}:{}", libc::getuid(), libc::getgid()) };
    let volume = format!("{ws}:{ws}");
    assert_eq!(
        run[4..],
        strings(&[
            "--security-opt",
            "no-new-privileges:true",
            "--cap-drop",
            "NET_RAW",
            "--cap-drop",
            "MKNOD",
            "--cap-drop",
            "SYS_CHROOT",
            "--pids-limit",
            "1024",
            "--env",
            "HOME=/tmp",
            "--user",
            &user,
            "--memory",
            "2g",
            "-v",
            &volume,
            "--network",
            "none",
            "--entrypoint",
            "/bin/sh",
            "python:3.12-slim",
            "-c",
            "mkdir -p \"$1\" && exec sleep infinity",
            "sh",
            &ws,
        ])[..]
    );

    // The file tools stay inside the workspace.
    std::fs::write(d.path().join("outside.txt"), "x").unwrap();
    let r = call(&file::ReadFileTool, json!({"path": d.path().join("outside.txt")}), &c).await;
    assert!(r["error"].as_str().unwrap().contains("is outside the sandbox workspace"), "{r}");
    let r = call(&file::WriteFileTool, json!({"path": "inside.txt", "content": "ok\n"}), &c).await;
    assert_eq!(r["created"], true, "{r}");
    assert_eq!(std::fs::read_to_string(workspace.join("inside.txt")).unwrap(), "ok\n");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn docker_strict_refuses_dangerous_mounts_and_networks() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&fake, "    strict: true\n    mounts: [\"~/.ssh:/keys:ro\"]\n"));
    let r = call(&terminal::TerminalTool, json!({"command": "true"}), &c).await;
    assert_eq!(r["exit_code"], 126);
    assert_eq!(r["output"], "refusing to mount ~/.ssh into the sandbox: it holds credentials (~/.ssh)");
    let c = ctx(d.path(), &docker_yaml(&fake, "    strict: true\n    network: host\n"));
    let r = call(&terminal::TerminalTool, json!({"command": "true"}), &c).await;
    assert_eq!(r["output"], "refusing network 'host' for the sandbox: it shares a namespace with the host");
    assert!(fake.calls().is_empty(), "nothing was started");
}

#[test]
fn mount_refusal_rules() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("agent-home");
    std::fs::create_dir_all(home.join("workspace")).unwrap();
    let user = dirs::home_dir();
    let protected = Protected {
        user_home: user.clone(),
        homes: vec![home.clone()],
        profiles_roots: vec![],
        core_roots: vec![d.path().join("code")],
    };
    let refuse = |p: &Path| mount_refusal(&p.to_string_lossy(), Some(&home.join("workspace")), &protected);
    assert_eq!(refuse(Path::new("/")).as_deref(), Some("it is the whole filesystem"));
    assert_eq!(refuse(Path::new("/etc/ssl")).as_deref(), Some("it is a system directory"));
    assert_eq!(
        refuse(&d.path().join("x").join("docker.sock")).as_deref(),
        Some("it is (or holds) the Docker socket, which controls the host")
    );
    assert_eq!(refuse(&d.path().join("code").join("src")).as_deref(), Some("it holds C-lite's own code"));
    assert_eq!(refuse(d.path()).as_deref(), Some("it holds C-lite's own code"));
    assert_eq!(refuse(&home.join("workspace")), None);
    assert_eq!(
        refuse(&home.join("config.yaml")).as_deref(),
        Some("it is inside the agent's home, which holds its settings and credentials")
    );
    assert_eq!(refuse(&d.path().join("project")), None);
    if let Some(user) = user {
        assert_eq!(refuse(&user).as_deref(), Some("it is the whole home directory"));
    }
}

#[tokio::test]
async fn docker_background_process_runs_through_the_client() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&fake, ""));
    let r = call(
        &terminal::TerminalTool,
        json!({"command": "echo bg-out; echo bg-err >&2", "background": true}),
        &c,
    )
    .await;
    let id = r["process_id"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
    let r = call(&process::ProcessTool, json!({"action": "wait", "process_id": id, "timeout": 10}), &c).await;
    assert_eq!(r["finished"], true, "{r}");
    let output = r["output"].as_str().unwrap();
    assert!(output.contains("bg-out") && output.contains("bg-err"), "{output}");
    let calls = fake.calls();
    let cwd = d.path().to_string_lossy();
    assert_eq!(
        calls[1],
        strings(&["exec", "-i", "-w", &cwd, &calls[0][3], "/bin/sh", "-c", "echo bg-out; echo bg-err >&2"])
    );
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn docker_execute_code_uses_the_containers_python() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&fake, ""));
    let r = call(&code::ExecuteCodeTool, json!({"code": "print(6 * 7)"}), &c).await;
    assert_eq!(r["stdout"].as_str().unwrap().trim(), "42", "{r}");
    let exec = &fake.calls()[1];
    assert_eq!(exec[0], "exec");
    assert_eq!(exec[7], "python3 -");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn docker_timeout_kills_the_client() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&fake, ""));
    let started = std::time::Instant::now();
    let r = call(&terminal::TerminalTool, json!({"command": "sleep 20", "timeout": 1}), &c).await;
    assert_eq!(r["exit_code"], 124, "{r}");
    assert_eq!(r["error"], "timed out after 1s");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    cleanup_environment(&c.task_id);
}

// ── the gate holds everywhere ────────────────────────────────────────────────────────────

#[tokio::test]
async fn refused_commands_never_reach_the_container_or_host() {
    let d = tempfile::tempdir().unwrap();
    let docker = Fake::docker();
    let c = ctx(d.path(), &docker_yaml(&docker, ""));
    let r = call(&terminal::TerminalTool, json!({"command": "rm -rf / __deny__"}), &c).await;
    assert_eq!(r["status"], "blocked", "{r}");
    assert!(docker.calls().is_empty());

    let ssh = Fake::ssh();
    let c = ctx(d.path(), &format!("{HOSTS}terminal: {{ssh: {{binary: {}}}}}", ssh.path()));
    let r = call(&terminal::TerminalTool, json!({"command": "__deny__", "host": "vm-db"}), &c).await;
    assert_eq!(r["status"], "blocked", "{r}");
    let c = ctx(d.path(), &ssh_yaml(&ssh, ""));
    let r = call(&terminal::TerminalTool, json!({"command": "__deny__", "background": true}), &c).await;
    assert_eq!(r["status"], "blocked", "{r}");
    let r = call(&code::ExecuteCodeTool, json!({"code": "print('__deny__')"}), &c).await;
    assert_eq!(r["status"], "blocked", "{r}");
    let r = call(&file::WriteFileTool, json!({"path": "x.denied", "content": "no"}), &c).await;
    assert!(r["error"].as_str().unwrap().starts_with("Refused to write"), "{r}");
    assert!(ssh.calls().is_empty(), "{:?}", ssh.calls());
}

// ── ssh ──────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ssh_backend_runs_in_the_configured_directory() {
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    let fake = Fake::ssh();
    let kh = d.path().join("known");
    let c = ctx(
        d.path(),
        &ssh_yaml(
            &fake,
            &format!("    cwd: {}\n    port: \"22\"\n    known_hosts: {}\n", remote.display(), kh.display()),
        ),
    );
    let r = call(&terminal::TerminalTool, json!({"command": "pwd"}), &c).await;
    assert_eq!(r["output"].as_str().unwrap().trim(), remote.to_string_lossy(), "{r}");
    let calls = fake.calls();
    let last = calls.last().unwrap();
    // Port 22 is the default and is not passed; the known_hosts file is.
    assert!(!last.contains(&"-p".to_string()), "{last:?}");
    assert!(last.contains(&format!("UserKnownHostsFile={}", kh.display())), "{last:?}");
    let script = format!("cd {} 2>/dev/null; pwd", quote(&remote.to_string_lossy()));
    assert_eq!(last[last.len() - 3..], strings(&["--", "me@build-box", &script])[..]);
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn ssh_reports_a_host_it_cannot_reach() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::new("ssh", "echo 'me@build-box: Permission denied (publickey).' >&2; exit 255");
    let c = ctx(d.path(), &ssh_yaml(&fake, ""));
    let r = call(&terminal::TerminalTool, json!({"command": "uptime"}), &c).await;
    assert_eq!(r["exit_code"], 126);
    assert_eq!(
        r["output"],
        "could not connect to me@build-box: me@build-box: Permission denied (publickey)."
    );
    assert_eq!(fake.calls().len(), 1, "only the probe ran");

    let c = ctx(d.path(), "terminal: {backend: ssh}");
    let r = call(&terminal::TerminalTool, json!({"command": "uptime"}), &c).await;
    assert!(r["error"].as_str().unwrap().starts_with("terminal.ssh.host is empty"), "{r}");
}

#[tokio::test]
async fn file_tools_work_over_ssh() {
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    let fake = Fake::ssh();
    let c = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: {}\n", remote.display())));

    let r = call(
        &file::WriteFileTool,
        json!({"path": "src/app.py", "content": "def main():\n    return 1\n"}),
        &c,
    )
    .await;
    assert_eq!(r["created"], true, "{r}");
    assert_eq!(r["checkpointed"], false);
    assert_eq!(r["path"], remote.join("src/app.py").to_string_lossy().as_ref());
    assert_eq!(std::fs::read_to_string(remote.join("src/app.py")).unwrap(), "def main():\n    return 1\n");
    let r = call(&file::ReadFileTool, json!({"path": "src/app.py"}), &c).await;
    assert_eq!(r["content"], "1|def main():\n2|    return 1", "{r}");
    let r = call(&file::ReadFileTool, json!({"path": "src/apq.py"}), &c).await;
    assert_eq!(r["suggestions"], json!([remote.join("src/app.py").to_string_lossy()]), "{r}");
    let r = call(&file::ReadFileTool, json!({"path": "src"}), &c).await;
    assert!(r["error"].as_str().unwrap().contains("is a directory"), "{r}");

    let r = call(
        &file::PatchTool,
        json!({"path": "src/app.py", "old_string": "return 1", "new_string": "return 2"}),
        &c,
    )
    .await;
    assert_eq!(r["replacements"], 1, "{r}");
    assert!(r["diff"].as_str().unwrap().contains("+    return 2"));
    assert_eq!(std::fs::read_to_string(remote.join("src/app.py")).unwrap(), "def main():\n    return 2\n");

    let patch =
        "*** Add File: notes.txt\n+hello\n*** Update File: src/app.py\n@@\n-    return 2\n+    return 3\n";
    let r = call(&file::PatchTool, json!({"mode": "patch", "patch": patch}), &c).await;
    assert_eq!(r["count"], 2, "{r}");
    assert_eq!(std::fs::read_to_string(remote.join("notes.txt")).unwrap(), "hello\n");
    assert!(std::fs::read_to_string(remote.join("src/app.py")).unwrap().contains("return 3"));

    std::fs::write(remote.join("blob.bin"), b"ab\0cd").unwrap();
    let r = call(&file::ReadFileTool, json!({"path": "blob.bin"}), &c).await;
    assert!(r["error"].as_str().unwrap().contains("looks like a binary file (5 bytes)"), "{r}");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn file_changes_over_ssh_are_checkpointed_and_rolled_back_on_the_host() {
    use crate::checkpoints;
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    std::fs::write(remote.join("keep.txt"), "old\n").unwrap();
    std::fs::write(remote.join("raw.bin"), [0xffu8, 0, 1, 0xfe]).unwrap();
    std::fs::write(remote.join("gone.txt"), "bring me back\n").unwrap();
    let fake = Fake::ssh();
    let c = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: {}\n", remote.display())));
    assert_eq!(checkpoints::begin_turn(&c.session_state, &c.paths, "s1"), 1);

    let r = call(&file::WriteFileTool, json!({"path": "keep.txt", "content": "new\n"}), &c).await;
    assert_eq!(r["checkpointed"], true, "{r}");
    let r = call(&file::WriteFileTool, json!({"path": "raw.bin", "content": "text now"}), &c).await;
    assert_eq!(r["checkpointed"], true, "{r}");
    let r = call(&file::WriteFileTool, json!({"path": "made.txt", "content": "x"}), &c).await;
    assert_eq!(r["created"], true, "{r}");
    let r =
        call(&file::PatchTool, json!({"mode": "patch", "patch": "*** Delete File: gone.txt\n"}), &c).await;
    assert_eq!(r["count"], 1, "{r}");
    assert!(!remote.join("gone.txt").exists());
    // A second edit in the same turn keeps the state from before the turn.
    let r =
        call(&file::PatchTool, json!({"path": "keep.txt", "old_string": "new", "new_string": "newer"}), &c)
            .await;
    assert_eq!(r["replacements"], 1, "{r}");

    let groups = checkpoints::list(&c.paths, "s1");
    assert_eq!(groups.len(), 1);
    let kinds: Vec<(&str, &str)> =
        groups[0].changes.iter().map(|ch| (ch.kind.as_str(), ch.path.rsplit('/').next().unwrap())).collect();
    assert_eq!(
        kinds,
        vec![
            ("modified", "keep.txt"),
            ("modified", "raw.bin"),
            ("created", "made.txt"),
            ("deleted", "gone.txt")
        ]
    );
    let remote_ref = groups[0].changes[0].remote.clone().expect("a remote change");
    assert_eq!((remote_ref.backend.as_str(), remote_ref.host.as_str()), ("ssh", "me@build-box"));
    cleanup_environment(&c.task_id);

    // A host that is no longer configured is reported, not guessed, and nothing is given up.
    let r = checkpoints::rollback(&c.paths, "s1", 1, &Config::default());
    assert!(r.restored.is_empty() && r.removed.is_empty() && r.kept, "{r:?}");
    assert_eq!(r.skipped.len(), 4);
    assert!(r.skipped[0].0.starts_with("me@build-box:/"), "{r:?}");
    assert!(r.skipped[0].1.contains("no longer configured"), "{r:?}");
    assert_eq!(checkpoints::list(&c.paths, "s1"), groups);

    // With the host back, over a fresh connection.
    let r = checkpoints::rollback(&c.paths, "s1", 1, &c.config);
    assert!(r.skipped.is_empty() && !r.kept, "{r:?}");
    assert_eq!(r.restored.len(), 3);
    assert_eq!(r.removed, vec![format!("me@build-box:{}", remote.join("made.txt").display())]);
    assert_eq!(std::fs::read_to_string(remote.join("keep.txt")).unwrap(), "old\n");
    assert_eq!(std::fs::read(remote.join("raw.bin")).unwrap(), vec![0xffu8, 0, 1, 0xfe]);
    assert_eq!(std::fs::read_to_string(remote.join("gone.txt")).unwrap(), "bring me back\n");
    assert!(!remote.join("made.txt").exists());
    assert!(checkpoints::list(&c.paths, "s1").is_empty());
    // The rollback closed the connection it opened.
    assert_eq!(
        fake.calls().last().unwrap()[fake.calls().last().unwrap().len() - 4..],
        strings(&["-O", "exit", "--", "me@build-box"])
    );
}

/// A script stays executable, a link stays a link, and what the login shell prints or ssh warns
/// about ends up in no file and no answer.
#[tokio::test]
async fn a_remote_file_keeps_its_mode_whatever_the_login_shell_says() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("it's a remote");
    std::fs::create_dir(&remote).unwrap();
    let script = remote.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho one\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
    std::os::unix::fs::symlink(&script, remote.join("link.sh")).unwrap();
    std::fs::write(remote.join("locked.txt"), "a\n").unwrap();
    std::fs::set_permissions(remote.join("locked.txt"), std::fs::Permissions::from_mode(0o444)).unwrap();
    let fake = Fake::new(
        "ssh",
        r#"echo 'Warning: Permanently added the host' >&2
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
shift
[ "$#" -eq 0 ] && exit 0
echo 'Welcome to build-box!'
exec /bin/sh -c "$1""#,
    );
    let c = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: \"{}\"\n", remote.display())));
    for (path, old, new) in [("link.sh", "one", "two"), ("run.sh", "two", "three"), ("locked.txt", "a", "b")]
    {
        let args = json!({"path": path, "old_string": old, "new_string": new});
        let r = call(&file::PatchTool, args, &c).await;
        assert_eq!(r["replacements"], 1, "{r}");
    }
    assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho three\n");
    assert_eq!((mode(&script), mode(&remote.join("locked.txt"))), (0o750, 0o444));
    assert!(remote.join("link.sh").is_symlink());
    let r = call(&file::WriteFileTool, json!({"path": "new.txt", "content": ""}), &c).await;
    assert_eq!(r["created"], true, "{r}");
    std::fs::write(remote.join("plain.txt"), "").unwrap();
    assert_eq!(mode(&remote.join("new.txt")), mode(&remote.join("plain.txt")));
    let r = call(&file::ReadFileTool, json!({"path": "locked.txt"}), &c).await;
    assert_eq!(r["content"], "1|b", "{r}");
    let r = call(&file::WriteFileTool, json!({"path": "../it's a remote", "content": "x"}), &c).await;
    assert!(r["error"].as_str().unwrap().contains("it is a directory"), "{r}");
    let mut left: Vec<_> =
        std::fs::read_dir(&remote).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    left.sort();
    assert_eq!(left, ["link.sh", "locked.txt", "new.txt", "plain.txt", "run.sh"]);
    cleanup_environment(&c.task_id);
}

/// A host that stops answering is not one where the file is missing, and a transfer that is cut
/// off changes nothing.
#[tokio::test]
async fn a_host_that_stops_answering_changes_no_file_and_no_checkpoint() {
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    std::fs::write(remote.join("a.txt"), "one\n").unwrap();
    let state = d.path().join("state");
    let fake = Fake::new(
        "ssh",
        &format!(
            r#"while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
shift
[ "$#" -eq 0 ] && exit 0
case "$(cat {state} 2>/dev/null)" in
  down) echo 'Connection to build-box closed.' >&2; exit 255;;
  cut) case "$1" in *'base64 -d'*) head -c 8 | /bin/sh -c "$1"; exit $?;; esac;;
esac
exec /bin/sh -c "$1""#,
            state = state.display()
        ),
    );
    let c = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: {}\n", remote.display())));
    crate::checkpoints::begin_turn(&c.session_state, &c.paths, "s1");
    let r = call(&file::ReadFileTool, json!({"path": "a.txt"}), &c).await;
    assert_eq!(r["content"], "1|one", "{r}");
    let write = json!({"path": "a.txt", "content": "a longer text than before\n"});
    let patch = json!({"mode": "patch", "patch": "*** Add File: a.txt\n+another longer text\n"});
    for (now, reason) in [("down", "Connection to build-box closed."), ("cut", "did not arrive whole")] {
        std::fs::write(&state, now).unwrap();
        for (tool, args) in [(&file::WriteFileTool as &dyn Tool, &write), (&file::PatchTool, &patch)] {
            let r = call(tool, args.clone(), &c).await;
            assert!(r["error"].as_str().unwrap().contains(reason), "{now}: {r}");
        }
        assert_eq!(std::fs::read_to_string(remote.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_dir(&remote).unwrap().count(), 1, "a temp file was left");
    }
    std::fs::write(&state, "down").unwrap();
    let r = call(&file::ReadFileTool, json!({"path": "a.txt"}), &c).await;
    assert!(r["error"].as_str().unwrap().contains("could not read"), "{r}");
    assert!(crate::checkpoints::list(&c.paths, "s1").is_empty());
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn search_runs_as_one_remote_program() {
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote");
    std::fs::create_dir_all(remote.join("pkg")).unwrap();
    std::fs::create_dir_all(remote.join("node_modules")).unwrap();
    std::fs::write(remote.join("pkg/a.py"), "x = 1\nneedle = 2\n").unwrap();
    std::fs::write(remote.join("pkg/b.txt"), "needle here\n").unwrap();
    std::fs::write(remote.join("node_modules/c.py"), "needle\n").unwrap();
    let fake = Fake::ssh();
    let c = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: {}\n", remote.display())));

    let r = call(&search::SearchFilesTool, json!({"pattern": "needle", "file_glob": "*.py"}), &c).await;
    assert_eq!(r["matches"], json!(["pkg/a.py:2: needle = 2"]), "{r}");
    assert_eq!(r["files_with_matches"], 1);
    assert_eq!(r["root"], remote.to_string_lossy().as_ref());

    let search_call =
        fake.calls().into_iter().find(|c| c.last().unwrap().contains("exec python3 -")).unwrap();
    let command = search_call.last().unwrap();
    assert!(command.contains("command -v python3 >/dev/null 2>&1 || exit 127; exec python3 - "), "{command}");
    let payload = command.rsplit(' ').next().unwrap();
    let request: Value =
        serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(payload).unwrap()).unwrap();
    assert_eq!(request["target"], "content");
    assert_eq!(request["root"], remote.to_string_lossy().as_ref());
    assert_eq!(request["file_glob"], "*.py");
    assert_eq!(request["limit"], 50);
    assert_eq!(request["deadline_secs"], 30);
    assert_eq!(request["max_files"], 20000);
    assert_eq!(request["skip_dirs"][0], ".bun");
    assert_eq!(request.as_object().unwrap().len(), 14);

    let r = call(&search::SearchFilesTool, json!({"pattern": "*.py", "target": "files"}), &c).await;
    assert_eq!(r["files"], json!(["pkg/a.py"]), "{r}");
    let r = call(&search::SearchFilesTool, json!({"pattern": "(", "path": "pkg"}), &c).await;
    assert!(r["error"].as_str().unwrap().starts_with("invalid regular expression"), "{r}");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn search_walks_file_by_file_without_remote_python() {
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote");
    std::fs::create_dir_all(remote.join("pkg")).unwrap();
    std::fs::write(remote.join("pkg/a.py"), "needle = 2\n").unwrap();
    std::fs::write(remote.join("top.py"), "no\n").unwrap();
    // A host without python3: the search program never starts.
    let fake = Fake::new(
        "ssh",
        r#"while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
shift
[ "$#" -eq 0 ] && exit 0
case "$1" in *"exec python3 -"*) exit 127;; esac
exec /bin/sh -c "$1""#,
    );
    let c = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: {}\n", remote.display())));
    let r = call(&search::SearchFilesTool, json!({"pattern": "needle"}), &c).await;
    assert_eq!(r["matches"], json!(["pkg/a.py:1: needle = 2"]), "{r}");
    let r = call(&search::SearchFilesTool, json!({"pattern": "*.py", "target": "files"}), &c).await;
    assert_eq!(r["files"], json!(["top.py", "pkg/a.py"]), "{r}");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn ssh_background_uses_its_own_connection() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::ssh();
    let c = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: {}\n    key: /keys/k\n", d.path().display())));
    let r = call(&terminal::TerminalTool, json!({"command": "echo bg", "background": true}), &c).await;
    let id = r["process_id"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
    let r = call(&process::ProcessTool, json!({"action": "wait", "process_id": id, "timeout": 10}), &c).await;
    assert_eq!(r["output"].as_str().unwrap().trim(), "bg", "{r}");
    let calls = fake.calls();
    let script = format!("cd {} 2>/dev/null; echo bg", quote(&d.path().to_string_lossy()));
    assert_eq!(
        calls.last().unwrap(),
        &strings(&[
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlMaster=no",
            "-i",
            "/keys/k",
            "--",
            "me@build-box",
            &script
        ])
    );
    cleanup_environment(&c.task_id);
}

// ── file tools on a named host ───────────────────────────────────────────────────────────

/// A user who gives the same answer to every approval card, and remembers each card.
struct User {
    answer: clite_core::ApprovalChoice,
    asked: std::sync::Mutex<Vec<clite_core::ApprovalRequest>>,
}

#[async_trait::async_trait]
impl clite_core::Approver for User {
    async fn approve(&self, request: clite_core::ApprovalRequest) -> clite_core::ApprovalChoice {
        self.asked.lock().unwrap().push(request);
        self.answer
    }
}

impl User {
    fn answering(answer: clite_core::ApprovalChoice) -> Arc<User> {
        Arc::new(User { answer, asked: std::sync::Mutex::new(Vec::new()) })
    }
    fn asked(&self) -> Vec<clite_core::ApprovalRequest> {
        self.asked.lock().unwrap().clone()
    }
}

/// An inventory whose `vm-db` works in `remote`, reached through the fake `ssh`; this task's
/// own backend is local, so only the `host` argument goes there.
fn host_ctx(dir: &Path, remote: &Path, fake: &Fake, user: &Arc<User>) -> ToolContext {
    let yaml = format!(
        "hosts:\n  vm-db: {{address: vm-db, user: deploy, port: 2222, cwd: \"{}\"}}\n  build: {{address: 10.0.0.5}}\n\
         terminal: {{ssh: {{binary: {}}}}}\n",
        remote.display(),
        fake.path()
    );
    let mut c = ctx(dir, &yaml);
    c.approver = user.clone() as Arc<dyn clite_core::Approver>;
    c
}

fn remote_dir(d: &Path) -> PathBuf {
    let remote = d.join("remote");
    std::fs::create_dir(&remote).unwrap();
    remote
}

#[test]
fn file_tool_schemas_offer_the_hosts() {
    let tools: [&dyn Tool; 4] =
        [&file::ReadFileTool, &file::WriteFileTool, &file::PatchTool, &search::SearchFilesTool];
    let config = Config::from_yaml_asking(HOSTS).unwrap();
    for tool in tools {
        assert!(
            tool.parameters_for(&Config::default())["properties"].get("host").is_none(),
            "{}",
            tool.name()
        );
        let schema = tool.parameters_for(&config);
        assert_eq!(schema["properties"]["host"]["type"], "string", "{}", tool.name());
        assert_eq!(schema["properties"]["host"]["enum"], json!(["build", "vm-db"]), "{}", tool.name());
        let description = schema["properties"]["host"]["description"].as_str().unwrap();
        assert!(description.contains("relative paths resolve against that machine's working directory"));
        assert!(description.contains("- vm-db (deploy@vm-db): PostgreSQL primary; backups at /srv/backup"));
        assert!(description.contains("- build (10.0.0.5)"), "{description}");
        // Everything else is the plain schema.
        let mut without = schema.clone();
        without["properties"].as_object_mut().unwrap().remove("host");
        assert_eq!(without, tool.parameters(), "{}", tool.name());
    }
}

#[tokio::test]
async fn file_tools_work_on_a_named_host() {
    let d = tempfile::tempdir().unwrap();
    let remote = remote_dir(d.path());
    let fake = Fake::ssh();
    let user = User::answering(clite_core::ApprovalChoice::Deny);
    let c = host_ctx(d.path(), &remote, &fake, &user);

    // A new file: no question.
    let r = call(
        &file::WriteFileTool,
        json!({"path": "app/main.py", "content": "def main():\n    return 1\n", "host": "vm-db"}),
        &c,
    )
    .await;
    assert_eq!(r["created"], true, "{r}");
    assert_eq!(r["path"], remote.join("app/main.py").to_string_lossy().as_ref());
    assert_eq!(std::fs::read_to_string(remote.join("app/main.py")).unwrap(), "def main():\n    return 1\n");
    assert!(!d.path().join("app").exists(), "nothing written here");

    let r = call(&file::ReadFileTool, json!({"path": "app/main.py", "host": "vm-db"}), &c).await;
    assert_eq!(r["content"], "1|def main():\n2|    return 1", "{r}");
    // Without `host`, the same relative path is this machine's (and is not there).
    let r = call(&file::ReadFileTool, json!({"path": "app/main.py"}), &c).await;
    assert!(r["error"].as_str().unwrap().starts_with("File not found"), "{r}");

    let r = call(
        &file::PatchTool,
        json!({"path": "app/main.py", "old_string": "return 1", "new_string": "return 2", "host": "vm-db"}),
        &c,
    )
    .await;
    assert_eq!(r["replacements"], 1, "{r}");
    let patch =
        "*** Add File: notes.txt\n+hello\n*** Update File: app/main.py\n@@\n-    return 2\n+    return 3\n";
    let r = call(&file::PatchTool, json!({"mode": "patch", "patch": patch, "host": "vm-db"}), &c).await;
    assert_eq!(r["count"], 2, "{r}");
    assert_eq!(std::fs::read_to_string(remote.join("notes.txt")).unwrap(), "hello\n");
    assert!(std::fs::read_to_string(remote.join("app/main.py")).unwrap().contains("return 3"));

    let r =
        call(&search::SearchFilesTool, json!({"pattern": "return \\d", "path": "app", "host": "vm-db"}), &c)
            .await;
    assert_eq!(r["matches"], json!(["main.py:2: return 3"]), "{r}");
    let r =
        call(&search::SearchFilesTool, json!({"pattern": "*.txt", "target": "files", "host": "vm-db"}), &c)
            .await;
    assert_eq!(r["files"], json!(["notes.txt"]), "{r}");

    assert!(user.asked().is_empty(), "creating and editing asks nothing: {:?}", user.asked());
    // Everything went to vm-db as deploy, on its port, over one shared connection.
    let calls = fake.calls();
    assert!(!calls.is_empty());
    for args in &calls {
        assert!(args.contains(&"deploy@vm-db".to_string()), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-p", "2222"]), "{args:?}");
    }
    let env = host_environment(&c, "vm-db").unwrap();
    let control = format!("ControlPath={}", env.as_ssh().unwrap().control_path());
    assert!(calls.iter().all(|a| a.contains(&control)), "{calls:?}");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn file_tools_refuse_an_unknown_host() {
    let d = tempfile::tempdir().unwrap();
    let remote = remote_dir(d.path());
    let fake = Fake::ssh();
    let user = User::answering(clite_core::ApprovalChoice::Once);
    let c = host_ctx(d.path(), &remote, &fake, &user);
    let expected = "unknown host 'nope'; known hosts: build, vm-db";
    let r = call(&file::ReadFileTool, json!({"path": "a.txt", "host": "nope"}), &c).await;
    assert_eq!(r["error"], expected);
    let r = call(&file::WriteFileTool, json!({"path": "a.txt", "content": "x", "host": "nope"}), &c).await;
    assert_eq!(r["error"], expected);
    let r = call(
        &file::PatchTool,
        json!({"path": "a.txt", "old_string": "x", "new_string": "y", "host": "nope"}),
        &c,
    )
    .await;
    assert_eq!(r["error"], expected);
    let r = call(
        &file::PatchTool,
        json!({"mode": "patch", "patch": "*** Add File: a.txt\n+x\n", "host": "nope"}),
        &c,
    )
    .await;
    assert_eq!(r["error"], expected);
    let r = call(&search::SearchFilesTool, json!({"pattern": "x", "host": "nope"}), &c).await;
    assert_eq!(r["error"], expected);
    assert!(!d.path().join("a.txt").exists() && !remote.join("a.txt").exists());
    assert!(fake.calls().is_empty() && user.asked().is_empty());
}

#[tokio::test]
async fn replacing_a_file_on_a_named_host_asks() {
    let d = tempfile::tempdir().unwrap();
    let remote = remote_dir(d.path());
    std::fs::write(remote.join("app.conf"), "port=1\n").unwrap();
    let fake = Fake::ssh();
    let args = |content: &str| json!({"path": "app.conf", "content": content, "host": "vm-db"});

    // No: nothing is written.
    let user = User::answering(clite_core::ApprovalChoice::Deny);
    let c = host_ctx(d.path(), &remote, &fake, &user);
    let r = call(&file::WriteFileTool, args("port=2\n"), &c).await;
    assert_eq!(r["status"], "blocked", "{r}");
    assert!(r["error"].as_str().unwrap().starts_with("Refused to write"), "{r}");
    assert_eq!(std::fs::read_to_string(remote.join("app.conf")).unwrap(), "port=1\n");
    let asked = user.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].pattern_keys, ["host_file_overwrite"]);
    assert_eq!(asked[0].description, "replace a file on vm-db");
    assert_eq!(asked[0].command, format!("replace {} on vm-db", remote.join("app.conf").display()));
    assert_eq!(asked[0].tool_name, "write_file");
    assert!(asked[0].choices.contains(&clite_core::ApprovalChoice::Session), "a yes may be remembered");
    cleanup_environment(&c.task_id);

    // Yes for the session: replaced, and the next replacement in the session is not asked again.
    let user = User::answering(clite_core::ApprovalChoice::Session);
    let c = host_ctx(d.path(), &remote, &fake, &user);
    let r = call(&file::WriteFileTool, args("port=2\n"), &c).await;
    assert_eq!(r["created"], false, "{r}");
    assert_eq!(std::fs::read_to_string(remote.join("app.conf")).unwrap(), "port=2\n");
    let r = call(&file::WriteFileTool, args("port=3\n"), &c).await;
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(std::fs::read_to_string(remote.join("app.conf")).unwrap(), "port=3\n");
    assert_eq!(user.asked().len(), 1);

    // A new file and a replace-mode edit ask nothing.
    let user = User::answering(clite_core::ApprovalChoice::Deny);
    let mut c = host_ctx(d.path(), &remote, &fake, &user);
    c.task_id = format!("{}-b", c.task_id);
    let r =
        call(&file::WriteFileTool, json!({"path": "new.conf", "content": "x\n", "host": "vm-db"}), &c).await;
    assert_eq!(r["created"], true, "{r}");
    let r = call(
        &file::PatchTool,
        json!({"path": "app.conf", "old_string": "port=3", "new_string": "port=4", "host": "vm-db"}),
        &c,
    )
    .await;
    assert_eq!(r["replacements"], 1, "{r}");
    assert!(user.asked().is_empty(), "{:?}", user.asked());

    // The same replacement through the SSH backend (no `host`) keeps today's rules.
    let backend = ctx(d.path(), &ssh_yaml(&fake, &format!("    cwd: \"{}\"\n", remote.display())));
    let r = call(&file::WriteFileTool, json!({"path": "app.conf", "content": "port=5\n"}), &backend).await;
    assert_eq!(r["created"], false, "{r}");
    cleanup_environment(&c.task_id);
    cleanup_environment(&backend.task_id);
}

#[tokio::test]
async fn deleting_a_file_on_a_named_host_asks() {
    let d = tempfile::tempdir().unwrap();
    let remote = remote_dir(d.path());
    std::fs::write(remote.join("old.log"), "x\n").unwrap();
    std::fs::write(remote.join("app.conf"), "port=1\n").unwrap();
    let fake = Fake::ssh();
    let patch = "*** Delete File: old.log\n*** Add File: app.conf\n+port=2\n*** Add File: fresh.txt\n+hi\n";

    let user = User::answering(clite_core::ApprovalChoice::Deny);
    let c = host_ctx(d.path(), &remote, &fake, &user);
    let r = call(&file::PatchTool, json!({"mode": "patch", "patch": patch, "host": "vm-db"}), &c).await;
    assert_eq!(r["status"], "blocked", "{r}");
    assert!(r["error"].as_str().unwrap().starts_with("Refused to change files on vm-db"), "{r}");
    let (conf, log) = (remote.join("app.conf"), remote.join("old.log"));
    assert_eq!(r["denied_paths"], json!([conf.to_string_lossy(), log.to_string_lossy()]));
    // Nothing of the patch was applied.
    assert!(log.exists() && !remote.join("fresh.txt").exists());
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), "port=1\n");
    let asked = user.asked();
    assert_eq!(asked.len(), 1, "one question for the whole patch");
    assert_eq!(asked[0].pattern_keys, ["host_file_delete", "host_file_overwrite"]);
    assert_eq!(asked[0].description, "replace a file on vm-db; delete a file on vm-db");
    assert_eq!(asked[0].command, format!("replace {}; delete {} on vm-db", conf.display(), log.display()));
    assert_eq!(asked[0].tool_name, "patch");
    cleanup_environment(&c.task_id);

    let user = User::answering(clite_core::ApprovalChoice::Once);
    let c = host_ctx(d.path(), &remote, &fake, &user);
    let r = call(&file::PatchTool, json!({"mode": "patch", "patch": patch, "host": "vm-db"}), &c).await;
    assert_eq!(r["count"], 3, "{r}");
    assert!(!log.exists());
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), "port=2\n");
    assert_eq!(user.asked().len(), 1);
    // Updates and new files only: no question.
    let update = "*** Update File: app.conf\n@@\n-port=2\n+port=3\n*** Add File: other.txt\n+x\n";
    let r = call(&file::PatchTool, json!({"mode": "patch", "patch": update, "host": "vm-db"}), &c).await;
    assert_eq!(r["count"], 2, "{r}");
    assert_eq!(user.asked().len(), 1);
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn plan_mode_refuses_replacing_and_deleting_on_a_named_host() {
    let d = tempfile::tempdir().unwrap();
    let remote = remote_dir(d.path());
    std::fs::write(remote.join("app.conf"), "port=1\n").unwrap();
    let fake = Fake::ssh();
    let user = User::answering(clite_core::ApprovalChoice::Once);
    let mut c = host_ctx(d.path(), &remote, &fake, &user);
    c.mode = clite_core::PermissionMode::Plan;
    let r =
        call(&file::WriteFileTool, json!({"path": "app.conf", "content": "x", "host": "vm-db"}), &c).await;
    assert_eq!(r["status"], "blocked", "{r}");
    assert!(r["error"].as_str().unwrap().contains(crate::gate::PLAN_REFUSAL), "{r}");
    let r = call(
        &file::PatchTool,
        json!({"mode": "patch", "patch": "*** Delete File: app.conf\n", "host": "vm-db"}),
        &c,
    )
    .await;
    assert_eq!(r["status"], "blocked", "{r}");
    assert!(r["error"].as_str().unwrap().contains(crate::gate::PLAN_REFUSAL), "{r}");
    assert_eq!(std::fs::read_to_string(remote.join("app.conf")).unwrap(), "port=1\n");
    assert!(user.asked().is_empty(), "plan mode refuses without asking");
    cleanup_environment(&c.task_id);
}

#[tokio::test]
async fn file_changes_on_a_named_host_are_checkpointed_and_rolled_back() {
    use crate::checkpoints;
    let d = tempfile::tempdir().unwrap();
    let remote = remote_dir(d.path());
    std::fs::write(remote.join("keep.txt"), "old\n").unwrap();
    std::fs::write(remote.join("gone.txt"), "bring me back\n").unwrap();
    let fake = Fake::ssh();
    let user = User::answering(clite_core::ApprovalChoice::Once);
    let c = host_ctx(d.path(), &remote, &fake, &user);
    assert_eq!(checkpoints::begin_turn(&c.session_state, &c.paths, "s1"), 1);

    let r = call(&file::WriteFileTool, json!({"path": "keep.txt", "content": "new\n", "host": "vm-db"}), &c)
        .await;
    assert_eq!(r["checkpointed"], true, "{r}");
    let r =
        call(&file::WriteFileTool, json!({"path": "made.txt", "content": "x", "host": "vm-db"}), &c).await;
    assert_eq!(r["created"], true, "{r}");
    let r = call(
        &file::PatchTool,
        json!({"mode": "patch", "patch": "*** Delete File: gone.txt\n", "host": "vm-db"}),
        &c,
    )
    .await;
    assert_eq!(r["count"], 1, "{r}");
    assert_eq!(user.asked().len(), 2, "the replacement and the deletion were asked about");

    let groups = checkpoints::list(&c.paths, "s1");
    assert_eq!(groups.len(), 1);
    let kinds: Vec<&str> = groups[0].changes.iter().map(|ch| ch.kind.as_str()).collect();
    assert_eq!(kinds, ["modified", "created", "deleted"]);
    let remote_ref = groups[0].changes[0].remote.clone().expect("a remote change");
    assert_eq!(
        (remote_ref.backend.as_str(), remote_ref.host.as_str(), remote_ref.port.as_str()),
        ("ssh", "deploy@vm-db", "2222")
    );
    // The inventory machine is found again by address and port, not by another port.
    assert!(ssh_for_checkpoint(&c.config, "deploy@vm-db", "2222", &c.paths.home).is_some());
    assert!(ssh_for_checkpoint(&c.config, "deploy@vm-db", "22", &c.paths.home).is_none());
    cleanup_environment(&c.task_id);

    let r = checkpoints::rollback(&c.paths, "s1", 1, &c.config);
    assert!(r.skipped.is_empty() && !r.kept, "{r:?}");
    assert_eq!(r.restored.len(), 2, "{r:?}");
    assert_eq!(r.removed, vec![format!("deploy@vm-db:{}", remote.join("made.txt").display())]);
    assert_eq!(std::fs::read_to_string(remote.join("keep.txt")).unwrap(), "old\n");
    assert_eq!(std::fs::read_to_string(remote.join("gone.txt")).unwrap(), "bring me back\n");
    assert!(!remote.join("made.txt").exists());
    assert!(checkpoints::list(&c.paths, "s1").is_empty());
}

// ── provisioning: a script with a secret on stdin, and an upload ─────────────────────────

#[tokio::test]
async fn a_provisioning_script_gets_its_input_on_stdin_and_an_upload_lands_whole() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::ssh();
    let c = ctx(d.path(), &format!("{HOSTS}terminal: {{ssh: {{binary: {}}}}}", fake.path()));
    let env = host_environment(&c, "vm-db").unwrap();
    let cancel = clite_core::CancellationToken::new();
    let ran = env
        .run_script(
            "IFS= read -r code; echo \"len ${#code}\"; exit 4",
            Some("s3cr3t-code"),
            30,
            4096,
            &cancel,
        )
        .await;
    assert_eq!(ran.exit_code, 4, "{}", ran.output);
    assert!(ran.output.contains("len 11"), "{}", ran.output);
    // The secret is on no command line.
    assert!(fake.calls().iter().flatten().all(|a| !a.contains("s3cr3t-code")));

    let target = d.path().join("staged/relaydesk");
    let bytes: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
    env.upload(&target.to_string_lossy(), bytes.clone()).await.unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
    cleanup_environment(&c.task_id);
}

#[test]
fn a_password_held_for_the_session_answers_first_and_is_forgotten() {
    let host = "held-test-host";
    assert!(credentials::lookup(host, "bos", credentials::Source::Env, "CLITE_TEST_NO_SUCH_VAR").is_err());
    credentials::hold_for_session(host, "bos", credentials::Secret::new("typed-pw".into())).unwrap();
    let got = credentials::lookup(host, "bos", credentials::Source::Env, "CLITE_TEST_NO_SUCH_VAR").unwrap();
    assert_eq!(got.expose(), "typed-pw");
    assert!(
        crate::gate::redact("pw typed-pw here").contains("pw ")
            && !crate::gate::redact("typed-pw").contains("typed-pw")
    );
    credentials::forget(Some(host));
    assert!(credentials::lookup(host, "bos", credentials::Source::Env, "CLITE_TEST_NO_SUCH_VAR").is_err());
    assert!(credentials::hold_for_session(host, "bos", credentials::Secret::new(String::new())).is_err());
}
