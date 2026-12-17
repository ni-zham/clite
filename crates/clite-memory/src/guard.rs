//! The `pre_memory_write` hook: the last word before an entry reaches memory that later
//! prompts are built from (port of `_write_guard` in `agent/memory/store.py`). The function
//! lives in `clite-state`, beside `MEMORY.md`/`USER.md`, which it guards too.

pub use clite_state::memory_write_guard;

pub const HOOK: &str = "pre_memory_write";
