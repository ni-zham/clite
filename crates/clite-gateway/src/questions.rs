//! What a turn asks its chat (port of `questions.py`): whether a command may run, or a question
//! of the agent's. A button answers it, or the next message.
//!
//! A chat is asked one thing at a time, since a message can only answer one. A question lives as
//! long as the turn waits for it: when that ends, for whatever reason (an answer, the time is up,
//! the turn was stopped), the question is closed in the chat too and the next message is an
//! ordinary one again.

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use clite_core::{ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice};
use tokio::sync::oneshot;

use crate::controls::{
    APPROVAL_PREFIX, CLARIFY_PREFIX, MODEL_PICKER_PREFIX, REASONING_PICKER_PREFIX, approval_keyboard,
    clarify_keyboard, clarify_pick, clarify_text, is_operator_callback,
};
use crate::event::{CallbackEvent, Keyboard, SessionSource};
use crate::platform::{Platform, SendOptions};
use crate::runner::Runner;
use crate::session::GatewaySession;

/// Approval words a chat may answer with.
fn approval_word(word: &str) -> Option<ApprovalChoice> {
    match word {
        "approve" | "yes" | "y" | "ok" | "once" => Some(ApprovalChoice::Once),
        "session" => Some(ApprovalChoice::Session),
        "always" => Some(ApprovalChoice::Always),
        "deny" | "no" | "n" => Some(ApprovalChoice::Deny),
        _ => None,
    }
}

/// The approval choice a message names, if it names one (`/approve session`, `yes.`, ...).
pub fn parse_approval(text: &str) -> Option<ApprovalChoice> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.trim_start_matches('/').split_whitespace().collect();
    let word = match words.as_slice() {
        ["approve", second, ..] => *second,
        [first, ..] => *first,
        [] => "",
    };
    approval_word(word.trim_end_matches(['.', ',', ';', ':', '!', '?']))
}

fn approval_answers(offered: &[ApprovalChoice]) -> String {
    let mut answers = vec!["/approve (once)".to_string()];
    if offered.contains(&ApprovalChoice::Session) {
        answers.push("/approve session".into());
    }
    if offered.contains(&ApprovalChoice::Always) {
        answers.push("/approve always".into());
    }
    format!("{}, or /deny", answers.join(", "))
}

fn approval_closing(answer: Option<&str>) -> String {
    format!("Approval: {}.", answer.unwrap_or("no answer"))
}

