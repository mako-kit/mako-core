use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::slice;

use crate::engine::EngineError;
use crate::taskmemo::envelope::EnvelopeError;
use crate::taskmemo::taskline::TaskLineError;

pub const MAKO_OK: i32 = 0;
pub const MAKO_ERR_NULL_HANDLE: i32 = -1;
pub const MAKO_ERR_INVALID_ARG: i32 = -2;
pub const MAKO_ERR_STATE_MISUSE: i32 = -3;
pub const MAKO_ERR_INTERNAL: i32 = -4;
pub const MAKO_ERR_PANIC: i32 = -5;
pub const MAKO_ERR_BUFFER_TOO_SMALL: i32 = -6;

pub const MAKO_POLL_OK: i32 = 1;
pub const MAKO_POLL_EMPTY: i32 = 2;
pub const MAKO_POLL_CLOSED: i32 = 3;
pub const MAKO_POLL_BUFFER_TOO_SMALL: i32 = 4;

pub const MAKO_STATUS_IDLE: i32 = 0;
pub const MAKO_STATUS_RUNNING: i32 = 1;
pub const MAKO_STATUS_DONE: i32 = 2;
pub const MAKO_STATUS_CANCELLED: i32 = 3;
pub const MAKO_STATUS_FAILED: i32 = 4;
pub const MAKO_STATUS_BUDGET_EXCEEDED: i32 = 5;
pub const MAKO_STATUS_INTERRUPTED: i32 = 6;

pub const MAKO_DECISION_REJECT: i32 = 0;
pub const MAKO_DECISION_APPROVE: i32 = 1;

pub const MAKO_EXPORT_ALL: u64 = u64::MAX;

const PANIC_MESSAGE: &str = "internal panic at C ABI boundary";

thread_local! {
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

#[derive(Debug)]
pub(crate) struct CabiError {
    code: i32,
    message: String,
}

pub(crate) type CabiResult<T> = Result<T, CabiError>;

impl CabiError {
    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(MAKO_ERR_INVALID_ARG, message)
    }

    pub(crate) fn state(message: impl Into<String>) -> Self {
        Self::new(MAKO_ERR_STATE_MISUSE, message)
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(MAKO_ERR_INTERNAL, message)
    }

    pub(crate) fn from_engine(err: EngineError) -> Self {
        let message = err.to_string();
        match err {
            EngineError::TaskLine(TaskLineError::TaskBusy { .. })
            | EngineError::Envelope(EnvelopeError::TaskLine(TaskLineError::TaskBusy { .. }))
            | EngineError::RunAlreadyActive(_)
            | EngineError::UnfinishedRun(_)
            | EngineError::TaskAlreadyStarted
            | EngineError::NotResumable(_)
            | EngineError::NoRun
            | EngineError::RunClosed
            | EngineError::HostToolsState(_) => Self::state(message),
            EngineError::InvalidGoal
            | EngineError::Config(_)
            | EngineError::RunOptions(_)
            | EngineError::Envelope(_)
            | EngineError::Image(_)
            | EngineError::Load(_)
            | EngineError::HostToolsInvalid(_) => Self::invalid(message),
            EngineError::TaskLine(_)
            | EngineError::Detail(_)
            | EngineError::Usage(_)
            | EngineError::Io { .. } => Self::internal(message),
        }
    }

    pub(crate) fn report(self) -> i32 {
        set_last_error(&self.message);
        self.code
    }
}

pub(crate) fn set_last_error(message: impl Into<String>) {
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = Some(message.into());
    });
}

pub(crate) fn last_error() -> Option<String> {
    LAST_ERROR.with(|slot| slot.borrow().clone())
}

pub(crate) fn ffi_guard(f: impl FnOnce() -> i32) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(code) => code,
        Err(_) => {
            set_last_error(PANIC_MESSAGE);
            MAKO_ERR_PANIC
        }
    }
}

pub(crate) fn ffi_guard_void(f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        set_last_error(PANIC_MESSAGE);
    }
}

pub(crate) fn read_utf8(ptr: *const u8, len: usize) -> CabiResult<String> {
    let bytes = if len == 0 {
        &[][..]
    } else if ptr.is_null() {
        return Err(CabiError::invalid(
            "null input pointer with non-zero length",
        ));
    } else {
        // SAFETY: the caller promises that `ptr` points to `len` readable bytes.
        unsafe { slice::from_raw_parts(ptr, len) }
    };
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| CabiError::invalid("input is not valid UTF-8"))
}

pub(crate) fn read_bytes(ptr: *const u8, len: usize) -> CabiResult<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    if ptr.is_null() {
        return Err(CabiError::invalid(
            "null input pointer with non-zero length",
        ));
    }
    // SAFETY: the caller promises that `ptr` points to `len` readable bytes.
    Ok(unsafe { slice::from_raw_parts(ptr, len) }.to_vec())
}

pub(crate) fn write_bytes(
    data: &[u8],
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
    too_small_code: i32,
) -> i32 {
    if out_len.is_null() {
        return MAKO_ERR_INVALID_ARG;
    }
    // SAFETY: `out_len` is a caller-provided writable pointer.
    unsafe { *out_len = data.len() };

    if data.len() > out_cap {
        return too_small_code;
    }
    if data.is_empty() {
        return MAKO_OK;
    }
    if out_buf.is_null() {
        return MAKO_ERR_INVALID_ARG;
    }
    // SAFETY: the caller promises `out_buf` has at least `out_cap` writable
    // bytes, and we only write `data.len()` bytes after checking the capacity.
    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), out_buf, data.len()) };
    MAKO_OK
}
