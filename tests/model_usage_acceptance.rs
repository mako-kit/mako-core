use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mako_core::model::DeltaSink;
use mako_core::{
    Engine, EngineConfig, Event, FsTaskLine, Message, ModelAttemptState, ModelClient, ModelError,
    ModelReply, ModelRequestPurpose, ModelUsage, ModelUsageObserver, ModelUsageSnapshot, TaskEvent,
    TaskLine, ToolRegistry, ToolSpec,
};
use tempfile::tempdir;

struct FallbackUsageModel;

#[async_trait]
impl ModelClient for FallbackUsageModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        Ok(ModelReply::text("done"))
    }

    async fn chat_with_usage(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _options: &mako_core::ResolvedRunOptions,
        observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        observer.on_usage(
            ModelUsage {
                input_tokens: Some(20),
                output_tokens: Some(2),
                total_tokens: Some(22),
                cached_input_tokens: Some(5),
                reasoning_output_tokens: Some(1),
            },
            true,
        )?;
        Ok(ModelReply::text("done"))
    }

    async fn chat_stream_with_usage(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _sink: &mut dyn DeltaSink,
        _options: &mako_core::ResolvedRunOptions,
        observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        let usage = ModelUsage {
            input_tokens: Some(10),
            output_tokens: Some(1),
            total_tokens: Some(11),
            cached_input_tokens: Some(3),
            reasoning_output_tokens: Some(1),
        };
        observer.on_usage(usage.clone(), true)?;
        observer.on_usage(usage, true)?; // exact duplicate must not be journaled
        Err(ModelError::Protocol("fake broken stream".into()))
    }

    fn supports_streaming(&self) -> bool {
        true
    }
}

struct PartialThenPendingModel;

struct UsageCapabilityModel {
    non_stream_calls: AtomicUsize,
}

#[async_trait]
impl ModelClient for PartialThenPendingModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        std::future::pending().await
    }

    async fn chat_with_usage(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _options: &mako_core::ResolvedRunOptions,
        observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        observer.on_usage(
            ModelUsage {
                input_tokens: Some(3),
                ..Default::default()
            },
            false,
        )?;
        std::future::pending().await
    }
}

#[async_trait]
impl ModelClient for UsageCapabilityModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        self.non_stream_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ModelReply::text("must not retry"))
    }

    async fn chat_stream_with_usage(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _sink: &mut dyn DeltaSink,
        _options: &mako_core::ResolvedRunOptions,
        _observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        Err(ModelError::UsageCapability(
            "unsupported stream_options.include_usage".into(),
        ))
    }

    fn supports_streaming(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn stream_fallback_counts_two_physical_attempts_without_duplicate_snapshots() {
    let dir = tempdir().unwrap();
    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        Arc::new(FallbackUsageModel),
        ToolRegistry::new(),
    )
    .unwrap();
    let (_handle, mut events) = engine.submit("measure".into()).await.unwrap();

    let mut terminal_events = Vec::new();
    while let Some(envelope) = events.recv().await {
        match envelope.event {
            Event::ModelUsage {
                attempt_id,
                state,
                revision,
                run_total,
                task_total,
                ..
            } if state != ModelAttemptState::InProgress => {
                terminal_events.push((attempt_id, state, revision, run_total, task_total));
            }
            Event::Done { .. } => break,
            _ => {}
        }
    }

    assert_eq!(terminal_events.len(), 2);
    assert_eq!(terminal_events[0].1, ModelAttemptState::Failed);
    assert_eq!(terminal_events[0].2, 3);
    assert_eq!(terminal_events[1].1, ModelAttemptState::Succeeded);
    assert_eq!(terminal_events[1].2, 3);
    assert_ne!(terminal_events[0].0, terminal_events[1].0);
    let final_run = &terminal_events[1].3;
    assert_eq!(final_run.input_tokens.value, Some(30));
    assert!(final_run.input_tokens.complete);
    assert_eq!(final_run.cached_input_tokens.value, Some(8));
    assert_eq!(final_run.reasoning_output_tokens.value, Some(2));
    assert_eq!(terminal_events[1].4, *final_run);

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let mut revisions: HashMap<String, Vec<u32>> = HashMap::new();
    for entry in entries {
        if let TaskEvent::ModelUsageSnapshot { snapshot } = entry.event {
            revisions
                .entry(snapshot.attempt_id)
                .or_default()
                .push(snapshot.revision);
        }
    }
    assert_eq!(revisions.len(), 2);
    assert!(revisions.values().all(|value| value == &[1, 2, 3]));

    let usage = engine.conversation(0, 100).unwrap().usage.unwrap();
    assert_eq!(usage.task_total.total_tokens.value, Some(33));
    assert!(usage.task_total.total_tokens.complete);

    let envelope = engine.export(None).await.unwrap();
    let loaded_dir = tempdir().unwrap();
    let loaded = Engine::load(
        EngineConfig::new(loaded_dir.path()),
        Arc::new(FallbackUsageModel),
        ToolRegistry::new(),
        &envelope,
    )
    .unwrap();
    assert_eq!(
        loaded.conversation(0, 100).unwrap().usage,
        engine.conversation(0, 100).unwrap().usage
    );
}

