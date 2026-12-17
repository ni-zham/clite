//! `clite-rust journal ...`: look into the durable session journal and replay it into the
//! session database after a crash.

use clap::Subcommand;
use clite_core::{Config, Paths};
use clite_state::SessionDb;
use clite_state::journal::{Damage, Journal, Restored, restore_into};

#[derive(Debug, Clone, Subcommand)]
pub enum JournalAction {
    /// Sessions that have a journal.
    List,
    /// What a session's journal holds.
    Show { session: String },
    /// Check checksums; every session when none is named.
    Verify { session: Option<String> },
    /// Write what the database is missing back from the journal.
    Restore {
        /// One session; leave out with `--all`.
        session: Option<String>,
        /// Every session that has a journal.
        #[arg(long)]
        all: bool,
        /// Also overwrite a transcript the database moved on with (old rows stay searchable).
        #[arg(long)]
        force: bool,
    },
}

pub fn command(paths: &Paths, config: &Config, action: Option<JournalAction>) -> i32 {
    let (text, code) = run(paths, config, action.unwrap_or(JournalAction::List));
    if code == 0 {
        println!("{text}");
    } else {
        eprintln!("{text}");
    }
    code
}

fn damage_text(damage: &Option<Damage>) -> String {
    match damage {
        None => "ok".into(),
        Some(Damage::TornTail { line }) => format!("ok (unfinished write at line {line} ignored)"),
        Some(Damage::Corrupt { line, reason }) => format!("DAMAGED at line {line}: {reason}"),
    }
}

/// The text to print and the exit code.
pub fn run(paths: &Paths, config: &Config, action: JournalAction) -> (String, i32) {
    let journal = match Journal::open(&paths.journal_dir(), config.get_bool("journal.fsync", true)) {
        Ok(j) => j,
        Err(e) => return (format!("clite-rust: {e:#}"), 1),
    };
    let sessions = || journal.sessions().unwrap_or_default();
    match action {
        JournalAction::List => {
            let ids = sessions();
            if ids.is_empty() {
                let off =
                    if config.get_bool("journal.enabled", true) { "" } else { " (journal.enabled is off)" };
                return (format!("No session journals in {}{off}.", journal.dir().display()), 0);
            }
            let mut lines = vec![format!("{} session journal(s) in {}:", ids.len(), journal.dir().display())];
            for id in ids {
                match journal.replay(&id) {
                    Ok(r) => lines.push(format!(
                        "  {id}  {} records, {} messages{}",
                        r.records,
                        r.messages.len(),
                        r.title.map(|t| format!(", \"{t}\"")).unwrap_or_default()
                    )),
                    Err(e) => lines.push(format!("  {id}  unreadable: {e:#}")),
                }
            }
            (lines.join("\n"), 0)
        }
        JournalAction::Show { session } => match journal.replay(&session) {
            Ok(r) if r.records == 0 => (format!("No journal for {session}."), 1),
            Ok(r) => {
                let mut lines = vec![
                    format!("session  {}", r.session),
                    format!("source   {}", r.source),
                    format!("model    {}", r.model),
                ];
                if let Some(p) = &r.parent_id {
                    lines.push(format!("parent   {p}"));
                }
                if let Some(t) = &r.title {
                    lines.push(format!("title    {t}"));
                }
                lines.push(format!("records  {}  ({})", r.records, damage_text(&r.damage)));
                lines.push(format!("messages {}", r.messages.len()));
                for m in &r.messages {
                    let text: String = m.text().chars().take(100).collect();
                    lines.push(format!("  {:<9} {}", m.role.as_str(), text.replace('\n', " ")));
                }
                (lines.join("\n"), 0)
            }
            Err(e) => (format!("clite-rust: {e:#}"), 1),
        },
        JournalAction::Verify { session } => {
            let ids = session.map(|s| vec![s]).unwrap_or_else(sessions);
            let mut bad = 0;
            let mut lines = Vec::new();
            for id in &ids {
                match journal.read(id) {
                    Ok(out) => {
                        if matches!(out.damage, Some(Damage::Corrupt { .. })) {
                            bad += 1;
                        }
                        lines.push(format!(
                            "  {id}  {} records, {}",
                            out.records.len(),
                            damage_text(&out.damage)
                        ));
                    }
                    Err(e) => {
                        bad += 1;
                        lines.push(format!("  {id}  unreadable: {e:#}"));
                    }
                }
            }
            lines.insert(0, format!("Checked {} journal(s), {bad} damaged.", ids.len()));
            (lines.join("\n"), i32::from(bad > 0))
        }
        JournalAction::Restore { session, all, force } => {
            let ids = match (session, all) {
                (Some(s), false) => vec![s],
                (None, true) => sessions(),
                _ => return ("clite-rust: name one session or pass --all.".into(), 2),
            };
            let db = match SessionDb::open(&paths.state_db()) {
                Ok(db) => db,
                Err(e) => return (format!("clite-rust: {e:#}"), 1),
            };
            let mut lines = Vec::new();
            let mut failed = 0;
            for id in &ids {
                let line = match restore_into(&db, &journal, id, force) {
                    Ok(Restored::Created { messages }) => format!("restored ({messages} messages)"),
                    Ok(Restored::Updated { messages }) => format!("updated ({messages} messages written)"),
                    Ok(Restored::Unchanged) => "already up to date".into(),
                    Ok(Restored::Diverged) => {
                        "database has newer messages; left alone (--force to use the journal)".into()
                    }
                    Ok(Restored::Empty) => "no journal".into(),
                    Err(e) => {
                        failed += 1;
                        format!("failed: {e:#}")
                    }
                };
                lines.push(format!("  {id}  {line}"));
            }
            lines.insert(0, format!("Restore from journal: {} session(s).", ids.len()));
            (lines.join("\n"), i32::from(failed > 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clite_core::Message;
    use clite_state::journal::Event;

    #[test]
    fn restore_brings_a_lost_session_back_and_verify_reports_damage() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let config = Config::default();
        let journal = Journal::open(&paths.journal_dir(), true).unwrap();
        journal
            .record("s1", Event::Session { source: "cli".into(), model: "m".into(), parent_id: None })
            .unwrap();
        journal.record("s1", Event::Append { messages: vec![Message::user("hi")] }).unwrap();

        let (text, code) = run(&paths, &config, JournalAction::List);
        assert_eq!(code, 0);
        assert!(text.contains("s1  2 records, 1 messages"), "{text}");

        let (text, code) =
            run(&paths, &config, JournalAction::Restore { session: None, all: false, force: false });
        assert_eq!(code, 2, "{text}");
        let (text, code) =
            run(&paths, &config, JournalAction::Restore { session: None, all: true, force: false });
        assert_eq!(code, 0);
        assert!(text.contains("s1  restored (1 messages)"), "{text}");
        let db = SessionDb::open(&paths.state_db()).unwrap();
        assert_eq!(db.load_messages("s1").unwrap(), vec![Message::user("hi")]);

        let path = journal.path_for("s1").unwrap();
        let broken = std::fs::read_to_string(&path).unwrap().replacen("\"hi\"", "\"ho\"", 1);
        std::fs::write(&path, broken).unwrap();
        let (text, code) = run(&paths, &config, JournalAction::Verify { session: None });
        assert_eq!(code, 1);
        assert!(text.contains("DAMAGED at line 2"), "{text}");
    }
}
