//! Local providers only: budget checks cover every physical summary/advance
//! request; tools count effects independently of context reconstruction.
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mako_core::*;
use serde_json::{json, Value};
use tempfile::tempdir;

#[derive(Clone, Copy)]
enum SummaryMode {
    Success,
    Failure,
    Oversized,
}

struct LocalModel {
    replies: Mutex<VecDeque<Result<ModelReply, ModelError>>>,
    advances: Mutex<Vec<Vec<Message>>>,
    summaries: Mutex<Vec<Vec<Message>>>,
    summary_mode: SummaryMode,
}

impl LocalModel {
    fn new(replies: Vec<Result<ModelReply, ModelError>>, summary_mode: SummaryMode) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            advances: Mutex::new(Vec::new()),
            summaries: Mutex::new(Vec::new()),
            summary_mode,
        })
    }
}

fn assert_paired(messages: &[Message]) {
    let mut pending = HashSet::new();
    for message in messages {
        if message.role == "tool" {
            assert!(pending.remove(message.tool_call_id.as_ref().unwrap()));
        } else {
            assert!(pending.is_empty(), "a batch must close before another role");
            for call in &message.tool_calls {
                assert!(pending.insert(call.call_id.clone()));
            }
        }
    }
    assert!(pending.is_empty());
}

#[async_trait]
impl ModelClient for LocalModel {
    fn validate_resolved_run_options(
        &self,
        options: &ResolvedRunOptions,
    ) -> Result<(), ModelError> {
        // The local substitute accepts the fixture's opaque model identity
        // while preserving its frozen profile; it has no external transport.
        options.context_profile.validate()
    }

    async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<ModelReply, ModelError> {
        panic!("the engine must use the frozen options and budget");
    }

    async fn chat_with_usage(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        options: &ResolvedRunOptions,
        _: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        let estimate = self.estimate_request(messages, tools, options)?;
        let profile = &options.context_profile;
        assert!(
            estimate.estimated_tokens
                + estimate.uncertainty_tokens
                + u64::from(profile.safety_margin_tokens)
                <= u64::from(profile.effective_context_tokens - profile.reserved_output_tokens)
        );
        assert_paired(messages);
        if tools.is_empty() {
            self.summaries.lock().unwrap().push(messages.to_vec());
            return match self.summary_mode {
                SummaryMode::Success => Ok(ModelReply::text(
                    "text-42 exists; approved red (#ff0000); project.apply succeeded. Continue from actual state; do not repeat completed writes.",
                )),
                SummaryMode::Failure => Err(ModelError::Protocol("local summary failure".into())),
                SummaryMode::Oversized => Ok(ModelReply::text("摘要".repeat(2000))),
            };
        }
        self.advances.lock().unwrap().push(messages.to_vec());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected advance")
    }
}

struct LocalTool {
    spec: ToolSpec,
    results: Arc<Mutex<Vec<String>>>,
    bytes: usize,
    write: bool,
}

#[async_trait]
impl Tool for LocalTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn effect(&self) -> ToolEffect {
        if self.write {
            ToolEffect::SideEffect
        } else {
            ToolEffect::ReadOnly
        }
    }
    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        self.results
            .lock()
            .unwrap()
            .push(format!("{}:{args}", self.spec.name));
        let mut content = br##"{"id":"text-42","status":"applied","color":"#ff0000"}"##.to_vec();
        content.resize(self.bytes.max(content.len()), b' ');
        Ok(ToolOutput::success(DetailKind::Generic, content, "applied"))
    }
}

fn registry(effects: Arc<Mutex<Vec<String>>>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for (name, bytes, write) in [
        ("project.scene", 7_494, false),
        ("studio.status", 581, false),
        ("cam.status", 180, false),
        ("project.check", 297, false),
        ("project.apply", 97, true),
    ] {
        registry
            .register(LocalTool {
                spec: ToolSpec {
                    name: name.into(),
                    description: "schema".repeat(110),
                    parameters: json!({"type":"object"}),
                    idempotent: !write,
                },
                results: effects.clone(),
                bytes,
                write,
            })
            .unwrap();
    }
    registry
}

