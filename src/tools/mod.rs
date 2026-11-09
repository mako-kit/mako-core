//! Tool contract and registry.
//!
//! A tool owns a stable specification and executes only when the engine asks
//! it to. Confirmation is a policy decision made by the engine on every call;
//! it is intentionally not baked into the mechanism.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::taskmemo::detailbook::DetailKind;

pub mod host;
pub mod permission;

pub use permission::{
    ApprovalMode, PolicyDecision, SimpleToolPolicy, ToolEffect, ToolPolicy, ToolPolicyRequest,
};

/// Where a tool executes.
///
/// This is deliberately independent of [`ToolEffect`]: the effect says whether
/// a call needs approval and which sandbox policy applies, while the execution
/// location says whether the engine runs the tool future or waits for the
/// direct host broker. An in-process adapter may still own a worker transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExecution {
    InProcess,
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallContext {
    pub run_id: String,
    pub call_id: String,
    pub operation_id: String,
}

/// The model-visible description of a tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool arguments.
    pub parameters: Value,
    /// Whether replaying the same logical operation is safe. Host tools also
    /// receive a stable operation id so they can deduplicate retries.
    pub idempotent: bool,
}

/// A tool result before the engine stores its raw content in the DetailBook.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: Vec<u8>,
    pub kind: DetailKind,
    pub is_error: bool,
    /// Machine-readable cause when `is_error` is true; `None` otherwise.
    pub error_reason: Option<crate::event::ErrorReason>,
    /// Short, human-readable text for the CLI and event stream.
    pub summary: String,
    /// Structured metadata such as HTTP status, headers, exit code, etc.
    pub metadata: Value,
}

impl ToolOutput {
    pub fn success(kind: DetailKind, content: Vec<u8>, summary: impl Into<String>) -> Self {
        Self {
            content,
            kind,
            is_error: false,
            error_reason: None,
            summary: summary.into(),
            metadata: Value::Null,
        }
    }

    pub fn error(kind: DetailKind, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            content: message.as_bytes().to_vec(),
            kind,
            is_error: true,
            error_reason: Some(crate::event::ErrorReason::ToolFailed),
            summary: message,
            metadata: Value::Null,
        }
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_error_reason(mut self, reason: crate::event::ErrorReason) -> Self {
        self.error_reason = Some(reason);
        self
    }
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid arguments for `{tool}`: {message}")]
    InvalidArguments { tool: String, message: String },

    #[error("tool `{tool}` failed: {message}")]
    Failed { tool: String, message: String },

    #[error("tool `{tool}` timed out")]
    Timeout { tool: String },

    #[error("tool `{tool}` is unavailable: {message}")]
    Unavailable { tool: String, message: String },

    #[error("permission denied for `{tool}`: {message}")]
    PermissionDenied { tool: String, message: String },

    #[error("I/O error for `{path:?}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl ToolError {
    pub fn invalid(tool: impl Into<String>, message: impl Into<String>) -> Self {
        Self::InvalidArguments {
            tool: tool.into(),
            message: message.into(),
        }
    }

    pub fn failed(tool: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed {
            tool: tool.into(),
            message: message.into(),
        }
    }

    pub fn unavailable(tool: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Unavailable {
            tool: tool.into(),
            message: message.into(),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;

    /// Stable effect class used by permission and approval policy.
    fn effect(&self) -> ToolEffect;

    /// Execution route. Adapter-owned workers still use `InProcess` here
    /// because core awaits the adapter future rather than spawning the worker.
    fn execution(&self) -> ToolExecution {
        ToolExecution::InProcess
    }

    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError>;

    async fn execute_with_context(
        &self,
        args: Value,
        _context: ToolCallContext,
    ) -> Result<ToolOutput, ToolError> {
        self.execute(args).await
    }

    /// Reserved cancellation hook. MVP tools are short-lived commands/requests;
    /// the default is deliberately a no-op.
    fn cancel(&self) {}
}

/// Name-indexed tool registry. A `BTreeMap` keeps the exported specs stable,
/// which makes prompts and tests deterministic.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a tool. Duplicate names are rejected rather than silently
    /// replacing an existing capability.
    pub fn register<T>(&mut self, tool: T) -> Result<(), ToolError>
    where
        T: Tool + 'static,
    {
        let name = tool.spec().name.clone();
        if self.tools.contains_key(&name) {
            return Err(ToolError::failed(
                name.clone(),
                format!("tool `{name}` is already registered"),
            ));
        }
        self.tools.insert(name, Arc::new(tool));
        Ok(())
    }

    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) -> Result<(), ToolError> {
        let name = tool.spec().name.clone();
        if self.tools.contains_key(&name) {
            return Err(ToolError::failed(
                name.clone(),
                format!("tool `{name}` is already registered"),
            ));
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    pub fn register_boxed(&mut self, tool: Box<dyn Tool>) -> Result<(), ToolError> {
        self.register_arc(Arc::<dyn Tool>::from(tool))
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .map(|tool| tool.spec().clone())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}
