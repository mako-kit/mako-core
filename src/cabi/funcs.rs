use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc::error::TryRecvError;

use crate::taskmemo::TaskInput;
use crate::{
    assemble_with, ApprovalMode, AssembledCapabilities, CapabilitySpec, Decision, Engine,
    EngineConfig, HostToolPoll, McpConnector, McpServerSpec, ModelClient, ModelContextProfile,
    OpenAiClient, ReasoningEffortSupport, RunOptions, RunStatus, SimpleToolPolicy, StdioConnector,
    ToolEffect, ToolPolicy, ToolRegistry, UsageReporting,
};

use super::errors::*;
use super::handles::{MakoEngine, MakoRun};
use super::images::decode_images;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_MODEL: &str = "gpt-4o-mini";

#[derive(Debug, Deserialize)]
pub(super) struct CabiConfig {
    #[serde(default)]
    routing: Option<crate::ModelRouting>,
    taskdir: String,
    #[serde(default)]
    workspace_root: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    system_prompt_append: Option<Vec<String>>,
    #[serde(default)]
    disable_system_prompt: Option<bool>,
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
    reasoning_effort_support: Option<String>,
    #[serde(default)]
    usage_reporting: Option<String>,
    #[serde(default)]
    context_profile: Option<ModelContextProfile>,
    #[serde(default)]
    model_context_profiles: HashMap<String, ModelContextProfile>,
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
    #[serde(default)]
    mcp_servers: Vec<CabiMcpServer>,
    #[serde(default)]
    skill_dir: Option<String>,
    #[serde(default = "default_true")]
    builtin_tools: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CabiMcpServer {
    name: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    /// Environment variable names only. Values are read from the host
    /// environment, so secrets never appear in config JSON.
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    effect: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn default_base_url() -> String {
    DEFAULT_BASE_URL.to_owned()
}

fn default_model() -> String {
    DEFAULT_MODEL.to_owned()
}

fn default_true() -> bool {
    true
}

pub(super) fn parse_config(raw: &str) -> CabiResult<CabiConfig> {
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
    crate::model::validate_model_name(&config.model)
        .map_err(|err| CabiError::invalid(err.to_string()))?;
    if let Some(routing) = &config.routing {
        routing
            .validate()
            .map_err(|err| CabiError::invalid(err.to_string()))?;
    }
    let default_profile = config.context_profile.clone().unwrap_or_default();
    default_profile
        .validate()
        .map_err(|err| CabiError::invalid(format!("config.context_profile: {err}")))?;
    for (model, profile) in &config.model_context_profiles {
        if model.trim().is_empty() {
            return Err(CabiError::invalid(
                "config.model_context_profiles keys must not be empty",
            ));
        }
        profile.validate().map_err(|err| {
            CabiError::invalid(format!("config.model_context_profiles[{model:?}]: {err}"))
        })?;
    }
    reject_legacy_system_config(&config)?;
    if config.builtin_tools {
        return Err(CabiError::invalid(
            "config.builtin_tools=true is no longer supported by pure mako-core; set builtin_tools=false and register host tools, or use the Rust mako-system-tools adapter",
        ));
    }
    if config
        .skill_dir
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(CabiError::invalid(
            "config.skill_dir must not be empty when present",
        ));
    }
    Ok(config)
}

fn parse_run_options(raw: &str) -> CabiResult<RunOptions> {
    let options: RunOptions = serde_json::from_str(raw)
        .map_err(|err| CabiError::invalid(format!("invalid run options JSON: {err}")))?;
    if options
        .model
        .as_ref()
        .is_some_and(|model| model.trim().is_empty())
    {
        return Err(CabiError::invalid(
            "run options model must not be empty or whitespace-only",
        ));
    }
    Ok(options)
}

fn reject_legacy_system_config(config: &CabiConfig) -> CabiResult<()> {
    let legacy = [
        ("workspace_root", config.workspace_root.is_some()),
        ("read_paths", config.read_paths.is_some()),
        ("write_paths", config.write_paths.is_some()),
        ("cred_denylist", config.cred_denylist.is_some()),
        ("shell_allow_network", config.shell_allow_network.is_some()),
        ("http_allow_ips", config.http_allow_ips.is_some()),
        ("escape_hatch_tools", config.escape_hatch_tools.is_some()),
        ("worker_path", config.worker_path.is_some()),
        ("host_sandbox", config.host_sandbox.is_some()),
    ];
    if let Some((field, _)) = legacy.into_iter().find(|(_, present)| *present) {
        return Err(CabiError::invalid(format!(
            "config.{field} is a legacy system-tools field and is not accepted by pure mako-core; remove it and configure the host or mako-system-tools adapter"
        )));
    }
    Ok(())
}

fn capability_spec(config: &CabiConfig, read_process_env: bool) -> CabiResult<CapabilitySpec> {
    let mut spec = CapabilitySpec {
        skill_dir: config.skill_dir.as_ref().map(PathBuf::from),
        ..CapabilitySpec::default()
    };
    for server in &config.mcp_servers {
        if server.name.trim().is_empty() {
            return Err(CabiError::invalid(
                "config.mcp_servers[].name must not be empty",
            ));
        }
        if server.command.trim().is_empty() {
            return Err(CabiError::invalid(format!(
                "config.mcp_servers[{}].command must not be empty",
                server.name
            )));
        }
        let effect = match &server.effect {
            Some(value) => Some(value.parse::<ToolEffect>().map_err(|err| {
                CabiError::invalid(format!("config.mcp_servers[{}].effect: {err}", server.name))
            })?),
            None => None,
        };
        let timeout = match server.timeout_ms {
            Some(0) => {
                return Err(CabiError::invalid(format!(
                    "config.mcp_servers[{}].timeout_ms must be > 0",
                    server.name
                )))
            }
            Some(ms) => Some(Duration::from_millis(ms)),
            None => None,
        };
        let mut env = Vec::with_capacity(server.env.len());
        if !read_process_env && !server.env.is_empty() {
            return Err(CabiError::invalid(format!(
                "config.mcp_servers[{}].env must be empty for explicit API-key entry points because they do not read process environment",
                server.name
            )));
        }
        for name in &server.env {
            if name.trim().is_empty() || name.contains('=') {
                return Err(CabiError::invalid(format!(
                    "config.mcp_servers[{}].env entries must be variable names, not values",
                    server.name
                )));
            }
            let value = env::var(name).map_err(|_| {
                CabiError::invalid(format!(
                    "config.mcp_servers[{}].env: missing environment variable `{name}`",
                    server.name
                ))
            })?;
            env.push((name.clone(), value));
        }
        spec.mcp_servers.push((
            server.name.clone(),
            McpServerSpec {
                command: server.command.clone(),
                args: server.args.clone(),
                env,
                effect,
                timeout,
            },
        ));
    }
    Ok(spec)
}

fn build_runtime() -> CabiResult<Arc<Runtime>> {
    Builder::new_multi_thread()
        .enable_all()
        .build()
        .map(Arc::new)
        .map_err(|err| CabiError::internal(format!("failed to create tokio runtime: {err}")))
}

struct BaseEngineParts {
    engine_config: EngineConfig,
    model: Arc<dyn ModelClient>,
    tools: ToolRegistry,
    capabilities: CapabilitySpec,
    policy: Arc<dyn ToolPolicy>,
}

fn build_parts(
    config: &CabiConfig,
    api_key: String,
    read_process_env: bool,
) -> CabiResult<BaseEngineParts> {
    let mut engine_config = EngineConfig::new(PathBuf::from(&config.taskdir));
    let approval_mode = config
        .approval_mode
        .as_deref()
        .unwrap_or("on-request")
        .parse::<ApprovalMode>()
        .map_err(CabiError::invalid)?;
    let allowed_tools = config
        .allowed_tools
        .as_deref()
        .map(|values| checked_strings("allowed_tools", values))
        .transpose()?
        .unwrap_or_default();
    let policy: Arc<dyn ToolPolicy> = Arc::new(SimpleToolPolicy::new(allowed_tools, approval_mode));
    if let Some(system_prompt) = &config.system_prompt {
        engine_config.system_prompt = system_prompt.clone();
    }
    if let Some(sections) = &config.system_prompt_append {
        engine_config.system_prompt_append = sections.clone();
    }
    if let Some(disable) = config.disable_system_prompt {
        engine_config.disable_system_prompt = disable;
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

    let reasoning_effort_support = match config.reasoning_effort_support.as_deref() {
        None | Some("unknown") => ReasoningEffortSupport::Unknown,
        Some("supported") => ReasoningEffortSupport::Supported,
        Some("unsupported") => ReasoningEffortSupport::Unsupported,
        Some(value) => {
            return Err(CabiError::invalid(format!(
                "config.reasoning_effort_support must be unknown, supported, or unsupported, got `{value}`"
            )))
        }
    };
    let usage_reporting = match config.usage_reporting.as_deref() {
        None | Some("passive") => UsageReporting::Passive,
        Some("stream_include_usage") => UsageReporting::StreamIncludeUsage,
        Some(value) => {
            return Err(CabiError::invalid(format!(
                "config.usage_reporting must be passive or stream_include_usage, got `{value}`"
            )))
        }
    };
    let client = OpenAiClient::new(config.base_url.clone(), api_key, config.model.clone())
        .with_routing(config.routing.clone())
        .with_image_support(config.image_support)
        .with_reasoning_effort_support(reasoning_effort_support)
        .with_usage_reporting(usage_reporting)
        .with_context_profiles(
            config.context_profile.clone().unwrap_or_default(),
            config.model_context_profiles.clone(),
        )
        .with_timeout(engine_config.model_timeout);
    let model: Arc<dyn ModelClient> = Arc::new(client);
    let tools = ToolRegistry::new();
    let capabilities = capability_spec(config, read_process_env)?;
    Ok(BaseEngineParts {
        engine_config,
        model,
        tools,
        capabilities,
        policy,
    })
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

pub(crate) struct EngineParts {
    pub(crate) engine_config: EngineConfig,
    pub(crate) model: Arc<dyn ModelClient>,
    pub(crate) registry: ToolRegistry,
    pub(crate) connections: Vec<Arc<crate::capability::McpConnection>>,
    pub(crate) image_support: bool,
    pub(crate) policy: Arc<dyn ToolPolicy>,
}

#[cfg(test)]
pub(crate) fn build_engine_parts(
    config_json: &str,
    rt: &Runtime,
    connector: &dyn McpConnector,
) -> CabiResult<EngineParts> {
    let api_key = env::var("MAKO_API_KEY")
        .map_err(|_| CabiError::invalid("missing MAKO_API_KEY in environment"))?;
    if api_key.trim().is_empty() {
        return Err(CabiError::invalid("MAKO_API_KEY must not be empty"));
    }
    build_engine_parts_with_api_key(config_json, api_key, true, rt, connector)
}

fn build_engine_parts_with_api_key(
    config_json: &str,
    api_key: String,
    read_process_env: bool,
    rt: &Runtime,
    connector: &dyn McpConnector,
) -> CabiResult<EngineParts> {
    let config = parse_config(config_json)?;
    let BaseEngineParts {
        mut engine_config,
        model,
        tools,
        capabilities,
        policy,
    } = build_parts(&config, api_key, read_process_env)?;
    let base_prompt = engine_config.system_prompt.clone();
    let assembled: AssembledCapabilities = rt
        .block_on(assemble_with(
            tools,
            Some(base_prompt),
            capabilities,
            connector,
        ))
        .map_err(|err| CabiError::invalid(format!("capability assembly failed: {err}")))?;
    let (registry, system_prompt, connections) = assembled.into_parts();
    if let Some(prompt) = system_prompt {
        engine_config.system_prompt = prompt;
    }
    Ok(EngineParts {
        engine_config,
        model,
        registry,
        connections,
        image_support: config.image_support,
        policy,
    })
}

fn create_engine_with(
    config_json: &str,
    api_key: String,
    read_process_env: bool,
    out_engine: *mut *mut MakoEngine,
    connector: &dyn McpConnector,
) -> CabiResult<()> {
    let rt = build_runtime()?;
    let parts =
        build_engine_parts_with_api_key(config_json, api_key, read_process_env, &rt, connector)?;
    let engine = Engine::new_with_policy(
        parts.engine_config,
        parts.model,
        parts.registry,
        parts.policy,
    )
    .map_err(CabiError::from_engine)?;
    let handle = Box::new(MakoEngine {
        engine,
        rt,
        image_support: parts.image_support,
        _connections: parts.connections,
    });
    // SAFETY: `out_engine` was checked and initialized above.
    unsafe { *out_engine = Box::into_raw(handle) };
    Ok(())
}

fn create_engine(config_json: &str, out_engine: *mut *mut MakoEngine) -> CabiResult<()> {
    parse_config(config_json)?;
    let api_key = legacy_api_key()?;
    create_engine_with(config_json, api_key, true, out_engine, &StdioConnector)
}

fn load_engine_with(
    config_json: &str,
    envelope_json: &str,
    api_key: String,
    read_process_env: bool,
    out_engine: *mut *mut MakoEngine,
    connector: &dyn McpConnector,
) -> CabiResult<()> {
    let rt = build_runtime()?;
    let parts =
        build_engine_parts_with_api_key(config_json, api_key, read_process_env, &rt, connector)?;
    let engine = Engine::load_json_with_policy(
        parts.engine_config,
        parts.model,
        parts.registry,
        envelope_json,
        parts.policy,
    )
    .map_err(CabiError::from_engine)?;
    let handle = Box::new(MakoEngine {
        engine,
        rt,
        image_support: parts.image_support,
        _connections: parts.connections,
    });
    // SAFETY: `out_engine` was checked and initialized above.
    unsafe { *out_engine = Box::into_raw(handle) };
    Ok(())
}

fn load_engine(
    config_json: &str,
    envelope_json: &str,
    out_engine: *mut *mut MakoEngine,
) -> CabiResult<()> {
    parse_config(config_json)?;
    let api_key = legacy_api_key()?;
    load_engine_with(
        config_json,
        envelope_json,
        api_key,
        true,
        out_engine,
        &StdioConnector,
    )
}

fn legacy_api_key() -> CabiResult<String> {
    let api_key = env::var("MAKO_API_KEY")
        .map_err(|_| CabiError::invalid("missing MAKO_API_KEY in environment"))?;
    if api_key.trim().is_empty() {
        return Err(CabiError::invalid("MAKO_API_KEY must not be empty"));
    }
    Ok(api_key)
}

fn explicit_api_key(ptr: *const u8, len: usize) -> CabiResult<String> {
    if len != 0 && ptr.is_null() {
        return Err(CabiError::invalid(
            "api_key pointer is null with non-zero length",
        ));
    }
    let api_key =
        read_utf8(ptr, len).map_err(|_| CabiError::invalid("api_key is not valid UTF-8"))?;
    if api_key.trim().is_empty() {
        return Err(CabiError::invalid(
            "api_key must not be empty or whitespace-only",
        ));
    }
    Ok(api_key)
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

fn input_run(
    engine: *mut MakoEngine,
    goal: String,
    images_bytes: &[u8],
    options: RunOptions,
    continue_task: bool,
    out_run: *mut *mut MakoRun,
) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let images = decode_images(images_bytes)?;
    if !images.is_empty()
        && !engine.image_support
        && !engine
            .engine
            .allows_routed_images(&options)
            .map_err(CabiError::from_engine)?
    {
        return Err(CabiError::invalid(
            "image input requires config.image_support=true or an Auto candidate declaring image support",
        ));
    }
    let input = TaskInput { goal, images };
    let rt = engine.rt.clone();
    let (handle, events) = rt
        .block_on(async {
            if continue_task {
                engine
                    .engine
                    .continue_task_input_with_options(input, options)
                    .await
            } else {
                engine
                    .engine
                    .submit_input_with_options(input, options)
                    .await
            }
        })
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

fn register_host_tools(engine: *mut MakoEngine, manifest_json: &str) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    engine
        .engine
        .register_host_tools(manifest_json)
        .map_err(CabiError::from_engine)
}

fn poll_host_tool(
    engine: *mut MakoEngine,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CabiResult<i32> {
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
    match engine.engine.poll_host_tool(out_cap) {
        HostToolPoll::Empty => {
            // SAFETY: `out_len` was checked non-null above.
            unsafe { *out_len = 0 };
            Ok(MAKO_POLL_EMPTY)
        }
        HostToolPoll::BufferTooSmall(needed) => {
            // SAFETY: `out_len` was checked non-null above.
            unsafe { *out_len = needed };
            Ok(MAKO_POLL_BUFFER_TOO_SMALL)
        }
        HostToolPoll::Ready(bytes) => {
            let code = write_bytes(
                &bytes,
                out_buf,
                out_cap,
                out_len,
                MAKO_POLL_BUFFER_TOO_SMALL,
            );
            if code == MAKO_OK {
                Ok(MAKO_POLL_OK)
            } else {
                Err(CabiError::internal(
                    "host tool broker returned bytes larger than the accepted capacity",
                ))
            }
        }
    }
}

fn complete_host_tool(
    engine: *mut MakoEngine,
    request_id: &str,
    result_json: &str,
) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    if request_id.trim().is_empty() {
        return Err(CabiError::invalid("request_id must not be empty"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    engine
        .engine
        .complete_host_tool(request_id, result_json)
        .map_err(CabiError::from_engine)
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

/// Sentinel written to `out_queued_id` when a steer was injected into the
/// running run (not downgraded to a queue item). Mirrors `MAKO_EXPORT_ALL`'s
/// "no specific id" convention.
const MAKO_STEER_INJECTED: u64 = u64::MAX;

fn steer_run(run: *mut MakoRun, text: &str, out_queued_id: *mut u64) -> CabiResult<()> {
    if run.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "run is null"));
    }
    if out_queued_id.is_null() {
        return Err(CabiError::invalid("out_queued_id must not be null"));
    }
    // SAFETY: the caller promises the run pointer is valid and thread-affine.
    let run = unsafe { &*run };
    let rt = run.rt.clone();
    let outcome = rt
        .block_on(run.handle.steer(text))
        .map_err(CabiError::from_engine)?;
    let id = match outcome {
        crate::SteerOutcome::Injected => MAKO_STEER_INJECTED,
        crate::SteerOutcome::Queued(id) => id,
    };
    // SAFETY: `out_queued_id` was checked non-null above and is caller-writable.
    unsafe { *out_queued_id = id };
    Ok(())
}

fn enqueue_input(engine: *mut MakoEngine, goal: &str, out_id: *mut u64) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    if out_id.is_null() {
        return Err(CabiError::invalid("out_id must not be null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let id = engine
        .engine
        .enqueue(goal.to_owned())
        .map_err(CabiError::from_engine)?;
    // SAFETY: `out_id` was checked non-null above and is caller-writable.
    unsafe { *out_id = id };
    Ok(())
}

/// Returns MAKO_OK and writes 1 to `out_removed` if the item was pending, or 0
/// if it was already executed / unknown. Cancellation of a missing item is not
/// an error — it is a no-op the host can observe via `out_removed`.
fn cancel_queued(engine: *mut MakoEngine, id: u64, out_removed: *mut i32) -> CabiResult<()> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    if out_removed.is_null() {
        return Err(CabiError::invalid("out_removed must not be null"));
    }
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let removed = engine.engine.cancel_queued(id);
    // SAFETY: `out_removed` was checked non-null above and is caller-writable.
    unsafe { *out_removed = i32::from(removed) };
    Ok(())
}

/// Serializes the pending input-queue snapshot as JSON (`[{"id":N,"goal":".."}]`)
/// into the host buffer. The snapshot is core's single source of truth, so
/// every host observes the same queue.
fn queue_snapshot(
    engine: *mut MakoEngine,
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
    let items: Vec<_> = engine
        .engine
        .queued()
        .into_iter()
        .map(|item| serde_json::json!({ "id": item.id, "goal": item.goal }))
        .collect();
    let json = serde_json::to_vec(&items)
        .map_err(|err| CabiError::internal(format!("failed to serialize queue: {err}")))?;
    let code = write_bytes(&json, out_buf, out_cap, out_len, MAKO_ERR_BUFFER_TOO_SMALL);
    if code == MAKO_OK {
        Ok(())
    } else if code == MAKO_ERR_BUFFER_TOO_SMALL {
        Err(CabiError::new(code, "output buffer too small"))
    } else {
        Err(CabiError::invalid("invalid output buffer"))
    }
}

fn conversation_page(
    engine: *mut MakoEngine,
    after_cursor: u64,
    limit: u32,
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
    let page = engine
        .engine
        .conversation(after_cursor, limit as usize)
        .map_err(CabiError::from_engine)?;
    let json = serde_json::to_vec(&page)
        .map_err(|err| CabiError::internal(format!("failed to serialize conversation: {err}")))?;
    let code = write_bytes(&json, out_buf, out_cap, out_len, MAKO_ERR_BUFFER_TOO_SMALL);
    if code == MAKO_OK {
        Ok(())
    } else if code == MAKO_ERR_BUFFER_TOO_SMALL {
        Err(CabiError::new(code, "output buffer too small"))
    } else {
        Err(CabiError::invalid("invalid output buffer"))
    }
}

/// Non-blocking retrieval of the next run the engine auto-started by draining
/// the input queue. Writes a null `out_run` and returns MAKO_POLL_EMPTY when no
/// auto-started run is currently waiting.
fn next_run(engine: *mut MakoEngine, out_run: *mut *mut MakoRun) -> CabiResult<i32> {
    if engine.is_null() {
        return Err(CabiError::new(MAKO_ERR_NULL_HANDLE, "engine is null"));
    }
    init_out_run(out_run)?;
    // SAFETY: the caller promises the engine pointer is valid and thread-affine.
    let engine = unsafe { &*engine };
    let rt = engine.rt.clone();
    match engine.engine.try_next_run() {
        Some((handle, events)) => {
            store_run(rt, handle, events, out_run)?;
            Ok(MAKO_POLL_OK)
        }
        None => Ok(MAKO_POLL_EMPTY),
    }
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
pub extern "C" fn mako_engine_create_with_api_key(
    config_ptr: *const u8,
    config_len: usize,
    api_key_ptr: *const u8,
    api_key_len: usize,
    out_engine: *mut *mut MakoEngine,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_engine(out_engine).and_then(|()| {
            read_utf8(config_ptr, config_len).and_then(|config| {
                explicit_api_key(api_key_ptr, api_key_len).and_then(|api_key| {
                    create_engine_with(&config, api_key, false, out_engine, &StdioConnector)
                })
            })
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
pub extern "C" fn mako_load_with_api_key(
    config_ptr: *const u8,
    config_len: usize,
    envelope_ptr: *const u8,
    envelope_len: usize,
    api_key_ptr: *const u8,
    api_key_len: usize,
    out_engine: *mut *mut MakoEngine,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_engine(out_engine).and_then(|()| {
            read_utf8(config_ptr, config_len).and_then(|config| {
                read_utf8(envelope_ptr, envelope_len).and_then(|envelope| {
                    explicit_api_key(api_key_ptr, api_key_len).and_then(|api_key| {
                        load_engine_with(
                            &config,
                            &envelope,
                            api_key,
                            false,
                            out_engine,
                            &StdioConnector,
                        )
                    })
                })
            })
        }))
    })
}

#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)] // FFI entry point: the C caller owns the pointer contract.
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
#[allow(clippy::not_unsafe_ptr_arg_deref)] // FFI entry point: the C caller owns the pointer contract.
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
pub extern "C" fn mako_submit_input(
    engine: *mut MakoEngine,
    goal_ptr: *const u8,
    goal_len: usize,
    images_ptr: *const u8,
    images_len: usize,
    out_run: *mut *mut MakoRun,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_run(out_run).and_then(|()| {
            read_utf8(goal_ptr, goal_len).and_then(|goal| {
                read_bytes(images_ptr, images_len).and_then(|images| {
                    input_run(engine, goal, &images, RunOptions::default(), false, out_run)
                })
            })
        }))
    })
}

#[no_mangle]
pub extern "C" fn mako_continue_task_input(
    engine: *mut MakoEngine,
    goal_ptr: *const u8,
    goal_len: usize,
    images_ptr: *const u8,
    images_len: usize,
    out_run: *mut *mut MakoRun,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_run(out_run).and_then(|()| {
            read_utf8(goal_ptr, goal_len).and_then(|goal| {
                read_bytes(images_ptr, images_len).and_then(|images| {
                    input_run(engine, goal, &images, RunOptions::default(), true, out_run)
                })
            })
        }))
    })
}

