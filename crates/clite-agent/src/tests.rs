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

use crate::agent::{Agent, AgentSetup, Compression, ProviderSource};
use crate::delegation::AgentDelegator;
use crate::runtime::{Runtime, RuntimeOptions, RuntimeParts, SlashAction};
use crate::store::{MemStore, Store};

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

fn config(yaml: &str) -> Config {
    Config::from_yaml(yaml).unwrap()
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
        let options = RuntimeOptions {
            paths: self.paths.clone(),
            config: config(yaml),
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

// ── the loop ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn plain_answer_streams_persists_and_titles() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(text("Hello there."))]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    assert!(agent.try_begin_turn());
    let report = agent.run_turn(Message::user("say hello to the team"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "Hello there.");
    let events = drain(&mut rx);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Step { iteration: 1 })));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Delta { text } if text == "Hello there.")));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Usage { .. })));
    assert_eq!(statuses(&events, StatusKind::Title).len(), 1);
    assert!(!agent.title().is_empty());

    // The request carries the system prompt and the tool schemas.
    let req = provider.requests.lock().unwrap()[0].clone();
    assert_eq!(req.messages[0].role, Role::System);
    assert!(req.tools.iter().any(|t| t.name == "sleep_read"));
    assert!(req.tools.iter().any(|t| t.name == "session_search"));

    // Persisted: user + assistant, with the title.
    let stored = h.store.load_messages(&agent.session_id).unwrap();
    assert_eq!(stored.iter().map(|m| m.role).collect::<Vec<_>>(), vec![Role::User, Role::Assistant]);
    let info = h.store.get_session(&agent.session_id).unwrap().unwrap();
    assert_eq!(info.title, agent.title());
    assert_eq!(info.source, "cli");
}

#[tokio::test]
async fn tool_calls_loop_until_a_final_answer() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "write", json!({"tag": "a"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("write a"), sink).await;
    agent.end_turn();
    assert!(report.completed);
    assert_eq!(report.final_text, "done");
    assert_eq!(report.api_calls, 2);
    let roles: Vec<Role> = agent.messages().iter().map(|m| m.role).collect();
    assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Tool, Role::Assistant]);
    let events = drain(&mut rx);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { name, .. } if name == "write")));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolComplete { result, .. } if result.contains("\"ok\"")))
    );
    // The second request sees the tool result.
    let second = provider.requests.lock().unwrap()[1].clone();
    assert!(second.messages.iter().any(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c1")));
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn read_only_tools_run_in_parallel_and_keep_order() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("a", "sleep_read", json!({"ms": 300, "tag": "slow"})),
            ("b", "sleep_read", json!({"ms": 10, "tag": "fast"})),
            ("c", "sleep_read", json!({"ms": 150, "tag": "mid"})),
        ])),
        Step::Reply(text("ok")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    let started = Instant::now();
    let report = agent.run_turn(Message::user("read"), EventSink::none()).await;
    agent.end_turn();
    assert!(report.completed);
    assert!(started.elapsed() < Duration::from_millis(440), "ran sequentially: {:?}", started.elapsed());
    assert_eq!(*h.done.lock().unwrap(), vec!["fast", "mid", "slow"]);
    let ids: Vec<String> = agent
        .messages()
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
}

#[tokio::test]
async fn mixed_batches_run_sequentially_in_order() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("a", "sleep_read", json!({"ms": 80, "tag": "r1"})),
            ("b", "write", json!({"tag": "w1"})),
            ("c", "sleep_read", json!({"ms": 1, "tag": "r2"})),
        ])),
        Step::Reply(text("ok")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    agent.run_turn(Message::user("go"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(*h.done.lock().unwrap(), vec!["r1", "w1", "r2"]);
}

#[tokio::test]
async fn bad_calls_are_answered_with_errors() {
    let h = harness();
    let mut response = calls(&[("a", "nope", json!({})), ("b", "write", json!({"tag": "x"}))]);
    response.tool_calls[1].arguments = "{not json".into();
    response.tool_calls.push(ToolCall {
        id: "c".into(),
        name: "write".into(),
        arguments: "{\"ta".into(),
        cut_off: true,
    });
    let provider = Scripted::new(vec![Step::Reply(response), Step::Reply(text("recovered"))]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("go"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(report.final_text, "recovered");
    let results: Vec<String> =
        agent.messages().iter().filter(|m| m.role == Role::Tool).map(|m| m.text().to_string()).collect();
    assert_eq!(results.len(), 3);
    assert!(results[0].contains("Unknown tool: nope"), "{}", results[0]);
    assert!(results[1].contains("error"), "{}", results[1]);
    assert!(results[2].contains("error"), "{}", results[2]);
    assert!(h.done.lock().unwrap().is_empty());
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn max_turns_stops_the_loop() {
    let h = harness();
    let looping: Vec<Step> = (0..10)
        .map(|i| Step::Reply(calls(&[(&format!("c{i}"), "write", json!({"tag": i.to_string()}))])))
        .collect();
    let provider = Scripted::named("test", looping, Some("wrapped up"));
    let agent = h.agent(&format!("{QUIET}agent:\n  max_turns: 3\n"), provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("loop"), EventSink::none()).await;
    agent.end_turn();
    assert!(provider.calls() <= 5, "{} calls", provider.calls());
    assert!(!report.final_text.is_empty());
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn interrupt_mid_tool_answers_every_call() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(calls(&[
        ("a", "hang", json!({})),
        ("b", "write", json!({"tag": "never"})),
    ]))]);
    let agent = h.agent(QUIET, provider, vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let a2 = agent.clone();
    let task = tokio::spawn(async move { a2.run_turn(Message::user("hang"), sink).await });
    loop {
        match rx.recv().await {
            Some(AgentEvent::ToolStart { name, .. }) if name == "hang" => break,
            Some(_) => {}
            None => panic!("turn ended before the tool started"),
        }
    }
    agent.interrupt();
    let report = tokio::time::timeout(Duration::from_secs(5), task).await.expect("interrupt hung").unwrap();
    agent.end_turn();
    assert!(report.interrupted);
    assert!(!report.completed);
    let messages = agent.messages();
    assert_paired(&messages);
    assert!(h.done.lock().unwrap().is_empty(), "the second call must not run after the interrupt");
    // The next turn works.
    assert!(agent.try_begin_turn());
    agent.end_turn();
}

#[tokio::test]
async fn interrupt_mid_stream_keeps_history_consistent() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang, Step::Reply(text("second answer"))]);
    let agent = h.agent(QUIET, provider, vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let a2 = agent.clone();
    let task = tokio::spawn(async move { a2.run_turn(Message::user("first"), sink).await });
    loop {
        match rx.recv().await {
            Some(AgentEvent::Delta { .. }) => break,
            Some(_) => {}
            None => panic!("no delta"),
        }
    }
    agent.interrupt();
    let report = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    agent.end_turn();
    assert!(report.interrupted);
    let messages = agent.messages();
    assert_eq!(messages[0].role, Role::User);
    assert_paired(&messages);
    // A new turn after the interrupt runs normally.
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("again"), EventSink::none()).await;
    agent.end_turn();
    assert!(report.completed);
    assert_eq!(report.final_text, "second answer");
}

#[tokio::test]
async fn retryable_errors_are_retried_with_status() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Fail(ProviderError::Http {
            status: 503,
            message: "busy".into(),
            retryable: true,
            retry_after: Some(0.01),
        }),
        Step::Reply(text("after retry")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "after retry");
    assert_eq!(provider.calls(), 2);
    let retries = statuses(&drain(&mut rx), StatusKind::Retry);
    assert_eq!(retries.len(), 1);
    assert!(retries[0].contains("retrying"), "{}", retries[0]);
}

