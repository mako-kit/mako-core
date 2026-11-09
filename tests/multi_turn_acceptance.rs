use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use mako_core::model::{Message, ModelClient, ModelError, ModelReply};
use mako_core::taskmemo::detailbook::{DetailBook, FsDetailBook};
use mako_core::taskmemo::taskline::{FsTaskLine, TaskEvent, TaskLine};
use mako_core::{
    ApprovalMode, ContentBlock, Decision, DetailKind, Engine, EngineConfig, EngineError, Event,
    ImageSource, LoadError, RunStatus, SimpleToolPolicy, TaskInput, Tool, ToolCall,
    ToolCallContext, ToolEffect, ToolExecution, ToolOutput, ToolRegistry, ToolSpec,
};
use serde_json::json;
use tempfile::tempdir;

struct RecordingModel {
    replies: Mutex<VecDeque<ModelReply>>,
    seen: Mutex<Vec<Vec<Message>>>,
}

impl RecordingModel {
    fn new(replies: Vec<ModelReply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<Vec<Message>> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelClient for RecordingModel {
    async fn chat(
        &self,
        messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        self.seen.lock().unwrap().push(messages.to_vec());
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ModelReply::text("done")))
    }
}

struct EchoTool {
    spec: ToolSpec,
    calls: Arc<AtomicUsize>,
}

impl EchoTool {
    fn new(calls: Arc<AtomicUsize>) -> Self {
        Self {
            spec: ToolSpec {
                name: "echo".into(),
                description: "echo".into(),
                parameters: json!({"type": "object"}),
                idempotent: true,
            },
            calls,
        }
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn execution(&self) -> ToolExecution {
        ToolExecution::InProcess
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, mako_core::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::success(
            DetailKind::FileRead,
            b"echoed".to_vec(),
            "echoed",
        ))
    }
}

struct SideEffectTool {
    spec: ToolSpec,
}

struct IdempotentHostTool {
    spec: ToolSpec,
    operations: Arc<Mutex<Vec<String>>>,
}

impl IdempotentHostTool {
    fn new(operations: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            spec: ToolSpec {
                name: "deduplicated".into(),
                description: "side effect with operation-id deduplication".into(),
                parameters: json!({"type": "object"}),
                idempotent: true,
            },
            operations,
        }
    }
}

#[async_trait]
impl Tool for IdempotentHostTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::SideEffect
    }

    fn execution(&self) -> ToolExecution {
        ToolExecution::Host
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, mako_core::ToolError> {
        unreachable!("host execution requires context")
    }

    async fn execute_with_context(
        &self,
        _args: serde_json::Value,
        context: ToolCallContext,
    ) -> Result<ToolOutput, mako_core::ToolError> {
        self.operations.lock().unwrap().push(context.operation_id);
        Ok(ToolOutput::success(
            DetailKind::Generic,
            b"applied".to_vec(),
            "applied",
        ))
    }
}

struct HangingSideEffectTool {
    spec: ToolSpec,
    entered: Arc<tokio::sync::Notify>,
}

impl HangingSideEffectTool {
    fn new(entered: Arc<tokio::sync::Notify>) -> Self {
        Self {
            spec: ToolSpec {
                name: "hanging_mutation".into(),
                description: "mutation that does not acknowledge completion".into(),
                parameters: json!({"type": "object"}),
                idempotent: false,
            },
            entered,
        }
    }
}

#[async_trait]
impl Tool for HangingSideEffectTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::SideEffect
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, mako_core::ToolError> {
        self.entered.notify_one();
        std::future::pending().await
    }
}

impl SideEffectTool {
    fn new(name: &str) -> Self {
        Self {
            spec: ToolSpec {
                name: name.into(),
                description: "side effect used by control-plane tests".into(),
                parameters: json!({"type": "object"}),
                idempotent: false,
            },
        }
    }
}

