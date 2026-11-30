//! Direct host-tool adapter and bounded request broker.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::event::ErrorReason;
use crate::taskmemo::detailbook::DetailKind;

use super::{Tool, ToolCallContext, ToolEffect, ToolError, ToolExecution, ToolOutput, ToolSpec};

pub const HOST_TOOL_QUEUE_CAPACITY: usize = 64;
const MAX_HOST_TOOL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HostToolError {
    #[error("invalid host tool manifest: {0}")]
    InvalidManifest(String),
    #[error("invalid host tool result: {0}")]
    InvalidResult(String),
    #[error("host tool broker queue is full")]
    QueueFull,
    #[error("host tool broker is closed")]
    Closed,
    #[error("host tool request `{0}` is unknown or no longer pending")]
    UnknownRequest(String),
    #[error("host tool request `{0}` has not been delivered")]
    NotDelivered(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ManifestEffect {
    ReadOnly,
    SideEffect,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostToolManifest {
    schema_version: u32,
    provider: String,
    tools: Vec<HostToolDeclaration>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostToolDeclaration {
    name: String,
    description: String,
    input_schema: Value,
    effect: ManifestEffect,
    #[serde(default)]
    idempotent: bool,
    timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostToolMessage {
    Call {
        request_id: String,
        run_id: String,
        call_id: String,
        operation_id: String,
        tool: String,
        arguments: Value,
        deadline_ms: u64,
    },
    Cancel {
        request_id: String,
        reason: String,
    },
}

impl HostToolMessage {
    fn request_id(&self) -> &str {
        match self {
            Self::Call { request_id, .. } | Self::Cancel { request_id, .. } => request_id,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostToolResult {
    ok: bool,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    error: Option<HostToolResultError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostToolResultError {
    code: String,
    message: String,
    retryable: bool,
    #[serde(default)]
    details: Value,
}

impl HostToolResult {
    fn parse(raw: &str) -> Result<Self, HostToolError> {
        let result: Self = serde_json::from_str(raw)
            .map_err(|err| HostToolError::InvalidResult(err.to_string()))?;
        match result.ok {
            true => {
                if result.content.is_none()
                    || result
                        .summary
                        .as_deref()
                        .is_none_or(|summary| summary.trim().is_empty())
                {
                    return Err(HostToolError::InvalidResult(
                        "successful result requires content and a non-empty summary".into(),
                    ));
                }
                if result.error.is_some() {
                    return Err(HostToolError::InvalidResult(
                        "successful result must not contain error".into(),
                    ));
                }
            }
            false => {
                let Some(error) = result.error.as_ref() else {
                    return Err(HostToolError::InvalidResult(
                        "failed result requires error".into(),
                    ));
                };
                if result.content.is_some() || result.summary.is_some() || result.metadata.is_some()
                {
                    return Err(HostToolError::InvalidResult(
                        "failed result must not contain content, summary, or metadata".into(),
                    ));
                }
                if !matches!(
                    error.code.as_str(),
                    "invalid_arguments"
                        | "conflict"
                        | "permission_denied"
                        | "cancelled"
                        | "timeout"
                        | "unavailable"
                        | "failed"
                ) {
                    return Err(HostToolError::InvalidResult(format!(
                        "unknown error code `{}`",
                        error.code
                    )));
                }
                if error.message.trim().is_empty() {
                    return Err(HostToolError::InvalidResult(
                        "error message must not be empty".into(),
                    ));
                }
            }
        }
        Ok(result)
    }

    fn into_output(self) -> ToolOutput {
        if self.ok {
            let content = serde_json::to_vec(&self.content.unwrap_or(Value::Null))
                .unwrap_or_else(|_| b"null".to_vec());
            let mut output = ToolOutput::success(
                DetailKind::Generic,
                content,
                self.summary.unwrap_or_else(|| "host tool completed".into()),
            );
            output.metadata = self.metadata.unwrap_or(Value::Null);
            return output;
        }

        let error = self.error.expect("validated failed result");
        let reason = match error.code.as_str() {
            "cancelled" => ErrorReason::Cancelled,
            "timeout" => ErrorReason::Timeout,
            _ => ErrorReason::ToolFailed,
        };
        let content =
            serde_json::to_vec(&error).unwrap_or_else(|_| error.message.as_bytes().to_vec());
        ToolOutput {
            content,
            kind: DetailKind::ToolError,
            is_error: true,
            error_reason: Some(reason),
            summary: error.message,
            metadata: Value::Null,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostToolPoll {
    Empty,
    BufferTooSmall(usize),
    Ready(Vec<u8>),
}

struct PendingCall {
    delivered: bool,
    result: oneshot::Sender<Result<HostToolResult, HostToolError>>,
}

struct BrokerState {
    calls: VecDeque<HostToolMessage>,
    cancellations: VecDeque<HostToolMessage>,
    pending: HashMap<String, PendingCall>,
    closed: bool,
}

/// Shared engine-level broker. Calls and retained cancellation notifications
/// are bounded independently, so a stalled host cannot grow broker memory.
pub struct HostToolBroker {
    capacity: usize,
    state: Mutex<BrokerState>,
}

impl Default for HostToolBroker {
    fn default() -> Self {
        Self::new(HOST_TOOL_QUEUE_CAPACITY)
    }
}

impl HostToolBroker {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(BrokerState {
                calls: VecDeque::new(),
                cancellations: VecDeque::new(),
                pending: HashMap::new(),
                closed: false,
            }),
        }
    }

    fn begin(
        self: &Arc<Self>,
        tool: &str,
        context: &ToolCallContext,
        arguments: Value,
        timeout: Duration,
    ) -> Result<
        (
            String,
            oneshot::Receiver<Result<HostToolResult, HostToolError>>,
        ),
        HostToolError,
    > {
        let mut state = self.lock();
        if state.closed {
            return Err(HostToolError::Closed);
        }
        if state.calls.len() >= self.capacity {
            return Err(HostToolError::QueueFull);
        }
        let request_id = Uuid::new_v4().to_string();
        let (result, receiver) = oneshot::channel();
        state.pending.insert(
            request_id.clone(),
            PendingCall {
                delivered: false,
                result,
            },
        );
        state.calls.push_back(HostToolMessage::Call {
            request_id: request_id.clone(),
            run_id: context.run_id.clone(),
            call_id: context.call_id.clone(),
            operation_id: context.operation_id.clone(),
            tool: tool.to_owned(),
            arguments,
            deadline_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
        });
        Ok((request_id, receiver))
    }

    pub fn poll(&self, capacity: usize) -> HostToolPoll {
        let mut state = self.lock();
        let message = state.cancellations.front().or_else(|| state.calls.front());
        let Some(message) = message else {
            return HostToolPoll::Empty;
        };
        let bytes = serde_json::to_vec(message).expect("host tool message is serializable");
        if bytes.len() > capacity {
            return HostToolPoll::BufferTooSmall(bytes.len());
        }

        let message = if !state.cancellations.is_empty() {
            state.cancellations.pop_front().expect("front exists")
        } else {
            state.calls.pop_front().expect("front exists")
        };
        if matches!(message, HostToolMessage::Call { .. }) {
            if let Some(pending) = state.pending.get_mut(message.request_id()) {
                pending.delivered = true;
            }
        }
        HostToolPoll::Ready(bytes)
    }

    pub fn complete(&self, request_id: &str, raw: &str) -> Result<(), HostToolError> {
        let result = HostToolResult::parse(raw)?;
        let sender = {
            let mut state = self.lock();
            let pending = state
                .pending
                .get(request_id)
                .ok_or_else(|| HostToolError::UnknownRequest(request_id.to_owned()))?;
            if !pending.delivered {
                return Err(HostToolError::NotDelivered(request_id.to_owned()));
            }
            state
                .pending
                .remove(request_id)
                .expect("pending request exists")
                .result
        };
        sender
            .send(Ok(result))
            .map_err(|_| HostToolError::UnknownRequest(request_id.to_owned()))
    }

    fn cancel(&self, request_id: &str, reason: &str) {
        let mut state = self.lock();
        let Some(pending) = state.pending.remove(request_id) else {
            return;
        };
        if pending.delivered {
            if state.cancellations.len() >= self.capacity {
                state.cancellations.pop_front();
            }
            state.cancellations.push_back(HostToolMessage::Cancel {
                request_id: request_id.to_owned(),
                reason: reason.to_owned(),
            });
        } else {
            state
                .calls
                .retain(|message| message.request_id() != request_id);
        }
    }

    pub fn close(&self) {
        let pending = {
            let mut state = self.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            state.calls.clear();
            state.cancellations.clear();
            std::mem::take(&mut state.pending)
        };
        for (_, pending) in pending {
            let _ = pending.result.send(Err(HostToolError::Closed));
        }
    }

    fn lock(&self) -> MutexGuard<'_, BrokerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct PendingGuard {
    broker: Arc<HostToolBroker>,
    request_id: String,
    armed: bool,
}

impl PendingGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn cancel(&mut self, reason: &str) {
        if self.armed {
            self.broker.cancel(&self.request_id, reason);
            self.armed = false;
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.cancel("run_cancelled");
    }
}

pub struct HostTool {
    spec: ToolSpec,
    effect: ToolEffect,
    timeout: Duration,
    broker: Arc<HostToolBroker>,
}

impl HostTool {
    fn from_declaration(declaration: HostToolDeclaration, broker: Arc<HostToolBroker>) -> Self {
        Self {
            spec: ToolSpec {
                name: declaration.name,
                description: declaration.description,
                parameters: declaration.input_schema,
                idempotent: declaration.idempotent,
            },
            effect: match declaration.effect {
                ManifestEffect::ReadOnly => ToolEffect::ReadOnly,
                ManifestEffect::SideEffect => ToolEffect::SideEffect,
            },
            timeout: Duration::from_millis(declaration.timeout_ms),
            broker,
        }
    }
}

#[async_trait]
impl Tool for HostTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        self.effect
    }

    fn execution(&self) -> ToolExecution {
        ToolExecution::Host
    }

    async fn execute(&self, _args: Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError::failed(
            &self.spec.name,
            "host tool execution requires call context",
        ))
    }

    async fn execute_with_context(
        &self,
        args: Value,
        context: ToolCallContext,
    ) -> Result<ToolOutput, ToolError> {
        let (request_id, receiver) = self
            .broker
            .begin(&self.spec.name, &context, args, self.timeout)
            .map_err(|err| ToolError::failed(&self.spec.name, err.to_string()))?;
        let mut guard = PendingGuard {
            broker: self.broker.clone(),
            request_id,
            armed: true,
        };
        match crate::platform::time::timeout(self.timeout, receiver).await {
            Ok(Ok(Ok(result))) => {
                guard.disarm();
                Ok(result.into_output())
            }
            Ok(Ok(Err(err))) => {
                guard.disarm();
                Err(ToolError::failed(&self.spec.name, err.to_string()))
            }
            Ok(Err(_)) => {
                guard.disarm();
                Err(ToolError::failed(
                    &self.spec.name,
                    "host tool result channel closed",
                ))
            }
            Err(_) => {
                guard.cancel("timeout");
                Ok(ToolOutput::error(
                    DetailKind::ToolError,
                    format!("host tool `{}` timed out", self.spec.name),
                )
                .with_error_reason(ErrorReason::Timeout))
            }
        }
    }
}

pub fn parse_manifest(
    raw: &str,
    broker: Arc<HostToolBroker>,
) -> Result<Vec<HostTool>, HostToolError> {
    let manifest: HostToolManifest =
        serde_json::from_str(raw).map_err(|err| HostToolError::InvalidManifest(err.to_string()))?;
    if manifest.schema_version != 1 {
        return Err(HostToolError::InvalidManifest(format!(
            "unsupported schema_version {}",
            manifest.schema_version
        )));
    }
    if manifest.provider != "mako-tools" {
        return Err(HostToolError::InvalidManifest(
            "provider must be `mako-tools`".into(),
        ));
    }
    if manifest.tools.is_empty() {
        return Err(HostToolError::InvalidManifest(
            "tools must not be empty".into(),
        ));
    }

    let mut seen = std::collections::BTreeSet::new();
    for tool in &manifest.tools {
        if !valid_tool_name(&tool.name) {
            return Err(HostToolError::InvalidManifest(format!(
                "invalid tool name `{}`",
                tool.name
            )));
        }
        if !seen.insert(tool.name.clone()) {
            return Err(HostToolError::InvalidManifest(format!(
                "duplicate tool name `{}`",
                tool.name
            )));
        }
        if tool.description.trim().is_empty() {
            return Err(HostToolError::InvalidManifest(format!(
                "tool `{}` has an empty description",
                tool.name
            )));
        }
        if tool.input_schema.get("type").and_then(Value::as_str) != Some("object") {
            return Err(HostToolError::InvalidManifest(format!(
                "tool `{}` input_schema.type must be `object`",
                tool.name
            )));
        }
        let timeout = Duration::from_millis(tool.timeout_ms);
        if tool.timeout_ms == 0 || timeout > MAX_HOST_TOOL_TIMEOUT {
            return Err(HostToolError::InvalidManifest(format!(
                "tool `{}` timeout_ms must be in 1..={}",
                tool.name,
                MAX_HOST_TOOL_TIMEOUT.as_millis()
            )));
        }
    }

    Ok(manifest
        .tools
        .into_iter()
        .map(|tool| HostTool::from_declaration(tool, broker.clone()))
        .collect())
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn context(id: &str) -> ToolCallContext {
        ToolCallContext {
            run_id: "run-1".into(),
            call_id: id.into(),
            operation_id: format!("operation-{id}"),
        }
    }

    #[test]
    fn manifest_idempotency_is_explicit_and_defaults_to_false() {
        let broker = Arc::new(HostToolBroker::new(2));
        let raw = json!({
            "schema_version": 1,
            "provider": "mako-tools",
            "tools": [
                {
                    "name": "legacy",
                    "description": "legacy declaration",
                    "input_schema": {"type": "object"},
                    "effect": "side_effect",
                    "timeout_ms": 1000
                },
                {
                    "name": "deduplicated",
                    "description": "deduplicated declaration",
                    "input_schema": {"type": "object"},
                    "effect": "side_effect",
                    "idempotent": true,
                    "timeout_ms": 1000
                }
            ]
        })
        .to_string();

        let tools = parse_manifest(&raw, broker).unwrap();
        assert!(!tools[0].spec().idempotent);
        assert!(tools[1].spec().idempotent);
    }

    #[test]
    fn buffer_query_does_not_deliver_or_drop_a_call() {
        let broker = Arc::new(HostToolBroker::new(1));
        let (_id, _receiver) = broker
            .begin(
                "mako__project__check",
                &context("c1"),
                json!({}),
                Duration::from_secs(1),
            )
            .unwrap();
        let needed = match broker.poll(0) {
            HostToolPoll::BufferTooSmall(needed) => needed,
            other => panic!("unexpected poll: {other:?}"),
        };
        assert!(needed > 0);
        assert!(matches!(
            broker.poll(needed - 1),
            HostToolPoll::BufferTooSmall(_)
        ));
        assert!(matches!(broker.poll(needed), HostToolPoll::Ready(_)));
        assert_eq!(broker.poll(needed), HostToolPoll::Empty);
    }

    #[tokio::test]
    async fn queued_cancellation_removes_the_call_before_delivery() {
        let broker = Arc::new(HostToolBroker::new(1));
        let (id, receiver) = broker
            .begin(
                "mako__project__check",
                &context("c1"),
                json!({}),
                Duration::from_secs(1),
            )
            .unwrap();
        broker.cancel(&id, "run_cancelled");
        assert!(receiver.await.is_err());
        assert_eq!(broker.poll(4096), HostToolPoll::Empty);
    }

    #[test]
    fn full_queue_fails_without_evicting_the_first_call() {
        let broker = Arc::new(HostToolBroker::new(1));
        let _first = broker
            .begin(
                "mako__project__check",
                &context("c1"),
                json!({}),
                Duration::from_secs(1),
            )
            .unwrap();
        let error = broker
            .begin(
                "mako__project__check",
                &context("c2"),
                json!({}),
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(error, HostToolError::QueueFull);
        assert!(matches!(broker.poll(4096), HostToolPoll::Ready(_)));
    }

    #[tokio::test]
    async fn close_releases_a_delivered_waiter_without_blocking() {
        let broker = Arc::new(HostToolBroker::new(1));
        let (_id, receiver) = broker
            .begin(
                "mako__project__check",
                &context("c1"),
                json!({}),
                Duration::from_secs(1),
            )
            .unwrap();
        assert!(matches!(broker.poll(4096), HostToolPoll::Ready(_)));
        broker.close();
        assert_eq!(receiver.await.unwrap().unwrap_err(), HostToolError::Closed);
    }

    #[test]
    fn structured_host_error_keeps_code_details_and_machine_reason() {
        let result = HostToolResult::parse(
            &json!({
                "ok": false,
                "error": {
                    "code": "conflict",
                    "message": "revision changed",
                    "retryable": false,
                    "details": {"current_revision": 18}
                }
            })
            .to_string(),
        )
        .unwrap()
        .into_output();
        assert!(result.is_error);
        assert_eq!(result.error_reason, Some(ErrorReason::ToolFailed));
        let content: Value = serde_json::from_slice(&result.content).unwrap();
        assert_eq!(content["code"], "conflict");
        assert_eq!(content["details"]["current_revision"], 18);
    }
}
