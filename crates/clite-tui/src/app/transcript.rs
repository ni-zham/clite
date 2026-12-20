//! The transcript as a pure function of events.
//!
//! User messages, streamed answers and reasoning, tool calls with their outcome, subagent
//! progress, notices, slash command output and errors. Every item has a stable id and a
//! revision that bumps when it changes, so the renderer caches each item's wrapped rows and
//! re-lays out only what changed.
//!
//! Two bugs of the TS app are designed out here:
//! - a status notice (retry, fallback, compression…) that arrives while an answer streams is
//!   placed *above* the answer instead of after it, so it never splits the answer in two;
//! - the complete assistant message that follows the stream finalizes the streamed item in
//!   place (deltas always go to the active answer, not to "the last item"), so text already
//!   on screen is never shown a second time.

use clite_core::{AgentEvent, Message, Role, StatusKind, SubagentEvent};
use serde_json::Value;

use super::tools::{result_failed, subagent_line, tool_diffs, tool_preview, tool_summary};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolProgress {
    Off,
    /// Consecutive calls of the same tool share one line.
    New,
    All,
    /// Every call, with its full arguments.
    Verbose,
}

impl ToolProgress {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" => ToolProgress::Off,
            "new" => ToolProgress::New,
            "verbose" => ToolProgress::Verbose,
            _ => ToolProgress::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Ok,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolItem {
    pub call_ids: Vec<String>,
    pub name: String,
    pub preview: String,
    /// Full arguments, for `verbose`.
    pub args: String,
    pub state: ToolState,
    pub seconds: Option<f64>,
    pub summary: String,
    /// Diff rows (one line each) of the files the call changed.
    pub diffs: Vec<String>,
    /// How many calls this line stands for (`new` mode folds repeats).
    pub count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
    Success,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TodoLine {
    pub id: String,
    pub content: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ItemKind {
    User(String),
    Assistant {
        text: String,
        streaming: bool,
    },
    Reasoning {
        text: String,
        streaming: bool,
    },
    Tool(ToolItem),
    Notice {
        level: Level,
        kind: Option<StatusKind>,
        text: String,
    },
    Subagent {
        /// The spawn id (unique per subagent; `index` restarts with every delegate_task call).
        key: String,
        text: String,
        done: bool,
    },
    /// A turn that failed.
    Error(String),
    Interrupted,
    /// The output of a slash command or a client view.
    System {
        title: String,
        body: String,
        level: Level,
    },
    Todos(Vec<TodoLine>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: u64,
    pub rev: u64,
    pub kind: ItemKind,
}

#[derive(Debug, Clone)]
pub struct Transcript {
    items: Vec<Item>,
    next_id: u64,
    active_answer: Option<u64>,
    active_reasoning: Option<u64>,
    /// Index where the running (or last) turn's items start.
    turn_start: usize,
    pub tool_progress: ToolProgress,
    /// Bumps on every change: the renderer's cue that heights may differ.
    pub version: u64,
}

impl Default for Transcript {
    fn default() -> Self {
        Transcript::new(ToolProgress::All)
    }
}

impl Transcript {
    pub fn new(tool_progress: ToolProgress) -> Self {
        Transcript {
            items: Vec::new(),
            next_id: 1,
            active_answer: None,
            active_reasoning: None,
            turn_start: 0,
            tool_progress,
            version: 0,
        }
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn touch(&mut self) {
        self.version += 1;
    }

    fn make(&mut self, kind: ItemKind) -> Item {
        let id = self.next_id;
        self.next_id += 1;
        Item { id, rev: 0, kind }
    }

    pub fn push(&mut self, kind: ItemKind) -> u64 {
        let item = self.make(kind);
        let id = item.id;
        self.items.push(item);
        self.touch();
        id
    }

    /// Insert above the streaming answer when there is one, else at the end.
    fn push_above_answer(&mut self, kind: ItemKind) -> u64 {
        let item = self.make(kind);
        let id = item.id;
        match self.active_answer.and_then(|a| self.index_of(a)) {
            Some(at) => self.items.insert(at, item),
            None => self.items.push(item),
        }
        self.touch();
        id
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        // Recent items are searched first: the active ones are near the end.
        self.items.iter().rposition(|i| i.id == id)
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut Item> {
        let at = self.index_of(id)?;
        let item = &mut self.items[at];
        item.rev += 1;
        self.version += 1;
        Some(item)
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.active_answer = None;
        self.active_reasoning = None;
        self.turn_start = 0;
        self.touch();
    }

    pub fn push_user(&mut self, text: &str) {
        self.push(ItemKind::User(text.to_string()));
    }

    pub fn push_system(&mut self, title: &str, body: &str, level: Level) {
        self.push(ItemKind::System { title: title.to_string(), body: body.to_string(), level });
    }

    pub fn push_notice(&mut self, level: Level, text: &str) {
        self.push_above_answer(ItemKind::Notice { level, kind: None, text: text.to_string() });
    }

    /// A turn starts: what follows belongs to it.
    pub fn begin_turn(&mut self) {
        self.finalize_streams();
        // The user's line (just pushed) belongs to the turn too.
        self.turn_start = self.items.len().saturating_sub(1);
    }

    fn finalize_streams(&mut self) {
        for id in [self.active_answer.take(), self.active_reasoning.take()].into_iter().flatten() {
            if let Some(item) = self.get_mut(id) {
                match &mut item.kind {
                    ItemKind::Assistant { streaming, .. } | ItemKind::Reasoning { streaming, .. } => {
                        *streaming = false
                    }
                    _ => {}
                }
            }
        }
    }

    /// True while an answer is streaming.
    pub fn streaming(&self) -> bool {
        self.active_answer.is_some()
    }

    /// Apply one agent event. Status `Title` is not a transcript event (the status bar shows it).
    pub fn apply(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::Delta { text } => {
                if text.is_empty() {
                    return;
                }
                if let Some(id) = self.active_answer
                    && let Some(item) = self.get_mut(id)
                    && let ItemKind::Assistant { text: t, .. } = &mut item.kind
                {
                    t.push_str(text);
                    return;
                }
                // The answer starts: reasoning before it is done.
                if let Some(id) = self.active_reasoning.take()
                    && let Some(item) = self.get_mut(id)
                    && let ItemKind::Reasoning { streaming, .. } = &mut item.kind
                {
                    *streaming = false;
                }
                let id = self.push(ItemKind::Assistant { text: text.clone(), streaming: true });
                self.active_answer = Some(id);
            }
            AgentEvent::Reasoning { text } => {
                if text.is_empty() {
                    return;
                }
                if let Some(id) = self.active_reasoning
                    && let Some(item) = self.get_mut(id)
                    && let ItemKind::Reasoning { text: t, .. } = &mut item.kind
                {
                    t.push_str(text);
                    return;
                }
                let id = self.push_above_answer(ItemKind::Reasoning { text: text.clone(), streaming: true });
                self.active_reasoning = Some(id);
            }
            AgentEvent::Step { .. } => self.finalize_streams(),
            AgentEvent::ResponseStart | AgentEvent::Usage { .. } => {}
            AgentEvent::Message { message } => self.apply_message(message),
            AgentEvent::ToolStart { call_id, name, args } => self.tool_start(call_id, name, args),
            AgentEvent::ToolComplete { call_id, name, args, result, seconds } => {
                self.tool_complete(call_id, name, args, result, *seconds)
            }
            AgentEvent::Status { kind, text } => self.status(*kind, text),
            AgentEvent::Subagent { event, payload } => self.subagent(*event, payload),
        }
    }

    fn apply_message(&mut self, message: &Message) {
        if message.role != Role::Assistant {
            return;
        }
        let content = message.text().to_string();
        // Reasoning that never streamed (a provider that returns it whole).
        if let Some(r) = message.reasoning.as_deref().filter(|r| !r.trim().is_empty()) {
            let streamed = self.active_reasoning.is_some()
                || self.items[self.turn_start.min(self.items.len())..]
                    .iter()
                    .any(|i| matches!(&i.kind, ItemKind::Reasoning { text, .. } if text.trim() == r.trim()));
            if !streamed {
                self.push_above_answer(ItemKind::Reasoning { text: r.to_string(), streaming: false });
            }
        }
        if let Some(id) = self.active_answer.take() {
            if let Some(item) = self.get_mut(id)
                && let ItemKind::Assistant { text, streaming } = &mut item.kind
            {
                // The message as kept can differ from what streamed (a refusal partway
                // through, a plugin rewrite): the kept text wins.
                if !content.trim().is_empty() {
                    *text = content;
                }
                *streaming = false;
            }
        } else if !content.trim().is_empty() {
            let shown = self.items[self.turn_start.min(self.items.len())..].iter().any(
                |i| matches!(&i.kind, ItemKind::Assistant { text, .. } if text.trim() == content.trim()),
            );
            if !shown {
                self.push(ItemKind::Assistant { text: content, streaming: false });
            }
        }
        if let Some(id) = self.active_reasoning.take()
            && let Some(item) = self.get_mut(id)
            && let ItemKind::Reasoning { streaming, .. } = &mut item.kind
        {
            *streaming = false;
        }
    }

    fn tool_start(&mut self, call_id: &str, name: &str, args: &Value) {
        // Text before a tool call is a finished piece of the answer.
        self.finalize_streams();
        if self.tool_progress == ToolProgress::Off {
            return;
        }
        let preview = tool_preview(name, args, 70);
        if self.tool_progress == ToolProgress::New
            && let Some(last) = self.items.last_mut()
            && let ItemKind::Tool(t) = &mut last.kind
            && t.name == name
        {
            t.call_ids.push(call_id.to_string());
            t.count += 1;
            t.preview = preview;
            t.state = ToolState::Running;
            last.rev += 1;
            self.version += 1;
            return;
        }
        let args_text = if self.tool_progress == ToolProgress::Verbose {
            crate::text::truncate(&args.to_string(), 300)
        } else {
            String::new()
        };
        self.push(ItemKind::Tool(ToolItem {
            call_ids: vec![call_id.to_string()],
            name: name.to_string(),
            preview,
            args: args_text,
            state: ToolState::Running,
            seconds: None,
            summary: String::new(),
            diffs: Vec::new(),
            count: 1,
        }));
    }

    fn tool_complete(&mut self, call_id: &str, name: &str, args: &Value, result: &str, seconds: f64) {
        if self.tool_progress == ToolProgress::Off {
            return;
        }
        let failed = result_failed(result);
        let summary = tool_summary(result, 100);
        let diffs: Vec<String> = tool_diffs(result)
            .into_iter()
            .flat_map(|(_, d)| d.lines().map(str::to_string).collect::<Vec<_>>())
            .collect();
        let found = self
            .items
            .iter()
            .rposition(|i| matches!(&i.kind, ItemKind::Tool(t) if t.call_ids.iter().any(|c| c == call_id)));
        match found {
            Some(at) => {
                let item = &mut self.items[at];
                item.rev += 1;
                if let ItemKind::Tool(t) = &mut item.kind {
                    t.state = if failed { ToolState::Failed } else { ToolState::Ok };
                    t.seconds = Some(t.seconds.unwrap_or(0.0) + seconds);
                    t.summary = summary;
                    t.diffs.extend(diffs);
                }
                self.version += 1;
            }
            None => {
                self.push(ItemKind::Tool(ToolItem {
                    call_ids: vec![call_id.to_string()],
                    name: name.to_string(),
                    preview: tool_preview(name, args, 70),
                    args: String::new(),
                    state: if failed { ToolState::Failed } else { ToolState::Ok },
                    seconds: Some(seconds),
                    summary,
                    diffs,
                    count: 1,
                }));
            }
        }
    }

    fn status(&mut self, kind: StatusKind, text: &str) {
        let level = match kind {
            StatusKind::Title => return,
            StatusKind::Retry | StatusKind::Fallback | StatusKind::Warning => Level::Warn,
            StatusKind::Compressed => Level::Success,
            StatusKind::Compressing | StatusKind::Review | StatusKind::Goal | StatusKind::Reading => {
                Level::Info
            }
        };
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let turn = self.turn_start.min(self.items.len());
        // "compressed" replaces the "compressing" notice it finishes.
        if kind == StatusKind::Compressed
            && let Some(at) = self.items[turn..]
                .iter()
                .rposition(|i| matches!(i.kind, ItemKind::Notice { kind: Some(StatusKind::Compressing), .. }))
        {
            let item = &mut self.items[turn + at];
            item.kind = ItemKind::Notice { level, kind: Some(kind), text };
            item.rev += 1;
            self.version += 1;
            return;
        }
        // The same notice twice in a turn is shown once.
        let repeated = self.items[turn..]
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::Notice { kind: Some(k), text: t, .. } if *k == kind && *t == text));
        if repeated {
            return;
        }
        self.push_above_answer(ItemKind::Notice { level, kind: Some(kind), text });
    }

    fn subagent(&mut self, event: SubagentEvent, payload: &Value) {
        let key = match payload.get("spawn_id").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => format!("#{}", payload.get("index").and_then(Value::as_u64).unwrap_or(0)),
        };
        let name = match event {
            SubagentEvent::Start => "start",
            SubagentEvent::Tool => "tool",
            SubagentEvent::Complete => "complete",
            // Streaming text belongs to the agent panes, not the transcript line.
            SubagentEvent::Text => return,
        };
        let text = subagent_line(name, payload);
        let done = event == SubagentEvent::Complete;
        let turn = self.turn_start.min(self.items.len());
        if let Some(at) = self.items[turn..]
            .iter()
            .rposition(|i| matches!(&i.kind, ItemKind::Subagent { key: k, .. } if *k == key))
        {
            let item = &mut self.items[turn + at];
            item.kind = ItemKind::Subagent { key, text, done };
            item.rev += 1;
            self.version += 1;
            return;
        }
        self.push_above_answer(ItemKind::Subagent { key, text, done });
    }

    /// The subagents of the running turn: (running, total).
    pub fn subagent_counts(&self) -> (usize, usize) {
        let turn = self.turn_start.min(self.items.len());
        let mut running = 0;
        let mut total = 0;
        for i in &self.items[turn..] {
            if let ItemKind::Subagent { done, .. } = i.kind {
                total += 1;
                if !done {
                    running += 1;
                }
            }
        }
        (running, total)
    }

    /// The turn ended: settle what streamed, and say how it ended.
    pub fn end_turn(&mut self, final_text: &str, interrupted: bool, error: Option<&str>) {
        self.finalize_streams();
        let turn = self.turn_start.min(self.items.len());
        // Tool calls still running were cut off.
        for item in &mut self.items[turn..] {
            if let ItemKind::Tool(t) = &mut item.kind
                && t.state == ToolState::Running
            {
                t.state = ToolState::Failed;
                if t.summary.is_empty() {
                    t.summary = if interrupted { "interrupted".into() } else { "did not finish".into() };
                }
                item.rev += 1;
            }
        }
        // An answer that never streamed and never came as a message (streaming off).
        let final_text = final_text.trim();
        if !final_text.is_empty() && error.is_none() {
            let shown = self.items[turn..]
                .iter()
                .any(|i| matches!(&i.kind, ItemKind::Assistant { text, .. } if text.trim() == final_text));
            if !shown {
                self.push(ItemKind::Assistant { text: final_text.to_string(), streaming: false });
            }
        }
        if interrupted {
            self.push(ItemKind::Interrupted);
        } else if let Some(e) = error {
            self.push(ItemKind::Error(e.to_string()));
        }
        self.touch();
    }

    /// The last answer's text, for /copy and Ctrl+Y.
    pub fn last_answer(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|i| match &i.kind {
            ItemKind::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
    }

    /// Rebuild from a stored conversation (resume, /undo, /retry).
    pub fn load_history(&mut self, messages: &[Message]) {
        self.clear();
        let mut calls: std::collections::HashMap<String, (String, Value)> = std::collections::HashMap::new();
        for m in messages {
            match m.role {
                Role::User => {
                    let t = m.text();
                    if !t.trim().is_empty() {
                        self.push(ItemKind::User(t.to_string()));
                    }
                }
                Role::Assistant => {
                    for c in &m.tool_calls {
                        let args =
                            serde_json::from_str(&c.arguments).unwrap_or(Value::String(c.arguments.clone()));
                        calls.insert(c.id.clone(), (c.name.clone(), args));
                    }
                    let t = m.text();
                    if !t.trim().is_empty() {
                        self.push(ItemKind::Assistant { text: t.to_string(), streaming: false });
                    }
                }
                Role::Tool => {
                    if self.tool_progress == ToolProgress::Off {
                        continue;
                    }
                    let id = m.tool_call_id.clone().unwrap_or_default();
                    let (name, args) = calls
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| (m.name.clone().unwrap_or_else(|| "tool".into()), Value::Null));
                    let result = m.text();
                    self.push(ItemKind::Tool(ToolItem {
                        call_ids: vec![id],
                        name,
                        preview: tool_preview(m.name.as_deref().unwrap_or(""), &args, 70),
                        args: String::new(),
                        state: if result_failed(result) { ToolState::Failed } else { ToolState::Ok },
                        seconds: None,
                        summary: tool_summary(result, 100),
                        diffs: Vec::new(),
                        count: 1,
                    }));
                }
                Role::System => {}
            }
        }
        self.turn_start = self.items.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delta(t: &str) -> AgentEvent {
        AgentEvent::Delta { text: t.into() }
    }
    fn status(kind: StatusKind, t: &str) -> AgentEvent {
        AgentEvent::Status { kind, text: t.into() }
    }
    fn kinds(t: &Transcript) -> Vec<String> {
        t.items()
            .iter()
            .map(|i| match &i.kind {
                ItemKind::User(s) => format!("user:{s}"),
                ItemKind::Assistant { text, .. } => format!("answer:{text}"),
                ItemKind::Reasoning { text, .. } => format!("reasoning:{text}"),
                ItemKind::Tool(t) => format!("tool:{}:{:?}", t.name, t.state),
                ItemKind::Notice { text, .. } => format!("notice:{text}"),
                ItemKind::Subagent { text, .. } => format!("sub:{text}"),
                ItemKind::Error(e) => format!("error:{e}"),
                ItemKind::Interrupted => "interrupted".into(),
                ItemKind::System { title, .. } => format!("system:{title}"),
                ItemKind::Todos(_) => "todos".into(),
            })
            .collect()
    }

    fn started() -> Transcript {
        let mut t = Transcript::default();
        t.push_user("hi");
        t.begin_turn();
        t
    }

    #[test]
    fn deltas_stream_into_one_answer() {
        let mut t = started();
        t.apply(&delta("Hel"));
        t.apply(&delta("lo"));
        assert_eq!(kinds(&t), vec!["user:hi", "answer:Hello"]);
        assert!(t.streaming());
    }

    #[test]
    fn a_notice_mid_stream_does_not_split_the_answer() {
        let mut t = started();
        t.apply(&delta("First part, "));
        t.apply(&status(StatusKind::Retry, "provider hiccup, retrying"));
        t.apply(&delta("second part."));
        assert_eq!(
            kinds(&t),
            vec!["user:hi", "notice:provider hiccup, retrying", "answer:First part, second part."]
        );
    }

    #[test]
    fn the_final_message_does_not_repeat_streamed_text() {
        let mut t = started();
        t.apply(&delta("The answer"));
        t.apply(&status(StatusKind::Warning, "slow"));
        t.apply(&AgentEvent::Message { message: Message::assistant("The answer") });
        t.end_turn("The answer", false, None);
        let answers = kinds(&t).iter().filter(|k| k.starts_with("answer:")).count();
        assert_eq!(answers, 1);
        assert!(!t.streaming());
    }

    #[test]
    fn a_message_without_streaming_is_shown_once() {
        let mut t = started();
        t.apply(&AgentEvent::Message { message: Message::assistant("whole") });
        t.end_turn("whole", false, None);
        assert_eq!(kinds(&t), vec!["user:hi", "answer:whole"]);
    }

    #[test]
    fn streaming_off_falls_back_to_the_final_text() {
        let mut t = started();
        t.end_turn("final only", false, None);
        assert_eq!(kinds(&t), vec!["user:hi", "answer:final only"]);
    }

    #[test]
    fn tools_split_answer_pieces() {
        let mut t = started();
        t.apply(&delta("Let me look."));
        t.apply(&AgentEvent::ToolStart {
            call_id: "c1".into(),
            name: "read_file".into(),
            args: json!({"path": "a"}),
        });
        t.apply(&AgentEvent::ToolComplete {
            call_id: "c1".into(),
            name: "read_file".into(),
            args: json!({"path": "a"}),
            result: r#"{"content": "x", "total_lines": 1}"#.into(),
            seconds: 0.2,
        });
        t.apply(&AgentEvent::Step { iteration: 2 });
        t.apply(&delta("Done."));
        assert_eq!(kinds(&t), vec!["user:hi", "answer:Let me look.", "tool:read_file:Ok", "answer:Done."]);
        match &t.items()[2].kind {
            ItemKind::Tool(tool) => {
                assert_eq!(tool.preview, "a");
                assert_eq!(tool.summary, "Read 1 line");
                assert_eq!(tool.seconds, Some(0.2));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn failed_tools_and_progress_modes() {
        let mut t = started();
        t.apply(&AgentEvent::ToolStart {
            call_id: "c".into(),
            name: "terminal".into(),
            args: json!({"command": "x"}),
        });
        t.apply(&AgentEvent::ToolComplete {
            call_id: "c".into(),
            name: "terminal".into(),
            args: json!({}),
            result: r#"{"error": "denied"}"#.into(),
            seconds: 0.0,
        });
        assert_eq!(kinds(&t).last().unwrap(), "tool:terminal:Failed");

        let mut off = Transcript::new(ToolProgress::Off);
        off.apply(&AgentEvent::ToolStart { call_id: "c".into(), name: "terminal".into(), args: json!({}) });
        assert!(off.is_empty());

        let mut new = Transcript::new(ToolProgress::New);
        for id in ["a", "b", "c"] {
            new.apply(&AgentEvent::ToolStart {
                call_id: id.into(),
                name: "read_file".into(),
                args: json!({"path": id}),
            });
        }
        assert_eq!(new.items().len(), 1);
        match &new.items()[0].kind {
            ItemKind::Tool(tool) => assert_eq!(tool.count, 3),
            _ => unreachable!(),
        }
    }

    #[test]
    fn compression_notices_update_in_place_and_repeats_are_dropped() {
        let mut t = started();
        t.apply(&status(StatusKind::Compressing, "compressing context"));
        t.apply(&status(StatusKind::Compressed, "compressed 40 → 12 messages"));
        t.apply(&status(StatusKind::Retry, "again"));
        t.apply(&status(StatusKind::Retry, "again"));
        assert_eq!(kinds(&t), vec!["user:hi", "notice:compressed 40 → 12 messages", "notice:again"]);
    }

    #[test]
    fn title_is_not_a_transcript_notice() {
        let mut t = started();
        t.apply(&status(StatusKind::Title, "A title"));
        assert_eq!(kinds(&t), vec!["user:hi"]);
    }

    #[test]
    fn reasoning_streams_then_answer() {
        let mut t = started();
        t.apply(&AgentEvent::Reasoning { text: "think".into() });
        t.apply(&AgentEvent::Reasoning { text: "ing".into() });
        t.apply(&delta("answer"));
        assert_eq!(kinds(&t), vec!["user:hi", "reasoning:thinking", "answer:answer"]);
        assert!(matches!(t.items()[1].kind, ItemKind::Reasoning { streaming: false, .. }));
    }

    #[test]
    fn subagent_lines_update_in_place() {
        let mut t = started();
        t.apply(&AgentEvent::Subagent {
            event: SubagentEvent::Start,
            payload: json!({"index": 0, "status": "goal"}),
        });
        t.apply(&AgentEvent::Subagent {
            event: SubagentEvent::Tool,
            payload: json!({"index": 0, "tool": "read_file", "args": "x"}),
        });
        assert_eq!(t.subagent_counts(), (1, 1));
        t.apply(&AgentEvent::Subagent {
            event: SubagentEvent::Complete,
            payload: json!({"index": 0, "status": "completed"}),
        });
        assert_eq!(kinds(&t), vec!["user:hi", "sub:subagent 1: completed"]);
        assert_eq!(t.subagent_counts(), (0, 1));
    }

    #[test]
    fn interrupted_and_failed_turns() {
        let mut t = started();
        t.apply(&AgentEvent::ToolStart { call_id: "c".into(), name: "terminal".into(), args: json!({}) });
        t.apply(&delta(""));
        t.end_turn("", true, None);
        assert_eq!(kinds(&t), vec!["user:hi", "tool:terminal:Failed", "interrupted"]);
        let mut t = started();
        t.end_turn("", false, Some("provider down"));
        assert_eq!(kinds(&t), vec!["user:hi", "error:provider down"]);
    }

    #[test]
    fn history_loads_messages_and_tools() {
        let mut call = Message::assistant("");
        call.tool_calls.push(clite_core::ToolCall {
            id: "1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"f.rs"}"#.into(),
            cut_off: false,
        });
        let msgs = vec![
            Message::user("q"),
            call,
            Message::tool_result("1", "read_file", r#"{"content":"a","total_lines":1}"#),
            Message::assistant("a"),
        ];
        let mut t = Transcript::default();
        t.load_history(&msgs);
        assert_eq!(kinds(&t), vec!["user:q", "tool:read_file:Ok", "answer:a"]);
        assert_eq!(t.last_answer(), Some("a"));
    }
}
