//! Permission profile and pre-execution checks.
//!
//! The profile is the declarative half of the tool fence. The OS sandbox is
//! still the enforcement boundary for shell commands; this layer gives
//! structured tools a precise, fast rejection and keeps configuration errors
//! visible before a worker starts.

use std::fs;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use ipnet::IpNet;
use serde_json::Value;

use crate::taskmemo::types::ToolCall;
use crate::tools::{ToolError, ToolExecution};

/// The stable effect class of a tool. This replaces the old per-tool
/// `needs_confirm` decision so approval has one source of truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    ReadOnly,
    Write,
    Shell,
    Network,
    SideEffect,
}

impl FromStr for ToolEffect {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read_only" | "read-only" => Ok(Self::ReadOnly),
            "write" => Ok(Self::Write),
            "shell" => Ok(Self::Shell),
            "network" => Ok(Self::Network),
            "side_effect" | "side-effect" => Ok(Self::SideEffect),
            other => Err(format!("unknown tool effect `{other}`")),
        }
    }
}

/// How often a side-effecting tool is allowed to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    ReadOnly,
    OnRequest,
    FullAccess,
}

impl FromStr for ApprovalMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read-only" | "read_only" => Ok(Self::ReadOnly),
            "on-request" | "on_request" => Ok(Self::OnRequest),
            "full-access" | "full_access" => Ok(Self::FullAccess),
            other => Err(format!("unknown approval_mode `{other}`")),
        }
    }
}

/// Who owns the OS sandbox boundary for a run.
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

/// A per-engine permission profile. Paths are stored as configured; validation
/// canonicalizes them before the engine starts.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    pub allowed_tools: Vec<String>,
    pub read_paths: Vec<PathBuf>,
    pub cred_denylist: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub shell_allow_network: bool,
    pub http_allow_ips: Vec<IpNet>,
    pub escape_hatch_tools: Vec<String>,
    pub approval_mode: ApprovalMode,
    pub host_sandbox: HostSandbox,
}

/// A safe default: read/write only the workspace, no network, ask before side
/// effects, and deny the usual credential locations even if a later profile
/// broadens reads.
pub fn default_profile(workspace_root: impl Into<PathBuf>) -> Profile {
    let workspace = workspace_root.into();
    let mut read_paths = vec![workspace.clone()];
    read_paths.extend(system_read_paths());

    Profile {
        allowed_tools: Vec::new(),
        read_paths,
        cred_denylist: default_cred_denylist(),
        write_paths: vec![workspace],
        shell_allow_network: false,
        http_allow_ips: Vec::new(),
        escape_hatch_tools: Vec::new(),
        approval_mode: ApprovalMode::OnRequest,
        host_sandbox: HostSandbox::None,
    }
}

/// Check a call before approval and execution. Every effect passes this layer,
/// including `ReadOnly`.
pub fn check(
    profile: &Profile,
    call: &ToolCall,
    effect: ToolEffect,
    workspace_root: &Path,
) -> Result<(), ToolError> {
    check_with_execution(profile, call, effect, workspace_root, ToolExecution::Worker)
}

/// Check a call knowing where it will execute.
///
/// The HTTP URL/IP allowlist describes the confined `http_request` worker's
/// operand. In-process network adapters (MCP) have no URL operand in this
/// sense; they are still gated by `allowed_tools` and by approval.
pub fn check_with_execution(
    profile: &Profile,
    call: &ToolCall,
    effect: ToolEffect,
    workspace_root: &Path,
    execution: ToolExecution,
) -> Result<(), ToolError> {
    if !profile.allowed_tools.is_empty()
        && !profile.allowed_tools.iter().any(|name| name == &call.name)
    {
        return Err(ToolError::PermissionDenied {
            tool: call.name.clone(),
            message: "tool is not in allowed_tools".into(),
        });
    }

    match effect {
        ToolEffect::ReadOnly if execution == ToolExecution::Host => Ok(()),
        ToolEffect::ReadOnly => {
            // Structured file readers pass the path they intend to read. A
            // read-only tool with no path argument (for example an in-memory
            // computation tool) is still constrained by allowed_tools, but has
            // no filesystem operand for this layer to validate.
            if call.args.get("path").is_some() {
                check_read_path(profile, call, workspace_root)
            } else {
                Ok(())
            }
        }
        ToolEffect::Write => check_write_path(profile, call, workspace_root),
        ToolEffect::Network if execution == ToolExecution::InProcess => Ok(()),
        ToolEffect::Network => check_http_url(profile, call),
        ToolEffect::SideEffect if execution == ToolExecution::Host => Ok(()),
        ToolEffect::SideEffect => Err(ToolError::PermissionDenied {
            tool: call.name.clone(),
            message: "side_effect is only valid for host tools".into(),
        }),
        // Shell file/network policy is only enforceable by the OS sandbox; the
        // permission layer cannot statically understand an arbitrary command.
        ToolEffect::Shell => Ok(()),
    }
}

