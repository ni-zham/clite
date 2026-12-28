//! `clite-rust agents ...`: the agent-to-agent connector from the command line, and the
//! runner that does the work other agents send.
//!
//! - `agents serve`: listen for other agents on the configured networks.
//! - `agents token create|list|revoke <peer>`: the tokens other agents use to reach C-lite.
//! - `agents peers` / `agents ping [peer]`: who C-lite knows, and whether they answer.
//! - `agents card`: C-lite's own agent card. `agents discover`: agent nodes on the tailnet.
//! - `agents doctor [--reach]`: what would stop the connector, with what to do about it.
//!
//! The listener also starts inside `clite-rust gateway run` (and `serve --gateway`) when
//! `agents.enabled` and `agents.listen` are set, so approval requests reach the operator chat
//! with buttons. Run standalone, approvals are recorded for `clite-rust tasks allow|deny <id>`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Subcommand;
use clite_a2a::server::{
    InboundJob, InboundRunner, Progress, RunOutcome, RunState, is_listening, restart_prompt,
};
use clite_a2a::store::TokenStore;
use clite_a2a::trace::{SessionLink, link_session};
use clite_a2a::types::CardSummary;
use clite_a2a::{AgentsConfig, Client, Server};
use clite_agent::{Runtime, RuntimeOptions};
use clite_core::approval::{ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice};
use clite_core::{AgentEvent, Config, EventSink, Paths, PermissionMode, async_trait};
use clite_cron::Deliverer;
use clite_cron::operator::OperatorChannel;
use tokio_util::sync::CancellationToken;

use crate::cli::GlobalArgs;

#[derive(Debug, Subcommand)]
pub enum AgentsAction {
    /// Listen for other agents on the networks under agents.listen.
    Serve,
    /// Tokens other agents use to reach C-lite (stored as hashes).
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// The agents under agents.peers.
    Peers,
    /// Fetch the agent card of one agent (or all) to see whether it answers.
    Ping {
        /// The agent's name under agents.peers; all when left out.
        peer: Option<String>,
    },
    /// Print C-lite's own agent card, as other agents read it.
    Card,
    /// List tailnet nodes that carry the agent tag (agents.tailscale.tag).
    Discover,
    /// Check the settings, the listeners, the tokens and (with --reach) the peers.
    Doctor {
        /// Also fetch every peer's card.
        #[arg(long)]
        reach: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum TokenAction {
    /// Create a token for a peer (replacing its old one) and print it once.
    Create { peer: String },
    /// List which peers have a token.
    List,
    /// Remove a peer's token.
    Revoke { peer: String },
}

// ── the runner ───────────────────────────────────────────────────────────────────────────

/// How much a mode lets through without asking: plan < normal < accept-edits < auto < bypass.
fn rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Plan => 0,
        PermissionMode::Normal => 1,
        PermissionMode::AcceptEdits => 2,
        PermissionMode::Auto => 3,
        PermissionMode::Bypass => 4,
    }
}

/// The mode a task from another agent runs in: the configured start mode, capped by the
/// sender's policy. Never bypass.
pub fn task_mode(config: &Config, cap: PermissionMode) -> PermissionMode {
    let configured = PermissionMode::from_setting(&config.get_str("approvals.mode"));
    let mode = if rank(configured) <= rank(cap) { configured } else { cap };
    if mode == PermissionMode::Bypass { PermissionMode::Normal } else { mode }
}

/// Risky actions go to the operator (never to the sending agent); `clarify` turns into a
/// question for the sending agent.
pub struct PeerApprover {
    operator: OperatorChannel,
    peer: String,
    question: Mutex<Option<String>>,
}

impl PeerApprover {
    pub fn question(&self) -> Option<String> {
        self.question.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for PeerApprover {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.operator.approve(request).await
    }

    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        {
            let mut slot = self.question.lock().unwrap();
            if slot.is_none() {
                let options = if choices.is_empty() {
                    String::new()
                } else {
                    format!(" (options: {})", ClarifyChoice::labels(&choices).join(", "))
                };
                *slot = Some(format!("{question}{options}"));
            }
        }
        Some(format!(
            "Your question goes to {peer}, the agent that gave you this task. Do not wait: end your turn now \
             with a short note of what you have done so far. The task continues when {peer} answers.",
            peer = self.peer
        ))
    }
}

