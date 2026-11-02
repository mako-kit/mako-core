use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use mako_core::capability::mcp::{McpConnection, McpTransport};
use mako_core::capability::McpError;
use mako_core::model::{Message, ModelClient, ModelError, ModelReply, ToolCall};
use mako_core::taskmemo::detailbook::{DetailBook, FsDetailBook};
use mako_core::taskmemo::taskline::{FsTaskLine, TaskEvent, TaskLine};
use mako_core::{
    assemble_with, ApprovalMode, CapabilitySpec, ContentBlock, Decision, Engine, EngineConfig,
    ErrorReason, Event, ImageError, ImageSource, McpConnector, McpServerSpec, RunStatus, TaskInput,
    Tool, ToolEffect, ToolExecution, ToolOutput, ToolRegistry, ToolSpec,
};
use serde_json::{json, Value};
use tempfile::tempdir;

struct SlowModel;

#[async_trait]
impl ModelClient for SlowModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        Ok(ModelReply::text("too late"))
    }
}

struct AlwaysCallModel;

#[async_trait]
impl ModelClient for AlwaysCallModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        Ok(ModelReply::calls(vec![ToolCall::new(
            "c1",
            "missing",
            json!({}),
        )]))
    }
}

struct ScriptModel {
    replies: Mutex<VecDeque<ModelReply>>,
    seen: Mutex<Vec<Vec<Message>>>,
}

struct EmptyModel;

#[async_trait]
impl ModelClient for EmptyModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        Ok(ModelReply {
            text: None,
            tool_calls: Vec::new(),
        })
    }
}

struct CountingTool {
    spec: ToolSpec,
    calls: Arc<AtomicUsize>,
}

impl CountingTool {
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
impl Tool for CountingTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn execution(&self) -> ToolExecution {
        ToolExecution::InProcess
    }

    async fn execute(&self, _args: Value) -> Result<ToolOutput, mako_core::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::success(
            mako_core::DetailKind::FileRead,
            b"counted".to_vec(),
            "counted",
        ))
    }
}

impl ScriptModel {
    fn new(replies: Vec<ModelReply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ModelClient for ScriptModel {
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
}

impl EchoTool {
    fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "echo".into(),
                description: "echo".into(),
                parameters: json!({"type": "object"}),
                idempotent: true,
            },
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

    async fn execute(&self, _args: Value) -> Result<ToolOutput, mako_core::ToolError> {
        Ok(ToolOutput::success(
            mako_core::DetailKind::FileRead,
            b"hello".to_vec(),
            "echoed",
        ))
    }
}

struct FailingTool {
    spec: ToolSpec,
}

impl FailingTool {
    fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "failing".into(),
                description: "always fails".into(),
                parameters: json!({"type": "object"}),
                idempotent: true,
            },
        }
    }
}

#[async_trait]
impl Tool for FailingTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn execution(&self) -> ToolExecution {
        ToolExecution::InProcess
    }

    async fn execute(&self, _args: Value) -> Result<ToolOutput, mako_core::ToolError> {
        Err(mako_core::ToolError::failed("failing", "boom"))
    }
}

fn engine_with(model: Arc<ScriptModel>, taskdir: &std::path::Path) -> Engine {
    let mut tools = ToolRegistry::new();
    tools.register(EchoTool::new()).unwrap();
    Engine::new(EngineConfig::new(taskdir), model, tools).unwrap()
}

fn builtin_engine(
    model: Arc<dyn ModelClient>,
    root: &std::path::Path,
    workspace: &std::path::Path,
) -> Engine {
    let mut config = EngineConfig::new(root.join("task")).with_workspace_root(workspace);
    config.worker_path = Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_mako-worker")));
    config.profile.host_sandbox = mako_core::HostSandbox::Delegated;
    let tools = mako_core::default_registry(&config.tool_config()).unwrap();
    Engine::new(config, model, tools).unwrap()
}

#[cfg(unix)]
fn fake_success_worker(root: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = root.join("mako-worker-fake");
    let response = json!({
        "protocol_version": 1,
        "worker_version": env!("CARGO_PKG_VERSION"),
        "outcome": {
            "status": "ok",
            "content_base64": "",
            "kind": "generic",
            "is_error": false,
            "summary": "fake worker",
            "metadata": null
        }
    });
    std::fs::write(
        &path,
        format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n", response),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    path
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

#[tokio::test]
async fn tool_result_is_injected_into_the_next_model_view() {
    let dir = tempdir().unwrap();
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply {
            text: Some("calling echo".into()),
            tool_calls: vec![ToolCall::new("c1", "echo", json!({}))],
        },
        ModelReply::text("done"),
    ]));
    let engine = engine_with(model.clone(), dir.path());
    let (handle, mut events) = engine.submit("use echo".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "done");

    let seen = model.seen.lock().unwrap();
    assert!(seen.len() >= 2);
    assert!(seen[1].iter().any(|message| {
        message.role.as_str() == "tool"
            && message.tool_call_id.as_deref() == Some("c1")
            && message.text_content().as_deref() == Some("hello")
    }));
}

