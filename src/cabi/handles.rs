use std::sync::Arc;

use tokio::runtime::Runtime;

use crate::{Engine, EventStream, RunHandle};

/// Opaque host handle for one engine. The host must treat this as a pointer
/// without inspecting its layout.
pub struct MakoEngine {
    pub(crate) engine: Engine,
    pub(crate) rt: Arc<Runtime>,
    /// Mirrors `config.image_support`; v8 image entry points reject images
    /// before they reach the journal when this is false.
    pub(crate) image_support: bool,
    /// Live MCP resources. Held for the engine's lifetime even when a Skill
    /// whitelist hides some of their tools from the registry.
    pub(crate) _connections: Vec<Arc<crate::capability::McpConnection>>,
}

impl Drop for MakoEngine {
    fn drop(&mut self) {
        self.engine.close_host_tools();
    }
}

/// Opaque host handle for one run and its event queue.
pub struct MakoRun {
    pub(crate) handle: RunHandle,
    pub(crate) events: EventStream,
    /// Serialized event retained after `POLL_BUFFER_TOO_SMALL` until the host
    /// retries with a larger buffer.
    pub(crate) pending: Option<Vec<u8>>,
    pub(crate) rt: Arc<Runtime>,
}
