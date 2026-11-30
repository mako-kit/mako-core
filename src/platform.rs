//! Target execution and clock boundary. Agent policy never branches by OS.
#[cfg(not(target_arch = "wasm32"))]
pub trait ThreadBound: Send + Sync {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + Sync + ?Sized> ThreadBound for T {}
#[cfg(target_arch = "wasm32")]
pub trait ThreadBound {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> ThreadBound for T {}

#[cfg(not(target_arch = "wasm32"))]
pub trait SendBound: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + ?Sized> SendBound for T {}
#[cfg(target_arch = "wasm32")]
pub trait SendBound {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> SendBound for T {}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use tokio::{spawn, time};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_millis().min(u128::from(u64::MAX)) as u64
}
