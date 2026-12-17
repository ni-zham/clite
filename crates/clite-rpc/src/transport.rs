//! Where a server's messages go. A transport only writes: reading belongs to whoever owns the
//! connection (the stdio loop, the WebSocket handler), which hands each message to the server.

use std::sync::Mutex;

use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub trait Transport: Send + Sync {
    /// Send one message. False when the connection is gone.
    fn write(&self, message: Value) -> bool;
    fn close(&self);
}

/// Messages into a channel; the connection's writer task drains it. Writing never blocks, so
/// it may happen while the event log is locked, which keeps numbering and sending in order.
pub struct ChannelTransport {
    tx: Mutex<Option<UnboundedSender<Value>>>,
}

impl ChannelTransport {
    pub fn new() -> (std::sync::Arc<Self>, UnboundedReceiver<Value>) {
        let (tx, rx) = unbounded_channel();
        (std::sync::Arc::new(ChannelTransport { tx: Mutex::new(Some(tx)) }), rx)
    }
}

impl Transport for ChannelTransport {
    fn write(&self, message: Value) -> bool {
        match self.tx.lock().unwrap().as_ref() {
            Some(tx) => tx.send(message).is_ok(),
            None => false,
        }
    }
    fn close(&self) {
        self.tx.lock().unwrap().take();
    }
}
