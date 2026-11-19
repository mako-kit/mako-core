use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};

use super::errors::*;
use super::funcs::*;
use super::handles::{MakoEngine, MakoRun};
use crate::capability::mcp::{McpConnection, McpTransport};
use crate::capability::{McpConnector, McpError, McpServerSpec};
use crate::model::{ContentBlock, Message, ModelClient, ModelError, ModelReply, ToolCall};
use crate::taskmemo::detailbook::{DetailBook, DetailKind, FsDetailBook};
use crate::taskmemo::taskline::{FsTaskLine, TaskEvent, TaskLine};
use crate::taskmemo::ImageSource;
use crate::{
    Engine, EngineConfig, Tool, ToolEffect, ToolExecution, ToolOutput, ToolRegistry, ToolSpec,
};

static TEST_API_KEY: Once = Once::new();

fn set_test_api_key() {
    TEST_API_KEY.call_once(|| std::env::set_var("MAKO_API_KEY", "test-api-key"));
}

fn runtime() -> Arc<Runtime> {
    Arc::new(Builder::new_multi_thread().enable_all().build().unwrap())
}

fn cabi_engine(
    taskdir: &std::path::Path,
    model: Arc<dyn ModelClient>,
    tools: ToolRegistry,
) -> Box<MakoEngine> {
    let engine = Engine::new(EngineConfig::new(taskdir), model, tools).unwrap();
    Box::new(MakoEngine {
        engine,
        rt: runtime(),
        image_support: false,
        _connections: Vec::new(),
    })
}

struct ScriptModel {
    replies: Mutex<VecDeque<ModelReply>>,
    seen: Mutex<Vec<Vec<Message>>>,
    tools_seen: Mutex<Vec<Vec<ToolSpec>>>,
    context_tokens: Option<u32>,
}

impl ScriptModel {
    fn new(replies: Vec<ModelReply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
            tools_seen: Mutex::new(Vec::new()),
            context_tokens: None,
        })
    }

    fn with_context(replies: Vec<ModelReply>, context_tokens: u32) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
            tools_seen: Mutex::new(Vec::new()),
            context_tokens: Some(context_tokens),
        })
    }
}

#[async_trait]
impl ModelClient for ScriptModel {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        self.seen.lock().unwrap().push(messages.to_vec());
        self.tools_seen.lock().unwrap().push(tools.to_vec());
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ModelReply::text("done")))
    }

    fn resolve_run_options(
        &self,
        options: &crate::RunOptions,
    ) -> Result<crate::ResolvedRunOptions, ModelError> {
        let mut resolved = crate::ResolvedRunOptions {
            routing: None,
            model: None,
            requested_reasoning_effort: options
                .reasoning_effort
                .unwrap_or(crate::ReasoningEffort::Auto),
            reasoning_request: crate::ReasoningRequest::Omitted,
            context_profile: Default::default(),
        };
        if let Some(tokens) = self.context_tokens {
            resolved.context_profile.effective_context_tokens = tokens;
        }
        Ok(resolved)
    }
}

struct GatedModel {
    replies: Mutex<VecDeque<ModelReply>>,
    calls: AtomicUsize,
    started: AtomicBool,
    release: AtomicBool,
}

impl GatedModel {
    fn new(replies: Vec<ModelReply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            calls: AtomicUsize::new(0),
            started: AtomicBool::new(false),
            release: AtomicBool::new(false),
        })
    }

    fn wait_started(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.started.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "model call did not start");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl ModelClient for GatedModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.started.store(true, Ordering::SeqCst);
            while !self.release.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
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

struct SlowModel;

#[async_trait]
impl ModelClient for SlowModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(ModelReply::text("too late"))
    }
}

struct PanicModel;

#[async_trait]
impl ModelClient for PanicModel {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        panic!("background model panic")
    }
}

struct ConfirmTool {
    spec: ToolSpec,
    calls: Arc<AtomicUsize>,
}

impl ConfirmTool {
    fn new(calls: Arc<AtomicUsize>) -> Self {
        Self {
            spec: ToolSpec {
                name: "confirm".into(),
                description: "confirmation test tool".into(),
                parameters: json!({"type": "object"}),
                idempotent: true,
            },
            calls,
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

    async fn execute(&self, _args: Value) -> Result<ToolOutput, crate::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::success(
            DetailKind::Generic,
            b"confirmed".to_vec(),
            "confirmed",
        ))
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
                description: "echo test tool".into(),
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

    async fn execute(&self, _args: Value) -> Result<ToolOutput, crate::ToolError> {
        Ok(ToolOutput::success(
            DetailKind::FileRead,
            b"echoed".to_vec(),
            "echoed",
        ))
    }
}

fn poll_bytes(run: *mut MakoRun, cap: usize) -> (i32, Vec<u8>, usize) {
    let mut buffer = vec![0u8; cap];
    let mut len = 0usize;
    let buffer_ptr = if cap == 0 {
        ptr::null_mut()
    } else {
        buffer.as_mut_ptr()
    };
    let code = mako_poll_event(run, buffer_ptr, cap, &mut len);
    if code == MAKO_POLL_OK {
        buffer.truncate(len);
    }
    (code, buffer, len)
}

fn poll_host_bytes(engine: *mut MakoEngine, cap: usize) -> (i32, Vec<u8>, usize) {
    let mut buffer = vec![0u8; cap];
    let mut len = 0usize;
    let buffer_ptr = if cap == 0 {
        ptr::null_mut()
    } else {
        buffer.as_mut_ptr()
    };
    let code = mako_poll_host_tool(engine, buffer_ptr, cap, &mut len);
    if code == MAKO_POLL_OK {
        buffer.truncate(len);
    }
    (code, buffer, len)
}

fn host_manifest(effect: &str, timeout_ms: u64) -> String {
    json!({
        "schema_version": 1,
        "provider": "mako-tools",
        "tools": [{
            "name": "mako__project__check",
            "description": "check project",
            "input_schema": {"type": "object"},
            "effect": effect,
            "timeout_ms": timeout_ms
        }]
    })
    .to_string()
}

fn wait_host_message(engine: *mut MakoEngine) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "host tool call did not arrive");
        let (code, _, needed) = poll_host_bytes(engine, 0);
        match code {
            MAKO_POLL_EMPTY => thread::sleep(Duration::from_millis(1)),
            MAKO_POLL_BUFFER_TOO_SMALL => {
                let (retry, bytes, _) = poll_host_bytes(engine, needed);
                assert_eq!(retry, MAKO_POLL_OK);
                return serde_json::from_slice(&bytes).unwrap();
            }
            other => panic!("unexpected host poll code: {other}"),
        }
    }
}

fn parse_event(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

fn event_type(value: &Value) -> &str {
    value["event"]["type"].as_str().unwrap()
}

fn drain_until_closed(run: *mut MakoRun) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut events = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "event stream did not close");
        let (code, bytes, needed) = poll_bytes(run, 1024 * 1024);
        match code {
            MAKO_POLL_OK => events.push(parse_event(&bytes)),
            MAKO_POLL_EMPTY => thread::sleep(Duration::from_millis(5)),
            MAKO_POLL_BUFFER_TOO_SMALL => {
                let (retry, bytes, _) = poll_bytes(run, needed);
                assert_eq!(retry, MAKO_POLL_OK);
                events.push(parse_event(&bytes));
            }
            MAKO_POLL_CLOSED => return events,
            other => panic!("unexpected poll code: {other}"),
        }
    }
}

