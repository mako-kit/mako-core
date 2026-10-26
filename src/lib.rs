//! mako-core MVP.
//!
//! The MVP only exposes the Rust API. The host protocol and the C ABI are
//! deliberately out of scope; see `docs/spec/mvp` for the decisions.

pub mod engine;
pub mod event;
pub mod model;
pub mod taskmemo;
pub mod tool;

pub use engine::{Engine, EngineConfig, EngineError, EventStream, RunHandle, MAX_INLINE_BYTES};
pub use event::{Decision, Event, EventEnvelope, RunStatus};
pub use model::{openai::OpenAiClient, Message, ModelClient, ModelError, ModelReply, ToolCall};
pub use taskmemo::detailbook::{DetailBook, DetailError, DetailKind, DetailRef, FsDetailBook};
pub use taskmemo::envelope::{
    export_taskmemo, load_taskmemo, BlobEntry, Envelope, EnvelopeError, LoadedTaskMemo,
    TaskMemoPayload, SCHEMA_VERSION,
};
pub use taskmemo::taskline::{
    ActionRecord, FsTaskLine, Journaled, ReplayReport, TaskEvent, TaskLine, TaskLineError,
    TaskLineWarning, TaskView,
};
pub use tool::builtin::fs::{ReadFileTool, WriteFileTool};
pub use tool::builtin::http::HttpRequestTool;
pub use tool::builtin::shell::ShellTool;
pub use tool::{builtin_registry, Tool, ToolConfig, ToolError, ToolOutput, ToolRegistry, ToolSpec};