/// Runs each incoming task as an agent session on the `a2a` platform.
pub struct AgentRunner {
    pub paths: Paths,
    pub config: Config,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Delivers approval requests to the operator chat (the gateway in this process).
    pub deliver: Option<Arc<dyn Deliverer>>,
}

fn short(text: &str, n: usize) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > n {
        format!("{}…", line.chars().take(n).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The sender's own words out of a task prompt, for the approval card's title.
fn message_line(prompt: &str) -> String {
    prompt
        .lines()
        .skip_while(|l| !l.contains("AGENT MESSAGE (untrusted)"))
        .nth(1)
        .map(|l| short(l, 80))
        .unwrap_or_default()
}

impl AgentRunner {
    fn approver(&self, job: &InboundJob) -> PeerApprover {
        let settings = clite_cron::settings::AutonomySettings::from_config(&self.config);
        let home = clite_cron::Autonomy::for_home(&self.paths, &self.config);
        // Without a gateway in this process the request is recorded for `tasks allow|deny`.
        let target = match (&self.deliver, settings.escalate_to.trim()) {
            (Some(_), t) if !t.is_empty() && t != "local" => t.to_string(),
            _ => "cli".to_string(),
        };
        let task = format!("a2a-{}", &job.task_id[..job.task_id.len().min(8)]);
        if job.restarted {
            // What the process before asked is asked again when it is still needed.
            home.broker.expire_task(&task, clite_cron::now());
        }
        let title = format!("Task from {}: {}", job.peer, message_line(&job.prompt));
        let operator = OperatorChannel::new(
            "auto",
            &task,
            &title,
            &target,
            serde_json::Value::Null,
            self.deliver.clone(),
            home.broker.clone(),
            clite_core::seconds((settings.approval_timeout_minutes * 60.0).max(1.0)),
        );
        PeerApprover { operator, peer: job.peer.clone(), question: Mutex::new(None) }
    }
}

#[async_trait]
impl InboundRunner for AgentRunner {
    async fn run(&self, job: InboundJob, progress: Progress, cancel: CancellationToken) -> RunOutcome {
        let failed = |text: String| RunOutcome { state: RunState::Failed, text, session_id: None };
        let toolsets = job.policy.toolsets.clone().unwrap_or_else(|| vec!["clite-cli".into()]);
        let approver = Arc::new(self.approver(&job));
        let options = RuntimeOptions {
            paths: self.paths.clone(),
            config: self.config.clone(),
            platform: "a2a".into(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            toolsets: Some(toolsets),
            cwd: None,
            yolo: false,
            mode: Some(task_mode(&self.config, job.policy.max_mode)),
            resume: job.resume_session.clone(),
            max_turns: None,
        };
        let rt = match Runtime::new(options, approver.clone()).await {
            Ok(rt) => rt,
            Err(e) => return failed(clite_tools::gate::redact(&format!("could not start a session: {e:#}"))),
        };
        let session_id = rt.session_id();
        let link = SessionLink {
            trace: job.trace.clone(),
            may_forward: job.policy.may_forward,
            peer: job.peer.clone(),
        };
        let linked = link_session(&session_id, link);
        let (sink, mut events) = EventSink::channel();
        let relay = {
            let (progress, session_id) = (progress.clone(), session_id.clone());
            tokio::spawn(async move {
                let mut stored = false;
                while let Some(event) = events.recv().await {
                    match event {
                        // The first step begins once the prompt is in the session.
                        AgentEvent::Step { .. } if !stored => {
                            stored = true;
                            progress.in_session(&session_id);
                        }
                        AgentEvent::ToolStart { name, .. } => progress.report(format!("using {name}")),
                        _ => {}
                    }
                }
            })
        };
        let prompt = if job.restarted { restart_prompt(&job.peer) } else { job.prompt.clone() };
        let report = match rt.begin_turn() {
            Ok(turn) => Ok(rt.stopped_by(&cancel, turn.run(prompt, sink)).await),
            Err(e) => Err(e),
        };
        relay.abort();
        if report.as_ref().is_ok_and(|r| r.interrupted) {
            progress.in_session(&session_id); // the relay may not have come to it
        }
        drop(linked);
        let released = session_id.clone();
        let _ = tokio::task::spawn_blocking(move || clite_tools::env::reset_environment(&released)).await;
        let session = Some(session_id);
        match report {
            Err(e) => {
                RunOutcome { session_id: session, ..failed(clite_tools::gate::redact(&format!("{e:#}"))) }
            }
            Ok(_) if approver.question().is_some() => RunOutcome {
                state: RunState::InputRequired,
                text: approver.question().unwrap_or_default(),
                session_id: session,
            },
            Ok(r) if r.interrupted => RunOutcome { session_id: session, ..failed("canceled".into()) },
            Ok(r) if r.error.is_some() && r.final_text.trim().is_empty() => RunOutcome {
                session_id: session,
                ..failed(clite_tools::gate::redact(r.error.as_deref().unwrap_or("failed")))
            },
            Ok(r) => RunOutcome {
                state: RunState::Completed,
                text: clite_tools::gate::redact(&r.final_text),
                session_id: session,
            },
        }
    }
}

// ── starting the listener ────────────────────────────────────────────────────────────────

fn load(config: &Config) -> Result<AgentsConfig, String> {
    AgentsConfig::from_config(config)
}

/// The listener, when the config asks for one. `deliver` is the gateway in this process.
pub fn server(
    paths: &Paths,
    config: &Config,
    global: &GlobalArgs,
    deliver: Option<Arc<dyn Deliverer>>,
) -> Result<Option<Server>, String> {
    let agents = load(config)?;
    if !agents.enabled || agents.listen.is_empty() {
        return Ok(None);
    }
    let runner = AgentRunner {
        paths: paths.clone(),
        config: config.clone(),
        provider: global.provider.clone(),
        model: global.model.clone(),
        deliver,
    };
    Ok(Some(Server::new(agents, paths.clone(), Arc::new(runner))))
}

/// Start the listener beside the gateway, when configured. It waits until the gateway runs,
/// since a task that goes on after a restart may need the operator's yes at once, and stops with
/// `stop`; await it then, so that running tasks end their commands and can go on later.
pub fn spawn_beside_gateway(
    paths: &Paths,
    global: &GlobalArgs,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let server = Config::load(&paths.config_file()).ok().and_then(|config| {
        server(paths, &config, global, Some(Arc::new(clite_cron::scheduler::GatewayDeliverer)))
            .inspect_err(|e| tracing::warn!("agents: not started: {e}"))
            .ok()
            .flatten()
    });
    tokio::spawn(async move {
        let Some(server) = server else { return };
        while clite_core::messaging::active().is_none() {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
        if let Err(e) = server.serve(stop).await {
            tracing::warn!("agents: {e:#}");
        }
    })
}

// ── the command ──────────────────────────────────────────────────────────────────────────

pub async fn command(
    paths: &Paths,
    config: &Config,
    global: &GlobalArgs,
    action: Option<AgentsAction>,
) -> i32 {
    let agents = match load(config) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match action.unwrap_or(AgentsAction::Peers) {
        AgentsAction::Serve => {
            if !agents.enabled {
                eprintln!(
                    "The agent connector is off: set agents.enabled: true (see docs/referensi/konfigurasi.md)."
                );
                return 1;
            }
            if agents.listen.is_empty() {
                eprintln!("Nothing to listen on: add agents.listen (a WireGuard or Tailscale address).");
                return 1;
            }
            if is_listening(paths) {
                eprintln!(
                    "Another C-lite process already listens for agents in this home (the gateway does so too)."
                );
                return 1;
            }
            let Ok(Some(server)) = server(paths, config, global, None) else { return 1 };
            let stop = CancellationToken::new();
            crate::gateway::stop_on_signal(stop.clone());
            println!(
                "Listening for agents ({}). Approval requests: clite-rust tasks allow|deny <id>.",
                agents
                    .listen
                    .iter()
                    .map(|l| format!("{} {}:{}", l.network.as_str(), l.address, l.port))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            match server.serve(stop).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("{e:#}");
                    1
                }
            }
        }
        AgentsAction::Token { action } => token(paths, &agents, action),
        AgentsAction::Peers => {
            if agents.peers.is_empty() {
                println!("No agents configured (agents.peers).");
                return 0;
            }
            if !agents.enabled {
                println!("(agents.enabled is false: the tools and the listener are off)");
            }
            let tokens: Vec<String> =
                TokenStore::for_home(paths).list().into_iter().map(|r| r.peer).collect();
            for peer in agents.peers.values() {
                let reach = match &peer.via {
                    Some(hub) => format!("through {hub}"),
                    None => peer.addresses.join(", "),
                };
                let outgoing = if paths.secret(&peer.token_env).is_some() { "yes" } else { "missing" };
                let incoming = if tokens.contains(&peer.name) { "yes" } else { "none" };
                println!(
                    "{}  {reach}\n  policy {}, token to it ({}): {outgoing}, token from it: {incoming}",
                    peer.name, peer.policy, peer.token_env
                );
            }
            0
        }
        AgentsAction::Ping { peer } => {
            let names: Vec<String> = match peer {
                Some(p) => vec![p],
                None => agents.peers.keys().cloned().collect(),
            };
            let mut code = 0;
            for name in names {
                let started = std::time::Instant::now();
                let outcome = match Client::for_peer(&agents, paths, &name) {
                    Ok(c) => c.fetch_card().await.map(|(card, from)| (CardSummary::from_value(&card), from)),
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok((card, from)) => println!(
                        "{name}: ok in {} ms at {from} ({}{})",
                        started.elapsed().as_millis(),
                        card.name,
                        if card.skills.is_empty() {
                            String::new()
                        } else {
                            format!(": {}", card.skills.join(", "))
                        }
                    ),
                    Err(e) => {
                        code = 1;
                        println!("{name}: {e}");
                    }
                }
            }
            code
        }
        AgentsAction::Card => {
            let url = agents
                .listen
                .first()
                .map(|l| format!("http://{}:{}", l.address, l.port))
                .unwrap_or_else(|| "http://<address>:9910".into());
            let card = clite_a2a::types::agent_card(
                &agents.name,
                &agents.description,
                &url,
                &[("general".into(), agents.description.clone())],
                &[(clite_a2a::trace::TRACE_EXTENSION, "Hop count and path against loops between agents")],
            );
            println!("{}", serde_json::to_string_pretty(&card).unwrap_or_default());
            0
        }
        AgentsAction::Doctor { reach } => {
            use clite_a2a::doctor::Level;
            let checks = clite_a2a::doctor::run(&agents, paths, reach).await;
            for check in &checks {
                let mark = match check.level {
                    Level::Ok => "ok  ",
                    Level::Warn => "warn",
                    Level::Fail => "FAIL",
                };
                println!("{mark}  {}", check.what);
            }
            i32::from(checks.iter().any(|c| c.level == Level::Fail))
        }
        AgentsAction::Discover => {
            match clite_a2a::net::discover(&agents.tailscale.command, &agents.tailscale.tag).await {
                Ok(found) if found.is_empty() => {
                    println!("No tailnet node carries {}.", agents.tailscale.tag);
                    0
                }
                Ok(found) => {
                    for c in found {
                        let known = agents.peers.values().any(|p| {
                            p.tailscale_node.as_deref() == Some(c.node.as_str())
                                || p.addresses.iter().any(|a| a.contains(&c.dns_name))
                        });
                        println!(
                            "{}  {}  {}  {}{}",
                            c.node,
                            c.dns_name,
                            c.addresses.join(", "),
                            if c.online { "online" } else { "offline" },
                            if known { "" } else { "  (not under agents.peers yet)" }
                        );
                    }
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
    }
}

fn token(paths: &Paths, agents: &AgentsConfig, action: TokenAction) -> i32 {
    let store = TokenStore::for_home(paths);
    match action {
        TokenAction::Create { peer } => {
            if !agents.peers.contains_key(&peer) {
                eprintln!("'{peer}' is not under agents.peers: add it there first.");
                return 1;
            }
            match store.create(&peer) {
                Ok(token) => {
                    println!("{token}");
                    eprintln!(
                        "Give this token to {peer} (shown once; only its hash is kept). In Hermes: add \
                         clite:<token> to A2A_PEER_TOKENS, or the token under the C-lite entry of a2a_agents."
                    );
                    0
                }
                Err(e) => {
                    eprintln!("cannot save the token: {e}");
                    1
                }
            }
        }
        TokenAction::List => {
            let list = store.list();
            if list.is_empty() {
                println!("No tokens yet: clite-rust agents token create <peer>.");
            }
            for record in list {
                let used = record
                    .last_used_at
                    .and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0))
                    .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "never".into());
                println!("{}  last used {used}", record.peer);
            }
            0
        }
        TokenAction::Revoke { peer } => match store.revoke(&peer) {
            Ok(true) => {
                println!("Revoked {peer}'s token.");
                0
            }
            Ok(false) => {
                println!("{peer} had no token.");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_task_mode_is_capped_by_the_policy() {
        let normal = Config::default();
        assert_eq!(task_mode(&normal, PermissionMode::Normal), PermissionMode::Normal);
        assert_eq!(task_mode(&normal, PermissionMode::Plan), PermissionMode::Plan);
        let auto = Config::from_yaml("approvals: {mode: auto}").unwrap();
        assert_eq!(task_mode(&auto, PermissionMode::Normal), PermissionMode::Normal);
        assert_eq!(task_mode(&auto, PermissionMode::Auto), PermissionMode::Auto);
        let plan = Config::from_yaml("approvals: {mode: plan}").unwrap();
        assert_eq!(task_mode(&plan, PermissionMode::Auto), PermissionMode::Plan);
    }

    #[tokio::test]
    async fn a_question_goes_to_the_sending_agent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let runner = AgentRunner {
            paths: paths.clone(),
            config: Config::default(),
            provider: None,
            model: None,
            deliver: None,
        };
        let job = InboundJob {
            task_id: "0123456789".into(),
            context_id: "c".into(),
            peer: "hermes".into(),
            policy: clite_a2a::Policy::full(),
            prompt: "x\n<<<AGENT MESSAGE (untrusted)>>>\nbuild the report\n<<<END AGENT MESSAGE>>>".into(),
            resume_session: None,
            restarted: false,
            trace: clite_a2a::Trace::origin("hermes", 4),
        };
        let approver = runner.approver(&job);
        let reply = approver.clarify("which month?".into(), vec!["May".into(), "June".into()]).await.unwrap();
        assert!(reply.contains("goes to hermes"));
        assert_eq!(approver.question().as_deref(), Some("which month? (options: May, June)"));
        assert_eq!(message_line(&job.prompt), "build the report");
    }

    #[tokio::test]
    async fn without_a_gateway_approvals_wait_for_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let config = Config::from_yaml("autonomy: {approval_timeout_minutes: 0.001}").unwrap();
        let runner = AgentRunner {
            paths: paths.clone(),
            config: config.clone(),
            provider: None,
            model: None,
            deliver: None,
        };
        let job = InboundJob {
            task_id: "abcdef123456".into(),
            context_id: "c".into(),
            peer: "hermes".into(),
            policy: clite_a2a::Policy::full(),
            prompt: "<<<AGENT MESSAGE (untrusted)>>>\nclean up\n".into(),
            resume_session: None,
            restarted: false,
            trace: clite_a2a::Trace::origin("hermes", 4),
        };
        let approver = runner.approver(&job);
        let request = ApprovalRequest {
            command: "rm -rf /srv/data".into(),
            description: "recursive delete".into(),
            pattern_keys: vec!["rm_rf".into()],
            choices: vec![ApprovalChoice::Once, ApprovalChoice::Deny],
            tool_name: "terminal".into(),
        };
        // Nobody answers: the request is recorded for the operator, then expires as a refusal.
        assert_eq!(approver.approve(request).await, ApprovalChoice::Deny);
        let home = clite_cron::Autonomy::for_home(&paths, &config);
        let all = std::fs::read_to_string(&home.broker.path).unwrap();
        assert!(all.contains("rm -rf /srv/data"), "{all}");
        assert!(all.contains("Task from hermes: clean up"), "{all}");
    }

    fn mock_runner(home: &std::path::Path, config: &str) -> AgentRunner {
        let paths = Paths::at(home);
        paths.ensure().unwrap();
        AgentRunner {
            paths,
            config: Config::from_yaml(config).unwrap(),
            provider: Some("mock".into()),
            model: None,
            deliver: None,
        }
    }

    fn job(prompt: &str) -> InboundJob {
        InboundJob {
            task_id: uuid_like(),
            context_id: "c".into(),
            peer: "hermes".into(),
            policy: clite_a2a::Policy::full(),
            prompt: prompt.into(),
            resume_session: None,
            restarted: false,
            trace: clite_a2a::Trace::origin("hermes", 4),
        }
    }

    fn uuid_like() -> String {
        format!(
            "{:016x}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        )
    }

    #[tokio::test]
    async fn a_task_runs_as_an_agent_session() {
        let dir = tempfile::tempdir().unwrap();
        let runner = mock_runner(&dir.path().join("home"), "{}");
        let out = runner.run(job("hello from hermes"), Progress::none(), CancellationToken::new()).await;
        assert_eq!(out.state, RunState::Completed, "{out:?}");
        assert!(out.text.contains("hello from hermes"), "{out:?}");
        assert!(out.session_id.is_some());
    }

    #[tokio::test]
    async fn a_destructive_command_waits_for_the_operator_not_the_sender() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        std::fs::create_dir(&marker).unwrap();
        let runner = mock_runner(&dir.path().join("home"), "autonomy: {approval_timeout_minutes: 0.001}");
        let prompt = format!(r#"!terminal {{"command": "rm -rf {}"}}"#, marker.display());
        let out = runner.run(job(&prompt), Progress::none(), CancellationToken::new()).await;
        assert!(marker.exists(), "the destructive command ran without the operator's yes");
        assert_eq!(out.state, RunState::Completed, "{out:?}");
        let home = clite_cron::Autonomy::for_home(&runner.paths, &runner.config);
        let asked = std::fs::read_to_string(&home.broker.path).unwrap();
        assert!(asked.contains("rm -rf"), "{asked}");
    }

    #[tokio::test]
    async fn a_question_pauses_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let runner = mock_runner(&dir.path().join("home"), "{}");
        let out = runner
            .run(
                job(r#"!clarify {"question": "which warehouse?"}"#),
                Progress::none(),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(out.state, RunState::InputRequired, "{out:?}");
        assert!(out.text.contains("which warehouse?"));
    }

    #[tokio::test]
    async fn a_plan_policy_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("made.txt");
        let runner = mock_runner(&dir.path().join("home"), "{}");
        let mut j = job(&format!(r#"!write_file {{"path": "{}", "content": "x"}}"#, target.display()));
        j.policy = clite_a2a::Policy::guest();
        let out = runner.run(j, Progress::none(), CancellationToken::new()).await;
        assert!(!target.exists(), "plan mode wrote a file: {out:?}");
    }

    /// The policy of the sender and the hops of its task hold for a subagent as well.
    #[tokio::test]
    async fn a_subagent_does_not_pass_on_what_the_task_may_not() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config = "agents: {enabled: true, peers: {nexa: {addresses: ['http://127.0.0.1:1']}}}";
        let runner = mock_runner(&home, config);
        std::fs::write(home.join(".env"), "A2A_TOKEN_NEXA=fake-token-not-real\n").unwrap();
        let send = r#"!a2a_send {"agent": "nexa", "message": "do it for me"}"#;
        let ask = serde_json::json!({"goal": send, "toolsets": ["agents"]});
        let mut j = job(&format!("!delegate_task {ask}"));
        j.policy.may_forward = false;
        let out = runner.run(j, Progress::none(), CancellationToken::new()).await;
        assert!(out.text.contains("policy does not allow passing work on"), "{out:?}");
    }

    /// Run `job` and stop it once `ready` holds; how it ended, and the session it named.
    async fn cut_off(
        runner: &AgentRunner,
        job: InboundJob,
        ready: impl Fn(&AgentRunner) -> bool,
    ) -> (RunOutcome, Option<String>) {
        let named = Arc::new(Mutex::new(None));
        let progress = {
            let named = named.clone();
            Progress::new(|_| {}, move |id| *named.lock().unwrap() = Some(id))
        };
        let cancel = CancellationToken::new();
        let stopping = async {
            while !ready(runner) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            cancel.cancel();
        };
        let both = async { tokio::join!(runner.run(job, progress, cancel.clone()), stopping).0 };
        let out = tokio::time::timeout(Duration::from_secs(20), both).await.expect("the run did not stop");
        let named = named.lock().unwrap().clone();
        (out, named)
    }

    fn pending(runner: &AgentRunner) -> usize {
        clite_cron::Autonomy::for_home(&runner.paths, &runner.config).broker.pending().len()
    }

    #[tokio::test]
    async fn work_that_was_cut_off_goes_on_in_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let runner = mock_runner(&dir.path().join("home"), "{}");
        let begun = dir.path().join("begun");
        let first = job(&format!(r#"!terminal {{"command": "touch {}; sleep 60"}}"#, begun.display()));
        let (out, named) = cut_off(&runner, first.clone(), |_| begun.exists()).await;
        assert_eq!((out.state, out.text.as_str()), (RunState::Failed, "canceled"));
        assert!(named.is_some() && named == out.session_id, "{named:?} {out:?}");

        let next = InboundJob { resume_session: named.clone(), restarted: true, ..first };
        let out = runner.run(next, Progress::none(), CancellationToken::new()).await;
        assert_eq!(out.session_id, named);
        // The mock model answers with what it was told.
        assert!(out.text.contains("restarted while you worked on this task for hermes"), "{out:?}");
    }

    #[tokio::test]
    async fn a_stop_that_comes_before_the_turn_counts() {
        let dir = tempfile::tempdir().unwrap();
        let runner = mock_runner(&dir.path().join("home"), "{}");
        let (out, _) = cut_off(&runner, job(r#"!terminal {"command": "sleep 60"}"#), |_| true).await;
        assert_eq!((out.state, out.text.as_str()), (RunState::Failed, "canceled"));
    }

    #[tokio::test]
    async fn no_approval_stays_open_for_a_run_that_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        std::fs::create_dir(&marker).unwrap();
        let runner = mock_runner(&dir.path().join("home"), "{}");
        let asking = job(&format!(r#"!terminal {{"command": "rm -rf {}"}}"#, marker.display()));
        let (out, _) = cut_off(&runner, asking.clone(), |r| pending(r) == 1).await;
        assert_eq!(out.state, RunState::Failed, "{out:?}");
        assert!(marker.exists());
        assert_eq!(pending(&runner), 0);

        // Left by a process that died: closed when the work goes on.
        let task = format!("a2a-{}", &asking.task_id[..8]);
        let broker = clite_cron::Autonomy::for_home(&runner.paths, &runner.config).broker;
        broker.request(&task, "x", "run `rm`", "is destructive", 1.0).unwrap();
        runner.approver(&asking);
        assert_eq!(pending(&runner), 1);
        runner.approver(&InboundJob { restarted: true, ..asking });
        assert_eq!(pending(&runner), 0);
    }
}
