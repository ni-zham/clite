//! The operator's chat (`autonomy.escalate_to`): the conversations C-lite starts itself, and the
//! answers to what its autonomous loop asks there.

use clite_core::Paths;
use serde_json::Value;

use crate::event::{CallbackEvent, ChatType, SessionSource};
use crate::runner::{Runner, now_seconds};

/// Who answered, for the audit log: `name (platform:user id)`.
fn operator_name(source: &SessionSource) -> String {
    let who =
        [&source.user_name, &source.user_id].into_iter().find(|s| !s.is_empty()).map_or("operator", |s| s);
    if source.user_id.is_empty() {
        format!("{who} ({})", source.platform)
    } else {
        format!("{who} ({}:{})", source.platform, source.user_id)
    }
}

/// `/diam [duration]`: C-lite starts no conversation for that long, or until `/bicara`.
pub(crate) fn silence_initiative(paths: &Paths, args: &str, now: f64) -> String {
    let state = clite_cron::initiative::InitiativeState::for_home(paths);
    if args.trim().is_empty() {
        if !state.silence(None) {
            return NOT_NOTED.into();
        }
        return "Oke, aku tidak akan memulai percakapan sampai kamu kirim /bicara.".into();
    }
    match clite_cron::initiative::parse_duration(args).filter(|s| *s > 0.0) {
        None => "Durasinya tidak terbaca. Contoh: /diam 30m, /diam 3h, /diam 2d.".into(),
        Some(seconds) => {
            let until = now + seconds;
            if !state.silence(Some(until)) {
                return NOT_NOTED.into();
            }
            let when = chrono::DateTime::from_timestamp(until as i64, 0)
                .unwrap_or_default()
                .with_timezone(&chrono::Local)
                .format("%d %b %H:%M");
            format!("Oke, aku diam sampai {when}.")
        }
    }
}

/// `/bicara`: it may start conversations again.
pub(crate) fn end_silence(paths: &Paths) -> String {
    if !clite_cron::initiative::InitiativeState::for_home(paths).resume() {
        return NOT_NOTED.into();
    }
    "Oke, aku boleh memulai percakapan lagi (paling banyak sesuai initiative.max_per_day).".into()
}

/// The state file could not be written: nothing has changed.
const NOT_NOTED: &str = "Maaf, itu gagal disimpan (lihat log); coba lagi.";

impl Runner {
    /// Whether `source` is the chat the autonomous loop talks to (`autonomy.escalate_to`; a
    /// bare platform means that platform's home channel, and any chat when none is set).
    pub fn is_operator_chat(&self, source: &SessionSource) -> bool {
        let config = self.config();
        let target = config.get_str("autonomy.escalate_to");
        let (platform, chat_id) = target.split_once(':').unwrap_or((target.as_str(), ""));
        if chat_id.is_empty() {
            let platform = if platform.is_empty() { source.platform.as_str() } else { platform };
            return self.home_channels.get(platform, &config).is_none_or(|home| home == source.chat_id);
        }
        platform == source.platform && chat_id == source.chat_id
    }

    /// Where the operator talks to the agent: `autonomy.escalate_to` (`platform:chat` or a
    /// platform's home channel; empty or `cli` means the first connected platform's home
    /// channel), reusing that chat's stored source when there is one.
    pub fn operator_source(&self) -> Option<SessionSource> {
        let config = self.config();
        let target = config.get_str("autonomy.escalate_to").trim().to_string();
        let (mut platform, mut chat_id) = match target.split_once(':') {
            Some((p, c)) => (p.trim().to_string(), c.trim().to_string()),
            None => (target.clone(), String::new()),
        };
        if platform.is_empty() || platform == "cli" {
            platform = self.platforms().into_iter().next().unwrap_or_default();
            chat_id.clear();
        }
        if chat_id.is_empty() {
            chat_id = self.home_channels.get(&platform, &config).unwrap_or_default();
        }
        if platform.is_empty() || chat_id.is_empty() {
            return None;
        }
        for entry in self.session_map.entries() {
            let Some(stored) = entry.get("source") else { continue };
            if stored.get("platform").and_then(Value::as_str) == Some(platform.as_str())
                && stored.get("chat_id").map(crate::store::value_text).as_deref() == Some(chat_id.as_str())
                && let Ok(source) = serde_json::from_value::<SessionSource>(stored.clone())
            {
                return Some(source);
            }
        }
        let direct = !chat_id.starts_with('-'); // Telegram groups have negative ids
        Some(SessionSource {
            platform,
            user_id: if direct { chat_id.clone() } else { String::new() },
            chat_type: if direct { ChatType::Dm } else { ChatType::Group },
            chat_id,
            ..SessionSource::default()
        })
    }

