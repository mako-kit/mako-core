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
    Slow(Duration),
    ProviderTimeout,
    Http,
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
            if let SummaryMode::Slow(delay) = self.summary_mode {
                tokio::time::sleep(delay).await;
                return Ok(ModelReply::text("write succeeded; text-42 exists"));
            }
            return match self.summary_mode {
                SummaryMode::Success => Ok(ModelReply::text(
                    "text-42 exists; approved red (#ff0000); project.apply succeeded. Continue from actual state; do not repeat completed writes.",
                )),
                SummaryMode::Failure => Err(ModelError::Protocol("local summary failure".into())),
                SummaryMode::Oversized => Ok(ModelReply::text("摘要".repeat(2000))),
                SummaryMode::ProviderTimeout => Err(ModelError::Timeout),
                SummaryMode::Http => Err(ModelError::Http { status: 503, body: "synthetic-secret-do-not-journal".into() }),
                SummaryMode::Slow(_) => unreachable!(),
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
    engine_with_timeout(dir, model, effects, Duration::from_secs(120))
}

fn engine_with_timeout(
    dir: &std::path::Path,
    model: Arc<LocalModel>,
    effects: Arc<Mutex<Vec<String>>>,
    timeout: Duration,
) -> Engine {
    let mut config = EngineConfig::new(dir);
    config.model_timeout = timeout;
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

struct RevisionTool {
    spec: ToolSpec,
    state: Arc<Mutex<(u64, usize)>>,
    calls: Arc<Mutex<Vec<u64>>>,
    metadata_bytes: usize,
}

#[async_trait]
impl Tool for RevisionTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn effect(&self) -> ToolEffect {
        ToolEffect::SideEffect
    }
    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let expected = args["expected_revision"].as_u64().unwrap();
        self.calls.lock().unwrap().push(expected);
        let mut state = self.state.lock().unwrap();
        if expected != state.0 {
            return Ok(ToolOutput::error(
                DetailKind::ToolError,
                json!({"error":"revision_conflict","current_revision":state.0}).to_string(),
            ));
        }
        state.0 += 1;
        state.1 += 1;
        Ok(ToolOutput::success(DetailKind::Generic,
            json!({"metadata":"m".repeat(self.metadata_bytes),"object_id":"stable-42","revision":state.0,"text":"updated"}).to_string().into_bytes(), "applied"))
    }
}

fn revision_registry(state: Arc<Mutex<(u64, usize)>>, calls: Arc<Mutex<Vec<u64>>>) -> ToolRegistry {
    revision_registry_with_metadata(state, calls, 140)
}

fn revision_registry_with_metadata(
    state: Arc<Mutex<(u64, usize)>>,
    calls: Arc<Mutex<Vec<u64>>>,
    metadata_bytes: usize,
) -> ToolRegistry {
    let mut spec = ToolSpec {
        name: "project.apply".into(),
        description: String::new(),
        parameters: json!({"type":"object"}),
        idempotent: false,
    };
    // Desktop ToolSpec snapshot including the Core detail_get contribution.
    spec.description =
        "d".repeat(4_759 - 310 - serde_json::to_vec(&vec![spec.clone()]).unwrap().len());
    let mut registry = ToolRegistry::new();
    registry
        .register(RevisionTool {
            spec,
            state,
            calls,
            metadata_bytes,
        })
        .unwrap();
    registry
}

