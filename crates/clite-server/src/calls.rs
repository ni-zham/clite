//! Turns run for a request instead of a connected client: the OpenAI API and the webhooks.
//!
//! Each runs in a task of its own, so whatever becomes of the request, the turn ends properly
//! and what it did is stored. Requests that belong together follow each other, a client that
//! goes away stops its turn, and the server stops them all when it ends.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::OwnedMutexGuard;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use clite_agent::{TURN_END, TurnReport};
use clite_core::EventSink;
use clite_core::approval::DenyAll;
use clite_rpc::hub::SessionSpec;
use clite_state::SessionDb;

use crate::app::AppState;

#[derive(Default)]
pub struct Calls {
    stop: CancellationToken,
    running: TaskTracker,
    queues: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// One turn to run.
#[derive(Debug, Default)]
pub struct Call {
    pub prompt: String,
    pub model: Option<String>,
    /// The conversation it goes on with, under the name the client gave it; one of its own
    /// without.
    pub conversation: Option<String>,
}

/// A turn under way. Dropped before it is over, it is stopped.
pub struct Running {
    turn: JoinHandle<anyhow::Result<TurnReport>>,
    _client: DropGuard,
}

impl Running {
    pub async fn finish(mut self) -> anyhow::Result<TurnReport> {
        (&mut self.turn).await?
    }
}

impl Calls {
    /// Wait until everybody who came before for `name` is done.
    pub async fn queue(&self, name: &str) -> OwnedMutexGuard<()> {
        let queue = {
            let mut queues = self.queues.lock().unwrap();
            // Those nobody is in any more go.
            queues.retain(|_, queue| Arc::strong_count(queue) > 1);
            queues.entry(name.to_string()).or_default().clone()
        };
        queue.lock_owned().await
    }

    /// Stop every turn and wait until they have ended.
    pub async fn shut_down(&self) {
        self.stop.cancel();
        self.running.close();
        let _ = tokio::time::timeout(TURN_END, self.running.wait()).await;
    }

    pub fn start(&self, state: &Arc<AppState>, call: Call, events: EventSink) -> Running {
        let stop = self.stop.child_token();
        let turn = self.running.spawn(run(state.clone(), call, events, stop.clone()));
        Running { turn, _client: stop.drop_guard() }
    }
}

async fn run(
    state: Arc<AppState>,
    call: Call,
    events: EventSink,
    stop: CancellationToken,
) -> anyhow::Result<TurnReport> {
    let mut _alone = None;
    if let Some(conversation) = &call.conversation {
        let turn = stop.run_until_cancelled(state.calls.queue(conversation)).await;
        _alone = Some(turn.ok_or_else(|| anyhow::anyhow!("the client went away before its turn"))?);
    }
    let db = SessionDb::open(&state.paths.state_db()).ok();
    let known_as = call.conversation.as_ref().map(|name| format!("api_session:{name}"));
    let resume = match (&db, &known_as) {
        (Some(db), Some(key)) => {
            db.get_meta(key).ok().flatten().filter(|id| db.session_exists(id).unwrap_or(false))
        }
        _ => None,
    };
    let spec = SessionSpec { platform: "api".into(), model: call.model, resume, ..SessionSpec::default() };
    let runtime = state.hub.factory.create(&spec, Arc::new(DenyAll)).await?;
    if let (Some(db), Some(key)) = (&db, &known_as) {
        let _ = db.set_meta(key, &runtime.session_id());
    }
    let turn = runtime.begin_turn()?;
    Ok(runtime.stopped_by(&stop, turn.run(call.prompt, events)).await)
}
