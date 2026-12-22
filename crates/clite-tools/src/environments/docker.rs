//! Docker execution: one container per task, the working directory bind-mounted in (port of
//! `environments/docker.py`).
//!
//! The host working directory is mounted at the same path inside the container, so paths
//! mean the same thing on both sides and the file tools (which run on the host against that
//! mount) see exactly the files the container does. Credentials are not passed in: the
//! container starts with a bare environment, and the `docker` client itself only gets the
//! host's `DOCKER_*` settings and `PATH`.
//!
//! Config (`terminal.docker.*`): `image` (required), `mounts`, `network` (default `none`),
//! `user`, `memory`, `keep_container`, `strict`, and `binary` (clite-rust only: the client
//! to run, default `docker` on PATH).
//!
//! **Strict mode** is the locked sandbox. Its rules are code, not settings: nothing is
//! mounted that holds C-lite's code, the agent's home, credential directories, the whole home
//! directory, a system directory or the Docker socket; the container cannot gain privileges,
//! drops raw sockets and device creation, has a process limit and (by default) a 2 GB memory
//! cap, runs as the host user, and never shares the host's network namespace; the file tools
//! are confined to the mounted paths.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clite_core::{CancellationToken, Config, ToolContext};

use super::client::{self, ClientRun};
use crate::env::{ExecResult, Stop};
use crate::gate::file_safety::{Scope, expand_user, lexical, resolve};

const CREDENTIAL_DIRS: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube", ".docker", ".config/gcloud", ".azure"];
const SYSTEM_DIRS: &[&str] = &[
    "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/var", "/run", "/proc", "/sys", "/dev",
    "/root",
];
const CLIENT_ENV: &[&str] =
    &["DOCKER_HOST", "DOCKER_CONFIG", "DOCKER_CONTEXT", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"];
/// How long the start of a container may take: the first one of an image also downloads it.
const START_LIMIT: Duration = Duration::from_secs(600);

/// `terminal.docker.*`, read when the environment is created.
#[derive(Debug, Clone, Default)]
pub struct DockerSettings {
    pub image: String,
    pub mounts: Vec<String>,
    pub network: String,
    pub user: String,
    pub memory: String,
    pub keep_container: bool,
    pub strict: bool,
    pub binary: String,
}

impl DockerSettings {
    pub fn from_config(config: &Config) -> Self {
        let network = config.get_str("terminal.docker.network");
        DockerSettings {
            image: config.get_str("terminal.docker.image").trim().to_string(),
            mounts: config.get_list("terminal.docker.mounts"),
            network: if network.is_empty() { "none".into() } else { network },
            user: config.get_str("terminal.docker.user"),
            memory: config.get_str("terminal.docker.memory"),
            keep_container: config.get_bool("terminal.docker.keep_container", false),
            strict: config.get_bool("terminal.docker.strict", false),
            binary: client::binary(&config.get_str("terminal.docker.binary"), "docker"),
        }
    }
}

/// What strict mode refuses to mount: the places that hold C-lite's code, homes and
/// credentials.
#[derive(Debug, Clone, Default)]
pub struct Protected {
    pub user_home: Option<PathBuf>,
    /// Every agent home (active, default root, legacy), configured and resolved.
    pub homes: Vec<PathBuf>,
    pub profiles_roots: Vec<PathBuf>,
    pub core_roots: Vec<PathBuf>,
}

impl Protected {
    pub fn from_ctx(ctx: &ToolContext) -> Self {
        let scope = Scope::from_ctx(ctx);
        Protected {
            user_home: dirs::home_dir(),
            homes: scope.home_variants(),
            profiles_roots: scope.profiles_roots.clone(),
            core_roots: scope.core_roots.clone(),
        }
    }
}

/// Whether `path` is `root` or lies below it.
fn is_within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// Why `source` may not be mounted into the strict sandbox, or `None` (port of
/// `mount_refusal`). The workspace itself may sit inside the agent's home; nothing else may.
pub fn mount_refusal(source: &str, workspace: Option<&Path>, protected: &Protected) -> Option<String> {
    let path = resolve(&expand_user(source));
    if path == Path::new("/") {
        return Some("it is the whole filesystem".into());
    }
    let user_home = protected.user_home.as_deref().map(resolve);
    if user_home.as_deref() == Some(path.as_path()) {
        return Some("it is the whole home directory".into());
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if name.contains("docker.sock") || path.join("docker.sock").exists() {
        return Some("it is (or holds) the Docker socket, which controls the host".into());
    }
    for root in &protected.core_roots {
        if is_within(&path, root) || is_within(root, &path) {
            return Some("it holds C-lite's own code".into());
        }
    }
    let homes: Vec<PathBuf> =
        protected.homes.iter().chain(protected.profiles_roots.iter()).map(|h| resolve(h)).collect();
    if homes.iter().any(|home| is_within(home, &path) && *home != path) {
        return Some("it holds the agent's settings and credentials".into());
    }
    if let Some(home) = &user_home {
        for relative in CREDENTIAL_DIRS {
            let credentials = resolve(&home.join(relative));
            if is_within(&path, &credentials) || is_within(&credentials, &path) {
                return Some(format!("it holds credentials (~/{relative})"));
            }
        }
    }
    if SYSTEM_DIRS.iter().any(|system| is_within(&path, Path::new(system))) {
        return Some("it is a system directory".into());
    }
    if let Some(workspace) = workspace
        && is_within(&path, &resolve(workspace))
    {
        return None;
    }
    if homes.iter().any(|home| is_within(&path, home)) {
        return Some("it is inside the agent's home, which holds its settings and credentials".into());
    }
    None
}

/// The environment of the `docker` client only: the host's `DOCKER_*` settings and `PATH`.
pub fn client_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> =
        std::env::vars().filter(|(k, _)| CLIENT_ENV.contains(&k.as_str())).collect();
    env.push(("PATH".into(), std::env::var("PATH").unwrap_or_default()));
    env
}

/// Whether an environment's container runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Container {
    #[default]
    NotStarted,
    Running,
    /// The session is over: a call that is still under way must not start another one, which
    /// nobody would remove.
    Released,
}

