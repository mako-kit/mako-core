//! Minimal CLI host for the MVP.
//!
//! The CLI is deliberately small: it demonstrates the Rust API, confirmation
//! flow, event consumption, and a crash point for the kill-9 recovery tests.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mako_core::model::ModelClient;
use mako_core::{
    default_registry, ApprovalMode, Decision, Engine, EngineConfig, EngineError, Event,
    EventStream, HostSandbox, OpenAiClient, RunHandle,
};

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("mako: {err}");
        std::process::exit(1);
    }
}

struct Cli {
    taskdir: PathBuf,
    workspace: PathBuf,
    goal: Option<String>,
    base_url: String,
    api_key: String,
    model: String,
    max_turns: u32,
    resume: bool,
    load: Option<PathBuf>,
    export: Option<PathBuf>,
    crash_after_event: Option<u64>,
    approval_mode: Option<ApprovalMode>,
    host_sandbox: Option<HostSandbox>,
    worker_path: Option<PathBuf>,
    allowed_tools: Vec<String>,
    read_paths: Vec<PathBuf>,
    write_paths: Vec<PathBuf>,
    cred_denylist: Vec<PathBuf>,
    escape_hatch_tools: Vec<String>,
    http_allow_ips: Vec<ipnet::IpNet>,
    shell_allow_network: bool,
    system_prompt: Option<String>,
    system_prompt_append: Vec<String>,
    disable_system_prompt: bool,
}

async fn run() -> Result<(), EngineError> {
    let cli = parse_args()?;
    let mut config =
        EngineConfig::new(cli.taskdir.clone()).with_workspace_root(cli.workspace.clone());
    config.max_turns = cli.max_turns;
    if let Some(mode) = cli.approval_mode {
        config.profile.approval_mode = mode;
    }
    if let Some(host_sandbox) = cli.host_sandbox {
        config.profile.host_sandbox = host_sandbox;
    }
    if !cli.allowed_tools.is_empty() {
        config.profile.allowed_tools = cli.allowed_tools;
    }
    if !cli.read_paths.is_empty() {
        config.profile.read_paths = cli.read_paths;
    }
    if !cli.write_paths.is_empty() {
        config.profile.write_paths = cli.write_paths;
    }
    if !cli.cred_denylist.is_empty() {
        config.profile.cred_denylist = cli.cred_denylist;
    }
    if !cli.escape_hatch_tools.is_empty() {
        config.profile.escape_hatch_tools = cli.escape_hatch_tools;
    }
    if !cli.http_allow_ips.is_empty() {
        config.profile.http_allow_ips = cli.http_allow_ips;
    }
    config.profile.shell_allow_network = cli.shell_allow_network;
    config.worker_path = cli.worker_path;
    if let Some(prompt) = cli.system_prompt {
        config.system_prompt = prompt;
    }
    config.system_prompt_append = cli.system_prompt_append;
    config.disable_system_prompt = cli.disable_system_prompt;

    let client = OpenAiClient::new(cli.base_url, cli.api_key, cli.model)
        .with_timeout(Duration::from_secs(120));
    let model: Arc<dyn ModelClient> = Arc::new(client);
    let tools = default_registry(&config.tool_config()).map_err(|err| EngineError::Io {
        path: cli.workspace.clone(),
        source: io::Error::other(err.to_string()),
    })?;

    let engine = if let Some(path) = cli.load {
        let raw = std::fs::read_to_string(&path).map_err(|source| EngineError::Io {
            path: path.clone(),
            source,
        })?;
        Engine::load_json(config, model, tools, &raw)?
    } else {
        Engine::new(config, model, tools)?
    };

    for warning in engine.warnings() {
        eprintln!("warning: taskline {warning:?}");
    }

    let (handle, mut events) = if cli.resume {
        engine.resume().await?
    } else {
        let goal = cli.goal.ok_or(EngineError::InvalidGoal)?;
        engine.submit(goal).await?
    };

    consume_events(&handle, &mut events, cli.crash_after_event).await?;

    if let Some(path) = cli.export {
        let envelope = handle.export(None).await?;
        let raw = envelope.to_json().map_err(|err| EngineError::Io {
            path: path.clone(),
            source: io::Error::other(err.to_string()),
        })?;
        std::fs::write(&path, raw).map_err(|source| EngineError::Io { path, source })?;
    }
    Ok(())
}

