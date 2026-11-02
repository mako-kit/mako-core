//! Wire contract between the engine and `mako-worker`.
//!
//! One request and one response are exchanged as single JSON lines over the
//! worker's stdin/stdout. The worker closes every other inherited descriptor
//! before executing a tool.

use std::path::PathBuf;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::taskmemo::detailbook::DetailKind;
use crate::tools::{HostSandbox, ToolError, ToolOutput};

pub const WORKER_PROTOCOL_VERSION: u32 = 1;
pub const WORKER_PATH_ENV: &str = "MAKO_WORKER_PATH";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    Shell,
    Http,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerRequest {
    pub protocol_version: u32,
    pub core_version: String,
    pub kind: WorkerKind,
    pub tool: String,
    pub args: Value,
    pub workspace_root: PathBuf,
    pub read_paths: Vec<PathBuf>,
    pub cred_denylist: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub shell_allow_network: bool,
    pub http_allow_ips: Vec<IpNet>,
    pub host_sandbox: HostSandbox,
    pub skip_os_sandbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seatbelt_profile: Option<String>,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerResponse {
    pub protocol_version: u32,
    pub worker_version: String,
    pub outcome: WorkerOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkerOutcome {
    Ok {
        content_base64: String,
        kind: DetailKind,
        is_error: bool,
        summary: String,
        metadata: Value,
    },
    Error {
        message: String,
    },
}

impl WorkerResponse {
    pub fn success(output: ToolOutput) -> Self {
        Self {
            protocol_version: WORKER_PROTOCOL_VERSION,
            worker_version: env!("CARGO_PKG_VERSION").into(),
            outcome: WorkerOutcome::Ok {
                content_base64: STANDARD.encode(output.content),
                kind: output.kind,
                is_error: output.is_error,
                summary: output.summary,
                metadata: output.metadata,
            },
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            protocol_version: WORKER_PROTOCOL_VERSION,
            worker_version: env!("CARGO_PKG_VERSION").into(),
            outcome: WorkerOutcome::Error {
                message: message.into(),
            },
        }
    }

    pub fn into_output(self, tool: &str) -> Result<ToolOutput, ToolError> {
        if self.protocol_version != WORKER_PROTOCOL_VERSION {
            return Err(ToolError::failed(
                tool,
                format!(
                    "worker protocol version {} does not match core version {}",
                    self.protocol_version, WORKER_PROTOCOL_VERSION
                ),
            ));
        }
        if self.worker_version != env!("CARGO_PKG_VERSION") {
            return Err(ToolError::failed(
                tool,
                format!(
                    "worker version {} does not match core version {}",
                    self.worker_version,
                    env!("CARGO_PKG_VERSION")
                ),
            ));
        }
        match self.outcome {
            WorkerOutcome::Ok {
                content_base64,
                kind,
                is_error,
                summary,
                metadata,
            } => {
                let content = STANDARD.decode(content_base64).map_err(|err| {
                    ToolError::failed(tool, format!("worker returned invalid content: {err}"))
                })?;
                Ok(ToolOutput {
                    content,
                    kind,
                    is_error,
                    error_reason: is_error.then_some(crate::event::ErrorReason::ToolFailed),
                    summary,
                    metadata,
                })
            }
            WorkerOutcome::Error { message } => Err(ToolError::failed(tool, message)),
        }
    }
}

impl WorkerRequest {
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.max(1))
    }
}
