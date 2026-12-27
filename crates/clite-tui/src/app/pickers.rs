//! The list pickers (`/model`, `/sessions`): type to filter, arrows to move, Enter to pick.
//!
//! `/model` has two steps when more than one provider is ready: the providers first, then the
//! models of the one picked. The model list keeps the provider list it came from, so ← (or Esc,
//! or Backspace on an empty filter) goes back to it as it was left.

use crate::input::{Key, KeyCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    /// The first step of `/model`: picking it opens that provider's models.
    Provider,
    Model,
    Session,
}

/// What `/model` can switch to: the provider and model in use, and every ready provider's
/// models (the one in use first).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelChoices {
    pub provider: String,
    pub current: String,
    pub groups: Vec<ModelGroup>,
}

impl ModelChoices {
    /// One provider's list, the old shape of `/model`'s answer.
    pub fn single(provider: &str, current: &str, models: Vec<String>) -> Self {
        ModelChoices {
            provider: provider.into(),
            current: current.into(),
            groups: vec![ModelGroup { provider: provider.into(), label: provider.into(), models }],
        }
    }

    /// The first step: one row per provider with models. The one in use is marked.
    pub fn provider_picker(&self) -> Picker {
        let items = self
            .groups
            .iter()
            .filter(|g| !g.models.is_empty())
            .map(|g| {
                let n = g.models.len();
                let count = format!("{n} model{}", if n == 1 { "" } else { "s" });
                let in_use = g.provider == self.provider;
                PickItem {
                    label: if g.label.is_empty() { g.provider.clone() } else { g.label.clone() },
                    detail: if in_use { format!("{count} · {} in use", self.current) } else { count },
                    value: g.provider.clone(),
                    current: in_use,
                }
            })
            .collect();
        Picker::new(PickerKind::Provider, "Switch model", items)
    }

    /// The second step: `provider`'s models. Picking one sends `/model <value>`: the bare id for
    /// the provider in use, `provider:model` for another.
    pub fn model_picker(&self, provider: &str) -> Option<Picker> {
        let group = self.groups.iter().find(|g| g.provider == provider)?;
        let in_use = group.provider == self.provider;
        let items = group
            .models
            .iter()
            .map(|m| PickItem {
                label: m.clone(),
                detail: String::new(),
                value: if in_use { m.clone() } else { format!("{provider}:{m}") },
                current: in_use && *m == self.current,
            })
            .collect();
        let name = if group.label.is_empty() { &group.provider } else { &group.label };
        let title =
            if self.ready_groups() > 1 { format!("Switch model › {name}") } else { "Switch model".into() };
        Some(Picker::new(PickerKind::Model, title, items))
    }

    /// How many providers have models to pick.
    pub fn ready_groups(&self) -> usize {
        self.groups.iter().filter(|g| !g.models.is_empty()).count()
    }
}

/// One provider's models, as `/model` lists them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelGroup {
    /// The provider's id (`/model <provider>:<model>`).
    pub provider: String,
    /// Its name as shown.
    pub label: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PickItem {
    pub label: String,
    pub detail: String,
    /// What picking it sends (a model name, a session id).
    pub value: String,
    pub current: bool,
}

#[derive(Debug, Clone)]
pub struct Picker {
    pub kind: PickerKind,
    pub title: String,
    pub items: Vec<PickItem>,
    pub filter: String,
    pub selected: usize,
    /// The step this one was opened from (the provider list of a model list).
    pub parent: Option<Box<Picker>>,
}

pub enum PickerOutcome {
    Pick(String),
    /// Back to [`Picker::parent`].
    Back,
    Close,
}

impl Picker {
    pub fn new(kind: PickerKind, title: impl Into<String>, items: Vec<PickItem>) -> Self {
        let selected = items.iter().position(|i| i.current).unwrap_or(0);
        Picker { kind, title: title.into(), items, filter: String::new(), selected, parent: None }
    }

    /// This picker as a step under `parent`.
    pub fn under(mut self, parent: Picker) -> Self {
        self.parent = Some(Box::new(parent));
        self
    }