#[async_trait]
impl Tool for SideEffectTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::SideEffect
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, mako_core::ToolError> {
        Ok(ToolOutput::success(
            DetailKind::Generic,
            Vec::new(),
            "completed",
        ))
    }
}

fn engine_with_echo(model: Arc<RecordingModel>, taskdir: &std::path::Path) -> Engine {
    engine_with_echo_and_turns(model, taskdir, 20)
}

fn full_access_engine(
    config: EngineConfig,
    model: Arc<RecordingModel>,
    tools: ToolRegistry,
) -> Engine {
    Engine::new_with_policy(
        config,
        model,
        tools,
        Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)),
    )
    .unwrap()
}

fn engine_with_echo_and_turns(
    model: Arc<RecordingModel>,
    taskdir: &std::path::Path,
    max_turns: u32,
) -> Engine {
    let mut config = EngineConfig::new(taskdir);
    config.max_turns = max_turns;
    let mut tools = ToolRegistry::new();
    tools
        .register(EchoTool::new(Arc::new(AtomicUsize::new(0))))
        .unwrap();
    Engine::new(config, model, tools).unwrap()
}

async fn wait_for_done(
    handle: &mako_core::RunHandle,
    events: &mut mako_core::EventStream,
) -> String {
    while let Some(envelope) = events.recv().await {
        if let Event::Done { answer, .. } = envelope.event {
            return answer;
        }
    }
    panic!(
        "event stream ended without Done; status={:?}",
        handle.status()
    );
}

fn append_run_started(line: &mut FsTaskLine, run_number: u32, goal: &str) {
    line.append(TaskEvent::RunStarted {
        run_id: format!("run-{run_number}"),
        goal: goal.into(),
        images: Vec::new(),
        run_number,
        run_options: None,
    })
    .unwrap();
}

fn tool_call(call_id: &str) -> ToolCall {
    ToolCall::new(call_id, "echo", json!({}))
}

fn tool_texts_after(messages: &[Message], assistant_index: usize) -> Vec<(String, String)> {
    messages[assistant_index + 1..]
        .iter()
        .take_while(|message| message.role == "tool")
        .map(|message| {
            (
                message.tool_call_id.clone().unwrap_or_default(),
                message.text_content().unwrap_or_default(),
            )
        })
        .collect()
}

#[tokio::test]
async fn continue_requires_history_and_an_orphan_running_run_is_not_continuable() {
    let empty = tempdir().unwrap();
    let model = Arc::new(RecordingModel::new(Vec::new()));
    let engine = engine_with_echo(model, empty.path());
    assert!(matches!(
        engine.continue_task("second".into()).await,
        Err(EngineError::NoRun)
    ));
    assert!(matches!(
        engine.continue_task("   ".into()).await,
        Err(EngineError::InvalidGoal)
    ));

    let orphan = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(orphan.path()).unwrap();
        append_run_started(&mut line, 1, "unfinished");
    }
    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("resumed")]));
    let engine = engine_with_echo(model, orphan.path());
    assert!(matches!(
        engine.continue_task("overlap".into()).await,
        Err(EngineError::UnfinishedRun(run_id)) if run_id == "run-1"
    ));
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "resumed");
}

#[tokio::test]
async fn resume_marks_started_side_effect_outcome_unknown_without_replay() {
    let dir = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        append_run_started(&mut line, 1, "unsafe operation");
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![ToolCall::new("mutate-1", "mutate", json!({}))],
        })
        .unwrap();
        line.append(TaskEvent::ToolExecutionStarted {
            turn_id: 1,
            call_id: "mutate-1".into(),
            operation_id: "operation-stable".into(),
            effect: ToolEffect::SideEffect,
            idempotent: false,
        })
        .unwrap();
    }
    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("reconciled")]));
    let mut tools = ToolRegistry::new();
    tools.register(SideEffectTool::new("mutate")).unwrap();
    let engine = Engine::new(EngineConfig::new(dir.path()), model.clone(), tools).unwrap();
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "reconciled");
    assert!(model.seen()[0].iter().any(|message| {
        message.role == "tool"
            && message
                .text_content()
                .is_some_and(|text| text.contains("outcome_unknown: operation operation-stable"))
    }));
}