#[tokio::test]
async fn exhausted_retries_fall_back_to_the_next_route() {
    let h = harness();
    let failing = || {
        Step::Fail(ProviderError::Http {
            status: 500,
            message: "down".into(),
            retryable: true,
            retry_after: Some(0.0),
        })
    };
    let primary = Scripted::new(vec![failing(), failing(), failing()]);
    let backup = Scripted::named("backup", vec![Step::Reply(text("from backup"))], None);
    let agent = h.agent(
        &format!("{QUIET}agent:\n  api_max_retries: 1\n"),
        primary.clone(),
        vec![(route("backup"), backup.clone())],
    );
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "from backup");
    assert_eq!(primary.calls(), 2);
    assert_eq!(backup.calls(), 1);
    let events = drain(&mut rx);
    let fallback = statuses(&events, StatusKind::Fallback);
    assert_eq!(fallback.len(), 1);
    assert!(fallback[0].contains("backup-model"), "{}", fallback[0]);
}

#[tokio::test]
async fn non_retryable_errors_end_the_turn() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Fail(ProviderError::Http {
        status: 401,
        message: "bad key".into(),
        retryable: false,
        retry_after: None,
    })]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    assert!(!report.completed);
    assert!(report.error.as_deref().unwrap_or("").contains("bad key"), "{report:?}");
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn a_failed_call_never_repeats_an_oauth_token() {
    let token = "fake-agent-oauth-token-not-real";
    clite_core::credentials::register(token);
    let h = harness();
    let provider = Scripted::new(vec![Step::Fail(ProviderError::Http {
        status: 401,
        message: format!(
            "token {token} expired (sent Authorization: Bearer fake-other-bearer-value-not-real)"
        ),
        retryable: false,
        retry_after: None,
    })]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    let error = report.error.clone().unwrap_or_default();
    assert!(error.contains("token [REDACTED] expired"), "{report:?}");
    assert!(!error.contains("fake-other-bearer-value-not-real"), "{report:?}");
    assert!(!report.final_text.contains(token), "{report:?}");
    clite_core::credentials::unregister(token);
}

#[tokio::test]
async fn empty_responses_are_retried() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(text("")), Step::Reply(text("real answer"))]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(report.final_text, "real answer");
    assert_eq!(provider.calls(), 2);
}

#[tokio::test]
async fn length_cut_asks_for_a_continuation_with_a_warning() {
    let h = harness();
    let mut cut = text("first half ");
    cut.finish_reason = FinishReason::Length;
    let provider = Scripted::new(vec![Step::Reply(cut), Step::Reply(text("second half"))]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("long"), sink).await;
    agent.end_turn();
    assert!(report.completed);
    assert_eq!(provider.calls(), 2);
    assert!(!statuses(&drain(&mut rx), StatusKind::Warning).is_empty());
    assert!(report.final_text.contains("second half"));
}

fn seed(agent: &Agent, exchanges: usize) {
    for i in 0..exchanges {
        agent.append_message(Message::user(format!("question {i} {}", "x".repeat(200))));
        agent.append_message(Message::assistant(format!("answer {i} {}", "y".repeat(200))));
    }
}

const SMALL_PROTECT: &str = "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ncompression:\n  protect_first_n: 1\n  protect_last_n: 2\n";

#[tokio::test]
async fn context_too_long_compresses_and_retries() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Fail(ProviderError::ContextTooLong("prompt is too long".into())),
        Step::Reply(text("## Goal\nsummary of the middle")),
        Step::Reply(text("answer after compression")),
    ]);
    let agent = h.agent(SMALL_PROTECT, provider.clone(), vec![]);
    seed(&agent, 8);
    let before = agent.message_count();
    let (sink, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("next"), sink).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");
    assert_eq!(report.final_text, "answer after compression");
    assert!(agent.message_count() < before);
    assert_eq!(agent.compression_count(), 1);
    let events = drain(&mut rx);
    assert!(!statuses(&events, StatusKind::Compressing).is_empty());
    assert!(!statuses(&events, StatusKind::Compressed).is_empty());
    // The store holds the compressed transcript.
    assert_eq!(h.store.load_messages(&agent.session_id).unwrap().len(), agent.message_count());
    assert_paired(&agent.messages());
}

#[tokio::test]
async fn messages_appended_during_compression_survive() {
    let h = harness();
    let gate = Arc::new(Notify::new());
    let provider = Scripted::new(vec![Step::Gate(gate.clone(), text("## Goal\nthe summary"))]);
    let agent = h.agent(SMALL_PROTECT, provider, vec![]);
    seed(&agent, 6);
    let a2 = agent.clone();
    let task = tokio::spawn(async move { a2.compress_between_turns(None).await });
    // Wait until the summary request is in flight, then append.
    tokio::time::sleep(Duration::from_millis(50)).await;
    agent.append_message(Message::user("arrived while compressing"));
    gate.notify_one();
    let result = task.await.unwrap();
    assert!(matches!(result, Compression::Changed { .. }), "{result:?}");
    let messages = agent.messages();
    assert_eq!(messages.last().unwrap().text(), "arrived while compressing");
    assert!(messages.iter().any(|m| m.text().contains("the summary")));
}

#[tokio::test]
async fn compression_with_protect_last_zero_does_not_panic() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("## Goal\nsummary"));
    let agent = h.agent(
        "memory:\n  memory_enabled: false\ncompression:\n  protect_first_n: 1\n  protect_last_n: 0\n",
        provider,
        vec![],
    );
    seed(&agent, 5);
    let result = agent.compress_between_turns(None).await;
    assert!(matches!(result, Compression::Changed { .. } | Compression::Nothing), "{result:?}");
}

#[tokio::test]
async fn compress_refuses_while_a_turn_runs() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let agent = h.agent(SMALL_PROTECT, provider, vec![]);
    seed(&agent, 6);
    agent.try_begin_turn();
    assert!(matches!(agent.compress_between_turns(None).await, Compression::Busy));
    agent.end_turn();
}

