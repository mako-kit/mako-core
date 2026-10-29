use std::env;
use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use ipnet::IpNet;
use serde::Deserialize;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc::error::TryRecvError;

use crate::{
    default_registry, ApprovalMode, Decision, Engine, EngineConfig, HostSandbox, ModelClient,
    OpenAiClient, RunStatus, ToolRegistry,
};

use super::errors::*;
use super::handles::{MakoEngine, MakoRun};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_MODEL: &str = "gpt-4o-mini";

#[derive(Debug, Deserialize)]
struct CabiConfig {
    taskdir: String,
    #[serde(default)]
    workspace_root: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    max_turns: Option<u32>,
    #[serde(default)]
    model_timeout_ms: Option<u64>,
    #[serde(default)]
    tool_timeout_ms: Option<u64>,
    #[serde(default)]
    max_output_bytes: Option<usize>,
    #[serde(default)]
    decision_timeout_ms: Option<u64>,
    #[serde(default = "default_base_url")]
    base_url: String,
    #[serde(default = "default_model")]
    model: String,
    #[serde(default)]
    image_support: bool,
    #[serde(default)]
    approval_mode: Option<String>,
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    read_paths: Option<Vec<String>>,
    #[serde(default)]
    write_paths: Option<Vec<String>>,
    #[serde(default)]
    cred_denylist: Option<Vec<String>>,
    #[serde(default)]
    shell_allow_network: Option<bool>,
    #[serde(default)]
    http_allow_ips: Option<Vec<String>>,
    #[serde(default)]
    escape_hatch_tools: Option<Vec<String>>,
    #[serde(default)]
    worker_path: Option<String>,
    #[serde(default)]
    host_sandbox: Option<String>,
}

fn default_base_url() -> String {
    DEFAULT_BASE_URL.to_owned()
}

fn default_model() -> String {
    DEFAULT_MODEL.to_owned()
}

fn parse_config(raw: &str) -> CabiResult<CabiConfig> {
    let config: CabiConfig = serde_json::from_str(raw)
        .map_err(|err| CabiError::invalid(format!("invalid config JSON: {err}")))?;
    if config.taskdir.trim().is_empty() {
        return Err(CabiError::invalid("config.taskdir must not be empty"));
    }
    if config.base_url.trim().is_empty() {
        return Err(CabiError::invalid("config.base_url must not be empty"));
    }
    if config.model.trim().is_empty() {
        return Err(CabiError::invalid("config.model must not be empty"));
    }
    if config
        .workspace_root
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(CabiError::invalid(
            "config.workspace_root must not be empty when present",
        ));
    }
    Ok(config)
}

fn build_runtime() -> CabiResult<Arc<Runtime>> {
    Builder::new_multi_thread()
        .enable_all()
        .build()
        .map(Arc::new)
        .map_err(|err| CabiError::internal(format!("failed to create tokio runtime: {err}")))
}