#[test]
fn host_tool_cabi_round_trip_preserves_structured_result_and_abi_state() {
    let dir = TempDir::new().unwrap();
    let model = ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "call-1",
            "mako__project__check",
            json!({"project": "demo"}),
        )]),
        ModelReply::text("finished"),
    ]);
    let mut engine = cabi_engine(dir.path(), model.clone(), ToolRegistry::new());
    let engine_ptr = &mut *engine as *mut MakoEngine;
    let manifest = host_manifest("read_only", 1_000);
    assert_eq!(
        mako_register_host_tools(engine_ptr, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );

    let goal = b"check the project";
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit(engine_ptr, goal.as_ptr(), goal.len(), &mut run),
        MAKO_OK
    );
    assert_eq!(
        mako_register_host_tools(engine_ptr, manifest.as_ptr(), manifest.len()),
        MAKO_ERR_STATE_MISUSE
    );

    let request = wait_host_message(engine_ptr);
    assert_eq!(request["type"], "call");
    assert_eq!(request["call_id"], "call-1");
    assert!(request["operation_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(request["arguments"]["project"], "demo");
    let request_id = request["request_id"].as_str().unwrap();
    let invalid_result = json!({"ok": true, "summary": "missing content"}).to_string();
    assert_eq!(
        mako_complete_host_tool(
            engine_ptr,
            request_id.as_ptr(),
            request_id.len(),
            invalid_result.as_ptr(),
            invalid_result.len(),
        ),
        MAKO_ERR_INVALID_ARG
    );
    let result = json!({
        "ok": true,
        "content": {"revision": 18, "invalidated": ["cam"]},
        "summary": "checked revision 18",
        "metadata": {"source": "fake-host"}
    })
    .to_string();
    assert_eq!(
        mako_complete_host_tool(
            engine_ptr,
            request_id.as_ptr(),
            request_id.len(),
            result.as_ptr(),
            result.len(),
        ),
        MAKO_OK
    );
    assert_eq!(
        mako_complete_host_tool(
            engine_ptr,
            request_id.as_ptr(),
            request_id.len(),
            result.as_ptr(),
            result.len(),
        ),
        MAKO_ERR_STATE_MISUSE
    );

    let events = drain_until_closed(run);
    assert!(events.iter().any(|event| {
        event_type(event) == "action_result" && event["event"]["summary"] == "checked revision 18"
    }));
    assert!(events.iter().any(|event| event_type(event) == "done"));
    let seen = model.seen.lock().unwrap();
    let tool_message = seen
        .last()
        .unwrap()
        .iter()
        .find(|message| message.role == "tool")
        .unwrap()
        .text_content()
        .unwrap();
    assert!(tool_message.contains("\"revision\":18"));
    assert!(model.tools_seen.lock().unwrap()[0]
        .iter()
        .any(|tool| tool.name == "mako__project__check"));
    mako_run_destroy(run);
}

#[test]
fn host_tool_cabi_http_round_trip_preserves_protocol_under_context_budget() {
    let first = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call-table",
                    "type": "function",
                    "function": {
                        "name": "test__inspect",
                        "arguments": "{\"project\":\"demo\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let second = json!({
        "choices": [{
            "index": 0,
            "delta": {"content": "SDK table completed"},
            "finish_reason": "stop"
        }]
    });
    let stream_body = |chunk: Value| format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let (base_url, requests, server) =
        local_stream_server_with_bodies(vec![stream_body(first), stream_body(second)]);

    let temp = TempDir::new().unwrap();
    let config = json!({
        "taskdir": temp.path().join("task").to_string_lossy(),
        "base_url": base_url,
        "model": "fake-tool-model",
        "builtin_tools": false
    })
    .to_string();
    let key = b"fake-tool-key";
    let mut engine = ptr::null_mut();
    assert_eq!(
        mako_engine_create_with_api_key(
            config.as_ptr(),
            config.len(),
            key.as_ptr(),
            key.len(),
            &mut engine,
        ),
        MAKO_OK
    );
    assert_eq!(
        mako_register_host_tools(
            engine,
            TEST_HOST_MANIFEST.as_ptr(),
            TEST_HOST_MANIFEST.len(),
        ),
        MAKO_OK
    );

    let goal = b"generate the table";
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit(engine, goal.as_ptr(), goal.len(), &mut run),
        MAKO_OK
    );
    let request = wait_host_message(engine);
    assert_eq!(request["call_id"], "call-table");
    assert_eq!(request["tool"], "test__inspect");
    assert_eq!(request["arguments"]["project"], "demo");

    let result = json!({
        "ok": true,
        "content": {
            "tableLengthMm": 1250,
            "zz_payload": "x".repeat(20_000)
        },
        "summary": "generated table at 1250 mm"
    })
    .to_string();
    let request_id = request["request_id"].as_str().unwrap();
    assert_eq!(
        mako_complete_host_tool(
            engine,
            request_id.as_ptr(),
            request_id.len(),
            result.as_ptr(),
            result.len(),
        ),
        MAKO_OK
    );

    let events = drain_until_closed(run);
    assert!(events.iter().any(|event| {
        event_type(event) == "done" && event["event"]["answer"] == "SDK table completed"
    }));
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();

    let captured: Vec<_> = requests.try_iter().collect();
    assert_eq!(captured.len(), 2);
    assert!(captured
        .iter()
        .all(|request| request.authorization == "Bearer fake-tool-key"));
    let second_request: Value = serde_json::from_str(&captured[1].body).unwrap();
    let messages = second_request["messages"].as_array().unwrap();
    let assistant_index = messages
        .iter()
        .position(|message| message["role"] == "assistant")
        .unwrap();
    let tool_index = messages
        .iter()
        .position(|message| message["role"] == "tool")
        .unwrap();
    assert!(assistant_index < tool_index);
    let assistant = &messages[assistant_index];
    assert_eq!(assistant["tool_calls"][0]["id"], "call-table");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        "test__inspect"
    );
    assert_eq!(
        assistant["tool_calls"][0]["function"]["arguments"],
        r#"{"project":"demo"}"#
    );
    let tool = &messages[tool_index];
    assert_eq!(tool["tool_call_id"], "call-table");
    assert!(
        tool["content"].as_str().unwrap().contains("1250"),
        "tool message lost the result preview: {tool}"
    );
}

#[test]
fn host_tool_cabi_http_round_trip_preserves_multiple_results_and_errors() {
    let tool_calls: Vec<_> = (1..=4)
        .map(|index| {
            json!({
                "index": index - 1,
                "id": format!("call-{index}"),
                "type": "function",
                "function": {
                    "name": "test__inspect",
                    "arguments": format!(r#"{{"step":{index}}}"#)
                }
            })
        })
        .collect();
    let first = json!({
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": tool_calls},
            "finish_reason": "tool_calls"
        }]
    });
    let second = json!({
        "choices": [{
            "index": 0,
            "delta": {"content": "multi-tool complete"},
            "finish_reason": "stop"
        }]
    });
    let stream_body = |chunk: Value| format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let (base_url, requests, server) =
        local_stream_server_with_bodies(vec![stream_body(first), stream_body(second)]);
    let temp = TempDir::new().unwrap();
    let config = json!({
        "taskdir": temp.path().join("task").to_string_lossy(),
        "base_url": base_url,
        "model": "fake-multi-tool",
        "builtin_tools": false
    })
    .to_string();
    let key = b"fake-tool-key";
    let mut engine = ptr::null_mut();
    assert_eq!(
        mako_engine_create_with_api_key(
            config.as_ptr(),
            config.len(),
            key.as_ptr(),
            key.len(),
            &mut engine,
        ),
        MAKO_OK
    );
    assert_eq!(
        mako_register_host_tools(
            engine,
            TEST_HOST_MANIFEST.as_ptr(),
            TEST_HOST_MANIFEST.len(),
        ),
        MAKO_OK
    );
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit(engine, b"inspect".as_ptr(), 7, &mut run),
        MAKO_OK
    );

    for index in 1..=4 {
        let request = wait_host_message(engine);
        assert_eq!(request["call_id"], format!("call-{index}"));
        let result = if index == 3 {
            json!({
                "ok": false,
                "error": {
                    "code": "failed",
                    "message": "fixture failure",
                    "retryable": false,
                    "details": {"step": index}
                }
            })
        } else {
            json!({
                "ok": true,
                "content": {"step": index, "status": "ok"},
                "summary": format!("step {index} complete")
            })
        }
        .to_string();
        let request_id = request["request_id"].as_str().unwrap();
        assert_eq!(
            mako_complete_host_tool(
                engine,
                request_id.as_ptr(),
                request_id.len(),
                result.as_ptr(),
                result.len(),
            ),
            MAKO_OK
        );
    }

    let events = drain_until_closed(run);
    assert!(events.iter().any(|event| {
        event_type(event) == "done" && event["event"]["answer"] == "multi-tool complete"
    }));
    assert!(events.iter().any(|event| {
        event_type(event) == "action_result"
            && event["event"]["call_id"] == "call-3"
            && event["event"]["is_error"] == true
    }));
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();

    let captured: Vec<_> = requests.try_iter().collect();
    assert_eq!(captured.len(), 2);
    let second_request: Value = serde_json::from_str(&captured[1].body).unwrap();
    let messages = second_request["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["tool_calls"].as_array().unwrap().len(), 4);
    let tools: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(tools.len(), 4);
    for (index, tool) in tools.iter().enumerate() {
        assert_eq!(tool["tool_call_id"], format!("call-{}", index + 1));
    }
    assert!(tools[2]["content"]
        .as_str()
        .unwrap()
        .contains("fixture failure"));
}

#[test]
fn host_tool_cabi_compaction_bounds_fallback_before_recent_protocol() {
    let stream_body = |chunk: Value| format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let mut responses = Vec::new();
    for index in 1..=7 {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": format!("call-{index}"),
                        "type": "function",
                        "function": {
                            "name": "test__inspect",
                            "arguments": format!(r#"{{"step":{index}}}"#)
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        responses.push(LocalHttpResponse {
            status: 200,
            content_type: "text/event-stream",
            body: stream_body(chunk),
        });
    }
    responses.push(LocalHttpResponse {
        status: 503,
        content_type: "application/json",
        body: json!({"error":{"code":"no_available_channel","message":"synthetic-summary-secret"}})
            .to_string(),
    });
    responses.push(LocalHttpResponse {
        status: 200,
        content_type: "text/event-stream",
        body: stream_body(json!({
            "choices": [{
                "index": 0,
                "delta": {"content": "compaction recovery complete"},
                "finish_reason": "stop"
            }]
        })),
    });
    let (base_url, requests, server) = local_http_server_with_responses(responses);

    let temp = TempDir::new().unwrap();
    let config = json!({
        "taskdir": temp.path().join("task").to_string_lossy(),
        "base_url": base_url,
        "model": "fake-compaction-model",
        "builtin_tools": false
    })
    .to_string();
    let key = b"fake-tool-key";
    let mut engine = ptr::null_mut();
    assert_eq!(
        mako_engine_create_with_api_key(
            config.as_ptr(),
            config.len(),
            key.as_ptr(),
            key.len(),
            &mut engine,
        ),
        MAKO_OK
    );
    assert_eq!(
        mako_register_host_tools(
            engine,
            TEST_HOST_MANIFEST.as_ptr(),
            TEST_HOST_MANIFEST.len(),
        ),
        MAKO_OK
    );
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit(engine, b"inspect repeatedly".as_ptr(), 18, &mut run),
        MAKO_OK
    );

    for index in 1..=7 {
        let request = wait_host_message(engine);
        assert_eq!(request["call_id"], format!("call-{index}"));
        let result = json!({
            "ok": true,
            "content": {"step": index, "status": "ok"},
            "summary": format!("step {index} complete")
        })
        .to_string();
        let request_id = request["request_id"].as_str().unwrap();
        assert_eq!(
            mako_complete_host_tool(
                engine,
                request_id.as_ptr(),
                request_id.len(),
                result.as_ptr(),
                result.len(),
            ),
            MAKO_OK
        );
    }

    let events = drain_until_closed(run);
    assert!(events.iter().any(|event| {
        event_type(event) == "done" && event["event"]["answer"] == "compaction recovery complete"
    }));
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();

    let entries = FsTaskLine::open_read_only(temp.path().join("task"))
        .unwrap()
        .replay()
        .unwrap();
    assert!(entries.iter().any(|entry| matches!(&entry.event,
        TaskEvent::ContextCompactionFailed { reason, .. }
            if reason.contains("http_failure; http_status=Some(503)") && reason.contains("retryable=true") && !reason.contains("synthetic-summary-secret"))));
    let captured: Vec<_> = requests.try_iter().collect();
    assert_eq!(captured.len(), 9);
    let compaction_request: Value = serde_json::from_str(&captured[7].body).unwrap();
    assert_eq!(compaction_request["stream"], false);
    assert!(compaction_request.get("tools").is_none());
    let final_request: Value = serde_json::from_str(&captured[8].body).unwrap();
    assert_eq!(final_request["stream"], true);
    let messages = final_request["messages"].as_array().unwrap();
    assert!(messages.iter().any(|message| {
        message["content"].as_str().is_some_and(|content| {
            content.starts_with("Earlier task history summary:")
                && content.contains("Summary unavailable")
                && content.contains("TaskLine")
        })
    }));
    let assistant_calls: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "assistant" && message.get("tool_calls").is_some())
        .collect();
    let tool_results: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(assistant_calls.len(), 6);
    assert_eq!(tool_results.len(), 6);
    for (index, (assistant, tool)) in assistant_calls.iter().zip(&tool_results).enumerate() {
        let expected = format!("call-{}", index + 2);
        assert_eq!(assistant["tool_calls"][0]["id"], expected);
        assert_eq!(tool["tool_call_id"], expected);
    }
}