#[tokio::test]
async fn read_file_smoke_injects_the_file_content_into_the_next_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("notes.txt"), "alpha").unwrap();
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply {
            text: None,
            tool_calls: vec![ToolCall::new(
                "read_1",
                "read_file",
                json!({"path": "notes.txt"}),
            )],
        },
        ModelReply::text("summarized"),
    ]));
    let engine = builtin_engine(model.clone(), dir.path(), &workspace);
    let (handle, mut events) = engine.submit("read notes".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "summarized");

    let seen = model.seen.lock().unwrap();
    assert!(seen[1].iter().any(|message| {
        message.role == "tool"
            && message.tool_call_id.as_deref() == Some("read_1")
            && message.text_content().as_deref() == Some("alpha")
    }));
    let view = engine.task_view().unwrap();
    assert!(view
        .actions
        .iter()
        .any(|action| action.call_id == "read_1" && !action.is_error));
}

#[tokio::test]
async fn exported_taskmemo_can_be_loaded_into_a_fresh_engine() {
    let source = tempdir().unwrap();
    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("hello")]));
    let engine = engine_with(model.clone(), source.path());
    let (handle, mut events) = engine.submit("hello".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "hello");
    let envelope = handle.export(None).await.unwrap();

    let target = tempdir().unwrap();
    let target_engine = Engine::load(
        EngineConfig::new(target.path()),
        model,
        {
            let mut tools = ToolRegistry::new();
            tools.register(EchoTool::new()).unwrap();
            tools
        },
        &envelope,
    )
    .unwrap();
    let view = target_engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Done);
    assert_eq!(view.done.as_deref(), Some("hello"));
}

struct FakeMcpTransport;

#[async_trait]
impl McpTransport for FakeMcpTransport {
    async fn request(&self, method: &str, _params: Value) -> Result<Value, McpError> {
        match method {
            "initialize" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": [{
                    "name": "echo",
                    "description": "echo back the input",
                    "inputSchema": {"type": "object"}
                }]
            })),
            "tools/call" => Ok(json!({
                "content": [{"type": "text", "text": "mcp-result"}]
            })),
            other => Err(McpError::Protocol(format!("unexpected method `{other}`"))),
        }
    }
}

struct FakeConnector;

#[async_trait]
impl McpConnector for FakeConnector {
    async fn connect(
        &self,
        server: &str,
        _spec: &McpServerSpec,
    ) -> Result<Arc<McpConnection>, McpError> {
        Ok(Arc::new(
            McpConnection::connect(server, Arc::new(FakeMcpTransport)).await?,
        ))
    }
}