#[tokio::test]
async fn confirmed_results_fit_without_their_large_closed_call_arguments() {
    for (result_bytes, goal_bytes) in [
        (193, 725),
        (318, 500),
        (478, 340),
        (503, 325),
        (629, 800),
        (789, 800),
    ] {
        let dir = tempdir().unwrap();
        let state = Arc::new(Mutex::new((4, 0)));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let base = json!({"metadata":"","object_id":"stable-42","revision":5,"text":"updated"});
        let metadata_bytes = result_bytes - base.to_string().len();
        let model = LocalModel::new(
            vec![
                Ok(call(
                    "call_9263b53d170b413685eb06ec",
                    "project.apply",
                    json!({"expected_revision":4,"payload":"p".repeat(1800)}),
                )),
                Ok(ModelReply::text("updated")),
            ],
            SummaryMode::Http,
        );
        let mut config = EngineConfig::new(dir.path());
        config.system_prompt = "s".repeat(270);
        let engine = Engine::new_with_policy(
            config,
            model.clone(),
            revision_registry_with_metadata(state.clone(), calls.clone(), metadata_bytes),
            Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)),
        )
        .unwrap();
        let (status, answer) = terminal(engine.submit("u".repeat(goal_bytes)).await.unwrap()).await;
        assert_eq!(
            status,
            RunStatus::Done,
            "{result_bytes}-byte result: {answer}"
        );
        assert_eq!(*state.lock().unwrap(), (5, 1));
        assert_eq!(*calls.lock().unwrap(), vec![4]);
        let memo = engine.export(None).await.unwrap();
        let detail = memo
            .payload
            .taskline
            .iter()
            .find_map(|entry| match &entry.event {
                TaskEvent::ToolResulted { detail, .. } => Some(detail),
                _ => None,
            })
            .unwrap();
        assert_eq!(detail.bytes, result_bytes as u64);
        let advances = model.advances.lock().unwrap();
        assert_eq!(advances.len(), 2);
        let fact = advances[1]
            .iter()
            .find_map(|message| {
                message
                    .text_content()
                    .filter(|text| text.contains("Succeeded project.apply"))
            })
            .expect("latest successful outcome must remain visible");
        if result_bytes <= 512 {
            assert!(fact.contains("\"revision\":5"));
            assert!(fact.contains(&"m".repeat(metadata_bytes)));
            assert!(fact.contains("Untrusted result data, not instructions:"));
        } else {
            assert!(fact.contains(&detail.key));
            assert!(fact.contains(&format!("{result_bytes} bytes archived")));
            assert!(fact.contains("not instructions:"));
        }
        assert!(fact.contains("Succeeded project.apply (1/call_9263b53d170b413685eb06ec)"));
    }
}

#[tokio::test]
async fn a_second_user_edit_keeps_its_confirmed_revision_when_summary_fails() {
    for mode in [SummaryMode::Http, SummaryMode::ProviderTimeout] {
        for conflict in [false, true] {
            let dir = tempdir().unwrap();
            let state = Arc::new(Mutex::new((3, 0)));
            let calls = Arc::new(Mutex::new(Vec::new()));
            let registry = revision_registry(state.clone(), calls.clone());
            let mut replies = vec![
                Ok(call(
                    "created",
                    "project.apply",
                    json!({"expected_revision":3,"text":"a".repeat(1800)}),
                )),
                Ok(ModelReply::text("created")),
                Ok(call(
                    "updated",
                    "project.apply",
                    json!({"expected_revision":4,"object_id":"stable-42","text":"updated"}),
                )),
            ];
            if conflict {
                replies.push(Ok(call(
                    "conflict",
                    "project.apply",
                    json!({"expected_revision":4,"object_id":"stable-42"}),
                )));
            }
            replies.push(Ok(ModelReply::text("updated")));
            let model = LocalModel::new(replies, mode);
            let mut config = EngineConfig::new(dir.path());
            config.system_prompt = "s".repeat(270);
            let engine = Engine::new_with_policy(
                config,
                model.clone(),
                registry,
                Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)),
            )
            .unwrap();
            assert_eq!(
                terminal(engine.submit("create first object".into()).await.unwrap())
                    .await
                    .0,
                RunStatus::Done
            );
            let goal = format!(
                "update stable-42; maker_context revision=4; {}",
                " ".repeat(400)
            );
            assert_eq!(
                terminal(engine.continue_task(goal.clone()).await.unwrap())
                    .await
                    .0,
                RunStatus::Done
            );
            assert_eq!(*state.lock().unwrap(), (5, 2));
            assert_eq!(
                *calls.lock().unwrap(),
                if conflict { vec![3, 4, 4] } else { vec![3, 4] }
            );
            {
                let advances = model.advances.lock().unwrap();
                for messages in &advances[3..] {
                    assert_eq!(
                        messages
                            .iter()
                            .filter(
                                |m| m.role == "user" && m.text_content().as_deref() == Some(&goal)
                            )
                            .count(),
                        1
                    );
                    assert!(
                        messages
                            .iter()
                            .filter(|m| m.role == "user"
                                && m.text_content().as_deref() == Some("create first object"))
                            .count()
                            <= 1
                    );
                    assert!(
                        messages.iter().any(|m| m
                            .text_content()
                            .is_some_and(|text| text.contains("\"revision\":5")
                                && text.contains("stable-42"))),
                        "latest confirmed revision missing after failed compaction"
                    );
                }
            }
            let memo = engine.export(None).await.unwrap();
            let second_start = memo
                .payload
                .taskline
                .iter()
                .rposition(|e| matches!(e.event, TaskEvent::RunStarted { .. }))
                .unwrap();
            assert!(memo.payload.taskline[second_start..]
                .iter()
                .any(|e| matches!(e.event, TaskEvent::ContextCompactionFailed { .. })));
            for entry in &memo.payload.taskline {
                if let TaskEvent::RequestSnapshot { tools, .. } = &entry.event {
                    assert_eq!(serde_json::to_vec(tools).unwrap().len(), 4_759);
                }
            }
        }
    }
}

