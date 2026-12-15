//! What every connection of one process shares: the event log, the detached sessions and the
//! way to build a runtime for a new session.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use clite_agent::{Runtime, RuntimeOptions};
use clite_core::{Approver, Config, Paths};

use crate::replay::{DEFAULT_GRACE, DetachedSessions, EventLog};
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
            grace: config
                .get_f64("server.resume_grace_seconds")
                .map(|s| Duration::from_secs_f64(s.max(0.0)))
                .unwrap_or(d.grace),
        }
    }
}

pub struct Hub {
    pub log: Mutex<EventLog>,
    pub detached: Arc<DetachedSessions>,
    pub factory: Arc<dyn RuntimeFactory>,
}

impl Hub {
    pub fn new(factory: Arc<dyn RuntimeFactory>, options: HubOptions) -> Arc<Self> {
        Arc::new(Hub {
            log: Mutex::new(EventLog::new(options.per_session, options.sessions)),
            detached: DetachedSessions::new(options.grace),
            factory,
        })
    }

    /// Number, remember and send one event, in one critical section. With no transport (the
    /// client is gone) the event is still numbered and kept, for a client that comes back.
    pub fn emit(
        &self,
        transport: Option<&dyn Transport>,
        event_type: &str,
        session_id: &str,
        payload: Value,
    ) {
        let mut log = self.log.lock().unwrap();
        let params = json!({
            "type": event_type,
            "session_id": session_id,
            "payload": payload,
            "seq": log.next_seq(),
        });
        log.remember(&params);
        if let Some(transport) = transport {
            transport.write(json!({"jsonrpc": "2.0", "method": "event", "params": params}));
        }
    }
}