#[tokio::test]
async fn mcp_tool_runs_in_process_with_approval_and_leaves_a_clean_journal() {
    let dir = tempdir().unwrap();
    let taskdir = dir.path().join("task");
    let workspace = dir.path().join("workspace");
    let skill_dir = dir.path().join("skill");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("skill.json"),
        json!({
            "name": "mcp-only",
            "instructions": "Use the demo echo tool.",
            "allowed_tools": ["mcp__demo__echo"]
        })
        .to_string(),
    )
    .unwrap();

    let mut config = EngineConfig::new(&taskdir).with_workspace_root(&workspace);
    // If the MCP adapter were routed through the confined worker this path
    // would fail the run; in-process execution must not need it.
    config.worker_path = Some(dir.path().join("missing-mako-worker"));
    let base = mako_core::default_registry(&config.tool_config()).unwrap();
    let assembled = assemble_with(
        base,
        Some(config.system_prompt.clone()),
        CapabilitySpec {
            mcp_servers: vec![("demo".into(), McpServerSpec::new("fake-server"))],
            skill_dir: Some(skill_dir),
        },
        &FakeConnector,
    )
    .await
    .unwrap();

    assert!(assembled.registry.contains("mcp__demo__echo"));
    assert!(!assembled.registry.contains("read_file"));
    assert_eq!(assembled.connections().len(), 1);
    let prompt = assembled.system_prompt.as_deref().unwrap();
    assert!(prompt.contains("Use the demo echo tool."));

    let (registry, system_prompt, connections) = assembled.into_parts();
    config.system_prompt = system_prompt.unwrap();

    let model = Arc::new(ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "m1",
            "mcp__demo__echo",
            json!({"text": "hi"}),
        )]),
        ModelReply::text("finished"),
    ]));
    let engine = Engine::new(config, model, registry).unwrap();
    let (handle, mut events) = engine.submit("use mcp".into()).await.unwrap();

    let mut saw_confirm = false;
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::NeedConfirm { call_id, .. } => {
                saw_confirm = true;
                handle.decide(&call_id, Decision::Approve).await.unwrap();
            }
            Event::Done { .. } => break,
            _ => {}
        }
    }

    assert!(saw_confirm, "MCP tools must pass the approval layer");
    let view = engine.task_view().unwrap();
    let action = view
        .actions
        .iter()
        .find(|action| action.call_id == "m1")
        .unwrap();
    assert!(!action.is_error);

    let journal = std::fs::read_to_string(taskdir.join("taskline.jsonl")).unwrap();
    assert!(journal.contains("mcp__demo__echo"));
    for leaked in ["transport", "endpoint", "connection"] {
        assert!(
            !journal.contains(leaked),
            "journal leaked `{leaked}`: {journal}"
        );
    }

    drop(connections);
}

#[tokio::test]
async fn journaled_reject_without_result_is_materialized_on_resume() {
    let dir = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-old".into(),
            goal: "write".into(),
            images: Vec::new(),
            run_number: 1,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![ToolCall::new("c1", "echo", json!({}))],
        })
        .unwrap();
        line.append(TaskEvent::ConfirmationDecision {
            turn_id: 1,
            call_id: "c1".into(),
            decision: Decision::Reject,
        })
        .unwrap();
    }

    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("completed")]));
    let engine = engine_with(model, dir.path());
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "completed");

    let view = engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Done);
    assert!(view.actions.iter().any(|action| {
        action.call_id == "c1" && action.detail.kind == mako_core::DetailKind::Rejected
    }));
    let book = FsDetailBook::new(dir.path()).unwrap();
    let rejected = view
        .actions
        .iter()
        .find(|action| action.call_id == "c1")
        .unwrap();
    assert_eq!(
        book.get(&rejected.detail.key).unwrap(),
        b"user rejected".to_vec()
    );
}

#[tokio::test]
async fn cancellation_finishes_the_journaled_run() {
    let dir = tempdir().unwrap();
    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        Arc::new(SlowModel),
        ToolRegistry::new(),
    )
    .unwrap();
    let (handle, mut events) = engine.submit("wait".into()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    handle.cancel().await.unwrap();

    let reason = loop {
        match events.recv().await {
            Some(envelope) => {
                if let Event::Error { reason, .. } = envelope.event {
                    break reason;
                }
            }
            None => panic!("event stream ended without an error"),
        }
    };
    assert_eq!(reason, ErrorReason::Cancelled);
    assert_eq!(handle.status(), RunStatus::Cancelled);
    assert_eq!(engine.task_view().unwrap().status, RunStatus::Cancelled);
}

#[tokio::test]
async fn tool_failure_reports_tool_failed_reason() {
    let dir = tempdir().unwrap();
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new("c1", "failing", json!({}))]),
        ModelReply::text("done"),
    ]));
    let mut tools = ToolRegistry::new();
    tools.register(FailingTool::new()).unwrap();
    let engine = Engine::new(EngineConfig::new(dir.path()), model, tools).unwrap();
    let (_handle, mut events) = engine.submit("go".into()).await.unwrap();

    let mut reason = None;
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::ActionResult {
                call_id,
                error_reason,
                ..
            } if call_id == "c1" => reason = error_reason,
            Event::Done { .. } => break,
            _ => {}
        }
    }
    assert_eq!(reason, Some(ErrorReason::ToolFailed));
}