    /// The keys line under the list.
    pub fn hint(&self) -> &'static str {
        match (self.kind, self.parent.is_some()) {
            (PickerKind::Provider, _) => "↑↓ move · enter or → open · esc close",
            (_, true) => "↑↓ move · enter pick · ← or esc back · ctrl+c close",
            _ => "↑↓ move · enter pick · esc close",
        }
    }

    /// Indices of the items the filter keeps (every word must appear, any case).
    pub fn visible(&self) -> Vec<usize> {
        let words: Vec<String> = self.filter.split_whitespace().map(str::to_lowercase).collect();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                let hay = format!("{} {}", it.label, it.detail).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn clamp(&mut self) {
        let n = self.visible().len();
        if n == 0 {
            self.selected = 0;
        } else if self.selected >= n {
            self.selected = n - 1;
        }
    }

    pub fn move_by(&mut self, delta: isize) {
        let n = self.visible().len();
        if n == 0 {
            return;
        }
        let cur = self.selected as isize + delta;
        self.selected = cur.clamp(0, n as isize - 1) as usize;
    }

    pub fn key(&mut self, key: Key) -> Option<PickerOutcome> {
        let back = self.parent.is_some();
        match key.code {
            KeyCode::Esc if back => return Some(PickerOutcome::Back),
            KeyCode::Esc => return Some(PickerOutcome::Close),
            _ if key.is_ctrl('c') => return Some(PickerOutcome::Close),
            KeyCode::Left if back => return Some(PickerOutcome::Back),
            KeyCode::Backspace if back && self.filter.is_empty() => return Some(PickerOutcome::Back),
            KeyCode::Right if self.kind == PickerKind::Provider => return self.pick(),
            KeyCode::Up => {
                let n = self.visible().len();
                self.selected = if self.selected == 0 { n.saturating_sub(1) } else { self.selected - 1 };
            }
            KeyCode::Down | KeyCode::Tab => {
                let n = self.visible().len();
                self.selected = if self.selected + 1 >= n { 0 } else { self.selected + 1 };
            }
            KeyCode::PageUp => self.move_by(-10),
            KeyCode::PageDown => self.move_by(10),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = self.visible().len().saturating_sub(1),
            KeyCode::Enter => return self.pick(),
            KeyCode::Backspace => {
                self.filter.pop();
                self.clamp();
            }
            KeyCode::Char(c) if !key.mods.ctrl && !key.mods.alt => {
                self.filter.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        None
    }

    fn pick(&self) -> Option<PickerOutcome> {
        let vis = self.visible();
        vis.get(self.selected).map(|i| PickerOutcome::Pick(self.items[*i].value.clone()))
    }

    pub fn paste(&mut self, text: &str) {
        self.filter.push_str(text.lines().next().unwrap_or(""));
        self.selected = 0;
    }
}

/// "just now", "5m ago", "3h ago", "2d ago" for a unix timestamp.
pub fn relative_time(ts: f64, now: f64) -> String {
    if ts <= 0.0 {
        return "never".into();
    }
    let secs = (now - ts).max(0.0) as u64;
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker() -> Picker {
        let items = ["gpt-4o", "gpt-4o-mini", "claude-sonnet", "llama-3"]
            .iter()
            .map(|m| PickItem {
                label: m.to_string(),
                detail: String::new(),
                value: m.to_string(),
                current: *m == "claude-sonnet",
            })
            .collect();
        Picker::new(PickerKind::Model, "Model", items)
    }

    #[test]
    fn opens_on_the_current_item() {
        assert_eq!(picker().selected, 2);
    }

    #[test]
    fn typing_filters_and_enter_picks() {
        let mut p = picker();
        for c in "mini".chars() {
            p.key(Key::ch(c));
        }
        assert_eq!(p.visible(), vec![1]);
        match p.key(Key::plain(KeyCode::Enter)) {
            Some(PickerOutcome::Pick(v)) => assert_eq!(v, "gpt-4o-mini"),
            _ => panic!("expected a pick"),
        }
    }

    #[test]
    fn arrows_wrap_and_esc_closes() {
        let mut p = picker();
        p.key(Key::plain(KeyCode::Down));
        p.key(Key::plain(KeyCode::Down));
        assert_eq!(p.selected, 0);
        assert!(matches!(p.key(Key::plain(KeyCode::Esc)), Some(PickerOutcome::Close)));
    }

    #[test]
    fn an_empty_filter_result_picks_nothing() {
        let mut p = picker();
        for c in "zzz".chars() {
            p.key(Key::ch(c));
        }
        assert!(p.key(Key::plain(KeyCode::Enter)).is_none());
    }

    #[test]
    fn relative_times() {
        assert_eq!(relative_time(100.0, 130.0), "just now");
        assert_eq!(relative_time(0.0, 130.0), "never");
        assert_eq!(relative_time(0.5, 7200.5), "2h ago");
    }
}
