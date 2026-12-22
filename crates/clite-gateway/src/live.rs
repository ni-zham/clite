//! Keeping a chat live while a turn runs (port of `live_reply.py` and `stream.py`): the
//! typing indicator, one message listing tool activity that is edited in place, and, where
//! the platform streams answers, the answer growing in its own message.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clite_core::{AgentEvent, StatusKind};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::event::SessionSource;
use crate::platform::{Platform, SendOptions, send_patiently};
use crate::runner::Runner;
use crate::split::split_message;

pub const TYPING_INTERVAL: Duration = Duration::from_millis(3500);
/// How long an answer waits for an indicator that is on its way.
const TYPING_END: Duration = Duration::from_secs(2);
pub const PROGRESS_MAX_LINES: usize = 8;
pub const TERMINAL_PROGRESS_MAX_COMMAND: usize = 48;
pub const DEFAULT_MIN_EDIT_INTERVAL: f64 = 0.5;
pub const DEFAULT_MIN_FIRST_SHOW: usize = 20;
/// Telegram allows 20 draft updates per 5 seconds and 40 per 30 seconds in one chat; one a
/// second stays under both with room for the final message.
pub const DRAFT_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// The typing indicator of a chat, up while this exists (platforms drop it after a few seconds,
/// so it is renewed).
pub(crate) struct Typing {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Typing {
    pub fn start(adapter: Arc<dyn Platform>, source: &SessionSource) -> Self {
        let (stop, source) = (CancellationToken::new(), source.clone());
        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            while !stopped.is_cancelled() {
                adapter.send_typing(&source.chat_id, source.thread_id.as_deref()).await;
                let _ = tokio::time::timeout(TYPING_INTERVAL, stopped.cancelled()).await;
            }
        });
        Typing { stop, task }
    }

    /// Take it down before the answer is sent: one that reaches the platform after the answer
    /// would stay up for seconds.
    pub async fn end(mut self) {
        self.stop.cancel();
        let _ = tokio::time::timeout(TYPING_END, &mut self.task).await;
    }
}

impl Drop for Typing {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What a chat sees of a turn while it runs.
pub(crate) struct TurnView {
    runner: Arc<Runner>,
    source: SessionSource,
    /// `display.tool_progress`.
    level: String,
    can_edit: bool,
    progress: Progress,
    /// The tools shown already (level `new`).
    seen: HashSet<String>,
    stream: Option<Stream>,
}

impl TurnView {
    pub fn new(
        runner: Arc<Runner>,
        adapter: Arc<dyn Platform>,
        source: &SessionSource,
        reply_to: Option<String>,
        level: String,
    ) -> Self {
        let config = runner.config();
        let can_edit = adapter.can_edit();
        // A native draft where the platform has one (Telegram private chats), else edits when
        // `streaming` is on.
        let drafting = can_edit && adapter.can_draft(&source.chat_id);
        let stream = (drafting || can_edit && adapter.streams_answers()).then(|| {
            let interval = config.get_f64("display.stream_min_edit_interval");
            let first = config.get_u64("display.stream_min_first_show");
            let make = if drafting { Stream::drafting } else { Stream::new };
            make(
                adapter.clone(),
                source.clone(),
                reply_to,
                interval.unwrap_or(DEFAULT_MIN_EDIT_INTERVAL),
                first.map_or(DEFAULT_MIN_FIRST_SHOW, |v| v as usize),
            )
        });
        let progress = Progress::new(adapter, source.clone());
        TurnView { runner, source: source.clone(), level, can_edit, progress, seen: HashSet::new(), stream }
    }

    /// Show what happens until `over`: the turn has returned. (Not until nobody can send an
    /// event any more: a subagent in the background keeps its end.) Returns the answer as far
    /// as it was streamed.
    pub async fn follow(
        mut self,
        mut events: UnboundedReceiver<AgentEvent>,
        over: CancellationToken,
    ) -> Option<Stream> {
        let mut batch = Vec::new();
        loop {
            let ended = tokio::select! {
                biased;
                _ = over.cancelled() => {
                    while let Ok(event) = events.try_recv() {
                        batch.push(event);
                    }
                    true
                }
                got = events.recv_many(&mut batch, 1024) => got == 0,
            };
            self.show(std::mem::take(&mut batch)).await;
            if ended {
                return self.stream;
            }
        }
    }

