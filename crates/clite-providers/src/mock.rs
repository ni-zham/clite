//! Offline provider: deterministic answers without a network or an API key (port of
//! `transports/mock.py`; the answers are the same text, word for word).
//!
//! It reacts to a few directives in the last user message:
//!
//! `!<tool> {json args}`      call that tool, then report its result
//! `!sleep <seconds>`         stream slowly (to try out interrupting)
//! `!error <status>`          fail with that HTTP status (to try out retry and fallback)
//! `!long <words>`            produce that many words
//! `!stream <words> [secs]`   stream that many words in paragraphs, over that many seconds
//! anything else              echo the message back
//!
//! It also plays a provider's prompt cache, keyed by the request itself (model, tools and the
//! leading messages), shared by every mock provider in the process.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use clite_core::{
    CancellationToken, ChatRequest, ChunkFn, FinishReason, NormalizedResponse, Provider, ProviderError,
    StreamChunk, ToolCall, Usage, async_trait,
};

use crate::errors::http_error;
use crate::wire::{chat_tools, internal_messages, py_dumps, py_repr, text_of};

static MEMORY_BLOCK: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)\s*<(memory|mode)-context>.*?</(memory|mode)-context>\s*").unwrap());
// One or more "[System note: ...]" paragraphs closing the message.
static SYSTEM_NOTES: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?:\s*\[System note: [^\]]*\])+\s*$").unwrap());
static DIRECTIVE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)^!(\w+)\s*(.*)$").unwrap());
static WORDS: Lazy<Regex> = Lazy::new(|| Regex::new(r"\S+\s*").unwrap());
/// How delegation frames a subagent's goal.
const TASK_HEADING: &str = "# Task\n\n";
/// How the autonomous loop frames a queued task, after the words it starts with.
const QUEUED_START: &str = "You are working autonomously";
const QUEUED_HEADING: &str = "\n\n## Task: ";
/// How fast `!stream` speaks when not told: about a model's pace, in words a second.
const STREAM_WORDS_PER_SECOND: f64 = 30.0;
/// Prefixes the simulated prompt cache holds, oldest dropped first.
const CACHED_PREFIXES: usize = 4096;
pub const DEFAULT_MODEL: &str = "mock-1";

/// `count` words in paragraphs of sixty, the way a long answer comes.
fn paragraphs(count: usize) -> String {
    let words: Vec<String> = (0..count).map(|n| format!("word{n}")).collect();
    words.chunks(60).map(|c| c.join(" ")).collect::<Vec<_>>().join("\n\n")
}

#[derive(Default)]
struct PromptCache {
    seq: u64,
    by_key: HashMap<String, u64>,
    by_age: BTreeMap<u64, String>,
}

impl PromptCache {
    fn touch(&mut self, key: &str) {
        self.seq += 1;
        if let Some(old) = self.by_key.insert(key.to_string(), self.seq) {
            self.by_age.remove(&old);
        }
        self.by_age.insert(self.seq, key.to_string());
        while self.by_key.len() > CACHED_PREFIXES {
            let Some((_, oldest)) = self.by_age.pop_first() else { break };
            self.by_key.remove(&oldest);
        }
    }
}

static CACHE: Lazy<Mutex<PromptCache>> = Lazy::new(|| Mutex::new(PromptCache::default()));

/// This request's prompt tokens, split into what the cache served and the rest. Outside a
/// session (empty `session_id`) the cache is neither read nor filled.
fn cache_usage(model: &str, session_id: &str, messages: &[Value], tools: &[Value]) -> Usage {
    let wire: Vec<String> = messages.iter().map(py_dumps).collect();
    let chars = |t: &String| t.chars().count() as u64;
    let total = wire.iter().map(chars).sum::<u64>() / 4;
    if session_id.is_empty() {
        return Usage { input_tokens: total, ..Default::default() };
    }
    let mut running = Sha256::new();
    running.update(format!("{model}\0{}", py_dumps(&Value::Array(tools.to_vec()))).as_bytes());
    let mut keys = Vec::with_capacity(wire.len());
    for text in &wire {
        running.update(b"\0");
        running.update(text.as_bytes());
        keys.push(format!("{:x}", running.clone().finalize()));
    }
    let shared = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let shared = keys
            .iter()
            .enumerate()
            .filter(|(_, k)| cache.by_key.contains_key(*k))
            .map(|(i, _)| i + 1)
            .max()
            .unwrap_or(0);
        for key in &keys {
            cache.touch(key);
        }
        shared
    };
    let cached = wire[..shared].iter().map(chars).sum::<u64>() / 4;
    Usage { input_tokens: total - cached, cache_read_tokens: cached, ..Default::default() }
}

