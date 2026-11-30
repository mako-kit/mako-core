//! mako-core MVP.
//!
//! The crate exposes the Rust API and a thin C ABI for non-Rust hosts. See
//! `docs/spec/v3-c-abi` for the binding contract.

pub mod cabi;
pub mod capability;
pub mod engine;
pub mod event;
pub mod model;
pub mod platform;
pub mod prompt;
pub mod taskmemo;
pub mod tools;

pub use capability::{
    assemble, assemble_with, AssembledCapabilities, CapabilityError, CapabilitySpec, McpConnector,
    McpServerSpec, StdioConnector, DEFAULT_MCP_TIMEOUT,
};
pub use engine::{
    Engine, EngineConfig, EngineError, EventStream, QueuedInput, RunHandle, SteerOutcome,
    MAX_INLINE_BYTES,
};
pub use event::{Decision, ErrorReason, Event, EventEnvelope, RunStatus};
pub use model::{
    openai::{OpenAiClient, ReasoningEffortSupport, UsageReporting},
    Message, ModelCandidate, ModelCapability, ModelClient, ModelContextProfile, ModelError,
    ModelReply, ModelRouting, ModelUsage, ModelUsageObserver, ReasoningEffort, ReasoningRequest,
    ResolvedRunOptions, RoutingMode, RunOptions, TokenEstimate,
};
pub use taskmemo::conversation::{ConversationItem, ConversationPage, MAX_CONVERSATION_PAGE_ITEMS};
pub use taskmemo::detailbook::{DetailBook, DetailError, DetailKind, DetailRef, FsDetailBook};
pub use taskmemo::envelope::{
    export_taskmemo, load_taskmemo, BlobEntry, Envelope, EnvelopeError, LoadedTaskMemo,
    TaskMemoPayload, SCHEMA_VERSION,
};
pub use taskmemo::taskline::{
    ActionRecord, FsTaskLine, Journaled, ModelAttemptState, ModelRequestPurpose,
    ModelUsageSnapshot, PartialDetail, ReplayReport, SeqRange, TaskEvent, TaskLine, TaskLineError,
    TaskLineWarning, TaskView,
};
pub use taskmemo::usage::{
    ModelUsageTotals, RunUsageTotal, TaskUsageView, UsageProjectionError, UsageTotal,
};
pub use taskmemo::{ContentBlock, ImageError, ImageSource, LoadError, TaskInput, ToolCall};
pub use tools::host::{HostToolBroker, HostToolError, HostToolPoll};
pub use tools::{
    ApprovalMode, PolicyDecision, SimpleToolPolicy, Tool, ToolCallContext, ToolEffect, ToolError,
    ToolExecution, ToolOutput, ToolPolicy, ToolPolicyRequest, ToolRegistry, ToolSpec,
};
