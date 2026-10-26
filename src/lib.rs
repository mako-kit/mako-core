//! mako-core MVP.
//!
//! The MVP only exposes the Rust API. The host protocol and the C ABI are
//! deliberately out of scope; see `docs/spec/mvp` for the decisions.

pub mod engine;
pub mod event;
pub mod model;
pub mod taskmemo;
pub mod tools;

pub use engine::{Engine, EngineConfig, EngineError, EventStream, RunHandle, MAX_INLINE_BYTES};
pub use event::{Decision, Event, EventEnvelope, RunStatus};
pub use model::{openai::OpenAiClient, Message, ModelClient, ModelError, ModelReply};
pub use taskmemo::detailbook::{DetailBook, DetailError, DetailKind, DetailRef, FsDetailBook};
pub use taskmemo::envelope::{
    export_taskmemo, load_taskmemo, BlobEntry, Envelope, EnvelopeError, LoadedTaskMemo,
    TaskMemoPayload, SCHEMA_VERSION,
};
pub use taskmemo::taskline::{
    ActionRecord, FsTaskLine, Journaled, ReplayReport, TaskEvent, TaskLine, TaskLineError,
    TaskLineWarning, TaskView,
};
pub use taskmemo::{ContentBlock, ImageError, ImageSource, LoadError, TaskInput, ToolCall};
pub use tools::common::http::HttpRequestTool;
pub use tools::common::read_file::ReadFileTool;
pub use tools::common::write_file::WriteFileTool;
pub use tools::{
    default_registry, Tool, ToolConfig, ToolError, ToolOutput, ToolRegistry, ToolSpec,
};
