//! The TUI as a pure state machine.
//!
//! [`App::handle`] takes one input (a key, a paste, an agent event, a runtime reply…) and the
//! current time, updates the state, and returns the effects the driver must carry out
//! (start a turn, run a slash command, interrupt, answer a card, copy, quit). Nothing here
//! touches the terminal or the runtime, so every behaviour is testable with plain values.

pub mod agents;
pub mod completion;
pub mod composer;
pub mod dialogs;
pub mod pickers;
pub mod status;
pub mod tools;
pub mod transcript;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use clite_agent::{SlashAction, SlashResult, TodoItem, TurnOutcome};
use clite_core::{AgentEvent, ApprovalChoice, ApprovalRequest, ClarifyChoice, Message, StatusKind, Usage};
use clite_state::SessionInfo;

use crate::input::{Key, KeyCode, Mouse, MouseKind};
use completion::{CommandEntry, candidates, common_prefix, completion_text, parse_command};
use composer::{Composer, InputHistory};
use dialogs::{ApprovalCard, ClarifyCard, Dialog};
pub use pickers::{ModelChoices, ModelGroup};
use pickers::{PickItem, Picker, PickerKind, PickerOutcome, relative_time};
use status::StatusState;
use transcript::{ItemKind, Level, TodoLine, ToolProgress, Transcript};

/// How long a first Ctrl+C keeps the second one armed.
pub const EXIT_ARM: Duration = Duration::from_secs(2);
/// How long a flash message stays in the footer.
pub const FLASH: Duration = Duration::from_secs(3);
/// Lines one wheel notch scrolls.
pub const WHEEL_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyInputMode {
    /// A message sent during a turn waits for it to end.
    Queue,
    /// A message sent during a turn interrupts it, then runs.
    Interrupt,
}

impl BusyInputMode {
    pub fn parse(s: &str) -> Self {
        if s.trim().eq_ignore_ascii_case("interrupt") {
            BusyInputMode::Interrupt
        } else {
            BusyInputMode::Queue
        }
    }
}

/// The display settings the TUI reads once at start.
#[derive(Debug, Clone)]
pub struct UiConfig {
    pub show_reasoning: bool,
    pub tool_progress: ToolProgress,
    pub busy_input_mode: BusyInputMode,
    pub mouse: bool,
    /// The short answer to a message queued behind a running turn.
    pub busy_ack: clite_core::busy_ack::AckSettings,
}

impl Default for UiConfig {
    fn default() -> Self {
        UiConfig {
            show_reasoning: false,
            tool_progress: ToolProgress::All,
            busy_input_mode: BusyInputMode::Queue,
            mouse: true,
            busy_ack: clite_core::busy_ack::AckSettings::from_config(&clite_core::Config::default()),
        }
    }
}

/// A snapshot of the runtime, taken by the driver after anything that may change it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuntimeInfo {
    pub model: String,
    pub provider: String,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub home: String,
    /// The permission mode (`PermissionMode::as_str`).
    pub mode: String,
    pub context_used: u64,
    pub context_total: u64,
    pub usage: Usage,
    pub pending_images: usize,
}

#[derive(Debug, Clone)]
pub enum AppInput {
    Key(Key),
    Paste(String),
    Mouse(Mouse),
    Resize(u16, u16),
    /// Time passes (spinner, timers).
    Tick,
    /// An event of the turn started with id `turn_id`.
    Agent {
        turn_id: u64,
        event: AgentEvent,
    },
    /// The turn `turn_id` ended (Err: the runtime refused to start it).
    TurnDone {
        turn_id: u64,
        outcome: Result<TurnOutcome, String>,
    },
    /// A slash command finished. `history` is the conversation afterwards, for commands that
    /// change it.
    SlashDone {
        line: String,
        result: SlashResult,
        history: Option<Vec<Message>>,
    },
    Info(RuntimeInfo),
    /// A one-line warning from the runtime, shown in the transcript under `title`.
    Notice {
        title: String,
        text: String,
    },
    /// The conversation so far (at start, on resume).
    History(Vec<Message>),
    Approval {
        id: u64,
        request: ApprovalRequest,
    },
    Clarify {
        id: u64,
        question: String,
        choices: Vec<ClarifyChoice>,
    },
    /// Nobody waits for the answer to question `id` any more.
    Withdrawn {
        id: u64,
    },
    Models(ModelChoices),
    Sessions(Vec<SessionInfo>),
    Todos(Vec<TodoItem>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    SubmitTurn {
        turn_id: u64,
        text: String,
    },
    Slash(String),
    Interrupt,
    AnswerApproval {
        id: u64,
        choice: ApprovalChoice,
    },
    AnswerClarify {
        id: u64,
        answer: Option<String>,
    },
    Quit(i32),
    Copy(String),
    /// Copy what the selection covers on screen (the driver has the frame).
    CopySelection(crate::selection::Selection),
    RefreshInfo,
    LoadModels,
    LoadSessions,
    LoadTodos,
    SetMouse(bool),
    /// Repaint the whole screen (Ctrl+L).
    Redraw,
    /// Step to the next permission mode (Shift+Tab).
    CycleMode,
}

/// What the last frame measured: the renderer's report, so scrolling works in lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Metrics {
    pub total_lines: usize,
    pub viewport: usize,
}

/// Where the transcript viewport is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scroll {
    /// Glued to the newest line.
    Follow,
    /// The first visible line; new output does not move the view.
    Top(usize),
}

