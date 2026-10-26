//! Events emitted by the engine to the host.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::taskmemo::detailbook::DetailRef;

/// Host-facing event plus the run identity and a monotonically increasing
/// sequence number. The sequence is used by the host for deduplication and
/// reconnect handling; it is not the journal sequence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub run_id: String,
    pub seq: u64,
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Text {
        text: String,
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
    },
    Done {
        answer: String,
        turns: u32,
    },
    Error {
        message: String,
    },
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
