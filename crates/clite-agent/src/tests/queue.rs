//! The turns of a session served by a surface: who runs, who waits, and whom a stop hits.

use super::*;
use crate::queue::{BusyMode, Line, Next, Submitted, TurnQueue};

#[derive(Debug, Clone, PartialEq)]
struct Words(String);

impl Line for Words {
    fn text(&self) -> &str {
        &self.0
    }
    fn is_plain(&self) -> bool {
        !self.0.starts_with("picture")
    }
}

fn words(text: &str) -> Words {
    Words(text.into())
}

fn queue(h: &Harness, provider: Arc<Scripted>) -> (Arc<Runtime>, Arc<TurnQueue<Words>>) {
    let rt = h.runtime(QUIET, provider);
    (rt.clone(), Arc::new(TurnQueue::new(rt)))
}

fn started(outcome: Submitted<Words>) -> Next<Words> {
    match outcome {
        Submitted::Started(next) => next,
        Submitted::Queued { running, .. } => panic!("it waits for {running:?}"),
        Submitted::Steered => panic!("it went into the running turn"),
        Submitted::Rejected(line) => panic!("{line:?} was not taken"),
    }
}

fn waits(outcome: Submitted<Words>) -> (String, usize) {
    match outcome {
        Submitted::Queued { running, ahead } => (running, ahead),
        _ => panic!("it does not wait"),
    }
}

/// What a surface's worker does. The reports of all turns, in order.
async fn work(queue: Arc<TurnQueue<Words>>, mut next: Next<Words>) -> Vec<(String, TurnReport)> {
    let mut done = Vec::new();
    loop {
        let Next { line, turn } = next;
        let report = turn.run(line.0.clone(), EventSink::none()).await.unwrap();
        let unread = report.unread.iter().map(|text| words(text)).collect();
        done.push((line.0, report));
        match queue.finish(unread) {
            Some(following) => next = following,
            None => return done,
        }
    }
}

fn said(rt: &Runtime) -> Vec<String> {
    let user = |m: &&Message| m.role == Role::User;
    rt.agent().messages().iter().filter(user).map(|m| m.text().to_string()).collect()
}

async fn asked(provider: &Scripted, calls: usize) {
    let wait = async {
        while provider.calls() < calls {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait).await.expect("the model is asked");
}

#[tokio::test]
async fn a_line_has_the_turn_or_waits_for_it_in_order() {
    let h = harness();
    let (rt, queue) = queue(&h, Scripted::named("test", vec![], Some("ok")));
    let first = started(queue.submit(words("one"), BusyMode::Queue));
    // The turn is taken from this moment on, before its worker gets to it.
    assert!(rt.is_busy() && queue.busy() && queue.idle_for().is_none());
    assert_eq!(waits(queue.submit(words("two"), BusyMode::Queue)), ("one".into(), 0));
    assert_eq!(waits(queue.submit(words("three"), BusyMode::Queue)), ("one".into(), 1));
    assert!(
        matches!(queue.submit(words("four"), BusyMode::Reject), Submitted::Rejected(Words(t)) if t == "four")
    );
    assert_eq!(queue.waiting(), [words("two"), words("three")]);
    assert_eq!(queue.remove(|w| w.0 == "two"), Some(words("two")));

    let done = work(queue.clone(), first).await;
    assert_eq!(done.iter().map(|(line, _)| line.as_str()).collect::<Vec<_>>(), ["one", "three"]);
    assert!(!queue.busy() && queue.idle_for().is_some());

    let last = started(queue.submit(words("five"), BusyMode::Queue));
    queue.close();
    assert!(work(queue.clone(), last).await[0].1.interrupted);
    assert!(matches!(queue.submit(words("six"), BusyMode::Queue), Submitted::Rejected(_)));
}

#[tokio::test]
async fn an_interrupt_stops_the_turn_that_runs_and_not_the_next() {
    let h = harness();
    let provider = Scripted::named("test", vec![Step::Hang], Some("ok"));
    let (rt, queue) = queue(&h, provider.clone());
    let first = started(queue.submit(words("one"), BusyMode::Interrupt));
    let worker = tokio::spawn(work(queue.clone(), first));
    asked(&provider, 1).await;
    waits(queue.submit(words("two"), BusyMode::Interrupt));
    let done = tokio::time::timeout(Duration::from_secs(5), worker).await.expect("it goes on").unwrap();
    assert_eq!(done.iter().map(|(_, r)| r.interrupted).collect::<Vec<_>>(), [true, false]);

    // Two lines at once: the first is stopped before it was begun. The model reads both.
    let first = started(queue.submit(words("three"), BusyMode::Interrupt));
    waits(queue.submit(words("four"), BusyMode::Interrupt));
    let done = work(queue.clone(), first).await;
    assert_eq!(done.iter().map(|(_, r)| r.interrupted).collect::<Vec<_>>(), [true, false]);
    assert_eq!(said(&rt), ["one", "two", "three", "four"]);
    let request = provider.requests.lock().unwrap().last().unwrap().clone();
    assert!(request.messages.iter().any(|m| m.text() == "three"));
}

#[tokio::test]
async fn what_is_added_reaches_the_turn_or_becomes_the_next_one() {
    let h = harness();
    let gate = Arc::new(Notify::new());
    let provider = Scripted::named(
        "test",
        vec![Step::Gate(gate.clone(), calls(&[("c1", "sleep_read", json!({"tag": "a"}))]))],
        Some("ok"),
    );
    let (rt, queue) = queue(&h, provider.clone());
    let first = started(queue.submit(words("one"), BusyMode::Steer));
    let worker = tokio::spawn(work(queue.clone(), first));
    asked(&provider, 1).await;
    assert!(matches!(queue.submit(words("go left"), BusyMode::Steer), Submitted::Steered));
    // A picture cannot go into a turn that runs.
    assert_eq!(waits(queue.submit(words("picture of it"), BusyMode::Steer)), ("one".into(), 0));
    gate.notify_one();
    let done = tokio::time::timeout(Duration::from_secs(5), worker).await.unwrap().unwrap();
    assert_eq!(done.iter().map(|(line, _)| line.as_str()).collect::<Vec<_>>(), ["one", "picture of it"]);
    let read = crate::messages::steer_note("go left");
    assert_eq!(said(&rt), ["one", read.as_str(), "picture of it"]);

    // Too late for the turn: it goes before what waits, also when that is taken as one line.
    let turn = started(queue.submit(words("two"), BusyMode::Queue));
    waits(queue.submit(words("three"), BusyMode::Queue));
    drop(turn);
    let join = |lines: Vec<Words>| words(&lines.iter().map(|w| w.0.as_str()).collect::<Vec<_>>().join(" + "));
    let next = queue.finish_joined(vec![words("added")], join).unwrap();
    assert_eq!(next.line, words("added + three"));
    assert!(rt.is_busy());
    queue.stop();
    drop(next);
    assert!(queue.finish(Vec::new()).is_none() && !queue.busy());
}
