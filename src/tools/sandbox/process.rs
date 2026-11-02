//! Worker discovery and process lifecycle shared by both platform backends.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::tools::ToolError;

use super::protocol::{WorkerRequest, WorkerResponse, WORKER_PATH_ENV, WORKER_PROTOCOL_VERSION};

pub(crate) struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub request: WorkerRequest,
    pub timeout: Duration,
}

pub(crate) fn resolve_worker_path(explicit: Option<&Path>) -> Result<PathBuf, ToolError> {
    if let Some(explicit) = explicit {
        return require_worker(explicit, "configured worker_path");
    }

    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(parent) = current_exe.parent() {
            let sibling = parent.join(worker_name());
            if sibling.is_file() {
                return require_worker(&sibling, "host executable directory");
            }
        }
    }

    if let Some(path) = std::env::var_os(WORKER_PATH_ENV) {
        return require_worker(Path::new(&path), WORKER_PATH_ENV);
    }

    Err(ToolError::worker_unavailable(
        "worker",
        format!(
            "mako-worker not found (set worker_path, place it next to the host executable, or set {WORKER_PATH_ENV})"
        ),
    ))
}

fn require_worker(path: &Path, source: &str) -> Result<PathBuf, ToolError> {
    if !path.is_file() {
        return Err(ToolError::worker_unavailable(
            "worker",
            format!(
                "worker from {source} does not exist or is not a file: {}",
                path.display()
            ),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|err| {
        ToolError::worker_unavailable(
            "worker",
            format!(
                "worker from {source} cannot be resolved ({}): {err}",
                path.display()
            ),
        )
    })?;
    if canonical.is_file() {
        Ok(canonical)
    } else {
        Err(ToolError::worker_unavailable(
            "worker",
            format!(
                "worker from {source} does not exist or is not a file: {}",
                path.display()
            ),
        ))
    }
}

fn worker_name() -> &'static str {
    if cfg!(windows) {
        "mako-worker.exe"
    } else {
        "mako-worker"
    }
}

pub(crate) async fn run(spec: LaunchSpec) -> Result<WorkerResponse, ToolError> {
    let LaunchSpec {
        program,
        args,
        request: worker_request,
        timeout,
    } = spec;
    let tool = worker_request.tool.clone();
    let mut command = Command::new(&program);
    command
        .args(&args)
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        )
        .env("HOME", &worker_request.workspace_root)
        .env("TMPDIR", &worker_request.workspace_root)
        .env("PWD", &worker_request.workspace_root)
        .env("LANG", std::env::var("LANG").unwrap_or_else(|_| "C".into()))
        .env(
            "LC_ALL",
            std::env::var("LC_ALL").unwrap_or_else(|_| "C".into()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Ok(term) = std::env::var("TERM") {
        command.env("TERM", term);
    }

    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt as _;
        command.as_std_mut().pre_exec(|| {
            // Put the worker in its own session/process group so that
            // timeout/cancel can kill the whole group (including shell
            // grandchildren) via kill(-pid, ...).
            //
            // setsid() fails with EPERM when the caller is already a process
            // group leader. That happens when the host (e.g. a test binary run
            // as a foreground process-group leader from an interactive shell)
            // shares its pgid with this freshly forked child. In that case fall
            // back to setpgid(0, 0), which creates a new process group without
            // the session-leader precondition. Only a genuine failure of both
            // is fatal.
            if libc::setsid() == -1 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EPERM) {
                    if libc::setpgid(0, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                } else {
                    return Err(err);
                }
            }
            Ok(())
        });
    }

    let mut child = command.spawn().map_err(|err| {
        ToolError::worker_unavailable(&tool, format!("failed to start mako-worker: {err}"))
    })?;
    let pid = child.id();
    let mut group_guard = ProcessGroupGuard::new(pid);
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| ToolError::worker_unavailable(&tool, "worker stdin is unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::worker_unavailable(&tool, "worker stdout is unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::worker_unavailable(&tool, "worker stderr is unavailable"))?;

    let request = serde_json::to_vec(&worker_request).map_err(|err| {
        ToolError::failed(&tool, format!("failed to encode worker request: {err}"))
    })?;
    let output_limit = worker_request
        .max_output_bytes
        .saturating_mul(2)
        .saturating_add(1024 * 1024);
    let stdout_task = tokio::spawn(read_limited(stdout, output_limit));
    let stderr_task = tokio::spawn(read_limited(stderr, 256 * 1024));

    let write_result = async {
        stdin.write_all(&request).await?;
        stdin.write_all(b"\n").await?;
        stdin.shutdown().await
    }
    .await;
    drop(stdin);
    if let Err(err) = write_result {
        group_guard.kill();
        let _ = child.wait().await;
        return Err(ToolError::worker_unavailable(
            &tool,
            format!("failed to send worker request: {err}"),
        ));
    }

    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            group_guard.kill();
            return Err(ToolError::worker_unavailable(
                &tool,
                format!("failed to wait for worker: {err}"),
            ));
        }
        Err(_) => {
            group_guard.kill();
            let _ = child.wait().await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(ToolError::Timeout { tool });
        }
    };

    group_guard.disarm();
    let stdout = stdout_task
        .await
        .map_err(|err| {
            ToolError::worker_unavailable(&tool, format!("worker stdout task failed: {err}"))
        })?
        .map_err(|err| {
            ToolError::worker_unavailable(&tool, format!("failed to read worker stdout: {err}"))
        })?;
    let stderr = stderr_task
        .await
        .map_err(|err| {
            ToolError::worker_unavailable(&tool, format!("worker stderr task failed: {err}"))
        })?
        .map_err(|err| {
            ToolError::worker_unavailable(&tool, format!("failed to read worker stderr: {err}"))
        })?;

    let line = stdout
        .split(|byte| *byte == b'\n')
        .find(|line| !line.iter().all(u8::is_ascii_whitespace))
        .ok_or_else(|| {
            ToolError::worker_unavailable(
                &tool,
                format!(
                    "worker exited without a response (status {status}): {}",
                    String::from_utf8_lossy(&stderr).trim()
                ),
            )
        })?;
    let response: WorkerResponse = serde_json::from_slice(line).map_err(|err| {
        ToolError::worker_unavailable(
            &tool,
            format!(
                "invalid worker response: {err}; stderr: {}",
                String::from_utf8_lossy(&stderr).trim()
            ),
        )
    })?;
    if response.protocol_version != WORKER_PROTOCOL_VERSION {
        return Err(ToolError::worker_unavailable(
            &tool,
            format!(
                "worker protocol version {} does not match core version {}",
                response.protocol_version, WORKER_PROTOCOL_VERSION
            ),
        ));
    }
    if !status.success() {
        return Err(ToolError::worker_unavailable(
            &tool,
            format!(
                "worker exited with {status}: {}",
                String::from_utf8_lossy(&stderr).trim()
            ),
        ));
    }
    Ok(response)
}

async fn read_limited<R>(reader: R, limit: usize) -> io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("worker output exceeded {limit} bytes"),
        ));
    }
    Ok(bytes)
}

fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // The child is a session leader (setsid); a negative pid targets the
        // whole process group, including grandchildren.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }

    fn kill(&mut self) {
        kill_group(self.pid);
        self.pid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}
