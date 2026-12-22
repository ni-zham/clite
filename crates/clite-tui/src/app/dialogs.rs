//! The approval card and the clarify dialog, as pure state.
//!
//! A card can open while the user is still typing. Those keystrokes must not answer it: an
//! Enter or an `o` typed for the draft would approve a command nobody has read. For
//! [`GUARD`] after it opens, a card takes no answer except a refusal (Esc, Ctrl+C, `d`),
//! which is always safe.

use std::time::{Duration, Instant};

use clite_core::{ApprovalChoice, ApprovalRequest, ClarifyChoice};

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

/// The clarify box: the suggested answers, then a last row where the user types their own.
/// The arrows move between rows; Enter takes the row; a digit picks that row at once; typing
/// anything else moves to the last row and starts the user's own answer.
#[derive(Debug, Clone)]
pub struct ClarifyCard {
    pub id: u64,
    pub question: String,
    pub choices: Vec<ClarifyChoice>,
    /// A row: `0..choices.len()` a choice, `choices.len()` the user's own answer.
    pub selected: usize,
    pub input: Composer,
    pub opened: Instant,
}

impl ClarifyCard {
    pub fn new(id: u64, question: String, choices: Vec<ClarifyChoice>, now: Instant) -> Self {
        ClarifyCard { id, question, choices, selected: 0, input: Composer::new(), opened: now }
    }

    /// The row of the user's own answer (the last).
    pub fn other_row(&self) -> usize {
        self.choices.len()
    }

    pub fn on_other(&self) -> bool {
        self.selected >= self.other_row()
    }

    /// Text pasted into the box goes to the user's own answer.
    pub fn paste(&mut self, text: &str) {
        self.selected = self.other_row();
        self.input.insert(text);
    }

    /// A click on `row`: a choice answers (once the guard is over), the last row takes typing.
    pub fn click(&mut self, row: usize, now: Instant) -> Option<Option<String>> {
        if row > self.other_row() {
            return None;
        }
        self.selected = row;
        if row == self.other_row() || now.duration_since(self.opened) < GUARD {
            return None;
        }
        self.choices.get(row).map(|c| Some(c.label.clone()))
    }

    /// A key: `Some(Some(answer))` answers, `Some(None)` skips the question, None keeps it open.
    pub fn key(&mut self, key: Key, now: Instant) -> Option<Option<String>> {
        if key.code == KeyCode::Esc || key.is_ctrl('c') {
            return Some(None);
        }
        let last = self.other_row();
        match key.code {
            KeyCode::Up | KeyCode::BackTab => {
                self.selected = self.selected.min(last).saturating_sub(1);
                return None;
            }
            KeyCode::Down | KeyCode::Tab => {
                self.selected = (self.selected + 1).min(last);
                return None;
            }
            KeyCode::Enter => {
                if now.duration_since(self.opened) < GUARD {
                    return None;
                }
                if !self.on_other() {
                    return self.choices.get(self.selected).map(|c| Some(c.label.clone()));
                }
                let typed = self.input.text().trim().to_string();
                return (!typed.is_empty()).then_some(Some(typed));
            }
            _ => {}
        }
        if self.on_other() {
            self.input.edit_key(key);
            return None;
        }
        // On a choice: a digit picks that row, any other character starts the user's own answer.
        let KeyCode::Char(c) = key.code else { return None };
        if key.mods.ctrl || key.mods.alt {
            return None;
        }
        if let Some(n) = c.to_digit(10).map(|d| d as usize)
            && (1..=last + 1).contains(&n)
        {
            self.selected = n - 1;
            if self.on_other() || now.duration_since(self.opened) < GUARD {
                return None;
            }
            return Some(Some(self.choices[n - 1].label.clone()));
        }
        self.selected = last;
        self.input.edit_key(key);
        None
    }
}

#[derive(Debug, Clone)]
pub enum Dialog {
    Approval(ApprovalCard),
    Clarify(ClarifyCard),
}

