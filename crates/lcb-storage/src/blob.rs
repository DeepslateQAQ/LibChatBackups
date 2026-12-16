use crate::StorageError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::BufWriter;
#[cfg(not(target_arch = "wasm32"))]
use tempfile::{NamedTempFile, TempDir, TempPath};

// Bound the combined cost of small staged members as well as individual ones.
// Count every allocation once, irrespective of the number of plans/readers.
const MEMORY_BUDGET: usize = 64 * 1024 * 1024;
static RESIDENT: AtomicUsize = AtomicUsize::new(0);
#[cfg(not(target_arch = "wasm32"))]
const SPILL_AT: u64 = 1024 * 1024;

/// Immutable binary snapshot. Cloning only extends the storage lifetime.
#[derive(Clone)]
pub struct Blob(Arc<Snapshot>);

struct Snapshot {
    data: Data,
    len: u64,
    sha256: OnceLock<String>,
}

enum Data {
    Memory(Vec<u8>),
    // Keep the name in a private directory. A directory import may contain
    // thousands of files, so only active readers hold open descriptors.
    #[cfg(not(target_arch = "wasm32"))]
    File {
        path: TempPath,
        _directory: Arc<TempDir>,
    },
    #[cfg(target_arch = "wasm32")]
    Web(Box<WebRead>),
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Data::Memory(bytes) = &self.data {
            RESIDENT.fetch_sub(bytes.capacity(), Ordering::Relaxed);
        }
    }
}

impl fmt::Debug for Blob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Blob").field("len", &self.len()).finish_non_exhaustive()
    }
}

impl From<Vec<u8>> for Blob {
    fn from(bytes: Vec<u8>) -> Self {
        // This conversion cannot report I/O errors. Retain the caller's
        // allocation if private storage is unavailable; never lose its bytes.
        #[cfg(not(target_arch = "wasm32"))]
        if bytes.capacity() as u64 > memory_limit() {
            if let Ok(blob) = Self::stage_bytes(&bytes) {
                return blob;
            }
        }
        RESIDENT.fetch_add(bytes.capacity(), Ordering::Relaxed);
        Self::snapshot(bytes.len() as u64, Data::Memory(bytes))
    }
}

fn memory_limit() -> u64 {
    let left = MEMORY_BUDGET.saturating_sub(RESIDENT.load(Ordering::Relaxed)) as u64;
    #[cfg(not(target_arch = "wasm32"))]
    let left = left.min(SPILL_AT);
    left
}

// Both the initial path and the opened handle must represent regular files.
// Never follow a substituted link or block opening a substituted pipe.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

impl Blob {
    fn snapshot(len: u64, data: Data) -> Self {
        Self(Arc::new(Snapshot { data, len, sha256: OnceLock::new() }))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stage_bytes(bytes: &[u8]) -> Result<Self, StorageError> {
        let directory = staging_directory()?;
        let mut file = NamedTempFile::new_in(directory.path())?;
        file.write_all(bytes)?;
        Self::from_staged_file(file.into_temp_path(), directory)
    }

    /// Adopt a sealed file from a private staging directory, never a user path.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn from_staged_file(
        path: TempPath,
        directory: impl Into<Arc<TempDir>>,
    ) -> Result<Self, StorageError> {
        let directory = directory.into();
        let metadata = path.symlink_metadata()?;
        if path.parent() != Some(directory.path()) || !metadata.is_file() {
            return Err(StorageError::new("storage.unavailable", "Invalid staging file"));
        }
        Ok(Self::snapshot(metadata.len(), Data::File { path, _directory: directory }))
    }

