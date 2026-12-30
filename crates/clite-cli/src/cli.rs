//! The command line, as clap types (port of `clite/cli/main.py` and its subcommands).

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "clite-rust",
    version = clite_core::VERSION,
    about = "C-lite (Rust): a terminal AI agent that reads, writes and runs things for you.",
    after_help = "With no command, opens the terminal UI (or a plain prompt when not on a terminal).\n\
                  Use -p/--profile NAME to run any command in another profile."
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Run one prompt and exit (the answer goes to stdout). Same as `chat -q`.
    #[arg(short = 'q', long = "query", value_name = "TEXT")]
    pub query: Option<String>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Default, Args)]
pub struct GlobalArgs {
    /// Use this profile (a separate home with its own config, sessions and memory).
    #[arg(short = 'p', long, global = true, value_name = "NAME")]
    pub profile: Option<String>,
    /// Provider for this run.
    #[arg(long, global = true, value_name = "NAME")]
    pub provider: Option<String>,
    /// Model for this run, optionally as provider:model.
    #[arg(short = 'm', long, global = true, value_name = "MODEL")]
    pub model: Option<String>,
    /// Start in bypass mode: nothing is asked (hard refusals still apply). The only way into
    /// bypass; `--yolo` is the old name.
    #[arg(long = "dangerously-skip-approvals", alias = "yolo", global = true)]
    pub yolo: bool,
    /// Permission mode to start in: normal, accept-edits, plan or auto (Shift+Tab cycles them).
    #[arg(long, global = true, value_name = "MODE", value_parser = parse_mode)]
    pub permission_mode: Option<clite_core::PermissionMode>,
    /// Working directory for tools.
    #[arg(long, global = true, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
    /// Resume a session by id, id prefix or title.
    #[arg(short = 'r', long, global = true, value_name = "SESSION", conflicts_with = "continue_last")]
    pub resume: Option<String>,
    /// Resume the most recent session.
    #[arg(short = 'c', long = "continue", global = true)]
    pub continue_last: bool,
    /// Comma-separated toolsets for this run.
    #[arg(short = 't', long, global = true, value_name = "LIST")]
    pub toolsets: Option<String>,
    /// Limit tool-calling iterations per turn.
    #[arg(long, global = true, value_name = "N")]
    pub max_turns: Option<u32>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Talk to the agent: a plain prompt, or one query with -q.
    Chat(ChatArgs),
    /// List, show, search, export or delete sessions.
    #[command(subcommand)]
    Sessions(SessionsCommand),
    /// Show or change settings.
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommand>,
    },
    /// Show or set the authorized penetration-testing scope (also `/pentest` in a session).
    Pentest {
        /// show | on | off | add <t> | remove <t> | owner <text> | authorization <text> |
        /// expires <YYYY-MM-DD|none> | notes <text> | clear
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Show the current model, or set the default one.
    Model {
        /// Model id, or provider:model, to save as the default.
        name: Option<String>,
    },
    /// List providers and whether they are configured.
    Providers,
    /// Log in to, inspect or log out of OAuth model providers (tokens in <home>/auth.json).
    Auth {
        #[command(subcommand)]
        action: Option<AuthAction>,
    },
    /// Back up the settings (config.yaml, SOUL.md, and .env sealed with a passphrase) to Google
    /// Drive, list the backups, or restore one.
    Backup {
        #[command(subcommand)]
        action: Option<BackupAction>,
    },
    /// Check the installation.
    Doctor,
    /// Speak JSON-RPC on stdin and stdout, one message per line (the terminal UI and other
    /// local front-ends start this).
    Rpc {
        /// Platform name the sessions report (default: CLITE_RPC_PLATFORM or "tui").
        #[arg(long, value_name = "NAME")]
        platform: Option<String>,
    },
    /// Agent Client Protocol server for editors (Zed and others), on stdio.
    Acp,
    /// Run the HTTP and WebSocket server (the dashboard, the desktop and Android apps, remote
    /// clients). The session token is read from CLITE_SESSION_TOKEN; without it one is made.
    /// For a token that outlives this process, see `serve token create`.
    Serve {
        #[command(flatten)]
        options: ServeArgs,
        #[command(subcommand)]
        action: Option<ServeAction>,
    },
    /// Run the messaging gateway (Telegram now; Discord and Slack later) or manage it as a
    /// user service.
    Gateway {
        #[command(subcommand)]
        action: Option<GatewayAction>,
    },
    /// List the configured MikroTik routers, or check that one answers and accepts the login.
    Mikrotik {
        #[command(subcommand)]
        action: Option<MikrotikAction>,
    },
    /// Check the RelayDesk gateway and list the PCs it lets the agent reach (built with the
    /// `relaydesk` feature).
    #[cfg(feature = "relaydesk")]
    Relaydesk {
        #[command(subcommand)]
        action: Option<RelaydeskAction>,
    },
    /// Machines the agent may run commands on over SSH (the `hosts:` inventory).
    Hosts {
        #[command(subcommand)]
        action: Option<HostsAction>,
    },
    /// Schedule agent tasks: list, add, pause, resume, run, remove, history, tick, daemon; watch the autonomous loop: watchdog, calibration, ideas, lessons, initiative.
    Cron {
        #[command(subcommand)]
        action: Option<CronCommand>,
    },
    /// The autonomous loop: what is queued, what waits for your yes, the stop switch.
    Tasks {
        #[command(subcommand)]
        action: Option<TasksCommand>,
    },
    /// Long-term goals the autonomous loop reviews on its own (with autonomy.enabled).
    Goals {
        #[command(subcommand)]
        action: Option<GoalsCommand>,
    },
    /// Run the server and open the web dashboard.
    Dashboard {
        #[command(flatten)]
        options: ServeArgs,
        /// Do not open a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Connect MCP servers (list, add, remove, test) or expose C-lite as one (`mcp serve`).
    Mcp {
        #[command(subcommand)]
        action: Option<crate::ext::McpAction>,
    },
    /// Talk to other AI agents over A2A: serve, tokens, peers, ping (off until agents.enabled).
    Agents {
        #[command(subcommand)]
        action: Option<crate::agents::AgentsAction>,
    },
    /// List, enable, install, remove or write plugins.
    Plugins {
        #[command(subcommand)]
        action: Option<crate::ext::PluginsAction>,
    },
    /// Review, approve or test the shell hooks from config.yaml.
    Hooks {
        #[command(subcommand)]
        action: Option<crate::ext::HooksAction>,
    },
    /// List, search, install, update and curate skills.
    Skills {
        #[command(subcommand)]
        action: Option<crate::skills::SkillsAction>,
    },
    /// Show and manage persistent memory: MEMORY.md/USER.md and the long-term vault.
    Memory {
        #[command(subcommand)]
        action: Option<crate::memory::MemoryAction>,
    },
    /// The durable session journal: list, show, verify, and restore after a crash.
    Journal {
        #[command(subcommand)]
        action: Option<crate::journal::JournalAction>,
    },
    /// Measure the agent on checked tasks, and the offline memory benchmarks.
    Eval {
        #[command(subcommand)]
        action: Option<crate::evals::EvalAction>,
    },
    /// Improve the harness settings, measured on evals; applied only by `evolve promote`.
    Evolve {
        #[command(subcommand)]
        action: Option<crate::evals::EvolveAction>,
    },
    /// Show usage analytics, tokens and costs.
    Insights {
        /// Number of days to analyze (0: all time).
        #[arg(long, default_value_t = 30)]
        days: i64,
        /// Print the raw data as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check or seal the crucial code (the clite-rust binary) of this machine.
    Integrity {
        #[command(subcommand)]
        action: Option<IntegrityAction>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum IntegrityAction {
    /// Compare the crucial code with this machine's seal (the default).
    Status,
    /// Record the crucial code as it is now as this machine's seal (after a deploy).
    Seal,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AuthAction {
    /// Authenticate with an OAuth provider (e.g. openrouter).
    Login {
        provider: String,
        /// OAuth flow: pkce or device_code (default: the provider's).
        #[arg(long, value_parser = ["pkce", "device_code", "device-code"])]
        flow: Option<String>,
        /// Do not open a browser; print the address instead.
        #[arg(long)]
        no_browser: bool,
    },
    /// Show which providers are logged in.
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Forget a provider's OAuth tokens.
    Logout { provider: String },
}

#[derive(Debug, Clone, clap::Args, Default)]
pub struct ServeArgs {
    /// Address to bind (default: server.host, then 127.0.0.1).
    #[arg(long)]
    pub host: Option<String>,
    /// Port to bind (default: server.port); 0 picks a free one and reports it on stdout.
    #[arg(long)]
    pub port: Option<u16>,
    /// PEM certificate; required to bind beyond loopback.
    #[arg(long, value_name = "FILE")]
    pub tls_cert: Option<std::path::PathBuf>,
    /// PEM private key for --tls-cert.
    #[arg(long, value_name = "FILE")]
    pub tls_key: Option<std::path::PathBuf>,
    /// Allow binding beyond loopback without TLS (the token would cross the network in clear text).
    #[arg(long)]
    pub insecure: bool,
    /// Also run the messaging gateway in this process (it then takes Telegram's webhook on
    /// /api/webhooks/telegram, and WhatsApp's on /api/webhooks/whatsapp with
    /// server.webhooks_enabled).
    #[arg(long)]
    pub gateway: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum BackupAction {
    /// Whether a Google login, an OAuth client and a passphrase are set (the default).
    Status,
    /// Sign in to Google Drive (a browser, or a code on another device with --device). Uses
    /// your own OAuth client: GDRIVE_CLIENT_ID and GDRIVE_CLIENT_SECRET in .env.
    Login {
        /// Sign in with a code on another device (an OAuth client of type "TVs and Limited
        /// Input devices").
        #[arg(long)]
        device: bool,
        /// Do not open a browser; print the address instead.
        #[arg(long)]
        no_browser: bool,
    },
    /// Forget the Google Drive login (the backups in Drive stay).
    Logout,
    /// Back up to Google Drive now.
    #[command(alias = "create")]
    Now {
        /// Leave .env out of this backup.
        #[arg(long)]
        no_secrets: bool,
    },
    /// List the backups in Google Drive, newest first.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what restoring a backup would change, then restore it once you say yes.
    Restore {
        /// The backup: its number in `backup list` (1 is the newest), or its file name.
        which: String,
        /// Restore without asking (still shows what changes).
        #[arg(long)]
        yes: bool,
    },
    /// Set or clear the passphrase that seals .env in a backup (kept in the OS keyring).
    Passphrase {
        #[command(subcommand)]
        action: PassphraseAction,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum PassphraseAction {
    /// Type a passphrase (twice, not shown) and keep it in the OS keyring.
    Set,
    /// Remove it from the OS keyring.
    Clear,
}

#[derive(Debug, Clone, Subcommand)]
pub enum HostsAction {
    /// Show the hosts inventory (the default).
    List,
    /// Connect to each host (or the named ones) and run a harmless command.
    Check {
        /// Only these hosts.
        names: Vec<String>,
    },
    /// Store a Windows host's password in the OS keyring (asked for without echo; never written
    /// to a file). The host then needs `password_source: keyring`.
    Login {
        /// The host's name in `hosts:`.
        name: String,
    },
    /// Remove a host's password from the OS keyring.
    Logout {
        /// The host's name in `hosts:`.
        name: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum GatewayAction {
    /// Run the gateway in the foreground (the default).
    Run {
        /// Seconds to let running turns finish when stopping.
        #[arg(long, default_value_t = 60)]
        drain: u64,
    },
    /// Show the platforms, whether the gateway runs, and the paired users.
    Status,
    /// Write a user service (systemd on Linux, launchd on macOS) that runs `gateway run`.
    Install,
    /// Remove the user service.
    Uninstall,
    /// Start the user service.
    Start,
    /// Stop the user service.
    Stop,
    /// Restart the user service.
    Restart,
    /// Show the user service's recent log.
    Logs,
    /// List, approve or revoke the users who may talk to the gateway.
    Pair {
        #[command(subcommand)]
        action: Option<PairAction>,
    },
}

#[cfg(feature = "relaydesk")]
#[derive(Debug, Clone, Subcommand)]
pub enum RelaydeskAction {
    /// Check the config, the token, the gateway, its tools and the PCs (the default; changes
    /// nothing).
    Doctor,
    /// List the PCs, without taking any over.
    Devices,
    /// Install RelayDesk on this machine (`local`) or a machine of `hosts:`, pair it with the
    /// gateway and give C-lite a token for it. Each step that changes something is asked first.
    Install {
        /// `local`, a name from `hosts:`, or the name for the machine `--address` describes.
        host: String,
        /// A machine not in `hosts:`: its address.
        #[arg(long)]
        address: Option<String>,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        port: Option<String>,
        /// Path of the SSH key on this machine.
        #[arg(long)]
        key: Option<String>,
        /// ssh (default) or winrm.
        #[arg(long)]
        transport: Option<String>,
        /// posix (default) or windows.
        #[arg(long)]
        os: Option<String>,
        /// Linux: auto (default), deb or portable.
        #[arg(long, default_value = "auto")]
        method: String,
        /// Do not start the connector now, only at login.
        #[arg(long)]
        no_start: bool,
        /// A machine with no desktop: add it to `hosts:` for shell control instead.
        #[arg(long)]
        register_host: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum MikrotikAction {
    /// Show the routers in mikrotik.routers and whether their passwords are set (the default).
    List,
    /// Connect, log in and read the identity and version (changes nothing).
    Test {
        /// Router name (optional when there is one, or a default_router).
        router: Option<String>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum CronCommand {
    /// List jobs.
    List,
    /// Schedule a prompt.
    Add {
        /// '30m', 'every 2h', '0 9 * * 1-5' or an ISO timestamp.
        schedule: String,
        /// What the agent should do on each run.
        prompt: String,
        #[arg(long)]
        name: Option<String>,
        /// 'local' (save to a file), 'origin', or '<platform>:<chat id>'.
        #[arg(long, default_value = "local")]
        deliver: String,
        /// Stop after this many runs.
        #[arg(long)]
        repeat: Option<i64>,
        /// Skill to load into each run (repeatable).
        #[arg(long)]
        skill: Vec<String>,
        /// User-owned collector, relative to cron/scripts.
        #[arg(long)]
        script: Option<String>,
    },
    /// List execution history.
    History {
        /// Optional job id or unique prefix.
        job_id: Option<String>,
    },
    /// Pause a job.
    Pause { job_id: String },
    /// Resume a job.
    Resume { job_id: String },
    /// Make a job due on the next tick.
    Run { job_id: String },
    /// Remove a job.
    Remove { job_id: String },
    /// Run every job that is due, once.
    Tick,
    /// Keep running and tick every minute.
    Daemon {
        #[arg(long, default_value_t = 60.0)]
        interval: f64,
    },
    /// Check the schedulers' heartbeats and the operator channel; report problems through
    /// `autonomy.fallback_channels` (run it from a system timer).
    Watchdog,
    /// How well the autonomous loop's self-assessed confidence matched its results.
    Calibration {
        /// Confidence bins.
        #[arg(long, default_value_t = 5)]
        bins: usize,
    },
    /// What the last overnight ideas session considered and proposed.
    Ideas,
    /// Lessons the autonomous loop learned from its runs.
    Lessons {
        /// Only lessons about this.
        query: Option<String>,
    },
    /// Standing watches: new information that matches one is raised with the user.
    Watch {
        /// Start watching for this (a few words).
        #[arg(long, conflicts_with = "remove")]
        add: Option<String>,
        /// With --add: how close a match must be (0.1-0.95, default 0.45).
        #[arg(long, requires = "add")]
        threshold: Option<f64>,
        /// Stop the watch with this id.
        #[arg(long)]
        remove: Option<String>,
    },
    /// Conversations C-lite started; silence or resume them.
    Initiative {
        /// Start no conversation for this long ('30m', '3h', '2d'; 'off' for until resumed).
        #[arg(long, conflicts_with = "unsilence")]
        silence: Option<String>,
        /// Allow conversations again.
        #[arg(long)]
        unsilence: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum TasksCommand {
    /// Whether the loop works, what it used today, and what waits for you.
    Status,
    /// List the queued work.
    List {
        /// The finished tasks too.
        #[arg(long)]
        all: bool,
    },
    /// Everything about one task: its prompt, its result, what happened to it.
    Show { task_id: String },
    /// Queue work for the loop.
    Add {
        /// Everything the unattended run needs to know.
        prompt: String,
        #[arg(long)]
        title: Option<String>,
        /// low, normal, high or urgent.
        #[arg(long, default_value = "normal")]
        priority: String,
        /// Only once this task is done (repeatable).
        #[arg(long, value_name = "TASK_ID")]
        after: Vec<String>,
        /// Break it into steps before doing it.
        #[arg(long)]
        plan: bool,
    },
    /// Cancel a task; a run of it is stopped.
    Cancel { task_id: String },
    /// What C-lite suggests doing.
    Proposals,
    /// Accept a proposal: it is queued.
    Approve { task_id: String },
    /// Decline a proposal: it is not suggested again.
    Reject { task_id: String, reason: Vec<String> },
    /// Answer a task that asked something, or say how to go on with one that was given up.
    Reply {
        task_id: String,
        #[arg(required = true)]
        answer: Vec<String>,
    },
    /// Allow what a run waits to do, this once (`tasks status` shows the ids).
    Allow { request_id: String },
    /// Refuse what a run waits to do.
    Deny { request_id: String, reason: Vec<String> },
    /// Stop unattended work: nothing new starts, and running tasks go back to the queue.
    Stop { reason: Vec<String> },
    /// Let unattended work go on after a stop.
    Start,
    /// One round now, even with autonomy.enabled off.
    Tick,
    /// Keep the loop running in this terminal (the gateway does so on its own).
    Daemon,
}

#[derive(Debug, Clone, Subcommand)]
pub enum GoalsCommand {
    /// List goals and their latest progress.
    List,
    /// Add a goal.
    Add {
        title: String,
        /// What it means and how to tell it is met.
        description: Option<String>,
        /// Review interval: 6h, 1d, 1w.
        #[arg(long, default_value = "1d")]
        every: String,
    },
    /// A goal with every progress note.
    Show { goal_id: String },
    /// Pause a goal.
    Pause { goal_id: String },
    /// Resume a goal.
    Resume { goal_id: String },
    /// Mark a goal done.
    Done { goal_id: String },
    /// Remove a goal.
    Remove { goal_id: String },
}

#[derive(Debug, Clone, Subcommand)]
pub enum PairAction {
    /// Show pending codes and approved users.
    List,
    /// Approve the user who was given this code.
    Approve { platform: String, code: String },
    /// Take a user's access away.
    Revoke { platform: String, user_id: String },
}

#[derive(Debug, Clone, Subcommand)]
pub enum ServeAction {
    /// Create, list or revoke named tokens.
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum TokenAction {
    /// Make a token and print it once.
    Create {
        name: String,
        /// Expire after this many days.
        #[arg(long)]
        days: Option<f64>,
    },
    /// Show the tokens and when they were last used.
    List,
    /// Drop a token; a client connected with it is cut off on its next message.
    Revoke { name: String },
}

#[derive(Debug, Clone, Default, Args)]
pub struct ChatArgs {
    /// Run one prompt and exit (the answer goes to stdout).
    #[arg(short = 'q', long = "query", value_name = "TEXT")]
    pub query: Option<String>,
    /// Attach a picture or a PDF to the prompt (repeat for more than one).
    #[arg(long, value_name = "PATH")]
    pub image: Vec<String>,
    /// With -q: print the full result as JSON.
    #[arg(long)]
    pub json: bool,
    /// With -q: print nothing but the answer.
    #[arg(long)]
    pub quiet: bool,
    /// Open the terminal UI for this chat.
    #[arg(long, conflicts_with = "classic")]
    pub tui: bool,
    /// Use the plain prompt even on a terminal.
    #[arg(long)]
    pub classic: bool,
}

#[derive(Debug, Subcommand)]
pub enum SessionsCommand {
    /// List recent sessions.
    List {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Include archived sessions.
        #[arg(long)]
        all: bool,
    },
    /// Print a session's messages.
    Show {
        session: String,
        /// Include the notes the agent wrote to itself.
        #[arg(long)]
        all: bool,
    },
    /// Set a session's title.
    Rename {
        session: String,
        #[arg(required = true, num_args = 1..)]
        title: Vec<String>,
    },
    /// Delete a session.
    Delete { session: String },
    /// Write a session as Markdown or JSON.
    Export {
        session: String,
        #[arg(long, value_enum, default_value_t = ExportFormat::Md)]
        format: ExportFormat,
        /// Write to this file instead of stdout.
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },
    /// Full-text search across all sessions.
    Search {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExportFormat {
    Md,
    Json,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the config file path.
    Path,
    /// Print the settings you changed (--all: with the defaults).
    Show {
        #[arg(long)]
        all: bool,
    },
    /// Print one value.
    Get { key: String },
    /// Set a value (dotted key).
    Set { key: String, value: String },
    /// Return a value to its default.
    Unset { key: String },
}

impl GlobalArgs {
    /// `-m provider:model` splits when the prefix names a known provider.
    pub fn provider_and_model(
        &self,
        known_provider: impl Fn(&str) -> bool,
    ) -> (Option<String>, Option<String>) {
        let mut provider = self.provider.clone().filter(|p| !p.trim().is_empty());
        let mut model = self.model.clone().filter(|m| !m.trim().is_empty());
        if provider.is_none()
            && let Some(m) = &model
            && let Some((p, rest)) = m.split_once(':')
            && !p.is_empty()
            && !rest.is_empty()
            && known_provider(p)
        {
            provider = Some(p.to_string());
            model = Some(rest.to_string());
        }
        (provider, model)
    }

    pub fn toolset_list(&self) -> Option<Vec<String>> {
        let list: Vec<String> = self
            .toolsets
            .as_deref()?
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        (!list.is_empty()).then_some(list)
    }
}

fn parse_mode(value: &str) -> Result<clite_core::PermissionMode, String> {
    clite_core::PermissionMode::parse(value).ok_or_else(|| {
        format!(
            "unknown mode {value:?}: choose normal, accept-edits, plan or auto (bypass needs --dangerously-skip-approvals)"
        )
    })
}
