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

pub(super) struct Directory {
    layout: SharedStorageLayout,
}

impl Directory {
    pub(super) fn new(path: &Path) -> Self {
        Self {
            layout: SharedStorageLayout::new(path),
        }
    }
}

fn copy(blob: Blob, path: &Path, dest: &mut File) -> CargoResult<Fetch> {
    let mut src = super::regular_file(path, blob.limit())?.take(blob.limit() + 1);
    let copied = io::copy(&mut src, dest)?;
    ensure!(copied <= blob.limit(), "oversized storage object");
    Ok(Fetch::Present)
}

impl Tier for Directory {
    fn reader(&self) -> Option<Box<dyn Tier>> {
        Some(Box::new(Self::new(&self.layout.root)))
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
        let id = read_limited(&path, 32)?;
        ensure!(id.len() == 32, "invalid storage repository identity");
        Ok(Some(ContentHash::of_bytes(&id)))
    }

    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
        let path = blob.path(&self.layout);
        match path.symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Fetch::Missing),
            _ => copy(blob, &path, into),
        }
    }

    fn put(&mut self, blob: Blob, source: &Path) -> CargoResult<()> {
        super::install(blob, &blob.path(&self.layout), |dest| {
            copy(blob, source, dest)
        })?;
        Ok(())
    }

    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
        let path = self.layout.index_entry(key);
        if !path.try_exists()? {
            return Ok(None);
        }
        let bytes = read_limited(&path, super::MAX_INDEX)?;
        let token = blake3::hash(&bytes).to_hex().to_string();
        Ok(Some(Root { bytes, token }))
    }

    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication> {
        let lock = self.layout.index_lock(key);
        paths::create_dir_all(lock.parent().unwrap())?;
        super::super::check_partition(&lock)?;
        let Some(_lock) = locking::try_lock_exclusive(&lock)? else {
            return Ok(Publication::Conflict);
        };
        let current = self.read(key)?;
        if current.as_ref().map(|root| root.token.as_str()) != expected {
            return Ok(Publication::Conflict);
        }
        let path = self.layout.index_entry(key);
        paths::create_dir_all(path.parent().unwrap())?;
        super::super::check_partition(&path)?;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        file.write_all(bytes)?;
        file.persist(path)?;
        Ok(Publication::Committed)
    }
}
