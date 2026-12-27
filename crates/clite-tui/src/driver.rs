//! The thin, impure shell around [`App`]: terminal setup, input, the runtime's tasks, and
//! drawing at a capped frame rate when something changed.

use std::collections::HashMap;
use std::io::{BufWriter, IsTerminal, Stdout, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clite_agent::Runtime;
use clite_core::events::with_events;
use clite_core::process::stop_requested;
use clite_core::{ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice, EventSink, async_trait};
use crossterm::{cursor, execute, queue, style, terminal};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::{mpsc, oneshot};

use crate::app::{App, AppInput, Effect, RuntimeInfo};
use crate::input::{InputEvent, Parser};
use crate::render::{PlacedLink, Renderer};
use crate::theme::Theme;

/// At most this many frames a second.
const FRAME: Duration = Duration::from_millis(16);
/// Spinner and timers.
const TICK: Duration = Duration::from_millis(90);
/// A lone ESC is a key only after this long without the rest of a sequence.
#[cfg(unix)]
const ESC_TIMEOUT: Duration = Duration::from_millis(25);
/// How often an idle UI looks for a title made in the background.
const TITLE_POLL: Duration = Duration::from_secs(1);

type Tx = mpsc::UnboundedSender<AppInput>;

enum Answer {
    Choice(ApprovalChoice),
    Text(Option<String>),
}

/// Forwards the runtime's questions to the App and waits for the card's answer.
pub struct TuiApprover {
    tx: Tx,
    next: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
}

impl TuiApprover {
    pub fn new(tx: Tx) -> Self {
        TuiApprover { tx, next: AtomicU64::new(1), waiting: Mutex::new(HashMap::new()) }
    }

    /// Show a question and wait for its answer; `None` when there will be none.
    async fn ask(&self, make: impl FnOnce(u64) -> AppInput) -> Option<Answer> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        let _asked = Asked { approver: self, id };
        self.tx.send(make(id)).ok()?;
        rx.await.ok()
    }

    fn answer(&self, id: u64, answer: Answer) {
        if let Some(tx) = self.waiting.lock().unwrap().remove(&id) {
            let _ = tx.send(answer);
        }
    }
}

/// A question on the screen. Whoever asked may stop waiting (a timeout, a turn that ends): then
/// it is taken away, rather than left there for an answer that does nothing.
struct Asked<'a> {
    approver: &'a TuiApprover,
    id: u64,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if self.approver.waiting.lock().unwrap().remove(&self.id).is_some() {
            let _ = self.approver.tx.send(AppInput::Withdrawn { id: self.id });
        }
    }
}

#[async_trait]
impl Approver for TuiApprover {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        match self.ask(|id| AppInput::Approval { id, request }).await {
            Some(Answer::Choice(c)) => c,
            // The UI went away or answered something else: never a yes.
            _ => ApprovalChoice::Deny,
        }
    }

    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        match self.ask(|id| AppInput::Clarify { id, question, choices }).await {
            Some(Answer::Text(t)) => t,
            _ => None,
        }
    }
}

/// A snapshot of what the status bar shows.
pub fn runtime_info(rt: &Runtime) -> RuntimeInfo {
    let ctx = rt.context_usage();
    RuntimeInfo {
        model: rt.model(),
        provider: rt.provider(),
        session_id: rt.session_id(),
        title: rt.title(),
        cwd: rt.cwd().display().to_string(),
        home: std::env::var("HOME").unwrap_or_default(),
        mode: rt.mode().as_str().to_string(),
        context_used: ctx.used_tokens,
        context_total: ctx.window_tokens,
        usage: rt.usage(),
        pending_images: rt.pending_image_count(),
    }
}

// ---------------------------------------------------------------- terminal

type Backend = CrosstermBackend<BufWriter<Stdout>>;

/// Enters the alternate screen and the input modes; leaves them on drop (and on panic).
struct TermGuard {
    mouse: bool,
}

const KITTY_PUSH: &str = "\x1b[>1u";
const KITTY_POP: &str = "\x1b[<u";
const MODIFY_OTHER_KEYS_ON: &str = "\x1b[>4;1m";
const MODIFY_OTHER_KEYS_OFF: &str = "\x1b[>4m";
const PASTE_ON: &str = "\x1b[?2004h";
const PASTE_OFF: &str = "\x1b[?2004l";
// 1002 reports drags as well as clicks, so the TUI can select text itself. Unix only: Windows
// goes through crossterm (see `mouse_on`).
#[cfg(unix)]
const MOUSE_ON: &str = "\x1b[?1002h\x1b[?1006h";
#[cfg(unix)]
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
const SYNC_BEGIN: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";