/// The running turn.
#[derive(Debug, Clone)]
pub struct Turn {
    pub turn_id: u64,
    pub started: Instant,
    pub first_token: Option<Instant>,
    pub usage: Usage,
    pub activity: String,
    pub interrupting: bool,
}

#[derive(Debug)]
pub struct App {
    pub ui: UiConfig,
    pub catalog: Vec<CommandEntry>,
    pub transcript: Transcript,
    /// The subagents of the running turn, for the agent panes.
    pub agents: agents::Agents,
    pub composer: Composer,
    pub history: InputHistory,
    pub status: StatusState,
    pub info: RuntimeInfo,
    pub turn: Option<Turn>,
    /// Id of the newest turn; events of older ones are dropped.
    pub turn_id: u64,
    pub queue: VecDeque<String>,
    /// Commands under way that change the conversation (or the model it goes to).
    pub changing: usize,
    /// What was typed behind such a command: it follows in the same order when that is done.
    pub held: VecDeque<String>,
    /// What the running (or last) turn was asked.
    pub current_text: String,
    pub dialogs: VecDeque<Dialog>,
    pub picker: Option<Picker>,
    /// What the open `/model` picker offers, for its second step.
    pub model_choices: Option<ModelChoices>,
    pub show_help: bool,
    /// Slash popup: the selected row, and whether Esc closed it for this draft.
    pub popup_selected: usize,
    pub popup_dismissed: bool,
    pub exit_armed: Option<Instant>,
    pub flash: Option<(String, Level, Instant)>,
    pub scroll: Scroll,
    pub metrics: Metrics,
    /// The clarify box's rows on screen, from the last frame, for clicks.
    pub clarify_rows: Vec<(u16, usize)>,
    pub size: (u16, u16),
    /// Slash commands sent to the runtime and not answered yet.
    pub slash_pending: usize,
    pub mouse: bool,
    /// The text being selected with the mouse, while the button is held.
    pub selection: Option<crate::selection::Selection>,
    pub now: Instant,
    /// Set whenever something visible changed; the driver clears it after a frame.
    pub dirty: bool,
    pub last_latency: Option<Duration>,
    pub last_ttft: Option<Duration>,
    pub last_usage: Usage,
    /// Title events of turns older than this belong to an earlier session.
    pub title_floor: u64,
}

impl App {
    pub fn new(ui: UiConfig, catalog: Vec<CommandEntry>, history: InputHistory, now: Instant) -> Self {
        let mouse = ui.mouse;
        App {
            transcript: Transcript::new(ui.tool_progress),
            agents: agents::Agents::default(),
            ui,
            catalog,
            composer: Composer::new(),
            history,
            status: StatusState::default(),
            info: RuntimeInfo::default(),
            turn: None,
            turn_id: 0,
            queue: VecDeque::new(),
            changing: 0,
            held: VecDeque::new(),
            current_text: String::new(),
            dialogs: VecDeque::new(),
            picker: None,
            model_choices: None,
            show_help: false,
            popup_selected: 0,
            popup_dismissed: false,
            exit_armed: None,
            flash: None,
            scroll: Scroll::Follow,
            metrics: Metrics::default(),
            clarify_rows: Vec::new(),
            size: (80, 24),
            slash_pending: 0,
            mouse,
            selection: None,
            now,
            dirty: true,
            last_latency: None,
            last_ttft: None,
            last_usage: Usage::default(),
            title_floor: 0,
        }
    }

    pub fn busy(&self) -> bool {
        self.turn.is_some()
    }

    /// The slash popup's candidates for the current draft (empty when closed).
    pub fn popup(&self) -> Vec<usize> {
        if self.popup_dismissed || !self.dialogs.is_empty() || self.picker.is_some() {
            return Vec::new();
        }
        candidates(&self.catalog, self.composer.text())
    }

    pub fn exit_is_armed(&self) -> bool {
        self.exit_armed.is_some_and(|t| self.now.duration_since(t) < EXIT_ARM)
    }

    pub fn flash_text(&self) -> Option<(&str, Level)> {
        self.flash
            .as_ref()
            .filter(|(_, _, t)| self.now.duration_since(*t) < FLASH)
            .map(|(s, l, _)| (s.as_str(), *l))
    }

    /// Lines of output below the viewport (when scrolled up).
    pub fn unseen_lines(&self) -> usize {
        match self.scroll {
            Scroll::Follow => 0,
            Scroll::Top(top) => self.metrics.total_lines.saturating_sub(top + self.metrics.viewport),
        }
    }

    /// The renderer's measurements of the frame just drawn.
    pub fn note_metrics(&mut self, m: Metrics) {
        self.metrics = m;
        if let Scroll::Top(top) = self.scroll {
            let max_top = m.total_lines.saturating_sub(m.viewport);
            if top >= max_top {
                self.scroll = Scroll::Follow;
            }
        }
    }

    fn flash(&mut self, text: impl Into<String>, level: Level) {
        self.flash = Some((text.into(), level, self.now));
    }

    /// The status bar's state, as of now.
    pub fn status_state(&self) -> StatusState {
        let mut s = self.status.clone();
        s.busy = self.busy();
        let (running, total) = self.transcript.subagent_counts();
        s.agents_total = total;
        let usage = match &self.turn {
            Some(turn) => {
                s.activity = turn.activity.clone();
                s.elapsed = Some(self.now.duration_since(turn.started));
                s.ttft = turn.first_token.map(|t| t.duration_since(turn.started));
                s.agents_running = running;
                &turn.usage
            }
            None => {
                s.activity = String::new();
                s.ttft = self.last_ttft;
                s.latency = self.last_latency;
                &self.last_usage
            }
        };
        s.input_tokens = usage.prompt_tokens();
        s.output_tokens = usage.output_tokens;
        s.cache_read_tokens = usage.cache_read_tokens;
        s.cache_write_tokens = usage.cache_write_tokens;
        s
    }