#[tokio::test]
async fn missing_worker_reports_worker_missing_reason() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "c1",
            "write_file",
            json!({"path": "x.txt", "content": "x"}),
        )]),
        ModelReply::text("done"),
    ]));
    let mut config = EngineConfig::new(dir.path().join("task")).with_workspace_root(&workspace);
    config.worker_path = Some(dir.path().join("missing-worker"));
    config.profile.host_sandbox = mako_core::HostSandbox::Delegated;
    config.profile.approval_mode = ApprovalMode::FullAccess;
    let tools = mako_core::default_registry(&config.tool_config()).unwrap();
    let engine = Engine::new(config, model, tools).unwrap();
    let (_handle, mut events) = engine.submit("go".into()).await.unwrap();

    let mut reason = None;
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::ActionResult {
                call_id,
                error_reason,
                ..
            } if call_id == "c1" => reason = error_reason,
            Event::Done { .. } => break,
            _ => {}
        }
    }
    assert_eq!(reason, Some(ErrorReason::WorkerMissing));
}

#[tokio::test]
async fn max_turns_is_recorded_as_budget_exceeded() {
    let dir = tempdir().unwrap();
    let mut config = EngineConfig::new(dir.path());
    config.max_turns = 1;
    let engine = Engine::new(config, Arc::new(AlwaysCallModel), ToolRegistry::new()).unwrap();
    let (handle, mut events) = engine.submit("loop".into()).await.unwrap();

    while let Some(envelope) = events.recv().await {
        if matches!(envelope.event, Event::Error { .. }) {
            break;
        }
    }
    assert_eq!(handle.status(), RunStatus::BudgetExceeded);
    assert_eq!(
        engine.task_view().unwrap().status,
        RunStatus::BudgetExceeded
    );
}

#[tokio::test]
async fn empty_model_response_fails_instead_of_finishing_empty() {
    let dir = tempdir().unwrap();
    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        Arc::new(EmptyModel),
        ToolRegistry::new(),
    )
    .unwrap();
    let (handle, mut events) = engine.submit("say nothing".into()).await.unwrap();

    while let Some(envelope) = events.recv().await {
        if matches!(envelope.event, Event::Error { .. }) {
            break;
        }
    }
    assert_eq!(handle.status(), RunStatus::Failed);
    assert_eq!(engine.task_view().unwrap().status, RunStatus::Failed);
    assert!(engine.task_view().unwrap().done.is_none());
}

#[tokio::test]
async fn rejecting_a_write_leaves_the_workspace_unchanged_and_continues() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply {
            text: Some("write it".into()),
            tool_calls: vec![ToolCall::new(
                "c1",
                "write_file",
                json!({"path": "out.txt", "content": "changed"}),
            )],
        },
        ModelReply::text("continued after rejection"),
    ]));
    let engine = builtin_engine(model.clone(), dir.path(), &workspace);
    let (handle, mut events) = engine.submit("write".into()).await.unwrap();

    let mut saw_confirm = false;
    let mut answer = None;
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::NeedConfirm { call_id, .. } => {
                saw_confirm = true;
                handle.decide(&call_id, Decision::Reject).await.unwrap();
            }
            Event::Done { answer: done, .. } => {
                answer = Some(done);
                break;
            }
            _ => {}
        }
    }

    assert!(saw_confirm);
    assert_eq!(answer.as_deref(), Some("continued after rejection"));
    assert!(!workspace.join("out.txt").exists());
    let view = engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Done);
    assert!(view.actions.iter().any(|action| {
        action.call_id == "c1"
            && action.is_error
            && action.detail.kind == mako_core::DetailKind::Rejected
    }));
}

#[tokio::test]
async fn approving_a_write_executes_the_real_tool() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply {
            text: None,
            tool_calls: vec![ToolCall::new(
                "c1",
                "write_file",
                json!({"path": "nested/out.txt", "content": "hello"}),
            )],
        },
        ModelReply::text("written"),
    ]));
    let engine = builtin_engine(model, dir.path(), &workspace);
    let (handle, mut events) = engine.submit("write".into()).await.unwrap();

    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::NeedConfirm { call_id, .. } => {
                handle.decide(&call_id, Decision::Approve).await.unwrap();
            }
            Event::Done { .. } => break,
            _ => {}
        }
    }

    assert_eq!(
        std::fs::read_to_string(workspace.join("nested/out.txt")).unwrap(),
        "hello"
    );
    let view = engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Done);
    assert!(view
        .actions
        .iter()
        .any(|action| action.call_id == "c1" && !action.is_error));
}