#[no_mangle]
pub extern "C" fn mako_submit_input_with_options(
    engine: *mut MakoEngine,
    goal_ptr: *const u8,
    goal_len: usize,
    images_ptr: *const u8,
    images_len: usize,
    options_ptr: *const u8,
    options_len: usize,
    out_run: *mut *mut MakoRun,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_run(out_run).and_then(|()| {
            read_utf8(goal_ptr, goal_len).and_then(|goal| {
                read_bytes(images_ptr, images_len).and_then(|images| {
                    read_utf8(options_ptr, options_len).and_then(|options| {
                        parse_run_options(&options).and_then(|options| {
                            input_run(engine, goal, &images, options, false, out_run)
                        })
                    })
                })
            })
        }))
    })
}

#[no_mangle]
pub extern "C" fn mako_continue_task_input_with_options(
    engine: *mut MakoEngine,
    goal_ptr: *const u8,
    goal_len: usize,
    images_ptr: *const u8,
    images_len: usize,
    options_ptr: *const u8,
    options_len: usize,
    out_run: *mut *mut MakoRun,
) -> i32 {
    ffi_guard(|| {
        result_to_code(init_out_run(out_run).and_then(|()| {
            read_utf8(goal_ptr, goal_len).and_then(|goal| {
                read_bytes(images_ptr, images_len).and_then(|images| {
                    read_utf8(options_ptr, options_len).and_then(|options| {
                        parse_run_options(&options).and_then(|options| {
                            input_run(engine, goal, &images, options, true, out_run)
                        })
                    })
                })
            })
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
pub extern "C" fn mako_register_host_tools(
    engine: *mut MakoEngine,
    manifest_ptr: *const u8,
    manifest_len: usize,
) -> i32 {
    ffi_guard(|| {
        result_to_code(
            read_utf8(manifest_ptr, manifest_len)
                .and_then(|manifest| register_host_tools(engine, &manifest)),
        )
    })
}

#[no_mangle]
pub extern "C" fn mako_poll_host_tool(
    engine: *mut MakoEngine,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    ffi_guard(|| result_with_code(poll_host_tool(engine, out_buf, out_cap, out_len)))
}

#[no_mangle]
pub extern "C" fn mako_complete_host_tool(
    engine: *mut MakoEngine,
    request_id_ptr: *const u8,
    request_id_len: usize,
    result_ptr: *const u8,
    result_len: usize,
) -> i32 {
    ffi_guard(|| {
        result_to_code(
            read_utf8(request_id_ptr, request_id_len).and_then(|request_id| {
                read_utf8(result_ptr, result_len)
                    .and_then(|result| complete_host_tool(engine, &request_id, &result))
            }),
        )
    })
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

/// Inject a steering message into the running run (v6). On success
/// `out_queued_id` receives `UINT64_MAX` when the message was injected into the
/// live run, or the queue item id when the run had already finished and the
/// message was downgraded to a queued input (terminal race). Attaches to the
/// run handle.
#[no_mangle]
pub extern "C" fn mako_steer(
    run: *mut MakoRun,
    text_ptr: *const u8,
    text_len: usize,
    out_queued_id: *mut u64,
) -> i32 {
    ffi_guard(|| {
        result_to_code(
            read_utf8(text_ptr, text_len).and_then(|text| steer_run(run, &text, out_queued_id)),
        )
    })
}

/// Enqueue a host input while a run may be in flight (v6). `out_id` receives the
/// queue item id, usable with `mako_cancel_queued`. Attaches to the engine
/// handle (the queue is per-task, not per-run).
#[no_mangle]
pub extern "C" fn mako_enqueue(
    engine: *mut MakoEngine,
    goal_ptr: *const u8,
    goal_len: usize,
    out_id: *mut u64,
) -> i32 {
    ffi_guard(|| {
        result_to_code(
            read_utf8(goal_ptr, goal_len).and_then(|goal| enqueue_input(engine, &goal, out_id)),
        )
    })
}

/// Remove a not-yet-executed queued input by id (v6). `out_removed` receives 1
/// if the item was pending, 0 if already executed/unknown. Attaches to the
/// engine handle.
#[no_mangle]
pub extern "C" fn mako_cancel_queued(
    engine: *mut MakoEngine,
    id: u64,
    out_removed: *mut i32,
) -> i32 {
    ffi_guard(|| result_to_code(cancel_queued(engine, id, out_removed)))
}

/// Serialize the pending input-queue snapshot as JSON into the host buffer
/// (v6). Returns MAKO_ERR_BUFFER_TOO_SMALL with the needed size in `out_len`
/// when the buffer is too small. Attaches to the engine handle.
#[no_mangle]
pub extern "C" fn mako_queue_snapshot(
    engine: *mut MakoEngine,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    ffi_guard(|| result_to_code(queue_snapshot(engine, out_buf, out_cap, out_len)))
}

/// Project one stable conversation page from TaskMemo journal facts. The
/// cursor is an exclusive journal sequence and survives process restarts.
#[no_mangle]
pub extern "C" fn mako_conversation_page(
    engine: *mut MakoEngine,
    after_cursor: u64,
    limit: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> i32 {
    ffi_guard(|| {
        result_to_code(conversation_page(
            engine,
            after_cursor,
            limit,
            out_buf,
            out_cap,
            out_len,
        ))
    })
}

/// Retrieve the next run the engine auto-started by draining the input queue
/// after a previous run finished (v6). Returns MAKO_POLL_OK with a non-null
/// `out_run`, or MAKO_POLL_EMPTY with a null `out_run` when none is waiting.
/// The host owns the returned run and must destroy it with `mako_run_destroy`.
/// Attaches to the engine handle.
#[no_mangle]
pub extern "C" fn mako_next_run(engine: *mut MakoEngine, out_run: *mut *mut MakoRun) -> i32 {
    ffi_guard(|| result_with_code(next_run(engine, out_run)))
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
