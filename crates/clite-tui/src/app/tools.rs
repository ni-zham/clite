//! How a tool call reads in the transcript. The helpers live in `clite_agent::presentation`,
//! shared with the RPC server so every surface sums a call up the same way.

pub use clite_agent::presentation::{result_failed, subagent_line, tool_diffs, tool_preview, tool_summary};
