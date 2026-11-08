//! macOS Seatbelt backend.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::HostSandbox;
use mako_core::{ToolError, ToolOutput};

use crate::sandbox::process::{self, LaunchSpec};
use crate::sandbox::{
    build_request, ConfinedAction, Sandbox, SandboxPolicy, WorkerKind, WorkerRequest,
};

unsafe extern "C" {
    fn sandbox_init_with_parameters(
        profile: *const libc::c_char,
        flags: u64,
        parameters: *const *const libc::c_char,
        errorbuf: *mut *mut libc::c_char,
    ) -> libc::c_int;
    fn sandbox_free_error(errorbuf: *mut libc::c_char);
}

pub(crate) struct SeatbeltSandbox;

#[async_trait]
impl Sandbox for SeatbeltSandbox {
    async fn run_confined(
        &self,
        kind: WorkerKind,
        policy: &SandboxPolicy,
        action: ConfinedAction,
    ) -> Result<ToolOutput, ToolError> {
        let worker = process::resolve_worker_path(action.worker_path.as_deref())?;
        let mut request = build_request(kind, policy, &action);
        if policy.host_sandbox != HostSandbox::Delegated {
            let network = match kind {
                WorkerKind::File => false,
                WorkerKind::Http => true,
                WorkerKind::Shell => policy.shell_allow_network,
            };
            let profile = seatbelt_profile(kind, policy, &request.write_paths, network, &worker);
            request.seatbelt_profile = Some(profile);
        }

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

pub(crate) fn apply_worker_policy(request: &WorkerRequest) -> Result<(), String> {
    if request.host_sandbox == HostSandbox::Delegated || request.skip_os_sandbox {
        return Ok(());
    }
    let profile = request.seatbelt_profile.as_deref().ok_or_else(|| {
        "worker was asked to apply Seatbelt but no profile was provided".to_owned()
    })?;
    let profile =
        CString::new(profile).map_err(|_| "generated Seatbelt profile contains NUL".to_owned())?;
    apply_sandbox_init(&profile).map_err(|err| err.to_string())
}

fn apply_sandbox_init(profile: &CString) -> std::io::Result<()> {
    let mut error: *mut libc::c_char = std::ptr::null_mut();
    // This is the same private-but-stable path Chrome uses: flags == 0 with a
    // raw profile string. The public sandbox_init() header only accepts
    // SANDBOX_NAMED and is not suitable for generated profiles.
    // A NULL-terminated parameter array with no entries is the documented
    // shape for "no parameters" in the private Chrome API.
    let parameters: [*const libc::c_char; 1] = [std::ptr::null()];
    let result = unsafe {
        sandbox_init_with_parameters(profile.as_ptr(), 0, parameters.as_ptr(), &mut error)
    };
    if result == 0 {
        return Ok(());
    }

    let message = if error.is_null() {
        std::io::Error::last_os_error().to_string()
    } else {
        let message = unsafe { std::ffi::CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        unsafe { sandbox_free_error(error) };
        message
    };
    // This runs in the worker itself, so the detailed errorbuf survives and
    // reaches the core as a normal ToolError. Failure is fail closed.
    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!("sandbox_init failed: {message}"),
    ))
}

fn seatbelt_profile(
    kind: WorkerKind,
    policy: &SandboxPolicy,
    write_paths: &[PathBuf],
    network: bool,
    worker: &Path,
) -> String {
    // Use SBPL version 1, matching Chrome's and OpenAI Codex's Seatbelt
    // policies. Version 1 is the format those production sandboxes target; its
    // path-resolution and dylib-loading semantics are what a `(deny default)`
    // profile is expected to work against. A `(version 3)` profile tightens
    // those semantics in two ways that broke this sandbox: realpath(3)/
    // canonicalize on the workspace root was silently denied (EPERM, no log),
    // and `/bin/sh` segfaulted during dyld loading of system libraries. Both
    // disappear under version 1 with the same filesystem rules, while the
    // isolation boundary (deny default + explicit read/write subpaths) is
    // unchanged — a workspace-external write is still denied.
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-info*)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow file-read-metadata)\n\
         (allow file-map-executable)\n\
         (allow file-test-existence)\n",
    );
    if kind == WorkerKind::Shell {
        profile.push_str("(allow process-exec*)\n(allow process-fork)\n(allow signal)\n");
    } else {
        // The worker is always exec'd exactly once, but file and HTTP workers
        // never launch another program. Keep executable authority to that one
        // literal instead of granting process-exec* to every kind.
        profile.push_str(&format!(
            "(allow process-exec (literal {}))\n",
            quote(&real_path(worker))
        ));
    }

    // System-call and fcntl axes are left open rather than enumerated. This
    // matches the approach taken by Chrome's and OpenAI Codex's Seatbelt
    // policies, which do not filter the `syscall-unix` / `system-fcntl` axes
    // and instead rely on the file and network axes to enforce the sandbox
    // boundary. Under a `(version 3)` profile with `(deny default)`, an
    // enumerated `syscall-unix` whitelist silently denies (as EPERM, with no
    // Sandbox log entry) the syscalls libc uses for path resolution such as
    // the ones behind realpath(3)/canonicalize. Since the security boundary
    // here is the filesystem policy (deny default + explicit read/write
    // subpaths) and not the syscall surface, filtering these axes added
    // fragility without adding isolation. `mach-lookup` is likewise open; the
    // worker cannot reach files or the network outside its grants regardless.
    profile.push_str(
        "(allow syscall-unix)\n\
         (allow system-fcntl)\n\
         (with-filter (mac-policy-name \"Sandbox\")\n\
           (allow system-mac-syscall (mac-syscall-number 2)))\n\
         (allow file-read* file-test-existence (literal \"/\"))\n\
         (allow file-read* file-test-existence file-map-executable\n\
           (subpath \"/System/Volumes/Preboot/Cryptexes/App/System\")\n\
           (subpath \"/System/Volumes/Preboot/Cryptexes/Incoming/OS\")\n\
           (subpath \"/System/Volumes/Preboot/Cryptexes/OS\")\n\
           (subpath \"/System/Cryptexes/App\")\n\
           (subpath \"/System/Cryptexes/OS\"))\n\
         (allow file-read* file-test-existence\n\
           (subpath \"/System/Volumes/Preboot\")\n\
           (subpath \"/System/Cryptexes\"))\n",
    );

    // All paths below are resolved to their real path (real_path) so Seatbelt's
    // kernel-side matching, which uses resolved paths, agrees with our rules.
    for path in &policy.read_paths {
        profile.push_str(&format!(
            "(allow file-read* (subpath {}))\n",
            quote(&real_path(path))
        ));
    }
    // The worker itself is normally outside the workspace (for example under
    // target/debug or inside an app bundle). Executing it still requires read
    // access to that exact binary; this does not widen the tool's file policy.
    let worker_real = real_path(worker);
    profile.push_str(&format!(
        "(allow file-read* (literal {}))\n",
        quote(&worker_real)
    ));
    if kind == WorkerKind::Shell {
        profile.push_str(&format!(
            "(allow process-exec (literal {}))\n",
            quote(&worker_real)
        ));
    }
    for path in write_paths {
        profile.push_str(&format!(
            "(allow file-write* (subpath {}))\n",
            quote(&real_path(path))
        ));
    }
    profile.push_str("(allow file-write* (literal \"/dev/null\"))\n");

    // Deny rules come after allow rules. Credential paths therefore win even
    // when a broad read path contains them.
    for path in &policy.cred_denylist {
        profile.push_str(&format!(
            "(deny file-read* (subpath {}))\n",
            quote(&real_path(path))
        ));
    }
    if network {
        profile.push_str("(allow network*)\n");
    }
    profile
}

