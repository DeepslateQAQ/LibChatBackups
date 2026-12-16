//! Access to the worker's synchronous staging bridge (`globalThis.lcbStorage`)
//! and the `BlobWriter` factory backed by it.

use lcb_storage::{Blob, BlobWriter, StorageError, WebBlobWriter};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{self, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use wasm_bindgen::{JsCast, JsValue};

use js_sys::{Array, Function, Reflect, Uint8Array};

thread_local! {
    static ACTIVE: RefCell<HashMap<u32, Weak<Lease>>> = RefCell::new(HashMap::new());
    static NEXT_SEQ: Cell<u64> = const { Cell::new(1) };
}

fn unavailable() -> StorageError {
    StorageError::new("storage.unavailable", "Storage operation failed")
}

fn storage_bridge() -> Result<JsValue, StorageError> {
    let bridge = Reflect::get(&js_sys::global(), &JsValue::from_str("lcbStorage")).map_err(|_| unavailable())?;
    if bridge.is_undefined() || bridge.is_null() {
        return Err(unavailable());
    }
    Ok(bridge)
}

fn storage_function(bridge: &JsValue, name: &str) -> Result<Function, StorageError> {
    Reflect::get(bridge, &JsValue::from_str(name))
        .map_err(|_| unavailable())?
        .dyn_into::<Function>()
        .map_err(|_| unavailable())
}

fn storage_value(method: &str, args: &[JsValue]) -> Result<JsValue, StorageError> {
    let bridge = storage_bridge()?;
    let function = storage_function(&bridge, method)?;
    let list = Array::new();
    for arg in args {
        list.push(arg);
    }
    Reflect::apply(&function, &bridge, &list).map_err(|_| unavailable())
}

fn storage_close(handle: u32) {
    let _ = storage_value("close", &[JsValue::from_f64(handle as f64)]);
}

fn handle_arg(value: JsValue) -> Result<u32, StorageError> {
    value
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= f64::from(u32::MAX))
        .map(|v| v as u32)
        .ok_or_else(unavailable)
}

fn storage_create() -> Result<u32, StorageError> {
    handle_arg(storage_value("create", &[])?)
}

fn storage_register_input(buffer: &JsValue) -> Result<u32, StorageError> {
    handle_arg(storage_value("registerInput", &[buffer.clone()])?)
}

struct Lease {
    handle: u32,
    seq: u64,
    persistent: AtomicBool,
    closed: AtomicBool,
}

impl Lease {
    fn new(handle: u32) -> Arc<Self> {
        let seq = NEXT_SEQ.with(|cell| {
            let seq = cell.get();
            cell.set(seq + 1);
            seq
        });
        let lease = Arc::new(Self {
            handle,
            seq,
            persistent: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });
        ACTIVE.with(|active| {
            active.borrow_mut().insert(handle, Arc::downgrade(&lease));
        });
        lease
    }

    fn close_now(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            storage_close(self.handle);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            storage_close(self.handle);
        }
        ACTIVE.with(|active| {
            active.borrow_mut().remove(&self.handle);
        });
    }
}

pub fn current_seq() -> u64 {
    NEXT_SEQ.with(|cell| cell.get())
}

/// State that survives the call (stored documents, plans and outputs) owns its
/// storage handles; mark leases created during this successful call as such.
pub fn mark_persistent_since(seq: u64) {
    ACTIVE.with(|active| {
        for weak in active.borrow().values() {
            if let Some(lease) = weak.upgrade() {
                if lease.seq >= seq {
                    lease.persistent.store(true, Ordering::SeqCst);
                }
            }
        }
    });
}

/// Close handles that are not owned by a live document, plan or output.
pub fn release_transients() {
    let targets: Vec<Arc<Lease>> = ACTIVE.with(|active| {
        active
            .borrow()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|lease| !lease.persistent.load(Ordering::SeqCst))
            .collect()
    });
    for lease in targets {
        lease.close_now();
    }
    ACTIVE.with(|active| {
        active.borrow_mut().retain(|_, weak| {
            weak.upgrade()
                .is_some_and(|lease| lease.persistent.load(Ordering::SeqCst))
        });
    });
}

