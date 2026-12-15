//! The list pickers (`/model`, `/sessions`): type to filter, arrows to move, Enter to pick.

use crate::input::{Key, KeyCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Model,
    Session,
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
}

pub enum PickerOutcome {
    Pick(String),
    Close,
}

impl Picker {
    pub fn new(kind: PickerKind, title: impl Into<String>, items: Vec<PickItem>) -> Self {
        let selected = items.iter().position(|i| i.current).unwrap_or(0);
        Picker { kind, title: title.into(), items, filter: String::new(), selected }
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
        match key.code {
            KeyCode::Esc => return Some(PickerOutcome::Close),
            _ if key.is_ctrl('c') => return Some(PickerOutcome::Close),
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
            KeyCode::Enter => {
                let vis = self.visible();
                return vis.get(self.selected).map(|i| PickerOutcome::Pick(self.items[*i].value.clone()));
            }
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