#[test]
fn temporary_http_failures_keep_status_and_retryability_without_stream_fallback() {
    let (base_url, requests, server) = local_http_server_with_responses(vec![
        LocalHttpResponse { status: 502, content_type: "application/json", body: "{}".into() },
        LocalHttpResponse { status: 503, content_type: "application/json", body: json!({"error":{"code":"no_available_channel","message":"没有配置支持该模型的渠道"}}).to_string() },
        LocalHttpResponse { status: 504, content_type: "application/json", body: "{}".into() },
        LocalHttpResponse { status: 200, content_type: "text/event-stream", body: "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\ndata: [DONE]\n\n".into() },
    ]);
    let temp = TempDir::new().unwrap();
    let config = json!({"taskdir":temp.path().join("task"),"base_url":base_url,"model":"fake","builtin_tools":false}).to_string();
    let mut engine = ptr::null_mut();
    let key = b"local-fake-key";
    assert_eq!(
        mako_engine_create_with_api_key(
            config.as_ptr(),
            config.len(),
            key.as_ptr(),
            key.len(),
            &mut engine
        ),
        MAKO_OK
    );
    for (index, (status, reason)) in [
        (502, "endpoint_unreachable"),
        (503, "endpoint_unreachable"),
        (504, "timeout"),
        (200, ""),
    ]
    .into_iter()
    .enumerate()
    {
        let mut run = ptr::null_mut();
        let goal = "你好";
        let code = if index == 0 {
            mako_submit(engine, goal.as_ptr(), goal.len(), &mut run)
        } else {
            mako_continue_task(engine, goal.as_ptr(), goal.len(), &mut run)
        };
        assert_eq!(code, MAKO_OK);
        let events = drain_until_closed(run);
        if status == 200 {
            assert!(events
                .iter()
                .any(|e| event_type(e) == "done" && e["event"]["answer"] == "你好"));
        } else {
            let error = events.iter().find(|e| event_type(e) == "error").unwrap();
            assert_eq!(error["event"]["reason"], reason);
            assert_eq!(error["event"]["http_status"], status);
            assert_eq!(error["event"]["retryable"], true);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| event_type(e) == "model_usage" && e["event"]["state"] == "failed")
                .count(),
            usize::from(status != 200)
        );
        mako_run_destroy(run);
    }
    mako_engine_destroy(engine);
    server.join().unwrap();
    let captured = requests.try_iter().collect::<Vec<_>>();
    assert_eq!(
        captured.len(),
        4,
        "one physical request per explicit caller attempt"
    );
    for request in captured {
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["stream"], true);
    }
}

#[test]
fn invalid_manifest_is_atomic_and_does_not_consume_registration() {
    let dir = TempDir::new().unwrap();
    let model = ScriptModel::new(vec![ModelReply::text("done")]);
    let mut engine = cabi_engine(dir.path(), model, ToolRegistry::new());
    let engine_ptr = &mut *engine as *mut MakoEngine;
    let invalid = json!({
        "schema_version": 1,
        "provider": "mako-tools",
        "tools": [
            {
                "name": "duplicate",
                "description": "one",
                "input_schema": {"type": "object"},
                "effect": "read_only",
                "timeout_ms": 1000
            },
            {
                "name": "duplicate",
                "description": "two",
                "input_schema": {"type": "object"},
                "effect": "read_only",
                "timeout_ms": 1000
            }
        ]
    })
    .to_string();
    assert_eq!(
        mako_register_host_tools(engine_ptr, invalid.as_ptr(), invalid.len()),
        MAKO_ERR_INVALID_ARG
    );

    let valid = host_manifest("read_only", 1_000);
    assert_eq!(
        mako_register_host_tools(engine_ptr, valid.as_ptr(), valid.len()),
        MAKO_OK
    );
    assert_eq!(
        mako_register_host_tools(engine_ptr, valid.as_ptr(), valid.len()),
        MAKO_ERR_STATE_MISUSE
    );
}

#[test]
fn side_effect_is_not_dispatched_before_host_approval() {
    let dir = TempDir::new().unwrap();
    let model = ScriptModel::new(vec![ModelReply::calls(vec![ToolCall::new(
        "call-1",
        "mako__project__check",
        json!({}),
    )])]);
    let mut engine = cabi_engine(dir.path(), model, ToolRegistry::new());
    let engine_ptr = &mut *engine as *mut MakoEngine;
    let manifest = host_manifest("side_effect", 1_000);
    assert_eq!(
        mako_register_host_tools(engine_ptr, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine_ptr, b"x".as_ptr(), 1, &mut run), MAKO_OK);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "confirmation event did not arrive"
        );
        let (code, bytes, needed) = poll_bytes(run, 4096);
        match code {
            MAKO_POLL_OK if event_type(&parse_event(&bytes)) == "need_confirm" => break,
            MAKO_POLL_OK => {}
            MAKO_POLL_EMPTY => thread::sleep(Duration::from_millis(1)),
            MAKO_POLL_BUFFER_TOO_SMALL => panic!("unexpected event size: {needed}"),
            other => panic!("unexpected poll code: {other}"),
        }
    }
    assert_eq!(poll_host_bytes(engine_ptr, 0).0, MAKO_POLL_EMPTY);
    assert_eq!(
        mako_decide(run, b"call-1".as_ptr(), 6, MAKO_DECISION_REJECT),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert!(events.iter().any(|event| event_type(event) == "done"));
    assert_eq!(poll_host_bytes(engine_ptr, 0).0, MAKO_POLL_EMPTY);
    mako_run_destroy(run);
}

#[test]
fn cancellation_removes_a_not_yet_delivered_host_call() {
    let dir = TempDir::new().unwrap();
    let model = ScriptModel::new(vec![ModelReply::calls(vec![ToolCall::new(
        "call-1",
        "mako__project__check",
        json!({}),
    )])]);
    let mut engine = cabi_engine(dir.path(), model, ToolRegistry::new());
    let engine_ptr = &mut *engine as *mut MakoEngine;
    let manifest = host_manifest("read_only", 1_000);
    assert_eq!(
        mako_register_host_tools(engine_ptr, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine_ptr, b"x".as_ptr(), 1, &mut run), MAKO_OK);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "host call did not become pending"
        );
        match poll_host_bytes(engine_ptr, 0).0 {
            MAKO_POLL_EMPTY => thread::sleep(Duration::from_millis(1)),
            MAKO_POLL_BUFFER_TOO_SMALL => break,
            other => panic!("unexpected host poll code: {other}"),
        }
    }
    assert_eq!(mako_cancel(run), MAKO_OK);
    let events = drain_until_closed(run);
    assert!(events
        .iter()
        .any(|event| { event_type(event) == "error" && event["event"]["reason"] == "cancelled" }));
    assert_eq!(poll_host_bytes(engine_ptr, 4096).0, MAKO_POLL_EMPTY);
    mako_run_destroy(run);
}

#[test]
fn timeout_removes_a_not_yet_delivered_host_call() {
    let dir = TempDir::new().unwrap();
    let model = ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "call-1",
            "mako__project__check",
            json!({}),
        )]),
        ModelReply::text("recovered"),
    ]);
    let mut engine = cabi_engine(dir.path(), model, ToolRegistry::new());
    let engine_ptr = &mut *engine as *mut MakoEngine;
    let manifest = host_manifest("read_only", 20);
    assert_eq!(
        mako_register_host_tools(engine_ptr, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine_ptr, b"x".as_ptr(), 1, &mut run), MAKO_OK);

    let events = drain_until_closed(run);
    assert!(events.iter().any(|event| {
        event_type(event) == "action_result" && event["event"]["error_reason"] == "timeout"
    }));
    assert_eq!(poll_host_bytes(engine_ptr, 4096).0, MAKO_POLL_EMPTY);
    mako_run_destroy(run);
}

#[test]
fn timeout_cancels_a_delivered_call_and_rejects_late_completion() {
    let dir = TempDir::new().unwrap();
    let model = ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "call-1",
            "mako__project__check",
            json!({}),
        )]),
        ModelReply::text("recovered"),
    ]);
    let mut engine = cabi_engine(dir.path(), model, ToolRegistry::new());
    let engine_ptr = &mut *engine as *mut MakoEngine;
    let manifest = host_manifest("read_only", 20);
    assert_eq!(
        mako_register_host_tools(engine_ptr, manifest.as_ptr(), manifest.len()),
        MAKO_OK
    );
    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine_ptr, b"x".as_ptr(), 1, &mut run), MAKO_OK);
    let request = wait_host_message(engine_ptr);
    let request_id = request["request_id"].as_str().unwrap();
    let _events = drain_until_closed(run);

    let result = json!({"ok": true, "content": {}, "summary": "late"}).to_string();
    assert_eq!(
        mako_complete_host_tool(
            engine_ptr,
            request_id.as_ptr(),
            request_id.len(),
            result.as_ptr(),
            result.len(),
        ),
        MAKO_ERR_STATE_MISUSE
    );
    let cancel = wait_host_message(engine_ptr);
    assert_eq!(cancel["type"], "cancel");
    assert_eq!(cancel["request_id"], request_id);
    assert_eq!(cancel["reason"], "timeout");
    mako_run_destroy(run);
}

fn wait_for_event(run: *mut MakoRun, wanted: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "event {wanted} not received");
        let (code, bytes, needed) = poll_bytes(run, 1024 * 1024);
        match code {
            MAKO_POLL_OK => {
                let event = parse_event(&bytes);
                if event_type(&event) == wanted {
                    return event;
                }
            }
            MAKO_POLL_EMPTY => thread::sleep(Duration::from_millis(5)),
            MAKO_POLL_BUFFER_TOO_SMALL => {
                let (retry, bytes, _) = poll_bytes(run, needed);
                assert_eq!(retry, MAKO_POLL_OK);
                let event = parse_event(&bytes);
                if event_type(&event) == wanted {
                    return event;
                }
            }
            MAKO_POLL_CLOSED => panic!("event stream closed before {wanted}"),
            other => panic!("unexpected poll code: {other}"),
        }
    }
}

