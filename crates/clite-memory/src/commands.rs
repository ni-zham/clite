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
/// `memory graph`: every link, what `entity` reaches within `hops`, or the chain from `entity`
/// to `to`; whether anything was found.
pub fn graph(
    vault: &MemoryVault,
    entity: Option<&str>,
    to: Option<&str>,
    hops: usize,
    limit: usize,
) -> (String, bool) {
    match (entity, to) {
        (Some(from), Some(to)) => match vault.path(from, to, hops.max(1)) {
            Some(chain) if !chain.is_empty() => (
                chain
                    .iter()
                    .enumerate()
                    .map(|(n, r)| format!("{}. {}", n + 1, r.line()))
                    .collect::<Vec<_>>()
                    .join("\n"),
                true,
            ),
            Some(_) => ("They are the same thing.".to_string(), true),
            None => (format!("{from} and {to} are not connected within {} links.", hops.max(1)), false),
        },
        (Some(from), None) => {
            let steps = vault.explore(from, hops);
            if steps.is_empty() {
                (format!("Nothing is linked to {from}."), false)
            } else {
                (crate::graph::steps_text(&steps), true)
            }
        }
        (None, _) => {
            let all = vault.all_relations(limit);
            let (relations, entities) = vault.graph_counts();
            let mut lines = vec![format!("{relations} links between {entities} things")];
            lines.extend(all.iter().map(|r| format!("  [{}] {}", r.id, r.line())));
            (lines.join("\n"), !all.is_empty())
        }
    }
}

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
    let report = if force {
        let Some(_pass) = crate::consolidate::Pass::begin(&vault) else {
            anyhow::bail!("another consolidation pass is running on this memory; try again when it is done");
        };
        Some(
            crate::consolidate::consolidate(&db, &vault, &settings, &consolidator, embedder.as_mut(), None)
                .await,
        )
    } else {
        crate::consolidate::maybe_consolidate(&db, &vault, &settings, &consolidator, embedder.as_mut(), None)
            .await
    };
    announce(report.as_ref());
    Ok(report)
}

/// Tell the initiative that memory changed, when a pass changed something it may ask about.
fn announce(report: Option<&Report>) {
    if let Some(r) = report
        && r.add + r.update + r.end + r.open_loop > 0
    {
        clite_core::signals::emit(clite_core::signals::SignalKind::MemoryChanged, r.summary());
    }
}

/// The initiative's idle reflection: the user has been quiet for `idle_seconds`, so the
/// sessions quiet that long are consolidated now (`crate::consolidate::reflect`), not after
/// the usual interval. `None` when consolidation is off or a pass is already running.
pub async fn reflect_home(
    paths: &Paths,
    config: &Config,
    redact: Option<Redactor>,
    idle_seconds: f64,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<Report>> {
    let mut settings = ConsolidationSettings::from_config(config);
    if !settings.enabled {
        return Ok(None);
    }
    settings.idle_seconds = idle_seconds.max(60.0);
    let db = SessionDb::open(&paths.state_db())?;
    let vault = open_home_vault(paths, config, redact.clone())?;
    let (model, provider) = consolidation_model(paths, config)?;
    let consolidator = Consolidator { provider: provider.as_ref(), model, cancel: cancel.clone() };
    let mut embedder = clite_providers::embeddings::provider_embedder(paths, config).map(|e| match &redact {
        Some(redact) => e.with_redactor(redact.clone()),
        None => e,
    });
    let report =
        crate::consolidate::reflect(&db, &vault, &settings, &consolidator, embedder.as_mut(), None).await;
    announce(report.as_ref());
    Ok(report)
}
