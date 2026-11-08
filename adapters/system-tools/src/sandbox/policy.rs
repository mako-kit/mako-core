//! Immutable policy passed to one confined worker.

use std::path::PathBuf;

use ipnet::IpNet;

use crate::{HostSandbox, SystemToolsConfig};

#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub read_paths: Vec<PathBuf>,
    pub cred_denylist: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub shell_allow_network: bool,
    pub http_allow_ips: Vec<IpNet>,
    pub host_sandbox: HostSandbox,
}

impl From<&SystemToolsConfig> for SandboxPolicy {
    fn from(profile: &SystemToolsConfig) -> Self {
        Self {
            read_paths: profile.read_paths.clone(),
            cred_denylist: profile.cred_denylist.clone(),
            write_paths: profile.write_paths.clone(),
            shell_allow_network: profile.shell_allow_network,
            http_allow_ips: profile.http_allow_ips.clone(),
            host_sandbox: profile.host_sandbox,
        }
    }
}