fn build_parts(
    config: &CabiConfig,
) -> CabiResult<(EngineConfig, Arc<dyn ModelClient>, ToolRegistry)> {
    let mut engine_config = EngineConfig::new(PathBuf::from(&config.taskdir));
    if let Some(workspace_root) = &config.workspace_root {
        engine_config = engine_config.with_workspace_root(workspace_root);
    }
    let mut profile = engine_config.profile.clone();
    if let Some(mode) = &config.approval_mode {
        profile.approval_mode = mode.parse::<ApprovalMode>().map_err(CabiError::invalid)?;
    }
    if let Some(value) = &config.allowed_tools {
        profile.allowed_tools = checked_strings("allowed_tools", value)?;
    }
    if let Some(value) = &config.read_paths {
        profile.read_paths = checked_paths("read_paths", value)?;
    }
    if let Some(value) = &config.write_paths {
        profile.write_paths = checked_paths("write_paths", value)?;
    }
    if let Some(value) = &config.cred_denylist {
        profile.cred_denylist = checked_paths("cred_denylist", value)?;
    }
    if let Some(value) = config.shell_allow_network {
        profile.shell_allow_network = value;
    }
    if let Some(value) = &config.http_allow_ips {
        profile.http_allow_ips = value
            .iter()
            .map(|value| {
                value.parse::<IpNet>().map_err(|err| {
                    CabiError::invalid(format!("invalid http_allow_ips entry `{value}`: {err}"))
                })
            })
            .collect::<CabiResult<Vec<_>>>()?;
    }
    if let Some(value) = &config.escape_hatch_tools {
        profile.escape_hatch_tools = checked_strings("escape_hatch_tools", value)?;
    }
    if let Some(value) = &config.host_sandbox {
        profile.host_sandbox = value.parse::<HostSandbox>().map_err(CabiError::invalid)?;
    }
    engine_config.profile = profile;
    if let Some(value) = &config.worker_path {
        if value.trim().is_empty() {
            return Err(CabiError::invalid(
                "config.worker_path must not be empty when present",
            ));
        }
        engine_config.worker_path = Some(PathBuf::from(value));
    }
    if let Some(system_prompt) = &config.system_prompt {
        engine_config.system_prompt = system_prompt.clone();
    }
    if let Some(max_turns) = config.max_turns {
        engine_config.max_turns = max_turns;
    }
    if let Some(timeout_ms) = config.model_timeout_ms {
        if timeout_ms == 0 {
            return Err(CabiError::invalid("config.model_timeout_ms must be > 0"));
        }
        engine_config.model_timeout = Duration::from_millis(timeout_ms);
    }
    if let Some(timeout_ms) = config.tool_timeout_ms {
        if timeout_ms == 0 {
            return Err(CabiError::invalid("config.tool_timeout_ms must be > 0"));
        }
        engine_config.tool_timeout = Duration::from_millis(timeout_ms);
    }
    if let Some(max_output_bytes) = config.max_output_bytes {
        engine_config.max_output_bytes = max_output_bytes;
    }
    if let Some(timeout_ms) = config.decision_timeout_ms {
        if timeout_ms == 0 {
            return Err(CabiError::invalid("config.decision_timeout_ms must be > 0"));
        }
        engine_config.decision_timeout = Duration::from_millis(timeout_ms);
    }

    let api_key = env::var("MAKO_API_KEY")
        .map_err(|_| CabiError::invalid("missing MAKO_API_KEY in environment"))?;
    if api_key.trim().is_empty() {
        return Err(CabiError::invalid("MAKO_API_KEY must not be empty"));
    }

    let client = OpenAiClient::new(config.base_url.clone(), api_key, config.model.clone())
        .with_image_support(config.image_support)
        .with_timeout(engine_config.model_timeout);
    let model: Arc<dyn ModelClient> = Arc::new(client);
    let tools = default_registry(&engine_config.tool_config())
        .map_err(|err| CabiError::internal(format!("failed to build tool registry: {err}")))?;
    Ok((engine_config, model, tools))
}

fn checked_paths(field: &str, values: &[String]) -> CabiResult<Vec<PathBuf>> {
    values
        .iter()
        .map(|value| {
            if value.trim().is_empty() {
                Err(CabiError::invalid(format!(
                    "{field} entries must not be empty"
                )))
            } else {
                Ok(PathBuf::from(value))
            }
        })
        .collect()
}

fn checked_strings(field: &str, values: &[String]) -> CabiResult<Vec<String>> {
    values
        .iter()
        .map(|value| {
            if value.trim().is_empty() {
                Err(CabiError::invalid(format!(
                    "{field} entries must not be empty"
                )))
            } else {
                Ok(value.clone())
            }
        })
        .collect()
}

fn init_out_engine(out: *mut *mut MakoEngine) -> CabiResult<()> {
    if out.is_null() {
        return Err(CabiError::invalid("out_engine must not be null"));
    }
    // SAFETY: the caller promises `out` is writable.
    unsafe { *out = ptr::null_mut() };
    Ok(())
}

fn init_out_run(out: *mut *mut MakoRun) -> CabiResult<()> {
    if out.is_null() {
        return Err(CabiError::invalid("out_run must not be null"));
    }
    // SAFETY: the caller promises `out` is writable.
    unsafe { *out = ptr::null_mut() };
    Ok(())
}