/// Validate configuration invariants that must hold before any tool can run.
pub fn validate_profile(
    profile: &Profile,
    taskdir: &Path,
    workspace_root: &Path,
) -> Result<(), String> {
    let taskdir = canonicalize_lenient(taskdir);
    let workspace = canonicalize_lenient(workspace_root);
    if paths_intersect(&taskdir, &workspace) {
        return Err(format!(
            "taskdir `{}` and workspace `{}` must not intersect",
            taskdir.display(),
            workspace.display()
        ));
    }

    // A write path that contains taskdir would let a tool modify the journal
    // and detailbook, defeating recovery integrity.
    for write_path in &profile.write_paths {
        let write_path = canonicalize_lenient(write_path);
        if is_under(&taskdir, &write_path) {
            return Err(format!(
                "write path `{}` contains taskdir `{}`",
                write_path.display(),
                taskdir.display()
            ));
        }
    }

    // Landlock can only add allowed paths, never subtract a child. A denylist
    // under an allowed read path is therefore an invalid Linux profile.
    if cfg!(target_os = "linux") {
        for deny in &profile.cred_denylist {
            let deny = canonicalize_lenient(deny);
            for read in &profile.read_paths {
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

/// Canonicalize as much of a path as exists. This lets startup validation work
/// before a fresh task directory has been created and keeps missing credential
/// paths from making the default profile unusable.
pub fn canonicalize_lenient(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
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
    let mut result = fs::canonicalize(cursor).unwrap_or_else(|_| cursor.to_path_buf());
    for component in missing.into_iter().rev() {
        result.push(component);
    }
    result
}

fn check_read_path(
    profile: &Profile,
    call: &ToolCall,
    workspace_root: &Path,
) -> Result<(), ToolError> {
    let path = path_argument(call)?;
    let candidate = canonicalize_lenient(&workspace_root.join(&path));

    for deny in &profile.cred_denylist {
        if is_under(&candidate, &canonicalize_lenient(deny)) {
            return Err(ToolError::PermissionDenied {
                tool: call.name.clone(),
                message: format!("path `{}` is denied", path.display()),
            });
        }
    }

    if !profile
        .read_paths
        .iter()
        .any(|allowed| is_under(&candidate, &canonicalize_lenient(allowed)))
    {
        return Err(ToolError::PermissionDenied {
            tool: call.name.clone(),
            message: format!("path `{}` is outside read_paths", path.display()),
        });
    }
    Ok(())
}

fn check_write_path(
    profile: &Profile,
    call: &ToolCall,
    workspace_root: &Path,
) -> Result<(), ToolError> {
    let path = path_argument(call)?;
    let candidate = canonicalize_lenient(&workspace_root.join(&path));
    if !profile
        .write_paths
        .iter()
        .any(|allowed| is_under(&candidate, &canonicalize_lenient(allowed)))
    {
        return Err(ToolError::PermissionDenied {
            tool: call.name.clone(),
            message: format!("path `{}` is outside write_paths", path.display()),
        });
    }
    Ok(())
}

fn check_http_url(profile: &Profile, call: &ToolCall) -> Result<(), ToolError> {
    let url_text = call
        .args
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::invalid(call.name.clone(), "missing non-empty string `url`"))?;
    let url = reqwest::Url::parse(url_text)
        .map_err(|err| ToolError::invalid(call.name.clone(), format!("invalid URL: {err}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ToolError::PermissionDenied {
            tool: call.name.clone(),
            message: "only http(s) URLs are allowed".into(),
        });
    }

    let Some(host) = url.host_str() else {
        return Err(ToolError::invalid(call.name.clone(), "URL has no host"));
    };
    if profile.http_allow_ips.is_empty() {
        return Err(ToolError::PermissionDenied {
            tool: call.name.clone(),
            message: "http allowlist is empty".into(),
        });
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !profile.http_allow_ips.iter().any(|net| net.contains(&ip)) {
            return Err(ToolError::PermissionDenied {
                tool: call.name.clone(),
                message: format!("IP `{ip}` is not in http_allow_ips"),
            });
        }
    }
    Ok(())
}

fn path_argument(call: &ToolCall) -> Result<PathBuf, ToolError> {
    let text = call
        .args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::invalid(call.name.clone(), "missing non-empty string `path`"))?;
    let path = Path::new(text);
    if path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(ToolError::PermissionDenied {
            tool: call.name.clone(),
            message: format!("path `{text}` must be relative to the workspace"),
        });
    }
    Ok(path.to_path_buf())
}

fn paths_intersect(left: &Path, right: &Path) -> bool {
    is_under(left, right) || is_under(right, left)
}

fn is_under(path: &Path, parent: &Path) -> bool {
    path == parent || path.starts_with(parent)
}

fn system_read_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        [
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
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect()
    }
    #[cfg(target_os = "linux")]
    {
        [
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
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall::new("c1", name, args)
    }

    #[test]
    fn default_profile_allows_workspace_reads_but_not_credentials() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mut profile = default_profile(&workspace);
        let deny = workspace.join("secret");
        fs::write(&deny, b"secret").unwrap();
        profile.cred_denylist = vec![deny];
        let call = call("read_file", json!({"path": "secret"}));
        let err = check(&profile, &call, ToolEffect::ReadOnly, &workspace).unwrap_err();
        assert!(err.to_string().contains("denied"));
    }

    #[test]
    fn taskdir_inside_workspace_fails_closed() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let taskdir = workspace.join("task");
        fs::create_dir_all(&taskdir).unwrap();
        let mut profile = default_profile(&workspace);
        profile.cred_denylist.clear();
        let err = validate_profile(&profile, &taskdir, &workspace).unwrap_err();
        assert!(err.contains("must not intersect"));
    }

    #[test]
    fn allowed_tools_is_enforced_for_every_effect() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mut profile = default_profile(&workspace);
        profile.allowed_tools = vec!["read_file".into()];
        let err = check(
            &profile,
            &call("write_file", json!({"path": "x", "content": "x"})),
            ToolEffect::Write,
            &workspace,
        )
        .unwrap_err();
        assert!(err.to_string().contains("allowed_tools"));
    }

    #[cfg(unix)]
    #[test]
    fn read_symlink_escape_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret"), b"secret").unwrap();
        symlink(outside.join("secret"), workspace.join("link")).unwrap();
        let profile = default_profile(&workspace);
        let err = check(
            &profile,
            &call("read_file", json!({"path": "link"})),
            ToolEffect::ReadOnly,
            &workspace,
        )
        .unwrap_err();
        assert!(err.to_string().contains("read_paths"));
    }

    #[test]
    fn http_allowlist_rejects_unlisted_direct_ip() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mut profile = default_profile(&workspace);
        profile.http_allow_ips = vec!["127.0.0.1/32".parse().unwrap()];
        let err = check(
            &profile,
            &call("http_request", json!({"url": "http://192.0.2.10/"})),
            ToolEffect::Network,
            &workspace,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not in http_allow_ips"));
    }

    #[test]
    fn in_process_network_tools_skip_the_http_operand_allowlist() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let profile = default_profile(&workspace);
        let call = call("mcp__demo__search", json!({"query": "mako"}));

        check_with_execution(
            &profile,
            &call,
            ToolEffect::Network,
            &workspace,
            ToolExecution::InProcess,
        )
        .unwrap();

        let err = check_with_execution(
            &profile,
            &call,
            ToolEffect::Network,
            &workspace,
            ToolExecution::Worker,
        )
        .unwrap_err();
        assert!(err.to_string().contains("url"));
    }

    #[test]
    fn host_tool_arguments_are_opaque_to_file_path_policy() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let profile = default_profile(&workspace);
        let call = call("mako__project__check", json!({"path": "../logical-id"}));

        check_with_execution(
            &profile,
            &call,
            ToolEffect::ReadOnly,
            &workspace,
            ToolExecution::Host,
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_symlink_into_taskdir_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let taskdir = dir.path().join("task");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&taskdir).unwrap();
        symlink(&taskdir, workspace.join("journal-link")).unwrap();
        let profile = default_profile(&workspace);
        let err = check(
            &profile,
            &call(
                "write_file",
                json!({"path": "journal-link/journal.jsonl", "content": "tamper"}),
            ),
            ToolEffect::Write,
            &workspace,
        )
        .unwrap_err();
        assert!(err.to_string().contains("write_paths"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_rejects_credential_path_under_a_read_path() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let secret = workspace.join(".ssh");
        fs::create_dir_all(&secret).unwrap();
        let mut profile = default_profile(&workspace);
        profile.cred_denylist = vec![secret];
        let err = validate_profile(&profile, &dir.path().join("task"), &workspace).unwrap_err();
        assert!(err.contains("Landlock cannot subtract"));
    }
}
