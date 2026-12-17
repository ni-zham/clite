//! Keeping a chat live while a turn runs (port of `live_reply.py` and `stream.py`): the
//! typing indicator, one message listing tool activity that is edited in place, and, where
//! the platform streams answers, the answer growing in its own message.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::event::SessionSource;
use crate::platform::{Platform, SendOptions};
use crate::split::split_message;

pub const TYPING_INTERVAL: Duration = Duration::from_millis(3500);
pub const PROGRESS_MAX_LINES: usize = 8;
pub const TERMINAL_PROGRESS_MAX_COMMAND: usize = 48;
pub const DEFAULT_MIN_EDIT_INTERVAL: f64 = 0.5;
pub const DEFAULT_MIN_FIRST_SHOW: usize = 20;
/// Telegram allows 20 draft updates per 5 seconds and 40 per 30 seconds in one chat; one a
/// second stays under both with room for the final message.
pub const DRAFT_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Keep the typing indicator up until the token is cancelled (platforms drop it after a few
/// seconds, so it is renewed).
pub fn start_typing(
    adapter: Arc<dyn Platform>,
    chat_id: String,
    thread_id: Option<String>,
) -> CancellationToken {
    let token = CancellationToken::new();
    let stop = token.clone();
    tokio::spawn(async move {
        loop {
            adapter.send_typing(&chat_id, thread_id.as_deref()).await;
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(TYPING_INTERVAL) => {}
            }
        }
    });
    token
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
    broken: bool,
}

impl Progress {
    pub fn new(adapter: Arc<dyn Platform>, source: SessionSource) -> Self {
        Progress { adapter, source, lines: Vec::new(), message_id: None, broken: false }
    }
    pub async fn note(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() || self.broken {
            return;
        }
        self.lines.push(line.to_string());
        let start = self.lines.len().saturating_sub(PROGRESS_MAX_LINES);
        let body = self.lines[start..].join("\n");
        match &self.message_id {
            None => {
                let options =
                    SendOptions { thread_id: self.source.thread_id.clone(), ..SendOptions::default() };
                let sent = self.adapter.send(&self.source.chat_id, &body, options).await;
                self.message_id = sent.message_id.filter(|_| sent.success);
                self.broken = self.message_id.is_none();
            }
            Some(id) => {
                if !self.adapter.edit(&self.source.chat_id, id, &body).await {
                    self.broken = true;
                }
            }
        }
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
            min_interval: Duration::from_secs_f64(min_interval.max(0.0)),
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
        if self.drafting {
            let text = final_text.map(str::to_string).unwrap_or_else(|| self.text.clone());
            self.end_draft();
            return self.send_whole(&text).await;
        }
        self.end_draft();
        let Some(final_text) = final_text else { return self.message_id.clone() };
        let limit = self.adapter.max_message_length();
        let measure = |t: &str| self.adapter.measure(t);
        let chunks = split_message(final_text, limit, &measure);
        let Some((first, rest)) = chunks.split_first() else { return self.message_id.clone() };
        let mut first_id = None;
        if let Some(id) = self.message_id.clone()
            && !self.broken
            && (first == &self.shown || self.adapter.edit(&self.source.chat_id, &id, first).await)
        {
            first_id = Some(id);
        }
        let mut pending: Vec<&String> = Vec::new();
        if first_id.is_none() {
            pending.push(first);
        }
        pending.extend(rest.iter());
        for (index, chunk) in pending.into_iter().enumerate() {
            let options = SendOptions {
                reply_to: if index == 0 && first_id.is_none() { self.reply_to.clone() } else { None },
                thread_id: self.source.thread_id.clone(),
                buttons: None,
            };
            let sent = self.adapter.send(&self.source.chat_id, chunk, options).await;
            if first_id.is_none() && sent.success {
                first_id = sent.message_id;
            }
        }
        first_id
    }

    /// The answer as new messages, the first one replying to the anchor.
    async fn send_whole(&self, text: &str) -> Option<String> {
        if text.trim().is_empty() {
            return None;
        }
        let limit = self.adapter.max_message_length();
        let measure = |t: &str| self.adapter.measure(t);
        let mut first_id = None;
        for (index, chunk) in split_message(text, limit, &measure).iter().enumerate() {
            let options = SendOptions {
                reply_to: if index == 0 { self.reply_to.clone() } else { None },
                thread_id: self.source.thread_id.clone(),
                buttons: None,
            };
            let sent = self.adapter.send(&self.source.chat_id, chunk, options).await;
            if first_id.is_none() && sent.success {
                first_id = sent.message_id;
            }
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