fn create_engine(config_json: &str, out_engine: *mut *mut MakoEngine) -> CabiResult<()> {
    let config = parse_config(config_json)?;
    let rt = build_runtime()?;
    let (engine_config, model, tools) = build_parts(&config)?;
    let engine = Engine::new(engine_config, model, tools).map_err(CabiError::from_engine)?;
    let handle = Box::new(MakoEngine { engine, rt });
    // SAFETY: `out_engine` was checked and initialized above.
    unsafe { *out_engine = Box::into_raw(handle) };
    Ok(())
}

fn load_engine(
    config_json: &str,
    envelope_json: &str,
    out_engine: *mut *mut MakoEngine,
) -> CabiResult<()> {
    let config = parse_config(config_json)?;
    let rt = build_runtime()?;
    let (engine_config, model, tools) = build_parts(&config)?;
    let engine = Engine::load_json(engine_config, model, tools, envelope_json)
        .map_err(CabiError::from_engine)?;
    let handle = Box::new(MakoEngine { engine, rt });
    // SAFETY: `out_engine` was checked and initialized above.
    unsafe { *out_engine = Box::into_raw(handle) };
    Ok(())
}

fn store_run(
    rt: Arc<Runtime>,
    handle: crate::RunHandle,
    events: crate::EventStream,
    out_run: *mut *mut MakoRun,
) -> CabiResult<()> {
    let run = Box::new(MakoRun {
        handle,
        events,
        pending: None,
        rt,
    });
    // SAFETY: `out_run` was checked and initialized by the caller.
    unsafe { *out_run = Box::into_raw(run) };
    Ok(())
}

fn submit_run(engine: *mut MakoEngine, goal: &str, out_run: *mut *mut MakoRun) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let rt = engine.rt.clone();
    let (handle, events) = rt
        .block_on(engine.engine.submit(goal.to_owned()))
        .map_err(CabiError::from_engine)?;
    store_run(rt, handle, events, out_run)
}

fn continue_run(engine: *mut MakoEngine, goal: &str, out_run: *mut *mut MakoRun) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let rt = engine.rt.clone();
    let (handle, events) = rt
        .block_on(engine.engine.continue_task(goal.to_owned()))
        .map_err(CabiError::from_engine)?;
    store_run(rt, handle, events, out_run)
}

fn resume_run(engine: *mut MakoEngine, out_run: *mut *mut MakoRun) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let rt = engine.rt.clone();
    let (handle, events) = rt
        .block_on(engine.engine.resume())
        .map_err(CabiError::from_engine)?;
    store_run(rt, handle, events, out_run)
}

fn status_code(status: RunStatus) -> i32 {
    match status {
        RunStatus::Idle => MAKO_STATUS_IDLE,
        RunStatus::Running => MAKO_STATUS_RUNNING,
        RunStatus::Done => MAKO_STATUS_DONE,
        RunStatus::Cancelled => MAKO_STATUS_CANCELLED,
        RunStatus::Failed => MAKO_STATUS_FAILED,
        RunStatus::BudgetExceeded => MAKO_STATUS_BUDGET_EXCEEDED,
        RunStatus::Interrupted => MAKO_STATUS_INTERRUPTED,
    }
}

fn task_status(engine: *mut MakoEngine) -> CabiResult<i32> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let view = engine.engine.task_view().map_err(CabiError::from_engine)?;
    Ok(status_code(view.status))
}