#[tokio::test]
async fn resume_retries_started_read_only_operation() {
    let dir = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        append_run_started(&mut line, 1, "safe operation");
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![tool_call("safe-1")],
        })
        .unwrap();
        line.append(TaskEvent::ToolExecutionStarted {
            turn_id: 1,
            call_id: "safe-1".into(),
            operation_id: "read-operation-stable".into(),
            effect: ToolEffect::ReadOnly,
            idempotent: true,
        })
        .unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("retried")]));
    let mut tools = ToolRegistry::new();
    tools.register(EchoTool::new(calls.clone())).unwrap();
    let engine = Engine::new(EngineConfig::new(dir.path()), model, tools).unwrap();
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "retried");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.event, TaskEvent::ToolExecutionStarted { .. }))
            .count(),
        1,
        "retry must reuse the persisted operation id"
    );
}

#[tokio::test]
async fn resume_retries_idempotent_side_effect_with_stable_operation_id() {
    let dir = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        append_run_started(&mut line, 1, "deduplicated operation");
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![ToolCall::new("apply-1", "deduplicated", json!({}))],
        })
        .unwrap();
        line.append(TaskEvent::ToolExecutionStarted {
            turn_id: 1,
            call_id: "apply-1".into(),
            operation_id: "operation-stable".into(),
            effect: ToolEffect::SideEffect,
            idempotent: true,
        })
        .unwrap();
    }

    let operations = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("reconciled")]));
    let mut tools = ToolRegistry::new();
    tools
        .register(IdempotentHostTool::new(operations.clone()))
        .unwrap();
    let engine = full_access_engine(EngineConfig::new(dir.path()), model, tools);
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "reconciled");
    assert_eq!(&*operations.lock().unwrap(), &["operation-stable"]);

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.event, TaskEvent::ToolExecutionStarted { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn dispatch_boundary_precedes_the_tool_result() {
    let dir = tempdir().unwrap();
    let model = Arc::new(RecordingModel::new(vec![
        ModelReply::calls(vec![tool_call("safe-1")]),
        ModelReply::text("done"),
    ]));
    let engine = engine_with_echo(model, dir.path());
    let (handle, mut events) = engine.submit("read".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "done");

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let action = entries
        .iter()
        .position(|entry| matches!(entry.event, TaskEvent::AssistantAction { .. }))
        .unwrap();
    let started = entries
        .iter()
        .position(|entry| matches!(entry.event, TaskEvent::ToolExecutionStarted { .. }))
        .unwrap();
    let resulted = entries
        .iter()
        .position(|entry| matches!(entry.event, TaskEvent::ToolResulted { .. }))
        .unwrap();
    assert!(action < started && started < resulted);
}

#[tokio::test]
async fn cancelling_a_dispatched_side_effect_records_outcome_unknown() {
    let dir = tempdir().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(RecordingModel::new(vec![ModelReply::calls(vec![
        ToolCall::new("mutate-1", "hanging_mutation", json!({})),
    ])]));
    let mut tools = ToolRegistry::new();
    tools
        .register(HangingSideEffectTool::new(entered.clone()))
        .unwrap();
    let engine = full_access_engine(EngineConfig::new(dir.path()), model, tools);
    let (handle, mut events) = engine.submit("mutate".into()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    handle.cancel().await.unwrap();
    while let Some(envelope) = events.recv().await {
        if matches!(envelope.event, Event::Error { .. }) {
            break;
        }
    }
    assert_eq!(handle.status(), RunStatus::Cancelled);

    let view = engine.task_view().unwrap();
    let detail = &view.actions.last().unwrap().detail;
    let content = FsDetailBook::new(dir.path())
        .unwrap()
        .get(&detail.key)
        .unwrap();
    assert!(String::from_utf8(content)
        .unwrap()
        .contains("outcome_unknown: operation"));
}

#[tokio::test]
async fn timing_out_a_dispatched_side_effect_reports_outcome_unknown() {
    let dir = tempdir().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(RecordingModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "mutate-1",
            "hanging_mutation",
            json!({}),
        )]),
        ModelReply::text("handled"),
    ]));
    let mut tools = ToolRegistry::new();
    tools.register(HangingSideEffectTool::new(entered)).unwrap();
    let mut config = EngineConfig::new(dir.path());
    config.tool_timeout = Duration::from_millis(20);
    let engine = full_access_engine(config, model, tools);
    let (handle, mut events) = engine.submit("mutate".into()).await.unwrap();
    let mut reason = None;
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::ActionResult { error_reason, .. } => reason = error_reason,
            Event::Done { .. } => break,
            _ => {}
        }
    }
    assert_eq!(handle.status(), RunStatus::Done);
    assert_eq!(reason, Some(mako_core::ErrorReason::OutcomeUnknown));
}