    /// Handle one input. Returns what the driver must do.
    pub fn handle(&mut self, input: AppInput, now: Instant) -> Vec<Effect> {
        self.now = now;
        let mut fx = Vec::new();
        match input {
            AppInput::Tick => {
                // Only a visible clock makes a tick worth a frame.
                if self.busy() || self.slash_pending > 0 || self.flash.is_some() || self.exit_armed.is_some()
                {
                    self.dirty = true;
                }
                if self.flash.as_ref().is_some_and(|(_, _, t)| now.duration_since(*t) >= FLASH) {
                    self.flash = None;
                }
                if self.exit_armed.is_some_and(|t| now.duration_since(t) >= EXIT_ARM) {
                    self.exit_armed = None;
                }
                return fx;
            }
            AppInput::Key(key) => self.key(key, &mut fx),
            AppInput::Paste(text) => self.paste(&text),
            AppInput::Mouse(m) => self.mouse_event(m, &mut fx),
            AppInput::Resize(w, h) => self.size = (w, h),
            AppInput::Agent { turn_id, event } => self.agent_event(turn_id, event),
            AppInput::TurnDone { turn_id, outcome } => self.turn_done(turn_id, outcome, &mut fx),
            AppInput::SlashDone { line, result, history } => self.slash_done(&line, result, history, &mut fx),
            AppInput::Info(info) => self.set_info(info),
            AppInput::History(messages) => {
                self.transcript.load_history(&messages);
                self.scroll = Scroll::Follow;
            }
            AppInput::Approval { id, request } => {
                let card = ApprovalCard::new(id, request, now);
                self.push_dialog(Dialog::Approval(card));
            }
            AppInput::Clarify { id, question, choices } => {
                let card = ClarifyCard::new(id, question, choices, now);
                self.push_dialog(Dialog::Clarify(card));
            }
            AppInput::Withdrawn { id } => self.withdraw(id),
            AppInput::Models(choices) => self.open_model_picker(choices),
            AppInput::Notice { title, text } => {
                self.transcript.push_system(&title, &text, Level::Warn);
                self.scroll = Scroll::Follow;
            }
            AppInput::Sessions(sessions) => self.open_session_picker(sessions),
            AppInput::Todos(todos) => {
                let lines: Vec<TodoLine> = todos
                    .into_iter()
                    .map(|t| TodoLine { id: t.id, content: t.content, status: t.status })
                    .collect();
                self.transcript.push(ItemKind::Todos(lines));
                self.scroll = Scroll::Follow;
            }
        }
        self.dirty = true;
        fx
    }

    fn push_dialog(&mut self, dialog: Dialog) {
        self.dialogs.push_back(dialog);
        self.exit_armed = None;
    }

    fn pop_dialog(&mut self) {
        self.dialogs.pop_front();
        self.clarify_rows.clear();
        // The next card's guard starts when it is shown, not when it was asked.
        if let Some(next) = self.dialogs.front_mut() {
            next.open(self.now);
        }
    }

    /// Take away a question nobody waits for any more: an answer would do nothing.
    fn withdraw(&mut self, id: u64) {
        match self.dialogs.iter().position(|d| d.id() == id) {
            Some(0) => self.pop_dialog(),
            Some(at) => drop(self.dialogs.remove(at)),
            None => return,
        }
        self.flash("A question went unanswered for too long and is gone", Level::Warn);
    }

    /// What waits, in the order it comes: first what follows the running turn, then what was
    /// typed behind a command.
    pub fn waiting(&self) -> impl Iterator<Item = &str> {
        self.queue.iter().chain(&self.held).map(String::as_str)
    }

    fn set_info(&mut self, info: RuntimeInfo) {
        if !self.info.mode.is_empty() && info.mode != self.info.mode {
            self.flash(format!("Mode: {} (Shift+Tab to change)", mode_label(&info.mode)), Level::Info);
        }
        let s = &mut self.status;
        s.model = info.model.clone();
        s.provider = info.provider.clone();
        s.session_id = info.session_id.clone();
        s.title = info.title.clone();
        s.cwd = info.cwd.clone();
        s.home = info.home.clone();
        s.mode = info.mode.clone();
        s.context_used = info.context_used;
        s.context_total = info.context_total;
        self.info = info;
    }

    // ---------------------------------------------------------------- keys

