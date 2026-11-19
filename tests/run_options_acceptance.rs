use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mako_core::{
    export_taskmemo, Engine, EngineConfig, EngineError, EventStream, FsDetailBook, FsTaskLine,
    ImageSource, Message, ModelClient, ModelError, ModelReply, ReasoningEffort, ReasoningRequest,
    ResolvedRunOptions, RunOptions, TaskEvent, TaskInput, TaskLine, ToolCall, ToolRegistry,
    ToolSpec,
};
use tempfile::tempdir;
use tokio::sync::Notify;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenCall {
    path: &'static str,
    options: ResolvedRunOptions,
}

struct RecordingOptionsModel {
    replies: Mutex<VecDeque<ModelReply>>,
    calls: Mutex<Vec<SeenCall>>,
    fail_stream: bool,
}

impl RecordingOptionsModel {
    fn new(replies: Vec<ModelReply>, fail_stream: bool) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            calls: Mutex::new(Vec::new()),
            fail_stream,
        })
    }

    fn calls(&self) -> Vec<SeenCall> {
        self.calls.lock().unwrap().clone()
    }
}

fn resolve(options: &RunOptions) -> ResolvedRunOptions {
    let effort = options.reasoning_effort.unwrap_or(ReasoningEffort::Auto);
    ResolvedRunOptions {
        routing: None,
        model: Some(
            options
                .model
                .clone()
                .unwrap_or_else(|| "default-model".into()),
        ),
        requested_reasoning_effort: effort,
        reasoning_request: match effort {
            ReasoningEffort::Auto => ReasoningRequest::Omitted,
            ReasoningEffort::Low => ReasoningRequest::Low,
            ReasoningEffort::Medium => ReasoningRequest::Medium,
            ReasoningEffort::High => ReasoningRequest::High,
        },
        context_profile: Default::default(),
    }
}

#[async_trait]
impl ModelClient for RecordingOptionsModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        Ok(ModelReply::text("legacy"))
    }

    fn resolve_run_options(&self, options: &RunOptions) -> Result<ResolvedRunOptions, ModelError> {
        Ok(resolve(options))
    }

    async fn chat_with_options(
        &self,
        _messages: &[Message],
        tools: &[ToolSpec],
        options: &ResolvedRunOptions,
    ) -> Result<ModelReply, ModelError> {
        self.calls.lock().unwrap().push(SeenCall {
            path: if tools.is_empty() { "summary" } else { "chat" },
            options: options.clone(),
        });
        if tools.is_empty() {
            return Ok(ModelReply::text(
                "The earlier image was inspected; first task completed.",
            ));
        }
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ModelReply::text("done")))
    }

    async fn chat_stream_with_options(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _sink: &mut dyn mako_core::model::DeltaSink,
        options: &ResolvedRunOptions,
    ) -> Result<ModelReply, ModelError> {
        self.calls.lock().unwrap().push(SeenCall {
            path: "stream",
            options: options.clone(),
        });
        if self.fail_stream {
            Err(ModelError::Protocol("fake stream failure".into()))
        } else {
            Ok(ModelReply::text("streamed"))
        }
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_images(&self) -> bool {
        true
    }
}

async fn drain(mut events: EventStream) {
    while events.recv().await.is_some() {}
}

#[tokio::test]
async fn adjacent_runs_freeze_options_across_stream_retry_and_images() {
    let dir = tempdir().unwrap();
    let model = RecordingOptionsModel::new(
        vec![
            ModelReply::calls(vec![ToolCall::new(
                "call-1",
                "missing-tool",
                serde_json::json!({}),
            )]),
            ModelReply::text("first"),
            ModelReply::text("second"),
        ],
        true,
    );
    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        model.clone(),
        ToolRegistry::new(),
    )
    .unwrap();
    let first = RunOptions {
        routing: None,
        model: Some("model-a".into()),
        reasoning_effort: Some(ReasoningEffort::Low),
    };
    let second = RunOptions {
        routing: None,
        model: Some("model-b".into()),
        reasoning_effort: Some(ReasoningEffort::High),
    };

    let (_, events) = engine
        .submit_input_with_options(
            TaskInput {
                goal: "look".into(),
                images: vec![ImageSource::Url("https://example.com/image.png".into())],
            },
            first.clone(),
        )
        .await
        .unwrap();
    drain(events).await;
    let (_, events) = engine
        .continue_task_input_with_options(TaskInput::text("again"), second.clone())
        .await
        .unwrap();
    drain(events).await;

    let calls = model.calls();
    let advances: Vec<_> = calls.iter().filter(|call| call.path != "summary").collect();
    assert_eq!(advances.len(), 6);
    for call in &advances[..4] {
        assert_eq!(call.options, resolve(&first));
    }
    for call in &advances[4..] {
        assert_eq!(call.options, resolve(&second));
    }
    let summaries: Vec<_> = calls.iter().filter(|call| call.path == "summary").collect();
    assert!(
        !summaries.is_empty(),
        "the old image is closed optional history"
    );
    assert!(summaries
        .iter()
        .all(|call| call.options == resolve(&second)));
    assert_eq!(
        advances.iter().map(|call| call.path).collect::<Vec<_>>(),
        ["stream", "chat", "stream", "chat", "stream", "chat"]
    );

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let persisted: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::RunStarted { run_options, .. } => run_options.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(persisted, [resolve(&first), resolve(&second)]);
}

