//! Learning from the user's corrections, and doubting what turned out wrong (port of
//! `agent/memory/corrections.py`).
//!
//! When a message reads as a correction (it opens with, or soon contains, a correcting
//! phrase, and there was a previous answer to correct):
//!
//! * the correction is kept as a `lesson` with entity `correction` in the vault. The same
//!   correction given again raises its confidence (the vault merges near-duplicates); from
//!   [`RULE_CONFIDENCE`] it is shown as a rule, not a hint;
//! * every vault fact that was shown with the corrected answer loses confidence
//!   ([`CORRECTION_PENALTY`]), until it is shown as unverified and eventually forgotten by
//!   the vault's decay, never silently rewritten.

use once_cell::sync::Lazy;
use regex::Regex;

use crate::vault::{Item, MemoryVault, NewItem, VaultError, day, now};

pub const CORRECTION_PENALTY: f64 = 0.15;
pub const RULE_CONFIDENCE: f64 = 0.85;
pub const UNVERIFIED_BELOW: f64 = 0.6;
pub const UNVERIFIED_AGE_DAYS: f64 = 90.0;
pub const HYPOTHESIS_BELOW: f64 = 0.5;

// Phrases that correct, not phrases that merely contain a correcting word: "salah satu" (one
// of), "harus" (must), "maksudnya?" and "yang benar saja" (no way) are not corrections.
static CORRECTION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?is)^.{0,40}?(",
        r"\bbukan\s+(gitu|begitu|itu\s+maksud|yang\s+itu|yang\s+saya|yang\s+gw|yang\s+aku)\b",
        r"|\b(itu|kamu|masih|jawabanmu|jawaban\s+kamu|hasilnya)\s+(salah|keliru)\b",
        r"|\bsalah\s*[,.!]|\bkeliru\s*[,.!]",
        r"|\bmaksud\s*(ku|gw|gue|saya|aku)\b|\byang\s+(saya|gw|aku)\s+maksud\b",
        r"|\byang\s+(benar|bener)\s+(itu|adalah|harusnya)\b|\bharusnya\s+(bukan|pakai|pake|itu)\b|\bseharusnya\b",
        r"|\bjangan\s+(gitu|begitu)\b",
        r"|\bthat'?s\s+(wrong|not\s+(it|right|what\s+i))\b|\bnot\s+what\s+i\s+(asked|meant|wanted)\b",
        r"|\bi\s+meant\b|\byou\s+misunderstood\b",
        r")"
    ))
    .unwrap()
});
// Bare "wrong"/"no"/"salah" correct only when they open the message ("what is wrong with..."
// asks). "salah satu" (one of) is not a correction; checked by hand (no lookahead here).
static OPENING_WORD: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\s*(wrong|incorrect|nope|salah|keliru)\b").unwrap());
static NOT_SATU: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^\s+satu").unwrap());
static OPENING_NO: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\s*no[,.!]\s+(it|that|the|you|not|i)\b").unwrap());

pub fn is_correction(text: &str) -> bool {
    let head: String = text.trim().chars().take(300).collect();
    if CORRECTION.is_match(&head) || OPENING_NO.is_match(&head) {
        return true;
    }
    match OPENING_WORD.find(&head) {
        Some(m) => !NOT_SATU.is_match(&head[m.end()..]),
        None => false,
    }
}

fn squash(text: &str, n: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(n).collect()
}

/// Keep the correction as a lesson; returns its vault id.
pub fn remember_correction(
    vault: &MemoryVault,
    correction: &str,
    asked: &str,
    answered: &str,
) -> Result<i64, VaultError> {
    let text = squash(correction, 400);
    let context = format!("asked: {} | answered: {}", squash(asked, 160), squash(answered, 160));
    let context: String = context.chars().take(400).collect();
    let (id, _) = vault.add(
        NewItem::new("lesson", &format!("User correction: {text}"))
            .entity("correction")
            .tags(&[&context])
            .source("correction")
            .origin("user_said")
            .confidence(0.7),
    )?;
    Ok(id)
}

/// How sure to be about a vault item, as a suffix for its line in the prompt.
pub fn label(item: &Item, now_at: Option<f64>) -> String {
    let current = now_at.unwrap_or_else(now);
    if item.kind == "lesson" && item.entity == "correction" {
        return if item.confidence >= RULE_CONFIDENCE {
            " (rule: the user corrected this more than once)".into()
        } else {
            String::new()
        };
    }
    if item.kind == "lesson" && item.confidence < HYPOTHESIS_BELOW {
        return " (hypothesis: did not hold up in recent tasks)".into();
    }
    let created = if item.created_at != 0.0 { item.created_at } else { current };
    let old = current - created > UNVERIFIED_AGE_DAYS * 86400.0 && item.use_count == 0;
    if item.confidence < UNVERIFIED_BELOW || old {
        return format!(" (unverified, from {}: check or ask before relying on it)", day(Some(created)));
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrections_are_recognised() {
        for text in [
            "bukan gitu, yang benar pakai pnpm",
            "salah, itu bukan file nya",
            "That's wrong, I use yarn",
            "no, it is the other server",
            "Wrong. The port is 8080",
            "maksudku folder yang lain",
            "you misunderstood the task",
        ] {
            assert!(is_correction(text), "{text}");
        }
        for text in [
            "salah satu file rusak",
            "what is wrong with this build?",
            "no thanks",
            "harus jalan jam 5",
            "yang benar saja",
            "maksudnya apa?",
        ] {
            assert!(!is_correction(text), "{text}");
        }
    }

    #[test]
    fn labels() {
        let mut item = Item {
            kind: "lesson".into(),
            entity: "correction".into(),
            confidence: 0.9,
            ..Default::default()
        };
        assert!(label(&item, Some(1e9)).contains("rule"));
        item.confidence = 0.7;
        assert_eq!(label(&item, Some(1e9)), "");
        let fact = Item { kind: "fact".into(), confidence: 0.4, created_at: 1e9, ..Default::default() };
        assert!(label(&fact, Some(1e9)).starts_with(" (unverified, from "));
        let old = Item { kind: "fact".into(), confidence: 0.9, created_at: 1e9, ..Default::default() };
        assert!(label(&old, Some(1e9 + 91.0 * 86400.0)).contains("unverified"));
        let used = Item { use_count: 2, ..old.clone() };
        assert_eq!(label(&used, Some(1e9 + 91.0 * 86400.0)), "");
        let lesson = Item { kind: "lesson".into(), confidence: 0.3, ..Default::default() };
        assert!(label(&lesson, None).contains("hypothesis"));
    }
}
