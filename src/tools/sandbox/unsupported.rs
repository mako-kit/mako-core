//! Fail-closed backend for platforms without a supported OS sandbox.

use async_trait::async_trait;

use crate::tools::{HostSandbox, ToolError, ToolOutput};

use super::process::{self, LaunchSpec};
use super::{build_request, ConfinedAction, Sandbox, SandboxPolicy, WorkerKind};

pub(crate) struct UnsupportedSandbox;

#[async_trait]
impl Sandbox for UnsupportedSandbox {
    async fn run_confined(
        &self,
        kind: WorkerKind,
        policy: &SandboxPolicy,
        action: ConfinedAction,
    ) -> Result<ToolOutput, ToolError> {
        if policy.host_sandbox != HostSandbox::FullResponsibility {
            return Err(ToolError::failed(
                &action.tool,
                "this platform has no supported OS sandbox; refusing side-effect execution",
            ));
        }
        let worker = process::resolve_worker_path(action.worker_path.as_deref())?;
        let request = build_request(kind, policy, &action);
        let response = process::run(LaunchSpec {
            program: worker,
            args: Vec::new(),
            request,
            timeout: action.timeout,
        })
        .await?;
        response.into_output(&action.tool)
    }
}