    /// Show what happened since the last time, in as few messages and edits as possible: the
    /// platform takes its time for each, and allows only so many.
    async fn show(&mut self, events: Vec<AgentEvent>) {
        let mut said = String::new();
        for event in events {
            if !matches!(event, AgentEvent::Delta { .. }) {
                self.say(&mut said).await;
            }
            match event {
                AgentEvent::Delta { text } => {
                    self.progress.flush().await;
                    said.push_str(&text);
                }
                AgentEvent::ToolStart { name, args, .. } if self.level == "message" => {
                    self.runner.reply(&self.source, &tool_message(&name, &args), None, None).await;
                }
                AgentEvent::ToolComplete { name, args, result, seconds, .. } if self.can_edit => {
                    let show = match self.level.as_str() {
                        "off" | "message" => false,
                        "new" => self.seen.insert(name.clone()),
                        _ => true,
                    };
                    if show {
                        self.progress.add(&tool_line(&name, &args, &result, seconds));
                    }
                }
                AgentEvent::Status { kind: StatusKind::Fallback | StatusKind::Compressed, text } => {
                    self.progress.flush().await;
                    self.runner.reply(&self.source, &format!("[{text}]"), None, None).await;
                }
                _ => {}
            }
        }
        self.say(&mut said).await;
        self.progress.flush().await;
    }

    async fn say(&mut self, said: &mut String) {
        if let Some(stream) = self.stream.as_mut().filter(|_| !said.is_empty()) {
            stream.push(said).await;
        }
        said.clear();
    }
}

/// Whether a tool result reads as a failure: an `error` field or a non-zero exit code.
pub fn result_failed(result: &str) -> bool {
    match serde_json::from_str::<Value>(result) {
        Ok(Value::Object(map)) => {
            map.get("error").is_some_and(|e| !e.is_null() && e != "")
                || map.get("exit_code").and_then(Value::as_i64).is_some_and(|c| c != 0)
        }
        _ => false,
    }
}

/// A terminal call as its command in a fenced block, folded onto one line and cut short.
pub fn terminal_progress(args: &Value) -> String {
    let raw = args.get("command").and_then(Value::as_str).unwrap_or("");
    let command = clite_tools::gate::redact(raw).split_whitespace().collect::<Vec<_>>().join(" ");
    if command.is_empty() {
        return "terminal".into();
    }
    let chars: Vec<char> = command.chars().collect();
    let shown = if chars.len() > TERMINAL_PROGRESS_MAX_COMMAND {
        format!("{}…", chars[..TERMINAL_PROGRESS_MAX_COMMAND - 1].iter().collect::<String>())
    } else {
        command
    };
    format!("terminal\n```bash\n{}\n```", shown.replace("```", "'''"))
}

/// One line for a finished tool call.
pub fn tool_line(name: &str, args: &Value, result: &str, seconds: f64) -> String {
    if name == "terminal" {
        return terminal_progress(args);
    }
    let mark = if result_failed(result) { "✗" } else { "✓" };
    format!("{mark} {name} ({seconds:.1}s)")
}

/// The separate message shown when a tool starts (`tool_progress: message`).
pub fn tool_message(name: &str, args: &Value) -> String {
    if name == "terminal" {
        return terminal_progress(args);
    }
    let preview = clite_agent::presentation::tool_preview(name, args, 64 * 10);
    let preview = clite_tools::gate::redact(&preview);
    if preview.trim().is_empty() { name.to_string() } else { format!("{name}\n{preview}") }
}

/// One chat message that lists tool activity, updated in place; it stops updating, without
/// failing the turn, when the platform refuses an edit.
pub struct Progress {
    adapter: Arc<dyn Platform>,
    source: SessionSource,
    lines: Vec<String>,
    message_id: Option<String>,
    /// There are lines the message does not show yet.
    changed: bool,
    broken: bool,
}

impl Progress {
    pub fn new(adapter: Arc<dyn Platform>, source: SessionSource) -> Self {
        Progress { adapter, source, lines: Vec::new(), message_id: None, changed: false, broken: false }
    }