fn engine(
    dir: &std::path::Path,
    model: Arc<LocalModel>,
    effects: Arc<Mutex<Vec<String>>>,
) -> Engine {
    let mut config = EngineConfig::new(dir);
    config.system_prompt = "s".repeat(270);
    config.max_turns = 100;
    Engine::new_with_policy(
        config,
        model,
        registry(effects),
        Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)),
    )
    .unwrap()
}

async fn terminal((handle, mut events): (RunHandle, EventStream)) -> (RunStatus, String) {
    let text = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(envelope) = events.recv().await {
            match envelope.event {
                Event::Done { answer, .. } => return answer,
                Event::Error { message, .. } => return message,
                _ => {}
            }
        }
        panic!("no terminal event")
    })
    .await
    .unwrap();
    (handle.status(), text)
}

fn call(id: &str, name: &str, args: Value) -> ModelReply {
    ModelReply::calls(vec![ToolCall::new(id, name, args)])
}

#[tokio::test]
async fn four_large_results_continue_with_traceable_originals_and_complete_protocol() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![
            Ok(ModelReply::calls(
                [
                    "project.scene",
                    "studio.status",
                    "cam.status",
                    "project.check",
                ]
                .iter()
                .enumerate()
                .map(|(i, name)| ToolCall::new(format!("read-{i}"), *name, json!({})))
                .collect(),
            )),
            Ok(ModelReply::text("scene inspected")),
        ],
        SummaryMode::Success,
    );
    let engine = engine(dir.path(), model.clone(), effects.clone());
    assert_eq!(
        terminal(engine.submit("inspect project".into()).await.unwrap()).await,
        (RunStatus::Done, "scene inspected".into())
    );
    assert_eq!(effects.lock().unwrap().len(), 4);
    assert_eq!(model.advances.lock().unwrap().len(), 2);
    let memo = engine.export(None).await.unwrap();
    let book = FsDetailBook::new(dir.path()).unwrap();
    for entry in &memo.payload.taskline {
        if let TaskEvent::ToolResulted { detail, .. } = &entry.event {
            assert_eq!(book.get(&detail.key).unwrap().len() as u64, detail.bytes);
        }
    }
}

#[tokio::test]
async fn completed_tasks_allow_a_color_edit_and_write_is_never_repeated() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![
            Ok(call(
                "create",
                "project.apply",
                json!({"id":"text-42","content":"x".repeat(1800)}),
            )),
            Ok(ModelReply::text("created")),
            Ok(ModelReply::text("confirmed")),
            Ok(call(
                "color",
                "project.apply",
                json!({"id":"text-42","color":"#ff0000"}),
            )),
            Ok(ModelReply::text("red")),
        ],
        SummaryMode::Success,
    );
    let engine = engine(dir.path(), model.clone(), effects.clone());
    assert_eq!(
        terminal(engine.submit("create text-42".into()).await.unwrap())
            .await
            .0,
        RunStatus::Done
    );
    assert_eq!(
        terminal(engine.continue_task("confirm".into()).await.unwrap())
            .await
            .0,
        RunStatus::Done
    );
    assert_eq!(
        terminal(
            engine
                .continue_task("调整这段文字，变成红色的".into())
                .await
                .unwrap()
        )
        .await,
        (RunStatus::Done, "red".into())
    );
    assert_eq!(effects.lock().unwrap().len(), 2);
    assert!(!model.summaries.lock().unwrap().is_empty());
    assert!(model
        .advances
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .iter()
        .any(|m| m
            .text_content()
            .is_some_and(|text| text.contains("#ff0000"))
            || m.tool_calls.iter().any(|c| c.args["color"] == "#ff0000")));
}