    fn key(&mut self, key: Key, fx: &mut Vec<Effect>) {
        if self.show_help {
            self.show_help = false;
            return;
        }
        if self.scroll_key(key) {
            return;
        }
        if !self.dialogs.is_empty() {
            self.dialog_key(key, fx);
            return;
        }
        if let Some(picker) = &mut self.picker {
            match picker.key(key) {
                Some(PickerOutcome::Close) => {
                    self.picker = None;
                    self.model_choices = None;
                }
                Some(PickerOutcome::Back) => self.picker = picker.parent.take().map(|p| *p),
                Some(PickerOutcome::Pick(value)) if picker.kind == PickerKind::Provider => {
                    let models = self.model_choices.as_ref().and_then(|c| c.model_picker(&value));
                    if let (Some(models), Some(providers)) = (models, self.picker.take()) {
                        self.picker = Some(models.under(providers));
                    }
                }
                Some(PickerOutcome::Pick(value)) => {
                    let kind = picker.kind;
                    self.picker = None;
                    self.model_choices = None;
                    let line = match kind {
                        PickerKind::Session => format!("/resume {value}"),
                        _ => format!("/model {value}"),
                    };
                    self.run_slash(line, fx);
                }
                None => {}
            }
            return;
        }

        // Anything but Ctrl+C disarms a pending exit.
        if !key.is_ctrl('c') {
            self.exit_armed = None;
        }
        let m = key.mods;
        match key.code {
            _ if key.is_ctrl('c') => self.ctrl_c(fx),
            _ if key.is_ctrl('d') => {
                if self.composer.is_empty() {
                    fx.push(Effect::Quit(0));
                } else {
                    self.composer.delete_forward();
                    self.draft_changed();
                }
            }
            _ if key.is_ctrl('t') => {
                self.ui.show_reasoning = !self.ui.show_reasoning;
                let state = if self.ui.show_reasoning { "shown" } else { "hidden" };
                self.flash(format!("Reasoning {state} (Ctrl+T)"), Level::Info);
            }
            _ if key.is_ctrl('y') => self.copy_last(fx),
            _ if key.is_ctrl('g') => {
                self.agents.hidden = !self.agents.hidden;
                let state = if self.agents.hidden { "hidden" } else { "shown" };
                self.flash(format!("Agent panes {state} (Ctrl+G)"), Level::Info);
            }
            _ if key.is_ctrl('l') => fx.push(Effect::Redraw),
            _ if key.is_ctrl('x') => {
                if let Some(dropped) = self.queue.pop_front().or_else(|| self.held.pop_front()) {
                    self.flash(
                        format!("Removed from the queue: {}", crate::text::truncate(&dropped, 40)),
                        Level::Info,
                    );
                }
            }
            _ if key.is_ctrl('q') => {
                let n = self.waiting().count();
                if n > 0 {
                    self.queue.clear();
                    self.held.clear();
                    self.flash(
                        format!("Cleared {n} queued message{}", if n == 1 { "" } else { "s" }),
                        Level::Info,
                    );
                }
            }
            _ if key.is_ctrl('j') => self.newline(),
            KeyCode::Esc => self.escape(fx),
            KeyCode::Enter if m.shift || m.alt => self.newline(),
            KeyCode::Enter => self.enter(m.ctrl, fx),
            KeyCode::Tab => self.tab(),
            KeyCode::BackTab => fx.push(Effect::CycleMode),
            KeyCode::Up | KeyCode::Down if !self.popup().is_empty() => {
                let n = self.popup().len();
                self.popup_selected = if key.code == KeyCode::Up {
                    if self.popup_selected == 0 { n - 1 } else { self.popup_selected - 1 }
                } else if self.popup_selected + 1 >= n {
                    0
                } else {
                    self.popup_selected + 1
                };
            }
            KeyCode::Up if !m.ctrl && !m.alt => {
                if !(self.composer.on_first_line() && self.history_up()) {
                    self.composer.move_vertical(false);
                }
            }
            KeyCode::Down if !m.ctrl && !m.alt => {
                if !(self.composer.on_last_line() && self.history_down()) {
                    self.composer.move_vertical(true);
                }
            }
            KeyCode::Char('?') if !m.ctrl && !m.alt && self.composer.is_empty() => self.show_help = true,
            _ => {
                if let Some(composer::Edit::Changed) = self.composer.edit_key(key) {
                    self.draft_changed();
                }
            }
        }
    }

    /// Keys that scroll the transcript, whatever has focus.
    fn scroll_key(&mut self, key: Key) -> bool {
        let page = self.metrics.viewport.saturating_sub(2).max(1);
        let m = key.mods;
        let free = self.composer.is_empty() && self.picker.is_none() && self.dialogs.is_empty();
        match key.code {
            KeyCode::PageUp => self.scroll_up(page),
            KeyCode::PageDown => self.scroll_down(page),
            KeyCode::Up if m.shift && !m.ctrl && !m.alt => self.scroll_up(1),
            KeyCode::Down if m.shift && !m.ctrl && !m.alt => self.scroll_down(1),
            KeyCode::Home if m.ctrl && free => self.scroll = Scroll::Top(0),
            KeyCode::End if m.ctrl && free => self.scroll = Scroll::Follow,
            _ => return false,
        }
        true
    }

    pub fn scroll_up(&mut self, lines: usize) {
        let max_top = self.metrics.total_lines.saturating_sub(self.metrics.viewport);
        if max_top == 0 {
            return;
        }
        let top = match self.scroll {
            Scroll::Follow => max_top,
            Scroll::Top(t) => t.min(max_top),
        };
        self.scroll = Scroll::Top(top.saturating_sub(lines));
    }

    pub fn scroll_down(&mut self, lines: usize) {
        if let Scroll::Top(t) = self.scroll {
            let max_top = self.metrics.total_lines.saturating_sub(self.metrics.viewport);
            let top = t + lines;
            self.scroll = if top >= max_top { Scroll::Follow } else { Scroll::Top(top) };
        }
    }