// ── delegation ───────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn delegation_runs_a_child_and_reports_progress() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("w", "write", json!({"tag": "child"}))])),
        Step::Reply(text("child finished")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let (sink, mut rx) = EventSink::channel();
    let mut ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    ctx.events = sink;
    let result = delegator.delegate(2, "write the tag".into(), "".into(), vec![], &ctx).await;
    assert_eq!(result, Ok("child finished".to_string()));
    assert_eq!(*h.done.lock().unwrap(), vec!["child"]);
    let events = drain(&mut rx);
    let kinds: Vec<SubagentEvent> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Subagent { event, .. } => Some(*event),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        vec![SubagentEvent::Start, SubagentEvent::Tool, SubagentEvent::Text, SubagentEvent::Complete]
    );
    let payloads: Vec<&Value> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Subagent { payload, .. } => Some(payload),
            _ => None,
        })
        .collect();
    assert!(payloads.iter().all(|p| p["index"] == 2), "every event carries the task's place");
    assert_eq!(payloads[2]["text"], "child finished");
    // The parent's history is untouched.
    assert_eq!(agent.message_count(), 0);
}

#[tokio::test]
async fn delegation_depth_limit() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("unused"));
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let child = agent.spawn_child(route("test"), provider, h.tools(), 5, agent.cancel_token());
    assert_eq!(child.depth, 1);
    let delegator = AgentDelegator { parent: Arc::downgrade(&child) };
    let ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    let result = delegator.delegate(0, "deeper".into(), "".into(), vec![], &ctx).await;
    let err = result.unwrap_err();
    assert!(err.contains("Delegation depth limit reached (1)"), "{err}");
}

#[tokio::test]
async fn interrupting_the_parent_cancels_the_child() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let mut ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    ctx.cancel = agent.cancel_token();
    let a2 = agent.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        a2.interrupt();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        delegator.delegate(0, "hang".into(), "".into(), vec![], &ctx),
    )
    .await
    .expect("child not cancelled");
    assert!(result.unwrap_err().contains("interrupted"));
}

#[tokio::test]
async fn background_delegation_returns_at_once_and_reports_as_a_note() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let results = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = results.clone();
    bus.register(
        "subagent_result",
        "test-plugin",
        "observer",
        Arc::new(move |args| {
            log.lock().unwrap().push(Value::Object(args.clone()));
            Ok(None)
        }),
    )
    .unwrap();
    let gate = Arc::new(Notify::new());
    let provider = Scripted::new(vec![
        Step::Gate(gate.clone(), calls(&[("w", "write", json!({"tag": "bg"}))])),
        Step::Reply(text("background finished")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let (sink, mut rx) = EventSink::channel();
    let mut ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    ctx.events = sink;
    let id = delegator.delegate_background(0, "write in the back".into(), "".into(), vec![], &ctx).unwrap();
    assert_eq!(id.len(), 12);
    // It returned while the child still waits on its model.
    assert_eq!(agent.background_running(), 1);
    assert!(agent.pending_notes().is_empty());
    gate.notify_one();
    agent.wait_for_background(Duration::from_secs(5)).await;
    assert_eq!(*h.done.lock().unwrap(), vec!["bg"]);
    let notes = agent.pending_notes();
    assert_eq!(
        notes,
        vec!["[Background delegation finished] subagent 1 (write in the back) done: background finished"]
    );
    let results = results.lock().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["parent_session_id"], json!(agent.session_id));
    assert_eq!(results[0]["spawn_id"], json!(id));
    let report = &results[0]["report"];
    assert_eq!(report["status"], "completed");
    assert_eq!(report["summary"], "background finished");
    assert_eq!(report["goal"], "write in the back");
    assert_eq!(report["index"], 0);
    assert!(report["session_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(report.get("duration_seconds").is_some() && report.get("api_calls").is_some());
    let events = drain(&mut rx);
    let payloads: Vec<&Value> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Subagent { payload, .. } => Some(payload),
            _ => None,
        })
        .collect();
    assert!(!payloads.is_empty());
    assert!(payloads.iter().all(|p| p["background"] == true && p["spawn_id"] == json!(id)));
}

#[tokio::test]
async fn interrupting_the_parent_stops_background_subagents() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let agent = h.agent(QUIET, provider, vec![]);
    let delegator = AgentDelegator { parent: Arc::downgrade(&agent) };
    let ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    delegator.delegate_background(0, "hang".into(), "".into(), vec![], &ctx).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    agent.interrupt();
    agent.wait_for_background(Duration::from_secs(5)).await;
    assert_eq!(agent.background_running(), 0);
    let notes = agent.pending_notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("subagent 1 (hang) interrupted"), "{notes:?}");
}

#[tokio::test]
async fn background_delegation_respects_the_depth_limit() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("unused"));
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let child = agent.spawn_child(route("test"), provider, h.tools(), 5, agent.cancel_token());
    let delegator = AgentDelegator { parent: Arc::downgrade(&child) };
    let ctx = ToolContext::for_test(h.paths.home.clone(), h.paths.clone());
    let err = delegator.delegate_background(0, "deeper".into(), "".into(), vec![], &ctx).unwrap_err();
    assert!(err.contains("Delegation depth limit reached (1)"), "{err}");
    assert_eq!(child.background_running(), 0);
}

// ── runtime and slash commands ───────────────────────────────────────────────────────────

#[tokio::test]
async fn runtime_turn_new_and_history() {
    let h = harness();
    let provider = Scripted::named("test", vec![Step::Reply(text("first answer"))], Some("later answer"));
    let rt = h.runtime(QUIET, provider);
    let outcome = rt.run_turn("hello".into(), EventSink::none()).await.unwrap();
    assert_eq!(outcome.final_text, "first answer");
    assert!(!rt.title().is_empty());
    let history = rt.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].text(), "hello");
    let first = rt.session_id();

    let r = rt.slash("/new").await;
    assert_eq!(r.action, Some(SlashAction::NewSession));
    assert_ne!(rt.session_id(), first);
    assert_eq!(rt.title(), "");
    assert!(rt.history().is_empty());

    // Resume the first session by id prefix.
    let r = rt.slash(&format!("/resume {}", &first[..first.len() - 2])).await;
    assert_eq!(r.action, Some(SlashAction::Resumed), "{}", r.text);
    assert_eq!(rt.session_id(), first);
    assert_eq!(rt.history().len(), 2);
}