fn read_last_error() -> String {
    let mut len = 0usize;
    assert_eq!(
        mako_last_error(ptr::null_mut(), 0, &mut len),
        MAKO_ERR_BUFFER_TOO_SMALL
    );
    let mut bytes = vec![0u8; len];
    assert_eq!(
        mako_last_error(bytes.as_mut_ptr(), bytes.len(), &mut len),
        MAKO_OK
    );
    bytes.truncate(len);
    String::from_utf8(bytes).unwrap()
}

struct CapturedHttpRequest {
    authorization: String,
    body: String,
}

struct LocalHttpResponse {
    status: u16,
    content_type: &'static str,
    body: String,
}

fn local_stream_server(
    request_count: usize,
) -> (
    String,
    mpsc::Receiver<CapturedHttpRequest>,
    thread::JoinHandle<()>,
) {
    let response_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: [DONE]\n\n"
    );
    local_stream_server_with_bodies(vec![response_body.to_owned(); request_count])
}

fn local_stream_server_with_bodies(
    response_bodies: Vec<String>,
) -> (
    String,
    mpsc::Receiver<CapturedHttpRequest>,
    thread::JoinHandle<()>,
) {
    local_http_server_with_responses(
        response_bodies
            .into_iter()
            .map(|body| LocalHttpResponse {
                status: 200,
                content_type: "text/event-stream",
                body,
            })
            .collect(),
    )
}

fn local_http_server_with_responses(
    responses: Vec<LocalHttpResponse>,
) -> (
    String,
    mpsc::Receiver<CapturedHttpRequest>,
    thread::JoinHandle<()>,
) {
    local_http_server_with_schedule(
        responses
            .into_iter()
            .map(|response| (Duration::ZERO, response))
            .collect(),
    )
}

fn local_http_server_with_schedule(
    responses: Vec<(Duration, LocalHttpResponse)>,
) -> (
    String,
    mpsc::Receiver<CapturedHttpRequest>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut writers = Vec::new();
        for (delay, response) in responses {
            let deadline = Instant::now() + Duration::from_secs(10);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "fake provider request timed out");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("fake provider accept failed: {err}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut bytes = Vec::new();
            let (header_end, content_length) = loop {
                let mut chunk = [0u8; 4096];
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0, "request closed before headers completed");
                bytes.extend_from_slice(&chunk[..count]);
                let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                break (header_end, content_length);
            };
            let body_start = header_end + 4;
            while bytes.len() < body_start + content_length {
                let mut chunk = [0u8; 4096];
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0, "request closed before body completed");
                bytes.extend_from_slice(&chunk[..count]);
            }
            let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
            let authorization = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_owned())
                })
                .expect("request must carry an Authorization header");
            let body =
                String::from_utf8(bytes[body_start..body_start + content_length].to_vec()).unwrap();
            sender
                .send(CapturedHttpRequest {
                    authorization,
                    body,
                })
                .unwrap();

            let response = format!(
                "HTTP/1.1 {} Fake\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.status,
                response.content_type,
                response.body.len(),
                response.body
            );
            writers.push(thread::spawn(move || {
                thread::sleep(delay);
                // A timed-out or cancelled request may have closed already.
                let _ = stream.write_all(response.as_bytes());
            }));
        }
        for writer in writers {
            writer.join().unwrap();
        }
    });
    (format!("http://{address}/v1"), receiver, handle)
}

#[path = "routing_tests.rs"]
mod routing_tests;

const TEST_HOST_MANIFEST: &[u8] = br#"{
  "schema_version": 1,
  "provider": "mako-tools",
  "tools": [{
    "name": "test__inspect",
    "description": "Inspect fake state",
    "input_schema": {"type": "object"},
    "effect": "read_only",
    "timeout_ms": 1000
  }]
}"#;

#[test]
fn create_returns_null_on_failure_and_creates_an_idle_engine() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let invalid = b"{not json";
    let mut engine = std::ptr::NonNull::<MakoEngine>::dangling().as_ptr();
    assert_eq!(
        mako_engine_create(invalid.as_ptr(), invalid.len(), &mut engine),
        MAKO_ERR_INVALID_ARG
    );
    assert!(engine.is_null());
    assert!(read_last_error().contains("invalid config JSON"));

    let config = json!({
        "taskdir": temp.path().join("task").to_string_lossy(),
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "context_profile": {
            "effective_context_tokens": 16384,
            "reserved_output_tokens": 2048,
            "estimator_id": "default-v1",
            "safety_margin_tokens": 256
        },
        "model_context_profiles": {
            "fake": {
                "effective_context_tokens": 32768,
                "reserved_output_tokens": 4096,
                "estimator_id": "fake-v1",
                "safety_margin_tokens": 128
            }
        },
        "builtin_tools": false
    })
    .to_string();
    assert_eq!(
        mako_engine_create(config.as_ptr(), config.len(), &mut engine),
        MAKO_OK
    );
    assert!(!engine.is_null());
    assert_eq!(mako_task_status(engine), MAKO_STATUS_IDLE);

    let mut contender = ptr::null_mut();
    assert_eq!(
        mako_engine_create(config.as_ptr(), config.len(), &mut contender),
        MAKO_ERR_STATE_MISUSE
    );
    assert!(contender.is_null());
    assert!(read_last_error().contains("task_busy"));

    mako_engine_destroy(engine);
    assert_eq!(
        mako_engine_create(config.as_ptr(), config.len(), &mut contender),
        MAKO_OK
    );
    mako_engine_destroy(contender);
}

#[test]
fn explicit_api_key_validation_is_stable_and_never_falls_back_to_the_environment() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let config = json!({
        "taskdir": temp.path().join("task").to_string_lossy(),
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "builtin_tools": false
    })
    .to_string();

    let cases: &[(*const u8, usize, &str)] = &[
        (
            ptr::null(),
            0,
            "api_key must not be empty or whitespace-only",
        ),
        (
            b" \t\n".as_ptr(),
            3,
            "api_key must not be empty or whitespace-only",
        ),
        (
            ptr::null(),
            1,
            "api_key pointer is null with non-zero length",
        ),
        ([0xff].as_ptr(), 1, "api_key is not valid UTF-8"),
    ];
    for &(key_ptr, key_len, expected) in cases {
        let mut engine = std::ptr::NonNull::<MakoEngine>::dangling().as_ptr();
        assert_eq!(
            mako_engine_create_with_api_key(
                config.as_ptr(),
                config.len(),
                key_ptr,
                key_len,
                &mut engine,
            ),
            MAKO_ERR_INVALID_ARG
        );
        assert!(engine.is_null());
        assert_eq!(read_last_error(), expected);

        engine = std::ptr::NonNull::<MakoEngine>::dangling().as_ptr();
        assert_eq!(
            mako_load_with_api_key(
                config.as_ptr(),
                config.len(),
                b"{}".as_ptr(),
                2,
                key_ptr,
                key_len,
                &mut engine,
            ),
            MAKO_ERR_INVALID_ARG
        );
        assert!(engine.is_null());
        assert_eq!(read_last_error(), expected);
    }

    let secret = b"last-error-secret";
    let mut engine = std::ptr::NonNull::<MakoEngine>::dangling().as_ptr();
    assert_eq!(
        mako_engine_create_with_api_key(
            b"{not-json".as_ptr(),
            b"{not-json".len(),
            secret.as_ptr(),
            secret.len(),
            &mut engine,
        ),
        MAKO_ERR_INVALID_ARG
    );
    assert!(engine.is_null());
    assert!(!read_last_error().contains(std::str::from_utf8(secret).unwrap()));

    let mcp_env_config = json!({
        "taskdir": temp.path().join("mcp-task").to_string_lossy(),
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "builtin_tools": false,
        "mcp_servers": [{
            "name": "demo",
            "command": "never-started",
            "env": ["PATH"]
        }]
    })
    .to_string();
    engine = std::ptr::NonNull::<MakoEngine>::dangling().as_ptr();
    assert_eq!(
        mako_engine_create_with_api_key(
            mcp_env_config.as_ptr(),
            mcp_env_config.len(),
            b"explicit".as_ptr(),
            8,
            &mut engine,
        ),
        MAKO_ERR_INVALID_ARG
    );
    assert!(engine.is_null());
    assert!(read_last_error().contains("do not read process environment"));
    assert_eq!(std::env::var("MAKO_API_KEY").unwrap(), "test-api-key");
}