#[tokio::test]
async fn continue_after_done_appends_run_two_and_replays_one_answer_exactly_once() {
    let dir = tempdir().unwrap();
    let model = Arc::new(RecordingModel::new(vec![
        ModelReply::text("first answer"),
        ModelReply::text("second answer"),
    ]));
    let engine = engine_with_echo(model.clone(), dir.path());

    let (handle, mut events) = engine.submit("first goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "first answer");
    let (handle, mut events) = engine.continue_task("second goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "second answer");

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let run_numbers: Vec<u32> = entries
        .iter()
        .filter_map(|entry| match entry.event {
            TaskEvent::RunStarted { run_number, .. } => Some(run_number),
            _ => None,
        })
        .collect();
    assert_eq!(run_numbers, vec![1, 2]);

    let calls = model.seen();
    let second_run = &calls[1];
    assert_eq!(
        second_run
            .iter()
            .filter(|message| {
                message.role == "assistant"
                    && message.text_content().as_deref() == Some("first answer")
            })
            .count(),
        1
    );
    let conversation: Vec<(String, String)> = second_run
        .iter()
        .filter(|message| message.role != "system")
        .map(|message| {
            (
                message.role.clone(),
                message.text_content().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        conversation,
        vec![
            ("user".into(), "first goal".into()),
            ("assistant".into(), "first answer".into()),
            ("user".into(), "second goal".into()),
        ]
    );

    let view = engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Done);
    assert_eq!(view.goal.as_deref(), Some("second goal"));
    assert_eq!(view.done.as_deref(), Some("second answer"));
}

#[tokio::test]
async fn continue_skips_an_empty_assistant_message_from_a_failed_run() {
    let dir = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        append_run_started(&mut line, 1, "first goal");
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: Vec::new(),
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Failed,
            reason: Some("empty response".into()),
        })
        .unwrap();
    }

    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("recovered")]));
    let engine = engine_with_echo(model.clone(), dir.path());
    let (handle, mut events) = engine.continue_task("second goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "recovered");

    let conversation: Vec<(String, String)> = model.seen()[0]
        .iter()
        .filter(|message| message.role != "system")
        .map(|message| {
            (
                message.role.clone(),
                message.text_content().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        conversation,
        vec![
            ("user".into(), "first goal".into()),
            ("user".into(), "second goal".into()),
        ]
    );
}

#[tokio::test]
async fn terminal_pending_is_synthesized_in_tool_call_order_without_rewriting_the_journal() {
    let dir = tempdir().unwrap();
    let detail = {
        let mut book = FsDetailBook::new(dir.path()).unwrap();
        book.put(DetailKind::FileRead, b"real first").unwrap()
    };
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        append_run_started(&mut line, 1, "old goal");
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![tool_call("c1"), tool_call("c2")],
        })
        .unwrap();
        line.append(TaskEvent::ToolResulted {
            turn_id: 1,
            call_id: "c1".into(),
            detail,
            is_error: false,
            partial: None,
        })
        .unwrap();
        line.append(TaskEvent::ConfirmationDecision {
            turn_id: 1,
            call_id: "c2".into(),
            decision: Decision::Reject,
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Cancelled,
            reason: Some("host cancelled".into()),
        })
        .unwrap();
    }

    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("after cancel")]));
    let engine = engine_with_echo(model.clone(), dir.path());
    let before_continue = engine.task_view().unwrap();
    assert_eq!(before_continue.status, RunStatus::Cancelled);
    assert_eq!(before_continue.pending_calls.len(), 1);
    let (handle, mut events) = engine.continue_task("new goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "after cancel");

    let first_call = &model.seen()[0];
    let assistant_index = first_call
        .iter()
        .position(|message| message.role == "assistant")
        .unwrap();
    assert_eq!(
        tool_texts_after(first_call, assistant_index),
        vec![
            ("c1".into(), "real first".into()),
            ("c2".into(), "user rejected".into()),
        ]
    );

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let second_start = entries
        .iter()
        .position(|entry| matches!(entry.event, TaskEvent::RunStarted { run_number: 2, .. }))
        .unwrap();
    let old_results = entries[..second_start]
        .iter()
        .filter(|entry| matches!(entry.event, TaskEvent::ToolResulted { .. }))
        .count();
    assert_eq!(
        old_results, 1,
        "read-side repair must not rewrite the old journal"
    );
    assert!(engine.task_view().unwrap().pending_calls.is_empty());
}

