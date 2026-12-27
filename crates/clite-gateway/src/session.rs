//! One conversation: a chat (or a person in a group), the agent that serves it, and its turns.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clite_agent::{Line, Runtime, TurnQueue};
use tokio_util::sync::CancellationToken;

use crate::event::{MessageEvent, SessionSource};
use crate::questions::Questions;

/// What the agent is to answer next.
#[derive(Debug, Clone, Default)]
pub(crate) struct Turn {
    pub text: String,
    /// Where it came from; its answer goes there. Not always where the conversation began: a
    /// direct chat has one session for all its threads.
    pub source: SessionSource,
    pub reply_to: Option<String>,
    pub images: Vec<PathBuf>,
    /// It came as a voice message; whether to answer in voice is a policy.
    pub voice: bool,
    /// The messages it stands for: they are kept when the gateway stops before its turn.
    pub events: Vec<MessageEvent>,
}

impl Turn {
    /// A line that is no message of the platform's.
    pub fn line(text: String, source: SessionSource) -> Self {
        let events = vec![MessageEvent { text: text.clone(), source: source.clone(), ..Default::default() }];
        Turn { text, source, events, ..Turn::default() }
    }

    /// Several lines as one, answered where the last came from.
    pub fn join(turns: Vec<Turn>) -> Turn {
        let both = |a: Turn, b: Turn| Turn {
            text: [a.text, b.text].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n"),
            source: b.source,
            reply_to: b.reply_to.or(a.reply_to),
            images: [a.images, b.images].concat(),
            voice: a.voice || b.voice,
            events: [a.events, b.events].concat(),
        };
        turns.into_iter().reduce(both).unwrap_or_default()
    }
}

/// The lines a turn was handed and did not read, as turns of their own. One that came as a
/// steered message keeps its message, so it is answered as a reply to it and marked like any
/// other. Also returns the steered turns that were read.
pub(crate) fn unread_turns(
    unread: Vec<String>,
    mut steered: Vec<Turn>,
    source: &SessionSource,
) -> (Vec<Turn>, Vec<Turn>) {
    let turns = unread
        .into_iter()
        .map(|text| match steered.iter().position(|turn| turn.text == text) {
            Some(at) => steered.remove(at),
            None => Turn::line(text, source.clone()),
        })
        .collect();
    (turns, steered)
}

impl Line for Turn {
    fn text(&self) -> &str {
        &self.text
    }
    fn is_plain(&self) -> bool {
        self.images.is_empty()
    }
}

pub struct GatewaySession {
    pub key: String,
    runtime: Arc<Runtime>,
    pub(crate) queue: TurnQueue<Turn>,
    pub(crate) questions: Questions,
    /// Messages the running turn was handed to read (steered), for their read receipts.
    pub(crate) steered: Mutex<Vec<Turn>>,
    /// Where the turn that runs (or ran last) came from.
    source: Mutex<SessionSource>,
    last_message: Mutex<Instant>,
    closed: CancellationToken,
}

impl GatewaySession {
    pub(crate) fn new(key: &str, source: SessionSource, runtime: Arc<Runtime>) -> Self {
        GatewaySession {
            key: key.to_string(),
            queue: TurnQueue::new(runtime.clone()),
            runtime,
            questions: Questions::default(),
            steered: Mutex::default(),
            source: Mutex::new(source),
            last_message: Mutex::new(Instant::now()),
            closed: CancellationToken::new(),
        }
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }
    pub fn source(&self) -> SessionSource {
        self.source.lock().unwrap().clone()
    }
    /// Go on at `source`. False when it is there already.
    pub(crate) fn move_to(&self, source: &SessionSource) -> bool {
        let mut current = self.source.lock().unwrap();
        let moved = *current != *source;
        if moved {
            *current = source.clone();
        }
        moved
    }

    /// Whether a turn runs or waits.
    pub fn busy(&self) -> bool {
        self.queue.busy()
    }
    /// Whether closing it would end something: a turn, a question, or a subagent in the background.
    pub(crate) fn in_use(&self) -> bool {
        self.busy() || self.questions.waiting() || self.runtime.agent().background_running() > 0
    }

    /// A message came.
    pub(crate) fn touch(&self) {
        *self.last_message.lock().unwrap() = Instant::now();
    }
    /// How long nothing has happened in it.
    pub(crate) fn idle_for(&self) -> Duration {
        let message = self.last_message.lock().unwrap().elapsed();
        self.queue.idle_for().unwrap_or_default().min(message)
    }

    /// End it: the turn that runs is stopped and nothing more is taken. The conversation itself
    /// is stored. Returns the messages that still waited for their turn.
    pub(crate) fn close(&self) -> Vec<MessageEvent> {
        let waited = self.queue.close();
        self.closed.cancel();
        self.runtime.agent().stop_background();
        waited.into_iter().flat_map(|turn| turn.events).collect()
    }
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }
    pub(crate) async fn closed(&self) {
        self.closed.cancelled().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_lines_are_one_message_answered_where_the_last_came_from() {
        let at = |thread: &str| SessionSource { thread_id: Some(thread.into()), ..SessionSource::default() };
        let first = Turn { reply_to: Some("m1".into()), voice: true, ..Turn::line("one".into(), at("a")) };
        let picture = Turn { images: vec!["p.png".into()], source: at("b"), ..Turn::default() };
        assert!(first.is_plain() && !picture.is_plain());
        let joined = Turn::join(vec![first, picture, Turn::line("two".into(), at("c"))]);
        assert_eq!((joined.text.as_str(), joined.reply_to.as_deref()), ("one\n\ntwo", Some("m1")));
        assert_eq!((joined.source, joined.images.len(), joined.voice), (at("c"), 1, true));
        assert_eq!(joined.events.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), ["one", "two"]);
    }

    #[test]
    fn an_unread_steered_message_stays_itself_and_the_read_ones_come_back() {
        let message = |text: &str, id: &str| {
            let event = MessageEvent { text: text.into(), message_id: id.into(), ..MessageEvent::default() };
            Turn {
                reply_to: Some(id.into()),
                events: vec![event],
                ..Turn::line(text.into(), SessionSource::default())
            }
        };
        let steered = vec![message("read", "1"), message("late", "2")];
        let (unread, read) =
            unread_turns(vec!["late".into(), "other".into()], steered, &SessionSource::default());
        assert_eq!(unread.len(), 2);
        assert_eq!(
            (unread[0].reply_to.as_deref(), unread[0].events[0].message_id.as_str()),
            (Some("2"), "2")
        );
        assert_eq!((unread[1].text.as_str(), unread[1].reply_to.as_deref()), ("other", None));
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].events[0].message_id, "1");
    }
}
