//! What every connection of one process shares: the event log, the detached sessions and the
//! way to build a runtime for a new session.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use clite_agent::{Runtime, RuntimeOptions, TURN_END};
use clite_core::{Approver, Config, Paths};

use crate::replay::{DEFAULT_GRACE, DetachedSessions, EventLog};
use crate::session::RpcSession;
use crate::transport::Transport;

/// What `session.create` asked for.
#[derive(Debug, Clone, Default)]
pub struct SessionSpec {
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub toolsets: Option<Vec<String>>,
    pub yolo: bool,
    pub resume: Option<String>,
    pub platform: String,
}

/// Builds the runtime behind a new session.
#[async_trait]
pub trait RuntimeFactory: Send + Sync {
    async fn create(&self, spec: &SessionSpec, approver: Arc<dyn Approver>) -> anyhow::Result<Arc<Runtime>>;
    fn paths(&self) -> Paths;
    /// The effective config, read fresh (a `config.set` shows at once).
    fn config(&self) -> Config;
}

/// The runtime every surface uses, from the profile's home and config.
pub struct DefaultFactory {
    pub paths: Paths,
    /// Forced provider (tests and `--provider mock`), ahead of the session's own choice.
    pub provider: Option<String>,
    pub max_turns: Option<u32>,
}

impl DefaultFactory {
    pub fn new(paths: Paths) -> Self {
        DefaultFactory { paths, provider: None, max_turns: None }
    }
}

#[async_trait]
impl RuntimeFactory for DefaultFactory {
    async fn create(&self, spec: &SessionSpec, approver: Arc<dyn Approver>) -> anyhow::Result<Arc<Runtime>> {
        let options = RuntimeOptions {
            paths: self.paths.clone(),
            config: self.config(),
            platform: spec.platform.clone(),
            provider: self.provider.clone().or_else(|| spec.provider.clone()),
            model: spec.model.clone(),
            toolsets: spec.toolsets.clone(),
            cwd: spec.cwd.as_ref().filter(|c| !c.is_empty()).map(std::path::PathBuf::from),
            yolo: spec.yolo,
            mode: None,
            resume: spec.resume.clone(),
            max_turns: self.max_turns,
        };
        Runtime::new(options, approver).await
    }
    fn paths(&self) -> Paths {
        self.paths.clone()
    }
    fn config(&self) -> Config {
        Config::load(&self.paths.config_file()).unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub struct HubOptions {
    pub per_session: usize,
    pub sessions: usize,
    pub grace: Duration,
}

impl Default for HubOptions {
    fn default() -> Self {
        HubOptions {
            per_session: crate::replay::DEFAULT_PER_SESSION,
            sessions: crate::replay::DEFAULT_SESSIONS,
            grace: DEFAULT_GRACE,
        }
    }
}

impl HubOptions {
    /// `server.replay_events`, `server.replay_sessions` and `server.resume_grace_seconds`.
    pub fn from_config(config: &Config) -> Self {
        let d = HubOptions::default();
        HubOptions {
            per_session: config.get_u64("server.replay_events").map(|v| v as usize).unwrap_or(d.per_session),
            sessions: config.get_u64("server.replay_sessions").map(|v| v as usize).unwrap_or(d.sessions),
            grace: config.get_f64("server.resume_grace_seconds").map(clite_core::seconds).unwrap_or(d.grace),
        }
    }
}

/// How long to wait for a closed session: its turn ends, then its container is removed.
const LET_GO: Duration = Duration::from_secs(TURN_END.as_secs() + 5);

/// Where an event goes.
pub enum To {
    Client(Arc<dyn Transport>),
    /// The client is gone. The event is kept, for one that comes back.
    Log,
    /// The session is closed: nobody will ask for it.
    Nobody,
}

pub struct Hub {
    /// Locked while an event is numbered and sent, and while a session changes its connection.
    pub log: Mutex<EventLog>,
    pub detached: Arc<DetachedSessions>,
    pub factory: Arc<dyn RuntimeFactory>,
    /// Every session of this process, whatever connection it is on.
    sessions: Mutex<Vec<Weak<RpcSession>>>,
}

impl Hub {
    pub fn new(factory: Arc<dyn RuntimeFactory>, options: HubOptions) -> Arc<Self> {
        Arc::new(Hub {
            log: Mutex::new(EventLog::new(options.per_session, options.sessions)),
            detached: DetachedSessions::new(options.grace),
            factory,
            sessions: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn register(&self, session: &Arc<RpcSession>) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|s| s.strong_count() > 0);
        sessions.push(Arc::downgrade(session));
    }

    fn alive(&self) -> Vec<Arc<RpcSession>> {
        self.sessions.lock().unwrap().iter().filter_map(Weak::upgrade).collect()
    }

    /// The open sessions of every connection, and those held for a client that may come back.
    pub fn sessions(&self) -> Vec<Arc<RpcSession>> {
        self.alive().into_iter().filter(|s| !s.is_closed()).collect()
    }

    /// The open session that serves the stored conversation `stored`.
    pub fn serving(&self, stored: &str) -> Option<Arc<RpcSession>> {
        self.sessions().into_iter().find(|s| s.runtime.session_id() == stored)
    }

    /// Wait until no session that was closed still ends its turn in the conversation `stored`:
    /// what it leaves there would be missing in a session that opens it now.
    pub(crate) async fn ended(&self, stored: &str) {
        for session in self.alive() {
            if session.is_closed() && session.runtime.session_id() == stored {
                let _ = tokio::time::timeout(LET_GO, session.released()).await;
            }
        }
    }

    /// Close every session and wait until their turns have ended (the process stops).
    pub async fn shut_down(&self) {
        let alive = self.alive();
        alive.iter().for_each(|session| session.close());
        let released = futures::future::join_all(alive.iter().map(|session| session.released()));
        let _ = tokio::time::timeout(LET_GO, released).await;
    }

    /// Number, remember and send one event, in one critical section. `to` is asked inside it,
    /// as the session may be about to change its connection.
    pub fn emit(&self, to: impl FnOnce() -> To, event_type: &str, session_id: &str, payload: Value) {
        let mut log = self.log.lock().unwrap();
        let transport = match to() {
            To::Client(transport) => Some(transport),
            To::Log => None,
            To::Nobody => return,
        };
        let params = log.number(event_type, session_id, payload);
        log.remember(&params);
        if let Some(transport) = transport {
            transport.write(json!({"jsonrpc": "2.0", "method": "event", "params": params}));
        }
    }
}