fn restore_terminal(mouse: bool) {
    let mut out = std::io::stdout();
    let mut seq = String::new();
    if mouse {
        mouse_off(&mut out, &mut seq);
    }
    seq.push_str(PASTE_OFF);
    seq.push_str(MODIFY_OTHER_KEYS_OFF);
    seq.push_str(KITTY_POP);
    let _ = out.write_all(seq.as_bytes());
    let _ = execute!(out, cursor::Show, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    let _ = out.flush();
}

impl TermGuard {
    fn enter(mouse: bool) -> anyhow::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = TermGuard { mouse };
        let mut out = std::io::stdout();
        execute!(out, terminal::EnterAlternateScreen, terminal::Clear(terminal::ClearType::All))?;
        let mut seq = String::from(KITTY_PUSH);
        seq.push_str(MODIFY_OTHER_KEYS_ON);
        seq.push_str(PASTE_ON);
        if mouse {
            mouse_on(&mut out, &mut seq);
        }
        out.write_all(seq.as_bytes())?;
        out.flush()?;
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal(true);
            prev(info);
        }));
        Ok(guard)
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        restore_terminal(self.mouse);
    }
}

fn set_mouse(on: bool) {
    let mut out = std::io::stdout();
    let mut seq = String::new();
    if on {
        mouse_on(&mut out, &mut seq);
    } else {
        mouse_off(&mut out, &mut seq);
    }
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

// On unix the input is read raw from the tty, so the escape sequences are all it takes. On
// Windows crossterm reads console records, and only its own call turns mouse records on.
#[cfg(unix)]
fn mouse_on(_out: &mut Stdout, seq: &mut String) {
    seq.push_str(MOUSE_ON);
}

#[cfg(unix)]
fn mouse_off(_out: &mut Stdout, seq: &mut String) {
    seq.push_str(MOUSE_OFF);
}

#[cfg(not(unix))]
fn mouse_on(out: &mut Stdout, _seq: &mut String) {
    let _ = execute!(out, crossterm::event::EnableMouseCapture);
}

#[cfg(not(unix))]
fn mouse_off(out: &mut Stdout, _seq: &mut String) {
    let _ = execute!(out, crossterm::event::DisableMouseCapture);
}

/// Re-print each link's text wrapped in OSC 8, over what the frame drew, so the terminal makes
/// it clickable. Cells keep the link until they are drawn over.
fn overlay_links(
    w: &mut impl Write,
    links: &[PlacedLink],
    cursor_at: Option<(u16, u16)>,
) -> std::io::Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    for l in links {
        let text = crate::text::truncate_with(&l.text, l.width as usize, "");
        queue!(w, cursor::MoveTo(l.x, l.y))?;
        apply_style(w, l.style)?;
        write!(w, "\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\", sanitize_url(&l.url), text)?;
        queue!(w, style::SetAttribute(style::Attribute::Reset), style::ResetColor)?;
    }
    if let Some((x, y)) = cursor_at {
        queue!(w, cursor::MoveTo(x, y))?;
    }
    Ok(())
}

/// No control characters may end the OSC early.
fn sanitize_url(url: &str) -> String {
    url.chars().filter(|c| !c.is_control()).collect()
}

fn apply_style(w: &mut impl Write, s: ratatui::style::Style) -> std::io::Result<()> {
    use ratatui::style::Modifier;
    if let Some(fg) = s.fg {
        queue!(w, style::SetForegroundColor(to_ct(fg)))?;
    }
    if let Some(bg) = s.bg {
        queue!(w, style::SetBackgroundColor(to_ct(bg)))?;
    }
    let m = s.add_modifier;
    for (flag, attr) in [
        (Modifier::BOLD, style::Attribute::Bold),
        (Modifier::ITALIC, style::Attribute::Italic),
        (Modifier::UNDERLINED, style::Attribute::Underlined),
        (Modifier::DIM, style::Attribute::Dim),
        (Modifier::REVERSED, style::Attribute::Reverse),
        (Modifier::CROSSED_OUT, style::Attribute::CrossedOut),
    ] {
        if m.contains(flag) {
            queue!(w, style::SetAttribute(attr))?;
        }
    }
    Ok(())
}

fn to_ct(c: ratatui::style::Color) -> style::Color {
    use ratatui::style::Color as C;
    match c {
        C::Reset => style::Color::Reset,
        C::Black => style::Color::Black,
        C::Red => style::Color::DarkRed,
        C::Green => style::Color::DarkGreen,
        C::Yellow => style::Color::DarkYellow,
        C::Blue => style::Color::DarkBlue,
        C::Magenta => style::Color::DarkMagenta,
        C::Cyan => style::Color::DarkCyan,
        C::Gray => style::Color::Grey,
        C::DarkGray => style::Color::DarkGrey,
        C::LightRed => style::Color::Red,
        C::LightGreen => style::Color::Green,
        C::LightYellow => style::Color::Yellow,
        C::LightBlue => style::Color::Blue,
        C::LightMagenta => style::Color::Magenta,
        C::LightCyan => style::Color::Cyan,
        C::White => style::Color::White,
        C::Rgb(r, g, b) => style::Color::Rgb { r, g, b },
        C::Indexed(i) => style::Color::AnsiValue(i),
    }
}

// ---------------------------------------------------------------- input

/// Raw bytes from the terminal, read on a thread (blocking reads never stall the UI). It ends
/// with the terminal.
#[cfg(unix)]
fn spawn_tty_reader() -> anyhow::Result<mpsc::UnboundedReceiver<Vec<u8>>> {
    use std::io::Read;
    let mut tty = std::fs::File::open("/dev/tty")?;
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new().name("clite-tui-input".into()).spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match tty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })?;
    Ok(rx)
}

