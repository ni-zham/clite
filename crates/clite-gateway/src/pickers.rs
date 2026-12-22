//! The `/model` and `/reasoning` pickers' policy (port of `model_picker.py` and
//! `reasoning_picker.py`): when buttons are offered, who may tap them, what a tap changes.
//!
//! [`crate::controls`] draws the pickers; this module decides. An argument-less `/model` or
//! `/reasoning` on a platform that can show buttons gets a picker bound to the session that
//! asked and to the message it was sent as. Every tap is checked again as a message would be
//! (the tapper is authorized, owns the picker, taps it in its chat, thread and message, and
//! the session still exists and is idle) before it pages, goes back, cancels, picks a
//! provider, or changes the session. Changes go through the runtime's slash commands, as if
//! typed.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;

use crate::controls::{
    MODEL_PICKER_PREFIX, ModelPicker, REASONING_PICKER_PREFIX, groups_from_models, model_picker_view,
    reasoning_choices, reasoning_picker_view, visible_models,
};
use crate::event::{CallbackEvent, SessionSource};
use crate::platform::Platform;
use crate::runner::Runner;
use crate::session::GatewaySession;

const MODEL_EXPIRED: &str = "This model picker has expired. Run /model again.";
const MODEL_BUSY: &str = "The model change has to wait until the current turn ends.";
const MODEL_INVALID: &str = "Invalid model selection.";
const REASONING_EXPIRED: &str = "This picker has expired. Run /reasoning again.";
const REASONING_BUSY: &str = "The change has to wait until the current turn ends.";
const REASONING_INVALID: &str = "Invalid reasoning selection.";

/// A `/reasoning` picker owned by one authorized gateway session.
#[derive(Debug, Clone)]
struct ReasoningPicker {
    session_key: String,
    source: SessionSource,
    message_id: String,
}

/// The open pickers of one runner, by key.
#[derive(Default)]
pub(crate) struct Pickers {
    models: Mutex<HashMap<String, ModelPicker>>,
    reasoning: Mutex<HashMap<String, ReasoningPicker>>,
}

/// Whether `event` is a tap by the picker's owner, in its chat and thread, on its message.
fn owns(source: &SessionSource, message_id: &str, event: &CallbackEvent) -> bool {
    source.platform == event.source.platform
        && source.user_id == event.source.user_id
        && source.chat_id == event.source.chat_id
        && source.thread_id == event.source.thread_id
        && message_id == event.message_id
}

/// Whether a picker can be shown on `adapter`: it needs buttons, and every tap redraws the
/// picker in place, so the platform must edit messages too (WhatsApp cannot; it answers
/// `/model` and `/reasoning` in text).
fn redraws_buttons(adapter: &dyn Platform) -> bool {
    adapter.can_send_buttons() && adapter.can_edit()
}

/// `items` without repeats, first occurrence kept.
fn dedup(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

/// The parts of a picker's callback data: `prefix:key:action[:value]`.
fn split_data<'a>(data: &'a str, prefix: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let parts: Vec<&str> = data.splitn(4, ':').collect();
    if !(3..=4).contains(&parts.len()) || parts[0] != prefix {
        return None;
    }
    Some((parts[1], parts[2], parts.get(3).copied().unwrap_or("")))
}

impl Runner {
    // ── /model ───────────────────────────────────────────────────────────────────────────

    /// The button form of an argument-less `/model`, on platforms that can show buttons.
    /// `false` when no picker was sent (the caller answers in text instead).
    pub(crate) async fn offer_model_picker(&self, session: &GatewaySession, source: &SessionSource) -> bool {
        let Some(adapter) = self.adapter(&source.platform).filter(|a| redraws_buttons(a.as_ref())) else {
            return false;
        };
        let runtime = session.runtime();
        let route = runtime.agent().route();
        let mut providers: Vec<String> = clite_providers::list_providers(&runtime.paths(), &runtime.config())
            .into_iter()
            .filter(|p| p.configured)
            .map(|p| p.name)
            .collect();
        if !providers.contains(&route.provider) {
            providers.insert(0, route.provider.clone());
        }
        let providers = dedup(providers);
        if providers.is_empty() {
            return false;
        }
        let mut picker = ModelPicker {
            key: crate::token(4),
            session_key: session.key.clone(),
            source: source.clone(),
            providers,
            ..ModelPicker::default()
        };
        let (text, keyboard) =
            model_picker_view(&mut picker, &route.provider, &route.model, adapter.max_button_label_bytes());
        let Some(message_id) =
            self.reply(source, &text, None, Some(keyboard)).await.filter(|id| !id.is_empty())
        else {
            tracing::warn!("could not send the model picker");
            return false;
        };
        picker.message_id = message_id;
        let mut open = self.pickers.models.lock().unwrap();
        open.retain(|_, p| p.session_key != session.key); // one per chat, the last one asked for
        open.insert(picker.key.clone(), picker);
        true
    }