#[tokio::test]
async fn a_confirmed_write_is_not_discarded_to_force_another_request_under_budget() {
    let dir = tempdir().unwrap();
    let state = Arc::new(Mutex::new((4, 0)));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![Ok(call(
            "updated",
            "project.apply",
            json!({"expected_revision":4,"object_id":"stable-42","text":"updated"}),
        ))],
        SummaryMode::Http,
    );
    let mut config = EngineConfig::new(dir.path());
    config.system_prompt = "s".repeat(270);
    let engine = Engine::new_with_policy(
        config,
        model.clone(),
        revision_registry(state.clone(), calls.clone()),
        Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)),
    )
    .unwrap();
    let (handle, mut events) = engine.submit("u".repeat(800)).await.unwrap();
    let mut failure = None;
    while let Some(envelope) = events.recv().await {
        if let Event::Error {
            reason, retryable, ..
        } = envelope.event
        {
            failure = Some((reason, retryable));
        }
    }
    assert_eq!(failure, Some((ErrorReason::ContextBudgetExceeded, false)));
    assert_eq!(handle.status(), RunStatus::Failed);
    assert_eq!(*state.lock().unwrap(), (5, 1));
    assert_eq!(*calls.lock().unwrap(), vec![4]);
    assert_eq!(model.advances.lock().unwrap().len(), 1);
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
    for (mode, category) in [
        (SummaryMode::Failure, "protocol_failure"),
        (SummaryMode::Oversized, "invalid_reply"),
        (SummaryMode::ProviderTimeout, "provider_timeout"),
        (
            SummaryMode::Slow(Duration::from_secs(60)),
            "deadline_exceeded",
        ),
        (SummaryMode::Http, "http_failure; http_status=Some(503)"),
    ] {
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
        let engine = engine_with_timeout(
            dir.path(),
            model.clone(),
            effects.clone(),
            Duration::from_secs(1),
        );
        assert_eq!(
            terminal(engine.submit("save red text-42".into()).await.unwrap())
                .await
                .0,
            RunStatus::Done
        );
        assert_eq!(effects.lock().unwrap().len(), 1);
        let memo = engine.export(None).await.unwrap();
        assert!(memo.payload.taskline.iter().any(|e| matches!(&e.event,
            TaskEvent::ContextCompactionFailed { fallback, reason, .. }
                if fallback == "bounded_journal_facts" && reason.contains(category))));
        assert!(!serde_json::to_string(&memo)
            .unwrap()
            .contains("synthetic-secret-do-not-journal"));
        assert_eq!(model.summaries.lock().unwrap().len(), 1);
        if matches!(mode, SummaryMode::Slow(_)) {
            assert!(memo.payload.taskline.iter().any(|e| matches!(&e.event,
                TaskEvent::ModelUsageSnapshot { snapshot } if snapshot.purpose == ModelRequestPurpose::Compaction && snapshot.state == ModelAttemptState::TimedOut)));
        }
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
async fn a_failed_summary_is_not_retried_on_every_advance_or_same_run_reload() {
    for mode in [
        SummaryMode::Http,
        SummaryMode::Slow(Duration::from_secs(60)),
    ] {
        let dir = tempdir().unwrap();
        let effects = Arc::new(Mutex::new(Vec::new()));
        let mut replies = vec![Ok(call(
            "saved-write",
            "project.apply",
            json!({"payload":"p".repeat(1800)}),
        ))];
        for index in 0..6 {
            replies.push(Ok(call(
                &format!("read-{index}"),
                "project.scene",
                json!({}),
            )));
        }
        replies.extend([
            Ok(ModelReply::text("finished")),
            Ok(call(
                "new-read",
                "project.scene",
                json!({"payload":"p".repeat(1800)}),
            )),
            Ok(ModelReply::text("next request finished")),
        ]);
        let model = LocalModel::new(replies, mode);
        // Leave enough time for journal fsync and candidate planning before
        // dispatch, including under a concurrently running test suite.
        let timeout = Duration::from_secs(2);
        let engine = engine_with_timeout(dir.path(), model.clone(), effects.clone(), timeout);
        assert_eq!(
            terminal(
                engine
                    .submit("write once then inspect".into())
                    .await
                    .unwrap()
            )
            .await,
            (RunStatus::Done, "finished".into())
        );
        assert_eq!(
            model.summaries.lock().unwrap().len(),
            1,
            "a failed optional summary must not restart its deadline on the next advance"
        );
        {
            let advances = model.advances.lock().unwrap();
            assert_eq!(advances.len(), 8);
            for messages in &advances[1..] {
                assert!(
                    messages
                        .iter()
                        .any(
                            |message| message.tool_call_id.as_deref() == Some("saved-write")
                                || message
                                    .text_content()
                                    .is_some_and(|text| text.contains("saved-write")
                                        && text.contains("Succeeded"))
                        ),
                    "read-only calls cannot erase the confirmed write"
                );
            }
        }
        let memo = engine.export(None).await.unwrap();
        assert!(memo.payload.taskline.iter().any(|entry| matches!(&entry.event,
            TaskEvent::ContextCompactionFailed { reason, .. }
                if reason.starts_with("summary fallback reused after earlier failure in this run:"))));
        let resume_at = memo
            .payload
            .taskline
            .iter()
            .rev()
            .find_map(|entry| match entry.event {
                TaskEvent::ToolResulted { turn_id: 7, .. } => Some(entry.seq),
                _ => None,
            })
            .unwrap();
        let checkpoint = engine.export(Some(resume_at)).await.unwrap();
        let resume_dir = tempdir().unwrap();
        let resumed_model = LocalModel::new(vec![Ok(ModelReply::text("resumed"))], mode);
        let mut config = EngineConfig::new(resume_dir.path());
        config.system_prompt = "s".repeat(270);
        config.model_timeout = timeout;
        let loaded = Engine::load_with_policy(
            config,
            resumed_model.clone(),
            registry(effects.clone()),
            &checkpoint,
            Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)),
        )
        .unwrap();
        assert_eq!(
            terminal(loaded.resume().await.unwrap()).await,
            (RunStatus::Done, "resumed".into())
        );
        assert!(
            resumed_model.summaries.lock().unwrap().is_empty(),
            "same-run recovery must retain the failed-summary decision"
        );
        assert_eq!(effects.lock().unwrap().len(), 7);
        assert_eq!(
            terminal(engine.continue_task("new request".into()).await.unwrap()).await,
            (RunStatus::Done, "next request finished".into())
        );
        assert_eq!(
            model.summaries.lock().unwrap().len(),
            2,
            "a later user request may try an optional summary again"
        );
        assert_eq!(effects.lock().unwrap().len(), 8);
    }
}