#[tokio::test]
async fn resume_does_not_synthesize_the_pending_batch_it_is_about_to_execute() {
    let dir = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let detail = {
        let mut book = FsDetailBook::new(dir.path()).unwrap();
        book.put(DetailKind::FileRead, b"already done").unwrap()
    };
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        append_run_started(&mut line, 1, "resume batch");
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![tool_call("c1"), tool_call("c2"), tool_call("c3")],
        })
        .unwrap();
        line.append(TaskEvent::ToolResulted {
            turn_id: 1,
            call_id: "c1".into(),
            detail,
            is_error: false,
            partial: None,
        })
        .unwrap();
    }

    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("resumed")]));
    let mut tools = ToolRegistry::new();
    tools.register(EchoTool::new(calls.clone())).unwrap();
    let engine = Engine::new(EngineConfig::new(dir.path()), model.clone(), tools).unwrap();
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "resumed");

    let first_call = &model.seen()[0];
    let assistant_index = first_call
        .iter()
        .position(|message| message.role == "assistant")
        .unwrap();
    let tools_seen = tool_texts_after(first_call, assistant_index);
    assert_eq!(tools_seen.len(), 3);
    assert_eq!(tools_seen[0], ("c1".into(), "already done".into()));
    assert_eq!(tools_seen[1], ("c2".into(), "echoed".into()));
    assert_eq!(tools_seen[2], ("c3".into(), "echoed".into()));
    assert!(!tools_seen
        .iter()
        .any(|(_, content)| content == "run ended before execution"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn seed_duplicate_call_runs(taskdir: &std::path::Path, missing_first: bool) {
    let mut book = FsDetailBook::new(taskdir).unwrap();
    let first_detail = book.put(DetailKind::FileRead, b"run one result").unwrap();
    let second_detail = book.put(DetailKind::FileRead, b"run two result").unwrap();
    let mut line = FsTaskLine::new(taskdir).unwrap();

    append_run_started(&mut line, 1, "run one");
    line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
    line.append(TaskEvent::AssistantAction {
        turn_id: 1,
        text: None,
        tool_calls: vec![tool_call("call_0")],
    })
    .unwrap();
    if !missing_first {
        line.append(TaskEvent::ToolResulted {
            turn_id: 1,
            call_id: "call_0".into(),
            detail: first_detail,
            is_error: false,
            partial: None,
        })
        .unwrap();
        line.append(TaskEvent::FinalAnswer {
            text: "answer one".into(),
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Done,
            reason: None,
        })
        .unwrap();
    } else {
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Cancelled,
            reason: None,
        })
        .unwrap();
    }

    append_run_started(&mut line, 2, "run two");
    line.append(TaskEvent::TurnStarted { turn_id: 2 }).unwrap();
    line.append(TaskEvent::AssistantAction {
        turn_id: 2,
        text: None,
        tool_calls: vec![tool_call("call_0")],
    })
    .unwrap();
    if missing_first {
        line.append(TaskEvent::ToolResulted {
            turn_id: 2,
            call_id: "call_0".into(),
            detail: second_detail,
            is_error: false,
            partial: None,
        })
        .unwrap();
        line.append(TaskEvent::FinalAnswer {
            text: "answer two".into(),
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Done,
            reason: None,
        })
        .unwrap();
    } else {
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Cancelled,
            reason: None,
        })
        .unwrap();
    }
}

