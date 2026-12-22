//! An MCP server's tool as an agent tool (`mcp_<server>_<tool>`).
//!
//! The schema is fixed when the session's tools are built. A server tool may change anything,
//! so it is not read-only: plan mode refuses it and it never runs in parallel; the two resource
//! tools only read.

use std::sync::Arc;

use clite_core::{Config, Tool, ToolContext, async_trait};
use serde_json::Value;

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
}

impl McpTool {
    pub(crate) fn new(
        server: Arc<McpServer>,
        name: String,
        toolset: String,
        description: String,
        parameters: Value,
        kind: ToolKind,
    ) -> Self {
        let description: String = description.chars().take(1024).collect();
        McpTool { server, name, toolset, description, parameters, kind }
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
        !matches!(self.kind, ToolKind::Call(_))
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        match &self.kind {
            ToolKind::Call(remote) => {
                let args = if args.is_object() { args } else { Value::Object(Default::default()) };
                self.server.call_tool_for(Some(Arc::new(ctx.clone())), remote, args).await
            }
            ToolKind::ListResources => self.server.list_resources().await,
            ToolKind::ReadResource => {
                let uri = args.get("uri").map(super::py_str).filter(|u| u != "None").unwrap_or_default();
                self.server.read_resource(&uri).await
            }
        }
    }
}