fn input_to_app(ev: InputEvent) -> Option<AppInput> {
    match ev {
        InputEvent::Key(k) => Some(AppInput::Key(k)),
        InputEvent::Paste(t) => Some(AppInput::Paste(t)),
        InputEvent::Mouse(m) => Some(AppInput::Mouse(m)),
        InputEvent::FocusGained | InputEvent::FocusLost => None,
    }
}

// ---------------------------------------------------------------- tasks

/// Run the user's message as a turn. The turn is taken here and not in its task: an Esc right
/// behind the message finds it.
fn spawn_turn(rt: &Arc<Runtime>, tx: Tx, turn_id: u64, text: String) {
    let turn = rt.begin_turn();
    tokio::spawn(async move {
        let (sink, mut events) = EventSink::channel();
        let hand_on = |event| {
            let _ = tx.send(AppInput::Agent { turn_id, event });
        };
        let outcome = match turn {
            Ok(turn) => Ok(with_events(turn.run(text, sink), &mut events, hand_on).await.into()),
            Err(e) => Err(e.to_string()),
        };
        let _ = tx.send(AppInput::TurnDone { turn_id, outcome });
        // Late events (a title made in the background) still reach the status bar.
        while let Some(event) = events.recv().await {
            if tx.send(AppInput::Agent { turn_id, event }).is_err() {
                break;
            }
        }
    });
}

/// Commands whose effect is a different conversation: the App redraws from the history.
fn changes_history(line: &str) -> bool {
    let name = clite_agent::slash::split_command(line).0;
    matches!(
        clite_agent::slash::resolve(&name).map(|c| c.name),
        Some("new" | "retry" | "undo" | "resume" | "branch" | "compress" | "rollback")
    )
}

fn spawn_slash(rt: Arc<Runtime>, tx: Tx, line: String) {
    tokio::spawn(async move {
        let result = rt.slash(&line).await;
        let history = changes_history(&line).then(|| rt.history());
        let _ = tx.send(AppInput::SlashDone { line, result, history });
    });
}

fn models_input(rt: &Runtime, data: &serde_json::Value) -> AppInput {
    AppInput::Models(model_choices(rt, data))
}

