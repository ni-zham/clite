//! The skills hub (port of C-lite's `skills/hub.py`, `scanner.py`, `curator.py` and the
//! bundled skills).
//!
//! * [`sources`]: where a skill or plugin comes from (local, GitHub, git, bundled).
//! * [`scanner`]: the scan of a whole bundle before anything is written.
//! * [`hub`]: install, update and remove skills; taps and the skill index.
//! * [`bundled`]: the skills shipped inside the binary.
//! * [`curator`]: archive agent-created skills nobody uses, and restore them.
//! * [`manage`]: the `skill_manage` tool (the agent writing its own skills).

pub mod bundled;
pub mod curator;
pub mod hub;
pub mod manage;
pub mod scanner;
pub mod sources;

pub use clite_tools::tools::skills::changing;

#[cfg(test)]
mod tests;