    /// Add a line, for the next [`Progress::flush`].
    pub fn add(&mut self, line: &str) {
        let line = line.trim();
        if !line.is_empty() {
            self.lines.push(line.to_string());
            self.changed = true;
        }
    }

    /// Show the lines added since the last time.
    pub async fn flush(&mut self) {
        if !std::mem::take(&mut self.changed) || self.broken {
            return;
        }
        let start = self.lines.len().saturating_sub(PROGRESS_MAX_LINES);
        let body = self.lines[start..].join("\n");
        let chat = &self.source.chat_id;
        self.broken = match &self.message_id {
            Some(id) => !self.adapter.edit(chat, id, &body).await,
            None => {
                let options =
                    SendOptions { thread_id: self.source.thread_id.clone(), ..SendOptions::default() };
                let sent = self.adapter.send(chat, &body, options).await;
                self.message_id = sent.message_id.filter(|_| sent.success);
                self.message_id.is_none()
            }
        };
    }
}

/// The answer growing in one message while it is written. Made with [`Stream::drafting`] it
/// is shown as a native draft instead, which notifies nobody and leaves nothing behind, and the
/// finished answer is sent once; a refused draft turns it into an ordinary edited stream.
pub struct Stream {
    adapter: Arc<dyn Platform>,
    source: SessionSource,
    reply_to: Option<String>,
    message_id: Option<String>,
    text: String,
    shown: String,
    last_edit: Option<Instant>,
    min_interval: Duration,
    min_first_show: usize,
    broken: bool,
    /// The draft this answer is shown in, until [`Stream::finish`].
    draft_id: Option<i64>,
    /// Still drafting (no draft was refused yet).
    drafting: bool,
    last_draft: Option<Instant>,
    /// Draft updates the platform took.
    pub drafts: usize,
}

impl Stream {
    pub fn new(
        adapter: Arc<dyn Platform>,
        source: SessionSource,
        reply_to: Option<String>,
        min_interval: f64,
        min_first_show: usize,
    ) -> Self {
        Stream {
            adapter,
            source,
            reply_to,
            message_id: None,
            text: String::new(),
            shown: String::new(),
            last_edit: None,
            min_interval: clite_core::seconds(min_interval),
            min_first_show,
            broken: false,
            draft_id: None,
            drafting: false,
            last_draft: None,
            drafts: 0,
        }
    }

    /// An answer streamed as a native draft (see [`Platform::can_draft`]).
    pub fn drafting(
        adapter: Arc<dyn Platform>,
        source: SessionSource,
        reply_to: Option<String>,
        min_interval: f64,
        min_first_show: usize,
    ) -> Self {
        let mut stream = Stream::new(adapter, source, reply_to, min_interval, min_first_show);
        stream.draft_id = Some(new_draft_id());
        stream.drafting = true;
        stream
    }

    /// Whether the answer is still shown as a draft.
    pub fn is_drafting(&self) -> bool {
        self.drafting
    }

    /// Whether anything of the answer is on screen.
    pub fn started(&self) -> bool {
        self.message_id.is_some()
    }

    pub async fn push(&mut self, delta: &str) {
        self.text.push_str(delta);
        if self.drafting && self.push_draft().await {
            return;
        }
        if self.broken {
            return;
        }
        let limit = self.adapter.max_message_length();
        if self.adapter.measure(&self.text) > limit {
            return; // the rest goes out whole when the turn ends
        }
        let due = self.last_edit.is_none_or(|t| t.elapsed() >= self.min_interval);
        if !due {
            return;
        }
        if self.message_id.is_none() && self.text.trim().chars().count() < self.min_first_show {
            return;
        }
        self.show(self.text.clone()).await;
    }

