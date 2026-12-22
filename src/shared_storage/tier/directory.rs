//! The reference tier keeps independent copies, so removing or changing
//! one local store cannot alter another client's data.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::ensure;
use cargo_util::paths;

use super::super::{locking, read_limited};
use super::{Blob, ContentHash, Fetch, LookupKey, Publication, Root, SharedStorageLayout, Tier};
use crate::CargoResult;

// The open descriptor pins this identity for the lifetime of the workers.
// Only the path's identity needs to be queried again on each transfer.
#[cfg(unix)]
struct PinnedRoot {
    file: File,
    dev: u64,
    ino: u64,
}

#[derive(Clone)]
pub(super) struct Directory {
    generation: Option<ContentHash>,
    #[cfg(unix)]
    root: Option<std::sync::Arc<PinnedRoot>>,
    layout: SharedStorageLayout,
}

impl Directory {
    pub(super) fn new(path: &Path) -> Self {
        Self {
            layout: SharedStorageLayout::new(path),
            generation: None,
            #[cfg(unix)]
            root: None,
        }
    }

    fn read_index(&self, path: &Path) -> CargoResult<Option<Root>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let bytes = read_limited(path, super::MAX_INDEX)?;
        let token = blake3::hash(&bytes).to_hex().to_string();
        Ok(Some(Root { bytes, token }))
    }

    fn identity(&self) -> CargoResult<ContentHash> {
        let id = read_limited(&self.layout.root.join(".repository"), 32)?;
        ensure!(id.len() == 32, "invalid storage repository identity");
        Ok(ContentHash::of_bytes(&id))
    }

    // A metadata check catches directory rotation without opening and
    // hashing the identity record around each immutable object transfer.
    fn verify_root(&self) -> CargoResult<()> {
        #[cfg(unix)]
        if let Some(root) = &self.root {
            use std::os::unix::fs::MetadataExt;
            let current = self.layout.root.metadata()?;
            ensure!(
                (root.dev, root.ino) == (current.dev(), current.ino()),
                "storage directory replaced"
            );
        }
        #[cfg(not(unix))]
        self.verify_generation()?;
        Ok(())
    }

    // Verification must not initialize a replacement repository.
    fn verify_generation(&self) -> CargoResult<()> {
        if let Some(expected) = self.generation {
            ensure!(self.identity()? == expected, "storage repository changed");
        }
        Ok(())
    }

    // Bind both sides of the rename to the directory opened at discovery.
    // Even rotation between the last check and rename cannot redirect it.
    #[cfg(unix)]
    fn commit(&self, file: tempfile::NamedTempFile, path: &Path) -> CargoResult<()> {
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let Some(root) = &self.root else {
            file.persist(path)?;
            return Ok(());
        };
        let relative = |p: &Path| -> CargoResult<CString> {
            Ok(CString::new(
                p.strip_prefix(&self.layout.root)?.as_os_str().as_bytes(),
            )?)
        };
        let from = relative(file.path())?;
        let to = relative(path)?;
        let fd = root.file.as_raw_fd();
        // SAFETY: the directory and both NUL-terminated relative names
        // live for the entire call. renameat takes no ownership.
        if unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // Disarm path-based cleanup after the descriptor-relative rename.
        let _ = file.into_temp_path().keep()?;
        Ok(())
    }
}