async fn consume_events(
    handle: &RunHandle,
    events: &mut EventStream,
    crash_after_event: Option<u64>,
) -> Result<(), EngineError> {
    let mut streamed = false;
    while let Some(envelope) = events.recv().await {
        if Some(envelope.seq) == crash_after_event {
            eprintln!("crashing after event seq {}", envelope.seq);
            std::process::abort();
        }

        match envelope.event {
            Event::TextDelta { text } => {
                if !streamed {
                    print!("assistant: ");
                    streamed = true;
                }
                print!("{text}");
                let _ = io::stdout().flush();
            }
            Event::StreamReset => {
                if streamed {
                    println!();
                    streamed = false;
                }
            }
            Event::Text { text } => {
                if streamed {
                    println!();
                    streamed = false;
                } else {
                    println!("assistant: {text}");
                }
            }
            Event::ActionRequest { tool, args, .. } => {
                if streamed {
                    println!();
                    streamed = false;
                }
                println!("action: {tool} {args}");
            }
            Event::NeedConfirm {
                call_id,
                tool,
                args,
            } => {
                if streamed {
                    println!();
                    streamed = false;
                }
                println!("confirm {tool} {args}? [y/N]");
                let approved = prompt_yes_no().await;
                handle
                    .decide(
                        &call_id,
                        if approved {
                            Decision::Approve
                        } else {
                            Decision::Reject
                        },
                    )
                    .await?;
            }
            Event::ActionResult {
                summary, is_error, ..
            } => {
                if streamed {
                    println!();
                    streamed = false;
                }
                println!(
                    "result{}: {summary}",
                    if is_error { " (error)" } else { "" }
                );
            }
            Event::Done { answer, turns } => {
                if streamed {
                    println!();
                }
                println!("done after {turns} turn(s): {answer}");
                return Ok(());
            }
            Event::Error {
                message, reason, ..
            } => {
                if streamed {
                    println!();
                }
                eprintln!("error ({reason:?}): {message}");
                return Ok(());
            }
        }
    }
    Ok(())
}

async fn prompt_yes_no() -> bool {
    let result = tokio::task::spawn_blocking(|| {
        let _ = io::stdout().flush();
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    })
    .await;
    result.unwrap_or(false)
}

fn parse_args() -> Result<Cli, EngineError> {
    let mut args = env::args().skip(1);
    let mut taskdir = default_taskdir();
    let mut workspace = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut goal = None;
    let mut base_url = env::var("MAKO_BASE_URL")
        .or_else(|_| env::var("OPENAI_BASE_URL"))
        .unwrap_or_else(|_| "https://api.openai.com/v1".into());
    let mut api_key = env::var("MAKO_API_KEY")
        .or_else(|_| env::var("OPENAI_API_KEY"))
        .unwrap_or_default();
    let mut model = env::var("MAKO_MODEL")
        .or_else(|_| env::var("OPENAI_MODEL"))
        .unwrap_or_else(|_| "gpt-4o-mini".into());
    let mut max_turns = 20u32;
    let mut resume = false;
    let mut load = None;
    let mut export = None;
    let mut crash_after_event = None;
    let mut approval_mode = None;
    let mut host_sandbox = None;
    let mut worker_path = None;
    let mut allowed_tools = Vec::new();
    let mut read_paths = Vec::new();
    let mut write_paths = Vec::new();
    let mut cred_denylist = Vec::new();
    let mut escape_hatch_tools = Vec::new();
    let mut http_allow_ips = Vec::new();
    let mut shell_allow_network = false;
    let mut system_prompt = None;
    let mut system_prompt_append = Vec::new();
    let mut disable_system_prompt = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--taskdir" => taskdir = PathBuf::from(next_arg(&mut args, "--taskdir")?),
            "--workspace" => workspace = PathBuf::from(next_arg(&mut args, "--workspace")?),
            "--base-url" => base_url = next_arg(&mut args, "--base-url")?,
            "--api-key" => api_key = next_arg(&mut args, "--api-key")?,
            "--model" => model = next_arg(&mut args, "--model")?,
            "--max-turns" => {
                max_turns = next_arg(&mut args, "--max-turns")?
                    .parse()
                    .map_err(|_| EngineError::InvalidGoal)?;
            }
            "--resume" => resume = true,
            "--load" => load = Some(PathBuf::from(next_arg(&mut args, "--load")?)),
            "--export" => export = Some(PathBuf::from(next_arg(&mut args, "--export")?)),
            "--crash-after-event" => {
                crash_after_event = Some(
                    next_arg(&mut args, "--crash-after-event")?
                        .parse()
                        .map_err(|_| EngineError::InvalidGoal)?,
                );
            }
            "--approval-mode" => {
                approval_mode = Some(
                    next_arg(&mut args, "--approval-mode")?
                        .parse()
                        .map_err(EngineError::Config)?,
                );
            }
            "--host-sandbox" => {
                host_sandbox = Some(
                    next_arg(&mut args, "--host-sandbox")?
                        .parse()
                        .map_err(EngineError::Config)?,
                );
            }
            "--worker-path" => {
                worker_path = Some(PathBuf::from(next_arg(&mut args, "--worker-path")?));
            }
            "--allowed-tool" => {
                allowed_tools.push(next_arg(&mut args, "--allowed-tool")?);
            }
            "--read-path" => {
                read_paths.push(PathBuf::from(next_arg(&mut args, "--read-path")?));
            }
            "--write-path" => {
                write_paths.push(PathBuf::from(next_arg(&mut args, "--write-path")?));
            }
            "--cred-deny" => {
                cred_denylist.push(PathBuf::from(next_arg(&mut args, "--cred-deny")?));
            }
            "--escape-hatch" => {
                escape_hatch_tools.push(next_arg(&mut args, "--escape-hatch")?);
            }
            "--http-allow-ip" => {
                let value = next_arg(&mut args, "--http-allow-ip")?;
                http_allow_ips.push(value.parse().map_err(|err| {
                    EngineError::Config(format!("invalid http allow IP `{value}`: {err}"))
                })?);
            }
            "--shell-network" => shell_allow_network = true,
            "--system-prompt" => {
                system_prompt = Some(next_arg(&mut args, "--system-prompt")?);
            }
            "--append-system-prompt" => {
                system_prompt_append.push(next_arg(&mut args, "--append-system-prompt")?);
            }
            "--no-system-prompt" => disable_system_prompt = true,
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            value if value.starts_with('-') => {
                return Err(EngineError::InvalidGoal);
            }
            value => {
                if goal.is_some() {
                    return Err(EngineError::InvalidGoal);
                }
                goal = Some(value.to_owned());
            }
        }
    }

    if resume && goal.is_some() {
        return Err(EngineError::InvalidGoal);
    }
    if !resume && goal.is_none() {
        print_help();
        return Err(EngineError::InvalidGoal);
    }
    if api_key.is_empty() {
        return Err(EngineError::Io {
            path: PathBuf::from("MAKO_API_KEY"),
            source: io::Error::new(io::ErrorKind::NotFound, "API key is not configured"),
        });
    }

    Ok(Cli {
        taskdir,
        workspace,
        goal,
        base_url,
        api_key,
        model,
        max_turns,
        resume,
        load,
        export,
        crash_after_event,
        approval_mode,
        host_sandbox,
        worker_path,
        allowed_tools,
        read_paths,
        write_paths,
        cred_denylist,
        escape_hatch_tools,
        http_allow_ips,
        shell_allow_network,
        system_prompt,
        system_prompt_append,
        disable_system_prompt,
    })
}