#[cfg(unix)]
#[tokio::test]
async fn escape_hatch_is_audited_between_decision_and_result() {
    for decision in [Decision::Approve, Decision::Reject] {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let taskdir = dir.path().join("task");
        let model = Arc::new(ScriptModel::new(vec![
            ModelReply {
                text: None,
                tool_calls: vec![ToolCall::new(
                    "c1",
                    "write_file",
                    json!({"path": "out.txt", "content": "hello"}),
                )],
            },
            ModelReply::text("finished"),
        ]));
        let mut config = EngineConfig::new(&taskdir).with_workspace_root(&workspace);
        config.worker_path = Some(fake_success_worker(dir.path()));
        config.profile.escape_hatch_tools = vec!["write_file".into()];
        let tools = mako_core::default_registry(&config.tool_config()).unwrap();
        let engine = Engine::new(config, model, tools).unwrap();
        let (handle, mut events) = engine.submit("write".into()).await.unwrap();
        while let Some(envelope) = events.recv().await {
            match envelope.event {
                Event::NeedConfirm { call_id, .. } => {
                    handle.decide(&call_id, decision).await.unwrap();
                }
                Event::Done { .. } => break,
                _ => {}
            }
        }

        let entries = FsTaskLine::new(&taskdir).unwrap().replay().unwrap();
        let decision_pos = entries
            .iter()
            .position(|entry| {
                matches!(&entry.event, TaskEvent::ConfirmationDecision { call_id, .. } if call_id == "c1")
            })
            .unwrap();
        let escape_pos = entries
            .iter()
            .position(|entry| {
                matches!(&entry.event, TaskEvent::EscapeHatchUsed { call_id, .. } if call_id == "c1")
            })
            .unwrap();
        let result_pos = entries
            .iter()
            .position(|entry| {
                matches!(&entry.event, TaskEvent::ToolResulted { call_id, .. } if call_id == "c1")
            })
            .unwrap();
        assert!(decision_pos < escape_pos && escape_pos < result_pos);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(&entry.event, TaskEvent::EscapeHatchUsed { call_id, .. } if call_id == "c1"))
                .count(),
            1
        );
        let result_is_error = entries.iter().find_map(|entry| match &entry.event {
            TaskEvent::ToolResulted {
                call_id, is_error, ..
            } if call_id == "c1" => Some(*is_error),
            _ => None,
        });
        assert_eq!(result_is_error, Some(decision == Decision::Reject));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn on_request_remembers_write_but_asks_for_each_shell() {
    let dir = tempdir().unwrap();
    let taskdir = dir.path().join("task");
    let workspace = dir.path().join("workspace");
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "w1",
            "write_file",
            json!({"path": "a.txt", "content": "a"}),
        )]),
        ModelReply::calls(vec![ToolCall::new(
            "w2",
            "write_file",
            json!({"path": "b.txt", "content": "b"}),
        )]),
        ModelReply::calls(vec![ToolCall::new(
            "s1",
            "shell",
            json!({"command": "true"}),
        )]),
        ModelReply::calls(vec![ToolCall::new(
            "s2",
            "shell",
            json!({"command": "true"}),
        )]),
        ModelReply::text("done"),
    ]));
    let mut config = EngineConfig::new(&taskdir).with_workspace_root(&workspace);
    config.worker_path = Some(fake_success_worker(dir.path()));
    config.profile.host_sandbox = mako_core::HostSandbox::Delegated;
    let tools = mako_core::default_registry(&config.tool_config()).unwrap();
    let engine = Engine::new(config, model, tools).unwrap();
    let (handle, mut events) = engine.submit("run".into()).await.unwrap();
    let mut confirmations = 0;
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::NeedConfirm { call_id, .. } => {
                confirmations += 1;
                handle.decide(&call_id, Decision::Approve).await.unwrap();
            }
            Event::Done { .. } => break,
            _ => {}
        }
    }
    assert_eq!(confirmations, 3);
    let view = engine.task_view().unwrap();
    assert_eq!(view.actions.len(), 4);
    assert!(view.actions.iter().all(|action| !action.is_error));
}

#[tokio::test]
async fn read_only_mode_rejects_side_effects_and_journals_the_result() {
    let dir = tempdir().unwrap();
    let taskdir = dir.path().join("task");
    let workspace = dir.path().join("workspace");
    let model = Arc::new(ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "c1",
            "write_file",
            json!({"path": "out.txt", "content": "no"}),
        )]),
        ModelReply::text("finished"),
    ]));
    let mut config = EngineConfig::new(&taskdir).with_workspace_root(&workspace);
    config.profile.approval_mode = mako_core::ApprovalMode::ReadOnly;
    let tools = mako_core::default_registry(&config.tool_config()).unwrap();
    let engine = Engine::new(config, model, tools).unwrap();
    let (_handle, mut events) = engine.submit("write".into()).await.unwrap();
    let mut rejected = false;
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::NeedConfirm { .. } => panic!("read-only mode must not ask"),
            Event::ActionResult {
                is_error, summary, ..
            } if summary == "user rejected" => {
                assert!(is_error);
                rejected = true;
            }
            Event::Done { .. } => break,
            _ => {}
        }
    }
    assert!(rejected);
    assert!(!workspace.join("out.txt").exists());
    assert!(engine.task_view().unwrap().actions.iter().any(|action| {
        action.call_id == "c1" && action.detail.kind == mako_core::DetailKind::Rejected
    }));
}