#[test]
fn explicit_create_and_load_isolate_copied_keys_across_concurrent_engines() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let source = Box::into_raw(cabi_engine(
        &temp.path().join("source"),
        ScriptModel::new(vec![ModelReply::text("source answer")]),
        ToolRegistry::new(),
    ));
    let mut source_run = ptr::null_mut();
    assert_eq!(
        mako_submit(source, b"source".as_ptr(), 6, &mut source_run),
        MAKO_OK
    );
    drain_until_closed(source_run);
    mako_run_destroy(source_run);
    let envelope = export_envelope(source);
    mako_engine_destroy(source);

    let (base_url, requests, server) = local_stream_server(2);
    let create_key = "explicit-create-key-1".to_owned();
    let load_key = "explicit-load-key-2".to_owned();
    let create_config = json!({
        "taskdir": temp.path().join("created").to_string_lossy(),
        "base_url": base_url,
        "model": "fake",
        "builtin_tools": false
    })
    .to_string();
    let load_config = json!({
        "taskdir": temp.path().join("loaded").to_string_lossy(),
        "base_url": base_url,
        "model": "fake",
        "builtin_tools": false
    })
    .to_string();
    assert!(!create_config.contains(&create_key));
    assert!(!load_config.contains(&load_key));

    let create_key_for_thread = create_key.clone();
    let create = thread::spawn(move || {
        let mut key_bytes = create_key_for_thread.as_bytes().to_vec();
        let mut engine = ptr::null_mut();
        assert_eq!(
            mako_engine_create_with_api_key(
                create_config.as_ptr(),
                create_config.len(),
                key_bytes.as_ptr(),
                key_bytes.len(),
                &mut engine,
            ),
            MAKO_OK
        );
        key_bytes.fill(b'x');
        assert_eq!(
            mako_register_host_tools(
                engine,
                TEST_HOST_MANIFEST.as_ptr(),
                TEST_HOST_MANIFEST.len()
            ),
            MAKO_OK
        );
        let mut run = ptr::null_mut();
        assert_eq!(
            mako_submit(engine, b"create".as_ptr(), 6, &mut run),
            MAKO_OK
        );
        let events = serde_json::to_string(&drain_until_closed(run)).unwrap();
        mako_run_destroy(run);
        let exported = export_envelope(engine);
        mako_engine_destroy(engine);
        (events, exported)
    });

    let load_key_for_thread = load_key.clone();
    let load = thread::spawn(move || {
        let mut key_bytes = load_key_for_thread.as_bytes().to_vec();
        let mut engine = ptr::null_mut();
        assert_eq!(
            mako_load_with_api_key(
                load_config.as_ptr(),
                load_config.len(),
                envelope.as_ptr(),
                envelope.len(),
                key_bytes.as_ptr(),
                key_bytes.len(),
                &mut engine,
            ),
            MAKO_OK
        );
        key_bytes.fill(b'y');
        assert_eq!(
            mako_register_host_tools(
                engine,
                TEST_HOST_MANIFEST.as_ptr(),
                TEST_HOST_MANIFEST.len()
            ),
            MAKO_OK
        );
        let mut run = ptr::null_mut();
        assert_eq!(
            mako_continue_task(engine, b"continue".as_ptr(), 8, &mut run),
            MAKO_OK
        );
        let events = serde_json::to_string(&drain_until_closed(run)).unwrap();
        mako_run_destroy(run);
        let exported = export_envelope(engine);
        mako_engine_destroy(engine);
        (events, exported)
    });

    let create_artifacts = create.join().unwrap();
    let load_artifacts = load.join().unwrap();
    server.join().unwrap();
    let captured: Vec<_> = requests.try_iter().collect();
    assert_eq!(captured.len(), 2);
    let mut authorizations: Vec<_> = captured
        .iter()
        .map(|request| request.authorization.as_str())
        .collect();
    authorizations.sort_unstable();
    assert_eq!(
        authorizations,
        [format!("Bearer {create_key}"), format!("Bearer {load_key}")]
    );
    for request in &captured {
        assert!(request.body.contains("test__inspect"));
        assert!(!request.body.contains(&create_key));
        assert!(!request.body.contains(&load_key));
    }
    for artifact in [
        create_artifacts.0,
        create_artifacts.1,
        load_artifacts.0,
        load_artifacts.1,
    ] {
        assert!(!artifact.contains(&create_key));
        assert!(!artifact.contains(&load_key));
    }
    assert_eq!(std::env::var("MAKO_API_KEY").unwrap(), "test-api-key");
}

#[test]
fn submit_continue_and_resume_use_the_core_entry_points() {
    let temp = TempDir::new().unwrap();
    let taskdir = temp.path().join("task");
    let model = ScriptModel::new(vec![ModelReply::text("first"), ModelReply::text("second")]);
    let engine = Box::into_raw(cabi_engine(&taskdir, model.clone(), ToolRegistry::new()));

    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit(
            engine,
            b"first goal".as_ptr(),
            b"first goal".len(),
            &mut run
        ),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert_eq!(event_type(events.last().unwrap()), "done");
    assert_eq!(events.last().unwrap()["event"]["answer"], "first");
    assert_eq!(mako_task_status(engine), MAKO_STATUS_DONE);
    mako_run_destroy(run);

    run = ptr::null_mut();
    assert_eq!(
        mako_submit(engine, b"again".as_ptr(), 5, &mut run),
        MAKO_ERR_STATE_MISUSE
    );
    assert!(run.is_null());
    assert!(read_last_error().contains("continue_task"));

    assert_eq!(
        mako_continue_task(
            engine,
            b"second goal".as_ptr(),
            b"second goal".len(),
            &mut run
        ),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "second");
    mako_run_destroy(run);
    mako_engine_destroy(engine);

    let empty_taskdir = temp.path().join("empty");
    let engine = Box::into_raw(cabi_engine(
        &empty_taskdir,
        ScriptModel::new(Vec::new()),
        ToolRegistry::new(),
    ));
    assert_eq!(
        mako_continue_task(engine, b"goal".as_ptr(), 4, &mut run),
        MAKO_ERR_STATE_MISUSE
    );
    assert!(run.is_null());
    mako_engine_destroy(engine);

    let resume_taskdir = temp.path().join("resume");
    {
        let mut line = FsTaskLine::new(&resume_taskdir).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-resume".into(),
            goal: "resume me".into(),
            images: Vec::new(),
            run_number: 1,
            run_options: None,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
    }
    let engine = Box::into_raw(cabi_engine(
        &resume_taskdir,
        ScriptModel::new(vec![ModelReply::text("resumed")]),
        ToolRegistry::new(),
    ));
    assert_eq!(mako_task_status(engine), MAKO_STATUS_RUNNING);
    assert_eq!(mako_resume(engine, &mut run), MAKO_OK);
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "resumed");
    assert_eq!(mako_task_status(engine), MAKO_STATUS_DONE);
    mako_run_destroy(run);
    mako_engine_destroy(engine);
}

#[test]
fn poll_is_non_blocking_and_buffer_too_small_retains_the_event() {
    let temp = TempDir::new().unwrap();
    let engine = Box::into_raw(cabi_engine(
        &temp.path().join("task"),
        Arc::new(SlowModel),
        ToolRegistry::new(),
    ));
    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine, b"wait".as_ptr(), 4, &mut run), MAKO_OK);

    let (code, _, _) = poll_bytes(run, 4096);
    assert_eq!(code, MAKO_POLL_EMPTY);
    assert_eq!(mako_cancel(run), MAKO_OK);

    let deadline = Instant::now() + Duration::from_secs(10);
    let required;
    loop {
        assert!(
            Instant::now() < deadline,
            "cancellation event did not arrive"
        );
        let (code, _, needed) = poll_bytes(run, 1);
        match code {
            MAKO_POLL_BUFFER_TOO_SMALL => {
                required = needed;
                break;
            }
            MAKO_POLL_EMPTY => thread::sleep(Duration::from_millis(5)),
            other => panic!("expected buffer-too-small, got {other}"),
        }
    }
    assert!(required > 1);
    let (code, bytes, _) = poll_bytes(run, required);
    assert_eq!(code, MAKO_POLL_OK);
    let event = parse_event(&bytes);
    assert_eq!(event_type(&event), "error");
    assert_eq!(event["event"]["message"], "run cancelled");
    assert_eq!(event["event"]["reason"], "cancelled");
    assert_eq!(event["event"]["retryable"], false);

    loop {
        let (code, _, _) = poll_bytes(run, 4096);
        match code {
            MAKO_POLL_CLOSED => break,
            MAKO_POLL_EMPTY => thread::sleep(Duration::from_millis(5)),
            other => panic!("expected closed, got {other}"),
        }
    }
    assert_eq!(mako_task_status(engine), MAKO_STATUS_CANCELLED);
    mako_run_destroy(run);
    mako_engine_destroy(engine);
}

fn decide_confirmation(decision_code: i32, expected_calls: usize) {
    let _ = expected_calls;
    let temp = TempDir::new().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(ConfirmTool::new(calls.clone())).unwrap();
    let model = ScriptModel::new(vec![
        ModelReply::calls(vec![ToolCall::new(
            "call-1",
            "confirm",
            json!({"path": "confirm.txt"}),
        )]),
        ModelReply::text("finished"),
    ]);
    let config = EngineConfig::new(temp.path().join("task"));
    let engine = Box::into_raw(Box::new(MakoEngine {
        engine: Engine::new(config, model, tools).unwrap(),
        rt: runtime(),
        image_support: false,
        _connections: Vec::new(),
    }));
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit(engine, b"confirm".as_ptr(), 7, &mut run),
        MAKO_OK
    );
    let event = wait_for_event(run, "need_confirm");
    let call_id = event["event"]["call_id"].as_str().unwrap();
    assert_eq!(
        mako_decide(run, call_id.as_ptr(), call_id.len(), 99),
        MAKO_ERR_INVALID_ARG
    );
    assert_eq!(
        mako_decide(run, call_id.as_ptr(), call_id.len(), decision_code),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert_eq!(event_type(events.last().unwrap()), "done");
    let result = events
        .iter()
        .find(|event| event_type(event) == "action_result")
        .unwrap();
    assert_eq!(
        result["event"]["is_error"].as_bool().unwrap(),
        decision_code == MAKO_DECISION_REJECT,
        "unexpected action result: {result}; all events: {events:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
    mako_run_destroy(run);
    mako_engine_destroy(engine);
}

#[test]
fn decide_approves_and_rejects_through_the_control_plane() {
    decide_confirmation(MAKO_DECISION_APPROVE, 1);
    decide_confirmation(MAKO_DECISION_REJECT, 0);
}

#[test]
fn ffi_guard_converts_an_entry_panic_to_a_readable_error() {
    let code = ffi_guard(|| panic!("entry panic"));
    assert_eq!(code, MAKO_ERR_PANIC);
    assert!(last_error().unwrap().contains("panic"));
}

#[test]
fn background_panic_closes_without_a_terminal_event_and_poisoning_is_recoverable() {
    let temp = TempDir::new().unwrap();
    let taskdir = temp.path().join("task");
    let engine = Box::into_raw(cabi_engine(
        &taskdir,
        Arc::new(PanicModel),
        ToolRegistry::new(),
    ));
    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine, b"panic".as_ptr(), 5, &mut run), MAKO_OK);
    let events = drain_until_closed(run);
    assert!(
        events
            .iter()
            .all(|event| event_type(event) == "model_usage"),
        "panic must not synthesize a terminal event"
    );
    assert_eq!(mako_task_status(engine), MAKO_STATUS_RUNNING);

    let mut second_run = std::ptr::NonNull::<MakoRun>::dangling().as_ptr();
    assert_eq!(
        mako_submit(engine, b"retry".as_ptr(), 5, &mut second_run),
        MAKO_ERR_STATE_MISUSE
    );
    assert!(second_run.is_null());
    assert!(read_last_error().contains("already active"));

    mako_run_destroy(run);
    mako_engine_destroy(engine);

    let recovered = Box::into_raw(cabi_engine(
        &taskdir,
        ScriptModel::new(vec![ModelReply::text("recovered")]),
        ToolRegistry::new(),
    ));
    assert_eq!(mako_task_status(recovered), MAKO_STATUS_RUNNING);
    assert_eq!(mako_resume(recovered, &mut run), MAKO_OK);
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "recovered");
    mako_run_destroy(run);
    mako_engine_destroy(recovered);
}