async fn duplicate_call_tool_texts(missing_first: bool) -> Vec<String> {
    let dir = tempdir().unwrap();
    seed_duplicate_call_runs(dir.path(), missing_first);
    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("after")]));
    let engine = engine_with_echo(model.clone(), dir.path());
    let (handle, mut events) = engine
        .continue_task("after duplicate ids".into())
        .await
        .unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "after");

    model.seen()[0]
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message.role == "assistant"
                && message
                    .tool_calls
                    .first()
                    .is_some_and(|call| call.call_id == "call_0")
        })
        .map(|(index, _)| {
            let mut messages = tool_texts_after(&model.seen()[0], index);
            assert_eq!(messages.len(), 1);
            messages.remove(0).1
        })
        .collect()
}

#[tokio::test]
async fn missing_tool_results_are_scoped_by_turn_not_by_call_id_alone() {
    assert_eq!(
        duplicate_call_tool_texts(true).await,
        vec!["run ended before execution", "run two result"]
    );
    assert_eq!(
        duplicate_call_tool_texts(false).await,
        vec!["run one result", "run ended before execution"]
    );
}

#[tokio::test]
async fn failed_budget_exceeded_and_interrupted_runs_can_continue_with_pending_calls() {
    for status in [
        RunStatus::Failed,
        RunStatus::BudgetExceeded,
        RunStatus::Interrupted,
    ] {
        let dir = tempdir().unwrap();
        {
            let mut line = FsTaskLine::new(dir.path()).unwrap();
            append_run_started(&mut line, 1, "terminal goal");
            line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
            line.append(TaskEvent::AssistantAction {
                turn_id: 1,
                text: None,
                tool_calls: vec![tool_call("pending")],
            })
            .unwrap();
            line.append(TaskEvent::RunFinished {
                status,
                reason: Some("terminal".into()),
            })
            .unwrap();
        }

        let model = Arc::new(RecordingModel::new(vec![ModelReply::text("continued")]));
        let engine = engine_with_echo(model.clone(), dir.path());
        let (handle, mut events) = engine.continue_task("next".into()).await.unwrap();
        assert_eq!(wait_for_done(&handle, &mut events).await, "continued");

        let first_call = &model.seen()[0];
        assert!(first_call.iter().any(|message| {
            message.role == "tool"
                && message.tool_call_id.as_deref() == Some("pending")
                && message.text_content().as_deref() == Some("run ended before execution")
        }));
        assert_eq!(engine.task_view().unwrap().status, RunStatus::Done);
    }
}

