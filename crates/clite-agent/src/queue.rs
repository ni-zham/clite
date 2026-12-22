//! The turns of one session: one runs, the others wait in order. The RPC server and the
//! gateway both serve their sessions with it.
//!
//! Everything goes through one lock, and the runtime's turn is taken under it: a line either
//! has the turn at once or waits, there is no moment between two turns at which neither runs,
//! and an interrupt hits the turn that runs and never the one that is to follow it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use clite_core::{Config, EventSink};

use crate::agent::TurnReport;
use crate::runtime::{Runtime, Turn};

/// How long to wait for a turn that was stopped: a command it runs gets 8 seconds to wind down.
pub const TURN_END: Duration = Duration::from_secs(10);

/// What a line that arrives during a turn does (`display.busy_input_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyMode {
    Interrupt,
    Queue,
    Steer,
    Reject,
}

impl BusyMode {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "interrupt" => BusyMode::Interrupt,
            "queue" => BusyMode::Queue,
            "steer" => BusyMode::Steer,
            "reject" => BusyMode::Reject,
            _ => return None,
        })
    }

    /// `queue` unless another mode is chosen.
    pub fn from_config(config: &Config) -> Self {
        Self::parse(&config.get_str("display.busy_input_mode")).unwrap_or(BusyMode::Queue)
    }
}

/// What a surface puts in the queue.
pub trait Line {
    fn text(&self) -> &str;
    /// Whether the text is all there is to it, so that a running turn can read it instead (a
    /// picture needs a turn of its own).
    fn is_plain(&self) -> bool;
}

/// What became of a submitted line.
#[must_use]
pub enum Submitted<T> {
    /// It has the turn. The caller starts a worker with it: one that runs the turn, calls
    /// [`TurnQueue::finish`], and goes on with what that returns until it is `None`.
    Started(Next<T>),
    /// It waits for the turn `running`, behind `ahead` others.
    Queued { running: String, ahead: usize },
    /// The turn that runs reads it.
    Steered,
    /// Not taken: a turn runs, or the session is closed.
    Rejected(T),
}

/// A line whose turn it is.
#[must_use]
pub struct Next<T> {
    pub line: T,
    pub turn: Begun,
}

/// The turn of a line, taken but not run yet.
pub struct Begun(anyhow::Result<Turn>);

impl Begun {
    /// See [`Runtime::run_turn_report`]. Fails when somebody runs a turn outside the queue.
    pub async fn run(self, input: String, events: EventSink) -> anyhow::Result<TurnReport> {
        Ok(self.0?.run(input, events).await)
    }
}

struct State<T> {
    waiting: VecDeque<T>,
    /// The text of the turn that runs, until its worker is done with it.
    running: Option<String>,
    /// The turn that runs was stopped for good: what was said to it goes with it.
    stopped: bool,
    closed: bool,
    /// When a turn last ended.
    ended: Instant,
}

pub struct TurnQueue<T> {
    runtime: Arc<Runtime>,
    state: Mutex<State<T>>,
}

impl<T: Line> TurnQueue<T> {
    pub fn new(runtime: Arc<Runtime>) -> Self {
        let state = State {
            waiting: VecDeque::new(),
            running: None,
            stopped: false,
            closed: false,
            ended: Instant::now(),
        };
        TurnQueue { runtime, state: Mutex::new(state) }
    }

    fn state(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn begin(&self, s: &mut State<T>, line: T) -> Next<T> {
        s.running = Some(line.text().to_string());
        s.stopped = false;
        Next { line, turn: Begun(self.runtime.begin_turn()) }
    }

    /// Hand in a line; `mode` says what it does while a turn runs.
    pub fn submit(&self, line: T, mode: BusyMode) -> Submitted<T> {
        let mut s = self.state();
        if s.closed {
            return Submitted::Rejected(line);
        }
        let Some(running) = s.running.clone() else {
            return Submitted::Started(self.begin(&mut s, line));
        };
        match mode {
            BusyMode::Reject => return Submitted::Rejected(line),
            BusyMode::Steer if line.is_plain() && self.runtime.steer(line.text()) => {
                return Submitted::Steered;
            }
            BusyMode::Interrupt => self.runtime.interrupt(),
            BusyMode::Steer | BusyMode::Queue => {}
        }
        s.waiting.push_back(line);
        Submitted::Queued { running, ahead: s.waiting.len() - 1 }
    }

    /// The turn is over. Returns the line whose turn it is now; `None` ends the worker.
    /// `unread` (see [`TurnReport::unread`]) goes before what waits.
    pub fn finish(&self, unread: Vec<T>) -> Option<Next<T>> {
        self.follow(unread, |waiting| waiting.pop_front())
    }

    /// [`finish`](Self::finish), with everything that waits as one line.
    pub fn finish_joined(&self, unread: Vec<T>, join: impl FnOnce(Vec<T>) -> T) -> Option<Next<T>> {
        self.follow(unread, |waiting| {
            let lines: Vec<T> = waiting.drain(..).collect();
            if lines.len() > 1 { Some(join(lines)) } else { lines.into_iter().next() }
        })
    }

    fn follow(&self, unread: Vec<T>, pick: impl FnOnce(&mut VecDeque<T>) -> Option<T>) -> Option<Next<T>> {
        let mut s = self.state();
        s.running = None;
        s.ended = Instant::now();
        if s.closed {
            return None;
        }
        if !s.stopped {
            unread.into_iter().rev().for_each(|line| s.waiting.push_front(line));
        }
        let line = pick(&mut s.waiting)?;
        Some(self.begin(&mut s, line))
    }

    /// Whether a turn runs or waits.
    pub fn busy(&self) -> bool {
        self.state().running.is_some() || self.runtime.is_busy()
    }

    /// How long ago the last turn ended (or the queue was made); `None` while one runs.
    pub fn idle_for(&self) -> Option<Duration> {
        let s = self.state();
        s.running.is_none().then(|| s.ended.elapsed())
    }

    /// Wait until no turn runs, at most `timeout`. False when one still does.
    pub async fn ended(&self, timeout: Duration) -> bool {
        crate::turn::wait_until(timeout, || !self.busy()).await
    }

    /// Stop the turn that runs. What waits goes on after it.
    pub fn interrupt(&self) {
        let _state = self.state();
        self.runtime.interrupt();
    }

    /// Stop the turn that runs and forget what waits, and what the turn was told and did not
    /// read.
    pub fn stop(&self) {
        let mut s = self.state();
        s.waiting.clear();
        s.stopped = s.running.is_some();
        self.runtime.interrupt();
    }

    /// Stop everything and take nothing more. Returns what waited.
    pub fn close(&self) -> Vec<T> {
        let mut s = self.state();
        s.closed = true;
        self.runtime.interrupt();
        s.waiting.drain(..).collect()
    }

    /// Take out everything that waits.
    pub fn clear(&self) -> Vec<T> {
        self.state().waiting.drain(..).collect()
    }

    /// Take a waiting line out again.
    pub fn remove(&self, wanted: impl Fn(&T) -> bool) -> Option<T> {
        let mut s = self.state();
        let at = s.waiting.iter().position(wanted)?;
        s.waiting.remove(at)
    }

    /// The lines that wait, in order.
    pub fn waiting(&self) -> Vec<T>
    where
        T: Clone,
    {
        self.state().waiting.iter().cloned().collect()
    }
}
