//! Offline browser engine over the same Rust codecs as the native bindings.
//!
//! The WebAssembly side is intentionally synchronous; the worker wraps each
//! call in a Promise and speaks JSON plus binary buffers across the boundary.

#[cfg(not(target_arch = "wasm32"))]
mod host_stub;

#[cfg(target_arch = "wasm32")]
mod engine;
#[cfg(target_arch = "wasm32")]
mod storage;

#[cfg(target_arch = "wasm32")]
pub use engine::Engine;

#[cfg(not(target_arch = "wasm32"))]
pub use host_stub::Engine;