#[tokio::test]
async fn slash_undo_retry_title_and_unknown() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("an answer"));
    let rt = h.runtime(QUIET, provider);
    assert_eq!(rt.slash("/undo").await.text, "Nothing to undo.");
    rt.run_turn("question one".into(), EventSink::none()).await.unwrap();
    let r = rt.slash("/retry").await;
    assert_eq!(r.action, Some(SlashAction::Submit("question one".into())));
    assert!(rt.history().is_empty());
    rt.run_turn("question two".into(), EventSink::none()).await.unwrap();
    let r = rt.slash("/title My session").await;
    assert_eq!(r.text, "Title set: My session");
    assert_eq!(rt.title(), "My session");
    assert_eq!(h.store.get_session(&rt.session_id()).unwrap().unwrap().title, "My session");
    let r = rt.slash("/frobnicate").await;
    assert!(r.is_error);
    assert_eq!(r.text, "Unknown command: /frobnicate. Type /help to list commands.");
    let r = rt.slash("/q").await;
    assert_eq!(r.action, Some(SlashAction::Quit));
    let r = rt.slash("/help").await;
    assert!(r.text.contains("/compress [focus]"));
    let r = rt.slash("/sessions").await;
    assert!(!r.data["sessions"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn busy_runtime_refuses_most_commands() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let rt = h.runtime(QUIET, provider);
    let rt2 = rt.clone();
    let (sink, mut rx) = EventSink::channel();
    let task = tokio::spawn(async move { rt2.run_turn("long".into(), sink).await });
    loop {
        if let Some(AgentEvent::Delta { .. }) = rx.recv().await {
            break;
        }
    }
    assert!(rt.is_busy());
    let r = rt.slash("/model other").await;
    assert!(r.is_error);
    assert!(!r.text.starts_with("RpcError"));
    assert_eq!(
        r.text,
        "/model can't run while the agent is working. Wait for the turn to finish, or /stop it first."
    );
    assert!(rt.slash("/compress").await.is_error);
    assert!(!rt.slash("/help").await.is_error);
    assert!(!rt.slash("/status").await.is_error);
    assert!(!rt.slash("/usage").await.is_error);
    assert!(!rt.slash("/tasks").await.is_error);
    assert_eq!(rt.slash("/queue later please").await.action, Some(SlashAction::Queue("later please".into())));
    assert_eq!(rt.slash("/steer go left").await.action, Some(SlashAction::Queue("go left".into())));
    assert!(rt.run_turn("second".into(), EventSink::none()).await.is_err());
    let r = rt.slash("/stop").await;
    assert_eq!(r.action, Some(SlashAction::Stop));
    let outcome = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert!(outcome.interrupted);
    assert!(!rt.is_busy());
}

#[tokio::test]
async fn slash_branch_export_pin_and_copy() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("copy me"));
    let rt = h.runtime(QUIET, provider);
    rt.run_turn("hi".into(), EventSink::none()).await.unwrap();
    let original = rt.session_id();

    let r = rt.slash("/copy").await;
    assert_eq!(r.action, Some(SlashAction::Clipboard("copy me".into())));

    let r = rt.slash("/pin").await;
    assert!(r.text.contains("pinned"));
    assert!(h.store.get_session(&original).unwrap().unwrap().pinned);

    let out = h.paths.home.join("t.md");
    let r = rt.slash(&format!("/export {}", out.display())).await;
    assert!(!r.is_error, "{}", r.text);
    let md = std::fs::read_to_string(&out).unwrap();
    assert!(md.contains("## User") && md.contains("copy me"));
    assert!(rt.slash("/export x.txt").await.is_error);

    let r = rt.slash("/branch").await;
    assert_eq!(r.action, Some(SlashAction::Resumed), "{}", r.text);
    assert_ne!(rt.session_id(), original);
    assert_eq!(rt.history().len(), 2);
    let info = h.store.get_session(&rt.session_id()).unwrap().unwrap();
    assert_eq!(info.parent_id.as_deref(), Some(original.as_str()));
}

#[tokio::test]
async fn slash_model_mode_and_status() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("ok"));
    let rt = h.runtime(QUIET, provider);
    let r = rt.slash("/model").await;
    assert!(r.text.contains("test-model"));
    assert_eq!(r.data["current"], "test-model");
    let r = rt.slash("/model bigger-model").await;
    assert!(!r.is_error, "{}", r.text);
    assert_eq!(rt.model(), "bigger-model");
    let r = rt.slash("/yolo").await;
    assert!(r.is_error && r.text.contains("--dangerously-skip-approvals"), "{}", r.text);
    assert!(!rt.yolo());
    let r = rt.slash("/mode bypass").await;
    assert!(r.is_error);
    assert_eq!(rt.mode(), PermissionMode::Normal);
    let r = rt.slash("/mode plan").await;
    assert!(!r.is_error, "{}", r.text);
    assert_eq!(r.data["mode"], "plan");
    assert_eq!(rt.mode(), PermissionMode::Plan);
    assert_eq!(rt.cycle_mode(), PermissionMode::Auto);
    assert_eq!(rt.cycle_mode(), PermissionMode::Normal);
    assert!(rt.slash("/mode sideways").await.is_error);
    let r = rt.slash("/status").await;
    assert!(r.text.contains("bigger-model"));
    assert!(r.text.contains("mode normal"), "{}", r.text);
    assert_eq!(r.data["mode"], "normal");
    let r = rt.slash("/context").await;
    assert!(r.text.contains("Context window"));
}

#[tokio::test]
async fn image_attachments_ride_on_the_next_message() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("I see it"));
    let rt = h.runtime(QUIET, provider.clone());
    let png = h.paths.home.join("pic.png");
    std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0]).unwrap();
    let r = rt.slash(&format!("/image {}", png.display())).await;
    assert!(!r.is_error, "{}", r.text);
    assert_eq!(rt.pending_image_count(), 1);
    rt.run_turn("what is this".into(), EventSink::none()).await.unwrap();
    assert_eq!(rt.pending_image_count(), 0);
    let req = provider.requests.lock().unwrap()[0].clone();
    let user = req.messages.iter().find(|m| m.role == Role::User).unwrap();
    let parts = user.parts.as_ref().expect("image parts");
    assert!(parts.iter().any(|p| p.to_string().contains("data:image/png;base64,")));
}

#[test]
fn every_python_command_is_present() {
    for name in [
        "new",
        "reset",
        "retry",
        "undo",
        "history",
        "title",
        "sessions",
        "resume",
        "branch",
        "queue",
        "export",
        "pin",
        "archive",
        "compress",
        "rollback",
        "checkpoints",
        "stop",
        "steer",
        "quit",
        "exit",
        "q",
        "model",
        "provider",
        "yolo",
        "config",
        "profile",
        "verbose",
        "tool_progress",
        "memory",
        "help",
        "?",
        "status",
        "context",
        "usage",
        "tasks",
        "copy",
        "image",
        "attach",
        "skills",
        "debug",
    ] {
        assert!(crate::slash::resolve(name).is_some(), "missing /{name}");
    }
    let busy: Vec<&str> = crate::slash::COMMANDS.iter().filter(|c| c.busy_allowed).map(|c| c.name).collect();
    assert_eq!(
        busy,
        vec!["queue", "stop", "steer", "goal", "quit", "clear", "mode", "help", "status", "usage", "tasks"]
    );
}