#[tokio::test]
async fn cancel_while_waiting_for_confirmation_finishes_the_run() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let model = Arc::new(ScriptModel::new(vec![ModelReply {
        text: None,
        tool_calls: vec![ToolCall::new(
            "c1",
            "write_file",
            json!({"path": "out.txt", "content": "never"}),
        )],
    }]));
    let engine = builtin_engine(model, dir.path(), &workspace);
    let (handle, mut events) = engine.submit("write".into()).await.unwrap();

    while let Some(envelope) = events.recv().await {
        if let Event::NeedConfirm { .. } = envelope.event {
            handle.cancel().await.unwrap();
            break;
        }
    }
    while let Some(envelope) = events.recv().await {
        if matches!(envelope.event, Event::Error { .. }) {
            break;
        }
    }

    assert_eq!(handle.status(), RunStatus::Cancelled);
    assert_eq!(engine.task_view().unwrap().status, RunStatus::Cancelled);
    assert!(!workspace.join("out.txt").exists());
}

#[tokio::test]
async fn confirmation_timeout_marks_the_run_interrupted() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let model = Arc::new(ScriptModel::new(vec![ModelReply {
        text: None,
        tool_calls: vec![ToolCall::new(
            "c1",
            "write_file",
            json!({"path": "out.txt", "content": "never"}),
        )],
    }]));
    let mut config =
        EngineConfig::new(dir.path().join("task")).with_workspace_root(workspace.clone());
    config.decision_timeout = std::time::Duration::from_millis(25);
    let tools = mako_core::default_registry(&config.tool_config()).unwrap();
    let engine = Engine::new(config, model, tools).unwrap();
    let (handle, mut events) = engine.submit("write".into()).await.unwrap();

    while let Some(envelope) = events.recv().await {
        if matches!(envelope.event, Event::Error { .. }) {
            break;
        }
    }

    assert_eq!(handle.status(), RunStatus::Interrupted);
    let view = engine.task_view().unwrap();
    assert_eq!(view.status, RunStatus::Interrupted);
    assert!(view.pending_calls.is_empty());
    assert!(view.actions.iter().any(|action| {
        action.call_id == "c1" && action.detail.kind == mako_core::DetailKind::ToolError
    }));
    assert!(matches!(
        engine.resume().await,
        Err(mako_core::EngineError::NotResumable(RunStatus::Interrupted))
    ));
}

#[tokio::test]
async fn resume_does_not_replay_a_completed_tool_call() {
    let dir = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let detail = {
        let mut book = FsDetailBook::new(dir.path()).unwrap();
        book.put(mako_core::DetailKind::FileRead, b"already done")
            .unwrap()
    };
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "continue".into(),
            images: Vec::new(),
            run_number: 1,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![ToolCall::new("c1", "echo", json!({}))],
        })
        .unwrap();
        line.append(TaskEvent::ToolResulted {
            turn_id: 1,
            call_id: "c1".into(),
            detail,
            is_error: false,
        })
        .unwrap();
    }

    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("resumed")]));
    let mut tools = ToolRegistry::new();
    tools.register(CountingTool::new(calls.clone())).unwrap();
    let engine = Engine::new(EngineConfig::new(dir.path()), model, tools).unwrap();
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "resumed");

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(engine.task_view().unwrap().actions.len(), 1);
}

#[tokio::test]
async fn resume_executes_only_the_remaining_calls_from_a_crashed_batch() {
    let dir = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let detail = {
        let mut book = FsDetailBook::new(dir.path()).unwrap();
        book.put(mako_core::DetailKind::FileRead, b"first").unwrap()
    };
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "continue batch".into(),
            images: Vec::new(),
            run_number: 1,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![
                ToolCall::new("c1", "echo", json!({})),
                ToolCall::new("c2", "echo", json!({})),
                ToolCall::new("c3", "echo", json!({})),
            ],
        })
        .unwrap();
        line.append(TaskEvent::ToolResulted {
            turn_id: 1,
            call_id: "c1".into(),
            detail,
            is_error: false,
        })
        .unwrap();
    }

    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("batch complete")]));
    let mut tools = ToolRegistry::new();
    tools.register(CountingTool::new(calls.clone())).unwrap();
    let engine = Engine::new(EngineConfig::new(dir.path()), model, tools).unwrap();
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "batch complete");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let view = engine.task_view().unwrap();
    assert!(view.actions.iter().any(|action| action.call_id == "c1"));
    assert!(view.actions.iter().any(|action| action.call_id == "c2"));
    assert!(view.actions.iter().any(|action| action.call_id == "c3"));
}