    /// Apply a model picker tap after the usual authorization and busy checks.
    pub(crate) async fn model_picker_callback(&self, event: &CallbackEvent) {
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        let answer = |text: &'static str| {
            let adapter = adapter.clone();
            let id = event.callback_id.clone();
            async move { adapter.answer_callback(&id, text).await }
        };
        let Some((key, action, value)) = split_data(&event.data, MODEL_PICKER_PREFIX) else {
            answer(MODEL_INVALID).await;
            return;
        };
        if !self.is_authorized(&event.source) {
            answer("You are not authorized.").await;
            return;
        }
        let picker = self.pickers.models.lock().unwrap().get(key).cloned();
        let Some(mut picker) = picker.filter(|p| owns(&p.source, &p.message_id, event)) else {
            answer(MODEL_EXPIRED).await;
            return;
        };
        let Some(session) = self.session(&picker.session_key) else {
            answer(MODEL_EXPIRED).await;
            return;
        };
        if session.busy() {
            answer(MODEL_BUSY).await;
            return;
        }
        match action {
            "noop" => answer("").await,
            "cancel" => {
                adapter
                    .edit_with_buttons(
                        &event.source.chat_id,
                        &event.message_id,
                        "Model selection cancelled.",
                        Vec::new(),
                    )
                    .await;
                self.pickers.models.lock().unwrap().remove(key);
                answer("").await;
            }
            "page" => match value.parse::<i64>() {
                Ok(page) => {
                    picker.page = page.max(0) as usize;
                    self.redraw_model_picker(adapter.as_ref(), event, &session, picker).await;
                }
                Err(_) => answer("Invalid model page.").await,
            },
            "back" => {
                // One step back: a group's model list returns to its groups, a group step
                // returns to the providers, and a flat provider's model list to the providers.
                // (The provider's models stay while its groups are shown, so a group picked
                // again still lists them.)
                if picker.group.is_some() && !picker.groups.is_empty() {
                    picker.group = None;
                } else {
                    picker.provider = None;
                    picker.groups.clear();
                    picker.group = None;
                    picker.models.clear();
                }
                picker.page = 0;
                self.redraw_model_picker(adapter.as_ref(), event, &session, picker).await;
            }
            "provider" => {
                let Some(provider) =
                    value.parse::<usize>().ok().and_then(|i| picker.providers.get(i).cloned())
                else {
                    answer("Invalid provider selection.").await;
                    return;
                };
                let models = self.models_for(&session, &provider);
                if models.is_empty() {
                    answer("That provider has no models available.").await;
                    return;
                }
                let grouped = clite_providers::get_profile(&provider, &session.runtime().config())
                    .is_some_and(|p| p.grouped_models);
                picker.groups = if grouped { groups_from_models(&models) } else { Vec::new() };
                picker.provider = Some(provider);
                picker.models = models;
                picker.group = None;
                picker.page = 0;
                self.redraw_model_picker(adapter.as_ref(), event, &session, picker).await;
            }
            "group" => {
                let Some(group) = value.parse::<usize>().ok().and_then(|i| picker.groups.get(i).cloned())
                else {
                    answer("Invalid group selection.").await;
                    return;
                };
                picker.group = Some(group);
                picker.page = 0;
                self.redraw_model_picker(adapter.as_ref(), event, &session, picker).await;
            }
            "select" => {
                let model = value.parse::<usize>().ok().and_then(|i| visible_models(&picker).get(i).cloned());
                let (Some(provider), Some(model)) = (picker.provider.clone(), model) else {
                    answer(MODEL_INVALID).await;
                    return;
                };
                let runtime = session.runtime();
                let result = runtime.slash(&format!("/model {provider}:{model}")).await;
                let switched = result.data.get("success").and_then(Value::as_bool) == Some(true);
                let text = if switched {
                    format!("Switched to {}.", runtime.agent().route().model)
                } else {
                    result.text
                };
                adapter.edit_with_buttons(&event.source.chat_id, &event.message_id, &text, Vec::new()).await;
                if switched {
                    self.pickers.models.lock().unwrap().remove(key);
                    answer("Model switched.").await;
                } else {
                    answer("Could not switch model.").await;
                }
            }
            _ => answer(MODEL_INVALID).await,
        }
    }

    /// The models a picker lists for `provider`: the current model first when the provider
    /// is the session's own and its list lacks it.
    fn models_for(&self, session: &GatewaySession, provider: &str) -> Vec<String> {
        let runtime = session.runtime();
        let route = runtime.agent().route();
        let mut models = clite_providers::list_models(&runtime.paths(), &runtime.config(), provider);
        if provider == route.provider && !route.model.is_empty() && !models.contains(&route.model) {
            models.insert(0, route.model);
        }
        dedup(models)
    }

    /// Show the picker's current step in place, keep its new state, and acknowledge the tap.
    async fn redraw_model_picker(
        &self,
        adapter: &dyn Platform,
        event: &CallbackEvent,
        session: &GatewaySession,
        mut picker: ModelPicker,
    ) {
        let route = session.runtime().agent().route();
        let (text, keyboard) =
            model_picker_view(&mut picker, &route.provider, &route.model, adapter.max_button_label_bytes());
        adapter.edit_with_buttons(&event.source.chat_id, &event.message_id, &text, keyboard).await;
        self.pickers.models.lock().unwrap().insert(picker.key.clone(), picker);
        adapter.answer_callback(&event.callback_id, "").await;
    }

    // ── /reasoning ───────────────────────────────────────────────────────────────────────

    /// The button form of an argument-less `/reasoning`, on platforms that can show buttons.
    pub(crate) async fn offer_reasoning_picker(
        &self,
        session: &GatewaySession,
        source: &SessionSource,
    ) -> bool {
        let Some(adapter) = self.adapter(&source.platform).filter(|a| redraws_buttons(a.as_ref())) else {
            return false;
        };
        let key = crate::token(4);
        let current = session.runtime().agent().reasoning_effort();
        let (text, keyboard) = reasoning_picker_view(&key, &current, adapter.max_button_label_bytes());
        let Some(message_id) =
            self.reply(source, &text, None, Some(keyboard)).await.filter(|id| !id.is_empty())
        else {
            tracing::warn!("could not send the reasoning picker");
            return false;
        };
        let picker = ReasoningPicker { session_key: session.key.clone(), source: source.clone(), message_id };
        let mut open = self.pickers.reasoning.lock().unwrap();
        open.retain(|_, p| p.session_key != session.key); // one per chat, the last one asked for
        open.insert(key, picker);
        true
    }

    /// Apply a reasoning picker tap after the usual authorization and busy checks.
    pub(crate) async fn reasoning_picker_callback(&self, event: &CallbackEvent) {
        let Some(adapter) = self.adapter(&event.source.platform) else { return };
        let Some((key, action, value)) = split_data(&event.data, REASONING_PICKER_PREFIX) else {
            adapter.answer_callback(&event.callback_id, REASONING_INVALID).await;
            return;
        };
        if !self.is_authorized(&event.source) {
            adapter.answer_callback(&event.callback_id, "You are not authorized.").await;
            return;
        }
        let picker = self.pickers.reasoning.lock().unwrap().get(key).cloned();
        let session = match picker.as_ref().filter(|p| owns(&p.source, &p.message_id, event)) {
            Some(p) => self.session(&p.session_key),
            None => None,
        };
        let Some(session) = session else {
            adapter.answer_callback(&event.callback_id, REASONING_EXPIRED).await;
            return;
        };
        let chat = &event.source.chat_id;
        match action {
            "cancel" => {
                adapter
                    .edit_with_buttons(chat, &event.message_id, "Reasoning effort unchanged.", Vec::new())
                    .await;
                self.pickers.reasoning.lock().unwrap().remove(key);
                adapter.answer_callback(&event.callback_id, "").await;
            }
            "set" if reasoning_choices().contains(&value) => {
                if session.busy() {
                    adapter.answer_callback(&event.callback_id, REASONING_BUSY).await;
                    return;
                }
                let result = session.runtime().slash(&format!("/reasoning {value}")).await;
                adapter.edit_with_buttons(chat, &event.message_id, &result.text, Vec::new()).await;
                self.pickers.reasoning.lock().unwrap().remove(key);
                let note =
                    if result.is_error { "Could not set reasoning effort." } else { "Reasoning effort set." };
                adapter.answer_callback(&event.callback_id, note).await;
            }
            _ => adapter.answer_callback(&event.callback_id, REASONING_INVALID).await,
        }
    }
}
