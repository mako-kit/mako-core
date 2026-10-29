//! Linux backend: Landlock for files and a network namespace for networking.

use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::tools::permission::canonicalize_lenient;
use crate::tools::{HostSandbox, ToolError, ToolOutput};

use super::process::{self, LaunchSpec};
use super::{build_request, ConfinedAction, Sandbox, SandboxPolicy, WorkerKind, WorkerRequest};

const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

const READ_ACCESS: u64 =
    LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
const WRITE_ACCESS: u64 = LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_REMOVE_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_FILE
    | LANDLOCK_ACCESS_FS_MAKE_CHAR
    | LANDLOCK_ACCESS_FS_MAKE_DIR
    | LANDLOCK_ACCESS_FS_MAKE_REG
    | LANDLOCK_ACCESS_FS_MAKE_SOCK
    | LANDLOCK_ACCESS_FS_MAKE_FIFO
    | LANDLOCK_ACCESS_FS_MAKE_BLOCK
    | LANDLOCK_ACCESS_FS_MAKE_SYM
    | LANDLOCK_ACCESS_FS_REFER
    | LANDLOCK_ACCESS_FS_TRUNCATE;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

pub(crate) struct LandlockSandbox;

#[async_trait]
impl Sandbox for LandlockSandbox {
    async fn run_confined(
        &self,
        kind: WorkerKind,
        policy: &SandboxPolicy,
        action: ConfinedAction,
    ) -> Result<ToolOutput, ToolError> {
        let worker = process::resolve_worker_path(action.worker_path.as_deref())?;
        let request = build_request(kind, policy, &action);
        let network_enabled = match kind {
            WorkerKind::Http => true,
            WorkerKind::Shell => policy.shell_allow_network,
            WorkerKind::File => false,
        };

        let (program, args) =
            if policy.host_sandbox == HostSandbox::Delegated || action.skip_os_sandbox {
                (worker, Vec::new())
            } else if network_enabled {
                (worker, Vec::new())
            } else {
                command_without_network(worker, &action.tool)?
            };

        let response = process::run(LaunchSpec {
            program,
            args,
            request,
            timeout: action.timeout,
        })
        .await?;
        response.into_output(&action.tool)
    }
}

fn command_without_network(
    worker: PathBuf,
    tool: &str,
) -> Result<(PathBuf, Vec<OsString>), ToolError> {
    if let Some(bwrap) = find_in_path("bwrap") {
        return Ok((
            bwrap,
            vec![
                OsString::from("--unshare-net"),
                OsString::from("--die-with-parent"),
                OsString::from("--dev-bind"),
                OsString::from("/"),
                OsString::from("/"),
                OsString::from("--"),
                worker.into_os_string(),
            ],
        ));
    }
    if let Some(unshare) = find_in_path("unshare") {
        return Ok((
            unshare,
            vec![
                OsString::from("--net"),
                OsString::from("--"),
                worker.into_os_string(),
            ],
        ));
    }
    Err(ToolError::failed(
        tool,
        "network isolation is unavailable: install bubblewrap (bwrap) or util-linux unshare; refusing to run without network isolation",
    ))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

pub(crate) fn apply_worker_policy(request: &WorkerRequest) -> Result<(), String> {
    if request.host_sandbox == HostSandbox::Delegated || request.skip_os_sandbox {
        return Ok(());
    }
    apply_landlock(
        &request.read_paths,
        &request.write_paths,
        &request.cred_denylist,
    )
}

fn apply_landlock(
    read_paths: &[PathBuf],
    write_paths: &[PathBuf],
    denylist: &[PathBuf],
) -> Result<(), String> {
    let canonical_read: Vec<PathBuf> = read_paths
        .iter()
        .filter_map(|path| fs::canonicalize(path).ok())
        .collect();
    let canonical_deny: Vec<PathBuf> = denylist
        .iter()
        .map(|path| canonicalize_lenient(path))
        .collect();
    for deny in &canonical_deny {
        for read in &canonical_read {
            if deny.starts_with(read) {
                return Err(format!(
                    "credential path {} is under read path {}; Landlock cannot subtract it",
                    deny.display(),
                    read.display()
                ));
            }
        }
    }

    let abi = landlock_abi_version()?;
    if abi < 3 {
        return Err(format!(
            "Landlock ABI {abi} is too old; ABI 3 or newer is required"
        ));
    }
    let handled = READ_ACCESS | WRITE_ACCESS;
    let mut rules: BTreeMap<PathBuf, u64> = BTreeMap::new();
    for path in &canonical_read {
        *rules.entry(path.clone()).or_default() |= READ_ACCESS;
    }
    for path in write_paths {
        let path = fs::canonicalize(path)
            .map_err(|err| format!("cannot resolve write path {}: {err}", path.display()))?;
        *rules.entry(path).or_default() |= READ_ACCESS | WRITE_ACCESS;
    }
    for device in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
        if let Ok(path) = fs::canonicalize(device) {
            *rules.entry(path).or_default() |= READ_ACCESS | LANDLOCK_ACCESS_FS_WRITE_FILE;
        }
    }

    let attr = RulesetAttr {
        handled_access_fs: handled,
    };
    let ruleset_fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if ruleset_fd < 0 {
        return Err(format!(
            "landlock_create_ruleset failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let ruleset_fd = ruleset_fd as i32;

    for (path, access) in rules {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("path contains NUL: {}", path.display()))?;
        let parent_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if parent_fd < 0 {
            unsafe { libc::close(ruleset_fd) };
            return Err(format!(
                "cannot open path {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let rule = PathBeneathAttr {
            allowed_access: access & handled,
            parent_fd,
        };
        let result = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule,
                0u32,
            )
        };
        unsafe { libc::close(parent_fd) };
        if result < 0 {
            unsafe { libc::close(ruleset_fd) };
            return Err(format!(
                "landlock_add_rule failed for {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
    }

    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0 {
        unsafe { libc::close(ruleset_fd) };
        return Err(format!(
            "prctl(PR_SET_NO_NEW_PRIVS) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let result = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32) };
    unsafe { libc::close(ruleset_fd) };
    if result < 0 {
        return Err(format!(
            "landlock_restrict_self failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn landlock_abi_version() -> Result<i64, String> {
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if version < 0 {
        return Err(format!(
            "Landlock is unavailable: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(version)
}

#[allow(dead_code)]
fn _path_exists(path: &Path) -> bool {
    path.exists()
}