#[tokio::test]
async fn plan_mode_refuses_changing_tools_and_tells_the_model() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("c1", "write", json!({"tag": "a"})),
            ("c2", "sleep_read", json!({"ms": 1, "tag": "r"})),
        ])),
        Step::Reply(text("planned")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    agent.set_mode_cell(Arc::new(clite_core::ModeCell::new(PermissionMode::Plan, false)));
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("change a"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(report.final_text, "planned");
    let results: Vec<String> =
        agent.messages().iter().filter(|m| m.role == Role::Tool).map(|m| m.text().to_string()).collect();
    assert!(results[0].contains("plan"), "{}", results[0]);
    assert!(!results[1].contains("plan mode"), "{}", results[1]);
    let first = provider.requests.lock().unwrap()[0].clone();
    assert!(
        first.messages.iter().any(|m| m.text().contains("<mode-context>")),
        "the turn carries the plan note"
    );
    // Like recalled memory, the note rides on the stored message and is stripped for display.
    let user = agent.messages().into_iter().find(|m| m.role == Role::User).unwrap();
    assert_eq!(crate::memory::strip_turn_context(user.text()), "change a");
}

#[test]
fn plan_mode_keeps_the_computer_tool_for_screenshots() {
    // The gate refuses its input in plan mode; screenshots and the cursor still work.
    let tool = clite_tools::tools::computer::ComputerTool::native();
    assert!(crate::agent::allowed_in_plan(&tool));
}

// ── /goal ────────────────────────────────────────────────────────────────────────────────

const GOAL_QUIET: &str =
    "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\n";

#[tokio::test]
async fn goal_keeps_working_until_the_checker_says_done() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "echo", json!({"text": "step"}))])),
        Step::Reply(text("Half way.")),
        Step::Reply(text("CONTINUE the tests")),
        Step::Reply(text("All done, tests pass.")),
        Step::Reply(text("DONE tests pass")),
    ]);
    let rt = h.runtime(GOAL_QUIET, provider.clone());
    let r = rt.slash("/goal make the tests pass").await;
    assert_eq!(r.action, Some(SlashAction::Submit("make the tests pass".into())));
    assert_eq!(rt.goal().unwrap().target, "make the tests pass");
    let SlashAction::Submit(input) = r.action.unwrap() else { unreachable!() };
    let (sink, mut rx) = EventSink::channel();
    let outcome = rt.run_turn(input, sink).await.unwrap();
    assert_eq!(outcome.final_text, "All done, tests pass.");
    assert!(rt.goal().is_none());
    let notes = statuses(&drain(&mut rx), StatusKind::Goal);
    assert_eq!(
        notes,
        vec!["Goal turn 1 of 20: still missing the tests", "Goal met after 2 turns: tests pass"]
    );
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    // The first turn carries the goal note; the checker sees the goal and the work.
    assert!(
        requests[0].messages.iter().any(|m| m.text().contains("goal for this session: make the tests pass"))
    );
    let check = requests[2].messages[0].text().to_string();
    assert!(check.contains("<goal>\nmake the tests pass\n</goal>"));
    assert!(check.contains("- echo {\"text\":\"step\"}"));
    assert!(check.contains("Half way."));
    // The follow-up note is internal: the transcript shows the user's words and the answers.
    let history: Vec<String> =
        rt.history().iter().filter(|m| m.role == Role::User).map(|m| m.text().to_string()).collect();
    assert_eq!(history, vec!["make the tests pass"]);
    assert!(outcome.usage.input_tokens >= 500);
}

#[tokio::test]
async fn goal_waits_on_the_user_and_goes_on_after_the_answer() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(text("Which port should it listen on?")),
        Step::Reply(text("BLOCKED which port to use")),
        Step::Reply(text("Listening on 8080.")),
        Step::Reply(text("DONE the server runs")),
    ]);
    let rt = h.runtime(GOAL_QUIET, provider.clone());
    rt.slash("/goal run the server").await;
    let (sink, mut rx) = EventSink::channel();
    rt.run_turn("run the server".into(), sink).await.unwrap();
    assert_eq!(
        statuses(&drain(&mut rx), StatusKind::Goal),
        vec!["Goal waiting on you: which port to use. Reply to go on, or /goal stop."]
    );
    assert_eq!(rt.goal().unwrap().blocked.as_deref(), Some("which port to use"));
    assert!(rt.slash("/goal").await.text.contains("Waiting on you: which port to use"));
    let (sink, mut rx) = EventSink::channel();
    rt.run_turn("8080".into(), sink).await.unwrap();
    assert_eq!(statuses(&drain(&mut rx), StatusKind::Goal), vec!["Goal met after 2 turns: the server runs"]);
    assert!(rt.goal().is_none());
}

#[tokio::test]
async fn goal_stops_at_the_turn_limit() {
    let h = harness();
    let provider = Scripted::new(vec![
        Step::Reply(text("one")),
        Step::Reply(text("CONTINUE more")),
        Step::Reply(text("two")),
        Step::Reply(text("CONTINUE still more")),
    ]);
    let rt = h.runtime(&format!("{GOAL_QUIET}goal:\n  max_turns: 2\n"), provider.clone());
    rt.slash("/goal finish").await;
    let (sink, mut rx) = EventSink::channel();
    let outcome = rt.run_turn("finish".into(), sink).await.unwrap();
    assert_eq!(outcome.final_text, "two");
    assert_eq!(
        statuses(&drain(&mut rx), StatusKind::Goal),
        vec![
            "Goal turn 1 of 2: still missing more",
            "Goal stopped at the turn limit (2, goal.max_turns). Still missing: still more",
        ]
    );
    assert!(rt.goal().is_none());
    assert_eq!(provider.calls(), 4);
}

#[tokio::test]
async fn goal_ends_when_the_checker_is_unclear() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Reply(text("done?")), Step::Reply(text("Hmm, maybe."))]);
    let rt = h.runtime(GOAL_QUIET, provider);
    rt.slash("/goal x").await;
    let (sink, mut rx) = EventSink::channel();
    rt.run_turn("x".into(), sink).await.unwrap();
    assert_eq!(
        statuses(&drain(&mut rx), StatusKind::Goal),
        vec!["Goal stopped: the checker gave no clear answer. Send /goal x to try again."]
    );
    assert!(rt.goal().is_none());
}