#[tokio::test]
async fn submit_rejects_a_second_goal_for_the_same_task() {
    let dir = tempdir().unwrap();
    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("done")]));
    let engine = engine_with(model, dir.path());
    let (handle, mut events) = engine.submit("first".into()).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "done");

    assert!(matches!(
        engine.submit("second".into()).await,
        Err(mako_core::EngineError::TaskAlreadyStarted)
    ));
}

#[tokio::test]
async fn taskmemo_can_handoff_a_running_task_to_another_model() {
    let source = tempdir().unwrap();
    let mut line = FsTaskLine::new(source.path()).unwrap();
    let mut book = FsDetailBook::new(source.path()).unwrap();
    let detail = book
        .put(mako_core::DetailKind::FileRead, b"handoff context")
        .unwrap();
    line.append(TaskEvent::RunStarted {
        run_id: "run-a".into(),
        goal: "handoff".into(),
        images: Vec::new(),
        run_number: 1,
    })
    .unwrap();
    line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
    line.append(TaskEvent::AssistantAction {
        turn_id: 1,
        text: Some("model A read the file".into()),
        tool_calls: vec![ToolCall::new("c1", "echo", json!({}))],
    })
    .unwrap();
    line.append(TaskEvent::ToolResulted {
        turn_id: 1,
        call_id: "c1".into(),
        detail,
        is_error: false,
    })
    .unwrap();
    let envelope = mako_core::export_taskmemo(&line, &book, None).unwrap();
    let json = envelope.to_json().unwrap();

    let target = tempdir().unwrap();
    let target_taskdir = target.path().join("loaded");
    let model_b = Arc::new(ScriptModel::new(vec![ModelReply::text("from model B")]));
    let engine = Engine::load_json(
        EngineConfig::new(target_taskdir),
        model_b,
        ToolRegistry::new(),
        &json,
    )
    .unwrap();
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "from model B");
    assert_eq!(engine.task_view().unwrap().status, RunStatus::Done);
}

#[tokio::test]
async fn inline_image_is_stored_and_resolved_to_a_data_url() {
    let dir = tempdir().unwrap();
    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("seen")]));
    let engine = engine_with(model.clone(), dir.path());
    let image_bytes = b"image-bytes";
    let inline = STANDARD.encode(image_bytes);

    let input = TaskInput {
        goal: "look at this".into(),
        images: vec![ImageSource::Inline {
            mime: "image/png".into(),
            base64: inline.clone(),
        }],
    };
    let (handle, mut events) = engine.submit_input(input).await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "seen");

    let seen = model.seen.lock().unwrap();
    let user = seen[0]
        .iter()
        .find(|message| message.role == "user")
        .unwrap();
    assert_eq!(user.text_content().as_deref(), Some("look at this"));
    let expected = format!("data:image/png;base64,{inline}");
    assert!(matches!(
        &user.content[1],
        ContentBlock::Image(ImageSource::Url(url)) if url == &expected
    ));
    drop(seen);

    let entries = FsTaskLine::new(dir.path()).unwrap().replay().unwrap();
    let images = entries
        .iter()
        .find_map(|entry| match &entry.event {
            TaskEvent::RunStarted { images, .. } => Some(images),
            _ => None,
        })
        .unwrap();
    assert_eq!(images.len(), 1);
    let detail = match &images[0] {
        ImageSource::Blob { mime, detail } => {
            assert_eq!(mime, "image/png");
            assert_eq!(detail.kind, mako_core::DetailKind::Image);
            detail.clone()
        }
        other => panic!("expected a Blob in the journal, got {other:?}"),
    };

    let journal_json = serde_json::to_string(&entries).unwrap();
    assert!(!journal_json.contains(&inline));
    assert!(!journal_json.contains("Inline"));

    let book = FsDetailBook::new(dir.path()).unwrap();
    assert_eq!(book.get(&detail.key).unwrap(), image_bytes.to_vec());
}

