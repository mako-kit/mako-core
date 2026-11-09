use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mako_core::model::{DeltaSink, Message, ModelClient, ModelError, ModelReply, ToolCall};
use mako_core::taskmemo::taskline::{FsTaskLine, Journaled, TaskEvent, TaskLine};
use mako_core::{
    Decision, DetailKind, Engine, EngineConfig, EngineError, Event, EventStream, SteerOutcome,
    Tool, ToolEffect, ToolExecution, ToolOutput, ToolRegistry, ToolSpec,
};
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::{mpsc, oneshot};

struct Gate {
    entered: mpsc::UnboundedSender<()>,
    release: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
}

struct ScriptModel {
    replies: Mutex<VecDeque<ModelReply>>,
    seen: Mutex<Vec<Vec<Message>>>,
    calls: AtomicUsize,
    gate: Option<Gate>,
}

impl ScriptModel {
    fn new(replies: Vec<ModelReply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            gate: None,
        })
    }

    fn gated(
        replies: Vec<ModelReply>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = oneshot::channel();
        (
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                seen: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                gate: Some(Gate {
                    entered: entered_tx,
                    release: tokio::sync::Mutex::new(Some(release_rx)),
                }),
            }),
            entered_rx,
            release_tx,
        )
    }

    fn seen(&self) -> Vec<Vec<Message>> {
        self.seen.lock().unwrap().clone()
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
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            if let Some(gate) = &self.gate {
                let _ = gate.entered.send(());
                let release = gate.release.lock().await.take();
                if let Some(release) = release {
                    let _ = release.await;
                }
            }
        }
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ModelReply::text("done")))
    }
}

struct StreamModel {
    deltas: Vec<&'static str>,
    reply: ModelReply,
}

#[async_trait]
impl ModelClient for StreamModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        Ok(self.reply.clone())
    }

    async fn chat_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        sink: &mut dyn DeltaSink,
    ) -> Result<ModelReply, ModelError> {
        for delta in &self.deltas {
            sink.on_text(delta);
        }
        Ok(self.reply.clone())
    }

    fn supports_streaming(&self) -> bool {
        true
    }
}

struct FallbackModel;

#[async_trait]
impl ModelClient for FallbackModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        Ok(ModelReply::text("whole"))
    }

    async fn chat_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        sink: &mut dyn DeltaSink,
    ) -> Result<ModelReply, ModelError> {
        sink.on_text("partial");
        Err(ModelError::Request("stream cut".into()))
    }

    fn supports_streaming(&self) -> bool {
        true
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

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, mako_core::ToolError> {
        Ok(ToolOutput::success(
            DetailKind::FileRead,
            b"echoed".to_vec(),
            "echoed",
        ))
    }
}

struct ConfirmTool {
    spec: ToolSpec,
}

impl ConfirmTool {
    fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "confirm".into(),
                description: "write that requires confirmation".into(),
                parameters: json!({"type": "object"}),
                idempotent: true,
            },
        }
    }
}

#[async_trait]
impl Tool for ConfirmTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::SideEffect
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, mako_core::ToolError> {
        Ok(ToolOutput::success(
            DetailKind::FileWrite,
            b"written".to_vec(),
            "written",
        ))
    }
}

fn registry(tool: impl Tool + 'static) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.register(tool).unwrap();
    tools
}

fn open_engine(root: &Path, model: Arc<dyn ModelClient>, tools: ToolRegistry) -> Engine {
    let config = EngineConfig::new(root.join("task"));
    Engine::new(config, model, tools).unwrap()
}

async fn drain(stream: &mut EventStream) -> Vec<Event> {
    let mut events = Vec::new();
    while let Some(envelope) = stream.recv().await {
        events.push(envelope.event);
    }
    events
}

