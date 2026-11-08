//! Confined side-effect executor.
//!
//! The process is launched by mako-system-tools under the platform sandbox. It keeps
//! only stdin/stdout/stderr, reads one policy-bearing request, applies any
//! in-process file restriction, executes one built-in tool, and exits.

use std::io::{self, Read, Write};

use mako_system_tools::sandbox::execute_worker_request;
use mako_system_tools::sandbox::protocol::{
    WorkerRequest, WorkerResponse, WORKER_PROTOCOL_VERSION,
};

const MAX_REQUEST_BYTES: u64 = 32 * 1024 * 1024;

fn main() {
    close_inherited_fds();

    let response = match read_request() {
        Ok(request) => run_request(request),
        Err(message) => WorkerResponse::error(message),
    };
    let _ = write_response(response);
}

fn read_request() -> Result<WorkerRequest, String> {
    let mut raw = String::new();
    io::stdin()
        .lock()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|err| format!("failed to read worker request: {err}"))?;
    if raw.len() as u64 > MAX_REQUEST_BYTES {
        return Err("worker request exceeded size limit".into());
    }
    let line = raw
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "worker received an empty request".to_owned())?;
    let request: WorkerRequest =
        serde_json::from_str(line).map_err(|err| format!("invalid worker request JSON: {err}"))?;
    if request.protocol_version != WORKER_PROTOCOL_VERSION {
        return Err(format!(
            "worker protocol version mismatch: request {}, worker {}",
            request.protocol_version, WORKER_PROTOCOL_VERSION
        ));
    }
    if request.core_version != env!("CARGO_PKG_VERSION") {
        return Err(format!(
            "core version {} does not match worker version {}",
            request.core_version,
            env!("CARGO_PKG_VERSION")
        ));
    }
    Ok(request)
}

fn run_request(request: WorkerRequest) -> WorkerResponse {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return WorkerResponse::error(format!("failed to create runtime: {err}")),
    };
    match runtime.block_on(execute_worker_request(request)) {
        Ok(output) => WorkerResponse::success(output),
        Err(err) => WorkerResponse::error(err.to_string()),
    }
}

fn write_response(response: WorkerResponse) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &response)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

fn close_inherited_fds() {
    #[cfg(unix)]
    {
        let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        let max = if max > 0 { max as i32 } else { 1024 };
        for fd in 3..max.min(65_536) {
            unsafe {
                libc::close(fd);
            }
        }
    }
}