impl Dialog {
    pub fn id(&self) -> u64 {
        match self {
            Dialog::Approval(card) => card.id,
            Dialog::Clarify(card) => card.id,
        }
    }

    /// It is on screen from `now` on.
    pub fn open(&mut self, now: Instant) {
        match self {
            Dialog::Approval(card) => card.opened = now,
            Dialog::Clarify(card) => card.opened = now,
        }
    }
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

    fn choices(labels: &[&str]) -> Vec<ClarifyChoice> {
        labels.iter().map(|l| ClarifyChoice::new(*l)).collect()
    }

    #[test]
    fn clarify_arrows_digits_and_the_own_answer_row() {
        let t0 = Instant::now();
        let later = t0 + GUARD * 2;
        let mut card = ClarifyCard::new(1, "colour?".into(), choices(&["red", "blue"]), t0);
        card.key(Key::plain(KeyCode::Down), later);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("blue".into())));
        // A digit picks at once.
        let mut card = ClarifyCard::new(1, "colour?".into(), choices(&["red", "blue"]), t0);
        assert_eq!(card.key(Key::ch('1'), later), Some(Some("red".into())));
        // The last digit goes to the own-answer row and waits for words.
        let mut card = ClarifyCard::new(1, "colour?".into(), choices(&["red", "blue"]), t0);
        assert_eq!(card.key(Key::ch('3'), later), None);
        assert!(card.on_other());
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), None, "nothing typed yet");
        for c in "green 2".chars() {
            card.key(Key::ch(c), later);
        }
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("green 2".into())));
        // The arrows stop at both ends.
        let mut card = ClarifyCard::new(1, "colour?".into(), choices(&["red"]), t0);
        card.key(Key::plain(KeyCode::Up), later);
        assert_eq!(card.selected, 0);
        card.key(Key::plain(KeyCode::Down), later);
        card.key(Key::plain(KeyCode::Down), later);
        assert!(card.on_other());
        assert_eq!(card.key(Key::plain(KeyCode::Esc), later), Some(None));
    }

    #[test]
    fn clarify_typing_on_a_choice_starts_the_own_answer() {
        let t0 = Instant::now();
        let later = t0 + GUARD * 2;
        let mut card = ClarifyCard::new(1, "colour?".into(), choices(&["red", "blue"]), t0);
        for c in "teal".chars() {
            card.key(Key::ch(c), later);
        }
        assert!(card.on_other());
        assert_eq!(card.input.text(), "teal");
        // Going back up keeps the words; Enter there takes the choice.
        card.key(Key::plain(KeyCode::Up), later);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("blue".into())));
        // No choices: only the own-answer row.
        let mut card = ClarifyCard::new(1, "name?".into(), vec![], t0);
        assert!(card.on_other());
        assert_eq!(card.key(Key::ch('7'), later), None);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("7".into())));
    }

    #[test]
    fn clarify_holds_answers_during_the_guard_and_takes_clicks() {
        let t0 = Instant::now();
        let mut card = ClarifyCard::new(1, "colour?".into(), choices(&["red", "blue"]), t0);
        assert_eq!(card.key(Key::ch('2'), t0), None, "a digit typed for the draft does not answer");
        assert_eq!(card.selected, 1);
        assert_eq!(card.key(Key::plain(KeyCode::Enter), t0), None);
        assert_eq!(card.click(0, t0), None);
        assert_eq!(card.selected, 0);
        let later = t0 + GUARD * 2;
        assert_eq!(card.click(1, later), Some(Some("blue".into())));
        assert_eq!(card.click(2, later), None, "the own-answer row takes typing");
        assert!(card.on_other());
        assert_eq!(card.click(9, later), None);
        card.paste("magenta");
        assert_eq!(card.key(Key::plain(KeyCode::Enter), later), Some(Some("magenta".into())));
    }
}
