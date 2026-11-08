//! OS sandbox boundary for side-effecting tools.
//!
//! Platform selection is the only place in this module tree that uses
//! conditional compilation. The macOS and Linux implementations assume they
//! are being compiled for their own platform.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::{Profile, Tool, ToolConfig, ToolEffect, ToolError, ToolOutput};

pub mod policy;
mod process;
pub mod protocol;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod unsupported;

pub use policy::SandboxPolicy;
pub use protocol::{
    WorkerKind, WorkerOutcome, WorkerRequest, WorkerResponse, WORKER_PATH_ENV,
    WORKER_PROTOCOL_VERSION,
};

/// Everything a worker needs that is not part of the reusable policy.
#[derive(Debug, Clone)]
pub struct ConfinedAction {
    pub tool: String,
    pub args: Value,
    pub workspace_root: PathBuf,
    pub max_output_bytes: usize,
    pub timeout: Duration,
    pub worker_path: Option<PathBuf>,
    pub skip_os_sandbox: bool,
}

#[async_trait]
pub trait Sandbox: Send + Sync {
    async fn run_confined(
        &self,
        kind: WorkerKind,
        policy: &SandboxPolicy,
        action: ConfinedAction,
    ) -> Result<ToolOutput, ToolError>;
}

pub fn platform_sandbox() -> Box<dyn Sandbox> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::SeatbeltSandbox)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LandlockSandbox)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Box::new(unsupported::UnsupportedSandbox)
    }
}

pub fn platform_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

pub fn worker_kind(effect: ToolEffect) -> Option<WorkerKind> {
    match effect {
        ToolEffect::ReadOnly => None,
        ToolEffect::Write => Some(WorkerKind::File),
        ToolEffect::Shell => Some(WorkerKind::Shell),
        ToolEffect::Network => Some(WorkerKind::Http),
        ToolEffect::SideEffect => None,
    }
}

pub(crate) fn build_request(
    kind: WorkerKind,
    policy: &SandboxPolicy,
    action: &ConfinedAction,
) -> WorkerRequest {
    WorkerRequest {
        protocol_version: WORKER_PROTOCOL_VERSION,
        core_version: env!("CARGO_PKG_VERSION").into(),
        kind,
        tool: action.tool.clone(),
        args: action.args.clone(),
        workspace_root: action.workspace_root.clone(),
        read_paths: policy.read_paths.clone(),
        cred_denylist: policy.cred_denylist.clone(),
        write_paths: policy.write_paths.clone(),
        shell_allow_network: policy.shell_allow_network,
        http_allow_ips: policy.http_allow_ips.clone(),
        host_sandbox: policy.host_sandbox,
        skip_os_sandbox: action.skip_os_sandbox,
        seatbelt_profile: None,
        timeout_ms: action.timeout.as_millis().min(u64::MAX as u128) as u64,
        max_output_bytes: action.max_output_bytes,
    }
}

pub fn policy_from_profile(profile: &Profile) -> SandboxPolicy {
    SandboxPolicy::from(profile)
}

/// Runs inside `mako-worker` after it has read the request and before any tool
/// code runs. Both platforms apply their OS restriction here: Landlock on
/// Linux and Seatbelt on macOS. A failure is fatal to the worker request; the
/// tool is never executed unsandboxed.
pub fn apply_worker_os_policy(request: &WorkerRequest) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux::apply_worker_policy(request)
    }
    #[cfg(target_os = "macos")]
    {
        macos::apply_worker_policy(request)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = request;
        Ok(())
    }
}

pub async fn execute_worker_request(request: WorkerRequest) -> Result<ToolOutput, ToolError> {
    validate_worker_tool(&request)?;
    apply_worker_os_policy(&request).map_err(|err| {
        ToolError::failed(
            &request.tool,
            format!("failed to apply worker sandbox: {err}"),
        )
    })?;

    let config = ToolConfig {
        workspace_root: request.workspace_root.clone(),
        timeout: request.timeout(),
        max_output_bytes: request.max_output_bytes,
    };
    match request.kind {
        WorkerKind::File => {
            let tool = crate::tools::common::write_file::WriteFileTool::new(config);
            tool.execute(request.args).await
        }
        WorkerKind::Http => {
            let tool = crate::tools::common::http::HttpRequestTool::new_confined(
                config,
                request.http_allow_ips.clone(),
            )?;
            tool.execute(request.args).await
        }
        WorkerKind::Shell => platform_shell_tool(config)?.execute(request.args).await,
    }
}

fn validate_worker_tool(request: &WorkerRequest) -> Result<(), ToolError> {
    let expected = match request.kind {
        WorkerKind::File => "write_file",
        WorkerKind::Http => "http_request",
        WorkerKind::Shell => "shell",
    };
    if request.tool != expected {
        return Err(ToolError::failed(
            &request.tool,
            format!(
                "worker kind {:?} can only execute `{expected}`, not `{}`",
                request.kind, request.tool
            ),
        ));
    }
    if request.protocol_version != WORKER_PROTOCOL_VERSION {
        return Err(ToolError::failed(
            &request.tool,
            format!(
                "unsupported worker protocol version {}",
                request.protocol_version
            ),
        ));
    }
    if request.core_version != env!("CARGO_PKG_VERSION") {
        return Err(ToolError::failed(
            &request.tool,
            format!(
                "worker/core version mismatch: worker {}, core {}",
                env!("CARGO_PKG_VERSION"),
                request.core_version
            ),
        ));
    }
    Ok(())
}

fn platform_shell_tool(config: ToolConfig) -> Result<Box<dyn crate::tools::Tool>, ToolError> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(crate::tools::macos::shell::ShellTool::new(config)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = config;
        Err(ToolError::failed(
            "shell",
            "shell is not available in this mako-core platform build",
        ))
    }
}
