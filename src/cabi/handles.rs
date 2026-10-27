use std::sync::Arc;

use tokio::runtime::Runtime;

use crate::{Engine, EventStream, RunHandle};

/// Opaque host handle for one engine. The host must treat this as a pointer
/// without inspecting its layout.
pub struct MakoEngine {
    pub(crate) engine: Engine,
    pub(crate) rt: Arc<Runtime>,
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