    fn mouse_event(&mut self, m: Mouse, fx: &mut Vec<Effect>) {
        match m.kind {
            MouseKind::ScrollUp => self.scroll_up(WHEEL_LINES),
            MouseKind::ScrollDown => self.scroll_down(WHEEL_LINES),
            MouseKind::Press => {
                if self.click_clarify(m, fx) {
                    return;
                }
                self.selection = Some(crate::selection::Selection::at(m.x, m.y));
                self.dirty = true;
            }
            MouseKind::Drag => {
                if let Some(sel) = &mut self.selection {
                    sel.head = (m.x, m.y);
                    self.dirty = true;
                }
            }
            MouseKind::Release => {
                if let Some(mut sel) = self.selection.take() {
                    sel.head = (m.x, m.y);
                    if !sel.is_empty() {
                        fx.push(Effect::CopySelection(sel));
                    }
                    self.dirty = true;
                }
            }
            MouseKind::Other => {}
        }
    }

    /// A press on a row of the clarify box: `true` when it landed on one.
    fn click_clarify(&mut self, m: Mouse, fx: &mut Vec<Effect>) -> bool {
        let Some(&(_, row)) = self.clarify_rows.iter().find(|(y, _)| *y == m.y) else { return false };
        let now = self.now;
        let Some(Dialog::Clarify(card)) = self.dialogs.front_mut() else { return false };
        let id = card.id;
        if let Some(answer) = card.click(row, now) {
            fx.push(Effect::AnswerClarify { id, answer });
            self.pop_dialog();
        }
        self.dirty = true;
        true
    }

    /// Where the last frame drew the clarify box's rows: (screen row, box row).
    pub fn note_clarify_rows(&mut self, rows: Vec<(u16, usize)>) {
        self.clarify_rows = rows;
    }

    /// The driver copied a selection of `chars` characters.
    pub fn note_copied(&mut self, chars: usize) {
        if chars == 0 {
            self.flash("Nothing to copy there", Level::Warn);
        } else {
            self.flash(format!("Copied {chars} characters"), Level::Success);
        }
        self.dirty = true;
    }

    fn dialog_key(&mut self, key: Key, fx: &mut Vec<Effect>) {
        let now = self.now;
        let Some(front) = self.dialogs.front_mut() else { return };
        match front {
            // Shift+Tab switches the mode on a card too: the card waits for its answer, and
            // the calls after it follow the new mode.
            Dialog::Approval(_) if key.code == KeyCode::BackTab => fx.push(Effect::CycleMode),
            Dialog::Approval(card) => {
                if let Some(choice) = card.key(key, now) {
                    let id = card.id;
                    let command = card.request.command.clone();
                    fx.push(Effect::AnswerApproval { id, choice });
                    self.pop_dialog();
                    if choice == ApprovalChoice::Deny {
                        self.flash(format!("Denied: {}", crate::text::truncate(&command, 50)), Level::Warn);
                    }
                }
            }
            Dialog::Clarify(card) => {
                if let Some(answer) = card.key(key, now) {
                    fx.push(Effect::AnswerClarify { id: card.id, answer });
                    self.pop_dialog();
                }
            }
        }
    }

    fn interrupt(&mut self, fx: &mut Vec<Effect>) {
        if let Some(turn) = &mut self.turn
            && !turn.interrupting
        {
            turn.interrupting = true;
            turn.activity = "interrupting".into();
            fx.push(Effect::Interrupt);
        }
        // A turn being stopped must not stay parked on a card: refuse what it was asking.
        while let Some(d) = self.dialogs.pop_front() {
            fx.push(match d {
                Dialog::Approval(c) => Effect::AnswerApproval { id: c.id, choice: ApprovalChoice::Deny },
                Dialog::Clarify(c) => Effect::AnswerClarify { id: c.id, answer: None },
            });
        }
    }

    fn ctrl_c(&mut self, fx: &mut Vec<Effect>) {
        if !self.composer.is_empty() {
            self.composer.clear();
            self.history.reset();
            self.draft_changed();
            self.exit_armed = None;
            return;
        }
        if self.exit_is_armed() {
            fx.push(Effect::Quit(0));
            return;
        }
        self.interrupt(fx);
        self.exit_armed = Some(self.now);
    }

    fn escape(&mut self, fx: &mut Vec<Effect>) {
        if !self.popup().is_empty() {
            self.popup_dismissed = true;
            return;
        }
        if self.busy() {
            self.interrupt(fx);
            return;
        }
        if self.scroll != Scroll::Follow {
            self.scroll = Scroll::Follow;
        }
    }

    fn newline(&mut self) {
        self.composer.insert("\n");
        self.draft_changed();
    }

    fn draft_changed(&mut self) {
        self.popup_selected = 0;
        self.popup_dismissed = false;
    }

    fn history_up(&mut self) -> bool {
        match self.history.up(self.composer.text()) {
            Some(text) => {
                self.composer.set(text);
                self.popup_dismissed = true;
                true
            }
            None => false,
        }
    }

    fn history_down(&mut self) -> bool {
        if !self.history.browsing() {
            return false;
        }
        match self.history.down() {
            Some(text) => {
                self.composer.set(text);
                self.popup_dismissed = true;
                true
            }
            None => false,
        }
    }

    fn tab(&mut self) {
        let cands = self.popup();
        if cands.is_empty() {
            return;
        }
        let pick = if cands.len() == 1 {
            Some(cands[0])
        } else {
            // Two or more names start with what is typed: first extend to what they share.
            let typed = self.composer.text().trim_start_matches('/').to_ascii_lowercase();
            let named: Vec<usize> = cands
                .iter()
                .copied()
                .filter(|i| self.catalog[*i].name.to_ascii_lowercase().starts_with(&typed))
                .collect();
            let prefix = common_prefix(&self.catalog, &named);
            if named.len() > 1 && prefix.len() > typed.len() && self.popup_selected == 0 {
                self.composer.set(format!("/{prefix}"));
                return;
            }
            cands.get(self.popup_selected).copied()
        };
        if let Some(i) = pick {
            self.composer.set(completion_text(&self.catalog[i]));
            self.popup_selected = 0;
        }
    }