fn export_envelope(engine: *mut MakoEngine) -> String {
    let mut len = 0usize;
    assert_eq!(
        mako_export(engine, MAKO_EXPORT_ALL, ptr::null_mut(), 0, &mut len),
        MAKO_ERR_BUFFER_TOO_SMALL
    );
    let mut bytes = vec![0u8; len];
    assert_eq!(
        mako_export(
            engine,
            MAKO_EXPORT_ALL,
            bytes.as_mut_ptr(),
            bytes.len(),
            &mut len
        ),
        MAKO_OK
    );
    bytes.truncate(len);
    String::from_utf8(bytes).unwrap()
}

#[test]
fn export_and_load_round_trip_through_the_c_abi() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let source = Box::into_raw(cabi_engine(
        &temp.path().join("source"),
        ScriptModel::new(vec![ModelReply::text("exported")]),
        ToolRegistry::new(),
    ));
    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(source, b"go".as_ptr(), 2, &mut run), MAKO_OK);
    drain_until_closed(run);
    mako_run_destroy(run);
    let envelope = export_envelope(source);
    mako_engine_destroy(source);

    let target = temp.path().join("loaded");
    let config = json!({
        "taskdir": target.to_string_lossy(),
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "builtin_tools": false
    })
    .to_string();
    let mut loaded = ptr::null_mut();
    assert_eq!(
        mako_load(
            config.as_ptr(),
            config.len(),
            envelope.as_ptr(),
            envelope.len(),
            &mut loaded
        ),
        MAKO_OK
    );
    assert_eq!(mako_task_status(loaded), MAKO_STATUS_DONE);
    assert_eq!(export_envelope(loaded), envelope);
    mako_engine_destroy(loaded);
}

#[test]
fn conversation_pages_use_stable_journal_cursors() {
    let dir = TempDir::new().unwrap();
    let model = ScriptModel::new(vec![ModelReply::text("answer")]);
    let mut engine = cabi_engine(dir.path(), model, ToolRegistry::new());
    let engine_ptr = &mut *engine as *mut MakoEngine;
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit(engine_ptr, b"question".as_ptr(), 8, &mut run),
        MAKO_OK
    );
    let _events = drain_until_closed(run);
    mako_run_destroy(run);

    let mut len = 0usize;
    assert_eq!(
        mako_conversation_page(engine_ptr, 0, 0, ptr::null_mut(), 0, &mut len),
        MAKO_ERR_INVALID_ARG
    );

    let mut cursor = 0u64;
    let mut types = Vec::new();
    loop {
        assert_eq!(
            mako_conversation_page(engine_ptr, cursor, 1, ptr::null_mut(), 0, &mut len),
            MAKO_ERR_BUFFER_TOO_SMALL
        );
        let mut buffer = vec![0u8; len];
        assert_eq!(
            mako_conversation_page(
                engine_ptr,
                cursor,
                1,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut len,
            ),
            MAKO_OK
        );
        let page: Value = serde_json::from_slice(&buffer[..len]).unwrap();
        for item in page["items"].as_array().unwrap() {
            types.push(item["type"].as_str().unwrap().to_owned());
        }
        let next = page["next_cursor"].as_u64().unwrap();
        assert!(next >= cursor);
        cursor = next;
        if !page["has_more"].as_bool().unwrap() {
            break;
        }
    }

    assert_eq!(types, ["user", "assistant", "terminal"]);
    assert_eq!(cursor, 8);
    assert_eq!(engine.engine.conversation(0, 100).unwrap().next_cursor, 8);
}

fn image_running_taskdir(taskdir: &std::path::Path) -> crate::taskmemo::envelope::Envelope {
    let mut line = FsTaskLine::new(taskdir).unwrap();
    let mut book = FsDetailBook::new(taskdir).unwrap();
    let image = book.put(DetailKind::Image, b"png-bytes").unwrap();
    line.append(TaskEvent::RunStarted {
        run_id: "run-image".into(),
        goal: "look at this".into(),
        images: vec![ImageSource::Blob {
            mime: "image/png".into(),
            detail: image,
        }],
        run_number: 1,
        run_options: None,
    })
    .unwrap();
    line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
    crate::taskmemo::envelope::export_taskmemo(&line, &book, None).unwrap()
}

fn resume_image_task(taskdir: &std::path::Path, image_support: bool) -> String {
    let config = json!({
        "taskdir": taskdir.to_string_lossy(),
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "image_support": image_support,
        "builtin_tools": false
    })
    .to_string();
    let mut engine = ptr::null_mut();
    assert_eq!(
        mako_engine_create(config.as_ptr(), config.len(), &mut engine),
        MAKO_OK
    );
    assert_eq!(mako_task_status(engine), MAKO_STATUS_RUNNING);
    let mut run = ptr::null_mut();
    assert_eq!(mako_resume(engine, &mut run), MAKO_OK);
    let events = drain_until_closed(run);
    let message = events
        .iter()
        .find(|event| event_type(event) == "error")
        .and_then(|event| event["event"]["message"].as_str())
        .expect("model failure should be reported as Event::Error")
        .to_owned();
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    message
}

#[test]
fn image_taskmemo_loads_and_resumes_when_image_support_is_enabled() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let disabled_taskdir = temp.path().join("task-disabled");
    image_running_taskdir(&disabled_taskdir);
    let taskdir = temp.path().join("task");
    let envelope = image_running_taskdir(&taskdir).to_json().unwrap();

    let loaded_config = json!({
        "taskdir": temp.path().join("loaded-image").to_string_lossy(),
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "image_support": false,
        "builtin_tools": false
    })
    .to_string();
    let mut loaded = ptr::null_mut();
    assert_eq!(
        mako_load(
            loaded_config.as_ptr(),
            loaded_config.len(),
            envelope.as_ptr(),
            envelope.len(),
            &mut loaded
        ),
        MAKO_OK
    );
    assert_eq!(mako_task_status(loaded), MAKO_STATUS_RUNNING);
    mako_engine_destroy(loaded);

    let disabled_error = resume_image_task(&disabled_taskdir, false);
    assert!(disabled_error.contains("does not support image input"));

    let enabled_error = resume_image_task(&taskdir, true);
    assert!(!enabled_error.contains("does not support image input"));
}

#[test]
fn config_accepts_only_generic_engine_model_and_policy_fields() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let config = json!({
        "taskdir": temp.path().join("task").to_string_lossy(),
        "system_prompt": "system",
        "system_prompt_append": ["append"],
        "disable_system_prompt": false,
        "max_turns": 3,
        "model_timeout_ms": 1000,
        "tool_timeout_ms": 1000,
        "max_output_bytes": 1024,
        "decision_timeout_ms": 1000,
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "image_support": true,
        "approval_mode": "full-access",
        "allowed_tools": ["read_file", "write_file"],
        "builtin_tools": false
    });
    let raw = config.to_string();
    let mut engine = ptr::null_mut();
    assert_eq!(
        mako_engine_create(raw.as_ptr(), raw.len(), &mut engine),
        MAKO_OK
    );
    assert_eq!(mako_task_status(engine), MAKO_STATUS_IDLE);
    assert!(!raw.contains("api_key"));
    mako_engine_destroy(engine);
}

#[test]
fn pure_core_rejects_builtin_tools_and_every_legacy_system_field() {
    let omitted = json!({"taskdir": "/tmp/mako-task"}).to_string();
    let err = parse_config(&omitted).unwrap_err();
    let debug = format!("{err:?}");
    assert!(debug.contains("code: -2"));
    assert!(debug.contains("builtin_tools=true"));

    let explicit = json!({"taskdir": "/tmp/mako-task", "builtin_tools": true}).to_string();
    assert!(format!("{:?}", parse_config(&explicit).unwrap_err()).contains("builtin_tools=true"));

    let fields = [
        ("workspace_root", json!("/tmp/workspace")),
        ("read_paths", json!(["/tmp/workspace"])),
        ("write_paths", json!(["/tmp/workspace"])),
        ("cred_denylist", json!([])),
        ("shell_allow_network", json!(false)),
        ("http_allow_ips", json!([])),
        ("escape_hatch_tools", json!([])),
        ("worker_path", json!("/tmp/mako-worker")),
        ("host_sandbox", json!("full_responsibility")),
    ];
    for (field, value) in fields {
        let mut config = serde_json::Map::new();
        config.insert("taskdir".into(), json!("/tmp/mako-task"));
        config.insert("builtin_tools".into(), json!(false));
        config.insert(field.into(), value);
        let err = parse_config(&Value::Object(config).to_string()).unwrap_err();
        let debug = format!("{err:?}");
        assert!(debug.contains("code: -2"));
        assert!(debug.contains(field), "{field}: {debug}");
        assert!(debug.contains("legacy system-tools"));
    }
}

