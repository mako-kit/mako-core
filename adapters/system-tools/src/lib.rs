//! System tool adapter for mako-core.

mod config;
mod platform;
pub mod sandbox;
mod tools;

use async_trait::async_trait;
use serde_json::Value;

use mako_core::{
    DetailKind, ErrorReason, Tool, ToolEffect, ToolError, ToolOutput, ToolRegistry, ToolSpec,
};

pub use config::{HostSandbox, SystemToolsConfig};

use config::ToolConfig;
use sandbox::{ConfinedAction, WorkerKind};
use tools::common::http::HttpRequestTool;
use tools::common::read_file::ReadFileTool;
use tools::common::write_file::WriteFileTool;

#[derive(Debug, Clone, Copy)]
enum SystemToolKind {
    Read,
    Write,
    Http,
    Shell,
}

struct SystemTool {
    spec: ToolSpec,
    kind: SystemToolKind,
    config: SystemToolsConfig,
}

impl SystemTool {
    fn new(spec: ToolSpec, kind: SystemToolKind, config: &SystemToolsConfig) -> Self {
        Self {
            spec,
            kind,
            config: config.clone(),
        }
    }

    async fn run_worker(&self, kind: WorkerKind, args: Value) -> Result<ToolOutput, ToolError> {
        let action = ConfinedAction {
            tool: self.spec.name.clone(),
            args,
            workspace_root: self.config.workspace_root.clone(),
            max_output_bytes: self.config.max_output_bytes,
            timeout: self.config.timeout,
            worker_path: self.config.worker_path.clone(),
        };
        match sandbox::platform_sandbox()
            .run_confined(kind, &sandbox::SandboxPolicy::from(&self.config), action)
            .await
        {
            Ok(output) => Ok(output),
            Err(ToolError::Unavailable { message, .. }) => Ok(ToolOutput::error(
                DetailKind::ToolError,
                format!("mako-worker unavailable: {message}"),
            )
            .with_error_reason(ErrorReason::WorkerMissing)),
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl Tool for SystemTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::SideEffect
    }

    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        match self.kind {
            SystemToolKind::Read => {
                self.config.check_read(&args)?;
                ReadFileTool::new(ToolConfig::from(&self.config))
                    .execute(args)
                    .await
            }
            SystemToolKind::Write => {
                self.config.check_write(&args)?;
                self.run_worker(WorkerKind::File, args).await
            }
            SystemToolKind::Http => self.run_worker(WorkerKind::Http, args).await,
            SystemToolKind::Shell => self.run_worker(WorkerKind::Shell, args).await,
        }
    }
}

pub fn default_registry(config: &SystemToolsConfig) -> Result<ToolRegistry, ToolError> {
    std::fs::create_dir_all(&config.workspace_root).map_err(|source| ToolError::Io {
        path: config.workspace_root.clone(),
        source,
    })?;
    config
        .validate()
        .map_err(|message| ToolError::failed("system_tools", message))?;
    let tool_config = ToolConfig::from(config);
    let mut registry = ToolRegistry::new();

    let read = ReadFileTool::new(tool_config.clone());
    registry.register(SystemTool::new(
        read.spec().clone(),
        SystemToolKind::Read,
        config,
    ))?;

    let write = WriteFileTool::new(tool_config.clone());
    registry.register(SystemTool::new(
        write.spec().clone(),
        SystemToolKind::Write,
        config,
    ))?;

    let http = HttpRequestTool::new(tool_config.clone())?;
    registry.register(SystemTool::new(
        http.spec().clone(),
        SystemToolKind::Http,
        config,
    ))?;

    let _ = tool_config;
    platform::register_shell(&mut registry, config)?;

    Ok(registry)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn default_registry_contains_platform_tools_and_marks_them_side_effecting() {
        let dir = tempfile::tempdir().unwrap();
        let registry = default_registry(&SystemToolsConfig::new(dir.path())).unwrap();
        let names: BTreeSet<_> = registry.specs().into_iter().map(|spec| spec.name).collect();

        let mut expected: BTreeSet<_> = ["http_request", "read_file", "write_file"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        if platform::has_shell() {
            expected.insert("shell".into());
        }

        assert_eq!(names, expected);
        for name in names {
            assert_eq!(
                registry.get(&name).unwrap().effect(),
                ToolEffect::SideEffect
            );
        }
    }
}
