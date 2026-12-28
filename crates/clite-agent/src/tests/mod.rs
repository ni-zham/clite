//! Loop, runtime, slash-command and delegation tests with a scripted provider and simple
//! tools (no network, no SQLite: sessions live in `MemStore`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::approval::ApproveAll;
use clite_core::{
    AgentEvent, ChatRequest, ChunkFn, Config, Delegator, EventSink, FinishReason, Message,
    NormalizedResponse, Paths, PermissionMode, Provider, ProviderError, Role, StatusKind, StreamChunk,
    SubagentEvent, Tool, ToolCall, ToolContext, Usage,
};
use clite_providers::Route;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc::UnboundedReceiver};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, AgentSetup, Compression, ProviderSource, TurnReport};
use crate::delegation::AgentDelegator;
use crate::runtime::{Runtime, RuntimeOptions, RuntimeParts, SlashAction};
use crate::store::{MemStore, Store};
use crate::turn::TurnControl;

mod delegation;
mod goal;
mod hooks;
mod images;
mod ocr;
mod persistence;
mod queue;
mod recovery;
mod runtime;
mod secrets;
mod turn_loop;

// ── scripted provider ────────────────────────────────────────────────────────────────────

enum Step {
    /// Stream the text (if any), then return the response.
    Reply(NormalizedResponse),
    Fail(ProviderError),
    /// Stream a little, then wait until cancelled.
    Hang,
    /// Wait for the notify, then reply.
    Gate(Arc<Notify>, NormalizedResponse),
}

struct Scripted {
    name: String,
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<ChatRequest>>,
    /// Reply with this when the script runs out.
    default: Option<String>,
}

impl Scripted {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Scripted {
            name: "test".into(),
            steps: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
            default: None,
        })
    }
    fn named(name: &str, steps: Vec<Step>, default: Option<&str>) -> Arc<Self> {
        Arc::new(Scripted {
            name: name.into(),
            steps: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
            default: default.map(str::to_string),
        })
    }
    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn text(t: &str) -> NormalizedResponse {
    NormalizedResponse {
        content: Some(t.into()),
        finish_reason: FinishReason::Stop,
        usage: Some(Usage { input_tokens: 100, output_tokens: 10, ..Default::default() }),
        ..Default::default()
    }
}

fn calls(list: &[(&str, &str, Value)]) -> NormalizedResponse {
    NormalizedResponse {
        content: None,
        tool_calls: list
            .iter()
            .map(|(id, name, args)| ToolCall {
                id: (*id).into(),
                name: (*name).into(),
                arguments: args.to_string(),
                cut_off: false,
            })
            .collect(),
        finish_reason: FinishReason::ToolCalls,
        usage: Some(Usage { input_tokens: 100, output_tokens: 10, ..Default::default() }),
        ..Default::default()
    }
}

#[async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        &self.name
    }
    async fn complete(
        &self,
        request: &ChatRequest,
        on_chunk: ChunkFn<'_>,
        cancel: &CancellationToken,
    ) -> Result<NormalizedResponse, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        let step = self.steps.lock().unwrap().pop_front();
        let step = match step {
            Some(s) => s,
            None => match &self.default {
                Some(t) => Step::Reply(text(t)),
                None => return Err(ProviderError::BadResponse("script exhausted".into())),
            },
        };
        match step {
            Step::Reply(r) => {
                on_chunk(StreamChunk::ResponseStart);
                if let Some(t) = &r.content {
                    on_chunk(StreamChunk::Text(t.clone()));
                }
                Ok(r)
            }
            Step::Fail(e) => Err(e),
            Step::Hang => {
                on_chunk(StreamChunk::ResponseStart);
                on_chunk(StreamChunk::Text("partial ".into()));
                cancel.cancelled().await;
                Err(ProviderError::Cancelled)
            }
            Step::Gate(notify, r) => {
                tokio::select! {
                    _ = notify.notified() => Ok(r),
                    _ = cancel.cancelled() => Err(ProviderError::Cancelled),
                }
            }
        }
    }
}

struct Source {
    providers: Vec<(String, Arc<Scripted>)>,
    fallbacks: Vec<Route>,
}

impl ProviderSource for Source {
    fn build(&self, route: &Route) -> anyhow::Result<Arc<dyn Provider>> {
        self.providers
            .iter()
            .find(|(n, _)| *n == route.provider)
            .map(|(_, p)| p.clone() as Arc<dyn Provider>)
            .ok_or_else(|| anyhow::anyhow!("no provider {}", route.provider))
    }
    fn fallbacks(&self) -> Vec<Route> {
        self.fallbacks.clone()
    }
}

fn route(provider: &str) -> Route {
    Route {
        provider: provider.into(),
        model: format!("{provider}-model"),
        base_url: String::new(),
        api_mode: "mock".into(),
    }
}

// ── tools ────────────────────────────────────────────────────────────────────────────────

/// Read-only: sleeps `ms`, records its tag when done, returns the tag.
struct SleepRead {
    done: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for SleepRead {
    fn name(&self) -> &str {
        "sleep_read"
    }
    fn toolset(&self) -> &str {
        "file"
    }
    fn description(&self) -> &str {
        "sleep then return the tag"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"ms": {"type": "integer"}, "tag": {"type": "string"}}})
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, _ctx: &ToolContext) -> String {
        let ms = args["ms"].as_u64().unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        let tag = args["tag"].as_str().unwrap_or("").to_string();
        self.done.lock().unwrap().push(tag.clone());
        json!({"tag": tag}).to_string()
    }
}

