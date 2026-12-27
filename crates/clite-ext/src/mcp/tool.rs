//! An MCP server's tool as an agent tool (`mcp_<server>_<tool>`).
//!
//! The schema is fixed when the session's tools are built. A server tool may change anything,
//! so each call goes through the approval gate first (see [`super::approval`]) and the tool is
//! not read-only: plan mode refuses it and it never runs in parallel. A tool the owner listed
//! under the server's `approval.read` is read-only, as are the two resource tools.

use std::sync::Arc;

use clite_core::{Config, Tool, ToolContext, async_trait, tool_error};
use serde_json::Value;

use super::approval::{self, ApprovalPolicy};
use super::client::McpServer;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolKind {
    /// `tools/call` with the server's own tool name.
    Call(String),
    ListResources,
    ReadResource,
}

pub struct McpTool {
    server: Arc<McpServer>,
    name: String,
    toolset: String,
    description: String,
    parameters: Value,
    kind: ToolKind,
    /// The `annotations` of the server's `tools/list` entry (null when it gave none).
    annotations: Value,
    policy: ApprovalPolicy,
}

impl McpTool {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        server: Arc<McpServer>,
        name: String,
        toolset: String,
        description: String,
        parameters: Value,
        kind: ToolKind,
        annotations: Value,
        policy: ApprovalPolicy,
    ) -> Self {
        let description: String = description.chars().take(1024).collect();
        McpTool { server, name, toolset, description, parameters, kind, annotations, policy }
    }

    /// The server this tool belongs to.
    pub fn server(&self) -> &Arc<McpServer> {
        &self.server
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn toolset(&self) -> &str {
        &self.toolset
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    fn is_available(&self, _config: &Config) -> bool {
        self.server.is_alive()
    }
    fn read_only(&self) -> bool {
        match &self.kind {
            ToolKind::Call(remote) => self.policy.reads(&self.server.name, remote, &self.annotations),
            ToolKind::ListResources | ToolKind::ReadResource => true,
        }
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        match &self.kind {
            ToolKind::Call(remote) => {
                let args = if args.is_object() { args } else { Value::Object(Default::default()) };
                let server = &self.server.name;
                let found = approval::classify(server, remote, &self.annotations, &self.policy, &args, ctx);
                let action = approval::action_text(server, remote, &args);
                let decision = clite_tools::gate::check_tool_action(
                    &action,
                    &self.name,
                    found.matches,
                    found.strict,
                    ctx,
                )
                .await;
                if !decision.approved {
                    // Refused before anything reaches the server.
                    return tool_error(decision.reason);
                }
                self.server.call_tool_for(Some(Arc::new(ctx.clone())), remote, args).await
            }
            ToolKind::ListResources => self.server.list_resources().await,
            ToolKind::ReadResource => {
                let uri = args.get("uri").map(super::py_str).filter(|u| u != "None").unwrap_or_default();
                self.server.read_resource_for(Some(Arc::new(ctx.clone())), &uri).await
            }
        }
    }
}