/// The offline provider.
#[derive(Debug, Clone)]
pub struct MockProvider {
    name: String,
}

impl MockProvider {
    pub fn new(name: &str) -> Self {
        MockProvider { name: name.to_string() }
    }
}

impl Default for MockProvider {
    fn default() -> Self {
        MockProvider::new("mock")
    }
}

fn text_len(text: &str) -> u64 {
    text.chars().count() as u64 / 4 + 1
}

/// What the mock would do with the last message, before any waiting.
enum Plan {
    Speak { text: String, delay: f64 },
    Call { name: String, arguments: String },
    Fail(ProviderError),
}

fn plan(last: &Value, offered: &[String]) -> Plan {
    if last["role"] == "tool" {
        let name = last["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("tool");
        let result: String = text_of(&last["content"]).chars().take(500).collect();
        return Plan::Speak { text: format!("The {name} tool returned: {result}"), delay: 0.0 };
    }
    // Recalled memory and appended system notes are not what the user typed.
    let prompt = MEMORY_BLOCK.replace_all(&text_of(&last["content"]), "").into_owned();
    let mut prompt = SYSTEM_NOTES.replace_all(&prompt, "").trim().to_string();
    // A subagent's message is its goal under a "# Task" heading: the directive is the goal.
    if let Some(rest) = prompt.strip_prefix(TASK_HEADING) {
        prompt = rest.split("\n\n# Context").next().unwrap_or("").trim().to_string();
    } else if let Some((start, rest)) = prompt.split_once(QUEUED_HEADING)
        && start.starts_with(QUEUED_START)
    {
        // Its title, its prompt, then further sections.
        let task = rest.split_once('\n').map_or("", |(_, task)| task);
        prompt = task.split("\n\n## ").next().unwrap_or("").trim().to_string();
    }
    let Some(caps) = DIRECTIVE.captures(&prompt) else {
        return Plan::Speak { text: format!("You said: {prompt}"), delay: 0.0 };
    };
    let name = caps[1].to_string();
    let rest = caps[2].trim().to_string();
    match name.as_str() {
        "error" => {
            let status = if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                rest.parse().unwrap_or(500)
            } else {
                500
            };
            let body = json!({"error": {"message": format!("mock error {status}")}}).to_string();
            Plan::Fail(http_error(status, &body, None))
        }
        "sleep" => Plan::Speak {
            text: format!("sleeping {}", vec!["z"; 20].join(" ")),
            delay: if rest.is_empty() { 1.0 } else { rest.parse().unwrap_or(1.0) },
        },
        "long" => {
            let count = if rest.is_empty() { 200 } else { rest.parse().unwrap_or(200) };
            Plan::Speak {
                text: (0..count).map(|n| format!("word{n}")).collect::<Vec<_>>().join(" "),
                delay: 0.0,
            }
        }
        "stream" => {
            let (count, seconds) = rest.split_once(' ').unwrap_or((&rest, ""));
            let words: usize = if !count.is_empty() && count.chars().all(|c| c.is_ascii_digit()) {
                count.parse().unwrap_or(200)
            } else {
                200
            };
            let delay = match seconds.trim() {
                "" => words as f64 / STREAM_WORDS_PER_SECOND,
                s => s.parse().unwrap_or(words as f64 / STREAM_WORDS_PER_SECOND),
            };
            Plan::Speak { text: paragraphs(words), delay }
        }
        _ if offered.contains(&name) => {
            let source = if rest.is_empty() { "{}" } else { rest.as_str() };
            let arguments = match serde_json::from_str::<Value>(source) {
                Ok(v) => py_dumps(&v),
                Err(_) => rest.clone(), // malformed on purpose: lets a test exercise argument repair
            };
            Plan::Call { name, arguments }
        }
        _ => {
            let mut sorted: Vec<&String> = offered.iter().collect();
            sorted.sort();
            sorted.dedup();
            let list = sorted.iter().map(|s| py_repr(s)).collect::<Vec<_>>().join(", ");
            Plan::Speak {
                text: format!("(mock) unknown directive or tool {}; offered tools: [{list}]", py_repr(&name)),
                delay: 0.0,
            }
        }
    }
}