fn next_arg<I>(args: &mut I, flag: &str) -> Result<String, EngineError>
where
    I: Iterator<Item = String>,
{
    args.next().ok_or_else(|| EngineError::Io {
        path: PathBuf::from(flag),
        source: io::Error::new(io::ErrorKind::InvalidInput, "missing argument"),
    })
}

fn default_taskdir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".mako").join("task"))
        .unwrap_or_else(|| std::env::temp_dir().join("mako-task"))
}

fn print_help() {
    println!(
        "mako [OPTIONS] <GOAL>\n\
         \n\
         --taskdir PATH          task directory (default ~/.mako/task)\n\
         --workspace PATH        workspace root (default cwd)\n\
         --base-url URL          OpenAI-compatible base URL (MAKO_BASE_URL)\n\
         --api-key KEY           API key (MAKO_API_KEY)\n\
         --model MODEL           model name (MAKO_MODEL)\n\
         --max-turns N           turn budget (default 20)\n\
         --resume                resume the unfinished run\n\
         --load FILE             load an exported TaskMemo envelope\n\
         --export FILE           write the final TaskMemo envelope\n\
         --crash-after-event N   abort abruptly after event sequence N\n\
         --approval-mode MODE    read-only | on-request | full-access\n\
         --host-sandbox MODE     none | delegated | full_responsibility\n\
         --worker-path PATH      explicit mako-worker executable\n\
         --allowed-tool NAME     restrict tools to this name (repeatable)\n\
         --read-path PATH        allowed read path (repeatable)\n\
         --write-path PATH       allowed write path (repeatable)\n\
         --cred-deny PATH        denied credential path (repeatable)\n\
         --escape-hatch NAME     tool that always asks and skips the OS sandbox (repeatable)\n\
         --http-allow-ip CIDR    HTTP IP/CIDR allowlist entry (repeatable)\n\
         --shell-network         allow shell network access\n\
         --system-prompt TEXT    override the core default system prompt\n\
         --append-system-prompt TEXT  append a section to the system prompt (repeatable)\n\
         --no-system-prompt      send no system message at all"
    );
}
