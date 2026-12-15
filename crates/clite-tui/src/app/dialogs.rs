//! The approval card and the clarify dialog, as pure state.
//!
//! A card can open while the user is still typing. Those keystrokes must not answer it: an
//! Enter or an `o` typed for the draft would approve a command nobody has read. For
//! [`GUARD`] after it opens, a card takes no answer except a refusal (Esc, Ctrl+C, `d`),
//! which is always safe.

use std::time::{Duration, Instant};

use clite_core::{ApprovalChoice, ApprovalRequest};

use super::composer::Composer;
use crate::input::{Key, KeyCode};

pub const GUARD: Duration = Duration::from_millis(500);

/// The answers a card shows, in the usual order: what the runtime offered, with once and deny
/// always there. Nothing offered means nothing can be remembered: once and deny.
pub fn offered_choices(choices: &[ApprovalChoice]) -> Vec<ApprovalChoice> {
    ApprovalChoice::ALL
        .into_iter()
        .filter(|c| matches!(c, ApprovalChoice::Once | ApprovalChoice::Deny) || choices.contains(c))
        .collect()
}

/// True when the runtime held back "session" and "always": the command is asked every time.
pub fn asks_every_time(offered: &[ApprovalChoice]) -> bool {
    !offered.contains(&ApprovalChoice::Session) && !offered.contains(&ApprovalChoice::Always)
}

pub fn choice_key(c: ApprovalChoice) -> char {
    match c {
        ApprovalChoice::Once => 'o',
        ApprovalChoice::Session => 's',
        ApprovalChoice::Always => 'a',
        ApprovalChoice::Deny => 'd',
    }
}