fn read_into(lease: &Lease, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
    if dst.is_empty() {
        return Ok(0);
    }
    if lease.closed.load(Ordering::SeqCst) {
        return Err(io::Error::new(io::ErrorKind::Other, "Storage handle is closed"));
    }
    let bridge = storage_bridge().map_err(io::Error::other)?;
    let function = storage_function(&bridge, "read").map_err(io::Error::other)?;
    let args = Array::new();
    args.push(&JsValue::from_f64(lease.handle as f64));
    args.push(&JsValue::from_f64(offset as f64));
    // The view is consumed synchronously without retaining the pointer.
    let view = unsafe { Uint8Array::view_mut_raw(dst.as_mut_ptr(), dst.len()) };
    args.push(&view);
    let result = Reflect::apply(&function, &bridge, &args)
        .map_err(|_| io::Error::new(io::ErrorKind::Other, "Storage read failed"))?;
    let read = result
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= dst.len() as f64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Short storage read"))?;
    Ok(read as usize)
}

fn write_from(lease: &Lease, offset: u64, src: &[u8]) -> io::Result<()> {
    if src.is_empty() {
        return Ok(());
    }
    if lease.closed.load(Ordering::SeqCst) {
        return Err(io::Error::new(io::ErrorKind::Other, "Storage handle is closed"));
    }
    let bridge = storage_bridge().map_err(io::Error::other)?;
    let function = storage_function(&bridge, "write").map_err(io::Error::other)?;
    let args = Array::new();
    args.push(&JsValue::from_f64(lease.handle as f64));
    args.push(&JsValue::from_f64(offset as f64));
    let view = unsafe { Uint8Array::view(src) };
    args.push(&view);
    Reflect::apply(&function, &bridge, &args)
        .map_err(|_| io::Error::new(io::ErrorKind::Other, "Storage write failed"))?;
    Ok(())
}

/// A `File`-backed immutable snapshot read synchronously through the worker's
/// staging bridge. The JS input handle closes when the snapshot is dropped.
pub fn blob_from_file(value: &JsValue) -> Result<Blob, StorageError> {
    let size = Reflect::get(value, &JsValue::from_str("size"))
        .map_err(|_| unavailable())?
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(unavailable)? as u64;
    let handle = storage_register_input(value)?;
    let lease = Lease::new(handle);
    let reader = Arc::clone(&lease);
    Ok(Blob::from_web_reader(size, move |offset, dst| read_into(&reader, offset, dst)))
}

struct WebWriter {
    lease: Arc<Lease>,
    position: u64,
    length: u64,
}

impl Write for WebWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        write_from(&self.lease, self.position, buf)?;
        self.position = self.position.saturating_add(buf.len() as u64);
        if self.position > self.length {
            self.length = self.position;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for WebWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.position = next;
        Ok(next)
    }
}

impl WebBlobWriter for WebWriter {
    fn finish(self: Box<Self>) -> Result<Blob, StorageError> {
        let Self { lease, length, .. } = *self;
        let reader = Arc::clone(&lease);
        Ok(Blob::from_web_reader(length, move |offset, dst| {
            read_into(&reader, offset, dst)
        }))
    }
}

fn web_factory() -> Result<Box<dyn WebBlobWriter>, StorageError> {
    let handle = storage_create()?;
    let lease = Lease::new(handle);
    Ok(Box::new(WebWriter { lease, position: 0, length: 0 }))
}

/// Install the worker staging factory. Idempotent across repeated Engine
/// construction in the same worker.
pub fn install_factory() {
    let _ = BlobWriter::set_web_factory(Some(web_factory));
}
