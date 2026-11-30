//! Durable host storage exercises the same engine and recovery as native files.
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};
use async_trait::async_trait;
use mako_core::*;
use mako_core::taskmemo::storage::Persistence;
use serde_json::json;

#[derive(Default)]
struct Store {
    snapshot: Mutex<Option<Envelope>>,
    reject_intent: bool,
}
#[async_trait]
impl Persistence for Store {
    async fn commit(&self, envelope: &Envelope, expected: u64) -> Result<(), String> {
        let mut saved = self.snapshot.lock().unwrap();
        let seq = saved.as_ref().map(|v| v.payload.snapshot_upto_seq).unwrap_or(0);
        if expected != seq { return Err("conflict".into()); }
        if self.reject_intent && envelope.payload.taskline.iter().any(|e| matches!(e.event, TaskEvent::ToolExecutionStarted { .. })) {
            return Err("private-host-rejection-must-not-escape".into());
        }
        *saved = Some(envelope.clone());
        Ok(())
    }
}

struct Model(AtomicUsize);
#[async_trait]
impl ModelClient for Model {
    async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<ModelReply, ModelError> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(ModelReply { text: None, tool_calls: vec![ToolCall::new("write-1", "counter.write", json!({}))] })
        } else { Ok(ModelReply::text("finished")) }
    }
}
struct Write {
    store: Arc<Store>,
    effects: Arc<AtomicUsize>,
    spec: ToolSpec,
}
#[async_trait]
impl Tool for Write {
    fn spec(&self) -> &ToolSpec { &self.spec }
    fn effect(&self) -> ToolEffect { ToolEffect::SideEffect }
    async fn execute(&self, _: serde_json::Value) -> Result<ToolOutput, ToolError> {
        assert!(self.store.snapshot.lock().unwrap().as_ref().unwrap().payload.taskline.iter().any(|e| matches!(&e.event,
            TaskEvent::ToolExecutionStarted { call_id, .. } if call_id == "write-1")));
        self.effects.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::success(DetailKind::Generic, b"confirmed-once".to_vec(), "saved"))
    }
}
fn engine(store: Arc<Store>, effects: Arc<AtomicUsize>, model: Arc<Model>, envelope: Option<&Envelope>) -> Engine {
    let mut tools = ToolRegistry::new();
    tools.register(Write { store: store.clone(), effects, spec: ToolSpec {
        name: "counter.write".into(), description: "write once".into(), parameters: json!({"type":"object"}), idempotent: false,
    }}).unwrap();
    Engine::with_persistence(EngineConfig::new("host-task"), model, tools,
        Arc::new(SimpleToolPolicy::new(Vec::new(), ApprovalMode::FullAccess)), store, envelope).unwrap()
}
async fn terminal((handle, mut events): (RunHandle, EventStream)) -> RunStatus {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            assert!(!serde_json::to_string(&event).unwrap().contains("private-host-rejection"));
            if matches!(event.event, Event::Done { .. } | Event::Error { .. }) { return handle.status(); }
        }
        panic!("missing terminal event")
    }).await.unwrap()
}

#[tokio::test]
async fn host_commit_precedes_side_effect_and_recovery_does_not_repeat_it() {
    let store = Arc::new(Store::default());
    let effects = Arc::new(AtomicUsize::new(0));
    let engine = engine(store.clone(), effects.clone(), Arc::new(Model(AtomicUsize::new(0))), None);
    assert_eq!(terminal(engine.submit("write".into()).await.unwrap()).await, RunStatus::Done);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let exported = engine.export(None).await.unwrap();
    assert_eq!(store.snapshot.lock().unwrap().as_ref().unwrap(), &exported);
    let result_seq = exported.payload.taskline.iter().find(|e| matches!(e.event, TaskEvent::ToolResulted { .. })).unwrap().seq;
    let checkpoint = engine.export(Some(result_seq)).await.unwrap();
    let next_store = Arc::new(Store { snapshot: Mutex::new(Some(checkpoint.clone())), reject_intent: false });
    let recovered = self::engine(next_store, effects.clone(), Arc::new(Model(AtomicUsize::new(1))), Some(&checkpoint));
    assert_eq!(terminal(recovered.resume().await.unwrap()).await, RunStatus::Done);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(recovered.conversation(0, 100).unwrap().items.len(), engine.conversation(0, 100).unwrap().items.len());
}

#[tokio::test]
async fn rejected_write_intent_poisoning_blocks_effects_and_future_requests() {
    let store = Arc::new(Store { reject_intent: true, ..Default::default() });
    let effects = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(Model(AtomicUsize::new(0)));
    let engine = engine(store, effects.clone(), model.clone(), None);
    assert_eq!(terminal(engine.submit("write".into()).await.unwrap()).await, RunStatus::Failed);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    assert!(engine.continue_task("hello".into()).await.is_err());
    assert!(engine.export(None).await.is_err());
}
