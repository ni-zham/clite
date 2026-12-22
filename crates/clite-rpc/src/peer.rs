//! What the two JSON-RPC servers of this crate share: the requests they send to their client,
//! and the order in which what the client sends takes effect.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use futures::FutureExt;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use crate::transport::Transport;

/// What became of a request to the client.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    /// Its result. `None` when it answered with an error, or not in time.
    Answered(Option<Value>),
    /// Nobody is there to answer: the connection is closed, or the session has moved to
    /// another one.
    Gone,
}

struct Waiting {
    session: String,
    answer: oneshot::Sender<Option<Value>>,
}

/// The requests a server sent to its client and that wait for the answer.
pub struct ServerRequests {
    prefix: &'static str,
    next: AtomicU64,
    /// `None` once the connection is closed: nothing can start to wait after that.
    waiting: Mutex<Option<HashMap<String, Waiting>>>,
}

/// Forgets a request that nobody waits for any more, also when the turn that asked is stopped.
struct Forget<'a>(&'a ServerRequests, &'a str);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        if let Some(waiting) = self.0.waiting().as_mut() {
            waiting.remove(self.1);
        }
    }
}

impl ServerRequests {
    pub fn new(prefix: &'static str) -> Self {
        ServerRequests { prefix, next: AtomicU64::new(0), waiting: Mutex::new(Some(HashMap::new())) }
    }

    fn waiting(&self) -> MutexGuard<'_, Option<HashMap<String, Waiting>>> {
        self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Ask the client on behalf of `session` and wait for the answer.
    pub async fn ask(
        &self,
        transport: &dyn Transport,
        session: &str,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Asked {
        let id = format!("{}-{}", self.prefix, self.next.fetch_add(1, Ordering::SeqCst) + 1);
        let (answer, rx) = oneshot::channel();
        match self.waiting().as_mut() {
            Some(waiting) => waiting.insert(id.clone(), Waiting { session: session.to_string(), answer }),
            None => return Asked::Gone,
        };
        let _forget = Forget(self, &id);
        if !transport.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})) {
            return Asked::Gone;
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(answer)) => Asked::Answered(answer),
            Ok(Err(_)) => Asked::Gone,
            Err(_) => Asked::Answered(None),
        }
    }

    /// Take in the client's reply `message` to the request `id`.
    pub fn answer(&self, id: &Value, message: &Map<String, Value>) {
        let id = match id {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let asked = self.waiting().as_mut().and_then(|waiting| waiting.remove(&id));
        if let Some(asked) = asked {
            let failed = message.contains_key("error");
            let _ = asked.answer.send(message.get("result").filter(|_| !failed).cloned());
        }
    }

    /// `session` is not on this connection any more; its questions are asked elsewhere.
    pub fn give_up(&self, session: &str) {
        if let Some(waiting) = self.waiting().as_mut() {
            waiting.retain(|_, asked| asked.session != session); // dropping one ends the wait
        }
    }

    /// The connection is closed: whoever waits stops waiting.
    pub fn close(&self) {
        self.waiting().take();
    }
}

/// Do `call` now, and leave the rest of it to a task of its own once it has to wait for
/// something. What a client sends this way takes effect in the order it was sent.
pub fn start(call: impl Future<Output = ()> + Send + 'static) {
    let mut call = Box::pin(call);
    if call.as_mut().now_or_never().is_none() {
        tokio::spawn(call);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::ChannelTransport;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_question_ends_with_its_answer_its_session_or_the_connection() {
        let (transport, mut sent) = ChannelTransport::new();
        let requests = Arc::new(ServerRequests::new("t"));
        let ask = |session: &'static str| {
            let (requests, transport) = (requests.clone(), transport.clone());
            let asking = async move {
                let long = Duration::from_secs(30);
                requests.ask(transport.as_ref(), session, "q", &json!({}), long).await
            };
            tokio::spawn(asking)
        };
        let reply = |v: Value| v.as_object().unwrap().clone();

        let asked = ask("a");
        let id = sent.recv().await.unwrap()["id"].clone();
        requests.answer(&id, &reply(json!({"result": {"yes": true}})));
        assert_eq!(asked.await.unwrap(), Asked::Answered(Some(json!({"yes": true}))));

        let (moved, stays) = (ask("a"), ask("b"));
        let mut ids = Vec::new();
        for _ in 0..2 {
            ids.push(sent.recv().await.unwrap()["id"].clone());
        }
        requests.give_up("a");
        assert_eq!(moved.await.unwrap(), Asked::Gone);
        ids.iter().for_each(|id| requests.answer(id, &reply(json!({"error": {}, "result": 1}))));
        assert_eq!(stays.await.unwrap(), Asked::Answered(None));

        // One whose turn is stopped is forgotten.
        let stopped = ask("a");
        sent.recv().await.unwrap();
        stopped.abort();
        let _ = stopped.await;
        assert!(requests.waiting().as_ref().unwrap().is_empty());

        let open = ask("a");
        sent.recv().await.unwrap();
        requests.close();
        assert_eq!(open.await.unwrap(), Asked::Gone);
        assert_eq!(ask("a").await.unwrap(), Asked::Gone);
        assert!(sent.try_recv().is_err(), "nothing is asked on a closed connection");
    }

    #[tokio::test]
    async fn what_needs_no_waiting_is_done_at_once() {
        let done = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (d, g) = (done.clone(), gate.clone());
        start(async move {
            d.lock().unwrap().push("begun");
            g.notified().await;
            d.lock().unwrap().push("ended");
        });
        let d = done.clone();
        start(async move { d.lock().unwrap().push("next") });
        assert_eq!(*done.lock().unwrap(), ["begun", "next"]);
        gate.notify_one();
        for _ in 0..100 {
            if done.lock().unwrap().len() == 3 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the rest was not done");
    }
}