// Existing partitions need validation but no mkdir attempt. Recheck after
// creation since another writer may have won the race.
fn ensure_partition(path: &Path) -> CargoResult<()> {
    match super::super::check_partition(path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    paths::create_dir_all(path.parent().unwrap())?;
    super::super::check_partition(path)?;
    Ok(())
}

fn copy(blob: Blob, path: &Path, dest: &mut File) -> CargoResult<Fetch> {
    let mut src = super::regular_file(path, blob.limit())?.take(blob.limit() + 1);
    let copied = io::copy(&mut src, dest)?;
    ensure!(copied <= blob.limit(), "oversized storage object");
    Ok(Fetch::Present)
}

impl Tier for Directory {
    fn fork(&self) -> Option<Box<dyn Tier>> {
        Some(Box::new(self.clone()))
    }

    fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
        // Replacing a directory at the same path starts a new trust domain.
        let path = self.layout.root.join(".repository");
        if !path.try_exists()? {
            paths::create_dir_all(&self.layout.root)?;
            let mut tmp = tempfile::NamedTempFile::new_in(&self.layout.root)?;
            tmp.write_all(&rand::random::<[u8; 32]>())?;
            match tmp.persist_noclobber(&path) {
                Ok(_) => {}
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let file = File::open(&self.layout.root)?;
            let meta = file.metadata()?;
            self.root = Some(std::sync::Arc::new(PinnedRoot {
                file,
                dev: meta.dev(),
                ino: meta.ino(),
            }));
        }
        let id = self.identity()?;
        self.generation = Some(id);
        self.verify_root()?;
        Ok(Some(id))
    }

    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
        let path = blob.path(&self.layout);
        match path.symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Fetch::Missing),
            _ => copy(blob, &path, into),
        }
    }

    fn put(&mut self, blob: Blob, source: &Path) -> CargoResult<()> {
        self.verify_root()?;
        super::install(blob, &blob.path(&self.layout), |dest| {
            copy(blob, source, dest)
        })?;
        self.verify_root()
    }

    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
        self.verify_root()?;
        let path = self.layout.index_entry(key);
        self.read_index(&path)
    }

    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication> {
        // On Windows deny directory deletion until publication completes.
        #[cfg(windows)]
        let _root = if self.generation.is_some() {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
            };
            Some(
                File::options()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(&self.layout.root)?,
            )
        } else {
            None
        };
        self.verify_root()?;
        let lock = self.layout.index_lock(key);
        ensure_partition(&lock)?;
        let Some(_lock) = locking::try_lock_exclusive(&lock)? else {
            return Ok(Publication::Conflict);
        };
        self.verify_root()?;
        let path = self.layout.index_entry(key);
        let current = self.read_index(&path)?;
        if current.as_ref().map(|root| root.token.as_str()) != expected {
            return Ok(Publication::Conflict);
        }
        ensure_partition(&path)?;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        file.write_all(bytes)?;
        self.verify_generation()?;
        #[cfg(unix)]
        self.commit(file, &path)?;
        #[cfg(not(unix))]
        file.persist(path)?;
        self.verify_root()?;
        Ok(Publication::Committed)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn existing_partitions_still_check_repository_identity() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let mut writer = Directory::new(tmp.path());
        writer.repository()?;
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        assert_eq!(writer.replace(key, None, b"first")?, Publication::Committed);
        let token = writer.read(key)?.unwrap().token;
        fs::write(tmp.path().join(".repository"), [0; 32])?;
        assert!(writer.replace(key, Some(&token), b"second").is_err());
        assert_eq!(fs::read(writer.layout.index_entry(key))?, b"first");
        Ok(())
    }

    #[test]
    fn existing_partition_must_not_be_a_symlink() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let mut writer = Directory::new(tmp.path());
        writer.repository()?;
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let dst = writer.layout.index_entry(key);
        fs::create_dir_all(&writer.layout.index)?;
        let other = tempfile::tempdir()?;
        std::os::unix::fs::symlink(other.path(), dst.parent().unwrap())?;
        assert!(writer.replace(key, None, b"unexpected").is_err());
        assert!(!dst.exists());
        Ok(())
    }

    #[test]
    fn rotation_after_staging_cannot_redirect_the_rename() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("tier");
        let old = tmp.path().join("old");
        let mut writer = Directory::new(&path);
        writer.repository()?;
        let mut sibling = writer.fork().unwrap();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"input"));
        let dst = writer.layout.index_entry(key);
        fs::create_dir_all(dst.parent().unwrap())?;
        let mut file = tempfile::NamedTempFile::new_in(dst.parent().unwrap())?;
        file.write_all(b"prior generation")?;
        fs::rename(&path, &old)?;
        let mut replacement = Directory::new(&path);
        replacement.repository()?;
        fs::create_dir_all(dst.parent().unwrap())?;
        // Simulate the last possible interruption, after the identity check.
        writer.commit(file, &dst)?;
        assert_eq!(
            fs::read(SharedStorageLayout::new(&old).index_entry(key))?,
            b"prior generation"
        );
        assert!(replacement.read(key)?.is_none());
        assert!(sibling.replace(key, None, b"late").is_err());
        assert!(replacement.read(key)?.is_none());
        Ok(())
    }
}