    /// Start a conversation in the operator's chat (port of `runner.py` `post_initiative`):
    /// the message joins that chat's session as the assistant's, so the user's reply
    /// continues from it. `false` when there is no operator chat, its platform is not
    /// connected, a turn is running there, or it could not be sent. With `feedback_ref` the
    /// message offers "never suggest this again" and is linked for reactions.
    pub async fn post_initiative(&self, text: &str, feedback_ref: &str) -> bool {
        let Some(source) = self.operator_source() else { return false };
        if self.adapter(&source.platform).is_none() {
            return false;
        }
        // The user is writing right now, or what comes in waits until this is said.
        let Some(_lane) = self.occupy(&source) else { return false };
        let session = match self.session_for(&source).await {
            Ok(session) => session,
            Err(e) => {
                tracing::warn!("the operator's conversation could not start: {e:#}");
                return false;
            }
        };
        let runtime = session.runtime();
        if session.busy() || !runtime.append_between_turns(clite_core::Message::assistant(text)) {
            return false;
        }
        let buttons = (!feedback_ref.is_empty()).then(|| {
            crate::controls::keyboard_from_json(&serde_json::json!([clite_cron::feedback::never_button(
                feedback_ref
            )]))
        });
        let Some(message_id) = self.reply(&source, text, None, buttons).await else {
            // Never arrived: take it out of the transcript, and do not count it as asked.
            runtime.retract_last_assistant(text);
            return false;
        };
        self.link_feedback(feedback_ref, &source, &message_id);
        true
    }

    /// A reaction to `message_id` in `source`'s chat is an answer to the suggestion
    /// `feedback_ref` (`clite_cron::feedback`).
    pub(crate) fn link_feedback(&self, feedback_ref: &str, source: &SessionSource, message_id: &str) {
        if feedback_ref.is_empty() || message_id.is_empty() {
            return;
        }
        let home = clite_cron::Autonomy::for_home(&self.paths, &self.config());
        home.feedback.link_message(feedback_ref, &source.platform, &source.chat_id, message_id);
    }

    /// The answer to a message in the operator's chat that answers an approval request, a
    /// proposal or an escalated task ("ya a1b2c3", "ya <task id>", "#<task id> <answer>"). It is
    /// matched only against requests that exist; anything else is an ordinary message.
    pub(crate) fn answer_operator(&self, text: &str, source: &SessionSource) -> Option<String> {
        if !self.is_operator_chat(source) {
            return None;
        }
        let now = now_seconds();
        clite_cron::initiative::InitiativeState::for_home(&self.paths).note_user_message(now);
        let home = clite_cron::Autonomy::for_home(&self.paths, &self.config());
        home.handle_operator_message(text, &operator_name(source), now)
    }

    /// A reaction in the operator chat on one of C-lite's own suggestions: a thumbs up or down
    /// tells it whether more like that is wanted. Anyone else's reaction is ignored.
    pub fn handle_reaction(
        &self,
        source: &SessionSource,
        message_id: &str,
        emojis: &[String],
    ) -> Option<&'static str> {
        if !self.is_authorized(source) || !self.is_operator_chat(source) {
            return None;
        }
        let config = self.config();
        let autonomy = clite_cron::Autonomy::for_home(&self.paths, &config);
        let emojis: Vec<&str> = emojis.iter().map(String::as_str).collect();
        let now = now_seconds();
        autonomy.feedback.react(
            &source.platform,
            &source.chat_id,
            message_id,
            &emojis,
            &operator_name(source),
            now,
        )
    }

    /// An operator's button on an autonomous-loop approval, escalated question, proposal or
    /// suggestion (port of `runner.py` `handle_operator_callback`). Only an authorized user may
    /// press it, and only in the operator chat; the answer is recorded through
    /// [`clite_cron::Autonomy::answer_button`] and the buttons are removed, so a second press,
    /// by anyone, changes nothing.
    pub(crate) async fn operator_callback(&self, event: &CallbackEvent) {
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        if !self.is_authorized(&event.source) || !self.is_operator_chat(&event.source) {
            adapter.answer_callback(&event.callback_id, "You are not the operator of this agent.").await;
            return;
        }
        let home = clite_cron::Autonomy::for_home(&self.paths, &self.config());
        let Some((toast, text)) =
            home.answer_button(&event.data, &operator_name(&event.source), now_seconds())
        else {
            adapter.answer_callback(&event.callback_id, "Unsupported action.").await;
            return;
        };
        adapter.answer_callback(&event.callback_id, &toast).await;
        if !event.message_id.is_empty() {
            adapter.edit_with_buttons(&event.source.chat_id, &event.message_id, &text, Vec::new()).await;
        }
    }
}
