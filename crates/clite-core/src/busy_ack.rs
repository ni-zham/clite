//! A short answer to a message that arrives while the agent is still busy with the last one,
//! so the user knows it landed: "Oke baik Bos, saya selesaikan dulu “cek stok gudang”, lalu
//! “laporan penjualan” saya kerjakan." It is written here, without a model, so it is instant;
//! the queued message itself runs as its own turn once the current one is done.
//!
//! Ten phrasings, picked at random, in two groups by what the new message is: an *addition* to
//! the work in progress ("oh iya, sekalian ...", or it shares words with it) or a *new topic*.
//! The user is addressed with one of `display.operator_titles` (`["Bos"]`), in Indonesian or
//! English (`display.busy_ack_language`: `auto`, `id` or `en`). `display.busy_ack: false` turns
//! it off.

use crate::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// More for the work in progress.
    Addition,
    /// Something else.
    NewTopic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Indonesian,
    English,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AckSettings {
    pub enabled: bool,
    pub titles: Vec<String>,
    /// `None`: follow the message.
    pub language: Option<Language>,
}

impl AckSettings {
    pub fn from_config(config: &Config) -> Self {
        let value = config.get("display.operator_titles");
        let titles: Vec<String> = match (value.and_then(|v| v.as_sequence()), value.and_then(|v| v.as_str()))
        {
            (Some(items), _) => {
                items.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_string()).collect()
            }
            (None, Some(s)) => s.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
            _ => vec!["Bos".to_string()],
        };
        let language = match config.get_str("display.busy_ack_language").trim().to_ascii_lowercase().as_str()
        {
            "id" | "indonesian" => Some(Language::Indonesian),
            "en" | "english" => Some(Language::English),
            _ => None,
        };
        AckSettings { enabled: config.get_bool("display.busy_ack", true), titles, language }
    }
}

const NEW_TOPIC_ID: [&str; 5] = [
    "Oke baik {t}, saya selesaikan dulu {a}, lalu {b} langsung saya kerjakan.",
    "Siap {t}. {a} masih saya kerjakan; setelah beres, {b} saya lanjutkan.",
    "Baik {t}, pesannya sudah saya catat. Saya tuntaskan {a} dulu, habis itu {b}.",
    "Noted {t}. Biar {a} selesai dulu, nanti {b} saya garap berikutnya.",
    "Oke {t}, {b} masuk antrean. Saya rampungkan {a} terlebih dahulu.",
];

const ADDITION_ID: [&str; 5] = [
    "Siap {t}, tambahannya saya terima. Saya selesaikan {a} dulu, lalu bagian {b} saya kerjakan.",
    "Oke baik {t}, tambahan soal {b} saya catat. Setelah {a} beres, langsung saya lanjutkan.",
    "Baik {t}. {a} saya rampungkan dulu, tambahan {b} menyusul sesudahnya.",
    "Noted {t}, tambahan {b} sudah masuk. Saya tuntaskan {a} dulu ya.",
    "Siap {t}, tambahan {b} saya kerjakan begitu {a} selesai.",
];

const NEW_TOPIC_EN: [&str; 5] = [
    "Alright {t}, I'll finish {a} first, then get on {b}.",
    "Got it {t}. {a} is still in progress; {b} comes right after.",
    "Okay {t}, noted. I'll wrap up {a} first, then {b}.",
    "Sure {t}. Let me finish {a}; {b} is next.",
    "Okay {t}, {b} is queued. I'll complete {a} first.",
];

const ADDITION_EN: [&str; 5] = [
    "Got it {t}, I'll add that. Finishing {a} first, then {b}.",
    "Okay {t}, noted the extra bit about {b}. Once {a} is done I'll pick it up.",
    "Sure {t}. {a} first, then the addition about {b}.",
    "Noted {t}, {b} is in. I'll finish {a} first.",
    "Alright {t}, I'll handle {b} as soon as {a} is done.",
];

