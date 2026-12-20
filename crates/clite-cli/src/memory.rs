//! `clite-rust memory ...` and `clite-rust insights` (ports of `run_memory`,
//! `run_memory_vault` and `run_insights` in `cli/subcommands/misc.py`).

use std::sync::Arc;

use clap::Subcommand;
use clite_core::{CancellationToken, Config, Paths};
use clite_memory::commands as vault_commands;
use clite_state::{MemoryStore, MemoryTarget, SessionDb};

#[derive(Debug, Clone, Subcommand)]
pub enum MemoryAction {
    /// MEMORY.md and USER.md.
    Show,
    /// List vault items (facts, episodes, lessons, open loops).
    Facts {
        #[arg(long = "kind", value_parser = ["fact", "episode", "lesson", "open_loop"])]
        kind: Vec<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Include what no longer holds (history).
        #[arg(long)]
        past: bool,
    },
    /// Search the vault.
    Search {
        #[arg(required = true)]
        query: Vec<String>,
        #[arg(long = "kind", value_parser = ["fact", "episode", "lesson", "open_loop"])]
        kind: Vec<String>,
        #[arg(long, default_value_t = 8)]
        limit: usize,
        /// Include what no longer holds (history).
        #[arg(long)]
        past: bool,
    },
    /// Forget one vault item (kept as history).
    Forget { id: i64 },
    /// Turn finished sessions into facts now.
    Consolidate,
    /// The links between things: all of them, what one thing reaches, or how two connect.
    Graph {
        /// Start from this thing (all links when left out).
        entity: Option<String>,
        /// With an entity: the chain of links from it to this one.
        #[arg(long)]
        to: Option<String>,
        /// How many links away at most.
        #[arg(long, default_value_t = 2)]
        hops: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

fn redactor() -> clite_memory::vault::Redactor {
    Arc::new(clite_tools::gate::redact)
}

/// MEMORY.md and USER.md, entry by entry.
pub fn show(paths: &Paths, config: &Config) -> String {
    let store = MemoryStore::new(
        &paths.memories_dir(),
        config.get_u64("memory.memory_char_limit").unwrap_or(2200) as usize,
        config.get_u64("memory.user_char_limit").unwrap_or(1375) as usize,
    );
    let mut lines = Vec::new();
    for (target, label) in
        [(MemoryTarget::Memory, "MEMORY.md (agent notes)"), (MemoryTarget::User, "USER.md (user profile)")]
    {
        let entries = store.entries(target);
        lines.push(format!("{label}: {} entries", entries.len()));
        lines.extend(entries.iter().map(|e| format!("  - {e}")));
    }
    lines.join("\n")
}

pub async fn command(paths: &Paths, config: &Config, action: Option<MemoryAction>) -> i32 {
    let action = action.unwrap_or(MemoryAction::Show);
    if let MemoryAction::Show = action {
        println!("{}", show(paths, config));
        return 0;
    }
    if let MemoryAction::Consolidate = action {
        let cancel = CancellationToken::new();
        return match vault_commands::consolidate_home(paths, config, Some(redactor()), true, &cancel).await {
            Ok(Some(report)) => {
                println!("{}", report.summary());
                i32::from(report.errors > 0)
            }
            Ok(None) => 0,
            Err(e) => {
                eprintln!("clite-rust: memory consolidation failed: {e}");
                1
            }
        };
    }
    let vault = match vault_commands::open_home_vault(paths, config, Some(redactor())) {
        Ok(vault) => vault,
        Err(e) => {
            eprintln!("clite-rust: {e}");
            return 1;
        }
    };
    match action {
        MemoryAction::Facts { kind, limit, past } => {
            println!("{}", vault_commands::facts(&vault, &kind, limit, past));
            0
        }
        MemoryAction::Search { query, kind, limit, past } => {
            println!("{}", vault_commands::search(&vault, &query.join(" "), &kind, limit, past));
            0
        }
        MemoryAction::Forget { id } => {
            let (line, done) = vault_commands::forget(&vault, id);
            println!("{line}");
            i32::from(!done)
        }
        MemoryAction::Graph { entity, to, hops, limit } => {
            let (text, found) = vault_commands::graph(&vault, entity.as_deref(), to.as_deref(), hops, limit);
            println!("{text}");
            i32::from(!found)
        }
        MemoryAction::Show | MemoryAction::Consolidate => unreachable!("handled above"),
    }
}

/// `insights [--days N] [--json]`.
pub fn insights(paths: &Paths, days: i64, json: bool) -> i32 {
    match SessionDb::open(&paths.state_db()).and_then(|db| db.insights(days)) {
        Ok(data) => {
            if json {
                let value = clite_state::insights::insights_json(&data);
                println!("{}", serde_json::to_string_pretty(&value).unwrap_or_default());
            } else {
                println!("{}", clite_state::insights::format_insights(&data));
            }
            0
        }
        Err(e) => {
            eprintln!("clite-rust: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, Command};

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("clite-rust").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn memory_subcommands_parse() {
        assert!(matches!(parse(&["memory"]).command, Some(Command::Memory { action: None })));
        match parse(&["memory", "search", "office", "router", "--kind", "fact", "--past"]).command {
            Some(Command::Memory {
                action: Some(MemoryAction::Search { query, kind, limit: 8, past: true }),
            }) => {
                assert_eq!(query, vec!["office", "router"]);
                assert_eq!(kind, vec!["fact"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["memory", "facts"]).command,
            Some(Command::Memory { action: Some(MemoryAction::Facts { limit: 30, past: false, .. }) })
        ));
        assert!(matches!(
            parse(&["memory", "forget", "12"]).command,
            Some(Command::Memory { action: Some(MemoryAction::Forget { id: 12 }) })
        ));
        assert!(Cli::try_parse_from(["clite-rust", "memory", "facts", "--kind", "note"]).is_err());
        match parse(&["memory", "graph", "Supplier A", "--to", "Toko Maju", "--hops", "4"]).command {
            Some(Command::Memory {
                action: Some(MemoryAction::Graph { entity, to, hops: 4, limit: 50 }),
            }) => {
                assert_eq!(entity.as_deref(), Some("Supplier A"));
                assert_eq!(to.as_deref(), Some("Toko Maju"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["insights", "--days", "7", "--json"]).command,
            Some(Command::Insights { days: 7, json: true })
        ));
    }

    #[tokio::test]
    async fn memory_graph_lists_walks_and_connects() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        let config = Config::default();
        let vault = vault_commands::open_home_vault(&paths, &config, None).unwrap();
        for (s, p, o) in [
            ("Supplier A", "memasok", "resin"),
            ("resin", "bahan untuk", "bracket"),
            ("Toko Maju", "memesan", "bracket"),
        ] {
            vault.relate(clite_memory::NewRelation::new(s, p, o).origin("user_said")).unwrap();
        }
        let (all, found) = vault_commands::graph(&vault, None, None, 2, 50);
        assert!(found && all.starts_with("3 links between 4 things"), "{all}");
        let (walk, _) = vault_commands::graph(&vault, Some("Supplier A"), None, 1, 50);
        assert_eq!(walk.lines().count(), 1);
        let (chain, found) = vault_commands::graph(&vault, Some("Supplier A"), Some("Toko Maju"), 4, 50);
        assert!(found && chain.contains("3. Toko Maju —memesan→ bracket"), "{chain}");
        let (none, found) = vault_commands::graph(&vault, Some("Supplier A"), Some("Toko Maju"), 2, 50);
        assert!(!found && none.contains("not connected"));
        drop(vault);
        assert_eq!(
            command(&paths, &config, Some(MemoryAction::Graph { entity: None, to: None, hops: 2, limit: 5 }))
                .await,
            0
        );
    }

    #[tokio::test]
    async fn memory_commands_read_and_change_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        let config = Config::default();
        let vault = vault_commands::open_home_vault(&paths, &config, None).unwrap();
        let (id, _) = vault
            .add(clite_memory::NewItem::new("fact", "The NAS is a Synology DS920").origin("user_said"))
            .unwrap();
        assert!(vault_commands::facts(&vault, &[], 30, false).contains("user The NAS is a Synology DS920"));
        assert!(
            vault_commands::search(&vault, "synology nas", &[], 8, false).contains(&format!("{id:>5}  fact"))
        );
        assert_eq!(
            vault_commands::search(&vault, "volcano eruption", &[], 8, false),
            "Nothing relevant found."
        );
        assert_eq!(command(&paths, &config, Some(MemoryAction::Forget { id })).await, 0);
        assert_eq!(command(&paths, &config, Some(MemoryAction::Forget { id })).await, 1);
        assert!(vault_commands::facts(&vault, &[], 30, false).starts_with("Vault: fact:forgotten 1"));
        assert_eq!(insights(&paths, 30, false), 0);
        let store = MemoryStore::new(&paths.memories_dir(), 2200, 1375).with_hook_home(None);
        store.add(MemoryTarget::User, "Prefers short answers").unwrap();
        assert!(
            show(&paths, &config).contains("USER.md (user profile): 1 entries\n  - Prefers short answers")
        );
    }
}