    /// Open a regular file read-only and take an independent, bounded-buffer
    /// snapshot. The original path is never reopened by a reader or plan.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_path(path: &Path) -> Result<Self, StorageError> {
        let invalid = || StorageError::new("input.invalid", "A regular input file is required");
        if !path.symlink_metadata()?.is_file() {
            return Err(invalid());
        }
        let input = open_regular(path)?;
        let before = input.metadata()?;
        let mut writer = BlobWriter::new()?;
        if before.len() > SPILL_AT {
            writer.spill()?;
        }
        let copied = io::copy(&mut (&input).take(before.len()), &mut writer)?;
        let after = input.metadata()?;
        if copied != before.len() || after.len() != before.len()
            || after.modified().ok() != before.modified().ok()
        {
            return Err(StorageError::new("input.changed", "The input changed while being read"));
        }
        writer.finish()
    }

    #[cfg(target_arch = "wasm32")]
    pub fn from_path(_: &Path) -> Result<Self, StorageError> {
        Err(StorageError::new("storage.unavailable", "Local paths are unavailable in the worker"))
    }

    pub fn len(&self) -> u64 {
        self.0.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn reader(&self) -> BlobReader {
        BlobReader {
            #[cfg(not(target_arch = "wasm32"))]
            file: None,
            blob: self.clone(),
            position: 0,
        }
    }

    /// Read up to `length` bytes. Offsets at or beyond EOF yield an empty range.
    pub fn read_at(&self, offset: u64, length: usize) -> Result<Vec<u8>, StorageError> {
        let size = self.len().saturating_sub(offset).min(length as u64) as usize;
        if size == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        out.try_reserve_exact(size).map_err(|_| range_too_large())?;
        if let Data::Memory(bytes) = &self.0.data {
            let start = offset as usize;
            out.extend_from_slice(&bytes[start..start + size]);
        } else {
            let mut reader = self.reader();
            reader.seek(SeekFrom::Start(offset))?;
            out.resize(size, 0);
            reader.read_exact(&mut out)?;
        }
        Ok(out)
    }

    pub fn bytes(&self) -> Result<Vec<u8>, StorageError> {
        self.read_at(0, usize::try_from(self.len()).map_err(|_| range_too_large())?)
    }

    pub fn sha256(&self) -> Result<String, StorageError> {
        if let Some(hex) = self.0.sha256.get() {
            return Ok(hex.clone());
        }
        let mut digest = Sha256::new();
        if let Data::Memory(bytes) = &self.0.data {
            digest.update(bytes);
        } else {
            io::copy(&mut self.reader(), &mut digest)?;
        }
        let hex = format!("{:x}", digest.finalize());
        let _ = self.0.sha256.set(hex.clone());
        Ok(hex)
    }

    pub fn json(&self) -> Result<Value, StorageError> {
        let parsed = match &self.0.data {
            Data::Memory(bytes) => serde_json::from_slice(bytes),
            _ => serde_json::from_reader(BufReader::new(self.reader())),
        };
        parsed.map_err(|error| match error.io_error_kind() {
            Some(kind) => StorageError::from(io::Error::from(kind)),
            None => error.into(),
        })
    }
}

fn range_too_large() -> StorageError {
    StorageError::new("storage.unavailable", "The requested range does not fit in memory")
}

/// A seekable independent cursor. It keeps the snapshot alive until closed.
pub struct BlobReader {
    #[cfg(not(target_arch = "wasm32"))]
    file: Option<File>,
    blob: Blob,
    position: u64,
}

impl Clone for BlobReader {
    fn clone(&self) -> Self {
        Self { position: self.position, ..self.blob.reader() }
    }
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let available = self.blob.len().saturating_sub(self.position);
        let size = available.min(buf.len() as u64) as usize;
        if size == 0 {
            return Ok(0);
        }
        let buf = &mut buf[..size];
        let n = match &self.blob.0.data {
            Data::Memory(bytes) => {
                let start = self.position as usize;
                buf.copy_from_slice(&bytes[start..start + size]);
                size
            }
            #[cfg(not(target_arch = "wasm32"))]
            Data::File { path, .. } => {
                let file = match &mut self.file {
                    Some(file) => file,
                    None => {
                        let mut file = open_regular(path)?;
                        if self.position != 0 {
                            file.seek(SeekFrom::Start(self.position))?;
                        }
                        self.file.insert(file)
                    }
                };
                file.read(buf)?
            }
            #[cfg(target_arch = "wasm32")]
            Data::Web(read) => read(self.position, buf)?,
        };
        if n == 0 || n > size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for BlobReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.blob.len().checked_add_signed(delta),
        }.ok_or(io::ErrorKind::InvalidInput)?;
        #[cfg(not(target_arch = "wasm32"))]
        if next != self.position && next < self.blob.len() {
            if let Some(file) = &mut self.file {
                file.seek(SeekFrom::Start(next))?;
            }
        }
        self.position = next;
        Ok(next)
    }
}

/// Stages a seekable output until the writer is consumed by `finish`.
pub struct BlobWriter(Sink);

enum Sink {
    Memory(Cursor<Vec<u8>>),
    #[cfg(not(target_arch = "wasm32"))]
    File(BufWriter<NamedTempFile>, Arc<TempDir>),
    #[cfg(target_arch = "wasm32")]
    Web(Box<dyn WebBlobWriter>),
}

