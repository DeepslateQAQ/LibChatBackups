//! Validate an entire member set before staging any of its contents. Names are
//! logical identifiers only. They are never used as extraction destinations.
use crate::{Blob, BlobWriter, Members, StorageError};
use serde::de::{Deserializer, SeqAccess, Visitor};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Bound::{Included, Unbounded};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, HasZipMetadata, ZipArchive, ZipWriter};

const MAX_ENTRIES: usize = 100_000;
const MAX_MANIFEST_BYTES: u64 = 16 << 20;
const MAX_SETTINGS_BYTES: u64 = 1 << 30;
pub(crate) const MAX_ENTRY_BYTES: u64 = 8 << 30;
const MAX_TOTAL_BYTES: u64 = 16 << 30;

type Result<T, E = StorageError> = std::result::Result<T, E>;

fn unsafe_path() -> StorageError {
    StorageError::new("archive.unsafe_path", "Unsafe archive path or file type")
}

fn duplicate() -> StorageError {
    StorageError::new("archive.duplicate", "Duplicate or conflicting archive paths")
}

fn invalid() -> StorageError {
    StorageError::new("input.invalid", "Invalid or inconsistent ZIP data")
}

fn limit() -> StorageError {
    StorageError::new("archive.limit_exceeded", "Archive size or entry limit exceeded")
}

fn zip_error(error: zip::result::ZipError) -> StorageError {
    match error {
        zip::result::ZipError::Io(err) => err.into(),
        _ => invalid(),
    }
}

/// Return a relative, slash-separated name without a directory's trailing slash.
pub fn canonical_member_name(raw: &str) -> Result<String> {
    member_name(raw).map(Cow::into_owned)
}

fn member_name(raw: &str) -> Result<Cow<'_, str>> {
    if raw.contains(['\\', '\0']) {
        return Err(unsafe_path());
    }
    // Grok exports can contain a doubled separator immediately before the
    // asset ID. No other empty component has a defined interpretation.
    let name = if let Some((prefix, tail)) = raw.split_once("//") {
        let id = tail.strip_suffix("/content").ok_or_else(unsafe_path)?;
        if prefix.rsplit('/').next() != Some("prod-mc-asset-server") || id.contains('/') {
            return Err(unsafe_path());
        }
        Cow::Owned(format!("{prefix}/{tail}"))
    } else {
        Cow::Borrowed(raw.strip_suffix('/').unwrap_or(raw))
    };
    for part in name.split('/') {
        let bytes = part.as_bytes();
        if matches!(part.trim_end_matches(' '), "" | "." | "..")
            || (bytes.get(1) == Some(&b':') && bytes[0].is_ascii_alphabetic())
        {
            return Err(unsafe_path());
        }
    }
    Ok(name)
}

/// Cumulative resource accounting for one input and all of its nested archives.
#[derive(Clone, Default)]
pub struct Archive {
    entries: usize,
    bytes: u64,
    directories: Vec<String>,
}

/// Each volume gets its own namespace and a copy of the committed counters.
/// A failed read leaves both the counters and the last directory list intact.
struct Listing {
    next: Archive,
    // Case-folded name -> whether the explicit entry is a directory.
    names: BTreeMap<String, bool>,
}

impl Listing {
    fn new(previous: &Archive) -> Self {
        Self {
            next: Archive {
                entries: previous.entries,
                bytes: previous.bytes,
                directories: Vec::new(),
            },
            names: BTreeMap::new(),
        }
    }