#[tokio::test]
async fn continue_preflight_rejects_missing_history_blobs_without_appending_a_run() {
    let dir = tempdir().unwrap();
    let missing = FsDetailBook::key_for(b"missing image");
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "image goal".into(),
            images: vec![ImageSource::Blob {
                mime: "image/png".into(),
                detail: mako_core::DetailRef {
                    key: missing.clone(),
                    bytes: 13,
                    kind: DetailKind::Image,
                },
            }],
            run_number: 1,
            run_options: None,
        })
        .unwrap();
        line.append(TaskEvent::FinalAnswer {
            text: "done".into(),
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Done,
            reason: None,
        })
        .unwrap();
    }

    let model = Arc::new(RecordingModel::new(Vec::new()));
    let engine = engine_with_echo(model, dir.path());
    let error = match engine.continue_task("next".into()).await {
        Ok(_) => panic!("continue unexpectedly succeeded"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        EngineError::Load(LoadError::MissingImageBlob(key)) if key == missing
    ));

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.event, TaskEvent::RunStarted { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn final_answer_without_run_finished_is_continued_not_resumed() {
    let dir = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        append_run_started(&mut line, 1, "first goal");
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: Some("first answer".into()),
            tool_calls: Vec::new(),
        })
        .unwrap();
        line.append(TaskEvent::FinalAnswer {
            text: "first answer".into(),
        })
        .unwrap();
    }

    let model = Arc::new(RecordingModel::new(vec![ModelReply::text("second answer")]));
    let engine = engine_with_echo(model.clone(), dir.path());
    assert!(matches!(
        engine.resume().await,
        Err(EngineError::NotResumable(RunStatus::Done))
    ));
    let (handle, mut events) = engine.continue_task("second goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "second answer");

    let first_call = &model.seen()[0];
    assert_eq!(
        first_call
            .iter()
            .filter(|message| {
                message.role == "assistant"
                    && message.text_content().as_deref() == Some("first answer")
            })
            .count(),
        1
    );
    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.event, TaskEvent::RunStarted { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn continue_task_input_reuses_inline_image_normalization() {
    let dir = tempdir().unwrap();
    let model = Arc::new(RecordingModel::new(vec![
        ModelReply::text("first"),
        ModelReply::text("second"),
    ]));
    let engine = engine_with_echo(model.clone(), dir.path());
    let (handle, mut events) = engine.submit("first".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "first");

    let image_bytes = b"second image";
    let input = TaskInput {
        goal: "second with image".into(),
        images: vec![ImageSource::Inline {
            mime: "image/png".into(),
            base64: STANDARD.encode(image_bytes),
        }],
    };
    let (handle, mut events) = engine.continue_task_input(input).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "second");

    let second_call = &model.seen()[1];
    let last_user = second_call
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .unwrap();
    let expected = format!("data:image/png;base64,{}", STANDARD.encode(image_bytes));
    assert!(matches!(
        &last_user.content[1],
        ContentBlock::Image(ImageSource::Url(url)) if url == &expected
    ));

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let second_start = entries
        .iter()
        .find(|entry| matches!(entry.event, TaskEvent::RunStarted { run_number: 2, .. }))
        .unwrap();
    match &second_start.event {
        TaskEvent::RunStarted { images, .. } => {
            assert!(matches!(images.as_slice(), [ImageSource::Blob { .. }]))
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn multi_turn_export_load_keeps_all_runs_and_their_history() {
    let source = tempdir().unwrap();
    let model = Arc::new(RecordingModel::new(vec![
        ModelReply::calls(vec![tool_call("first-call")]),
        ModelReply::text("first answer"),
        ModelReply::text("second answer"),
    ]));
    let engine = engine_with_echo(model, source.path());
    let (handle, mut events) = engine.submit("first goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "first answer");
    let (handle, mut events) = engine.continue_task("second goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "second answer");
    let source_conversation = engine.conversation(0, 1_000).unwrap();
    let envelope = handle.export(None).await.unwrap();

    let target = tempdir().unwrap();
    let loaded_model = Arc::new(RecordingModel::new(vec![ModelReply::text("third answer")]));
    let mut tools = ToolRegistry::new();
    tools
        .register(EchoTool::new(Arc::new(AtomicUsize::new(0))))
        .unwrap();
    let loaded = Engine::load(
        EngineConfig::new(target.path().join("loaded")),
        loaded_model.clone(),
        tools,
        &envelope,
    )
    .unwrap();
    let view = loaded.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Done);
    assert_eq!(view.goal.as_deref(), Some("second goal"));
    assert_eq!(view.actions.len(), 1);
    assert_eq!(loaded.conversation(0, 1_000).unwrap(), source_conversation);

    let (handle, mut events) = loaded.continue_task("third goal".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "third answer");
    let history = &loaded_model.seen()[0];
    let texts: Vec<String> = history
        .iter()
        .filter_map(|message| message.text_content())
        .collect();
    assert!(texts.contains(&"first goal".into()));
    assert!(texts.contains(&"echoed".into()));
    assert!(texts.contains(&"first answer".into()));
    assert!(texts.contains(&"second goal".into()));
    assert!(texts.contains(&"second answer".into()));
    assert!(texts.contains(&"third goal".into()));
}

#[tokio::test]
async fn turn_budget_is_counted_per_run_not_across_the_whole_task() {
    let dir = tempdir().unwrap();
    let model = Arc::new(RecordingModel::new(vec![
        ModelReply::calls(vec![tool_call("first-tool")]),
        ModelReply::text("first done"),
        ModelReply::calls(vec![tool_call("second-tool")]),
        ModelReply::text("second done"),
    ]));
    let engine = engine_with_echo_and_turns(model, dir.path(), 2);
    let (handle, mut events) = engine.submit("first".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "first done");
    let (handle, mut events) = engine.continue_task("second".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "second done");

    let view = engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Done);
    assert_eq!(view.actions.len(), 2);
}

#[tokio::test]
async fn finalize_closes_pending_calls_before_writing_a_cancelled_run_finished() {
    let dir = tempdir().unwrap();
    let model = Arc::new(RecordingModel::new(vec![ModelReply {
        text: None,
        tool_calls: vec![ToolCall::new(
            "write-call",
            "write_file",
            json!({"path": "never.txt", "content": "never"}),
        )],
    }]));
    let config = EngineConfig::new(dir.path());
    let mut tools = ToolRegistry::new();
    tools.register(SideEffectTool::new("write_file")).unwrap();
    let engine = Engine::new(config, model.clone(), tools).unwrap();
    let (handle, mut events) = engine.submit("write".into()).await.unwrap();

    while let Some(envelope) = events.recv().await {
        if matches!(envelope.event, Event::NeedConfirm { .. }) {
            handle.cancel().await.unwrap();
            break;
        }
    }
    while let Some(envelope) = events.recv().await {
        if matches!(envelope.event, Event::Error { .. }) {
            break;
        }
    }

    let view = engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Cancelled);
    assert!(view.pending_calls.is_empty());
    assert!(view.actions.iter().any(|action| {
        action.call_id == "write-call" && action.detail.kind == DetailKind::ToolError
    }));

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let finished = entries
        .iter()
        .position(|entry| {
            matches!(
                entry.event,
                TaskEvent::RunFinished {
                    status: RunStatus::Cancelled,
                    ..
                }
            )
        })
        .unwrap();
    assert!(matches!(
        entries[finished - 1].event,
        TaskEvent::ToolResulted { .. }
    ));

    let (handle, mut events) = engine.continue_task("after cancel".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "done");

    let continued_view = &model.seen()[1];
    let repaired_tools: Vec<&Message> = continued_view
        .iter()
        .filter(|message| {
            message.role == "tool" && message.tool_call_id.as_deref() == Some("write-call")
        })
        .collect();
    assert_eq!(repaired_tools.len(), 1);
    assert_eq!(
        repaired_tools[0].text_content().as_deref(),
        Some("run ended before execution")
    );
}