#[tokio::test]
async fn long_conversation_compacts_in_bounded_requests_and_reuses_checkpoint_after_reload() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        (0..25)
            .map(|_| Ok(ModelReply::text("decision ".repeat(110))))
            .collect(),
        SummaryMode::Success,
    );
    let engine = engine(dir.path(), model.clone(), effects.clone());
    assert_eq!(
        terminal(engine.submit("start".into()).await.unwrap())
            .await
            .0,
        RunStatus::Done
    );
    for i in 1..25 {
        assert_eq!(
            terminal(engine.continue_task(format!("continue {i}")).await.unwrap())
                .await
                .0,
            RunStatus::Done
        );
    }
    assert!(!model.summaries.lock().unwrap().is_empty());
    let memo = engine.export(None).await.unwrap();
    assert!(memo
        .payload
        .taskline
        .iter()
        .any(|e| matches!(e.event, TaskEvent::ContextCompacted { .. })));
    let reloaded_dir = tempdir().unwrap();
    let next = LocalModel::new(
        vec![Ok(ModelReply::text("continued"))],
        SummaryMode::Success,
    );
    let mut config = EngineConfig::new(reloaded_dir.path());
    config.system_prompt = "s".repeat(270);
    let loaded = Engine::load(config, next, registry(effects), &memo).unwrap();
    assert_eq!(
        terminal(loaded.continue_task("next".into()).await.unwrap())
            .await
            .0,
        RunStatus::Done
    );
}

#[tokio::test]
async fn summary_failure_or_oversized_reply_preserves_facts_and_continues_without_rewriting() {
    for mode in [SummaryMode::Failure, SummaryMode::Oversized] {
        let dir = tempdir().unwrap();
        let effects = Arc::new(Mutex::new(Vec::new()));
        let model = LocalModel::new(
            vec![
                Ok(call(
                    "saved-write",
                    "project.apply",
                    json!({"id":"text-42","color":"#ff0000","payload":"大".repeat(1800)}),
                )),
                Ok(ModelReply::text("saved")),
            ],
            mode,
        );
        let engine = engine(dir.path(), model.clone(), effects.clone());
        assert_eq!(
            terminal(engine.submit("save red text-42".into()).await.unwrap())
                .await
                .0,
            RunStatus::Done
        );
        assert_eq!(effects.lock().unwrap().len(), 1);
        let memo = engine.export(None).await.unwrap();
        assert!(memo.payload.taskline.iter().any(|e| matches!(&e.event,
            TaskEvent::ContextCompactionFailed { fallback, .. } if fallback == "bounded_journal_facts")));
        assert!(model
            .advances
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .iter()
            .any(|m| m
                .text_content()
                .is_some_and(|s| s.contains("succeeded") && s.contains("saved-write"))));
    }
}