/// Openings that mark a message as more for the same work.
const ADDITION_MARKERS: &[&str] = &[
    "oh iya",
    "oh ya",
    "oiya",
    "o iya",
    "eh iya",
    "satu lagi",
    "tambah",
    "sekalian",
    "juga",
    "jangan lupa",
    "plus",
    "lalu",
    "terus",
    "trus",
    "dan ",
    "ralat",
    "koreksi",
    "maksudnya",
    "maksud saya",
    "maksud gw",
    "also",
    "and ",
    "one more",
    "oh and",
    "don't forget",
    "plus,",
    "correction",
    "i mean",
];

const FILLERS: &[&str] = &[
    "oke", "ok", "okay", "tolong", "coba", "bisa", "bisakah", "mohon", "bantu", "please", "pls", "oh", "iya",
    "ya", "eh", "btw", "oiya", "sekalian", "juga", "lalu", "terus", "dan", "and", "also", "can", "you",
    "could",
];

const INDONESIAN: &[&str] = &[
    "yang", "dan", "saya", "aku", "gw", "gue", "kamu", "lu", "ini", "itu", "untuk", "dengan", "apa", "bisa",
    "tolong", "dong", "ya", "nya", "juga", "sudah", "belum", "tidak", "gak", "ga", "bikin", "buat", "cek",
    "sekalian", "tambah", "lagi", "mau", "dulu", "nanti", "kalau", "kalo",
];

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `second` adds to `first` or starts something else.
pub fn relation(first: &str, second: &str) -> Relation {
    let lowered = second.trim().to_lowercase();
    if ADDITION_MARKERS.iter().any(|m| lowered.starts_with(m))
        || [" juga", " sekalian", " also", " too"].iter().any(|m| lowered.contains(m))
    {
        return Relation::Addition;
    }
    let content =
        |t: &str| -> Vec<String> { words(t).into_iter().filter(|w| w.chars().count() >= 4).collect() };
    let earlier = content(first);
    let shared = content(second).iter().filter(|w| earlier.contains(w)).count();
    if shared >= 2 { Relation::Addition } else { Relation::NewTopic }
}

/// The language to answer in: the setting, else what `text` looks like.
pub fn language(settings: &AckSettings, text: &str) -> Language {
    if let Some(language) = settings.language {
        return language;
    }
    let found = words(text).iter().filter(|w| INDONESIAN.contains(&w.as_str())).count();
    if found >= 1 { Language::Indonesian } else { Language::English }
}