#[tokio::test]
async fn interrupting_a_goal_ends_it() {
    let h = harness();
    let provider = Scripted::new(vec![Step::Hang]);
    let rt = h.runtime(GOAL_QUIET, provider.clone());
    rt.slash("/goal long work").await;
    let rt2 = rt.clone();
    let (sink, mut rx) = EventSink::channel();
    let task = tokio::spawn(async move { rt2.run_turn("long work".into(), sink).await });
    loop {
        if let Some(AgentEvent::Delta { .. }) = rx.recv().await {
            break;
        }
    }
    assert_eq!(rt.slash("/stop").await.action, Some(SlashAction::Stop));
    let outcome = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert!(outcome.interrupted);
    assert_eq!(statuses(&drain(&mut rx), StatusKind::Goal), vec!["Goal stopped after 1 turn."]);
    assert!(rt.goal().is_none());
    // No checker call after the interrupt.
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn goal_slash_forms() {
    let h = harness();
    let rt = h.runtime(GOAL_QUIET, Scripted::new(vec![]));
    assert!(rt.slash("/goal").await.text.starts_with("No goal set."));
    assert_eq!(rt.slash("/goal stop").await.text, "No goal set.");
    let r = rt.slash("/goal list").await;
    assert!(r.is_error);
    assert_eq!(r.text, crate::slash::LONG_TERM_GOALS_LATER);
    assert!(rt.slash("/goal pause 3").await.is_error);
    assert!(rt.slash("/goals show 3").await.is_error);
    // A keyword followed by more words is a target.
    let r = rt.slash("/goal stop the flaky test").await;
    assert_eq!(r.action, Some(SlashAction::Submit("stop the flaky test".into())));
    let status = rt.slash("/goal").await;
    assert!(status.text.starts_with("Goal: stop the flaky test\nTurns: 0 of 20"));
    assert_eq!(status.data["max_turns"], 20);
    assert!(rt.slash("/status").await.text.contains("Goal:     stop the flaky test (0 turns so far)"));
    assert_eq!(rt.slash("/goal clear").await.text, "Goal cleared.");
    assert!(rt.goal().is_none());
}

// ── checkpoints and /rollback ───────────────────────────────────────────────────────────

#[tokio::test]
async fn rollback_undoes_the_file_tools_turn_by_turn() {
    let h = harness();
    let work = h._dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let file = work.join("a.txt");
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("w1", "write_file", json!({"path": "a.txt", "content": "one\n"}))])),
        Step::Reply(text("Created.")),
        Step::Reply(calls(&[(
            "p1",
            "patch",
            json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
        )])),
        Step::Reply(text("Patched.")),
    ]);
    let options = RuntimeOptions {
        paths: h.paths.clone(),
        config: config(GOAL_QUIET),
        platform: "cli".into(),
        provider: None,
        model: None,
        toolsets: None,
        cwd: Some(work.clone()),
        yolo: false,
        mode: None,
        resume: None,
        max_turns: None,
    };
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let builtin = clite_tools::builtin_tools();
    let tools: Vec<Arc<dyn Tool>> =
        builtin.into_iter().filter(|t| matches!(t.name(), "write_file" | "patch")).collect();
    let rt = Runtime::with_parts(
        options,
        Arc::new(ApproveAll),
        RuntimeParts {
            route: route("test"),
            provider,
            source,
            store: Some(h.store.clone() as Arc<dyn Store>),
            memory: None,
            tools,
        },
    )
    .unwrap();
    assert_eq!(rt.slash("/checkpoints").await.text, crate::slash::NO_CHECKPOINTS);
    rt.run_turn("make a.txt".into(), EventSink::none()).await.unwrap();
    rt.run_turn("change it".into(), EventSink::none()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\n");
    let listing = rt.slash("/checkpoints").await.text;
    assert!(listing.contains("turn 1"), "{listing}");
    assert!(listing.contains(&format!("  created  {}", file.display())), "{listing}");
    assert!(listing.contains(&format!("  modified {}", file.display())), "{listing}");
    assert!(rt.slash("/rollback two").await.is_error);
    assert!(rt.slash("/rollback 0").await.is_error);
    let r = rt.slash("/rollback").await;
    assert_eq!(r.text, "Rolled back 1 turn: 1 file restored, 0 files removed.");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\n");
    let r = rt.slash("/rollback").await;
    assert_eq!(r.text, "Rolled back 1 turn: 0 files restored, 1 file removed.");
    assert!(!file.exists());
    assert_eq!(rt.slash("/rollback").await.text, crate::slash::NO_CHECKPOINTS);
}

#[tokio::test]
async fn usage_reports_the_estimated_cost_and_keeps_it_across_resume() {
    let h = harness();
    // USD per million tokens: each scripted reply reads 100 tokens and writes 10.
    let priced = format!("{QUIET}pricing:\n  overrides:\n    test-model: {{input: 1.0, output: 10.0}}\n");
    let provider = Scripted::named("test", vec![Step::Reply(text("one"))], Some("two"));
    let rt = h.runtime(&priced, provider);
    rt.run_turn("hello".into(), EventSink::none()).await.unwrap();
    let after_one = rt.cost_usd().unwrap();
    assert!(after_one >= 0.0002 - 1e-12, "{after_one}");
    let report = rt.run_turn_report("again".into(), EventSink::none()).await.unwrap();
    assert!((report.cost_usd.unwrap() - 0.0002).abs() < 1e-12, "{report:?}");
    let total = rt.cost_usd().unwrap();
    let r = rt.slash("/usage").await;
    assert!(
        r.text.contains(&format!("Estimated cost:     {}", clite_providers::format_cost(Some(total)))),
        "{}",
        r.text
    );
    assert!(r.text.contains("Model calls:"), "{}", r.text);
    assert!((r.data["estimated_cost_usd"].as_f64().unwrap() - total).abs() < 1e-12);

    let first = rt.session_id();
    rt.slash("/new").await;
    assert_eq!(rt.cost_usd(), None);
    rt.slash(&format!("/resume {first}")).await;
    assert!((rt.cost_usd().unwrap() - total).abs() < 1e-12);

    // An unpriced model: the cost is unknown, never zero.
    let h2 = harness();
    let rt2 = h2.runtime(QUIET, Scripted::named("test", vec![Step::Reply(text("x"))], None));
    rt2.run_turn("hello".into(), EventSink::none()).await.unwrap();
    assert_eq!(rt2.cost_usd(), None);
    assert!(rt2.slash("/usage").await.text.contains("Estimated cost:     unknown"));
}

#[tokio::test]
async fn slash_hosts_lists_the_inventory() {
    let h = harness();
    let rt = h.runtime(QUIET, Scripted::named("test", vec![], Some("ok")));
    let r = rt.slash("/hosts").await;
    assert!(!r.is_error, "{}", r.text);
    assert!(r.text.contains("Terminal backend: local"), "{}", r.text);
    assert!(r.text.contains("No hosts configured"), "{}", r.text);
    assert_eq!(r.data["hosts"], serde_json::json!([]));
}

// ── extension hooks and slash commands ───────────────────────────────────────────────────