fn poll_event(
    run: *mut MakoRun,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CabiResult<i32> {
    if run.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "run is null"));
    }
    if out_len.is_null() {
        return Err(CabiError::invalid("out_len must not be null"));
    }
    if out_cap > 0 && out_buf.is_null() {
        return Err(CabiError::invalid(
            "out_buf must not be null when out_cap > 0",
        ));
    }
    // SAFETY: the caller promises the run pointer is valid and thread-affine.
    let run = unsafe { &mut *run };

    if let Some(bytes) = run.pending.take() {
        let code = write_bytes(
            &bytes,
            out_buf,
            out_cap,
            out_len,
            MAKO_POLL_BUFFER_TOO_SMALL,
        );
        if code == MAKO_POLL_BUFFER_TOO_SMALL {
            run.pending = Some(bytes);
        } else if code == MAKO_ERR_INVALID_ARG {
            run.pending = Some(bytes);
            return Err(CabiError::invalid("invalid event output buffer"));
        } else if code == MAKO_OK {
            return Ok(MAKO_POLL_OK);
        }
        return Ok(code);
    }

    match run.events.try_recv() {
        Ok(envelope) => {
            let bytes = serde_json::to_vec(&envelope)
                .map_err(|err| CabiError::internal(format!("failed to serialize event: {err}")))?;
            let code = write_bytes(
                &bytes,
                out_buf,
                out_cap,
                out_len,
                MAKO_POLL_BUFFER_TOO_SMALL,
            );
            if code == MAKO_POLL_BUFFER_TOO_SMALL {
                run.pending = Some(bytes);
            } else if code == MAKO_ERR_INVALID_ARG {
                run.pending = Some(bytes);
                return Err(CabiError::invalid("invalid event output buffer"));
            } else if code == MAKO_OK {
                return Ok(MAKO_POLL_OK);
            }
            Ok(code)
        }
        Err(TryRecvError::Empty) => {
            // SAFETY: `out_len` was checked at entry and is caller-provided.
            unsafe { *out_len = 0 };
            Ok(MAKO_POLL_EMPTY)
        }
        Err(TryRecvError::Disconnected) => {
            // SAFETY: `out_len` was checked at entry and is caller-provided.
            unsafe { *out_len = 0 };
            Ok(MAKO_POLL_CLOSED)
        }
    }
}

fn decide_run(run: *mut MakoRun, call_id: &str, decision_code: i32) -> CabiResult<()> {
    if run.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "run is null"));
    }
    let decision = match decision_code {
        0 => Decision::Reject,
        1 => Decision::Approve,
        _ => {
            return Err(CabiError::invalid(
                "decision_code must be 0 (reject) or 1 (approve)",
            ))
        }
    };
    // SAFETY: the caller promises the run pointer is valid and thread-affine.
    let run = unsafe { &*run };
    let rt = run.rt.clone();
    rt.block_on(run.handle.decide(call_id, decision))
        .map_err(CabiError::from_engine)
}

fn cancel_run(run: *mut MakoRun) -> CabiResult<()> {
    if run.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "run is null"));
    }
    // SAFETY: the caller promises the run pointer is valid and thread-affine.
    let run = unsafe { &*run };
    let rt = run.rt.clone();
    rt.block_on(run.handle.cancel())
        .map_err(CabiError::from_engine)
}

fn export_engine(
    engine: *mut MakoEngine,
    upto_seq: u64,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    if out_len.is_null() {
        return Err(CabiError::invalid("out_len must not be null"));
    }
    if out_cap > 0 && out_buf.is_null() {
        return Err(CabiError::invalid(
            "out_buf must not be null when out_cap > 0",
        ));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let rt = engine.rt.clone();
    let upto_seq = if upto_seq == u64::MAX {
        None
    } else {
        Some(upto_seq)
    };
    let envelope = rt
        .block_on(engine.engine.export(upto_seq))
        .map_err(CabiError::from_engine)?;
    let json = envelope
        .to_json()
        .map_err(|err| CabiError::internal(format!("failed to serialize envelope: {err}")))?;
    let code = write_bytes(
        json.as_bytes(),
        out_buf,
        out_cap,
        out_len,
        MAKO_ERR_BUFFER_TOO_SMALL,
    );
    if code == MAKO_OK {
        Ok(())
    } else if code == MAKO_ERR_BUFFER_TOO_SMALL {
        Err(CabiError::new(code, "output buffer too small"))
    } else {
        Err(CabiError::invalid("invalid output buffer"))
    }
}

fn last_error_call(out_buf: *mut u8, out_cap: usize, out_len: *mut usize) -> i32 {
    if out_len.is_null() {
        return MAKO_ERR_INVALID_ARG;
    }
    if out_cap > 0 && out_buf.is_null() {
        return MAKO_ERR_INVALID_ARG;
    }
    let message = last_error().unwrap_or_default();
    write_bytes(
        message.as_bytes(),
        out_buf,
        out_cap,
        out_len,
        MAKO_ERR_BUFFER_TOO_SMALL,
    )
}

fn result_to_code(result: CabiResult<()>) -> i32 {
    match result {
        Ok(()) => MAKO_OK,
        Err(err) => err.report(),
    }
}

fn result_with_code(result: CabiResult<i32>) -> i32 {
    match result {
        Ok(code) => code,
        Err(err) => err.report(),
    }
}

#[no_mangle]
pub extern "C" fn mako_engine_create(
    config_ptr: *const u8,
    config_len: usize,
    out_engine: *mut *mut MakoEngine,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_engine(out_engine).and_then(|()| {
            read_utf8(config_ptr, config_len).and_then(|config| create_engine(&config, out_engine))
        }))
    })
}