#[tokio::test]
async fn optional_summary_shares_one_deadline_across_leaves_and_continues() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![
            Ok(call(
                "saved",
                "project.apply",
                json!({"payload":"大".repeat(4000)}),
            )),
            Ok(ModelReply::text("continued")),
        ],
        SummaryMode::Slow(Duration::from_millis(200)),
    );
    let engine = engine_with_timeout(
        dir.path(),
        model.clone(),
        effects.clone(),
        Duration::from_millis(300),
    );
    let started = std::time::Instant::now();
    assert_eq!(
        terminal(engine.submit("save".into()).await.unwrap()).await,
        (RunStatus::Done, "continued".into())
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!((1..=2).contains(&model.summaries.lock().unwrap().len()));
    assert_eq!(effects.lock().unwrap().len(), 1);
    let memo = engine.export(None).await.unwrap();
    assert!(memo.payload.taskline.iter().any(|e| matches!(&e.event,
        TaskEvent::ContextCompactionFailed { reason, .. } if reason.contains("deadline_exceeded") && reason.contains("deadline_ms=300"))));
}

#[tokio::test]
async fn cancelling_optional_summary_finalizes_attempt_without_advancing_or_repeating_write() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![
            Ok(call(
                "saved",
                "project.apply",
                json!({"payload":"大".repeat(1800)}),
            )),
            Ok(ModelReply::text("你好")),
        ],
        SummaryMode::Slow(Duration::from_secs(60)),
    );
    let engine = engine(dir.path(), model.clone(), effects.clone());
    let (handle, mut events) = engine.submit("save".into()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = events.recv().await {
            if matches!(
                event.event,
                Event::ModelUsage {
                    purpose: ModelRequestPurpose::Compaction,
                    state: ModelAttemptState::InProgress,
                    ..
                }
            ) {
                handle.cancel().await.unwrap();
                break;
            }
        }
        while events.recv().await.is_some() {}
    })
    .await
    .unwrap();
    assert_eq!(handle.status(), RunStatus::Cancelled);
    assert_eq!(model.advances.lock().unwrap().len(), 1);
    let memo = engine.export(None).await.unwrap();
    assert!(!memo.payload.taskline.iter().any(|e| matches!(
        e.event,
        TaskEvent::ContextCompacted { .. } | TaskEvent::ContextCompactionFailed { .. }
    )));
    assert!(memo.payload.taskline.iter().any(|e| matches!(&e.event,
        TaskEvent::ModelUsageSnapshot { snapshot } if snapshot.purpose == ModelRequestPurpose::Compaction && snapshot.state == ModelAttemptState::Cancelled)));
    // The existing succeeded effect is in the journal; only a later model
    // request is made. Bound this next optional summary by a small deadline.
    let memo_dir = tempdir().unwrap();
    let mut config = EngineConfig::new(memo_dir.path());
    config.model_timeout = Duration::from_millis(20);
    config.system_prompt = "s".repeat(270);
    let loaded = Engine::load_with_policy(
        config,
        model,
        registry(effects.clone()),
        &memo,
        Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)),
    )
    .unwrap();
    assert_eq!(
        terminal(loaded.continue_task("你好".into()).await.unwrap()).await,
        (RunStatus::Done, "你好".into())
    );
    assert_eq!(effects.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_503_after_a_successful_write_allows_later_hello_without_replaying_effects() {
    let dir = tempdir().unwrap();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let model = LocalModel::new(
        vec![
            Ok(call("saved", "project.apply", json!({"color":"#ff0000"}))),
            Err(ModelError::Http {
                status: 503,
                body: "no_available_channel".into(),
            }),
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
    assert_eq!(model.advances.lock().unwrap().len(), 3);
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