/// Not read-only: records its tag.
struct Write {
    done: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for Write {
    fn name(&self) -> &str {
        "write"
    }
    fn toolset(&self) -> &str {
        "file"
    }
    fn description(&self) -> &str {
        "record the tag"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"tag": {"type": "string"}}})
    }
    async fn call(&self, args: Value, _ctx: &ToolContext) -> String {
        let ms = args["ms"].as_u64().unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        let tag = args["tag"].as_str().unwrap_or("").to_string();
        self.done.lock().unwrap().push(tag.clone());
        json!({"ok": tag}).to_string()
    }
}

/// Never finishes on its own.
struct Hang;

#[async_trait]
impl Tool for Hang {
    fn name(&self) -> &str {
        "hang"
    }
    fn toolset(&self) -> &str {
        "terminal"
    }
    fn description(&self) -> &str {
        "wait forever"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn call(&self, _args: Value, _ctx: &ToolContext) -> String {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

// ── harness ──────────────────────────────────────────────────────────────────────────────

struct Harness {
    _dir: tempfile::TempDir,
    paths: Paths,
    store: Arc<MemStore>,
    done: Arc<Mutex<Vec<String>>>,
}

fn harness() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("home"));
    paths.ensure().unwrap();
    Harness { paths, store: Arc::new(MemStore::default()), done: Arc::new(Mutex::new(Vec::new())), _dir: dir }
}

/// The tests' config: `yaml` with the questions on (normal start mode, `approvals.ask:
/// destructive`), as the defaults were before approvals were turned off out of the box.
fn config(yaml: &str) -> Config {
    Config::from_yaml_asking(yaml).unwrap()
}

impl Harness {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(SleepRead { done: self.done.clone() }),
            Arc::new(Write { done: self.done.clone() }),
            Arc::new(Hang),
        ]
    }

    fn setup(&self, config: Config, source: Arc<dyn ProviderSource>) -> AgentSetup {
        AgentSetup {
            paths: self.paths.clone(),
            config: Arc::new(config),
            platform: "cli".into(),
            cwd: self.paths.home.clone(),
            approver: Arc::new(ApproveAll),
            source,
            store: Some(self.store.clone() as Arc<dyn Store>),
            memory: None,
            tools: self.tools(),
            agent_tools: true,
            max_turns: None,
            profile_name: "default".into(),
        }
    }

    fn agent(
        &self,
        yaml: &str,
        provider: Arc<Scripted>,
        fallbacks: Vec<(Route, Arc<Scripted>)>,
    ) -> Arc<Agent> {
        let mut providers = vec![("test".to_string(), provider.clone())];
        providers.extend(fallbacks.iter().map(|(r, p)| (r.provider.clone(), p.clone())));
        let source =
            Arc::new(Source { providers, fallbacks: fallbacks.into_iter().map(|(r, _)| r).collect() });
        Agent::new(self.setup(config(yaml), source), None, route("test"), provider)
    }

    fn runtime(&self, yaml: &str, provider: Arc<Scripted>) -> Arc<Runtime> {
        self.runtime_with(config(yaml), provider)
    }

    /// [`Harness::runtime`] with this config as it is (no questions turned on).
    fn runtime_with(&self, config: Config, provider: Arc<Scripted>) -> Arc<Runtime> {
        let options = RuntimeOptions {
            paths: self.paths.clone(),
            config,
            platform: "cli".into(),
            provider: None,
            model: None,
            toolsets: None,
            cwd: Some(self.paths.home.clone()),
            yolo: false,
            mode: None,
            resume: None,
            max_turns: None,
        };
        let source =
            Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
        Runtime::with_parts(
            options,
            Arc::new(ApproveAll),
            RuntimeParts {
                route: route("test"),
                provider,
                source,
                store: Some(self.store.clone() as Arc<dyn Store>),
                memory: None,
                tools: self.tools(),
            },
        )
        .unwrap()
    }
}

/// A turn of `agent` on a task of its own, and what stops it.
fn start_turn(
    agent: &Arc<Agent>,
    message: &str,
    events: EventSink,
) -> (tokio::task::JoinHandle<TurnReport>, Arc<TurnControl>) {
    let (agent, message, control) = (agent.clone(), Message::user(message), TurnControl::new());
    let turn = control.clone();
    (tokio::spawn(async move { agent.run_turn(message, events, turn).await }), control)
}

fn drain(rx: &mut UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        out.push(e);
    }
    out
}

fn statuses(events: &[AgentEvent], kind: StatusKind) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Status { kind: k, text } if *k == kind => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Every assistant tool call has exactly one tool result after it.
fn assert_paired(messages: &[Message]) {
    for (i, m) in messages.iter().enumerate() {
        for call in &m.tool_calls {
            let answered = messages[i + 1..]
                .iter()
                .filter(|r| r.role == Role::Tool && r.tool_call_id.as_deref() == Some(call.id.as_str()))
                .count();
            assert_eq!(answered, 1, "tool call {} answered {answered} times", call.id);
        }
    }
}

const QUIET: &str = "memory:\n  memory_enabled: false\n  user_profile_enabled: false\n";

fn seed(agent: &Agent, exchanges: usize) {
    for i in 0..exchanges {
        agent.append_message(Message::user(format!("question {i} {}", "x".repeat(200))));
        agent.append_message(Message::assistant(format!("answer {i} {}", "y".repeat(200))));
    }
}

const SMALL_PROTECT: &str = "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ncompression:\n  protect_first_n: 1\n  protect_last_n: 2\n";

const GOAL_QUIET: &str =
    "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\n";