/// `/model`'s answer as the picker's choices: `providers` (one entry per ready provider), else
/// the one provider's `models`.
fn model_choices(rt: &Runtime, data: &serde_json::Value) -> crate::app::ModelChoices {
    let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
        v.and_then(|m| m.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let text = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).unwrap_or("").to_string();
    let current = Some(text(data.get("current"))).filter(|c| !c.is_empty()).unwrap_or_else(|| rt.model());
    let provider =
        Some(text(data.get("provider"))).filter(|p| !p.is_empty()).unwrap_or_else(|| rt.provider());
    let groups: Vec<crate::app::ModelGroup> = data
        .get("providers")
        .and_then(|p| p.as_array())
        .map(|list| {
            list.iter()
                .map(|g| crate::app::ModelGroup {
                    provider: text(g.get("name")),
                    label: text(g.get("display_name")),
                    models: strings(g.get("models")),
                })
                .filter(|g| !g.provider.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !groups.is_empty() {
        return crate::app::ModelChoices { provider, current, groups };
    }
    let mut models = strings(data.get("models"));
    if models.is_empty() {
        models = rt.available_models();
    }
    crate::app::ModelChoices::single(&provider, &current, models)
}

// ---------------------------------------------------------------- the loop

pub struct Driver {
    pub runtime: Arc<Runtime>,
    pub approver: Arc<TuiApprover>,
    pub tx: Tx,
    pub rx: mpsc::UnboundedReceiver<AppInput>,
    pub theme: Theme,
}

impl Driver {
    /// Run until the user quits. Returns the exit code.
    pub async fn run(mut self, app: App) -> anyhow::Result<i32> {
        if !std::io::stdout().is_terminal() {
            anyhow::bail!("the TUI needs a terminal (stdout is not one)");
        }
        let mut guard = TermGuard::enter(app.mouse)?;
        let code = self.show(app, &mut guard).await;
        drop(guard);
        // Nobody is left to see a running turn: it stops, and stores how far it came.
        tokio::select! {
            _ = self.runtime.stop_turn() => {}
            _ = stop_requested() => {}
        }
        code
    }

    async fn show(&mut self, mut app: App, guard: &mut TermGuard) -> anyhow::Result<i32> {
        let mut term =
            Terminal::new(CrosstermBackend::new(BufWriter::with_capacity(1 << 16, std::io::stdout())))?;
        term.clear()?;
        let (w, h) = terminal::size().unwrap_or((80, 24));
        app.handle(AppInput::Resize(w, h), Instant::now());

        #[cfg(unix)]
        let mut bytes = spawn_tty_reader()?;
        #[cfg(unix)]
        let mut winch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
        #[cfg(not(unix))]
        let mut ct_events = crossterm::event::EventStream::new();
        let told_to_stop = told_to_stop();
        tokio::pin!(told_to_stop);

        let mut parser = Parser::new();
        let mut esc_deadline: Option<tokio::time::Instant> = None;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut title_poll = tokio::time::interval(TITLE_POLL);
        title_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut renderer = Renderer::new();
        let mut last_draw = Instant::now() - FRAME;
        let mut exit_code: Option<i32> = None;
        let mut last_title = self.runtime.title();

        // What the last frame showed, for copying a selection.
        let mut screen = ratatui::buffer::Buffer::default();
        let draw = |app: &mut App,
                    renderer: &mut Renderer,
                    screen: &mut ratatui::buffer::Buffer,
                    term: &mut Terminal<Backend>,
                    theme: &Theme|
         -> anyhow::Result<()> {
            term.backend_mut().write_all(SYNC_BEGIN.as_bytes())?;
            let mut report = crate::render::DrawReport::default();
            let frame = term.draw(|f| report = renderer.draw(f, app, theme))?;
            *screen = frame.buffer.clone();
            let w = term.backend_mut();
            overlay_links(w, &report.links, report.cursor)?;
            w.write_all(SYNC_END.as_bytes())?;
            w.flush()?;
            app.note_metrics(report.metrics);
            app.note_clarify_rows(std::mem::take(&mut report.clarify_rows));
            app.dirty = false;
            Ok(())
        };
        draw(&mut app, &mut renderer, &mut screen, &mut term, &self.theme)?;
        // The frame just drawn measured the transcript; scrolling needs that from the start.
        if app.dirty {
            draw(&mut app, &mut renderer, &mut screen, &mut term, &self.theme)?;
        }

        while exit_code.is_none() {
            let mut inputs: Vec<AppInput> = Vec::new();
            let frame_due = if app.dirty {
                let next = last_draw + FRAME;
                Some(tokio::time::Instant::from_std(next))
            } else {
                None
            };
            #[cfg(unix)]
            {
                tokio::select! {
                    chunk = bytes.recv() => match chunk {
                        Some(chunk) => {
                            inputs.extend(parser.feed(&chunk).into_iter().filter_map(input_to_app));
                            esc_deadline = parser.pending().then(|| tokio::time::Instant::now() + ESC_TIMEOUT);
                        }
                        None => exit_code = Some(0), // the terminal is gone
                    },
                    _ = &mut told_to_stop => exit_code = Some(0),
                    _ = async { tokio::time::sleep_until(esc_deadline.unwrap()).await }, if esc_deadline.is_some() => {
                        inputs.extend(parser.flush().into_iter().filter_map(input_to_app));
                        esc_deadline = None;
                    }
                    _ = winch.recv() => {
                        if let Ok((w, h)) = terminal::size() {
                            inputs.push(AppInput::Resize(w, h));
                            term.autoresize()?;
                        }
                    }
                    Some(input) = self.rx.recv() => inputs.push(input),
                    _ = tick.tick() => inputs.push(AppInput::Tick),
                    _ = title_poll.tick() => {
                        let title = self.runtime.title();
                        if title != last_title && !self.runtime.is_busy() {
                            last_title = title;
                            inputs.push(AppInput::Info(runtime_info(&self.runtime)));
                        }
                    }
                    _ = async { tokio::time::sleep_until(frame_due.unwrap()).await }, if frame_due.is_some() => {}
                }
            }
            #[cfg(not(unix))]
            {
                use futures::StreamExt;
                tokio::select! {
                    Some(Ok(ev)) = ct_events.next() => {
                        if let crossterm::event::Event::Resize(w, h) = ev {
                            inputs.push(AppInput::Resize(w, h));
                        } else if let Some(i) = crate::input::from_crossterm(ev).and_then(input_to_app) {
                            inputs.push(i);
                        }
                    }
                    _ = &mut told_to_stop => exit_code = Some(0),
                    Some(input) = self.rx.recv() => inputs.push(input),
                    _ = tick.tick() => inputs.push(AppInput::Tick),
                    _ = title_poll.tick() => {
                        let title = self.runtime.title();
                        if title != last_title && !self.runtime.is_busy() {
                            last_title = title;
                            inputs.push(AppInput::Info(runtime_info(&self.runtime)));
                        }
                    }
                    _ = async { tokio::time::sleep_until(frame_due.unwrap()).await }, if frame_due.is_some() => {}
                }
                let _ = (&mut parser, &mut esc_deadline);
            }
            // Take whatever else is already waiting, so a burst of deltas costs one frame.
            while let Ok(more) = self.rx.try_recv() {
                inputs.push(more);
                if inputs.len() > 512 {
                    break;
                }
            }

            for input in inputs {
                let effects = app.handle(input, Instant::now());
                for effect in effects {
                    match effect {
                        Effect::SubmitTurn { turn_id, text } => {
                            spawn_turn(&self.runtime, self.tx.clone(), turn_id, text)
                        }
                        Effect::Slash(line) => spawn_slash(self.runtime.clone(), self.tx.clone(), line),
                        Effect::Interrupt => self.runtime.interrupt(),
                        Effect::AnswerApproval { id, choice } => {
                            self.approver.answer(id, Answer::Choice(choice))
                        }
                        Effect::AnswerClarify { id, answer } => {
                            self.approver.answer(id, Answer::Text(answer))
                        }
                        Effect::Quit(code) => exit_code = Some(code),
                        Effect::Copy(text) => {
                            let w = term.backend_mut();
                            if let Some(seq) = crate::clipboard::osc52(&text) {
                                let _ = w.write_all(seq.as_bytes());
                                let _ = w.flush();
                            }
                            let _ = crate::clipboard::copy_desktop(&text);
                        }
                        Effect::CopySelection(sel) => {
                            let text = crate::selection::text(&screen, &sel);
                            let chars = text.trim().chars().count();
                            if chars > 0 {
                                let w = term.backend_mut();
                                if let Some(seq) = crate::clipboard::osc52(&text) {
                                    let _ = w.write_all(seq.as_bytes());
                                    let _ = w.flush();
                                }
                                let _ = crate::clipboard::copy_desktop(&text);
                            }
                            app.note_copied(chars);
                        }
                        Effect::RefreshInfo => {
                            last_title = self.runtime.title();
                            let _ = self.tx.send(AppInput::Info(runtime_info(&self.runtime)));
                        }
                        Effect::LoadModels => {
                            let rt = self.runtime.clone();
                            let tx = self.tx.clone();
                            tokio::spawn(async move {
                                let result = rt.slash("/model").await;
                                let _ = tx.send(models_input(&rt, &result.data));
                            });
                        }
                        Effect::LoadSessions => {
                            let _ = self.tx.send(AppInput::Sessions(self.runtime.recent_sessions(50)));
                        }
                        Effect::LoadTodos => {
                            let todos = self.runtime.todos();
                            let _ = self.tx.send(AppInput::Todos(todos));
                        }
                        Effect::SetMouse(on) => {
                            guard.mouse |= on;
                            set_mouse(on);
                        }
                        Effect::CycleMode => {
                            let mode = self.runtime.cycle_mode();
                            let _ = self.tx.send(AppInput::Info(runtime_info(&self.runtime)));
                            if let Some(text) = self.runtime.mode_hint(mode) {
                                let _ = self.tx.send(AppInput::Notice { title: "auto".into(), text });
                            }
                        }
                        Effect::Redraw => {
                            term.clear()?;
                            app.dirty = true;
                        }
                    }
                }
            }
            if exit_code.is_some() {
                break;
            }
            if app.dirty && last_draw.elapsed() >= FRAME {
                draw(&mut app, &mut renderer, &mut screen, &mut term, &self.theme)?;
                last_draw = Instant::now();
            }
        }

        Ok(exit_code.unwrap_or(0))
    }
}

/// Asked to stop from outside: a signal, or the terminal's window was closed.
async fn told_to_stop() {
    #[cfg(unix)]
    if let Ok(mut hangup) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        tokio::select! {
            _ = hangup.recv() => {}
            _ = stop_requested() => {}
        }
        return;
    }
    stop_requested().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_changing_commands() {
        assert!(changes_history("/new"));
        assert!(changes_history("/reset"));
        assert!(changes_history("/undo"));
        assert!(changes_history("/resume abc"));
        assert!(!changes_history("/usage"));
        assert!(!changes_history("hello"));
    }

    #[test]
    fn links_are_wrapped_in_osc8() {
        let mut out: Vec<u8> = Vec::new();
        let link = PlacedLink {
            x: 3,
            y: 1,
            width: 4,
            url: std::sync::Arc::from("https://e.com/\x07x"),
            text: "docs".into(),
            style: ratatui::style::Style::default(),
        };
        overlay_links(&mut out, &[link], Some((0, 5))).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("\x1b]8;;https://e.com/x\x1b\\docs\x1b]8;;\x1b\\"), "{s:?}");
    }

    #[tokio::test]
    async fn approver_round_trip_and_deny_when_dropped() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = Arc::new(TuiApprover::new(tx));
        let a = approver.clone();
        let req = ApprovalRequest {
            command: "ls".into(),
            description: String::new(),
            pattern_keys: vec![],
            choices: vec![ApprovalChoice::Once, ApprovalChoice::Deny],
            tool_name: "terminal".into(),
        };
        let task = tokio::spawn({
            let req = req.clone();
            async move { a.approve(req).await }
        });
        let Some(AppInput::Approval { id, .. }) = rx.recv().await else { panic!("no card") };
        approver.answer(id, Answer::Choice(ApprovalChoice::Once));
        assert_eq!(task.await.unwrap(), ApprovalChoice::Once);

        let a = approver.clone();
        let task = tokio::spawn(async move { a.approve(req).await });
        let Some(AppInput::Approval { id, .. }) = rx.recv().await else { panic!("no card") };
        // The answer is dropped (UI gone): a refusal.
        approver.waiting.lock().unwrap().remove(&id);
        assert_eq!(task.await.unwrap(), ApprovalChoice::Deny);
    }

    #[tokio::test]
    async fn a_question_nobody_waits_for_is_withdrawn() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = Arc::new(TuiApprover::new(tx));
        let asking = approver.clarify("Which branch?".into(), vec![]);
        assert!(tokio::time::timeout(Duration::from_millis(20), asking).await.is_err());
        let Some(AppInput::Clarify { id, .. }) = rx.recv().await else { panic!("no card") };
        assert!(matches!(rx.recv().await, Some(AppInput::Withdrawn { id: gone }) if gone == id));
        assert!(approver.waiting.lock().unwrap().is_empty());

        // One that was answered is not.
        let a = approver.clone();
        let task = tokio::spawn(async move { a.clarify("And now?".into(), vec![]).await });
        let Some(AppInput::Clarify { id, .. }) = rx.recv().await else { panic!("no card") };
        approver.answer(id, Answer::Text(Some("main".into())));
        assert_eq!(task.await.unwrap().as_deref(), Some("main"));
        assert!(rx.try_recv().is_err());
    }
}