    fn enter(&mut self, ctrl: bool, fx: &mut Vec<Effect>) {
        // Enter with the menu open runs (or completes to) the highlighted command.
        let cands = self.popup();
        if !cands.is_empty() && !ctrl {
            let typed = self.composer.text().trim().trim_start_matches('/').to_string();
            let exact = self.catalog.iter().any(|c| c.matches(&typed));
            let selected = cands[self.popup_selected.min(cands.len() - 1)];
            if !exact || self.popup_selected > 0 {
                let entry = &self.catalog[selected];
                if entry.args_hint.starts_with('<') {
                    // It needs an argument: complete it and wait for the argument.
                    self.composer.set(completion_text(entry));
                    self.popup_selected = 0;
                    return;
                }
                self.composer.set(format!("/{}", entry.name));
            }
        }
        // A trailing backslash continues the line, as in a shell.
        if !ctrl
            && self.composer.text().ends_with('\\')
            && self.composer.caret() == self.composer.text().len()
        {
            let mut text = self.composer.text().to_string();
            text.pop();
            text.push('\n');
            self.composer.set(text);
            return;
        }
        let text = self.composer.text().to_string();
        if text.trim().is_empty() {
            return;
        }
        self.composer.clear();
        self.draft_changed();
        self.history.push(&text);
        self.submit(text, fx);
    }

    /// Submit what the user wrote: a command, or a message (queued while a turn runs).
    pub fn submit(&mut self, text: String, fx: &mut Vec<Effect>) {
        self.scroll = Scroll::Follow;
        let command = parse_command(&text);
        if self.changing > 0 && !command.as_ref().is_some_and(|(name, _)| self.runs_beside(name)) {
            // It is meant for the conversation as the command leaves it.
            self.held.push_back(text);
            return;
        }
        match command {
            Some((name, args)) => self.command(&name, &args, text.trim().to_string(), fx),
            None => self.send_message(text, fx),
        }
    }

    /// Whether a command may run at any time, beside a turn or another command.
    fn runs_beside(&self, name: &str) -> bool {
        self.entry(name).is_some_and(|e| e.busy_allowed)
    }

    fn send_message(&mut self, text: String, fx: &mut Vec<Effect>) {
        if self.busy() {
            if self.ui.busy_input_mode == BusyInputMode::Queue
                && let Some(ack) = clite_core::busy_ack::compose(
                    &self.ui.busy_ack,
                    &self.current_text,
                    &text,
                    self.queue.len(),
                    clite_core::busy_ack::seed(),
                )
            {
                self.transcript.push_notice(Level::Info, &ack);
            }
            self.queue.push_back(text);
            if self.ui.busy_input_mode == BusyInputMode::Interrupt {
                self.interrupt(fx);
            }
            return;
        }
        self.start_turn(text, fx);
    }

    fn start_turn(&mut self, text: String, fx: &mut Vec<Effect>) {
        self.turn_id += 1;
        self.current_text = text.clone();
        self.transcript.push_user(&text);
        self.transcript.begin_turn();
        self.agents.clear();
        self.turn = Some(Turn {
            turn_id: self.turn_id,
            started: self.now,
            first_token: None,
            usage: Usage::default(),
            activity: "thinking".into(),
            interrupting: false,
        });
        self.scroll = Scroll::Follow;
        fx.push(Effect::SubmitTurn { turn_id: self.turn_id, text });
    }

    fn entry(&self, name: &str) -> Option<&CommandEntry> {
        self.catalog.iter().find(|c| c.matches(name))
    }

    /// A slash command. The few the TUI answers itself are handled here; every other goes to
    /// the runtime, which also refuses, in a plain sentence, what may not run during a turn.
    fn command(&mut self, name: &str, args: &str, line: String, fx: &mut Vec<Effect>) {
        let canonical = self.entry(name).map(|e| e.name.clone()).unwrap_or_else(|| name.to_string());
        let may_run = !self.busy() || self.runs_beside(name);
        match canonical.as_str() {
            "help" if args.is_empty() => self.show_help = true,
            "quit" => fx.push(Effect::Quit(0)),
            "mouse" => {
                self.mouse = !self.mouse;
                fx.push(Effect::SetMouse(self.mouse));
                let text = if self.mouse {
                    "Mouse capture on: the wheel scrolls the transcript (/mouse to select text)"
                } else {
                    "Mouse capture off: drag to select text; PgUp/PgDn scroll"
                };
                self.flash(text, Level::Info);
            }
            "tasks" if args.is_empty() => fx.push(Effect::LoadTodos),
            "model" if args.is_empty() && may_run => fx.push(Effect::LoadModels),
            "sessions" | "resume" if args.is_empty() && may_run => fx.push(Effect::LoadSessions),
            _ => self.run_slash(line, fx),
        }
    }

    fn run_slash(&mut self, line: String, fx: &mut Vec<Effect>) {
        self.slash_pending += 1;
        self.changing += usize::from(self.changes(&line));
        fx.push(Effect::Slash(line));
    }

    fn changes(&self, line: &str) -> bool {
        !parse_command(line).is_some_and(|(name, _)| self.runs_beside(&name))
    }