fn read_queue_snapshot(engine: *mut MakoEngine) -> Value {
    let mut len = 0usize;
    assert_eq!(
        mako_queue_snapshot(engine, ptr::null_mut(), 0, &mut len),
        MAKO_ERR_BUFFER_TOO_SMALL
    );
    let mut bytes = vec![0u8; len];
    assert_eq!(
        mako_queue_snapshot(engine, bytes.as_mut_ptr(), bytes.len(), &mut len),
        MAKO_OK
    );
    bytes.truncate(len);
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn queue_entries_are_visible_cancellable_and_not_a_run_until_drained() {
    let temp = TempDir::new().unwrap();
    let model = GatedModel::new(vec![ModelReply::text("first")]);
    let engine = Box::into_raw(cabi_engine(
        &temp.path().join("task"),
        model.clone(),
        ToolRegistry::new(),
    ));

    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine, b"start".as_ptr(), 5, &mut run), MAKO_OK);
    model.wait_started();

    let mut next = std::ptr::NonNull::<MakoRun>::dangling().as_ptr();
    assert_eq!(mako_next_run(engine, &mut next), MAKO_POLL_EMPTY);
    assert!(next.is_null());

    let mut second_id = 0u64;
    assert_eq!(
        mako_enqueue(engine, b"second".as_ptr(), b"second".len(), &mut second_id),
        MAKO_OK
    );
    let mut third_id = 0u64;
    assert_eq!(
        mako_enqueue(engine, b"third".as_ptr(), 5, &mut third_id),
        MAKO_OK
    );
    assert_eq!(
        read_queue_snapshot(engine),
        json!([
            {"id": second_id, "goal": "second"},
            {"id": third_id, "goal": "third"}
        ])
    );

    let mut removed = 0i32;
    assert_eq!(mako_cancel_queued(engine, third_id, &mut removed), MAKO_OK);
    assert_eq!(removed, 1);
    assert_eq!(mako_cancel_queued(engine, third_id, &mut removed), MAKO_OK);
    assert_eq!(removed, 0);
    assert_eq!(
        read_queue_snapshot(engine),
        json!([{"id": second_id, "goal": "second"}])
    );

    // Queued items are not runs: nothing is auto-started while the current
    // run is still in flight.
    let mut next = std::ptr::NonNull::<MakoRun>::dangling().as_ptr();
    assert_eq!(mako_next_run(engine, &mut next), MAKO_POLL_EMPTY);
    assert!(next.is_null());

    // Cancel the remaining item too, so releasing the run starts nothing.
    assert_eq!(mako_cancel_queued(engine, second_id, &mut removed), MAKO_OK);
    assert_eq!(removed, 1);
    assert!(read_queue_snapshot(engine).as_array().unwrap().is_empty());

    assert_eq!(
        mako_enqueue(engine, b"   ".as_ptr(), 3, &mut second_id),
        MAKO_ERR_INVALID_ARG
    );

    model.release();
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "first");
    mako_run_destroy(run);
    mako_engine_destroy(engine);
}

#[test]
fn enqueue_without_task_history_is_rejected() {
    let temp = TempDir::new().unwrap();
    let engine = Box::into_raw(cabi_engine(
        &temp.path().join("task"),
        ScriptModel::new(Vec::new()),
        ToolRegistry::new(),
    ));
    let mut id = 0u64;
    assert_eq!(
        mako_enqueue(engine, b"later".as_ptr(), 5, &mut id),
        MAKO_ERR_STATE_MISUSE
    );
    assert!(read_queue_snapshot(engine).as_array().unwrap().is_empty());
    mako_engine_destroy(engine);
}

#[test]
fn enqueued_input_auto_starts_and_is_returned_by_next_run() {
    let temp = TempDir::new().unwrap();
    let model = GatedModel::new(vec![ModelReply::text("first"), ModelReply::text("second")]);
    let engine = Box::into_raw(cabi_engine(
        &temp.path().join("task"),
        model.clone(),
        ToolRegistry::new(),
    ));

    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine, b"start".as_ptr(), 5, &mut run), MAKO_OK);
    model.wait_started();
    let mut queued_id = 0u64;
    assert_eq!(
        mako_enqueue(engine, b"next".as_ptr(), 4, &mut queued_id),
        MAKO_OK
    );
    assert_eq!(
        read_queue_snapshot(engine),
        json!([{"id": queued_id, "goal": "next"}])
    );

    model.release();
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "first");
    mako_run_destroy(run);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut next = ptr::null_mut();
    loop {
        let code = mako_next_run(engine, &mut next);
        if code == MAKO_POLL_OK {
            break;
        }
        assert_eq!(code, MAKO_POLL_EMPTY);
        assert!(Instant::now() < deadline, "queued run was not auto-started");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!next.is_null());
    let events = drain_until_closed(next);
    assert_eq!(events.last().unwrap()["event"]["answer"], "second");
    mako_run_destroy(next);
    assert!(read_queue_snapshot(engine).as_array().unwrap().is_empty());
    mako_engine_destroy(engine);
}

#[test]
fn steer_injects_into_the_live_run_and_downgrades_after_terminal() {
    let temp = TempDir::new().unwrap();
    let model = GatedModel::new(vec![
        ModelReply::calls(vec![ToolCall::new("c1", "echo", json!({}))]),
        ModelReply::text("guided"),
    ]);
    let mut tools = ToolRegistry::new();
    tools.register(EchoTool::new()).unwrap();
    let engine = Box::into_raw(cabi_engine(&temp.path().join("task"), model.clone(), tools));

    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine, b"start".as_ptr(), 5, &mut run), MAKO_OK);
    model.wait_started();

    let mut queued_id = 0u64;
    assert_eq!(
        mako_steer(run, b"focus".as_ptr(), 5, &mut queued_id),
        MAKO_OK
    );
    assert_eq!(queued_id, u64::MAX);
    model.release();
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "guided");

    assert_eq!(
        mako_steer(run, b"late".as_ptr(), 4, &mut queued_id),
        MAKO_OK
    );
    assert_ne!(queued_id, u64::MAX);
    // The engine is idle, so the downgraded item is drained immediately into a
    // follow-up run instead of sitting in the queue forever.
    assert!(read_queue_snapshot(engine).as_array().unwrap().is_empty());

    mako_run_destroy(run);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut next = ptr::null_mut();
    loop {
        let code = mako_next_run(engine, &mut next);
        if code == MAKO_POLL_OK {
            break;
        }
        assert_eq!(code, MAKO_POLL_EMPTY);
        assert!(
            Instant::now() < deadline,
            "late steer was not drained into a run"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!next.is_null());
    let events = drain_until_closed(next);
    assert_eq!(events.last().unwrap()["event"]["answer"], "done");
    mako_run_destroy(next);
    mako_engine_destroy(engine);
}

fn image_frame(records: &[(u8, &str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(records.len() as u32).to_le_bytes());
    for (kind, mime, data) in records {
        out.push(*kind);
        out.extend_from_slice(&(mime.len() as u16).to_le_bytes());
        out.extend_from_slice(mime.as_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

#[test]
fn run_options_cabi_supports_images_adjacent_runs_and_preflight_rejection() {
    let temp = TempDir::new().unwrap();
    let taskdir = temp.path().join("task");
    let (base_url, requests, server) = local_stream_server(2);
    let config = json!({
        "taskdir": taskdir.to_string_lossy(),
        "base_url": base_url,
        "model": "engine-default",
        "image_support": true,
        "reasoning_effort_support": "supported",
        "builtin_tools": false
    })
    .to_string();
    let key = b"run-options-key";
    let mut engine = ptr::null_mut();
    assert_eq!(
        mako_engine_create_with_api_key(
            config.as_ptr(),
            config.len(),
            key.as_ptr(),
            key.len(),
            &mut engine,
        ),
        MAKO_OK
    );

    let image = image_frame(&[(1, "image/png", b"aGVsbG8=")]);
    let first_options = br#"{"model":"run-model-a","reasoning_effort":"low"}"#;
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit_input_with_options(
            engine,
            b"look".as_ptr(),
            4,
            image.as_ptr(),
            image.len(),
            first_options.as_ptr(),
            first_options.len(),
            &mut run,
        ),
        MAKO_OK
    );
    drain_until_closed(run);
    mako_run_destroy(run);

    let second_options = br#"{"model":"run-model-b","reasoning_effort":"high"}"#;
    run = ptr::null_mut();
    assert_eq!(
        mako_continue_task_input_with_options(
            engine,
            b"again".as_ptr(),
            5,
            ptr::null(),
            0,
            second_options.as_ptr(),
            second_options.len(),
            &mut run,
        ),
        MAKO_OK
    );
    drain_until_closed(run);
    mako_run_destroy(run);
    mako_engine_destroy(engine);
    server.join().unwrap();

    let captured: Vec<_> = requests.try_iter().collect();
    assert_eq!(captured.len(), 2);
    let bodies: Vec<Value> = captured
        .iter()
        .map(|request| serde_json::from_str(&request.body).unwrap())
        .collect();
    assert_eq!(bodies[0]["model"], "run-model-a");
    assert_eq!(bodies[0]["reasoning_effort"], "low");
    assert_eq!(bodies[0]["messages"][1]["content"][1]["type"], "image_url");
    assert_eq!(bodies[1]["model"], "run-model-b");
    assert_eq!(bodies[1]["reasoning_effort"], "high");

    let entries = FsTaskLine::open_read_only(&taskdir)
        .unwrap()
        .replay()
        .unwrap();
    let options: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::RunStarted { run_options, .. } => run_options.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(options[0].model.as_deref(), Some("run-model-a"));
    assert_eq!(options[0].reasoning_request, crate::ReasoningRequest::Low);
    assert_eq!(options[1].model.as_deref(), Some("run-model-b"));
    assert_eq!(options[1].reasoning_request, crate::ReasoningRequest::High);

    let unsupported_config = json!({
        "taskdir": temp.path().join("unsupported").to_string_lossy(),
        "base_url": "http://127.0.0.1:1/v1",
        "model": "fake",
        "builtin_tools": false
    })
    .to_string();
    engine = ptr::null_mut();
    assert_eq!(
        mako_engine_create_with_api_key(
            unsupported_config.as_ptr(),
            unsupported_config.len(),
            key.as_ptr(),
            key.len(),
            &mut engine,
        ),
        MAKO_OK
    );
    run = std::ptr::NonNull::<MakoRun>::dangling().as_ptr();
    assert_eq!(
        mako_submit_input_with_options(
            engine,
            b"go".as_ptr(),
            2,
            ptr::null(),
            0,
            br#"{"reasoning_effort":"medium"}"#.as_ptr(),
            br#"{"reasoning_effort":"medium"}"#.len(),
            &mut run,
        ),
        MAKO_ERR_INVALID_ARG
    );
    assert!(run.is_null());
    assert!(read_last_error().contains("capability is unknown"));

    run = std::ptr::NonNull::<MakoRun>::dangling().as_ptr();
    assert_eq!(
        mako_submit_input_with_options(
            engine,
            b"go".as_ptr(),
            2,
            ptr::null(),
            0,
            b"{bad".as_ptr(),
            4,
            &mut run,
        ),
        MAKO_ERR_INVALID_ARG
    );
    assert!(run.is_null());
    assert!(read_last_error().contains("invalid run options JSON"));
    mako_engine_destroy(engine);
}

#[test]
fn submit_input_stores_inline_and_host_path_images_as_blobs() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let taskdir = temp.path().join("task");
    let external = TempDir::new().unwrap();
    let image_path = external.path().join("outside.png");
    std::fs::write(&image_path, b"path-image-bytes").unwrap();

    let model = ScriptModel::with_context(vec![ModelReply::text("saw images")], 32_768);
    let mut boxed = cabi_engine(&taskdir, model.clone(), ToolRegistry::new());
    boxed.image_support = true;
    let engine = Box::into_raw(boxed);

    let inline = base64::engine::general_purpose::STANDARD.encode(b"inline-image-bytes");
    let frame = image_frame(&[
        (1, "image/png", inline.as_bytes()),
        (0, "", image_path.to_str().unwrap().as_bytes()),
    ]);
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit_input(
            engine,
            b"look".as_ptr(),
            4,
            frame.as_ptr(),
            frame.len(),
            &mut run
        ),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "saw images");
    mako_run_destroy(run);

    let entries = FsTaskLine::open_read_only(&taskdir)
        .unwrap()
        .replay()
        .unwrap();
    let images = entries
        .iter()
        .find_map(|entry| match &entry.event {
            TaskEvent::RunStarted { images, .. } => Some(images),
            _ => None,
        })
        .unwrap();
    assert_eq!(images.len(), 2);
    let journal_json = serde_json::to_string(&entries).unwrap();
    assert!(!journal_json.contains(&inline));
    assert!(!journal_json.contains("path-image-bytes"));
    assert!(!journal_json.contains("Inline"));

    let book = FsDetailBook::new(&taskdir).unwrap();
    let mut blobs = Vec::new();
    for image in images {
        match image {
            ImageSource::Blob { mime, detail } => {
                assert_eq!(mime, "image/png");
                blobs.push(book.get(&detail.key).unwrap());
            }
            other => panic!("expected a Blob in the journal, got {other:?}"),
        }
    }
    blobs.sort();
    assert_eq!(
        blobs,
        vec![b"inline-image-bytes".to_vec(), b"path-image-bytes".to_vec()]
    );

    let seen = model.seen.lock().unwrap();
    let user = seen[0]
        .iter()
        .find(|message| message.role == "user")
        .unwrap();
    assert_eq!(user.text_content().as_deref(), Some("look"));
    assert!(matches!(
        &user.content[1],
        ContentBlock::Image(ImageSource::Url(url))
            if url == &format!("data:image/png;base64,{inline}")
    ));
    assert!(matches!(
        &user.content[2],
        ContentBlock::Image(ImageSource::Url(url))
            if url == &format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(b"path-image-bytes")
            )
    ));
    mako_engine_destroy(engine);
}