#[cfg(not(target_arch = "wasm32"))]
fn staging_directory() -> io::Result<Arc<TempDir>> {
    use std::{cell::RefCell, sync::Weak};
    thread_local! {
        static DIRECTORY: RefCell<Weak<TempDir>> = const { RefCell::new(Weak::new()) };
    }
    DIRECTORY.with_borrow_mut(|current| {
        if let Some(dir) = current.upgrade() {
            return Ok(dir);
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix("lcb-stage-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = Arc::new(builder.tempdir()?);
        *current = Arc::downgrade(&dir);
        Ok(dir)
    })
}

impl BlobWriter {
    pub fn new() -> Result<Self, StorageError> {
        #[cfg(target_arch = "wasm32")]
        if let Some(create) = WEB_FACTORY.get() {
            return Ok(Self(Sink::Web(create()?)));
        }
        Ok(Self(Sink::Memory(Cursor::new(Vec::new()))))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn spill(&mut self) -> io::Result<()> {
        if let Sink::Memory(cursor) = &self.0 {
            let directory = staging_directory()?;
            let mut file = NamedTempFile::new_in(directory.path())?;
            file.write_all(cursor.get_ref())?;
            file.seek(SeekFrom::Start(cursor.position()))?;
            self.0 = Sink::File(BufWriter::new(file), directory);
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Blob, StorageError> {
        self.flush()?;
        match self.0 {
            Sink::Memory(bytes) => Ok(Blob::from(bytes.into_inner())),
            #[cfg(not(target_arch = "wasm32"))]
            Sink::File(file, directory) => {
                let file = file.into_inner().map_err(|e| e.into_error())?;
                Blob::from_staged_file(file.into_temp_path(), directory)
            }
            #[cfg(target_arch = "wasm32")]
            Sink::Web(writer) => writer.finish(),
        }
    }
}

impl Write for BlobWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Sink::Memory(cursor) = &self.0 {
            let end = cursor.position().saturating_add(buf.len() as u64);
            if end > memory_limit() {
                #[cfg(not(target_arch = "wasm32"))]
                self.spill()?;
                #[cfg(target_arch = "wasm32")]
                return Err(io::ErrorKind::OutOfMemory.into());
            }
        }
        match &mut self.0 {
            Sink::Memory(bytes) => bytes.write(buf),
            #[cfg(not(target_arch = "wasm32"))]
            Sink::File(file, _) => file.write(buf),
            #[cfg(target_arch = "wasm32")]
            Sink::Web(writer) => writer.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            Sink::Memory(_) => Ok(()),
            #[cfg(not(target_arch = "wasm32"))]
            Sink::File(file, _) => file.flush(),
            #[cfg(target_arch = "wasm32")]
            Sink::Web(writer) => writer.flush(),
        }
    }
}

impl Seek for BlobWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match &mut self.0 {
            Sink::Memory(bytes) => bytes.seek(pos),
            #[cfg(not(target_arch = "wasm32"))]
            Sink::File(file, _) => file.seek(pos),
            #[cfg(target_arch = "wasm32")]
            Sink::Web(writer) => writer.seek(pos),
        }
    }
}

#[cfg(target_arch = "wasm32")]
type WebRead = dyn Fn(u64, &mut [u8]) -> io::Result<usize> + Send + Sync;

#[cfg(target_arch = "wasm32")]
impl Blob {
    /// Keep an immutable File or sealed OPFS handle alive through the captured
    /// worker-side resource lease. The closure receives absolute byte offsets.
    pub fn from_web_reader(
        len: u64,
        read: impl Fn(u64, &mut [u8]) -> io::Result<usize> + Send + Sync + 'static,
    ) -> Self {
        Self::snapshot(len, Data::Web(Box::new(read)))
    }
}

/// The worker controls its task's aggregate memory budget and OPFS lifetime.
#[cfg(target_arch = "wasm32")]
pub trait WebBlobWriter: Write + Seek {
    fn finish(self: Box<Self>) -> Result<Blob, StorageError>;
}

#[cfg(target_arch = "wasm32")]
pub type WebBlobFactory = fn() -> Result<Box<dyn WebBlobWriter>, StorageError>;

#[cfg(target_arch = "wasm32")]
thread_local! {
    static WEB_FACTORY: std::cell::Cell<Option<WebBlobFactory>> = const { std::cell::Cell::new(None) };
}

#[cfg(target_arch = "wasm32")]
impl BlobWriter {
    /// Set the worker's staging factory, returning the previous registration.
    pub fn set_web_factory(factory: Option<WebBlobFactory>) -> Option<WebBlobFactory> {
        WEB_FACTORY.replace(factory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_and_hash_are_independent_of_reader_positions() {
        fn shared<T: Send + Sync>() {}
        shared::<Blob>();
        let blob = Blob::from(b"abc".to_vec());
        assert_eq!(blob.read_at(1, usize::MAX).unwrap(), b"bc");
        assert!(blob.read_at(u64::MAX, usize::MAX).unwrap().is_empty());
        let mut reader = blob.reader();
        assert!(reader.seek(SeekFrom::End(-4)).is_err());
        assert_eq!(reader.stream_position().unwrap(), 0);
        reader.seek(SeekFrom::Start(u64::MAX)).unwrap();
        assert!(reader.seek(SeekFrom::Current(1)).is_err());
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        reader.seek(SeekFrom::End(-1)).unwrap();
        assert_eq!(blob.sha256().unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let mut last = [0];
        reader.read_exact(&mut last).unwrap();
        assert_eq!(last, *b"c");
        assert_eq!(blob.bytes().unwrap(), b"abc");
    }

    #[test]
    fn writer_seals_the_entire_output_after_header_rewrites() {
        let mut writer = BlobWriter::new().unwrap();
        writer.write_all(br#"{"version":1}"#).unwrap();
        writer.seek(SeekFrom::End(-2)).unwrap();
        writer.write_all(b"2").unwrap();
        let blob = writer.finish().unwrap();
        assert_eq!(blob.json().unwrap(), serde_json::json!({"version": 2}));
        let empty = BlobWriter::new().unwrap().finish().unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.json().unwrap_err().code, "input.invalid");
        assert_eq!(empty.sha256().unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn spilling_preserves_bytes_holes_and_independent_cursors() {
        let mut writer = BlobWriter::new().unwrap();
        writer.write_all(b"abc").unwrap();
        writer.seek(SeekFrom::Start(SPILL_AT)).unwrap();
        writer.write_all(b"end").unwrap();
        writer.rewind().unwrap();
        writer.write_all(b"A").unwrap();
        let blob = writer.finish().unwrap();
        let Data::File {path, ..} = &blob.0.data else { panic!("expected disk storage") };
        let path = path.to_path_buf();
        assert_eq!(blob.len(), SPILL_AT + 3);
        assert_eq!(blob.read_at(SPILL_AT - 1, 5).unwrap(), b"\0end");
        assert_eq!(blob.sha256().unwrap(), format!("{:x}", Sha256::digest(blob.bytes().unwrap())));
        let mut first = blob.reader();
        let mut byte = [0];
        first.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"A");
        let mut second = first.clone();
        drop(blob);
        first.seek(SeekFrom::End(-1)).unwrap();
        first.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"d");
        drop(first);
        second.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"b");
        assert!(path.is_file());
        drop(second);
        assert!(!path.exists());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn file_snapshot_survives_source_mutation_and_removal() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sample");
        let mut file = File::create(&path).unwrap();
        file.seek(SeekFrom::Start(SPILL_AT)).unwrap();
        file.write_all(b"original").unwrap();
        drop(file);
        let blob = Blob::from_path(&path).unwrap();
        std::fs::write(&path, b"changed").unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(blob.read_at(SPILL_AT, 16).unwrap(), b"original");
        assert_eq!(Blob::from_path(directory.path()).unwrap_err().code, "input.invalid");
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_links_and_does_not_expose_content() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("original");
        std::fs::write(&file, b"private-marker").unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(Blob::from_path(&link).unwrap_err().code, "input.invalid");
        let blob = Blob::from_path(&file).unwrap();
        assert!(!format!("{blob:?}").contains("private-marker"));
        assert!(!blob.json().unwrap_err().message.contains("private-marker"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn abandoned_writer_releases_private_storage() {
        let mut writer = BlobWriter::new().unwrap();
        writer.seek(SeekFrom::Start(SPILL_AT)).unwrap();
        writer.write_all(b"partial").unwrap();
        let Sink::File(file, directory) = &writer.0 else { panic!("expected disk storage") };
        let path = file.get_ref().path().to_path_buf();
        assert!(path.starts_with(directory.path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(directory.path().metadata().unwrap().permissions().mode() & 0o077, 0);
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        drop(writer);
        assert!(!path.exists());
    }

    #[cfg(target_arch = "wasm32")]
    #[test]
    fn worker_ranges_keep_64_bit_offsets_and_handle_short_reads() {
        let start = 1_u64 << 32;
        let blob = Blob::from_web_reader(start + 3, move |offset, bytes| {
            bytes[0] = (offset - start) as u8;
            Ok(1)
        });
        assert_eq!(blob.read_at(start, 5).unwrap(), [0, 1, 2]);
        let broken = Blob::from_web_reader(1, |_, _| Ok(0));
        assert!(broken.bytes().is_err());
    }

    #[cfg(target_arch = "wasm32")]
    #[test]
    fn worker_factory_failure_does_not_fall_back_to_memory() {
        let previous = BlobWriter::set_web_factory(Some(|| {
            Err(StorageError::new("storage.unavailable", "Private storage is unavailable"))
        }));
        let result = BlobWriter::new();
        assert!(BlobWriter::set_web_factory(previous).is_some());
        assert_eq!(result.err().unwrap().code, "storage.unavailable");
    }
}