pub fn choice_label(c: ApprovalChoice) -> &'static str {
    match c {
        ApprovalChoice::Once => "once",
        ApprovalChoice::Session => "this session",
        ApprovalChoice::Always => "always",
        ApprovalChoice::Deny => "deny",
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalCard {
    pub id: u64,
    pub request: ApprovalRequest,
    pub offered: Vec<ApprovalChoice>,
    pub selected: usize,
    pub opened: Instant,
}

impl ApprovalCard {
    pub fn new(id: u64, request: ApprovalRequest, now: Instant) -> Self {
        let offered = offered_choices(&request.choices);
        ApprovalCard { id, request, offered, selected: 0, opened: now }
    }

    /// A key on the card: the answer, if it gave one.
    pub fn key(&mut self, key: Key, now: Instant) -> Option<ApprovalChoice> {
        let last = self.offered.len().saturating_sub(1);
        let lower = match key.code {
            KeyCode::Char(c) if !key.mods.ctrl && !key.mods.alt => Some(c.to_ascii_lowercase()),
            _ => None,
        };
        if key.code == KeyCode::Esc || key.is_ctrl('c') || lower == Some('d') || lower == Some('n') {
            return Some(ApprovalChoice::Deny);
        }
        match key.code {
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab => {
                self.selected = if self.selected == 0 { last } else { self.selected - 1 };
                return None;
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                self.selected = if self.selected >= last { 0 } else { self.selected + 1 };
                return None;
            }
            _ => {}
        }
        if now.duration_since(self.opened) < GUARD {
            return None;
        }
        if key.code == KeyCode::Enter {
            return Some(self.offered.get(self.selected).copied().unwrap_or(ApprovalChoice::Deny));
        }
        let c = lower?;
        let choice = match c {
            'o' | 'y' => ApprovalChoice::Once,
            's' => ApprovalChoice::Session,
            'a' => ApprovalChoice::Always,
            _ => return None,
        };
        // An answer that was not offered is never sent.
        self.offered.contains(&choice).then_some(choice)
    }
}

/// A clarify answer: a number picks that choice (1-based), anything else is taken as typed.
pub fn parse_clarify_answer(input: &str, choices: &[String]) -> String {
    let t = input.trim();
    if let Ok(n) = t.parse::<usize>()
        && n >= 1
        && n <= choices.len()
    {
        return choices[n - 1].clone();
    }
    t.to_string()
}

#[derive(Debug, Clone)]
pub struct ClarifyCard {
    pub id: u64,
    pub question: String,
    pub choices: Vec<String>,
    pub selected: usize,
    pub input: Composer,
    pub opened: Instant,
}

impl ClarifyCard {
    pub fn new(id: u64, question: String, choices: Vec<String>, now: Instant) -> Self {
        ClarifyCard { id, question, choices, selected: 0, input: Composer::new(), opened: now }
    }

    /// A key: `Some(Some(answer))` answers, `Some(None)` skips the question, None keeps it open.
    pub fn key(&mut self, key: Key, now: Instant) -> Option<Option<String>> {
        if key.code == KeyCode::Esc || key.is_ctrl('c') {
            return Some(None);
        }
        match key.code {
            KeyCode::Up if !self.choices.is_empty() => {
                self.selected = self.selected.saturating_sub(1);
                return None;
            }
            KeyCode::Down if !self.choices.is_empty() => {
                self.selected = (self.selected + 1).min(self.choices.len() - 1);
                return None;
            }
            KeyCode::Enter => {
                if now.duration_since(self.opened) < GUARD {
                    return None;
                }
                let typed = self.input.text().trim().to_string();
                if typed.is_empty() {
                    return self.choices.get(self.selected).map(|c| Some(c.clone()));
                }
                return Some(Some(parse_clarify_answer(&typed, &self.choices)));
            }
            _ => {}
        }
        self.input.edit_key(key);
        None
    }
}

#[derive(Debug, Clone)]
pub enum Dialog {
    Approval(ApprovalCard),
    Clarify(ClarifyCard),
}

#[cfg(test)]
mod tests {
    use super::*;
    use ApprovalChoice::*;

    fn req(choices: Vec<ApprovalChoice>) -> ApprovalRequest {
        ApprovalRequest {
            command: "rm -rf build".into(),
            description: "recursive delete".into(),
            pattern_keys: vec!["rm".into()],
            choices,
            tool_name: "terminal".into(),
        }
    }

    #[test]
    fn choices_are_filtered_to_what_was_offered() {
        assert_eq!(offered_choices(&[Once, Session, Always, Deny]), vec![Once, Session, Always, Deny]);
        assert_eq!(offered_choices(&[Once, Deny]), vec![Once, Deny]);
        assert_eq!(offered_choices(&[Session]), vec![Once, Session, Deny]);
        assert_eq!(offered_choices(&[]), vec![Once, Deny]);
        assert!(asks_every_time(&[Once, Deny]));
        assert!(!asks_every_time(&[Once, Session, Deny]));
    }

    #[test]
    fn letters_answer_only_offered_choices() {
        let t0 = Instant::now();
        let later = t0 + GUARD + Duration::from_millis(1);
        let mut card = ApprovalCard::new(1, req(vec![Once, Deny]), t0);
        assert_eq!(card.key(Key::ch('a'), later), None, "always was not offered");
        assert_eq!(card.key(Key::ch('s'), later), None);
        assert_eq!(card.key(Key::ch('o'), later), Some(Once));
        let mut card = ApprovalCard::new(1, req(vec![Once, Session, Always, Deny]), t0);
        assert_eq!(card.key(Key::ch('a'), later), Some(Always));
    }

    #[test]
    fn the_guard_holds_back_everything_but_a_refusal() {
        let t0 = Instant::now();
        let mut card = ApprovalCard::new(1, req(vec![Once, Deny]), t0);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), t0), None);
        assert_eq!(card.key(Key::ch('o'), t0), None);
        assert_eq!(card.key(Key::plain(KeyCode::Esc), t0), Some(Deny));
        let mut card = ApprovalCard::new(1, req(vec![Once, Deny]), t0);
        assert_eq!(card.key(Key::ch('d'), t0), Some(Deny));
    }

    #[test]
    fn arrows_and_enter() {
        let t0 = Instant::now();
        let later = t0 + GUARD * 2;
        let mut card = ApprovalCard::new(1, req(vec![Once, Session, Always, Deny]), t0);
        card.key(Key::plain(KeyCode::Right), later);
        card.key(Key::plain(KeyCode::Right), later);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Always));
        let mut card = ApprovalCard::new(1, req(vec![Once, Deny]), t0);
        card.key(Key::plain(KeyCode::Left), later);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Deny));
    }

    #[test]
    fn clarify_choices_and_text() {
        let t0 = Instant::now();
        let later = t0 + GUARD * 2;
        let choices = vec!["red".to_string(), "blue".to_string()];
        let mut card = ClarifyCard::new(1, "colour?".into(), choices.clone(), t0);
        card.key(Key::plain(KeyCode::Down), later);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("blue".into())));
        let mut card = ClarifyCard::new(1, "colour?".into(), choices.clone(), t0);
        card.key(Key::ch('1'), later);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("red".into())));
        let mut card = ClarifyCard::new(1, "name?".into(), vec![], t0);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), None, "nothing typed yet");
        for c in "Bo".chars() {
            card.key(Key::ch(c), later);
        }
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("Bo".into())));
        assert_eq!(card.key(Key::plain(KeyCode::Esc), later), Some(None));
    }
}
