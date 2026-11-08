use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use ipnet::IpNet;
use serde_json::Value;

use mako_core::ToolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSandbox {
    None,
    Delegated,
    FullResponsibility,
}

impl FromStr for HostSandbox {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "delegated" => Ok(Self::Delegated),
            "full_responsibility" | "full-responsibility" => Ok(Self::FullResponsibility),
            other => Err(format!("unknown host_sandbox `{other}`")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SystemToolsConfig {
    pub workspace_root: PathBuf,
    pub read_paths: Vec<PathBuf>,
    pub cred_denylist: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub shell_allow_network: bool,
    pub http_allow_ips: Vec<IpNet>,
    pub worker_path: Option<PathBuf>,
    pub host_sandbox: HostSandbox,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl SystemToolsConfig {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        let workspace_root = workspace_root.into();
        let mut read_paths = vec![workspace_root.clone()];
        read_paths.extend(crate::platform::system_read_paths());
        Self {
            read_paths,
            cred_denylist: default_cred_denylist(),
            write_paths: vec![workspace_root.clone()],
            workspace_root,
            shell_allow_network: false,
            http_allow_ips: Vec::new(),
            worker_path: None,
            host_sandbox: HostSandbox::None,
            timeout: Duration::from_secs(30),
            max_output_bytes: 8 * 1024 * 1024,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let workspace = canonicalize_lenient(&self.workspace_root);
        if !workspace.exists() {
            return Err(format!(
                "workspace root `{}` does not exist",
                self.workspace_root.display()
            ));
        }
        if crate::platform::requires_disjoint_credential_paths() {
            for deny in &self.cred_denylist {
                let deny = canonicalize_lenient(deny);
                for read in &self.read_paths {
                    let read = canonicalize_lenient(read);
                    if is_under(&deny, &read) {
                        return Err(format!(
                            "cred_denylist path `{}` is under read_path `{}`; Landlock cannot subtract it on Linux",
                            deny.display(),
                            read.display()
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check_read(&self, args: &Value) -> Result<(), ToolError> {
        let path = relative_path(args, "read_file")?;
        let candidate = canonicalize_lenient(&self.workspace_root.join(&path));
        if self
            .cred_denylist
            .iter()
            .any(|deny| is_under(&candidate, &canonicalize_lenient(deny)))
        {
            return Err(ToolError::PermissionDenied {
                tool: "read_file".into(),
                message: format!("path `{}` is denied", path.display()),
            });
        }
        if !self
            .read_paths
            .iter()
            .any(|allowed| is_under(&candidate, &canonicalize_lenient(allowed)))
        {
            return Err(ToolError::PermissionDenied {
                tool: "read_file".into(),
                message: format!("path `{}` is outside read_paths", path.display()),
            });
        }
        Ok(())
    }

    pub(crate) fn check_write(&self, args: &Value) -> Result<(), ToolError> {
        let path = relative_path(args, "write_file")?;
        let candidate = canonicalize_lenient(&self.workspace_root.join(&path));
        if !self
            .write_paths
            .iter()
            .any(|allowed| is_under(&candidate, &canonicalize_lenient(allowed)))
        {
            return Err(ToolError::PermissionDenied {
                tool: "write_file".into(),
                message: format!("path `{}` is outside write_paths", path.display()),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ToolConfig {
    pub workspace_root: PathBuf,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl From<&SystemToolsConfig> for ToolConfig {
    fn from(config: &SystemToolsConfig) -> Self {
        Self {
            workspace_root: config.workspace_root.clone(),
            timeout: config.timeout,
            max_output_bytes: config.max_output_bytes,
        }
    }
}

fn relative_path(args: &Value, tool: &str) -> Result<PathBuf, ToolError> {
    let text = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::invalid(tool, "missing non-empty string `path`"))?;
    let path = Path::new(text);
    if path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(ToolError::PermissionDenied {
            tool: tool.into(),
            message: format!("path `{text}` must be relative to the workspace"),
        });
    }
    Ok(path.to_owned())
}

pub(crate) fn canonicalize_lenient(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let Ok(canonical) = fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut missing = Vec::new();
    let mut cursor = absolute.as_path();
    while !cursor.exists() {
        if let Some(name) = cursor.file_name() {
            missing.push(name.to_os_string());
        }
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    let mut result = fs::canonicalize(cursor).unwrap_or_else(|_| cursor.to_owned());
    for component in missing.into_iter().rev() {
        result.push(component);
    }
    result
}

fn is_under(path: &Path, parent: &Path) -> bool {
    path == parent || path.starts_with(parent)
}

fn default_cred_denylist() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    vec![
        home.join(".ssh"),
        home.join(".aws"),
        home.join(".mako").join("mako.config.json"),
        home.join(".mako").join("auth.json"),
    ]
}