/// The line a question is closed with.
fn clarify_closing(question: &str, answer: Option<&str>) -> String {
    match answer {
        Some(a) => format!("{}\n\nAnswer: {}", question.trim(), a.trim()),
        None => format!("{}\n\nNo answer.", question.trim()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Approval(Vec<ApprovalChoice>),
    Clarify(Vec<ClarifyChoice>),
}

/// The question that waits for an answer.
struct Pending {
    id: u64,
    kind: Kind,
    answer: oneshot::Sender<String>,
}

/// The questions of one session.
#[derive(Default)]
pub(crate) struct Questions {
    /// Held while one is asked: the next waits for it.
    asking: tokio::sync::Mutex<()>,
    pending: Mutex<Option<Pending>>,
}

/// What a message is to the question that waits.
pub(crate) enum Answer {
    /// Nothing is asked: it is an ordinary message.
    NotAsked,
    Taken,
    /// No answer to what was asked; this says which there are.
    Unclear(String),
}

impl Questions {
    /// Whether a question waits for its answer.
    pub fn waiting(&self) -> bool {
        self.pending.lock().unwrap().as_ref().is_some_and(|p| !p.answer.is_closed())
    }

    /// Whether a question waits that anything answers, also a file or a voice message.
    pub fn open(&self) -> bool {
        let pending = self.pending.lock().unwrap();
        pending.as_ref().is_some_and(|p| matches!(p.kind, Kind::Clarify(_)) && !p.answer.is_closed())
    }

    fn waits_for(&self, id: u64) -> bool {
        self.pending.lock().unwrap().as_ref().is_some_and(|p| p.id == id && !p.answer.is_closed())
    }

    fn choices(&self, id: u64) -> Vec<ClarifyChoice> {
        match self.pending.lock().unwrap().as_ref().filter(|p| p.id == id).map(|p| &p.kind) {
            Some(Kind::Clarify(choices)) => choices.clone(),
            _ => Vec::new(),
        }
    }

    /// Answer what is asked with a message.
    pub fn answer_with(&self, text: &str) -> Answer {
        let mut pending = self.pending.lock().unwrap();
        let answer = match pending.as_ref().map(|p| &p.kind) {
            None => return Answer::NotAsked,
            Some(Kind::Approval(offered)) => match parse_approval(text) {
                Some(choice) => choice.as_str(),
                None if pending.as_ref().is_some_and(|p| !p.answer.is_closed()) => {
                    return Answer::Unclear(format!("Please answer {}.", approval_answers(offered)));
                }
                None => return Answer::NotAsked,
            },
            Some(Kind::Clarify(_)) if text.trim().is_empty() => return Answer::NotAsked,
            Some(Kind::Clarify(choices)) => ClarifyChoice::pick(choices, text).map_or(text, |c| &c.label),
        };
        let answer = answer.to_string();
        // Only a turn that still waits takes it: a message must not vanish in a question that is over.
        let taken = pending.take().is_some_and(|p| p.answer.send(answer).is_ok());
        if taken { Answer::Taken } else { Answer::NotAsked }
    }

    /// Answer the question `id`, by its button. False when it no longer waits.
    fn answer(&self, id: u64, answer: &str) -> bool {
        let pending = self.pending.lock().unwrap().take_if(|p| p.id == id);
        pending.is_some_and(|p| p.answer.send(answer.to_string()).is_ok())
    }
}

/// A question sent with buttons, by the key its buttons carry.
#[derive(Debug, Clone)]
pub(crate) struct Prompt {
    session: Weak<GatewaySession>,
    source: SessionSource,
    /// The one question its buttons answer.
    question: u64,
    /// Not known until the platform says so: a press may be faster than that.
    message_id: Option<String>,
    /// What the message says, to rewrite it with its buttons kept.
    text: String,
}

impl Prompt {
    /// Whether `event` is a press on this message by the person it asks.
    fn pressed_by(&self, event: &CallbackEvent) -> bool {
        self.message_id.as_ref().is_none_or(|id| *id == event.message_id)
            && self.source.platform == event.source.platform
            && self.source.chat_id == event.source.chat_id
            && self.source.thread_id == event.source.thread_id
            && self.source.user_id == event.source.user_id
    }
}

/// How a question is put.
struct Question<K, C> {
    kind: Kind,
    /// The text where the platform shows the buttons `keyboard` makes for a key, and where it
    /// does not.
    with_buttons: String,
    plain: String,
    keyboard: K,
    /// What the message says once it is over, with the answer.
    closing: C,
}

/// A question that is being asked. Dropped, for whatever reason, it no longer waits.
struct Asking<'a> {
    runner: &'a Runner,
    session: &'a GatewaySession,
    id: u64,
    /// The key of its [`Prompt`].
    prompt: Option<String>,
    unanswered: String,
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.session.questions.pending.lock().unwrap().take_if(|p| p.id == self.id);
        let Some((adapter, prompt)) = self.prompt.take().and_then(|key| self.runner.take_prompt(&key)) else {
            return;
        };
        let text = std::mem::take(&mut self.unanswered);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let close = async move { close_prompt(adapter.as_ref(), &prompt, &text).await };
            self.runner.tasks.spawn_on(close, &runtime);
        }
    }
}

async fn close_prompt(adapter: &dyn Platform, prompt: &Prompt, text: &str) {
    if let Some(message_id) = &prompt.message_id {
        adapter.edit_with_buttons(&prompt.source.chat_id, message_id, text, Vec::new()).await;
    }
}

/// Asks the chat of one session on behalf of its turns.
pub(crate) struct GatewayApprover {
    pub runner: Weak<Runner>,
    /// Set once the session is there.
    pub session: OnceLock<Weak<GatewaySession>>,
}

impl GatewayApprover {
    fn chat(&self) -> Option<(Arc<Runner>, Arc<GatewaySession>)> {
        Some((self.runner.upgrade()?, self.session.get()?.upgrade()?))
    }
}

#[async_trait]
impl Approver for GatewayApprover {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        match self.chat() {
            Some((runner, session)) => runner.ask_approval(&session, request).await,
            None => ApprovalChoice::Deny,
        }
    }
    async fn clarify(&self, question: String, choices: Vec<ClarifyChoice>) -> Option<String> {
        let (runner, session) = self.chat()?;
        runner.ask_clarify(&session, question, choices).await
    }
}

impl Runner {
    // ── asking ───────────────────────────────────────────────────────────────────────────

    /// How long a question waits for its answer.
    fn patience(&self) -> Duration {
        clite_core::seconds(self.config().get_f64("approvals.timeout").filter(|t| *t > 0.0).unwrap_or(300.0))
    }

