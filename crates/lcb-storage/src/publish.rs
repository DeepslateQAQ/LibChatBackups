//! Publish a sealed, already format-checked result without writing through a
//! user-supplied destination. Only the last atomic operation changes its name.
use crate::{Blob, StorageError};
use std::path::{Path, PathBuf};

#[cfg(target_arch = "wasm32")]
pub fn publish(_: &Blob, _: &Path, _: bool, _: &[PathBuf]) -> Result<PathBuf, StorageError> {
    Err(StorageError::new(
        "storage.unavailable",
        "Local paths are unavailable in the worker",
    ))
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::publish;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use same_file::Handle;
    use sha2::{Digest, Sha256};
    use std::fs::{self, File};
    use std::io::{self, ErrorKind, Read, Seek, Write};

    fn protected_output() -> StorageError {
        StorageError::new("output.protected", "Cannot replace an input, member or alias")
    }

    fn invalid_output() -> StorageError {
        StorageError::new("output.invalid", "A regular output file in an existing directory is required")
    }

    fn changed() -> StorageError {
        StorageError::new("output.changed", "The destination changed during publication")
    }

    fn is_link(meta: &fs::Metadata) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            // Also reject junctions and other reparse points.
            if meta.file_attributes() & 0x400 != 0 {
                return true;
            }
        }
        meta.is_symlink()
    }

    // Compare with a pinned handle. On Unix stat is sufficient and, unlike
    // opening every directory member, cannot block on a substituted FIFO.
    fn aliases(handle: &Handle, path: &Path) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = path.symlink_metadata()?;
            Ok(meta.dev() == handle.dev() && meta.ino() == handle.ino())
        }
        #[cfg(not(unix))]
        {
            Ok(*handle == Handle::from_path(path)?)
        }
    }

    fn check_members(root: &Path, output: &Handle) -> Result<(), StorageError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Canonical paths already ruled out a direct descendant.
            if output.as_file().metadata()?.nlink() == 1 {
                return Ok(());
            }
        }
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            if !dir.symlink_metadata()?.is_dir() {
                return Err(changed());
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() {
                    return Err(changed());
                }
                #[cfg(windows)]
                if is_link(&entry.metadata()?) {
                    return Err(changed());
                }
                if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_file() && aliases(output, &entry.path())? {
                    return Err(protected_output());
                }
            }
        }
        Ok(())
    }

    fn check_inputs(
        parent: &Path,
        destination: &Path,
        existing: Option<&Handle>,
        protected: &[PathBuf],
    ) -> Result<(), StorageError> {
        for input in protected {
            // A plan can outlive the original. Still reserve its path, even
            // if the last component has since been removed.
            let root = match input.canonicalize() {
                Ok(root) => root,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let path = std::path::absolute(input)?;
                    if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
                        if let Ok(dir) = dir.canonicalize() {
                            let normalized = dir.join(name);
                            if destination.starts_with(normalized) {
                                return Err(protected_output());
                            }
                        }
                    }
                    if destination.starts_with(path) {
                        return Err(protected_output());
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if destination.starts_with(&root) {
                return Err(protected_output());
            }
            if root.metadata()?.is_dir() {
                // Canonicalization alone need not normalize case on all volumes.
                let directory = Handle::from_path(&root)?;
                for ancestor in parent.ancestors() {
                    if aliases(&directory, ancestor)? {
                        return Err(protected_output());
                    }
                }
                if let Some(output) = existing {
                    check_members(&root, output)?;
                }
            } else if let Some(output) = existing {
                if aliases(output, &root)? {
                    return Err(protected_output());
                }
            }
        }
        Ok(())
    }

    fn existing_file(path: &Path, force: bool) -> Result<Option<Handle>, StorageError> {
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if is_link(&meta) {
            return Err(protected_output());
        }
        if !meta.is_file() {
            return Err(invalid_output());
        }
        if !force {
            return Err(io::Error::from(ErrorKind::AlreadyExists).into());
        }
        Ok(Some(Handle::from_file(crate::blob::open_regular(path)?)?))
    }

    fn revision(file: &Handle) -> io::Result<(u64, std::time::SystemTime)> {
        let meta = file.as_file().metadata()?;
        Ok((meta.len(), meta.modified()?))
    }

    // Hash the stream while copying and compare with a readback of the
    // same-directory file. This also works for encrypted output envelopes.
    fn stage(mut reader: impl Read, length: u64, file: &mut File) -> Result<(), StorageError> {
        let mut expected = Sha256::new();
        let mut buffer = [0; 32 * 1024];
        loop {
            let n = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            file.write_all(&buffer[..n])?;
            expected.update(&buffer[..n]);
        }
        file.sync_all()?;
        file.rewind()?;
        let mut actual = Sha256::new();
        if io::copy(file, &mut actual)? != length || expected.finalize() != actual.finalize() {
            return Err(StorageError::new("output.invalid", "Output verification failed"));
        }
        Ok(())
    }

    fn commit_error(err: io::Error) -> StorageError {
        match err.kind() {
            ErrorKind::AlreadyExists => err.into(),
            ErrorKind::Unsupported | ErrorKind::CrossesDevices => StorageError::new(
                "output.publish_failed",
                "The destination does not support atomic publication",
            ),
            _ => StorageError::new("output.publish_failed", "Unable to publish atomically in the output directory"),
        }
    }

    /// Atomically install a verified snapshot and return the absolute output
    /// path. `force` permits replacing an ordinary file, never a protected
    /// input, a directory member, or a link to one of them.
    pub fn publish(
        blob: &Blob,
        path: &Path,
        force: bool,
        protected: &[PathBuf],
    ) -> Result<PathBuf, StorageError> {
        publish_stream(blob.reader(), blob.len(), path, force, protected)
    }

    fn publish_stream(
        reader: impl Read,
        length: u64,
        path: &Path,
        force: bool,
        protected: &[PathBuf],
    ) -> Result<PathBuf, StorageError> {
        let name = path.file_name().ok_or_else(invalid_output)?;
        // Don't reinterpret a directory request such as `name/` as `name`.
        if !path.as_os_str().as_encoded_bytes().ends_with(name.as_encoded_bytes()) {
            return Err(invalid_output());
        }
        #[cfg(windows)]
        if name.as_encoded_bytes().contains(&b':') || name.as_encoded_bytes().ends_with(b".")
            || name.as_encoded_bytes().ends_with(b" ")
        {
            return Err(invalid_output());
        }
        let output = std::path::absolute(path)?;
        let parent = output.parent().ok_or_else(invalid_output)?;
        let dir = parent.canonicalize().map_err(|_| invalid_output())?;
        if !dir.metadata()?.is_dir() {
            return Err(invalid_output());
        }
        let directory = Handle::from_path(&dir)?;
        let destination = dir.join(name);
        let original = existing_file(&destination, force)?;
        let previous = original.as_ref().map(revision).transpose()?;
        check_inputs(&dir, &destination, original.as_ref(), protected)?;

        let mut staged = tempfile::Builder::new()
            .prefix(".lcb-")
            .suffix(".tmp")
            .tempfile_in(&dir)?;
        stage(reader, length, staged.as_file_mut())?;
        check_inputs(&dir, &destination, original.as_ref(), protected)?;
        if !aliases(&directory, &parent.canonicalize()?)?
            || !aliases(&Handle::from_file(staged.as_file().try_clone()?)?, staged.path())?
        {
            return Err(changed());
        }
        if let Some(original) = original {
            // Force applies to the file observed before staging, not a
            // substitution or an in-place edit made during the copy.
            if existing_file(&destination, true)?.as_ref() != Some(&original)
                || Some(revision(&original)?) != previous
            {
                return Err(changed());
            }
            staged.persist(&destination)
        } else {
            // Never check-then-rename, even with force when no file existed.
            staged.persist_noclobber(&destination)
        }
        .map_err(|e| commit_error(e.error))?;
        Ok(output)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::slice::from_ref;

        fn data() -> Blob {
            Blob::from(b"published".to_vec())
        }

        fn assert_clean(dir: &Path) {
            assert!(!fs::read_dir(dir).unwrap().any(|entry| {
                entry.unwrap().file_name().as_encoded_bytes().starts_with(b".lcb-")
            }));
        }

        #[test]
        fn publish_creates_or_replaces_but_never_writes_through_an_existing_file() {
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("result.zip");
            let first = Blob::from(b"first".to_vec());
            assert_eq!(publish(&first, &output, false, &[]).unwrap(), output);
            assert_eq!(publish(&data(), &output, false, &[]).unwrap_err().code, "output.exists");
            assert_eq!(fs::read(&output).unwrap(), b"first");
            let old = dir.path().join("prior");
            fs::hard_link(&output, &old).unwrap();
            publish(&data(), &output, true, &[]).unwrap();
            assert_eq!(fs::read(&output).unwrap(), b"published");
            assert_eq!(fs::read(&old).unwrap(), b"first");
            assert_clean(dir.path());
        }

        #[test]
        fn force_protects_both_inputs_and_their_hard_links() {
            let dir = tempfile::tempdir().unwrap();
            let inputs = [dir.path().join("source"), dir.path().join("base")];
            for input in &inputs {
                fs::write(input, b"original").unwrap();
            }
            for input in &inputs {
                let alias = input.with_extension("link");
                fs::hard_link(input, &alias).unwrap();
                for path in [input, &alias] {
                    let err = publish(&data(), path, true, &inputs).unwrap_err();
                    assert_eq!(err.code, "output.protected");
                    assert_eq!(fs::read(path).unwrap(), b"original");
                }
                assert!(same_file::is_same_file(input, &alias).unwrap());
            }
            assert_clean(dir.path());
        }

        #[test]
        fn protects_new_and_existing_descendants_and_external_member_aliases() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("export");
            let nested = root.join("assets");
            fs::create_dir_all(&nested).unwrap();
            let member = nested.join("photo");
            let alias = dir.path().join("other");
            fs::write(&member, b"keep").unwrap();
            fs::hard_link(&member, &alias).unwrap();
            let new = nested.join("new");
            for path in [&new, &member, &alias] {
                let err = publish(&data(), path, true, from_ref(&root)).unwrap_err();
                assert_eq!(err.code, "output.protected");
            }
            assert!(!new.exists());
            assert!(same_file::is_same_file(&member, &alias).unwrap());
            assert_eq!(fs::read(member).unwrap(), b"keep");
            publish(&data(), &dir.path().join("export.zip"), false, from_ref(&root)).unwrap();
            assert_clean(&nested);
            assert_clean(dir.path());
        }

        #[cfg(unix)]
        #[test]
        fn rejects_symlink_outputs_and_resolves_parent_aliases() {
            use std::os::unix::fs::symlink;
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("input");
            fs::create_dir(&root).unwrap();
            let member = root.join("original");
            fs::write(&member, b"keep").unwrap();
            let link = dir.path().join("alias");
            let parent_link = dir.path().join("parent");
            symlink(&member, &link).unwrap();
            symlink(&root, &parent_link).unwrap();
            assert!(publish(&data(), &link, true, from_ref(&member)).is_err());
            assert!(link.is_symlink());
            assert_eq!(fs::read(&member).unwrap(), b"keep");
            assert!(publish(&data(), &parent_link.join("new"), false, from_ref(&root)).is_err());
            assert!(!root.join("new").exists());
            fs::remove_file(&member).unwrap();
            assert!(publish(&data(), &link, true, &[]).is_err());
            assert!(link.is_symlink());
            assert_clean(dir.path());
        }

        #[test]
        fn rejects_invalid_destinations_and_reserves_removed_input_names() {
            let dir = tempfile::tempdir().unwrap();
            let removed = dir.path().join("source");
            fs::write(&removed, b"initial").unwrap();
            let blob = Blob::from_path(&removed).unwrap();
            fs::remove_file(&removed).unwrap();
            let protected = from_ref(&removed);
            assert!(publish(&blob, &removed, true, protected).is_err());
            assert!(publish(&blob, dir.path(), true, protected).is_err());
            let missing = dir.path().join("missing/private-marker");
            let err = publish(&blob, &missing, false, protected).unwrap_err();
            assert!(!err.message.contains("private-marker"));
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
            let output = dir.path().join("new");
            publish(&blob, &output, false, protected).unwrap();
            assert_eq!(fs::read(output).unwrap(), b"initial");
        }

        // Run the action after the first chunk has reached the staging file.
        // This exercises the real commit path without timing assumptions.
        fn after_chunk(f: impl FnOnce() -> io::Result<()>) -> impl Read {
            struct AtEnd<F>(Option<F>);
            impl<F: FnOnce() -> io::Result<()>> Read for AtEnd<F> {
                fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                    if let Some(f) = self.0.take() {
                        f()?;
                    }
                    Ok(0)
                }
            }
            b"new".as_slice().chain(AtEnd(Some(f)))
        }

        #[test]
        fn failure_or_truncation_preserves_the_previous_target_and_cleans_up() {
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("output");
            fs::write(&output, b"original").unwrap();
            let broken = after_chunk(|| Err(io::Error::other("private-marker")));
            let err = publish_stream(broken, 3, &output, true, &[]).unwrap_err();
            assert!(!err.message.contains("private-marker"));
            assert_eq!(fs::read(&output).unwrap(), b"original");
            let short = publish_stream(b"new".as_slice(), 4, &output, true, &[]).unwrap_err();
            assert_eq!(short.code, "output.invalid");
            assert_eq!(fs::read(&output).unwrap(), b"original");
            assert_clean(dir.path());
        }

        #[test]
        fn racing_creation_is_not_overwritten() {
            let dir = tempfile::tempdir().unwrap();
            for force in [false, true] {
                let output = dir.path().join(if force { "forced" } else { "normal" });
                let racing = after_chunk(|| fs::write(&output, b"racer"));
                let err = publish_stream(racing, 3, &output, force, &[]).unwrap_err();
                assert_eq!(err.code, "output.exists");
                assert_eq!(fs::read(output).unwrap(), b"racer");
                assert_clean(dir.path());
            }
        }

        #[test]
        fn force_does_not_replace_a_racing_substitution() {
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("output");
            let old = dir.path().join("old");
            fs::write(&output, b"original").unwrap();
            let racing = after_chunk(|| {
                fs::rename(&output, &old)?;
                fs::write(&output, b"racer")
            });
            let err = publish_stream(racing, 3, &output, true, &[]).unwrap_err();
            assert_eq!(err.code, "output.changed");
            assert_eq!(fs::read(output).unwrap(), b"racer");
            assert_eq!(fs::read(old).unwrap(), b"original");
            assert_clean(dir.path());
        }

        #[test]
        fn force_preserves_an_output_edited_in_place_while_staging() {
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("output");
            fs::write(&output, b"first").unwrap();
            let racing = after_chunk(|| fs::write(&output, b"different length"));
            let err = publish_stream(racing, 3, &output, true, &[]).unwrap_err();
            assert_eq!(err.code, "output.changed");
            assert_eq!(fs::read(output).unwrap(), b"different length");
            assert_clean(dir.path());
        }

        #[test]
        fn verification_detects_a_same_length_change_to_staged_bytes() {
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("output");
            let tampered = after_chunk(|| {
                let temp = fs::read_dir(dir.path())?.next().unwrap()?.path();
                fs::write(temp, b"bad")
            });
            let err = publish_stream(tampered, 3, &output, false, &[]).unwrap_err();
            assert_eq!(err.code, "output.invalid");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }

        #[test]
        fn unsupported_atomic_commit_is_an_explicit_failure() {
            let err = commit_error(io::Error::new(ErrorKind::Unsupported, "private-marker"));
            assert_eq!(err.code, "output.publish_failed");
            assert!(err.message.contains("atomic"));
            assert!(!err.message.contains("private-marker"));
        }
    }
}
