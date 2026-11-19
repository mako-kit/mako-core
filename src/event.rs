//! Events emitted by the engine to the host.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::taskmemo::detailbook::DetailRef;
use crate::taskmemo::taskline::{ModelAttemptState, ModelRequestPurpose};
use crate::taskmemo::usage::ModelUsageTotals;
use crate::ModelUsage;

/// Host-facing event plus the run identity and a monotonically increasing
/// sequence number. The sequence is used by the host for deduplication and
/// reconnect handling; it is not the journal sequence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub run_id: String,
    pub seq: u64,
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRouteStage {
    Selected,
    Cooldown,
    Failed,
    Succeeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRouteRecord {
    pub scope_id: String,
    pub logical_request_id: String,
    pub run_id: String,
    pub turn_id: u32,
    pub request_id: String,
    pub model: String,
    pub stage: ModelRouteStage,
    pub attempt_id: Option<String>,
    pub reason: Option<ErrorReason>,
    pub http_status: Option<u16>,
    pub cooldown_until_ms: u64,
    pub deadline_ms: u64,
    pub summary_deadline_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ModelRoute {
        #[serde(flatten)]
        route: ModelRouteRecord,
        restored: bool,
    },
    Text {
        text: String,
    },
    /// An incremental slice of the current turn's assistant text. Deltas are a
    /// runtime rendering signal only: they are never written to the journal
    /// (the journal records the final `Text`/`FinalAnswer`), and a run that is
    /// replayed never re-emits them. The host accumulates deltas to render the
    /// answer as it streams. Only assistant text is streamed this way; tool
    /// call arguments are not emitted as deltas.
    TextDelta {
        text: String,
    },
    /// Signals that any text deltas already shown for the current turn must be
    /// discarded. Emitted before the engine falls back from a failed stream to
    /// a non-streaming retry: the retried whole answer may differ from what was
    /// streamed (model output is non-deterministic), so the host clears its
    /// streamed preview and re-renders from the subsequent `Text`.
    StreamReset,
    ModelUsage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<u32>,
        request_id: String,
        attempt_id: String,
        attempt_index: u32,
        purpose: ModelRequestPurpose,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        state: ModelAttemptState,
        revision: u32,
        provider_usage_final: bool,
        restored: bool,
        usage: ModelUsage,
        run_total: Box<ModelUsageTotals>,
        task_total: Box<ModelUsageTotals>,
    },
    ActionRequest {
        call_id: String,
        tool: String,
        args: Value,
    },
    NeedConfirm {
        call_id: String,
        tool: String,
        args: Value,
    },
    ActionResult {
        call_id: String,
        detail_ref: DetailRef,
        summary: String,
        is_error: bool,
        #[serde(default)]
        error_reason: Option<ErrorReason>,
    },
    Done {
        answer: String,
        turns: u32,
    },
    Error {
        message: String,
        #[serde(default)]
        reason: ErrorReason,
        #[serde(default)]
        retryable: bool,
        #[serde(default)]
        http_status: Option<u16>,
    },
}

/// Machine-readable cause of a failed run or tool action.
///
/// `message` stays human-readable; hosts branch on this enum, never on text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorReason {
    MissingKey,
    AuthFailed,
    RateLimited,
    EndpointUnreachable,
    ModelNotFound,
    ModelUnavailable,
    UnsupportedParam,
    ContextLengthExceeded,
    ContextBudgetExceeded,
    BudgetExceeded,
    Cancelled,
    Timeout,
    WorkerMissing,
    ToolFailed,
    OutcomeUnknown,
    #[default]
    Internal,
}

impl ErrorReason {
    pub fn retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::EndpointUnreachable | Self::Timeout
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approve,
    Reject,
}

/// Lifecycle of a single run.
///
/// `Idle` is the state of a task whose journal has no run yet. It is an
/// implementation addition needed by `TaskView`; the journal still only
/// records terminal run states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Idle,
    Running,
    Done,
    Cancelled,
    Failed,
    BudgetExceeded,
    Interrupted,
}

impl RunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Cancelled | Self::BudgetExceeded | Self::Interrupted
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_error_json_defaults_to_internal_and_not_retryable() {
        let event: Event = serde_json::from_value(json!({
            "type": "error",
            "message": "boom"
        }))
        .unwrap();
        assert_eq!(
            event,
            Event::Error {
                message: "boom".into(),
                reason: ErrorReason::Internal,
                retryable: false,
                http_status: None,
            }
        );
    }

    #[test]
    fn old_action_result_json_defaults_to_no_error_reason() {
        let event: Event = serde_json::from_value(json!({
            "type": "action_result",
            "call_id": "c1",
            "detail_ref": {"key": "aa", "bytes": 1, "kind": "generic"},
            "summary": "x",
            "is_error": true
        }))
        .unwrap();
        match event {
            Event::ActionResult { error_reason, .. } => assert_eq!(error_reason, None),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn error_json_exposes_all_machine_fields() {
        let value = serde_json::to_value(Event::Error {
            message: "slow down".into(),
            reason: ErrorReason::RateLimited,
            retryable: true,
            http_status: Some(429),
        })
        .unwrap();
        assert_eq!(value["reason"], "rate_limited");
        assert_eq!(value["retryable"], true);
        assert_eq!(value["http_status"], 429);
    }

    #[test]
    fn every_reason_has_the_frozen_wire_name() {
        let cases = [
            (ErrorReason::MissingKey, "missing_key"),
            (ErrorReason::AuthFailed, "auth_failed"),
            (ErrorReason::RateLimited, "rate_limited"),
            (ErrorReason::EndpointUnreachable, "endpoint_unreachable"),
            (ErrorReason::ModelNotFound, "model_not_found"),
            (ErrorReason::ModelUnavailable, "model_unavailable"),
            (ErrorReason::UnsupportedParam, "unsupported_param"),
            (
                ErrorReason::ContextLengthExceeded,
                "context_length_exceeded",
            ),
            (
                ErrorReason::ContextBudgetExceeded,
                "context_budget_exceeded",
            ),
            (ErrorReason::BudgetExceeded, "budget_exceeded"),
            (ErrorReason::Cancelled, "cancelled"),
            (ErrorReason::Timeout, "timeout"),
            (ErrorReason::WorkerMissing, "worker_missing"),
            (ErrorReason::ToolFailed, "tool_failed"),
            (ErrorReason::OutcomeUnknown, "outcome_unknown"),
            (ErrorReason::Internal, "internal"),
        ];
        for (reason, wire) in cases {
            assert_eq!(serde_json::to_value(reason).unwrap(), wire);
        }
    }
}
