//! Private binary storage for untrusted backups.
mod archive;
mod blob;
#[cfg(not(target_arch = "wasm32"))]
mod database;
#[cfg(target_arch = "wasm32")]
mod database_web;
mod publish;
mod wal;

pub use archive::*;
pub use blob::*;
#[cfg(not(target_arch = "wasm32"))]
pub use database::*;
#[cfg(target_arch = "wasm32")]
pub use database_web::*;
pub use publish::*;
pub use wal::*;

pub type Members = std::collections::BTreeMap<String, Blob>;

#[derive(Debug, Clone)]
pub struct StorageError {
    pub code: &'static str,
    pub message: String,
}
impl StorageError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}
impl std::fmt::Display for StorageError {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        write!(f,"{}: {}",self.code,self.message)
    }
}
impl std::error::Error for StorageError {}
impl From<std::io::Error> for StorageError {
    fn from(error: std::io::Error) -> Self {
        use std::io::ErrorKind;
        match error.kind() {
            ErrorKind::AlreadyExists => Self::new("output.exists", "The output already exists"),
            ErrorKind::NotFound => Self::new("storage.not_found", "The requested file was not found"),
            ErrorKind::InvalidData | ErrorKind::UnexpectedEof => Self::new("input.invalid", "Invalid or truncated data"),
            _ => Self::new("storage.unavailable", "Storage operation failed"),
        }
    }
}
impl From<serde_json::Error> for StorageError {
    fn from(_:serde_json::Error)->Self { Self::new("input.invalid", "Invalid JSON data") }
}