    fn take_prompt(&self, key: &str) -> Option<(Arc<dyn Platform>, Prompt)> {
        let prompt = self.prompts.lock().unwrap().remove(key)?;
        Some((self.adapter(&prompt.source.platform)?, prompt))
    }

    /// Ask the chat, where the turn that runs came from, and wait.
    async fn ask<K, C>(&self, session: &Arc<GatewaySession>, question: Question<K, C>) -> Option<String>
    where
        K: Fn(&str, &dyn Platform) -> Option<Keyboard>,
        C: Fn(Option<&str>) -> String,
    {
        let _one_at_a_time = session.questions.asking.lock().await;
        if session.is_closed() {
            return None;
        }
        let source = session.source();
        let id = self.next_question();
        let (tx, mut answer) = oneshot::channel();
        *session.questions.pending.lock().unwrap() = Some(Pending { id, kind: question.kind, answer: tx });
        let unanswered = (question.closing)(None);
        let mut asking = Asking { runner: self, session: session.as_ref(), id, prompt: None, unanswered };
        let adapter = self.adapter(&source.platform).filter(|a| a.can_send_buttons());
        if let Some(adapter) = adapter {
            let key = crate::token(8);
            if let Some(buttons) = (question.keyboard)(&key, adapter.as_ref()) {
                let prompt = Prompt {
                    session: Arc::downgrade(session),
                    source: source.clone(),
                    question: id,
                    message_id: None,
                    text: question.with_buttons.clone(),
                };
                self.prompts.lock().unwrap().insert(key.clone(), prompt);
                asking.prompt = Some(key.clone());
                let options = SendOptions {
                    reply_to: None,
                    thread_id: source.thread_id.clone(),
                    buttons: Some(buttons),
                };
                let sent = adapter.send(&source.chat_id, &question.with_buttons, options).await;
                let mut prompts = self.prompts.lock().unwrap();
                match sent.message_id.filter(|_| sent.success) {
                    Some(message_id) => {
                        if let Some(prompt) = prompts.get_mut(&key) {
                            prompt.message_id = Some(message_id);
                        }
                    }
                    None => {
                        prompts.remove(&key);
                        asking.prompt = None;
                    }
                }
            }
        }
        if asking.prompt.is_none() {
            self.reply(&source, &question.plain, None, None).await;
        }
        let answer = tokio::select! {
            biased;
            answer = &mut answer => answer.ok(),
            _ = tokio::time::sleep(self.patience()) => {
                answer.close();
                answer.try_recv().ok() // one that came in the last moment
            }
            _ = session.closed() => None,
        };
        if let Some((adapter, prompt)) = asking.prompt.take().and_then(|key| self.take_prompt(&key)) {
            close_prompt(adapter.as_ref(), &prompt, &(question.closing)(answer.as_deref())).await;
        }
        answer
    }

    /// Ask whether a command may run and wait; silence is a no.
    pub(crate) async fn ask_approval(
        &self,
        session: &Arc<GatewaySession>,
        request: ApprovalRequest,
    ) -> ApprovalChoice {
        let offered: Vec<ApprovalChoice> =
            if request.choices.is_empty() { ApprovalChoice::ALL.to_vec() } else { request.choices };
        let body = format!(
            "This command needs your approval ({}):\n\n```\n{}\n```",
            request.description, request.command
        );
        let words: Vec<&str> = offered.iter().map(|c| c.as_str()).collect();
        let question = Question {
            kind: Kind::Approval(offered.clone()),
            with_buttons: format!("{body}\n\nChoose an approval option."),
            plain: format!("{body}\n\nReply {}.", approval_answers(&offered)),
            keyboard: |key: &str, _: &dyn Platform| Some(approval_keyboard(key, &words)),
            closing: approval_closing,
        };
        let answer = self.ask(session, question).await;
        match answer.as_deref().and_then(ApprovalChoice::parse).unwrap_or(ApprovalChoice::Deny) {
            ApprovalChoice::Deny => ApprovalChoice::Deny,
            choice if offered.contains(&choice) => choice,
            // A remembering answer where nothing can be remembered counts as once.
            _ => ApprovalChoice::Once,
        }
    }