async fn next_event(stream: &mut EventStream) -> Event {
    tokio::time::timeout(Duration::from_secs(5), stream.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event stream closed")
        .event
}

fn journal(root: &Path) -> Vec<Journaled> {
    FsTaskLine::open_read_only(root.join("task"))
        .unwrap()
        .replay()
        .unwrap()
}

fn deltas(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Event::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn streamed_text_accumulates_and_only_the_final_text_is_journaled() {
    let temp = tempdir().unwrap();
    let model = Arc::new(StreamModel {
        deltas: vec!["Hel", "lo"],
        reply: ModelReply::text("Hello"),
    });
    let engine = open_engine(temp.path(), model, ToolRegistry::new());
    let (_handle, mut stream) = engine.submit("hi".into()).await.unwrap();
    let events = drain(&mut stream).await;

    assert_eq!(deltas(&events), "Hello");
    assert!(matches!(events[0], Event::ModelUsage { .. }));
    assert!(events
        .iter()
        .any(|event| matches!(event, Event::TextDelta { .. })));
    assert!(events
        .iter()
        .any(|event| matches!(event, Event::Text { text } if text == "Hello")));
    assert!(matches!(
        events.last(),
        Some(Event::Done { answer, .. }) if answer == "Hello"
    ));

    let events = journal(temp.path());
    let actions: Vec<_> = events
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::AssistantAction { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(actions, vec![Some("Hello".into())]);
}

#[tokio::test]
async fn stream_failure_resets_deltas_then_falls_back_to_the_whole_text() {
    let temp = tempdir().unwrap();
    let engine = open_engine(temp.path(), Arc::new(FallbackModel), ToolRegistry::new());
    let (_handle, mut stream) = engine.submit("hi".into()).await.unwrap();
    let events = drain(&mut stream).await;

    assert_eq!(deltas(&events), "partial");
    let reset = events
        .iter()
        .position(|event| matches!(event, Event::StreamReset))
        .expect("stream reset");
    let whole = events
        .iter()
        .position(|event| matches!(event, Event::Text { text } if text == "whole"))
        .expect("fallback text");
    assert!(reset < whole);

    let journaled_text: Vec<_> = journal(temp.path())
        .into_iter()
        .filter_map(|entry| match entry.event {
            TaskEvent::AssistantAction { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(journaled_text, vec![Some("whole".into())]);
}

#[tokio::test]
async fn queue_is_fifo_cancellable_core_owned_and_volatile() {
    let temp = tempdir().unwrap();
    let (model, mut entered, release) =
        ScriptModel::gated(vec![ModelReply::text("one"), ModelReply::text("two")]);
    let engine = open_engine(temp.path(), model.clone(), ToolRegistry::new());

    let (_handle, mut stream) = engine.submit("first".into()).await.unwrap();
    entered.recv().await.expect("first model call started");

    let second = engine.enqueue("second").unwrap();
    let third = Engine::clone(&engine).enqueue("third").unwrap();
    assert_eq!(engine.queued()[0].id, second);
    assert_eq!(
        engine
            .queued()
            .into_iter()
            .map(|item| item.goal)
            .collect::<Vec<_>>(),
        vec!["second", "third"]
    );
    assert!(engine.cancel_queued(third));
    assert_eq!(
        engine
            .queued()
            .into_iter()
            .map(|item| item.goal)
            .collect::<Vec<_>>(),
        vec!["second"]
    );

    // A queued item is not a fact, but a second writer cannot inspect the
    // task while this engine owns the task-directory lease.
    let later = engine.enqueue("later").unwrap();
    assert!(matches!(
        Engine::new(
            EngineConfig::new(temp.path().join("task")),
            ScriptModel::new(Vec::new()),
            ToolRegistry::new(),
        ),
        Err(EngineError::TaskLine(
            mako_core::TaskLineError::TaskBusy { .. }
        ))
    ));
    assert!(engine.cancel_queued(later));

    release.send(()).unwrap();
    let first_events = drain(&mut stream).await;
    assert!(matches!(
        first_events.last(),
        Some(Event::Done { answer, .. }) if answer == "one"
    ));

    let (_queued_handle, mut queued_stream) = engine.next_run().await.expect("queued run");
    let queued_events = drain(&mut queued_stream).await;
    assert!(matches!(
        queued_events.last(),
        Some(Event::Done { answer, .. }) if answer == "two"
    ));
    assert!(engine.queued().is_empty());
    assert!(engine.try_next_run().is_none());
}

#[tokio::test]
async fn steering_joins_the_next_step_journals_and_replays() {
    let temp = tempdir().unwrap();
    let (model, mut entered, release) = ScriptModel::gated(vec![
        ModelReply::calls(vec![ToolCall::new("c1", "echo", json!({}))]),
        ModelReply::text("guided"),
    ]);
    let engine = open_engine(temp.path(), model.clone(), registry(EchoTool::new()));
    let (handle, mut stream) = engine.submit("start".into()).await.unwrap();
    entered.recv().await.expect("first model call started");

    let outcome = handle.steer("focus on tests").await.unwrap();
    assert_eq!(outcome, SteerOutcome::Injected);
    release.send(()).unwrap();

    let events = drain(&mut stream).await;
    assert!(matches!(
        events.last(),
        Some(Event::Done { answer, .. }) if answer == "guided"
    ));
    assert!(engine.try_next_run().is_none(), "steer must not open a run");

    let seen = model.seen();
    assert_eq!(seen.len(), 2);
    assert!(!seen[0]
        .iter()
        .any(|message| message.text_content().as_deref() == Some("focus on tests")));
    assert!(seen[1]
        .iter()
        .any(|message| message.text_content().as_deref() == Some("focus on tests")));

    let entries = journal(temp.path());
    let steered = entries
        .iter()
        .position(|entry| {
            matches!(&entry.event, TaskEvent::Steered { text, .. } if text == "focus on tests")
        })
        .expect("steering journaled");
    let second_action = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry.event, TaskEvent::AssistantAction { .. }))
        .nth(1)
        .map(|(index, _)| index)
        .expect("second action");
    assert!(steered < second_action);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.event, TaskEvent::RunStarted { .. }))
            .count(),
        1
    );

    // Replay: continuing from an exported snapshot restores the steer as a
    // user message.
    let envelope = engine.export(None).await.unwrap();
    let replay_root = tempdir().unwrap();
    let replay_model = ScriptModel::new(vec![ModelReply::text("after")]);
    let replay_engine = Engine::load(
        EngineConfig::new(replay_root.path().join("task")),
        replay_model.clone(),
        registry(EchoTool::new()),
        &envelope,
    )
    .unwrap();
    let (_handle, mut stream) = replay_engine.continue_task("next".into()).await.unwrap();
    drain(&mut stream).await;
    assert!(replay_model.seen()[0]
        .iter()
        .any(|message| message.text_content().as_deref() == Some("focus on tests")));
}

#[tokio::test]
async fn a_steer_that_loses_the_terminal_race_becomes_a_queued_input() {
    let temp = tempdir().unwrap();
    let engine = open_engine(
        temp.path(),
        ScriptModel::new(vec![ModelReply::text("done")]),
        ToolRegistry::new(),
    );
    let (handle, mut stream) = engine.submit("go".into()).await.unwrap();
    drain(&mut stream).await;

    let outcome = handle.steer("late").await.unwrap();
    assert!(matches!(outcome, SteerOutcome::Queued(_)));
    // The downgraded steer is not stranded: because the run is already
    // terminal, the enqueue drains immediately as the follow-up run.
    assert!(engine.queued().is_empty());
    let (_queued_handle, mut queued_stream) = engine
        .next_run()
        .await
        .expect("downgraded steer must start a follow-up run");
    drain(&mut queued_stream).await;
    let goals: Vec<_> = journal(temp.path())
        .into_iter()
        .filter_map(|entry| match entry.event {
            TaskEvent::RunStarted { goal, .. } => Some(goal),
            _ => None,
        })
        .collect();
    assert_eq!(goals, vec!["go".to_owned(), "late".to_owned()]);
}

#[tokio::test]
async fn enqueue_without_a_task_is_rejected_instead_of_stranded() {
    let temp = tempdir().unwrap();
    let engine = open_engine(
        temp.path(),
        ScriptModel::new(Vec::new()),
        ToolRegistry::new(),
    );
    assert!(matches!(engine.enqueue("later"), Err(EngineError::NoRun)));
    assert!(engine.queued().is_empty());
}

#[tokio::test]
async fn steering_does_not_bypass_the_turn_budget() {
    let temp = tempdir().unwrap();
    let (model, mut entered, release) =
        ScriptModel::gated(vec![ModelReply::calls(vec![ToolCall::new(
            "c1",
            "echo",
            json!({}),
        )])]);
    let mut config = EngineConfig::new(temp.path().join("task"));
    config.max_turns = 1;
    let engine = Engine::new(config, model, registry(EchoTool::new())).unwrap();
    let (handle, mut stream) = engine.submit("go".into()).await.unwrap();
    entered.recv().await.expect("first model call started");
    let outcome = handle.steer("one more").await.unwrap();
    assert_eq!(outcome, SteerOutcome::Injected);
    release.send(()).unwrap();

    let events = drain(&mut stream).await;
    assert!(events.iter().any(
        |event| matches!(event, Event::Error { message, .. } if message.contains("max turns"))
    ));
    let (_queued_handle, mut queued_stream) = engine.next_run().await.expect("steer downgraded");
    drain(&mut queued_stream).await;

    let entries = journal(temp.path());
    let starts: Vec<_> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry.event, TaskEvent::RunStarted { .. }))
        .map(|(index, entry)| {
            let goal = match &entry.event {
                TaskEvent::RunStarted { goal, .. } => goal.clone(),
                _ => unreachable!(),
            };
            (index, goal)
        })
        .collect();
    assert_eq!(starts[0].1, "go");
    assert_eq!(starts[1].1, "one more");
    let turn_count = entries[starts[0].0 + 1..starts[1].0]
        .iter()
        .filter(|entry| matches!(entry.event, TaskEvent::TurnStarted { .. }))
        .count();
    assert_eq!(turn_count, 1, "steering must not add a turn");
    assert!(!entries[starts[0].0 + 1..starts[1].0]
        .iter()
        .any(|entry| matches!(entry.event, TaskEvent::Steered { .. })));
}

#[tokio::test]
async fn steering_still_requires_approval_for_a_write_tool() {
    let temp = tempdir().unwrap();
    let (model, mut entered, release) = ScriptModel::gated(vec![
        ModelReply::calls(vec![ToolCall::new(
            "c1",
            "confirm",
            json!({"path": "out.txt"}),
        )]),
        ModelReply::text("approved"),
    ]);
    let engine = open_engine(temp.path(), model, registry(ConfirmTool::new()));
    let (handle, mut stream) = engine.submit("go".into()).await.unwrap();
    entered.recv().await.expect("first model call started");
    assert_eq!(
        handle.steer("still ask me").await.unwrap(),
        SteerOutcome::Injected
    );
    release.send(()).unwrap();

    loop {
        match next_event(&mut stream).await {
            Event::NeedConfirm { call_id, .. } => {
                handle.decide(&call_id, Decision::Approve).await.unwrap();
                break;
            }
            Event::Done { .. } | Event::Error { .. } => {
                panic!("write tool ran without confirmation")
            }
            _ => {}
        }
    }
    let events = drain(&mut stream).await;
    assert!(matches!(
        events.last(),
        Some(Event::Done { answer, .. }) if answer == "approved"
    ));
}