/// Seatbelt matches paths by their fully-resolved real path. On macOS the
/// workspace often lives under symlinked roots like `/var` -> `/private/var`
/// or `/tmp` -> `/private/tmp`; a profile rule written with the unresolved
/// path never matches, so an allowed workspace write is denied. Resolve
/// symlinks before emitting the rule. If the path cannot be canonicalized yet
/// (e.g. it does not exist), fall back to the original rather than dropping
/// the rule — a too-narrow allow is safer than silently omitting it.
fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut escaped = String::with_capacity(text.len() + 2);
    escaped.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipnet::IpNet;

    fn policy() -> SandboxPolicy {
        SandboxPolicy {
            read_paths: vec![PathBuf::from("/tmp/workspace")],
            cred_denylist: vec![PathBuf::from("/tmp/workspace/.ssh")],
            write_paths: vec![PathBuf::from("/tmp/workspace")],
            shell_allow_network: false,
            http_allow_ips: Vec::<IpNet>::new(),
            host_sandbox: HostSandbox::None,
        }
    }

    #[test]
    fn file_worker_profile_denies_network_and_orders_credential_denies_last() {
        let profile = policy();
        let rendered = seatbelt_profile(
            WorkerKind::File,
            &profile,
            &profile.write_paths,
            false,
            Path::new("/tmp/mako-worker"),
        );
        assert!(!rendered.contains("(allow network*)"));
        assert!(!rendered.contains("(allow process-exec*)"));
        // The syscall axis is left open (version 1, matching Chrome/Codex)
        // rather than enumerated; an enumerated whitelist under version 3
        // silently denied libc path resolution. See seatbelt_profile comments.
        assert!(rendered.starts_with("(version 1)\n"));
        assert!(rendered.contains("(allow syscall-unix)"));
        assert!(rendered.contains("(literal \"/\")"));
        assert!(rendered.contains("(allow file-read* (literal \"/tmp/mako-worker\"))"));
        assert!(rendered.contains("(allow process-exec (literal \"/tmp/mako-worker\"))"));
        let allow = rendered
            .find("(allow file-read* (subpath \"/tmp/workspace\"))")
            .unwrap();
        let deny = rendered
            .find("(deny file-read* (subpath \"/tmp/workspace/.ssh\"))")
            .unwrap();
        assert!(deny > allow);
    }

    #[test]
    fn networked_worker_profile_allows_network() {
        let profile = policy();
        let rendered = seatbelt_profile(
            WorkerKind::Http,
            &profile,
            &profile.write_paths,
            true,
            Path::new("/tmp/mako-worker"),
        );
        assert!(rendered.contains("(allow network*)"));
        assert!(!rendered.contains("(allow process-exec*)"));
    }

    #[test]
    fn shell_worker_profile_can_launch_its_command() {
        let profile = policy();
        let rendered = seatbelt_profile(
            WorkerKind::Shell,
            &profile,
            &profile.write_paths,
            false,
            Path::new("/tmp/mako-worker"),
        );
        assert!(rendered.contains("(allow process-exec*)"));
        assert!(rendered.contains("(allow process-fork)"));
        assert!(rendered.contains("(allow signal)"));
    }
}
