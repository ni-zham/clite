//! Ports of the meaningful tests in C-lite's `tests/tools/` for the tools in this crate.
//! The gate is the permissive `guard::test_gate::TestGate` here.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clite_core::{
    ApprovalChoice, ApprovalRequest, Approver, ClarifyChoice, Config, Delegator, Paths, Tool, ToolContext,
};
use serde_json::{Value, json};

use crate::tools::*;

mod coordination;
mod files;
mod shell;
mod skills_and_toolsets;
mod web_fetch;

fn ctx_in(dir: &Path) -> ToolContext {
    let mut ctx = ToolContext::for_test(dir.to_path_buf(), Paths::at(dir.join(".home")));
    ctx.task_id = format!("t-{}", uuid::Uuid::new_v4().simple());
    ctx
}

fn with_config(mut ctx: ToolContext, yaml: &str) -> ToolContext {
    ctx.config = Arc::new(Config::from_yaml(yaml).unwrap());
    ctx
}

async fn run(tool: &dyn Tool, args: Value, ctx: &ToolContext) -> Value {
    let out = tool.call(args, ctx).await;
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}