    fn add<'a>(&mut self, raw: &'a str, directory: bool, size: u64) -> Result<Cow<'a, str>> {
        if self.next.entries >= MAX_ENTRIES {
            return Err(limit());
        }
        if (directory && size != 0) || (!directory && raw.ends_with('/')) {
            return Err(unsafe_path());
        }
        let name = member_name(raw)?;
        // The ZIP writer stores the byte count in a u16, including the slash
        // it appends to a directory. Reject unrepresentable names up front.
        if name.len() > usize::from(u16::MAX) - usize::from(directory) {
            return Err(limit());
        }
        let folded = name.to_lowercase();
        let max = match folded.rsplit('/').next() {
            Some("manifest.json") => MAX_MANIFEST_BYTES,
            Some("settings.json") => MAX_SETTINGS_BYTES,
            _ => MAX_ENTRY_BYTES,
        };
        if size > max || size > MAX_TOTAL_BYTES - self.next.bytes {
            return Err(limit());
        }
        if self.names.insert(folded, directory).is_some() {
            return Err(duplicate());
        }
        if directory {
            self.next.directories.push(name.to_string());
        }
        self.next.entries += 1;
        self.next.bytes += size;
        Ok(name)
    }

    fn finish(self) -> Result<Archive> {
        // Look up descendants in sorted order. Checking only the adjacent key
        // would miss a conflict such as `a`, `a.txt`, `a/child`.
        let mut prefix = String::new();
        for (name, directory) in &self.names {
            if !directory {
                prefix.clear();
                prefix.push_str(name);
                prefix.push('/');
                let mut after = self.names.range::<str, _>((Included(prefix.as_str()), Unbounded));
                if after.next().is_some_and(|(key, _)| key.starts_with(&prefix)) {
                    return Err(duplicate());
                }
            }
        }
        Ok(self.next)
    }
}

impl Archive {
    pub fn new() -> Self {
        Self::default()
    }

    /// Account for an already staged set before opening any nested volumes.
    pub fn from_members(files: &Members) -> Result<Self> {
        let mut listing = Listing::new(&Self::new());
        for (name, data) in files {
            listing.add(name, false, data.len())?;
        }
        listing.finish()
    }

    /// Explicit directories from the most recent successful read, including
    /// empty ones. Parent paths inferred from file names are omitted.
    pub fn directories(&self) -> &[String] {
        &self.directories
    }

    pub fn files(&mut self, files: Vec<(String, Blob)>) -> Result<Members> {
        let mut listing = Listing::new(self);
        let mut members = Members::new();
        for (raw, data) in files {
            let directory = raw.ends_with('/');
            let name = listing.add(&raw, directory, data.len())?;
            if !directory {
                let key = match name {
                    Cow::Borrowed(_) => raw,
                    Cow::Owned(key) => key,
                };
                members.insert(key, data);
            }
        }
        *self = listing.finish()?;
        Ok(members)
    }