#[tokio::test]
async fn an_oversized_summary_source_is_split_before_dispatch_and_reduced_once() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![
            Ok(call(
                "large-write",
                "project.apply",
                json!({"id":"text-42","payload":"决策".repeat(4000)}),
            )),
            Ok(ModelReply::text("continued")),
        ],
        SummaryMode::Success,
    );
    let engine = engine(dir.path(), model.clone(), effects.clone());
    assert_eq!(
        terminal(
            engine
                .submit("continue after large parameters".into())
                .await
                .unwrap()
        )
        .await
        .0,
        RunStatus::Done
    );
    assert!(
        model.summaries.lock().unwrap().len() >= 3,
        "multiple bounded leaves and one reducer"
    );
    let memo = engine.export(None).await.unwrap();
    assert!(!memo
        .payload
        .taskline
        .iter()
        .any(|e| matches!(e.event, TaskEvent::ContextCompactionFailed { .. })));
    assert_eq!(effects.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn failed_run_cannot_poison_the_next_hello_or_repeat_a_completed_write() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![
            Ok(call(
                "saved",
                "project.apply",
                json!({"id":"text-42","payload":"x".repeat(1800)}),
            )),
            Err(ModelError::Protocol("local advance failure".into())),
            Ok(ModelReply::text("你好")),
            Ok(ModelReply::text("你好")),
        ],
        SummaryMode::Failure,
    );
    let engine = engine(dir.path(), model.clone(), effects.clone());
    assert_eq!(
        terminal(engine.submit("save".into()).await.unwrap())
            .await
            .0,
        RunStatus::Failed
    );
    assert_eq!(
        terminal(engine.continue_task("你好".into()).await.unwrap()).await,
        (RunStatus::Done, "你好".into())
    );
    assert_eq!(effects.lock().unwrap().len(), 1);
    // A fixed current input fails locally, but is closed history for the next run.
    let before = model.advances.lock().unwrap().len();
    let (status, reason) = terminal(engine.continue_task("x".repeat(9000)).await.unwrap()).await;
    assert_eq!(status, RunStatus::Failed);
    assert!(reason.contains("configured context profile"));
    assert_eq!(before, model.advances.lock().unwrap().len());
    assert_eq!(
        terminal(engine.continue_task("你好".into()).await.unwrap()).await,
        (RunStatus::Done, "你好".into())
    );
    assert_eq!(effects.lock().unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "read-only private fixture; set MAKO_CONTEXT_REPRO_ROOT to the Desktop agent-task directory"]
async fn desktop_real_failure_journals_resume_locally_without_executing_tools() {
    let root = std::path::PathBuf::from(
        std::env::var_os("MAKO_CONTEXT_REPRO_ROOT").expect("fixture root"),
    );
    for id in [
        "f8efe985-09fb-41f4-a44d-0c4edf676cf8",
        "5f1495df-aa17-4ee0-bbc1-eb597e09ab68",
    ] {
        let source = root.join(id);
        let lines = std::fs::read_to_string(source.join("taskline.jsonl")).unwrap();
        let mut entries: Vec<Journaled> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(matches!(
            entries.pop().unwrap().event,
            TaskEvent::RunFinished {
                status: RunStatus::Failed,
                ..
            }
        ));
        let specs = entries
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                TaskEvent::RequestSnapshot { tools, .. } => Some(tools.clone()),
                _ => None,
            })
            .unwrap();
        let prompt = entries
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                TaskEvent::RequestSnapshot { messages, .. } => messages
                    .iter()
                    .find(|m| m.role == "system")
                    .and_then(Message::text_content),
                _ => None,
            })
            .unwrap();
        let dir = tempdir().unwrap();
        let mut book = FsDetailBook::new(dir.path()).unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        for entry in entries {
            if let TaskEvent::ToolResulted { detail, .. } = &entry.event {
                let content = std::fs::read(source.join("details").join(&detail.key)).unwrap();
                assert_eq!(book.put(detail.kind, &content).unwrap(), *detail);
            }
            line.append(entry.event).unwrap();
        }
        drop(line);
        let effects = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        for spec in specs
            .into_iter()
            .filter(|s| !s.name.starts_with("mako__core__"))
        {
            registry
                .register(LocalTool {
                    spec,
                    results: effects.clone(),
                    bytes: 97,
                    write: true,
                })
                .unwrap();
        }
        let model = LocalModel::new(
            vec![Ok(ModelReply::text("locally recovered"))],
            SummaryMode::Success,
        );
        let mut config = EngineConfig::new(dir.path());
        config.system_prompt = prompt;
        let engine = Engine::new(config, model.clone(), registry).unwrap();
        assert_eq!(
            terminal(engine.resume().await.unwrap()).await,
            (RunStatus::Done, "locally recovered".into())
        );
        assert!(
            effects.lock().unwrap().is_empty(),
            "completed host operations cannot run again"
        );
        assert_eq!(model.advances.lock().unwrap().len(), 1);
    }
}
