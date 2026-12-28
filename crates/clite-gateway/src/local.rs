//! An in-process platform: messages go in through [`LocalAdapter::inject`] and replies land in
//! the outbox. It is how the gateway is tested without any chat service, and the smallest
//! example of an adapter.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;

use crate::event::{CallbackEvent, ChatType, Inbound, Keyboard, MessageEvent, SendResult, SessionSource};
use crate::platform::{Inbox, Platform, SendOptions};

#[derive(Debug, Clone, Default)]
pub struct Sent {
    pub message_id: String,
    pub chat_id: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub thread_id: Option<String>,
    pub buttons: Option<Keyboard>,
}

#[derive(Default)]
struct State {
    outbox: Vec<Sent>,
    edits: Vec<(String, String)>,
    callbacks: Vec<(String, String)>,
    files: Vec<(String, String, String)>,
    typing: usize,
    /// Every reaction: chat, message, emoji (`None` took it off).
    reactions: Vec<(String, String, Option<String>)>,
    inbox: Option<Inbox>,
    /// Inbound files by id, for [`Platform::fetch_attachment`].
    uploads: std::collections::HashMap<String, Vec<u8>>,
    /// Chats a send does not get through to for now (a slow platform).
    held: HashSet<String>,
    /// How many of the next sends are asked to come again later.
    put_off: usize,
}

pub struct LocalAdapter {
    pub allowed: HashSet<String>,
    pub max_len: usize,
    pub editable: bool,
    pub buttons: bool,
    pub streaming: bool,
    /// Every send fails while set (a platform that is down).
    refuse: std::sync::atomic::AtomicBool,
    state: Mutex<State>,
    changed: Notify,
}

impl LocalAdapter {
    pub fn new(allowed: &[&str]) -> Arc<Self> {
        Self::build(allowed, true, false)
    }

    /// An adapter with or without buttons, and with answers streamed or not.
    pub fn build(allowed: &[&str], buttons: bool, streaming: bool) -> Arc<Self> {
        Arc::new(LocalAdapter {
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
            max_len: 2000,
            editable: true,
            buttons,
            streaming,
            refuse: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(State::default()),
            changed: Notify::new(),
        })
    }

    pub fn source(user_id: &str, chat_type: ChatType, chat_id: Option<&str>) -> SessionSource {
        SessionSource {
            platform: "local".into(),
            chat_id: chat_id.unwrap_or(user_id).to_string(),
            user_id: user_id.into(),
            user_name: "Test User".into(),
            chat_type,
            thread_id: None,
            chat_name: String::new(),
        }
    }

    /// A message from `user_id` in their direct chat. Returns its id.
    pub fn inject(&self, user_id: &str, text: &str) -> String {
        self.inject_from(Self::source(user_id, ChatType::Dm, None), text)
    }

    pub fn inject_from(&self, source: SessionSource, text: &str) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let event =
            MessageEvent { text: text.into(), source, message_id: id.clone(), ..MessageEvent::default() };
        if let Some(inbox) = &self.state.lock().unwrap().inbox {
            let _ = inbox.send(Inbound::Message(event));
        }
        id
    }

    pub fn press(&self, source: SessionSource, data: &str, message_id: &str) {
        let event = CallbackEvent {
            source,
            callback_id: uuid::Uuid::new_v4().simple().to_string(),
            data: data.into(),
            message_id: message_id.into(),
        };
        if let Some(inbox) = &self.state.lock().unwrap().inbox {
            let _ = inbox.send(Inbound::Callback(event));
        }
    }

    /// Make every send fail (`true`) or work again.
    pub fn refuse_sends(&self, refuse: bool) {
        self.refuse.store(refuse, std::sync::atomic::Ordering::SeqCst);
    }

    /// Let what is sent to `chat_id` wait (`true`), or let it through.
    pub fn hold_chat(&self, chat_id: &str, hold: bool) {
        let held = &mut self.state.lock().unwrap().held;
        if hold {
            held.insert(chat_id.into());
        } else {
            held.remove(chat_id);
        }
        self.changed.notify_waiters();
    }

    /// Ask the next `count` sends to come again a little later.
    pub fn put_off_sends(&self, count: usize) {
        self.state.lock().unwrap().put_off = count;
    }

    pub fn outbox(&self) -> Vec<Sent> {
        self.state.lock().unwrap().outbox.clone()
    }
    pub fn texts(&self) -> Vec<String> {
        self.outbox().into_iter().map(|m| m.text).collect()
    }
    pub fn callback_answers(&self) -> Vec<String> {
        self.state.lock().unwrap().callbacks.iter().map(|(_, t)| t.clone()).collect()
    }
    /// Make an inbound file available under `file_id`.
    pub fn add_upload(&self, file_id: &str, data: &[u8]) {
        self.state.lock().unwrap().uploads.insert(file_id.into(), data.to_vec());
    }
    pub fn files(&self) -> Vec<(String, String, String)> {
        self.state.lock().unwrap().files.clone()
    }
    /// The emoji message `message_id` was marked with, in order (`None` took the mark off).
    pub fn reactions_on(&self, message_id: &str) -> Vec<Option<String>> {
        let state = self.state.lock().unwrap();
        state.reactions.iter().filter(|(_, m, _)| m == message_id).map(|(_, _, e)| e.clone()).collect()
    }

    /// Wait until message `message_id` carries `emoji`; its marks so far either way.
    pub async fn wait_reaction(
        &self,
        message_id: &str,
        emoji: &str,
        timeout: Duration,
    ) -> Vec<Option<String>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            let marks = self.reactions_on(message_id);
            if marks.last().and_then(|m| m.as_deref()) == Some(emoji)
                || tokio::time::timeout_at(deadline, notified).await.is_err()
            {
                return marks;
            }
        }
    }

    pub fn typing_count(&self) -> usize {
        self.state.lock().unwrap().typing
    }
    pub fn edits(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().edits.clone()
    }

    /// Wait until some sent message contains `needle`; all texts on success.
    pub async fn wait_for(&self, needle: &str, timeout: Duration) -> Result<Vec<String>, Vec<String>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            let texts = self.texts();
            if texts.iter().any(|t| t.contains(needle)) {
                return Ok(texts);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(self.texts());
            }
        }
    }

    /// Wait until at least `count` messages were sent.
    pub async fn wait_count(&self, count: usize, timeout: Duration) -> Result<Vec<String>, Vec<String>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            let texts = self.texts();
            if texts.len() >= count {
                return Ok(texts);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(self.texts());
            }
        }
    }
}

