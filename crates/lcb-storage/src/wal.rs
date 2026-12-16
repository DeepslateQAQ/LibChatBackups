//! Portable recovery of an SQLite main file and its write-ahead log.
//!
//! See <https://www.sqlite.org/fileformat2.html#walformat>. The inputs are
//! immutable, so two sequential passes over the WAL suffice. Only the last
//! commit boundary and a single frame need to be kept in memory.

use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::{Blob, BlobWriter, StorageError};

const WAL_HEADER: usize = 32;
const FRAME_HEADER: usize = 24;
const WAL_VERSION: u32 = 3_007_000;
const LOCK_BYTE: u64 = 0x4000_0000;

fn invalid_wal() -> StorageError {
    StorageError::new("database.wal", "Invalid SQLite write-ahead log")
}

fn page_size(header: &[u8]) -> Result<usize, StorageError> {
    if header.len() >= 20
        && header.starts_with(b"SQLite format 3\0")
        && matches!(header[18], 1 | 2)
        && matches!(header[19], 1 | 2)
    {
        match u16::from_be_bytes([header[16], header[17]]) {
            1 => return Ok(65_536),
            size if size >= 512 && size.is_power_of_two() => return Ok(size.into()),
            _ => {}
        }
    }
    Err(StorageError::new("database.invalid", "Invalid SQLite database header"))
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[derive(Default)]
struct Checksum {
    s0: u32,
    s1: u32,
    big_endian: bool,
}

impl Checksum {
    fn update(&mut self, bytes: &[u8]) {
        let decode = if self.big_endian { u32::from_be_bytes } else { u32::from_le_bytes };
        for &[a, b, c, d, e, f, g, h] in bytes.as_chunks::<8>().0 {
            self.s0 = self.s0.wrapping_add(decode([a, b, c, d])).wrapping_add(self.s1);
            self.s1 = self.s1.wrapping_add(decode([e, f, g, h])).wrapping_add(self.s0);
        }
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        // SQLite always stores the result big-endian, independent of the magic.
        self.s0 == word(bytes, 0) && self.s1 == word(bytes, 4)
    }
}

struct Commit {
    frames: u64,
    pages: u32,
}

fn last_commit(wal: &Blob, frame: &mut [u8]) -> Result<Option<Commit>, StorageError> {
    if wal.len() < WAL_HEADER as u64 {
        return Err(invalid_wal());
    }
    let mut reader = wal.reader();
    let mut header = [0; WAL_HEADER];
    reader.read_exact(&mut header)?;
    let big_endian = match word(&header, 0) {
        0x377f_0682 => false,
        0x377f_0683 => true,
        _ => return Err(invalid_wal()),
    };
    let size = frame.len() - FRAME_HEADER;
    let mut checksum = Checksum { big_endian, ..Default::default() };
    checksum.update(&header[..24]);
    if word(&header, 4) != WAL_VERSION
        || word(&header, 8) as usize != size
        || !checksum.matches(&header[24..])
    {
        return Err(invalid_wal());
    }

    let mut last = None;
    let frames = (wal.len() - WAL_HEADER as u64) / frame.len() as u64;
    for index in 1..=frames {
        reader.read_exact(frame)?;
        // Like SQLite, stop at the first stale or torn frame. A WAL reset can
        // leave an arbitrary number of older frames after the current log.
        let page = word(frame, 0);
        if frame[8..16] != header[16..24] || page == 0 {
            break;
        }
        checksum.update(&frame[..8]);
        checksum.update(&frame[FRAME_HEADER..]);
        if !checksum.matches(&frame[16..24]) {
            break;
        }
        if page == u32::MAX || u64::from(page - 1) * size as u64 == LOCK_BYTE {
            return Err(invalid_wal());
        }
        let pages = word(frame, 4);
        if pages != 0 {
            last = Some(Commit { frames: index, pages });
        }
    }
    Ok(last)
}

/// Materialize only committed pages into a fresh, empty seekable destination.
/// Native connections use their own staging file directly to avoid a second
/// temporary copy of large databases.
pub(crate) fn stage_database(
    main: &Blob,
    wal: Option<&Blob>,
    output: &mut (impl Write + Seek),
) -> Result<(), StorageError> {
    if main.len() > crate::archive::MAX_ENTRY_BYTES
        || wal.is_some_and(|log| log.len() > crate::archive::MAX_ENTRY_BYTES)
    {
        return Err(StorageError::new("database.limit", "SQLite input exceeds the file limit"));
    }
    let mut input = main.reader();
    let mut header = [0; 20];
    input.read_exact(&mut header)?;
    let size = page_size(&header)?;
    input.rewind()?;
    if !main.len().is_multiple_of(size as u64) {
        return Err(StorageError::new("database.invalid", "Truncated SQLite database"));
    }
    let Some(wal) = wal.filter(|log| !log.is_empty()) else {
        io::copy(&mut input, output)?;
        return Ok(());
    };
    let mut frame = vec![0; FRAME_HEADER + size];
    let Some(commit) = last_commit(wal, &mut frame)? else {
        io::copy(&mut input, output)?;
        return Ok(());
    };

    let length = u64::from(commit.pages) * size as u64;
    // Growth requires frames for the added pages, except for SQLite's one
    // reserved lock-byte page. Never seek to an unbounded declared page.
    let reserved = u64::from(main.len() <= LOCK_BYTE && length > LOCK_BYTE);
    if length > crate::archive::MAX_ENTRY_BYTES
        || length > main.len() + (commit.frames + reserved) * size as u64
    {
        return Err(invalid_wal());
    }
    io::copy(&mut input.take(length), output)?;
    let mut reader = wal.reader();
    reader.seek(SeekFrom::Start(WAL_HEADER as u64))?;
    for _ in 0..commit.frames {
        reader.read_exact(&mut frame)?;
        let page = word(&frame, 0);
        // A later transaction may have truncated the file. Repeated writes
        // to a surviving page naturally leave the last committed version.
        if page > commit.pages {
            continue;
        }
        if page == 1 && page_size(&frame[FRAME_HEADER..])? != size {
            return Err(invalid_wal());
        }
        let offset = u64::from(page - 1) * size as u64;
        output.seek(SeekFrom::Start(offset))?;
        output.write_all(&frame[FRAME_HEADER..])?;
    }
    if output.seek(SeekFrom::End(0))? != length {
        return Err(invalid_wal());
    }
    Ok(())
}

/// Return a standalone SQLite image at the last valid commit. A zero-length
/// WAL is normal immediately after a truncating checkpoint.
pub fn recover_wal(main: &Blob, wal: &Blob) -> Result<Blob, StorageError> {
    let mut output = BlobWriter::new()?;
    stage_database(main, Some(wal), &mut output)?;
    output.finish()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::{Archive, Database};
    use rusqlite::Connection;
    use serde_json::json;
    use std::{fs, path::Path};

    #[test]
    fn room35_matches_sqlite_recovery_including_uncommitted_tail() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/room35-wal.zip");
        let files = Archive::new().unpack(&Blob::from(fs::read(path).unwrap())).unwrap();
        let main = &files["rikka_hub.db"];
        let wal = &files["rikka_hub.db-wal"];
        let query = "SELECT title, messages FROM ConversationEntity c JOIN message_node m \
                     ON c.id=m.conversation_id";
        assert!(Database::open(main, None).unwrap().query(query, &[]).unwrap().is_empty());

        // Let native SQLite recover another copy using its own WAL reader.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("room.db"), main.bytes().unwrap()).unwrap();
        fs::write(dir.path().join("room.db-wal"), wal.bytes().unwrap()).unwrap();
        let sqlite = Connection::open(dir.path().join("room.db")).unwrap();
        let (title, messages): (String, String) = sqlite
            .query_one(query, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!(title, "Wal topic");
        assert!(messages.contains("WAL committed"));
        let expected = vec![json!({"title":title, "messages":messages})];
        let recovered = recover_wal(main, wal).unwrap();
        for db in [Database::open(main, Some(wal)), Database::open(&recovered, None)] {
            let db = db.unwrap();
            assert_eq!(db.query(query, &[]).unwrap(), expected);
            db.verify().unwrap();
        }
    }

    fn main_image(size: usize, pages: usize) -> Blob {
        let mut image = vec![0; size * pages];
        image[..16].copy_from_slice(b"SQLite format 3\0");
        let field = if size == 65536 { 1 } else { size as u16 };
        image[16..18].copy_from_slice(&field.to_be_bytes());
        image[18..20].fill(2);
        Blob::from(image)
    }

    // Build synthetic big-endian frames. The native Room fixture covers the
    // little-endian algorithm and real SQLite database pages.
    fn log(size: u32, frames: &[(u32, u32, u8)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut sum = Checksum { big_endian: true, ..Default::default() };
        for field in [0x377f_0683, WAL_VERSION, size, 0, 19, 42] {
            bytes.extend_from_slice(&field.to_be_bytes());
        }
        sum.update(&bytes);
        bytes.extend_from_slice(&sum.s0.to_be_bytes());
        bytes.extend_from_slice(&sum.s1.to_be_bytes());
        for &(page, pages, byte) in frames {
            let start = bytes.len();
            for field in [page, pages, 19, 42] {
                bytes.extend_from_slice(&field.to_be_bytes());
            }
            let data = vec![byte; size as usize];
            sum.update(&bytes[start..start + 8]);
            sum.update(&data);
            bytes.extend_from_slice(&sum.s0.to_be_bytes());
            bytes.extend_from_slice(&sum.s1.to_be_bytes());
            bytes.extend_from_slice(&data);
        }
        bytes
    }

    #[test]
    fn latest_committed_pages_replace_earlier_versions_and_resize() {
        for size in [512, 65536] {
            let wal = Blob::from(log(size, &[(3, 3, 1), (2, 0, 2), (2, 2, 3), (2, 0, 4)]));
            let main = main_image(size as usize, 3);
            let recovered = recover_wal(&main, &wal).unwrap();
            assert_eq!(recovered.len(), u64::from(size) * 2);
            assert_eq!(recovered.read_at(size.into(), 1).unwrap(), [3]);
            assert_eq!(main.read_at(size.into(), 1).unwrap(), [0]);
            let grow = Blob::from(log(size, &[(3, 3, 9)]));
            let bigger = recover_wal(&recovered, &grow).unwrap();
            assert_eq!(bigger.len(), u64::from(size) * 3);
            assert_eq!(bigger.read_at(recovered.len(), 1).unwrap(), [9]);
        }
    }

    #[test]
    fn invalid_or_stale_frames_end_the_valid_prefix() {
        let main = main_image(512, 2);
        let valid = log(512, &[(2, 2, 1), (2, 2, 2), (2, 2, 3)]);
        let second = WAL_HEADER + FRAME_HEADER + 512;
        for offset in [8, 12, 16, 20, FRAME_HEADER] {
            let mut stale = valid.clone();
            stale[second + offset] ^= 1;
            let image = recover_wal(&main, &Blob::from(stale)).unwrap();
            assert_eq!(image.read_at(512, 1).unwrap(), [1]);
        }
        let tail = Blob::from(valid[..second + 3].to_vec());
        assert_eq!(recover_wal(&main, &tail).unwrap().read_at(512, 1).unwrap(), [1]);
    }

    #[test]
    fn malformed_headers_and_impossible_sizes_are_rejected() {
        let main = main_image(512, 1);
        let header = log(512, &[]);
        for index in [0, 4, 8, 16, 24, 28] {
            let mut bad = header.clone();
            bad[index] ^= 1;
            assert!(recover_wal(&main, &Blob::from(bad)).is_err());
        }
        assert!(recover_wal(&main, &Blob::from(log(1024, &[]))).is_err());
        assert!(recover_wal(&main, &Blob::from(vec![0; 31])).is_err());
        assert!(recover_wal(&main, &Blob::from(log(512, &[(2, u32::MAX, 0)]))).is_err());
        assert!(recover_wal(&main, &Blob::from(log(512, &[(u32::MAX, 1, 0)]))).is_err());
        assert!(recover_wal(&main, &Blob::from(log(512, &[(3, 3, 0)]))).is_err());
        for bytes in [Vec::new(), header, log(512, &[(2, 0, 1)])] {
            let image = recover_wal(&main, &Blob::from(bytes)).unwrap();
            assert_eq!(image.bytes().unwrap(), main.bytes().unwrap());
        }
    }
}
