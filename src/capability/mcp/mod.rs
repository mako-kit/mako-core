//! MCP adapter boundary.
//!
//! The protocol and connection lifecycle live outside the kernel. The only
//! thing exposed to the engine is the adapted [`crate::tools::Tool`].

mod client;
mod tool;
mod transport;

pub use client::{McpCallResult, McpConnection, McpToolDecl};
pub use tool::McpTool;
pub use transport::{McpTransport, StdioTransport};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("failed to spawn MCP server `{server}`: {source}")]
    Spawn {
        server: String,
        #[source]
        source: std::io::Error,
    },

    #[error("MCP protocol error: {0}")]
    Protocol(String),

    #[error("MCP server returned error {code}: {message}")]
    ServerError { code: i64, message: String },

    #[error("MCP transport is closed")]
    Closed,

    #[error("MCP request `{method}` timed out")]
    Timeout { method: String },
}