    /// Inspect the selected path only. ZIP files inside directories remain
    /// blobs until a codec identifies them as part of a known layout.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn path(&mut self, path: &Path) -> Result<Members> {
        // Strip trailing separators so `symlink_metadata` inspects the link
        // itself even when the selected directory was written as `link/`.
        let path = path.components().as_path();
        let metadata = input_metadata(path)?;
        if metadata.is_dir() {
            return self.directory(path);
        }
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
        let mut file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(unsafe_path());
        }
        if metadata.len() >= 4 {
            let mut magic = [0; 4];
            file.read_exact(&mut magic)?;
            file.rewind()?;
            if matches!(&magic, b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x06\x06" | b"PK\x07\x08") {
                // Both readers seek explicitly to each record. No copy of the
                // compressed file is needed, even when the handles share a cursor.
                return self.read_zip(&file, &file);
            }
        }
        let name = path.file_name().and_then(|s| s.to_str()).ok_or_else(unsafe_path)?;
        let mut listing = Listing::new(self);
        let name = listing.add(name, false, metadata.len())?.into_owned();
        let next = listing.finish()?;
        let data = stage(file, metadata.len())?;
        *self = next;
        Ok(Members::from([(name, data)]))
    }

    #[cfg(target_arch = "wasm32")]
    pub fn path(&mut self, _: &Path) -> Result<Members> {
        Err(StorageError::new(
            "storage.unavailable",
            "Local paths are unavailable in the worker",
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn directory(&mut self, root: &Path) -> Result<Members> {
        let mut listing = Listing::new(self);
        let mut pending = vec![(root.to_path_buf(), String::new())];
        let mut files = Vec::new();
        while let Some((dir, prefix)) = pending.pop() {
            if !input_metadata(&dir)?.is_dir() {
                return Err(unsafe_path());
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                let metadata = input_metadata(&path)?;
                let mut name = entry.file_name().into_string().map_err(|_| unsafe_path())?;
                if !prefix.is_empty() {
                    name = format!("{prefix}/{name}");
                }
                if metadata.is_dir() {
                    listing.add(&name, true, 0)?;
                    pending.push((path, name));
                } else {
                    listing.add(&name, false, metadata.len())?;
                    files.push((name, path, metadata.len()));
                }
            }
        }
        let mut next = listing.finish()?;
        next.directories.sort_unstable();
        let mut members = Members::new();
        for (name, path, size) in files {
            let metadata = input_metadata(&path)?;
            if !metadata.is_file() || metadata.len() != size {
                return Err(changed());
            }
            let data = Blob::from_path(&path)?;
            if data.len() != size {
                return Err(changed());
            }
            members.insert(name, data);
        }
        *self = next;
        Ok(members)
    }

    pub fn unpack(&mut self, blob: &Blob) -> Result<Members> {
        self.read_zip(blob.reader(), blob.reader())
    }

    fn read_zip(&mut self, reader: impl Read + Seek, mut headers: impl Read + Seek) -> Result<Members> {
        let dir = CentralDirectory::read(&mut headers)?;
        if dir.count > (MAX_ENTRIES - self.entries) as u64 {
            return Err(limit());
        }
        let mut zip = ZipArchive::new(reader).map_err(zip_error)?;
        // zip 4 indexes central entries by name and drops exact duplicates.
        // Compare against the on-disk count before trusting its enumeration.
        if dir.count != zip.len() as u64 {
            return Err(duplicate());
        }
        if dir.start != zip.central_directory_start() {
            return Err(invalid());
        }
        let mut listing = Listing::new(self);
        let mut names = Vec::with_capacity(zip.len());
        let mut ranges = Vec::with_capacity(zip.len());
        let mut cursor = dir.start;
        let mut scratch = Vec::new();
        for index in 0..zip.len() {
            let file = zip.by_index_raw(index).map_err(zip_error)?;
            if file.central_header_start() != cursor {
                return Err(invalid());
            }
            cursor = check_headers(&mut headers, &file, &mut scratch)?;
            let end = file.data_start().checked_add(file.compressed_size()).ok_or_else(invalid)?;
            if end > dir.start || cursor > dir.end {
                return Err(invalid());
            }
            ranges.push((file.header_start(), end));
            let attributes = file.get_metadata().external_attributes;
            let directory = file.is_dir()
                || (attributes >> 16) & 0o170000 == 0o040000
                || attributes & 0x10 != 0;
            let name = listing.add(file.name(), directory, file.size())?;
            names.push((!directory).then(|| name.into_owned()));
        }
        ranges.sort_unstable();
        if cursor != dir.end || ranges.windows(2).any(|w| w[0].1 > w[1].0) {
            return Err(invalid());
        }
        let next = listing.finish()?;
        let mut members = Members::new();
        for (index, name) in names.into_iter().enumerate() {
            let file = zip.by_index(index).map_err(zip_error)?;
            let size = file.size();
            if let Some(name) = name {
                members.insert(name, stage(file, size)?);
            } else {
                copy_checked(file, &mut io::sink(), 0)?;
            }
        }
        *self = next;
        Ok(members)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn changed() -> StorageError {
    StorageError::new("input.changed", "The input changed while being read")
}

#[cfg(not(target_arch = "wasm32"))]
fn input_metadata(path: &Path) -> Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(unsafe_path());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Junctions and other reparse points may redirect traversal too.
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(unsafe_path());
        }
    }
    Ok(metadata)
}

/// All input sizes have passed the per-entry and aggregate checks. Reading
/// one byte past the declared size also forces the ZIP reader's EOF CRC check.
fn copy_checked(reader: impl Read, writer: &mut impl Write, size: u64) -> Result<()> {
    if io::copy(&mut reader.take(size + 1), writer)? != size {
        return Err(StorageError::new("input.invalid", "Member size mismatch"));
    }
    Ok(())
}

fn stage(reader: impl Read, size: u64) -> Result<Blob> {
    let mut writer = BlobWriter::new()?;
    copy_checked(reader, &mut writer, size)?;
    writer.finish()
}

// All offsets passed here refer to fixed-width fields of a complete header.
fn field<const N: usize>(header: &[u8], offset: usize) -> [u8; N] {
    header[offset..offset + N].try_into().expect("fixed-width ZIP field")
}

fn read_header<const N: usize>(reader: &mut (impl Read + Seek), offset: u64) -> Result<[u8; N]> {
    reader.seek(SeekFrom::Start(offset))?;
    let mut header = [0; N];
    reader.read_exact(&mut header)?;
    Ok(header)
}

struct CentralDirectory {
    count: u64,
    start: u64,
    end: u64,
}

impl CentralDirectory {
    /// Check the count before the ZIP library reserves its entry index. The
    /// classic footer is at most one u16-sized comment away from the end.
    fn read(reader: &mut (impl Read + Seek)) -> Result<Self> {
        const EOCD: usize = 22;
        const LOCATOR: usize = 20;
        let length = reader.seek(SeekFrom::End(0))?;
        let offset = length.saturating_sub((EOCD + LOCATOR + u16::MAX as usize) as u64);
        reader.seek(SeekFrom::Start(offset))?;
        let mut tail = vec![0; (length - offset) as usize];
        reader.read_exact(&mut tail)?;
        let (pos, footer) = tail.windows(EOCD).enumerate().rev().find(|(pos, header)| {
            header.starts_with(b"PK\x05\x06")
                && pos + EOCD + usize::from(u16::from_le_bytes(field(header, 20))) == tail.len()
        }).ok_or_else(invalid)?;
        if footer[4..8] != [0; 4] || footer[8..10] != footer[10..12] {
            return Err(invalid());
        }
        let mut count = u64::from(u16::from_le_bytes(field(footer, 10)));
        let mut size = u64::from(u32::from_le_bytes(field(footer, 12)));
        let mut start = u64::from(u32::from_le_bytes(field(footer, 16)));
        let mut end = offset + pos as u64;
        if start + size != end {
            let locator = &tail[pos.checked_sub(LOCATOR).ok_or_else(invalid)?..pos];
            if !locator.starts_with(b"PK\x06\x07") || locator[4..8] != [0; 4]
                || u32::from_le_bytes(field(locator, 16)) != 1
            {
                return Err(invalid());
            }
            let zip64_end = u64::from_le_bytes(field(locator, 8));
            let span = (end - LOCATOR as u64).checked_sub(zip64_end).ok_or_else(invalid)?;
            if span < 56 || usize::try_from(span - 12).is_err() {
                return Err(invalid());
            }
            let zip64 = read_header::<56>(reader, zip64_end)?;
            if !zip64.starts_with(b"PK\x06\x06") || u64::from_le_bytes(field(&zip64, 4)) != span - 12
                || zip64[16..24] != [0; 8] || zip64[24..32] != zip64[32..40]
            {
                return Err(invalid());
            }
            // Unsaturated classic fields must describe the same directory.
            if (count != u64::from(u16::MAX) && count != u64::from_le_bytes(field(&zip64, 32)))
                || (size != u64::from(u32::MAX) && size != u64::from_le_bytes(field(&zip64, 40)))
                || (start != u64::from(u32::MAX) && start != u64::from_le_bytes(field(&zip64, 48)))
            {
                return Err(invalid());
            }
            count = u64::from_le_bytes(field(&zip64, 32));
            size = u64::from_le_bytes(field(&zip64, 40));
            start = u64::from_le_bytes(field(&zip64, 48));
            end = zip64_end;
        }
        if start.checked_add(size) != Some(end) || count > size / 46 || (count == 0 && end != 0) {
            return Err(invalid());
        }
        Ok(Self { count, start, end })
    }
}

/// The library trusts the central directory and skips local names and flags.
/// Check both representations, including raw names overridden by Unicode extras.
fn check_headers(
    reader: &mut (impl Read + Seek),
    file: &zip::read::ZipFile<'_, impl Read>,
    scratch: &mut Vec<u8>,
) -> Result<u64> {
    let central = read_header::<46>(reader, file.central_header_start())?;
    let len = usize::from(u16::from_le_bytes(field(&central, 28)));
    let extra = u16::from_le_bytes(field(&central, 30));
    let comment = u16::from_le_bytes(field(&central, 32));
    scratch.resize(len * 2, 0);
    let (raw, local_name) = scratch.split_at_mut(len);
    reader.read_exact(raw)?;
    let local = read_header::<30>(reader, file.header_start())?;
    if central[28..30] != local[26..28] || central[10..12] != local[8..10] {
        return Err(invalid());
    }
    reader.read_exact(local_name)?;
    if local_name != raw || (file.get_metadata().is_utf8 && std::str::from_utf8(file.name_raw()).is_err()) {
        return Err(invalid());
    }
    if raw != file.name_raw() {
        member_name(&String::from_utf8_lossy(raw))?;
    }
    let flags = u16::from_le_bytes(field(&central, 8)) | u16::from_le_bytes(field(&local, 6));
    if flags & 0x2041 != 0 || file.get_metadata().aes_mode.is_some() {
        return Err(StorageError::new("archive.encrypted", "Encrypted ZIP entries are unsupported"));
    }
    // A descriptor may defer sizes and checksum until after the payload.
    // Otherwise only ZIP64 sentinels can differ from the central values.
    if flags & 8 == 0 {
        let compressed = u32::from_le_bytes(field(&local, 18));
        let uncompressed = u32::from_le_bytes(field(&local, 22));
        if local[14..18] != central[16..20]
            || (compressed != u32::MAX && u64::from(compressed) != file.compressed_size())
            || (uncompressed != u32::MAX && u64::from(uncompressed) != file.size())
        {
            return Err(invalid());
        }
    }
    // Inspect the Unix type even if a misleading creator OS would hide it.
    let attributes = file.get_metadata().external_attributes;
    let kind = (attributes >> 16) & 0o170000;
    if !matches!(kind, 0 | 0o040000 | 0o100000) || attributes & 0x400 != 0 {
        return Err(unsafe_path());
    }
    Ok(file.central_header_start() + 46 + len as u64 + u64::from(extra) + u64::from(comment))
}

/// Create a native ZIP, retaining explicit directories even when they are empty.
pub fn pack(files: &Members, directories: &[String]) -> Result<Blob> {
    let mut listing = Listing::new(&Archive::new());
    for directory in directories {
        listing.add(directory, true, 0)?;
    }
    let mut entries = Vec::with_capacity(files.len().min(MAX_ENTRIES));
    for (name, data) in files {
        entries.push((listing.add(name, false, data.len())?, data));
    }
    let checked = listing.finish()?;
    let mut zip = ZipWriter::new(BlobWriter::new()?);
    for directory in checked.directories {
        zip.add_directory(directory, SimpleFileOptions::default()).map_err(zip_error)?;
    }
    for (name, data) in entries {
        // Reserve ZIP64 fields early enough for incompressible data that grows
        // past the 32-bit boundary during compression.
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .large_file(data.len() >= 1 << 31);
        zip.start_file(name, options).map_err(zip_error)?;
        copy_checked(data.reader(), &mut zip, data.len())?;
    }
    zip.finish().map_err(zip_error)?.finish()
}

/// Visit one top-level array element or one JSONL record at a time. Callback
/// failures stop deserialization immediately and retain their original code.
pub fn json_records(
    blob: &Blob,
    lines: bool,
    mut visit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let mut reader = BufReader::new(blob.reader());
    if lines {
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            if !line.iter().all(u8::is_ascii_whitespace) {
                visit(serde_json::from_slice(&line)?)?;
            }
            line.clear();
        }
        return Ok(());
    }

    struct Records<'a, F> {
        visit: F,
        failure: &'a mut Option<StorageError>,
    }

    impl<'de, F: FnMut(Value) -> Result<()>> Visitor<'de> for Records<'_, F> {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON array")
        }

        fn visit_seq<S: SeqAccess<'de>>(mut self, mut seq: S) -> Result<(), S::Error> {
            while let Some(item) = seq.next_element()? {
                if let Err(error) = (self.visit)(item) {
                    *self.failure = Some(error);
                    return Err(serde::de::Error::custom("record rejected"));
                }
            }
            Ok(())
        }
    }

    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let mut failure = None;
    let result = deserializer.deserialize_seq(Records { visit, failure: &mut failure });
    if let Some(error) = failure {
        return Err(error);
    }
    result?;
    deserializer.end()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    fn blob(bytes: &[u8]) -> Blob {
        Blob::from(bytes.to_vec())
    }

    // Bypass `pack` so the reader tests can exercise invalid member sets.
    fn stored(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for &(name, bytes) in entries {
            writer.start_file(name, SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn names_are_relative_and_only_the_known_asset_separator_is_normalized() {
        for name in [
            "", "/", "/abs", "//host/file", "C:/file", "C:relative", "dir/d:/file",
            "..", "./a", "a/../b", "a/.. /b", "a/.", "a//b", "a//", "dir\\file", "a\0b",
            "prod-mc-asset-server///id/content", "prod-mc-asset-server//../content",
            "prod-mc-asset-server//id/other", "prefix//prod-mc-asset-server/id/content",
        ] {
            assert_eq!(canonical_member_name(name).unwrap_err().code, "archive.unsafe_path", "{name:?}");
        }
        assert_eq!(canonical_member_name("目录/Local Storage/").unwrap(), "目录/Local Storage");
        let raw = "export/prod-mc-asset-server//abc/content";
        let canonical = "export/prod-mc-asset-server/abc/content";
        let mut archive = Archive::new();
        let files = archive.files(vec![(raw.into(), blob(b"attachment"))]).unwrap();
        assert!(files.contains_key(canonical));
        let zip = stored(&[(canonical, b"first"), (raw, b"second")]);
        assert_eq!(archive.unpack(&Blob::from(zip)).unwrap_err().code, "archive.duplicate");
    }

    #[test]
    fn collisions_are_order_independent_and_include_directories() {
        for names in [
            &["a", "a"][..], &["Ä", "ä"], &["A/", "a/"], &["A", "a/"],
            &["a", "a.txt", "A/child"], &["A/b/c/", "a"],
        ] {
            let entries = names.iter().map(|&name| (name.to_owned(), blob(b""))).collect();
            assert_eq!(Archive::new().files(entries).unwrap_err().code, "archive.duplicate");
        }
        let files = Members::from([("A".into(), blob(b"data"))]);
        assert!(pack(&files, &["a/child".into()]).is_err());
        assert!(pack(&files, &["../private".into()]).is_err());
        assert!(pack(&files, &["dir/".into(), "dir".into()]).is_err());
        assert!(Archive::new().files(vec![("dir/".into(), blob(b"not empty"))]).is_err());
        let directory = "a".repeat(usize::from(u16::MAX));
        assert!(pack(&files, &[directory]).is_err());
        let long = Members::from([("a".repeat(1 << 16), blob(b""))]);
        assert!(pack(&long, &[]).is_err());
    }

    #[test]
    fn round_trip_retains_empty_directories_without_inventing_implicit_parents() -> Result<()> {
        let mut source = Archive::new();
        let files = source.files(vec![
            ("IndexedDB/".into(), blob(b"")),
            ("Local Storage/".into(), blob(b"")),
            ("Data/Files/图".into(), blob(b"\x00\xff")),
            ("empty".into(), blob(b"")),
        ])?;
        let packed = pack(&files, source.directories())?;
        let mut archive = Archive::new();
        let read = archive.unpack(&packed)?;
        assert_eq!(read.len(), 2);
        assert_eq!(read["Data/Files/图"].bytes()?, b"\x00\xff");
        assert!(read["empty"].is_empty());
        assert_eq!(archive.directories(), ["IndexedDB", "Local Storage"]);
        assert!(archive.unpack(&blob(b"not ZIP")).is_err());
        assert_eq!(archive.directories(), source.directories());
        assert!(archive.unpack(&pack(&Members::new(), &[])?)?.is_empty());
        assert!(archive.directories().is_empty());
        Ok(())
    }

    #[test]
    fn duplicate_central_names_are_not_lost_to_the_zip_index() {
        for zip64 in [false, true] {
            let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
            if zip64 {
                writer.set_zip64_comment(Some("extension"));
            }
            for name in ["first", "other"] {
                writer.start_file(name, SimpleFileOptions::default()).unwrap();
                writer.write_all(name.as_bytes()).unwrap();
            }
            let mut bytes = writer.finish().unwrap().into_inner();
            let footer = bytes.len() - 22;
            if zip64 {
                // Force the reader to use the real 64-bit record count.
                bytes[footer + 8..footer + 12].fill(0xff);
            }
            assert_eq!(Archive::new().unpack(&blob(&bytes)).unwrap().len(), 2);
            let mut indexed = ZipArchive::new(Cursor::new(&bytes)).unwrap();
            let other = indexed.by_index_raw(1).unwrap();
            let local = other.header_start() as usize + 30;
            let central = other.central_header_start() as usize + 46;
            drop(other);
            drop(indexed);
            for start in [local, central] {
                bytes[start..start + 5].copy_from_slice(b"first");
            }
            assert_eq!(ZipArchive::new(Cursor::new(&bytes)).unwrap().len(), 1);
            let error = Archive::new().unpack(&Blob::from(bytes)).unwrap_err();
            assert_eq!(error.code, "archive.duplicate");
        }
    }

    #[test]
    fn streamed_zip_with_descriptors_and_a_comment_is_accepted() -> Result<()> {
        let mut writer = ZipWriter::new_stream(Vec::new());
        writer.set_comment("comment PK\x05\x06");
        writer.start_file("entry", SimpleFileOptions::default()).unwrap();
        writer.write_all(b"payload")?;
        let bytes = writer.finish().unwrap().into_inner();
        let read = Archive::new().unpack(&Blob::from(bytes))?;
        assert_eq!(read["entry"].bytes()?, b"payload");
        Ok(())
    }

    #[test]
    fn unsafe_and_inconsistent_zip_entries_are_rejected_without_echoing_names() {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.add_symlink("link", "../private", SimpleFileOptions::default()).unwrap();
        let link = writer.finish().unwrap().into_inner();
        let mut archive = Archive::new();
        assert!(archive.unpack(&Blob::from(link)).is_err());
        for name in ["../private", "foo/../private", "a\\private", "C:/private", "a\0private", "private/"] {
            let error = archive.unpack(&Blob::from(stored(&[(name, b"x")]))).unwrap_err();
            assert!(!error.message.contains("private"));
        }
        let bytes = stored(&[("safe", b"payload")]);
        let central = ZipArchive::new(Cursor::new(&bytes)).unwrap().central_directory_start() as usize;
        for offset in [6, 14, 22, central + 8, central + 16, central + 24, 34] {
            // Local/central encryption flags, CRC, declared size, stored content.
            let mut damaged = bytes.clone();
            damaged[offset] ^= 1;
            assert!(archive.unpack(&Blob::from(damaged)).is_err(), "offset {offset}");
        }
        // Size lies in *both* headers must fail when the data is read.
        for declared in [6, 8] {
            let mut damaged = bytes.clone();
            damaged[22] = declared;
            damaged[central + 24] = declared;
            assert!(archive.unpack(&Blob::from(damaged)).is_err());
        }
        let mut local_mismatch = bytes;
        local_mismatch[30..34].copy_from_slice(b"../x");
        assert!(archive.unpack(&Blob::from(local_mismatch)).is_err());
        assert_eq!(archive.entries, 0);
    }

    #[test]
    fn budgets_apply_across_volumes_and_failed_reads_commit_nothing() -> Result<()> {
        for (name, maximum) in [
            ("manifest.json", MAX_MANIFEST_BYTES),
            ("export/settings.json", MAX_SETTINGS_BYTES),
            ("asset", MAX_ENTRY_BYTES),
        ] {
            let mut listing = Listing::new(&Archive::new());
            assert_eq!(listing.add(name, false, maximum + 1).unwrap_err().code, "archive.limit_exceeded");
            listing.add(name, false, maximum)?;
        }
        let inner = Blob::from(stored(&[("item", b"123")]));
        let staged = Members::from([("inner.zip".into(), inner.clone())]);
        let mut budget = Archive::from_members(&staged)?;
        assert_eq!((budget.entries, budget.bytes), (1, inner.len()));
        budget.bytes = MAX_TOTAL_BYTES - 2;
        assert_eq!(budget.unpack(&inner).unwrap_err().code, "archive.limit_exceeded");
        assert_eq!(budget.bytes, MAX_TOTAL_BYTES - 2);
        budget.bytes -= 1;
        budget.entries = MAX_ENTRIES - 1;
        budget.unpack(&inner)?;
        assert_eq!((budget.entries, budget.bytes), (MAX_ENTRIES, MAX_TOTAL_BYTES));
        assert!(budget.files(vec![("empty/".into(), blob(b""))]).is_err());
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn paths_snapshot_plain_files_and_only_unpack_a_selected_zip() -> Result<()> {
        let root = tempfile::tempdir()?;
        let plain = root.path().join("data.json");
        let zipped = root.path().join("nested/backup.bin");
        fs::create_dir_all(root.path().join("nested/empty"))?;
        fs::write(&plain, b"null")?;
        fs::write(&zipped, stored(&[("a", b"1"), ("b", b"2")]))?;
        let mut archive = Archive::new();
        let directory = archive.path(root.path())?;
        assert_eq!(archive.directories(), ["nested", "nested/empty"]);
        assert_eq!(directory["nested/backup.bin"].bytes()?, fs::read(&zipped)?);
        assert_eq!(archive.path(&plain)?["data.json"].bytes()?, b"null");
        fs::write(&plain, b"changed")?;
        assert_eq!(directory["data.json"].bytes()?, b"null");
        let unzipped = archive.path(&zipped)?;
        assert_eq!(unzipped["a"].bytes()?, b"1");
        assert_eq!(unzipped["b"].bytes()?, b"2");
        fs::write(&zipped, b"PK\x03\x04broken")?;
        assert!(archive.path(&zipped).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_inputs_never_follow_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("selected");
        fs::create_dir(&dir)?;
        let link = dir.join("loop");
        std::os::unix::fs::symlink(root.path(), &link)?;
        assert!(Archive::new().path(&link).is_err());
        assert!(Archive::new().path(&dir).is_err());
        Ok(())
    }

    #[test]
    fn record_streams_preserve_order_and_require_one_document_or_value_per_line() -> Result<()> {
        for (lines, text) in [
            (false, "[null, {\"items\": [1,2]}, \"文字\"] \n"),
            (true, "\nnull\r\n \t\n{\"items\":[1,2]}\n\"文字\""),
        ] {
            let mut values = Vec::new();
            json_records(&blob(text.as_bytes()), lines, |value| {
                values.push(value);
                Ok(())
            })?;
            assert_eq!(values, [Value::Null, json!({"items":[1,2]}), json!("文字")]);
        }
        for (lines, text) in [(false, "[]"), (true, "\n\t\n")] {
            json_records(&blob(text.as_bytes()), lines, |_| panic!("unexpected record"))?;
        }
        for (lines, text) in [
            (false, "{}"), (false, "[1,]"), (false, "[1"), (false, "[] []"),
            (true, "{} {}\n"), (true, "{\n}\n"), (true, "1\nnot-json"),
        ] {
            assert!(json_records(&blob(text.as_bytes()), lines, |_| Ok(())).is_err());
        }
        Ok(())
    }

    #[test]
    fn record_callback_can_stop_before_a_malformed_tail() {
        for (lines, text) in [(false, "[1, broken"), (true, "1\nbroken")] {
            let error = json_records(&blob(text.as_bytes()), lines, |value| {
                assert_eq!(value, 1);
                Err(StorageError::new("test.stop", "Stop"))
            }).unwrap_err();
            assert_eq!(error.code, "test.stop");
        }
    }
}