/// Run commands inside a container; the workspace is bind-mounted at the same path.
#[derive(Debug, Clone)]
pub struct DockerEnvironment {
    pub settings: DockerSettings,
    cwd: String,
    /// Fixed at creation: `cd` inside the container never moves the sandbox's boundary.
    workspace: PathBuf,
    timeout: u64,
    name: String,
    protected: Protected,
    container: Arc<Mutex<Container>>,
}

impl DockerEnvironment {
    /// A container environment working in `cwd` (strict mode: in `cwd`, which must then be
    /// the sandbox workspace; it is created).
    pub fn new(settings: DockerSettings, cwd: &Path, timeout: u64, protected: Protected) -> Self {
        let mut cwd = lexical(cwd);
        if settings.strict {
            let _ = std::fs::create_dir_all(&cwd);
            cwd = resolve(&cwd);
        }
        let workspace = resolve(&cwd);
        DockerEnvironment {
            settings,
            cwd: cwd.to_string_lossy().into_owned(),
            workspace,
            timeout,
            name: format!("clite-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            protected,
            container: Arc::default(),
        }
    }

    pub fn cwd(&self) -> String {
        self.cwd.clone()
    }

    pub fn default_timeout(&self) -> u64 {
        self.timeout
    }

    /// The name the container gets (and is addressed by) once it runs.
    pub fn container_name(&self) -> &str {
        &self.name
    }

    /// Whether the container has been started.
    pub fn running(&self) -> bool {
        *self.container.lock().unwrap() == Container::Running
    }

    /// Paths inside the container that are also host paths: the workspace, and each extra
    /// mount's container side.
    fn mounted_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.workspace.clone()];
        for mount in &self.settings.mounts {
            let parts: Vec<&str> = mount.split(':').collect();
            if parts.len() >= 2 && parts[1].starts_with('/') {
                paths.push(PathBuf::from(parts[1]));
            }
        }
        paths
    }

    /// The absolute form of `path`: `~` expanded, relative to the working directory. Strict
    /// mode refuses a path outside the mounted paths.
    pub fn resolve_path(&self, path: &str) -> Result<String, String> {
        let expanded = expand_user(path);
        let resolved = if expanded.is_absolute() { expanded } else { Path::new(&self.cwd).join(expanded) };
        let shown = resolved.to_string_lossy().into_owned();
        if self.settings.strict {
            let real = resolve(&resolved);
            if !self.mounted_paths().iter().any(|root| is_within(&real, root)) {
                return Err(format!(
                    "{shown} is outside the sandbox workspace {}; unattended runs only reach files inside it",
                    self.workspace.display()
                ));
            }
        }
        Ok(shown)
    }

    /// The locked sandbox's `docker run` options; refuses a mount or network that would open
    /// a way out.
    fn strict_argv(&self) -> Result<Vec<String>, String> {
        let workspace = self.workspace.to_string_lossy().into_owned();
        let sources = std::iter::once(workspace.as_str())
            .chain(self.settings.mounts.iter().map(|m| m.split(':').next().unwrap_or("")));
        for source in sources {
            if let Some(refusal) = mount_refusal(source, Some(&self.workspace), &self.protected) {
                return Err(format!("refusing to mount {source} into the sandbox: {refusal}"));
            }
        }
        let network = &self.settings.network;
        if network == "host" || network.starts_with("container:") {
            return Err(format!(
                "refusing network {} for the sandbox: it shares a namespace with the host",
                crate::patching::py_repr(network)
            ));
        }
        let mut argv: Vec<String> = [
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
        ]
        .map(String::from)
        .to_vec();
        // Files the container writes into a bind mount belong to this user. Docker Desktop on
        // Windows maps bind mounts itself and has no host uid to pass.
        #[cfg(unix)]
        if self.settings.user.is_empty() {
            // SAFETY: getuid and getgid cannot fail.
            let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
            argv.extend(["--user".to_string(), format!("{uid}:{gid}")]);
        }
        if self.settings.memory.is_empty() {
            argv.extend(["--memory".to_string(), "2g".to_string()]);
        }
        Ok(argv)
    }

    /// The `docker run` command line that starts the container.
    pub fn run_argv(&self) -> Result<Vec<String>, String> {
        if cfg!(windows) {
            // The workspace is mounted at its own host path, and a Windows path (C:\...) is no
            // path inside a Linux container.
            return Err("the Docker backend is not available on Windows (it mounts the workspace at \
                        the same path inside the container); use the local or ssh backend, or run \
                        clite-rust inside WSL"
                .into());
        }
        let s = &self.settings;
        if s.image.is_empty() {
            return Err("terminal.docker.image is empty; set it in config.yaml \
                        (e.g. `terminal.docker.image: python:3.12-slim`) to use the Docker backend"
                .into());
        }
        let mut argv: Vec<String> =
            vec![s.binary.clone(), "run".into(), "-d".into(), "--name".into(), self.name.clone()];
        if s.strict {
            argv.extend(self.strict_argv()?);
        }
        for mount in &s.mounts {
            argv.extend(["-v".to_string(), mount.clone()]);
        }
        // The workspace itself is mounted so the file tools and the container agree on paths.
        let root = if s.strict { self.workspace.to_string_lossy().into_owned() } else { self.cwd.clone() };
        argv.extend(["-v".to_string(), format!("{root}:{root}")]);
        if !s.user.is_empty() {
            argv.extend(["--user".to_string(), s.user.clone()]);
        }
        if !s.memory.is_empty() {
            argv.extend(["--memory".to_string(), s.memory.clone()]);
        }
        argv.extend(["--network".to_string(), s.network.clone()]);
        // No --workdir: the image usually lacks the host path, and a missing working directory
        // refuses to start the container. The mount creates it, every exec passes -w, and the
        // mkdir keeps a fresh image working before the mount lands.
        argv.extend(
            [
                "--entrypoint",
                "/bin/sh",
                s.image.as_str(),
                "-c",
                "mkdir -p \"$1\" && exec sleep infinity",
                "sh",
                root.as_str(),
            ]
            .map(String::from),
        );
        Ok(argv)
    }

    /// Start the container once (blocking); later calls return its name.
    pub fn ensure_container(&self, stop: &CancellationToken) -> Result<String, String> {
        let mut container = self.container.lock().unwrap();
        match *container {
            Container::Running => return Ok(self.name.clone()),
            Container::Released => return Err("the session's container was already released".into()),
            Container::NotStarted => {}
        }
        let argv = self.run_argv()?;
        let result = self.run_docker(&argv, START_LIMIT, stop);
        if result.exit_code != 0 {
            // Docker can have made it all the same, and its name would be taken from then on.
            if result.exit_code != 127 {
                self.remove_container();
            }
            return Err(format!("could not start Docker container: {}", result.output.trim()));
        }
        // Addressed by the name chosen here, not by parsing run's output: a first pull
        // interleaves progress lines with the id.
        *container = Container::Running;
        Ok(self.name.clone())
    }

    /// Run `command` in `workdir` in the container and wait for it. A container that is gone
    /// (removed by hand, or Docker was restarted) is started again, and the command, which
    /// cannot have run, with it.
    pub async fn execute(
        &self,
        command: &str,
        workdir: &str,
        timeout: u64,
        stdin: Option<String>,
        max_output_chars: usize,
        cancel: &CancellationToken,
    ) -> ExecResult {
        let mut again = false;
        loop {
            let (me, stop) = (self.clone(), cancel.clone());
            let container = match tokio::task::spawn_blocking(move || me.ensure_container(&stop)).await {
                Ok(Ok(c)) => c,
                Ok(Err(_)) if cancel.is_cancelled() => return client::interrupted(),
                Ok(Err(message)) => return client::result(message, 126),
                Err(e) => return client::result(format!("could not run docker exec: {e}"), 126),
            };
            let argv = self.exec_argv(&container, workdir, command);
            let env = client_env();
            let child = match client::spawn(&argv, Some(&env), stdin.is_some()) {
                Ok(c) => c,
                Err(e) => return client::result(format!("could not run docker exec: {e}"), 126),
            };
            // Killing the client stops the wait; the container keeps its state and is
            // removed when the session closes.
            let result =
                crate::env::capture(child, stdin.clone(), timeout, max_output_chars, cancel, Stop::Client)
                    .await;
            if again || result.exit_code == 0 || !says_it_is_gone(&result.output) {
                return result;
            }
            let me = self.clone();
            if !tokio::task::spawn_blocking(move || me.forget_a_lost_container()).await.unwrap_or(false) {
                return result;
            }
            again = true;
        }
    }

    /// Whether the container does not run any more; it is cleared away then, so that the next
    /// command gets a new one (blocking).
    fn forget_a_lost_container(&self) -> bool {
        let mut container = self.container.lock().unwrap();
        if *container != Container::Running {
            return *container == Container::NotStarted;
        }
        let argv = [self.settings.binary.as_str(), "inspect", "-f", "{{.State.Running}}", &self.name];
        let state =
            self.run_docker(&argv.map(String::from), Duration::from_secs(30), &CancellationToken::new());
        if state.exit_code == 0 && state.output.trim() == "true" {
            return false;
        }
        self.remove_container();
        *container = Container::NotStarted;
        true
    }

    fn run_docker(&self, argv: &[String], timeout: Duration, stop: &CancellationToken) -> ExecResult {
        let env = client_env();
        client::run_blocking(ClientRun { label: "docker", argv, env: Some(&env), stdin: None, timeout, stop })
    }

    fn remove_container(&self) {
        let argv = [self.settings.binary.as_str(), "rm", "-f", &self.name].map(String::from);
        self.run_docker(&argv, Duration::from_secs(30), &CancellationToken::new());
    }

    /// `docker exec` running `command` in `workdir`.
    pub fn exec_argv(&self, container: &str, workdir: &str, command: &str) -> Vec<String> {
        [self.settings.binary.as_str(), "exec", "-i", "-w", workdir, container, "/bin/sh", "-c", command]
            .map(String::from)
            .to_vec()
    }

    /// Stop and remove the container unless `keep_container` is set (blocking). No other is
    /// started after this.
    pub fn cleanup(&self) {
        let mut container = self.container.lock().unwrap();
        let ran = std::mem::replace(&mut *container, Container::Released) == Container::Running;
        if ran && !self.settings.keep_container {
            self.remove_container();
        }
    }
}

/// What `docker exec` prints when the container is not there to run anything.
fn says_it_is_gone(output: &str) -> bool {
    output.contains("No such container") || output.contains("is not running")
}
