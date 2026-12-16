//! C ABI for LibChatBackups.
//!
//! Handles are opaque owned pointers allocated with `Box`; every input buffer
//! is borrowed only for the duration of its call. Outputs are initialized even
//! when a call fails, and the failure detail is available from
//! [`lcb_last_error_json`] until the next business call on the same thread.

use lcb_codecs::{Document, Error, Plan};
use serde::Serialize;
use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};

mod api;
mod wire;

pub use api::*;

/// Version of the C ABI described by `include/libchatbackups.h`.
pub const LCB_ABI_VERSION: u32 = 1;
/// `0` on success, `1` on failure.
pub type LcbStatus = i32;
pub const LCB_STATUS_OK: LcbStatus = 0;
pub const LCB_STATUS_ERROR: LcbStatus = 1;

/// A borrowed or library-owned UTF-8 JSON or binary slice.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LcbBytes {
    pub ptr: *mut u8,
    pub len: usize,
}

impl LcbBytes {
    pub const fn empty() -> Self {
        Self { ptr: std::ptr::null_mut(), len: 0 }
    }
}

/// An owned parsed document handle.
pub struct LcbDocument {
    pub(crate) inner: Document,
}

/// An owned frozen write plan handle.
pub struct LcbPlan {
    pub(crate) inner: Plan,
}

const PANIC_MESSAGE: &str = "The operation panicked";
const FALLBACK_ERROR: &[u8] =
    br#"{"code":"internal","message":"The operation failed","diagnostics":[]}"#;

thread_local! {
    static LAST_ERROR: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn clear_last_error() {
    LAST_ERROR.with(|cell| cell.borrow_mut().clear());
}

fn fail(error: &Error) -> LcbStatus {
    let encoded = serde_json::to_vec(error).unwrap_or_else(|_| FALLBACK_ERROR.to_vec());
    LAST_ERROR.with(|cell| *cell.borrow_mut() = encoded);
    LCB_STATUS_ERROR
}

/// Run one business call: clear the previous error, contain any panic, and
/// publish a failure in the thread-local slot.
fn business<F: FnOnce() -> Result<(), Error>>(operation: F) -> LcbStatus {
    clear_last_error();
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(Ok(())) => LCB_STATUS_OK,
        Ok(Err(error)) => fail(&error),
        Err(_) => fail(&Error::new("internal", PANIC_MESSAGE)),
    }
}

pub(crate) fn invalid(message: &'static str) -> Error {
    Error::new("input.invalid", message)
}

pub(crate) fn require_out<T>(out: *const T) -> Result<(), Error> {
    if out.is_null() {
        Err(invalid("An output pointer is required"))
    } else {
        Ok(())
    }
}

/// Serialize a value into a library-owned output buffer. The buffer is
/// untouched until serialization has succeeded.
pub(crate) fn write_json<T: Serialize + ?Sized>(
    out: *mut LcbBytes,
    value: &T,
) -> Result<(), Error> {
    let encoded = serde_json::to_vec(value)
        .map_err(|_| Error::new("output.invalid", "The result could not be serialized"))?;
    // The caller has verified that `out` is non-null.
    unsafe { out.write(into_bytes(encoded)) };
    Ok(())
}

pub(crate) fn into_bytes(bytes: Vec<u8>) -> LcbBytes {
    if bytes.is_empty() {
        return LcbBytes::empty();
    }
    let boxed = bytes.into_boxed_slice();
    let len = boxed.len();
    let ptr = Box::into_raw(boxed) as *mut u8;
    LcbBytes { ptr, len }
}

unsafe fn free_bytes(bytes: LcbBytes) {
    if bytes.ptr.is_null() || bytes.len == 0 {
        return;
    }
    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes.ptr, bytes.len)));
}

pub(crate) fn json_value(bytes: &[u8], required: &'static str) -> Result<serde_json::Value, Error> {
    if bytes.is_empty() {
        return Err(invalid(required));
    }
    serde_json::from_slice(bytes).map_err(|error| {
        Error::new(
            "input.invalid",
            format!("Invalid JSON at line {} column {}", error.line(), error.column()),
        )
    })
}

pub(crate) unsafe fn bytes_slice<'a>(bytes: LcbBytes) -> Result<&'a [u8], Error> {
    if bytes.len == 0 {
        return Ok(&[]);
    }
    if bytes.ptr.is_null() {
        return Err(invalid("An input buffer is missing its pointer"));
    }
    Ok(std::slice::from_raw_parts(bytes.ptr, bytes.len))
}

/// Borrow every caller-supplied buffer for this call only.
pub(crate) unsafe fn buffer_slices<'a>(
    buffers: *const LcbBytes,
    count: usize,
) -> Result<Vec<&'a [u8]>, Error> {
    if count == 0 {
        return Ok(Vec::new());
    }
    if buffers.is_null() {
        return Err(invalid("The buffer list is missing its pointer"));
    }
    let list = std::slice::from_raw_parts(buffers, count);
    let mut slices = Vec::with_capacity(list.len());
    for buffer in list {
        slices.push(bytes_slice(*buffer)?);
    }
    Ok(slices)
}

pub(crate) unsafe fn document_ref<'a>(
    handle: *const LcbDocument,
) -> Result<&'a Document, Error> {
    if handle.is_null() {
        return Err(invalid("A document handle is required"));
    }
    Ok(&(*handle).inner)
}

pub(crate) unsafe fn document_mut<'a>(
    handle: *mut LcbDocument,
) -> Result<&'a mut Document, Error> {
    if handle.is_null() {
        return Err(invalid("A document handle is required"));
    }
    Ok(&mut (*handle).inner)
}

pub(crate) unsafe fn plan_ref<'a>(handle: *const LcbPlan) -> Result<&'a Plan, Error> {
    if handle.is_null() {
        return Err(invalid("A plan handle is required"));
    }
    Ok(&(*handle).inner)
}

#[no_mangle]
pub extern "C" fn lcb_last_error_json() -> LcbBytes {
    LAST_ERROR.with(|cell| {
        let bytes = cell.borrow();
        match bytes.len() {
            0 => LcbBytes::empty(),
            len => LcbBytes { ptr: bytes.as_ptr().cast_mut(), len },
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_bytes_free(bytes: LcbBytes) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe { free_bytes(bytes) }));
}

#[no_mangle]
pub extern "C" fn lcb_document_free(handle: *mut LcbDocument) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe { drop(Box::from_raw(handle)) }));
}

#[no_mangle]
pub extern "C" fn lcb_plan_free(handle: *mut LcbPlan) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe { drop(Box::from_raw(handle)) }));
}