    /// Ask a question and wait; `None` when no answer comes. Where the platform has buttons the
    /// choices are buttons, with one more for typing an answer of one's own; elsewhere they are
    /// numbered. A typed message answers either way.
    async fn ask_clarify(
        &self,
        session: &Arc<GatewaySession>,
        question: String,
        choices: Vec<ClarifyChoice>,
    ) -> Option<String> {
        let keyboard = |key: &str, adapter: &dyn Platform| {
            (!choices.is_empty()).then(|| clarify_keyboard(key, &choices, adapter.max_button_label_bytes()))
        };
        self.ask(
            session,
            Question {
                kind: Kind::Clarify(choices.clone()),
                with_buttons: clarify_text(&question, &choices, true),
                plain: clarify_text(&question, &choices, false),
                keyboard,
                closing: |answer: Option<&str>| clarify_closing(&question, answer),
            },
        )
        .await
    }

    // ── button presses ───────────────────────────────────────────────────────────────────

    /// A button press: a question, a picker, or an operator button of the autonomous loop.
    /// Anything else is answered as unsupported.
    pub(crate) async fn handle_callback(&self, event: CallbackEvent) {
        if is_operator_callback(&event.data) {
            return self.operator_callback(&event).await;
        }
        match event.data.split(':').next() {
            Some(MODEL_PICKER_PREFIX) => self.model_picker_callback(&event).await,
            Some(REASONING_PICKER_PREFIX) => self.reasoning_picker_callback(&event).await,
            Some(CLARIFY_PREFIX) => self.clarify_callback(&event).await,
            Some(APPROVAL_PREFIX) => self.approval_callback(&event).await,
            _ => {
                if let Some(adapter) = self.adapter(&event.source.platform) {
                    adapter.answer_callback(&event.callback_id, "Unsupported action.").await;
                }
            }
        }
    }

    /// The question whose button was pressed, when it still waits and the press is by the
    /// person it asks; and that session.
    fn pressed_prompt(&self, key: &str, event: &CallbackEvent) -> Option<(Prompt, Arc<GatewaySession>)> {
        let prompt = self.prompts.lock().unwrap().get(key).cloned()?;
        let session = prompt.session.upgrade()?;
        (prompt.pressed_by(event) && session.questions.waits_for(prompt.question))
            .then_some((prompt, session))
    }

    async fn approval_callback(&self, event: &CallbackEvent) {
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        let parts: Vec<&str> = event.data.splitn(3, ':').collect();
        let choice = parts.get(2).and_then(|c| approval_word(c));
        let toast = match (parts.get(1), choice) {
            (Some(_), Some(_)) if !self.is_authorized(&event.source) => "You are not authorized.",
            (Some(key), Some(choice)) => match self.pressed_prompt(key, event) {
                Some((prompt, session)) if session.questions.answer(prompt.question, choice.as_str()) => {
                    "Approval recorded."
                }
                _ => "This approval has expired.",
            },
            _ => "Invalid approval selection.",
        };
        adapter.answer_callback(&event.callback_id, toast).await;
    }

    /// A press on a clarify question: a choice answers it; "type my own answer" leaves it
    /// waiting for the person's next message.
    async fn clarify_callback(&self, event: &CallbackEvent) {
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        let parts: Vec<&str> = event.data.splitn(3, ':').collect();
        let (Some(key), Some(word)) = (parts.get(1), parts.get(2)) else {
            adapter.answer_callback(&event.callback_id, "Invalid answer.").await;
            return;
        };
        if !self.is_authorized(&event.source) {
            adapter.answer_callback(&event.callback_id, "You are not authorized.").await;
            return;
        }
        let Some((prompt, session)) = self.pressed_prompt(key, event) else {
            adapter.answer_callback(&event.callback_id, "This question has expired.").await;
            return;
        };
        let choices = session.questions.choices(prompt.question);
        match clarify_pick(word, &choices) {
            Some(Some(label)) => {
                let sent = session.questions.answer(prompt.question, &label);
                let toast = if sent { "Answer sent." } else { "This question has expired." };
                adapter.answer_callback(&event.callback_id, toast).await;
            }
            Some(None) => {
                let note = "Type your answer as a message.";
                adapter.answer_callback(&event.callback_id, note).await;
                if prompt.text.ends_with(note) {
                    return; // already said
                }
                let text = format!("{}\n\n{note}", prompt.text);
                if let Some(p) = self.prompts.lock().unwrap().get_mut(*key) {
                    p.text = text.clone();
                }
                // Keep the buttons: the person may still change their mind.
                let keyboard = clarify_keyboard(key, &choices, adapter.max_button_label_bytes());
                let edited = adapter.can_edit()
                    && adapter
                        .edit_with_buttons(&prompt.source.chat_id, &event.message_id, &text, keyboard)
                        .await;
                if !edited {
                    self.reply(&prompt.source, note, None, None).await;
                }
            }
            None => adapter.answer_callback(&event.callback_id, "Invalid answer.").await,
        }
    }
}