#[no_mangle]
pub extern "C" fn mako_load(
    config_ptr: *const u8,
    config_len: usize,
    envelope_ptr: *const u8,
    envelope_len: usize,
    out_engine: *mut *mut MakoEngine,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_engine(out_engine).and_then(|()| {
            read_utf8(config_ptr, config_len).and_then(|config| {
                read_utf8(envelope_ptr, envelope_len)
                    .and_then(|envelope| load_engine(&config, &envelope, out_engine))
            })
        }))
    })
}

#[no_mangle]
pub extern "C" fn mako_engine_destroy(engine: *mut MakoEngine) {
    ffi_guard_void(|| {
        if !engine.is_null() {
            // SAFETY: ownership contract says this pointer came from
            // `mako_engine_create`/`mako_load` and was not destroyed yet.
            unsafe { drop(Box::from_raw(engine)) };
        }
    });
}

#[no_mangle]
pub extern "C" fn mako_run_destroy(run: *mut MakoRun) {
    ffi_guard_void(|| {
        if !run.is_null() {
            // SAFETY: ownership contract says this pointer came from a start
            // function and was not destroyed yet.
            let mut run = unsafe { Box::from_raw(run) };
            run.events.close();
            drop(run);
        }
    });
}

#[no_mangle]
pub extern "C" fn mako_submit(
    engine: *mut MakoEngine,
    goal_ptr: *const u8,
    goal_len: usize,
    out_run: *mut *mut MakoRun,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_run(out_run).and_then(|()| {
            read_utf8(goal_ptr, goal_len).and_then(|goal| submit_run(engine, &goal, out_run))
        }))
    })
}

#[no_mangle]
pub extern "C" fn mako_continue_task(
    engine: *mut MakoEngine,
    goal_ptr: *const u8,
    goal_len: usize,
    out_run: *mut *mut MakoRun,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_run(out_run).and_then(|()| {
            read_utf8(goal_ptr, goal_len).and_then(|goal| continue_run(engine, &goal, out_run))
        }))
    })
}

#[no_mangle]
pub extern "C" fn mako_resume(engine: *mut MakoEngine, out_run: *mut *mut MakoRun) -> i32 {
    ffi_guard(|| result_to_code(init_out_run(out_run).and_then(|()| resume_run(engine, out_run))))
}

#[no_mangle]
pub extern "C" fn mako_task_status(engine: *mut MakoEngine) -> i32 {
    ffi_guard(|| result_with_code(task_status(engine)))
}

#[no_mangle]
pub extern "C" fn mako_poll_event(
    run: *mut MakoRun,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    ffi_guard(|| result_with_code(poll_event(run, out_buf, out_cap, out_len)))
}

#[no_mangle]
pub extern "C" fn mako_decide(
    run: *mut MakoRun,
    call_id_ptr: *const u8,
    call_id_len: usize,
    decision_code: i32,
) -> i32 {
    ffi_guard(|| {
        result_to_code(
            read_utf8(call_id_ptr, call_id_len)
                .and_then(|call_id| decide_run(run, &call_id, decision_code)),
        )
    })
}

#[no_mangle]
pub extern "C" fn mako_cancel(run: *mut MakoRun) -> i32 {
    ffi_guard(|| result_to_code(cancel_run(run)))
}

#[no_mangle]
pub extern "C" fn mako_export(
    engine: *mut MakoEngine,
    upto_seq: u64,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    ffi_guard(|| result_to_code(export_engine(engine, upto_seq, out_buf, out_cap, out_len)))
}

#[no_mangle]
pub extern "C" fn mako_last_error(out_buf: *mut u8, out_cap: usize, out_len: *mut usize) -> i32 {
    ffi_guard(|| last_error_call(out_buf, out_cap, out_len))
}
