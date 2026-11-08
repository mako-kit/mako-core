//! External capability assembly: MCP adapters and Skill resource packs.
//!
//! Everything here is outside the kernel. The engine only sees a
//! [`ToolRegistry`](crate::ToolRegistry) and an `EngineConfig.system_prompt`;
//! this module never changes the engine, TaskMemo, or built-in tools.

pub mod mcp;
pub mod skills;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;

use crate::prompt;
use crate::tools::{ToolEffect, ToolError, ToolRegistry};

pub use mcp::{
    McpCallResult, McpConnection, McpError, McpTool, McpToolDecl, McpTransport, StdioTransport,
};
pub use skills::{filter_registry, load_skill, Skill};

/// One host-declared MCP server.
///
/// `env` is the complete set of extra variables handed to the server child.
/// Secret values must come from the host environment, never from a config
/// file committed to disk. `Debug` is intentionally not derived so accidental
/// logging cannot print secrets.
pub struct McpServerSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Defaults to [`ToolEffect::SideEffect`]; an assembler may explicitly
    /// declare a different class, including `ReadOnly` when it guarantees the
    /// remote tool has no side effects.
    pub effect: Option<ToolEffect>,
    /// Per-call timeout; `None` uses [`DEFAULT_MCP_TIMEOUT`].
    pub timeout: Option<Duration>,
}

impl McpServerSpec {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            env: Vec::new(),
            effect: None,
            timeout: None,
        }
    }
}

/// Declarative input to the assembly API. Both consumers (Rust hosts and the
/// C ABI) build this shape; neither speaks MCP or parses Skills.
#[derive(Default)]
pub struct CapabilitySpec {
    pub mcp_servers: Vec<(String, McpServerSpec)>,
    pub skill_dir: Option<PathBuf>,
}

impl CapabilitySpec {
    pub fn is_empty(&self) -> bool {
        self.mcp_servers.is_empty() && self.skill_dir.is_none()
    }
}

/// The assembled execution surface. `connections` keeps live MCP resources
/// alive for as long as the engine holds this value, independent of whether a
/// Skill whitelist removed some of their tools from `registry`.
pub struct AssembledCapabilities {
    pub registry: ToolRegistry,
    /// `None` means "leave the host's prompt untouched". `Some` is the v7
    /// composition of the base prompt plus Skill instructions.
    pub system_prompt: Option<String>,
    connections: Vec<Arc<McpConnection>>,
}

impl AssembledCapabilities {
    pub fn connections(&self) -> &[Arc<McpConnection>] {
        &self.connections
    }

    /// Split the assembly product into the pieces an engine constructor needs.
    /// The caller must keep `connections` alive for the engine's lifetime.
    pub fn into_parts(self) -> (ToolRegistry, Option<String>, Vec<Arc<McpConnection>>) {
        (self.registry, self.system_prompt, self.connections)
    }

    pub(crate) fn from_parts(
        registry: ToolRegistry,
        system_prompt: Option<String>,
        connections: Vec<Arc<McpConnection>>,
    ) -> Self {
        Self {
            registry,
            system_prompt,
            connections,
        }
    }
}

/// Connects one declared MCP server. The trait exists so tests (and future
/// transports) can replace process spawning without touching assembly logic.
#[async_trait]
pub trait McpConnector: Send + Sync {
    async fn connect(
        &self,
        server: &str,
        spec: &McpServerSpec,
    ) -> Result<Arc<McpConnection>, McpError>;
}

/// The production connector: spawn the server over stdio.
pub struct StdioConnector;

#[async_trait]
impl McpConnector for StdioConnector {
    async fn connect(
        &self,
        server: &str,
        spec: &McpServerSpec,
    ) -> Result<Arc<McpConnection>, McpError> {
        let timeout = spec.timeout.unwrap_or(DEFAULT_MCP_TIMEOUT);
        let transport = StdioTransport::spawn(server, spec, timeout).await?;
        let connection = McpConnection::connect(server, Arc::new(transport)).await?;
        Ok(Arc::new(connection))
    }
}

pub const DEFAULT_MCP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum CapabilityError {
    #[error("MCP error: {0}")]
    Mcp(#[from] McpError),

    #[error("skill error: {0}")]
    Skill(String),

    #[error("tool registry error: {0}")]
    Tool(#[from] ToolError),

    #[error("skill `{skill}` references unknown tool `{tool}`")]
    UnknownTool { skill: String, tool: String },

    #[error("duplicate MCP server `{0}`")]
    DuplicateServer(String),

    #[error("invalid MCP server name `{0}`")]
    InvalidServerName(String),
}

/// Assemble MCP tools and a Skill whitelist onto a base registry.
pub async fn assemble(
    base: ToolRegistry,
    base_prompt: Option<String>,
    spec: CapabilitySpec,
) -> Result<AssembledCapabilities, CapabilityError> {
    assemble_with(base, base_prompt, spec, &StdioConnector).await
}

pub async fn assemble_with(
    base: ToolRegistry,
    base_prompt: Option<String>,
    spec: CapabilitySpec,
    connector: &dyn McpConnector,
) -> Result<AssembledCapabilities, CapabilityError> {
    if spec.is_empty() {
        return Ok(AssembledCapabilities::from_parts(base, None, Vec::new()));
    }

    let mut registry = base;
    let mut connections = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (server, server_spec) in &spec.mcp_servers {
        if server.trim().is_empty() {
            return Err(CapabilityError::InvalidServerName(server.clone()));
        }
        if !seen.insert(server.clone()) {
            return Err(CapabilityError::DuplicateServer(server.clone()));
        }
        let connection = connector.connect(server, server_spec).await?;
        for decl in connection.list_tools().await? {
            let tool = McpTool::new(
                server,
                decl,
                connection.clone(),
                server_spec.effect.unwrap_or(ToolEffect::SideEffect),
                server_spec.timeout.unwrap_or(DEFAULT_MCP_TIMEOUT),
            )?;
            registry.register_arc(Arc::new(tool))?;
        }
        connections.push(connection);
    }

    let mut system_prompt = None;
    if let Some(skill_dir) = &spec.skill_dir {
        let skill = load_skill(skill_dir)?;
        registry = filter_registry(&registry, &skill.name, &skill.allowed_tools)?;
        system_prompt = Some(prompt::compose(
            base_prompt.as_deref().unwrap_or(""),
            std::slice::from_ref(&skill.instructions),
        ));
    }

    Ok(AssembledCapabilities::from_parts(
        registry,
        system_prompt,
        connections,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;

    struct NoConnect;

    #[async_trait]
    impl McpConnector for NoConnect {
        async fn connect(
            &self,
            _server: &str,
            _spec: &McpServerSpec,
        ) -> Result<Arc<McpConnection>, McpError> {
            panic!("empty capability specs must not connect to MCP")
        }
    }

    #[tokio::test]
    async fn empty_spec_is_zero_side_effect() {
        let assembled = assemble_with(
            ToolRegistry::new(),
            Some("base".into()),
            CapabilitySpec::default(),
            &NoConnect,
        )
        .await
        .unwrap();

        assert!(assembled.registry.is_empty());
        assert!(assembled.system_prompt.is_none());
        assert!(assembled.connections().is_empty());
    }
}