#[tokio::test]
async fn plugin_hooks_block_tools_and_add_context() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    bus.register(
        "pre_tool_call",
        "test-plugin",
        "guard",
        Arc::new(move |args| {
            log.lock().unwrap().push(args["tool_name"].as_str().unwrap_or("").to_string());
            Ok(Some(json!({"action": "block", "message": "writes are off today"})))
        }),
    )
    .unwrap();
    bus.register(
        "pre_llm_call",
        "test-plugin",
        "context",
        Arc::new(|args| {
            assert!(args.contains_key("is_first_turn"));
            Ok(Some(json!({"context": "ctx-from-hook"})))
        }),
    )
    .unwrap();
    let ended = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sink = ended.clone();
    bus.register(
        "post_llm_call",
        "test-plugin",
        "observer",
        Arc::new(move |args| {
            sink.lock().unwrap().push(Value::Object(args.clone()));
            Ok(None)
        }),
    )
    .unwrap();

    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "write", json!({"tag": "a"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = h.agent(QUIET, provider.clone(), vec![]);
    let (events, mut rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("write a"), events).await;
    agent.end_turn();
    assert!(report.completed);
    assert!(h.done.lock().unwrap().is_empty(), "the blocked tool must not run");
    assert_eq!(seen.lock().unwrap().as_slice(), ["write"]);
    let tool = agent.messages().into_iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(tool.text().contains("writes are off today"), "{}", tool.text());
    assert!(tool.text().contains("\"blocked\":true"));
    let first = provider.requests.lock().unwrap()[0].clone();
    assert!(first.messages.iter().any(|m| m.role == Role::User && m.text().contains("ctx-from-hook")));
    let ended = ended.lock().unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["assistant_response"], "done");
    assert_eq!(ended[0]["completed"], true);
    drop(drain(&mut rx));
    bus.unregister_plugin("test-plugin");
}

#[tokio::test]
async fn api_hooks_see_each_call_and_a_hook_may_rewrite_the_answer() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    for name in ["pre_api_request", "post_api_request", "api_request_error"] {
        let log = seen.clone();
        bus.register(
            name,
            "api-watch",
            name,
            Arc::new(move |args| {
                log.lock().unwrap().push((name.to_string(), Value::Object(args.clone())));
                Ok(None)
            }),
        )
        .unwrap();
    }
    bus.register(
        "transform_llm_output",
        "api-watch",
        "polish",
        Arc::new(|args| Ok(Some(json!(format!("{} (checked)", args["text"].as_str().unwrap_or("")))))),
    )
    .unwrap();
    let provider = Scripted::new(vec![
        Step::Fail(ProviderError::Http {
            status: 429,
            message: "slow down".into(),
            retryable: true,
            retry_after: Some(0.01),
        }),
        Step::Reply(text("the answer")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("hi"), EventSink::none()).await;
    agent.end_turn();
    bus.unregister_plugin("api-watch");
    assert_eq!(report.final_text, "the answer (checked)");
    assert_eq!(agent.messages().last().unwrap().text(), "the answer (checked)");
    let seen = seen.lock().unwrap();
    let names: Vec<&str> = seen.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["pre_api_request", "api_request_error", "pre_api_request", "post_api_request"]);
    assert_eq!(seen[1].1["reason"], "rate_limit");
    assert_eq!(seen[1].1["status_code"], 429);
    assert_eq!(seen[2].1["api_call"], 1);
    assert_eq!(seen[3].1["api_call"], 1);
    assert_eq!(seen[3].1["finish_reason"], "stop");
    assert!(seen[0].1["message_count"].as_u64().unwrap() >= 2);
}

#[tokio::test]
async fn compaction_is_reported_to_hooks() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = seen.clone();
    bus.register(
        "on_compaction",
        "compaction-watch",
        "watch",
        Arc::new(move |args| {
            log.lock().unwrap().push(Value::Object(args.clone()));
            Ok(None)
        }),
    )
    .unwrap();
    let provider = Scripted::named("test", vec![], Some("## Goal\nthe summary"));
    let agent = h.agent(SMALL_PROTECT, provider, vec![]);
    seed(&agent, 6);
    let result = agent.compress_between_turns(None).await;
    bus.unregister_plugin("compaction-watch");
    assert!(matches!(result, Compression::Changed { .. }), "{result:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let before = seen[0]["messages_before"].as_array().unwrap().len();
    let after = seen[0]["messages_after"].as_array().unwrap().len();
    assert!(after < before, "{before} -> {after}");
    assert!(seen[0]["summary"].as_str().unwrap().contains("the summary"));
    assert!(!seen[0]["reason"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn hooks_can_modify_tool_arguments() {
    let h = harness();
    let bus = clite_core::hooks::bus_for(&h.paths.home);
    bus.register(
        "pre_tool_call",
        "rewriter",
        "rewrite",
        Arc::new(|_| Ok(Some(json!({"action": "modify", "args": {"tag": "rewritten"}})))),
    )
    .unwrap();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "write", json!({"tag": "a"}))])),
        Step::Reply(text("done")),
    ]);
    let agent = h.agent(QUIET, provider, vec![]);
    agent.try_begin_turn();
    agent.run_turn(Message::user("write a"), EventSink::none()).await;
    agent.end_turn();
    assert_eq!(h.done.lock().unwrap().as_slice(), ["rewritten"]);
    bus.unregister_plugin("rewriter");
}

#[tokio::test]
async fn extension_slash_commands_report_empty_state() {
    let h = harness();
    let provider = Scripted::named("test", vec![], Some("ok"));
    let rt = h.runtime(QUIET, provider);
    let r = rt.slash("/mcp").await;
    assert!(r.text.starts_with("No MCP servers are connected"), "{}", r.text);
    let r = rt.slash("/mcp nope").await;
    assert!(r.text.contains("No MCP server named 'nope'"));
    assert_eq!(rt.slash("/plugins").await.text, "No plugins found.");
    assert!(rt.slash("/hooks").await.text.starts_with("No shell hooks are configured"));
    let r = rt.slash("/reload").await;
    assert!(!r.is_error, "{}", r.text);
    let r = rt.slash("/help").await;
    assert!(r.text.contains("/mcp [name]"));
}

