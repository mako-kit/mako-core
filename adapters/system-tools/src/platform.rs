//! Centralized OS selection for the system adapter.

use std::path::PathBuf;

use mako_core::{Tool, ToolError, ToolRegistry};

use crate::config::ToolConfig;
use crate::sandbox::{Sandbox, WorkerRequest};
use crate::SystemToolsConfig;

#[cfg(target_os = "linux")]
#[path = "sandbox/linux.rs"]
mod backend;
#[cfg(target_os = "macos")]
#[path = "sandbox/macos.rs"]
mod backend;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[path = "sandbox/unsupported.rs"]
mod backend;

#[cfg(target_os = "macos")]
#[path = "tools/macos/mod.rs"]
mod macos_tools;

pub(crate) fn sandbox() -> Box<dyn Sandbox> {
    #[cfg(target_os = "macos")]
    return Box::new(backend::SeatbeltSandbox);
    #[cfg(target_os = "linux")]
    return Box::new(backend::LandlockSandbox);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return Box::new(backend::UnsupportedSandbox);
}

pub(crate) fn apply_worker_policy(request: &WorkerRequest) -> Result<(), String> {
    backend::apply_worker_policy(request)
}

pub(crate) fn shell_tool(config: ToolConfig) -> Result<Box<dyn Tool>, ToolError> {
    #[cfg(target_os = "macos")]
    return Ok(Box::new(macos_tools::shell::ShellTool::new(config)));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = config;
        Err(ToolError::failed(
            "shell",
            "shell is not available in this mako-system-tools platform build",
        ))
    }
}

pub(crate) fn register_shell(
    registry: &mut ToolRegistry,
    config: &SystemToolsConfig,
) -> Result<(), ToolError> {
    #[cfg(target_os = "macos")]
    {
        use crate::{SystemTool, SystemToolKind};
        let shell = macos_tools::shell::ShellTool::new(ToolConfig::from(config));
        registry.register(SystemTool::new(
            shell.spec().clone(),
            SystemToolKind::Shell,
            config,
        ))?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (registry, config);
    Ok(())
}

#[cfg(test)]
pub(crate) const fn has_shell() -> bool {
    cfg!(target_os = "macos")
}

pub(crate) const fn sandbox_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

pub(crate) const fn requires_disjoint_credential_paths() -> bool {
    cfg!(target_os = "linux")
}

pub(crate) fn system_read_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    let paths = [
        "/usr",
        "/bin",
        "/sbin",
        "/System",
        "/Library",
        "/private/etc",
        "/private/var/db",
        "/private/var/run",
        "/dev/null",
        "/dev/zero",
        "/dev/urandom",
        "/dev/random",
    ];
    #[cfg(target_os = "linux")]
    let paths = [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc",
        "/dev/null",
        "/dev/zero",
        "/dev/urandom",
        "/dev/random",
    ];
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let paths: [&str; 0] = [];
    paths.into_iter().map(PathBuf::from).collect()
}