async fn speak(
    text: String,
    delay: f64,
    mut usage: Usage,
    model: &str,
    on_chunk: ChunkFn<'_>,
    cancel: &CancellationToken,
) -> Result<NormalizedResponse, ProviderError> {
    let mut words: Vec<&str> = WORDS.find_iter(&text).map(|m| m.as_str()).collect();
    if words.is_empty() {
        words.push(&text);
    }
    let pause = if delay.is_finite() && delay > 0.0 { delay / words.len() as f64 } else { 0.0 };
    on_chunk(StreamChunk::ResponseStart);
    for word in words {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        on_chunk(StreamChunk::Text(word.to_string()));
        if pause > 0.0 {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                _ = tokio::time::sleep(clite_core::seconds(pause.min(3600.0))) => {}
            }
        }
    }
    usage.output_tokens = text_len(&text);
    Ok(NormalizedResponse {
        content: Some(text),
        finish_reason: FinishReason::Stop,
        usage: Some(usage),
        model: model.to_string(),
        ..Default::default()
    })
}

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(
        &self,
        request: &ChatRequest,
        on_chunk: ChunkFn<'_>,
        cancel: &CancellationToken,
    ) -> Result<NormalizedResponse, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let model = if request.model.is_empty() { DEFAULT_MODEL } else { request.model.as_str() };
        let messages = internal_messages(&request.messages);
        let tools = chat_tools(&request.tools);
        let mut usage = cache_usage(model, &request.params.session_id, &messages, &tools);
        let last = messages.last().cloned().unwrap_or_else(|| json!({"role": "user", "content": ""}));
        let offered: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
        match plan(&last, &offered) {
            Plan::Fail(e) => Err(e),
            Plan::Call { name, arguments } => {
                usage.output_tokens = arguments.chars().count() as u64 / 4 + 1;
                let id = format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
                on_chunk(StreamChunk::ResponseStart);
                on_chunk(StreamChunk::ToolCallStart { index: 0, id: id.clone(), name: name.clone() });
                Ok(NormalizedResponse {
                    content: None,
                    tool_calls: vec![ToolCall { id, name, arguments, cut_off: false }],
                    finish_reason: FinishReason::ToolCalls,
                    usage: Some(usage),
                    model: model.to_string(),
                    ..Default::default()
                })
            }
            Plan::Speak { text, delay } => speak(text, delay, usage, model, on_chunk, cancel).await,
        }
    }

    fn context_length(&self, model: &str) -> Option<u64> {
        model.starts_with("mock-").then_some(32_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::{Message, RequestParams, ToolSchema};
    use std::time::{Duration, Instant};

    const NUDGE: &str = "[System note: several turns have passed without a memory update. If this conversation revealed something worth keeping across sessions (a preference, a correction, a fact about the user's environment, a convention), save it with the memory tool. If nothing qualifies, carry on and do not mention this note.]";

    fn request(messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            model: "mock-1".into(),
            messages,
            tools: vec![ToolSchema {
                name: "terminal".into(),
                description: String::new(),
                parameters: json!({"type": "object"}),
            }],
            params: RequestParams::default(),
        }
    }

    async fn run(content: &str) -> Result<NormalizedResponse, ProviderError> {
        MockProvider::default()
            .complete(&request(vec![Message::user(content)]), &|_| {}, &CancellationToken::new())
            .await
    }

    #[tokio::test]
    async fn echo_and_notes() {
        assert_eq!(run("hello there").await.unwrap().content.as_deref(), Some("You said: hello there"));
        // append_to_content joins with a blank line
        let with_nudge = format!("hello there\n\n{NUDGE}");
        assert_eq!(run(&with_nudge).await.unwrap().content.as_deref(), Some("You said: hello there"));
        assert_eq!(
            run("see [System note: mine] in my text").await.unwrap().content.as_deref(),
            Some("You said: see [System note: mine] in my text")
        );
        assert_eq!(run("").await.unwrap().content.as_deref(), Some("You said: "));
    }

    #[tokio::test]
    async fn tool_directives_survive_memory_and_the_nudge() {
        let r = run(&format!("!terminal {{\"command\": \"ls -la\"}}\n\n{NUDGE}")).await.unwrap();
        assert_eq!(r.finish_reason, FinishReason::ToolCalls);
        assert_eq!(r.tool_calls[0].arguments, "{\"command\": \"ls -la\"}");
        assert!(r.tool_calls[0].id.starts_with("call_") && r.tool_calls[0].id.len() == 17);
        let r = run(&format!(
            "<memory-context>\n[Recalled]\n\nlikes tea\n</memory-context>\n\n!terminal {{\"command\":\"pwd\"}}\n\n{NUDGE}"
        ))
        .await
        .unwrap();
        assert_eq!(r.tool_calls[0].arguments, "{\"command\": \"pwd\"}");
        let malformed = run("!terminal {not json").await.unwrap();
        assert_eq!(malformed.tool_calls[0].arguments, "{not json");
        let task = run("# Task\n\n!terminal {\"command\": \"id\"}\n\n# Context\n\nstuff").await.unwrap();
        assert_eq!(task.tool_calls[0].arguments, "{\"command\": \"id\"}");
    }

    #[tokio::test]
    async fn other_directives() {
        assert_eq!(run("!long 3").await.unwrap().content.as_deref(), Some("word0 word1 word2"));
        let unknown = run("!nope x").await.unwrap();
        assert_eq!(
            unknown.content.as_deref(),
            Some("(mock) unknown directive or tool 'nope'; offered tools: ['terminal']")
        );
        let streamed = run("!stream 61 0").await.unwrap().content.unwrap();
        assert!(streamed.starts_with("word0 word1") && streamed.contains("word59\n\nword60"));
        match run("!error 503").await.unwrap_err() {
            ProviderError::Http { status, message, retryable, .. } => {
                assert_eq!((status, message.as_str(), retryable), (503, "mock error 503", true));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            run("!error 401").await.unwrap_err(),
            ProviderError::Http { status: 401, retryable: false, .. }
        ));
        assert!(matches!(run("!error").await.unwrap_err(), ProviderError::Http { status: 500, .. }));
    }

    /// Outputs recorded from the Python `MockTransport` for the same inputs.
    #[tokio::test]
    async fn matches_the_python_mock() {
        let mut req = request(vec![]);
        req.tools.push(ToolSchema {
            name: "read_file".into(),
            description: String::new(),
            parameters: json!({}),
        });
        let cases: &[(&str, Option<&str>, Option<&str>)] = &[
            ("hello", Some("You said: hello"), None),
            (
                "!nope x",
                Some("(mock) unknown directive or tool 'nope'; offered tools: ['read_file', 'terminal']"),
                None,
            ),
            ("!long 5", Some("word0 word1 word2 word3 word4"), None),
            ("!terminal {\"a\":[1,2.5,\"é\"]}", None, Some("{\"a\": [1, 2.5, \"\\u00e9\"]}")),
            ("!terminal", None, Some("{}")),
            ("  !terminal {\"b\":1}  ", None, Some("{\"b\": 1}")),
            ("# Task\n\n!long 2\n\n# Context\n\nx", Some("word0 word1"), None),
            ("x <memory-context>m</memory-context> y", Some("You said: xy"), None),
            ("!stream 3 0", Some("word0 word1 word2"), None),
            ("!sleep 0", Some("sleeping z z z z z z z z z z z z z z z z z z z z"), None),
        ];
        for (input, content, arguments) in cases {
            req.messages = vec![Message::user(*input)];
            let r = MockProvider::default().complete(&req, &|_| {}, &CancellationToken::new()).await.unwrap();
            assert_eq!(r.content.as_deref(), *content, "{input:?}");
            assert_eq!(r.tool_calls.first().map(|c| c.arguments.as_str()), *arguments, "{input:?}");
        }
        let mut tool = Message::tool_result("c", "", "");
        tool.name = None;
        tool.content = None;
        tool.parts = Some(vec![json!({"type": "text", "text": "a"}), json!({"type": "image_url"})]);
        req.messages = vec![tool];
        let r = MockProvider::default().complete(&req, &|_| {}, &CancellationToken::new()).await.unwrap();
        assert_eq!(r.content.as_deref(), Some("The tool tool returned: a "));
    }

    #[tokio::test]
    async fn after_a_tool_result_it_reports_the_result() {
        let mut call = Message::assistant("");
        call.content = None;
        call.tool_calls = vec![ToolCall {
            id: "c".into(),
            name: "terminal".into(),
            arguments: "{}".into(),
            cut_off: false,
        }];
        let long = "x".repeat(600);
        let req = request(vec![
            Message::user("!terminal {}"),
            call,
            Message::tool_result("c", "terminal", long.clone()),
        ]);
        let r = MockProvider::default().complete(&req, &|_| {}, &CancellationToken::new()).await.unwrap();
        assert_eq!(r.content.unwrap(), format!("The terminal tool returned: {}", &long[..500]));
    }

    #[tokio::test]
    async fn streams_word_by_word() {
        let seen = Mutex::new(Vec::new());
        let f = |c: StreamChunk| {
            if let StreamChunk::Text(t) = c {
                seen.lock().unwrap().push(t)
            }
        };
        MockProvider::default()
            .complete(&request(vec![Message::user("a b  c")]), &f, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec!["You ", "said: ", "a ", "b  ", "c"]);
    }

    #[tokio::test]
    async fn sleep_paces_the_answer_and_a_cancel_stops_it_at_once() {
        let started = Instant::now();
        let r = run("!sleep 0.3").await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert_eq!(r.content.unwrap(), format!("sleeping {}", vec!["z"; 20].join(" ")));

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let req = request(vec![Message::user("!sleep 30")]);
        let err = MockProvider::default().complete(&req, &|_| {}, &cancel).await.unwrap_err();
        assert_eq!(err, ProviderError::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let req = request(vec![Message::user("!stream 1000 60")]);
        assert_eq!(
            MockProvider::default().complete(&req, &|_| {}, &cancel).await.unwrap_err(),
            ProviderError::Cancelled
        );
    }

    #[tokio::test]
    async fn prompt_cache_serves_the_shared_prefix() {
        let mut params = RequestParams { session_id: "s-cache-test".into(), ..Default::default() };
        let first = vec![Message::system("a unique system prompt for the cache test"), Message::user("one")];
        let mut req = request(first.clone());
        req.params = params.clone();
        let a = MockProvider::default()
            .complete(&req, &|_| {}, &CancellationToken::new())
            .await
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(a.cache_read_tokens, 0);
        let mut second = first.clone();
        second.push(Message::assistant("You said: one"));
        second.push(Message::user("two"));
        req.messages = second;
        let b = MockProvider::default()
            .complete(&req, &|_| {}, &CancellationToken::new())
            .await
            .unwrap()
            .usage
            .unwrap();
        assert!(b.cache_read_tokens > 0 && b.input_tokens > 0);
        // Outside a session: never read nor written.
        params.session_id.clear();
        req.params = params;
        let c = MockProvider::default()
            .complete(&req, &|_| {}, &CancellationToken::new())
            .await
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(c.cache_read_tokens, 0);
        assert_eq!(c.input_tokens, b.input_tokens + b.cache_read_tokens);
    }
}