#[tokio::test]
async fn cancellation_preserves_partial_usage_and_marks_unknown_fields_incomplete() {
    let dir = tempdir().unwrap();
    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        Arc::new(PartialThenPendingModel),
        ToolRegistry::new(),
    )
    .unwrap();
    let (handle, mut events) = engine.submit("cancel".into()).await.unwrap();

    while let Some(envelope) = events.recv().await {
        if matches!(
            envelope.event,
            Event::ModelUsage {
                usage: ModelUsage {
                    input_tokens: Some(3),
                    ..
                },
                ..
            }
        ) {
            handle.cancel().await.unwrap();
            break;
        }
    }
    while events.recv().await.is_some() {}

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let latest = entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.event {
            TaskEvent::ModelUsageSnapshot { snapshot } => Some(snapshot),
            _ => None,
        })
        .unwrap();
    assert_eq!(latest.state, ModelAttemptState::Cancelled);
    assert_eq!(latest.usage.input_tokens, Some(3));
    assert!(!latest.provider_usage_final);

    let usage = engine.conversation(0, 100).unwrap().usage.unwrap();
    assert_eq!(usage.task_total.input_tokens.value, Some(3));
    assert!(!usage.task_total.input_tokens.complete);
    assert_eq!(usage.task_total.output_tokens.value, None);
    assert!(!usage.task_total.output_tokens.complete);
}

#[tokio::test]
async fn timeout_preserves_partial_usage_without_recovery_request() {
    let dir = tempdir().unwrap();
    let mut config = EngineConfig::new(dir.path());
    config.model_timeout = Duration::from_millis(20);
    let engine = Engine::new(
        config,
        Arc::new(PartialThenPendingModel),
        ToolRegistry::new(),
    )
    .unwrap();
    let (_handle, mut events) = engine.submit("timeout".into()).await.unwrap();
    while events.recv().await.is_some() {}

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let attempts: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::ModelUsageSnapshot { snapshot }
                if snapshot.state == ModelAttemptState::TimedOut =>
            {
                Some(snapshot)
            }
            _ => None,
        })
        .collect();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].usage.input_tokens, Some(3));
    assert!(!attempts[0].provider_usage_final);
}

#[tokio::test]
async fn usage_capability_rejection_never_falls_back_to_a_second_request() {
    let dir = tempdir().unwrap();
    let model = Arc::new(UsageCapabilityModel {
        non_stream_calls: AtomicUsize::new(0),
    });
    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        model.clone(),
        ToolRegistry::new(),
    )
    .unwrap();
    let (_handle, mut events) = engine.submit("capability".into()).await.unwrap();
    while events.recv().await.is_some() {}
    assert_eq!(model.non_stream_calls.load(Ordering::SeqCst), 0);

    let entries = FsTaskLine::open_read_only(dir.path())
        .unwrap()
        .replay()
        .unwrap();
    let attempts: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::ModelUsageSnapshot { snapshot }
                if snapshot.state == ModelAttemptState::Failed =>
            {
                Some(snapshot)
            }
            _ => None,
        })
        .collect();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].attempt_index, 1);
}

#[tokio::test]
async fn resume_replays_latest_attempt_snapshot_before_starting_new_work() {
    let dir = tempdir().unwrap();
    let mut line = FsTaskLine::new(dir.path()).unwrap();
    line.append(TaskEvent::RunStarted {
        run_id: "run-resume".into(),
        goal: "resume".into(),
        images: Vec::new(),
        run_number: 1,
        run_options: None,
    })
    .unwrap();
    line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
    line.append(TaskEvent::ModelUsageSnapshot {
        snapshot: ModelUsageSnapshot {
            run_id: "run-resume".into(),
            turn_id: Some(1),
            request_id: "request-old".into(),
            attempt_id: "attempt-old".into(),
            attempt_index: 1,
            purpose: ModelRequestPurpose::Advance,
            model: Some("fake".into()),
            state: ModelAttemptState::InProgress,
            revision: 2,
            provider_usage_final: false,
            usage: ModelUsage {
                input_tokens: Some(6),
                ..Default::default()
            },
        },
    })
    .unwrap();
    drop(line);

    let engine = Engine::new(
        EngineConfig::new(dir.path()),
        Arc::new(FallbackUsageModel),
        ToolRegistry::new(),
    )
    .unwrap();
    let (_handle, mut events) = engine.resume().await.unwrap();
    let first = events.recv().await.unwrap();
    assert!(matches!(
        first.event,
        Event::ModelUsage {
            attempt_id,
            restored: true,
            usage: ModelUsage {
                input_tokens: Some(6),
                ..
            },
            ..
        } if attempt_id == "attempt-old"
    ));
    while events.recv().await.is_some() {}
}