#[tokio::test]
async fn host_input_rejects_blobs_and_data_urls() {
    let dir = tempdir().unwrap();
    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("should not run")]));
    let engine = engine_with(model, dir.path());

    let blob = TaskInput {
        goal: "blob".into(),
        images: vec![ImageSource::Blob {
            mime: "image/png".into(),
            detail: mako_core::DetailRef {
                key: "a".repeat(64),
                bytes: 1,
                kind: mako_core::DetailKind::Image,
            },
        }],
    };
    assert!(matches!(
        engine.submit_input(blob).await,
        Err(mako_core::EngineError::Image(
            ImageError::BlobNotAcceptedFromHost
        ))
    ));

    let data_url = TaskInput {
        goal: "data url".into(),
        images: vec![ImageSource::Url("data:image/png;base64,AAAA".into())],
    };
    assert!(matches!(
        engine.submit_input(data_url).await,
        Err(mako_core::EngineError::Image(ImageError::BadUrl(_)))
    ));
}

async fn resume_with_image(image: ImageSource) -> (tempfile::TempDir, Arc<ScriptModel>, String) {
    let dir = tempdir().unwrap();
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-image".into(),
            goal: "image".into(),
            images: vec![image],
            run_number: 1,
        })
        .unwrap();
    }
    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("unused")]));
    let engine = engine_with(model.clone(), dir.path());
    let (_handle, mut events) = engine.resume().await.unwrap();
    let message = loop {
        match events.recv().await {
            Some(envelope) => {
                if let Event::Error { message, .. } = envelope.event {
                    break message;
                }
            }
            None => panic!("event stream ended without an error"),
        }
    };
    assert!(model.seen.lock().unwrap().is_empty());
    (dir, model, message)
}

#[tokio::test]
async fn resuming_a_journal_with_inline_images_reports_an_error() {
    let (_dir, _model, message) = resume_with_image(ImageSource::Inline {
        mime: "image/png".into(),
        base64: "AAAA".into(),
    })
    .await;
    assert!(message.contains("Inline"));
}

#[tokio::test]
async fn resuming_a_journal_with_a_missing_image_blob_reports_an_error() {
    let key = FsDetailBook::key_for(b"never stored");
    let (_dir, _model, message) = resume_with_image(ImageSource::Blob {
        mime: "image/png".into(),
        detail: mako_core::DetailRef {
            key: key.clone(),
            bytes: 12,
            kind: mako_core::DetailKind::Image,
        },
    })
    .await;
    assert!(message.contains(&key));
}

#[tokio::test]
async fn resuming_with_a_valid_image_blob_rebuilds_the_data_url() {
    let dir = tempdir().unwrap();
    let image_bytes = b"resume-png";
    let detail = {
        let mut book = FsDetailBook::new(dir.path()).unwrap();
        book.put(mako_core::DetailKind::Image, image_bytes).unwrap()
    };
    {
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-image".into(),
            goal: "look".into(),
            images: vec![ImageSource::Blob {
                mime: "image/png".into(),
                detail: detail.clone(),
            }],
            run_number: 1,
        })
        .unwrap();
    }

    let model = Arc::new(ScriptModel::new(vec![ModelReply::text("done")]));
    let engine = engine_with(model.clone(), dir.path());
    let (handle, mut events) = engine.resume().await.unwrap();
    assert_eq!(wait_for_done(&handle, &mut events).await, "done");

    let expected = format!("data:image/png;base64,{}", STANDARD.encode(image_bytes));
    {
        let seen = model.seen.lock().unwrap();
        let user = seen[0]
            .iter()
            .find(|message| message.role == "user")
            .unwrap();
        assert!(matches!(
            &user.content[1],
            ContentBlock::Image(ImageSource::Url(url)) if url == &expected
        ));
        assert!(!expected.contains("base64,data:"));
    }

    let envelope = handle.export(None).await.unwrap();
    let target = tempdir().unwrap();
    let loaded = Engine::load(
        EngineConfig::new(target.path().join("loaded")),
        Arc::new(ScriptModel::new(vec![ModelReply::text("unused")])),
        ToolRegistry::new(),
        &envelope,
    )
    .unwrap();
    let entries = loaded.task_view().unwrap();
    assert_eq!(entries.goal.as_deref(), Some("look"));
    let loaded_book = FsDetailBook::new(target.path().join("loaded")).unwrap();
    assert_eq!(loaded_book.get(&detail.key).unwrap(), image_bytes.to_vec());
}