#[test]
fn image_input_is_rejected_at_the_entry_point() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let frame = image_frame(&[(1, "image/png", b"aGVsbG8=")]);

    let disabled = Box::into_raw(cabi_engine(
        &temp.path().join("disabled"),
        ScriptModel::new(Vec::new()),
        ToolRegistry::new(),
    ));
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit_input(
            disabled,
            b"look".as_ptr(),
            4,
            frame.as_ptr(),
            frame.len(),
            &mut run
        ),
        MAKO_ERR_INVALID_ARG
    );
    assert!(run.is_null());
    assert!(read_last_error().contains("image_support"));
    mako_engine_destroy(disabled);

    let mut enabled = cabi_engine(
        &temp.path().join("enabled"),
        ScriptModel::new(Vec::new()),
        ToolRegistry::new(),
    );
    enabled.image_support = true;
    let enabled = Box::into_raw(enabled);
    let malformed = [1u8, 0, 0];
    assert_eq!(
        mako_submit_input(
            enabled,
            b"look".as_ptr(),
            4,
            malformed.as_ptr(),
            malformed.len(),
            &mut run
        ),
        MAKO_ERR_INVALID_ARG
    );
    assert!(run.is_null());
    assert!(read_last_error().contains("truncated"));
    mako_engine_destroy(enabled);
}

#[test]
fn oversized_image_is_rejected_before_the_journal() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let image_path = temp.path().join("huge.png");
    std::fs::write(
        &image_path,
        vec![0u8; super::images::MAX_IMAGE_BYTES_SINGLE + 1],
    )
    .unwrap();
    let frame = image_frame(&[(0, "", image_path.to_str().unwrap().as_bytes())]);

    let mut engine = cabi_engine(
        &temp.path().join("task"),
        ScriptModel::new(Vec::new()),
        ToolRegistry::new(),
    );
    engine.image_support = true;
    let engine = Box::into_raw(engine);
    let mut run = ptr::null_mut();
    assert_eq!(
        mako_submit_input(
            engine,
            b"look".as_ptr(),
            4,
            frame.as_ptr(),
            frame.len(),
            &mut run
        ),
        MAKO_ERR_INVALID_ARG
    );
    assert!(run.is_null());
    assert!(read_last_error().contains("too large"));
    mako_engine_destroy(engine);
}

#[test]
fn continue_task_input_reuses_the_same_taskmemo() {
    set_test_api_key();
    let temp = TempDir::new().unwrap();
    let taskdir = temp.path().join("task");
    let model = ScriptModel::new(vec![ModelReply::text("first"), ModelReply::text("second")]);
    let mut engine = cabi_engine(&taskdir, model, ToolRegistry::new());
    engine.image_support = true;
    let engine = Box::into_raw(engine);

    let mut run = ptr::null_mut();
    assert_eq!(mako_submit(engine, b"first".as_ptr(), 5, &mut run), MAKO_OK);
    drain_until_closed(run);
    mako_run_destroy(run);

    let frame = image_frame(&[(1, "image/jpeg", b"d29ybGQ=")]);
    assert_eq!(
        mako_continue_task_input(
            engine,
            b"second".as_ptr(),
            6,
            frame.as_ptr(),
            frame.len(),
            &mut run
        ),
        MAKO_OK
    );
    let events = drain_until_closed(run);
    assert_eq!(events.last().unwrap()["event"]["answer"], "second");
    mako_run_destroy(run);

    let entries = FsTaskLine::open_read_only(&taskdir)
        .unwrap()
        .replay()
        .unwrap();
    let runs: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::RunStarted { goal, images, .. } => Some((goal, images)),
            _ => None,
        })
        .collect();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].0, "first");
    assert!(runs[0].1.is_empty());
    assert_eq!(runs[1].0, "second");
    assert_eq!(runs[1].1.len(), 1);
    assert!(matches!(runs[1].1[0], ImageSource::Blob { .. }));
    mako_engine_destroy(engine);
}

struct FakeCapabilityTransport;

#[async_trait]
impl McpTransport for FakeCapabilityTransport {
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

#[derive(Default)]
struct RecordingConnector {
    seen_env: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl McpConnector for RecordingConnector {
    async fn connect(
        &self,
        server: &str,
        spec: &McpServerSpec,
    ) -> Result<Arc<McpConnection>, McpError> {
        *self.seen_env.lock().unwrap() = spec.env.clone();
        Ok(Arc::new(
            McpConnection::connect(server, Arc::new(FakeCapabilityTransport)).await?,
        ))
    }
}

#[test]
fn config_json_assembles_mcp_and_skill_without_secrets() {
    set_test_api_key();
    let dir = tempfile::tempdir().unwrap();
    let taskdir = dir.path().join("task");
    let workspace = dir.path().join("workspace");
    let skill_dir = dir.path().join("skill");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("skill.json"),
        json!({
            "name": "mcp-only",
            "instructions": "SKILL-INSTRUCTIONS",
            "allowed_tools": ["mcp__demo__echo"]
        })
        .to_string(),
    )
    .unwrap();

    let config_json = json!({
        "taskdir": taskdir.to_string_lossy(),
        "builtin_tools": false,
        "mcp_servers": [{
            "name": "demo",
            "command": "fake-server",
            "env": ["MAKO_TEST_MCP_TOKEN"]
        }],
        "skill_dir": skill_dir.to_string_lossy()
    })
    .to_string();
    assert!(!config_json.contains("secret-token-value"));
    std::env::set_var("MAKO_TEST_MCP_TOKEN", "secret-token-value");

    let connector = RecordingConnector::default();
    let parts = build_engine_parts(&config_json, &runtime(), &connector).unwrap();
    std::env::remove_var("MAKO_TEST_MCP_TOKEN");

    assert!(parts.registry.contains("mcp__demo__echo"));
    assert!(
        !parts.registry.contains("read_file"),
        "a Skill whitelist must remove every tool it does not name"
    );
    assert!(parts
        .engine_config
        .system_prompt
        .contains("SKILL-INSTRUCTIONS"));
    assert_eq!(parts.connections.len(), 1);
    assert_eq!(
        connector.seen_env.lock().unwrap().as_slice(),
        [(
            "MAKO_TEST_MCP_TOKEN".to_owned(),
            "secret-token-value".to_owned()
        )]
    );
}

#[test]
fn config_json_rejects_a_missing_mcp_env_variable() {
    set_test_api_key();
    let dir = tempfile::tempdir().unwrap();
    std::env::remove_var("MAKO_TEST_MCP_MISSING_TOKEN");
    let config_json = json!({
        "taskdir": dir.path().join("task").to_string_lossy(),
        "builtin_tools": false,
        "mcp_servers": [{
            "name": "demo",
            "command": "fake-server",
            "env": ["MAKO_TEST_MCP_MISSING_TOKEN"]
        }]
    })
    .to_string();

    let connector = RecordingConnector::default();
    let err = match build_engine_parts(&config_json, &runtime(), &connector) {
        Ok(_) => panic!("a missing MCP env variable must fail assembly"),
        Err(err) => err,
    };
    let debug = format!("{err:?}");
    assert!(
        debug.contains("MAKO_TEST_MCP_MISSING_TOKEN"),
        "error must name the missing variable: {debug}"
    );
}

#[test]
fn builtin_tools_false_builds_without_worker_or_platform_tools() {
    set_test_api_key();
    let dir = tempfile::tempdir().unwrap();
    let config_json = json!({
        "taskdir": dir.path().join("task").to_string_lossy(),
        "builtin_tools": false
    })
    .to_string();

    let parts =
        build_engine_parts(&config_json, &runtime(), &RecordingConnector::default()).unwrap();
    assert!(parts.registry.is_empty());
}