/// A few words that name what `text` is about, quoted.
pub fn subject(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>();
    let start = flat
        .iter()
        .position(|w| {
            let bare: String = w.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
            !bare.is_empty() && !FILLERS.contains(&bare.as_str())
        })
        .unwrap_or(0);
    let mut out = String::new();
    let mut cut = false;
    for (i, w) in flat[start..].iter().enumerate() {
        if i >= 6 || out.chars().count() + w.chars().count() > 48 {
            cut = true;
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    let out = out.trim_end_matches(|c: char| ",.;:!?".contains(c)).to_string();
    if out.is_empty() {
        return "pesan sebelumnya".into();
    }
    format!("“{out}{}”", if cut { "…" } else { "" })
}

/// A small, fast pick from `seed` (no randomness crate needed).
fn pick(seed: u64, n: usize) -> usize {
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    (x % n as u64) as usize
}

/// A seed that differs from message to message.
pub fn seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(7)
}

/// The answer to `second`, which waits behind `first` (and `waiting_before` other queued
/// messages). `None` when turned off.
pub fn compose(
    settings: &AckSettings,
    first: &str,
    second: &str,
    waiting_before: usize,
    seed: u64,
) -> Option<String> {
    if !settings.enabled {
        return None;
    }
    let language = language(settings, &format!("{first}\n{second}"));
    let group = match (relation(first, second), language) {
        (Relation::Addition, Language::Indonesian) => &ADDITION_ID,
        (Relation::NewTopic, Language::Indonesian) => &NEW_TOPIC_ID,
        (Relation::Addition, Language::English) => &ADDITION_EN,
        (Relation::NewTopic, Language::English) => &NEW_TOPIC_EN,
    };
    let title = if settings.titles.is_empty() {
        String::new()
    } else {
        settings.titles[pick(seed.rotate_left(17), settings.titles.len())].clone()
    };
    let template = group[pick(seed, group.len())];
    let mut text = template.replace("{a}", &subject(first)).replace("{b}", &subject(second));
    text = if title.is_empty() {
        text.replace(" {t},", ",").replace(" {t}.", ".").replace(" {t}", "")
    } else {
        text.replace("{t}", &title)
    };
    if waiting_before > 0 {
        text.push(' ');
        text.push_str(&match language {
            Language::Indonesian => format!("Masih ada {waiting_before} pesan lain di antrean sebelum ini."),
            Language::English => format!("{waiting_before} other message(s) are queued before it."),
        });
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> AckSettings {
        AckSettings { enabled: true, titles: vec!["Bos".into(), "Baginda".into()], language: None }
    }

    #[test]
    fn additions_and_new_topics_are_told_apart() {
        let first = "tolong cek stok resin PLA di gudang Cikarang";
        assert_eq!(relation(first, "oh iya sekalian cek yang PETG"), Relation::Addition);
        assert_eq!(relation(first, "stok resin PETG gudang juga ya"), Relation::Addition);
        assert_eq!(relation(first, "berapa stok resin PETG di gudang?"), Relation::Addition);
        assert_eq!(relation(first, "bikin laporan penjualan bulan ini"), Relation::NewTopic);
        assert_eq!(relation("check the server logs", "also restart nginx"), Relation::Addition);
    }

    #[test]
    fn the_subject_skips_fillers_and_is_short() {
        assert_eq!(
            subject("tolong cek stok resin PLA di gudang Cikarang hari ini"),
            "“cek stok resin PLA di gudang…”"
        );
        assert_eq!(subject("oh iya, laporan penjualan"), "“laporan penjualan”");
        assert_eq!(subject("   "), "pesan sebelumnya");
    }

    #[test]
    fn ten_phrasings_all_get_used_and_all_name_both_messages() {
        let s = settings();
        let mut seen = std::collections::HashSet::new();
        for seed in 0..400u64 {
            for second in ["oh iya sekalian cek PETG", "bikin laporan penjualan"] {
                let text = compose(&s, "cek stok resin PLA", second, 0, seed).unwrap();
                assert!(text.contains("“cek stok resin PLA”"), "{text}");
                assert!(!text.contains('{'), "{text}");
                assert!(text.contains("Bos") || text.contains("Baginda"), "{text}");
                seen.insert(text.replace("Baginda", "Bos"));
            }
        }
        assert_eq!(seen.len(), 10, "{seen:#?}");
    }

    #[test]
    fn english_untitled_queued_and_off() {
        let s = AckSettings { titles: vec![], ..settings() };
        let text = compose(&s, "check the server logs", "write the weekly report", 2, 3).unwrap();
        assert!(
            text.contains("“check the server logs”") && text.contains("write the weekly report"),
            "{text}"
        );
        assert!(!text.contains(" ,") && !text.contains("  "), "{text}");
        assert!(text.ends_with("2 other message(s) are queued before it."), "{text}");
        let off = AckSettings { enabled: false, ..settings() };
        assert_eq!(compose(&off, "a", "b", 0, 1), None);
    }

    #[test]
    fn settings_come_from_the_config() {
        let c =
            Config::from_yaml("display:\n  operator_titles: [Tuan, Yang Mulia]\n  busy_ack_language: en\n")
                .unwrap();
        let s = AckSettings::from_config(&c);
        assert_eq!(s.titles, vec!["Tuan".to_string(), "Yang Mulia".to_string()]);
        assert_eq!(s.language, Some(Language::English));
        assert!(s.enabled);
        assert_eq!(AckSettings::from_config(&Config::default()).titles, vec!["Bos".to_string()]);
    }
}
