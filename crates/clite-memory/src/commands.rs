//! What `clite-rust memory ...` prints, and the consolidation pass a scheduler runs (port of
//! `run_memory_vault` in `cli/subcommands/misc.py` and `maybe_consolidate`'s setup).

use std::sync::Arc;

use clite_core::{CancellationToken, Config, Paths};
use clite_state::SessionDb;

use crate::consolidate::{ConsolidationSettings, Consolidator, Report};
use crate::vault::{Item, MemoryVault, PAST, Redactor, SearchOptions, VaultError, time_note};

pub const KINDS: &[&str] = crate::vault::KINDS;

/// The vault of a home (`<home>/memories/vault.sqlite3`), sized from config, with `redact`
/// run over everything it stores.
pub fn open_home_vault(
    paths: &Paths,
    config: &Config,
    redact: Option<Redactor>,
) -> Result<MemoryVault, VaultError> {
    let dims = clite_providers::embeddings::hashing_embedder(config).dimensions;
    let vault = MemoryVault::open_in(&paths.memories_dir(), dims)?;
    Ok(match redact {
        Some(redact) => vault.with_redactor(redact),
        None => vault,
    })
}

/// Who a vault item comes from, in four characters: user, conf(irmed), tool, auto, web.
pub fn origin_mark(item: &Item) -> &'static str {
    match item.origin.as_str() {
        "user_said" => "user",
        "user_confirmed" => "conf",
        "observed" => "tool",
        "web" => "web ",
        _ => "auto",
    }
}

fn kinds_or_all(kinds: &[String]) -> Vec<&str> {
    if kinds.is_empty() { KINDS.to_vec() } else { kinds.iter().map(String::as_str).collect() }
}

/// `memory facts`: counts, then the newest items (and what no longer holds with `past`).
pub fn facts(vault: &MemoryVault, kinds: &[String], limit: usize, past: bool) -> String {
    let kinds = kinds_or_all(kinds);
    let counts = vault.counts();
    let mut lines = vec![format!(
        "Vault: {}",
        if counts.is_empty() {
            "empty".to_string()
        } else {
            counts.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", ")
        }
    )];
    let mut items = vault.items(&kinds, "active", limit);
    if past {
        for status in PAST {
            items.extend(vault.items(&kinds, status, limit));
        }
    }
    for item in items {
        lines.push(format!(
            "{:>5}  {:<9} {:.2} {} {}{}",
            item.id,
            item.kind,
            item.confidence,
            origin_mark(&item),
            item.text,
            time_note(&item, &[])
        ));
    }
    lines.join("\n")
}

/// `memory search`: the best matches, or a line saying there are none.
pub fn search(vault: &MemoryVault, query: &str, kinds: &[String], limit: usize, past: bool) -> String {
    let mut options = SearchOptions::new(limit.max(1)).past(past);
    options.kinds = kinds.to_vec();
    let found = vault.search(query, &options);
    if found.is_empty() {
        return "Nothing relevant found.".into();
    }
    found
        .iter()
        .map(|item| {
            format!(
                "{:>5}  {:<9} {} {}{}",
                item.id,
                item.kind,
                origin_mark(item),
                item.text,
                time_note(item, &[])
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `memory forget`: the line to print and whether an active item was forgotten.
pub fn forget(vault: &MemoryVault, id: i64) -> (String, bool) {
    match vault.forget(id) {
        Ok(true) => (format!("Forgot item {id}."), true),
        Ok(false) => (format!("No active item {id}."), false),
        Err(e) => (format!("Could not forget item {id}: {e}"), false),
    }
}

/// The model that reads transcripts: `auxiliary.memory.provider`/`model` when set (provider
/// "main" or empty keeps the default provider), else the default route.
pub fn consolidation_model(
    paths: &Paths,
    config: &Config,
) -> anyhow::Result<(String, Arc<dyn clite_core::Provider>)> {
    let provider = config.get_str("auxiliary.memory.provider");
    let provider = provider.trim();
    let model = config.get_str("auxiliary.memory.model");
    let model = (!model.trim().is_empty()).then(|| model.trim().to_string());
    let provider = (!provider.is_empty() && provider != "main").then_some(provider);
    let route = clite_providers::resolve_route(paths, config, provider, model.as_deref())?;
    let built = clite_providers::build_provider(paths, config, &route)?;
    Ok((route.model, built))
}

/// One consolidation pass over the home's finished sessions (`memory consolidate`), with the
/// configured auxiliary model and embedding provider. `force` runs it now; otherwise it runs
/// only when enabled and the interval has passed (`None` then): the entry point a scheduler
/// such as clite-cron calls in idle time.
pub async fn consolidate_home(
    paths: &Paths,
    config: &Config,
    redact: Option<Redactor>,
    force: bool,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<Report>> {
    let settings = ConsolidationSettings::from_config(config);
    if !force && !settings.enabled {
        return Ok(None);
    }
    let db = SessionDb::open(&paths.state_db())?;
    let vault = open_home_vault(paths, config, redact.clone())?;
    if !force && !crate::consolidate::pass_due(&db, &vault.path, &settings, crate::vault::now()) {
        return Ok(None); // not yet: no model is built
    }
    let (model, provider) = consolidation_model(paths, config)?;
    let consolidator = Consolidator { provider: provider.as_ref(), model, cancel: cancel.clone() };
    let mut embedder = clite_providers::embeddings::provider_embedder(paths, config).map(|e| match &redact {
        Some(redact) => e.with_redactor(redact.clone()),
        None => e,
    });
    Ok(if force {
        Some(
            crate::consolidate::consolidate(&db, &vault, &settings, &consolidator, embedder.as_mut(), None)
                .await,
        )
    } else {
        crate::consolidate::maybe_consolidate(&db, &vault, &settings, &consolidator, embedder.as_mut(), None)
            .await
    })
}
