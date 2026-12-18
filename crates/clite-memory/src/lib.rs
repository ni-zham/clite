//! Long-term memory for clite-rust (port of `agent/memory`): the vault of facts, episodes,
//! lessons and open loops with hybrid recall, the concept groups that link words across
//! languages, corrections, and consolidation of finished sessions into the vault.
//!
//! `MEMORY.md`/`USER.md` (the small curated files every prompt carries) stay in
//! `clite-state`; this crate holds everything that does not fit there.

pub mod commands;
pub mod concepts;
pub mod consolidate;
pub mod corrections;
pub mod cron_link;
pub mod evals;
pub mod evolve;
pub mod evolve_code;
pub mod guard;
pub mod keywords;
pub mod suite;
pub mod vault;

pub use vault::{Item, MemoryVault, NewItem, SearchOptions, VaultError};
