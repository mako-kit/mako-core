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
    default_registry, Decision, Engine, EngineConfig, EngineError, Event, EventStream,
    OpenAiClient, RunHandle,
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
}

async fn run() -> Result<(), EngineError> {
    let cli = parse_args()?;
    let mut config =
        EngineConfig::new(cli.taskdir.clone()).with_workspace_root(cli.workspace.clone());
    config.max_turns = cli.max_turns;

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
    while let Some(envelope) = events.recv().await {
        if Some(envelope.seq) == crash_after_event {
            eprintln!("crashing after event seq {}", envelope.seq);
            std::process::abort();
        }

        match envelope.event {
            Event::Text { text } => println!("assistant: {text}"),
            Event::ActionRequest { tool, args, .. } => {
                println!("action: {tool} {args}");
            }
            Event::NeedConfirm {
                call_id,
                tool,
                args,
            } => {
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
            } => println!(
                "result{}: {summary}",
                if is_error { " (error)" } else { "" }
            ),
            Event::Done { answer, turns } => {
                println!("done after {turns} turn(s): {answer}");
                return Ok(());
            }
            Event::Error { message } => {
                eprintln!("error: {message}");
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
    let mut taskdir = PathBuf::from(".mako-task");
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

fn print_help() {
    println!(
        "mako [OPTIONS] <GOAL>\n\
         \n\
         --taskdir PATH          task directory (default .mako-task)\n\
         --workspace PATH        workspace root (default cwd)\n\
         --base-url URL          OpenAI-compatible base URL (MAKO_BASE_URL)\n\
         --api-key KEY           API key (MAKO_API_KEY)\n\
         --model MODEL           model name (MAKO_MODEL)\n\
         --max-turns N           turn budget (default 20)\n\
         --resume                resume the unfinished run\n\
         --load FILE             load an exported TaskMemo envelope\n\
         --export FILE           write the final TaskMemo envelope\n\
         --crash-after-event N   abort abruptly after event sequence N"
    );
}