#[async_trait]
impl Platform for LocalAdapter {
    fn name(&self) -> &str {
        "local"
    }
    fn max_message_length(&self) -> usize {
        self.max_len
    }
    fn allowed_users(&self) -> HashSet<String> {
        self.allowed.clone()
    }
    async fn connect(self: Arc<Self>, inbox: Inbox) -> anyhow::Result<()> {
        self.state.lock().unwrap().inbox = Some(inbox);
        Ok(())
    }
    async fn disconnect(&self) {
        self.state.lock().unwrap().inbox = None;
    }
    async fn send(&self, chat_id: &str, text: &str, options: SendOptions) -> SendResult {
        if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
            return SendResult::failed("local is refusing sends");
        }
        loop {
            let changed = self.changed.notified();
            if !self.state.lock().unwrap().held.contains(chat_id) {
                break;
            }
            changed.await;
        }
        let id = {
            let mut state = self.state.lock().unwrap();
            if state.put_off > 0 {
                state.put_off -= 1;
                return SendResult::later("local is busy", Duration::from_millis(20));
            }
            let id = (state.outbox.len() + 1).to_string();
            state.outbox.push(Sent {
                message_id: id.clone(),
                chat_id: chat_id.into(),
                text: text.into(),
                reply_to: options.reply_to,
                thread_id: options.thread_id,
                buttons: options.buttons,
            });
            id
        };
        self.changed.notify_waiters();
        SendResult::ok(id)
    }
    async fn send_typing(&self, _chat_id: &str, _thread_id: Option<&str>) {
        self.state.lock().unwrap().typing += 1;
    }
    fn can_edit(&self) -> bool {
        self.editable
    }
    async fn edit(&self, _chat_id: &str, message_id: &str, text: &str) -> bool {
        let done = {
            let mut state = self.state.lock().unwrap();
            match state.outbox.iter_mut().find(|m| m.message_id == message_id) {
                Some(m) => {
                    m.text = text.into();
                    state.edits.push((message_id.into(), text.into()));
                    true
                }
                None => false,
            }
        };
        self.changed.notify_waiters();
        done
    }
    fn streams_answers(&self) -> bool {
        self.streaming
    }
    fn can_send_buttons(&self) -> bool {
        self.buttons
    }
    async fn edit_with_buttons(
        &self,
        chat_id: &str,
        message_id: &str,
        text: &str,
        keyboard: Keyboard,
    ) -> bool {
        let ok = self.edit(chat_id, message_id, text).await;
        if ok
            && let Some(m) = self.state.lock().unwrap().outbox.iter_mut().find(|m| m.message_id == message_id)
        {
            m.buttons = Some(keyboard);
        }
        ok
    }
    async fn set_buttons(&self, _chat_id: &str, message_id: &str, keyboard: Keyboard) -> bool {
        let mut state = self.state.lock().unwrap();
        match state.outbox.iter_mut().find(|m| m.message_id == message_id) {
            Some(m) => {
                m.buttons = Some(keyboard);
                true
            }
            None => false,
        }
    }
    async fn react(&self, chat_id: &str, message_id: &str, emoji: Option<&str>) -> bool {
        let reaction = (chat_id.to_string(), message_id.to_string(), emoji.map(str::to_string));
        self.state.lock().unwrap().reactions.push(reaction);
        self.changed.notify_waiters();
        true
    }
    async fn answer_callback(&self, callback_id: &str, text: &str) {
        self.state.lock().unwrap().callbacks.push((callback_id.into(), text.into()));
        self.changed.notify_waiters();
    }
    async fn send_file(
        &self,
        chat_id: &str,
        path: &str,
        caption: &str,
        _thread_id: Option<&str>,
    ) -> SendResult {
        let n = {
            let mut state = self.state.lock().unwrap();
            state.files.push((chat_id.into(), path.into(), caption.into()));
            state.files.len()
        };
        self.changed.notify_waiters();
        SendResult::ok(format!("file-{n}"))
    }
    async fn fetch_attachment(&self, file_id: &str, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
        let data = self.state.lock().unwrap().uploads.get(file_id).cloned();
        match data {
            Some(data) if data.len() as u64 > max_bytes => {
                anyhow::bail!("larger than the {max_bytes} byte limit")
            }
            Some(data) => Ok(data),
            None => anyhow::bail!("local cannot fetch {file_id}"),
        }
    }
}