#[tokio::test]
async fn export_load_resume_uses_persisted_options_and_legacy_runs_use_defaults() {
    let source = tempdir().unwrap();
    let persisted = resolve(&RunOptions {
        routing: None,
        model: Some("resume-model".into()),
        reasoning_effort: Some(ReasoningEffort::Medium),
    });
    let mut line = FsTaskLine::new(source.path()).unwrap();
    line.append(TaskEvent::RunStarted {
        run_id: "resume-run".into(),
        goal: "resume".into(),
        images: Vec::new(),
        run_number: 1,
        run_options: Some(persisted.clone()),
    })
    .unwrap();
    line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
    let book = FsDetailBook::new(source.path()).unwrap();
    let envelope = export_taskmemo(&line, &book, None).unwrap();
    drop(line);
    drop(book);

    let target = tempdir().unwrap();
    let model = RecordingOptionsModel::new(vec![ModelReply::text("resumed")], false);
    let engine = Engine::load(
        EngineConfig::new(target.path()),
        model.clone(),
        ToolRegistry::new(),
        &envelope,
    )
    .unwrap();
    let (_, events) = engine.resume().await.unwrap();
    drain(events).await;
    assert_eq!(model.calls()[0].options, persisted);

    let legacy = tempdir().unwrap();
    let mut line = FsTaskLine::new(legacy.path()).unwrap();
    line.append(TaskEvent::RunStarted {
        run_id: "legacy-run".into(),
        goal: "legacy".into(),
        images: Vec::new(),
        run_number: 1,
        run_options: None,
    })
    .unwrap();
    line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
    drop(line);
    let legacy_model = RecordingOptionsModel::new(vec![ModelReply::text("legacy")], false);
    let legacy_engine = Engine::new(
        EngineConfig::new(legacy.path()),
        legacy_model.clone(),
        ToolRegistry::new(),
    )
    .unwrap();
    let (_, events) = legacy_engine.resume().await.unwrap();
    drain(events).await;
    assert_eq!(
        legacy_model.calls()[0].options,
        resolve(&RunOptions::default())
    );
}

struct GatedOptionsModel {
    calls: Mutex<Vec<ResolvedRunOptions>>,
    count: AtomicUsize,
    started: Notify,
    release: Notify,
}

#[async_trait]
impl ModelClient for GatedOptionsModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        Ok(ModelReply::text("legacy"))
    }

    fn resolve_run_options(&self, options: &RunOptions) -> Result<ResolvedRunOptions, ModelError> {
        Ok(resolve(options))
    }

    async fn chat_with_options(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        options: &ResolvedRunOptions,
    ) -> Result<ModelReply, ModelError> {
        self.calls.lock().unwrap().push(options.clone());
        if self.count.fetch_add(1, Ordering::SeqCst) == 0 {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(ModelReply::text("done"))
    }
}

#[tokio::test]
async fn queued_inputs_snapshot_resolved_options_at_enqueue_time() {
    let dir = tempdir().unwrap();
    let model = Arc::new(GatedOptionsModel {
        calls: Mutex::new(Vec::new()),
        count: AtomicUsize::new(0),
        started: Notify::new(),
        release: Notify::new(),
    });
    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        model.clone(),
        ToolRegistry::new(),
    )
    .unwrap();
    let (_, first_events) = engine.submit("first".into()).await.unwrap();
    model.started.notified().await;

    let active_error = match engine
        .continue_task_with_options(
            "cannot switch active run".into(),
            RunOptions {
                routing: None,
                model: Some("other-model".into()),
                reasoning_effort: Some(ReasoningEffort::Low),
            },
        )
        .await
    {
        Ok(_) => panic!("active run accepted a model switch"),
        Err(err) => err,
    };
    assert!(matches!(active_error, EngineError::RunAlreadyActive(_)));

    let mut requested = RunOptions {
        routing: None,
        model: Some("queued-model".into()),
        reasoning_effort: Some(ReasoningEffort::High),
    };
    engine
        .enqueue_input_with_options(TaskInput::text("queued"), requested.clone())
        .unwrap();
    requested.model = Some("mutated-after-enqueue".into());
    assert_eq!(
        engine.queued()[0].run_options,
        resolve(&RunOptions {
            routing: None,
            model: Some("queued-model".into()),
            reasoning_effort: Some(ReasoningEffort::High),
        })
    );

    model.release.notify_one();
    drain(first_events).await;
    let (_, queued_events) = engine.next_run().await.unwrap();
    drain(queued_events).await;
    let calls = model.calls.lock().unwrap();
    assert_eq!(calls[1].model.as_deref(), Some("queued-model"));
    assert_eq!(calls[1].reasoning_request, ReasoningRequest::High);
}