    fn copy_last(&mut self, fx: &mut Vec<Effect>) {
        match self.transcript.last_answer() {
            Some(text) => {
                let n = text.chars().count();
                fx.push(Effect::Copy(text.to_string()));
                self.flash(format!("Copied the last answer ({n} characters)"), Level::Success);
            }
            None => self.flash("Nothing to copy yet", Level::Warn),
        }
    }

    fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(Dialog::Clarify(card)) = self.dialogs.front_mut() {
            card.paste(&text);
            return;
        }
        if !self.dialogs.is_empty() {
            // A paste never answers a card.
            return;
        }
        if let Some(picker) = &mut self.picker {
            picker.paste(&text);
            return;
        }
        self.exit_armed = None;
        self.composer.insert(&crate::text::sanitize(&text));
        self.draft_changed();
    }

    // ---------------------------------------------------------------- runtime

    fn agent_event(&mut self, turn_id: u64, event: AgentEvent) {
        if let AgentEvent::Status { kind: StatusKind::Title, text } = &event {
            // The title is the status bar's, not a transcript event. It may come after its
            // turn ended (it is made in the background), but never from before /new or /resume.
            if turn_id >= self.title_floor {
                self.status.title = text.trim().to_string();
            }
            return;
        }
        if turn_id != self.turn_id {
            // A background subagent started in an earlier turn still feeds its pane.
            if turn_id >= self.title_floor
                && let AgentEvent::Subagent { event: sub, payload } = &event
                && payload.get("background").and_then(serde_json::Value::as_bool) == Some(true)
            {
                self.agents.apply(*sub, payload, self.now);
            }
            return;
        }
        let now = self.now;
        if let Some(turn) = &mut self.turn {
            match &event {
                AgentEvent::Delta { text } if !text.is_empty() => {
                    turn.first_token.get_or_insert(now);
                    if !turn.interrupting {
                        turn.activity = "answering".into();
                    }
                }
                AgentEvent::Reasoning { text } if !text.is_empty() => {
                    turn.first_token.get_or_insert(now);
                    if !turn.interrupting {
                        turn.activity = "thinking".into();
                    }
                }
                AgentEvent::ToolStart { name, .. } => {
                    turn.first_token.get_or_insert(now);
                    if !turn.interrupting {
                        turn.activity = format!("running {name}");
                    }
                }
                AgentEvent::ToolComplete { .. } | AgentEvent::Step { .. } if !turn.interrupting => {
                    turn.activity = "thinking".into()
                }
                AgentEvent::Usage { usage, .. } => turn.usage.add(usage),
                AgentEvent::Status { kind, .. } if !turn.interrupting => match kind {
                    StatusKind::Retry => turn.activity = "retrying".into(),
                    StatusKind::Compressing => turn.activity = "compressing".into(),
                    StatusKind::Fallback => turn.activity = "switching model".into(),
                    _ => {}
                },
                _ => {}
            }
        }
        if let AgentEvent::Subagent { event: sub, payload } = &event {
            self.agents.apply(*sub, payload, now);
        }
        self.transcript.apply(&event);
    }

    fn turn_done(&mut self, turn_id: u64, outcome: Result<TurnOutcome, String>, fx: &mut Vec<Effect>) {
        if turn_id != self.turn_id {
            return;
        }
        let Some(turn) = self.turn.take() else { return };
        self.agents.end_turn(self.now);
        match outcome {
            Ok(o) => {
                self.transcript.end_turn(&o.final_text, o.interrupted, o.error.as_deref());
                self.last_usage = if turn.usage == Usage::default() { o.usage } else { turn.usage };
                // It came too late for the turn, so it is what the user says next.
                o.unread.into_iter().rev().for_each(|text| self.queue.push_front(text));
            }
            Err(e) => {
                self.transcript.end_turn("", false, Some(&e));
                self.last_usage = Usage::default();
            }
        }
        self.last_latency = Some(self.now.duration_since(turn.started));
        self.last_ttft = turn.first_token.map(|t| t.duration_since(turn.started));
        fx.push(Effect::RefreshInfo);
        self.next_turn(fx);
    }

    /// Run the message that waits next, unless something else is under way.
    fn next_turn(&mut self, fx: &mut Vec<Effect>) {
        if !self.busy()
            && self.changing == 0
            && let Some(next) = self.queue.pop_front()
        {
            self.start_turn(next, fx);
        }
    }

    fn slash_done(
        &mut self,
        line: &str,
        result: SlashResult,
        history: Option<Vec<Message>>,
        fx: &mut Vec<Effect>,
    ) {
        self.slash_pending = self.slash_pending.saturating_sub(1);
        self.changing = self.changing.saturating_sub(usize::from(self.changes(line)));
        self.apply_slash(line, result, history, fx);
        if self.changing == 0 {
            self.next_turn(fx);
            // Another command among them holds back again what is behind it.
            for text in std::mem::take(&mut self.held) {
                self.submit(text, fx);
            }
        }
    }

    fn apply_slash(
        &mut self,
        line: &str,
        result: SlashResult,
        history: Option<Vec<Message>>,
        fx: &mut Vec<Effect>,
    ) {
        fx.push(Effect::RefreshInfo);
        let name = parse_command(line).map(|(n, _)| n).unwrap_or_default();
        let name = self.entry(&name).map(|e| e.name.clone()).unwrap_or(name);
        let level = if result.is_error { Level::Error } else { Level::Info };
        if let Some(level) = result.data.get("tool_progress").and_then(|v| v.as_str()) {
            self.transcript.tool_progress = ToolProgress::parse(level);
        }
        if !result.is_error
            && name == "title"
            && let Some(t) = result.data.get("title").and_then(|v| v.as_str())
        {
            self.status.title = t.to_string();
        }
        let text = result.text.trim().to_string();
        let session_id = result.data.get("session_id").and_then(|v| v.as_str()).map(str::to_string);
        match result.action {
            Some(SlashAction::NewSession) => {
                // The old conversation and its title go at once, before the info refresh.
                self.transcript.clear();
                self.status.title.clear();
                self.title_floor = self.turn_id + 1;
                self.forget_last_turn();
                if let Some(id) = session_id {
                    self.status.session_id = id;
                }
                self.queue.clear();
                self.scroll = Scroll::Follow;
                if !text.is_empty() {
                    self.transcript.push_notice(Level::Success, &text);
                }
            }
            Some(SlashAction::Resumed) => {
                if let Some(h) = history {
                    self.transcript.load_history(&h);
                }
                self.status.title.clear();
                self.title_floor = self.turn_id + 1;
                self.forget_last_turn();
                if let Some(id) = session_id {
                    self.status.session_id = id;
                }
                self.scroll = Scroll::Follow;
                if !text.is_empty() {
                    self.transcript.push_notice(Level::Success, &text);
                }
            }
            Some(SlashAction::Quit) => fx.push(Effect::Quit(0)),
            Some(SlashAction::Clipboard(t)) => {
                let n = t.chars().count();
                fx.push(Effect::Copy(t));
                self.flash(format!("Copied the last answer ({n} characters)"), Level::Success);
            }
            Some(SlashAction::Stop) => self.interrupt(fx),
            Some(SlashAction::Queue(t)) => {
                self.queue.push_back(t);
                self.next_turn(fx);
            }
            Some(SlashAction::Clear) => {
                self.transcript.clear();
                self.scroll = Scroll::Follow;
                fx.push(Effect::Redraw);
            }
            Some(SlashAction::Submit(t)) => {
                // /retry: the last exchange is gone; show the conversation without it, then run.
                if let Some(h) = history {
                    self.transcript.load_history(&h);
                }
                self.send_message(t, fx);
            }
            None => {
                if let (Some(h), false) = (history, result.is_error)
                    && matches!(name.as_str(), "undo" | "compress" | "rollback")
                {
                    self.transcript.load_history(&h);
                    if !text.is_empty() {
                        self.transcript.push_notice(Level::Success, &text);
                    }
                    self.scroll = Scroll::Follow;
                    return;
                }
                if !text.is_empty() {
                    self.transcript.push_system(&format!("/{name}"), &text, level);
                    self.scroll = Scroll::Follow;
                }
            }
        }
    }

    /// The status bar's last-turn figures belong to the session that ran it.
    fn forget_last_turn(&mut self) {
        self.last_usage = Usage::default();
        self.last_latency = None;
        self.last_ttft = None;
    }

    /// `/model`: the providers first when more than one is ready, else the models at once.
    fn open_model_picker(&mut self, choices: ModelChoices) {
        let picker = match choices.ready_groups() {
            0 => {
                self.transcript.push_system(
                    "/model",
                    "No models are listed for this provider. Switch with /model <name>.",
                    Level::Warn,
                );
                return;
            }
            1 => {
                let only = choices.groups.iter().find(|g| !g.models.is_empty()).map(|g| g.provider.clone());
                only.and_then(|p| choices.model_picker(&p))
            }
            _ => Some(choices.provider_picker()),
        };
        self.picker = picker;
        self.model_choices = Some(choices);
    }

    fn open_session_picker(&mut self, sessions: Vec<SessionInfo>) {
        if sessions.is_empty() {
            self.transcript.push_system("/sessions", "No saved sessions yet.", Level::Info);
            return;
        }
        let now = chrono::Utc::now().timestamp() as f64;
        let current = self.status.session_id.clone();
        let items = sessions
            .into_iter()
            .map(|s| {
                let title =
                    if s.title.trim().is_empty() { "(untitled)".to_string() } else { s.title.clone() };
                let msgs = format!("{} msg{}", s.message_count, if s.message_count == 1 { "" } else { "s" });
                PickItem {
                    label: title,
                    detail: format!(
                        "{} · {} · #{}",
                        relative_time(s.updated_at, now),
                        msgs,
                        status::short_id(&s.id)
                    ),
                    current: s.id == current,
                    value: s.id,
                }
            })
            .collect();
        self.picker = Some(Picker::new(PickerKind::Session, "Resume a session", items));
    }
}

/// The catalog the TUI offers: the runtime's commands plus its own.
pub fn default_catalog() -> Vec<CommandEntry> {
    let runtime = clite_agent::Runtime::slash_commands()
        .iter()
        .map(|c| CommandEntry {
            name: c.name.to_string(),
            aliases: c.aliases.iter().map(|a| a.to_string()).collect(),
            args_hint: c.args_hint.to_string(),
            help: c.help.to_string(),
            busy_allowed: c.busy_allowed,
            client: false,
        })
        .collect();
    completion::merge_catalog(runtime)
}

#[cfg(test)]
mod tests;

/// How a permission mode reads in a flash message.
fn mode_label(mode: &str) -> &str {
    match mode {
        "accept-edits" => "accept edits",
        "plan" => "plan (read only)",
        "auto" => "auto (reviewed)",
        "bypass" => "bypass (nothing asked)",
        other => other,
    }
}