    /// `true` when the draft took the text or it is not time for the next update; `false` once
    /// the draft was refused, so the edit stream takes over from the text so far.
    async fn push_draft(&mut self) -> bool {
        let Some(draft_id) = self.draft_id else { return false };
        if self.text.trim().chars().count() < self.min_first_show
            || self.last_draft.is_some_and(|t| t.elapsed() < DRAFT_MIN_INTERVAL)
        {
            return true;
        }
        self.last_draft = Some(Instant::now());
        let preview = self.preview();
        if self.adapter.send_draft(&self.source, draft_id, &preview).await {
            self.drafts += 1;
            return true;
        }
        self.drafting = false;
        false
    }

    /// A draft holds one message: past the limit it shows the newest part.
    fn preview(&self) -> String {
        let limit = self.adapter.max_message_length();
        if self.adapter.measure(&self.text) <= limit {
            return self.text.clone();
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut start = chars.len().saturating_sub(limit);
        let mut tail: String = chars[start..].iter().collect();
        while start < chars.len() && self.adapter.measure(&format!("…{tail}")) > limit {
            start += 1;
            tail = chars[start..].iter().collect();
        }
        format!("…{tail}")
    }

    fn end_draft(&mut self) {
        if let Some(draft_id) = self.draft_id.take() {
            self.adapter.end_draft(&self.source.chat_id, draft_id);
        }
        self.drafting = false;
    }

    async fn show(&mut self, text: String) {
        if text.trim().is_empty() || text == self.shown {
            return;
        }
        self.last_edit = Some(Instant::now());
        match &self.message_id {
            None => {
                let options = SendOptions {
                    reply_to: self.reply_to.clone(),
                    thread_id: self.source.thread_id.clone(),
                    buttons: None,
                };
                let sent = self.adapter.send(&self.source.chat_id, &text, options).await;
                if sent.success {
                    self.message_id = sent.message_id;
                    self.shown = text;
                } else {
                    self.broken = true;
                }
            }
            Some(id) => {
                if self.adapter.edit(&self.source.chat_id, id, &text).await {
                    self.shown = text;
                } else {
                    self.broken = true;
                }
            }
        }
    }

    /// Settle the answer: `final_text` replaces what was streamed (`None` leaves the partial
    /// text as it is, for an interrupted turn). Returns the id of the answer's first message,
    /// when one exists.
    ///
    /// A drafted answer is sent as ordinary messages here; without `final_text` (an interrupted
    /// turn) the part the user watched is sent, so stopping keeps what was already written.
    pub async fn finish(&mut self, final_text: Option<&str>) -> Option<String> {
        let drafted = self.drafting.then(|| self.text.clone());
        self.end_draft();
        let Some(text) = final_text.map(str::to_string).or(drafted) else {
            return self.message_id.clone();
        };
        let measure = |t: &str| self.adapter.measure(t);
        let mut chunks = split_message(&text, self.adapter.max_message_length(), &measure);
        // The message it grew in becomes its first part. That is tried even when an update was
        // refused before: the part it shows would stay there beside the whole answer.
        let mut first_id = None;
        if let (Some(id), Some(first)) = (&self.message_id, chunks.first())
            && (*first == self.shown || self.adapter.edit(&self.source.chat_id, id, first).await)
        {
            first_id = Some(id.clone());
            chunks.remove(0);
        }
        for chunk in chunks {
            let options = SendOptions {
                reply_to: if first_id.is_none() { self.reply_to.clone() } else { None },
                thread_id: self.source.thread_id.clone(),
                buttons: None,
            };
            let sent = send_patiently(self.adapter.as_ref(), &self.source.chat_id, &chunk, options).await;
            if !sent.success {
                let chat = &self.source.chat_id;
                let why = sent.error.unwrap_or_default();
                tracing::warn!("send to {}:{chat} failed: {why}", self.source.platform);
                break;
            }
            first_id = first_id.or(sent.message_id);
        }
        first_id
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.end_draft();
    }
}

/// A non-zero draft id, one per answer.
fn new_draft_id() -> i64 {
    let mut bytes = [0u8; 4];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(7);
        bytes = nanos.to_le_bytes();
    }
    i64::from(u32::from_le_bytes(bytes) % (i32::MAX as u32 - 1)) + 1
}