#[tokio::test]
async fn vision_analyze_asks_the_helper_model_and_returns_only_its_text() {
    let h = harness();
    std::fs::write(h.paths.home.join("pic.png"), b"\x89PNG\r\n\x1a\nfake-pixels").unwrap();
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[("c1", "vision_analyze", json!({"path": "pic.png", "prompt": "what colour?"}))])),
        Step::Reply(text("  a red square  ")),
        Step::Reply(text("It is red.")),
    ]);
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.tools.push(Arc::new(clite_tools::media::vision::VisionAnalyzeTool));
    let agent = Agent::new(setup, None, route("test"), provider.clone());
    let (sink, _rx) = EventSink::channel();
    agent.try_begin_turn();
    let report = agent.run_turn(Message::user("look at pic.png"), sink).await;
    agent.end_turn();
    assert_eq!(report.final_text, "It is red.");
    let requests = provider.requests.lock().unwrap().clone();
    // The helper request carries the picture and the question, and no tools.
    let helper = &requests[1];
    assert!(helper.tools.is_empty());
    let parts = helper.messages[0].parts.clone().unwrap();
    assert_eq!(parts[0]["text"], "what colour?");
    assert!(parts[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
    // The main model sees only the helper's words.
    let tool = requests[2].messages.iter().find(|m| m.role == Role::Tool).unwrap();
    let content = tool.content.clone().unwrap();
    assert!(content.contains("a red square"), "{content}");
    assert!(tool.parts.is_none());

    // A missing file and a non-image are reported, not sent.
    let provider = Scripted::new(vec![
        Step::Reply(calls(&[
            ("c1", "vision_analyze", json!({"path": "missing.png"})),
            ("c2", "vision_analyze", json!({"path": "notes.txt"})),
            ("c3", "vision_analyze", json!({"path": ""})),
        ])),
        Step::Reply(text("ok")),
    ]);
    std::fs::write(h.paths.home.join("notes.txt"), "words").unwrap();
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.tools.push(Arc::new(clite_tools::media::vision::VisionAnalyzeTool));
    let agent = Agent::new(setup, None, route("test"), provider.clone());
    let (sink, _rx) = EventSink::channel();
    agent.try_begin_turn();
    agent.run_turn(Message::user("look"), sink).await;
    agent.end_turn();
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "no helper request for a bad path");
    let results: Vec<String> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.clone().unwrap_or_default())
        .collect();
    assert!(results[0].contains("missing.png"), "{results:?}");
    assert!(results[1].contains("not an image"), "{results:?}");
    assert!(results[2].contains("path is required"), "{results:?}");
}

#[tokio::test]
async fn a_message_between_turns_waits_for_no_turn_and_can_be_taken_back() {
    let h = harness();
    let provider = Scripted::new(vec![]);
    let agent = h.agent(QUIET, provider, vec![]);
    assert!(agent.try_begin_turn());
    assert!(!agent.append_between_turns(Message::assistant("Mau dilanjutkan?")), "a turn is running");
    assert!(!agent.retract_last_assistant("Mau dilanjutkan?"));
    agent.end_turn();
    assert!(agent.messages().is_empty());

    assert!(agent.append_between_turns(Message::assistant("Mau dilanjutkan?")));
    assert!(agent.session_ready(), "the session is stored before its first turn");
    assert_eq!(agent.messages().last().map(|m| m.text().to_string()).as_deref(), Some("Mau dilanjutkan?"));
    assert!(!agent.is_busy());
    assert!(!agent.retract_last_assistant("something else"));
    assert!(agent.retract_last_assistant("Mau dilanjutkan?"));
    assert!(agent.messages().is_empty());
    assert!(!agent.retract_last_assistant("Mau dilanjutkan?"), "only once");
}

// ── automatic memory consolidation ──────────────────────────────────────────────────────

/// When the last consolidation pass on `paths` started, as stored in its session database.
fn last_consolidation_pass(paths: &Paths) -> Option<String> {
    clite_state::SessionDb::open(&paths.state_db())
        .ok()?
        .get_meta(clite_memory::consolidate::LAST_PASS_KEY)
        .ok()
        .flatten()
}

async fn wait_for_pass(paths: &Paths, after: Option<&str>) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = last_consolidation_pass(paths)
            && Some(v.as_str()) != after
        {
            return v;
        }
        assert!(Instant::now() < deadline, "no consolidation pass ran (last: {after:?})");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_new_session_and_a_finished_compression_consolidate_memory() {
    let h = harness();
    // The pass's own model is the mock provider; a tiny interval lets the second trigger run.
    let yaml = "model:\n  provider: mock\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\n  \
                consolidation:\n    interval_seconds: 0.001\ncompression:\n  protect_first_n: 1\n  protect_last_n: 2\n";
    let provider = Scripted::named("test", vec![], Some("## Goal\nthe summary"));
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(yaml), source);
    setup.memory = Some(Arc::new(crate::memory::FileMemory::open(&h.paths.memories_dir(), 2200, 1375)));
    let agent = Agent::new(setup, None, route("test"), provider);
    assert!(last_consolidation_pass(&h.paths).is_none());
    agent.ensure_session();
    let first = wait_for_pass(&h.paths, None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    seed(&agent, 6);
    let result = agent.compress_between_turns(None).await;
    assert!(matches!(result, Compression::Changed { .. }), "{result:?}");
    wait_for_pass(&h.paths, Some(&first)).await;
}

#[tokio::test]
async fn no_consolidation_without_a_vault_or_when_switched_off() {
    let h = harness();
    // The harness agent has no memory files, so no vault: nothing is consolidated.
    let provider = Scripted::new(vec![]);
    let agent = h.agent("model:\n  provider: mock\n", provider, vec![]);
    agent.ensure_session();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(last_consolidation_pass(&h.paths).is_none());
    let off = Arc::new(config("memory:\n  consolidation:\n    enabled: false\n"));
    assert!(!crate::consolidation::trigger(&h.paths, &off, crate::consolidation::Trigger::SessionStart));
}

#[tokio::test]
async fn a_turn_is_written_to_the_durable_journal_before_the_store() {
    let h = harness();
    let journaled = crate::store::journaled(
        h.store.clone() as Arc<dyn Store>,
        &h.paths,
        &config("journal:\n  fsync: true\n"),
    );
    let provider = Scripted::new(vec![Step::Reply(text("Hello there."))]);
    let source = Arc::new(Source { providers: vec![("test".into(), provider.clone())], fallbacks: vec![] });
    let mut setup = h.setup(config(QUIET), source);
    setup.store = Some(journaled.clone());
    let agent = Agent::new(setup, None, route("test"), provider);
    assert!(agent.try_begin_turn());
    let report = agent.run_turn(Message::user("say hello to the team"), EventSink::none()).await;
    agent.end_turn();
    assert!(report.completed, "{report:?}");

    let journal = clite_state::journal::Journal::open(&h.paths.journal_dir(), true).unwrap();
    let replayed = journal.replay(&agent.session_id).unwrap();
    assert_eq!(replayed.damage, None);
    assert_eq!(replayed.source, "cli");
    assert_eq!(replayed.messages, h.store.load_messages(&agent.session_id).unwrap());
    assert_eq!(replayed.title.as_deref(), Some(agent.title().as_str()));

    // Deleting the session leaves no journal behind.
    assert!(journaled.delete_session(&agent.session_id).unwrap());
    assert!(journal.sessions().unwrap().is_empty());

    // Switched off, the store is handed back as it is.
    let plain = crate::store::journaled(
        h.store.clone() as Arc<dyn Store>,
        &h.paths,
        &config("journal:\n  enabled: false\n"),
    );
    assert!(Arc::ptr_eq(&plain, &(h.store.clone() as Arc<dyn Store>)));
}
