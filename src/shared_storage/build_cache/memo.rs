//! Best-effort local memo. Only a private storage directory may supply
//! evidence, and a checksum binds that evidence to the observed inputs.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

use super::{ContentHash, KeyHasher};

pub(super) struct Memo {
    record: PathBuf,
    evidence: ContentHash,
}

fn private(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.uid() == uid && meta.mode() & 0o077 == 0
}

impl Memo {
    pub(super) fn open(dir: PathBuf, name: &str, evidence: ContentHash) -> Option<Self> {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        let meta = dir.symlink_metadata().ok()?;
        if !meta.is_dir() || !private(&meta) {
            return None;
        }
        Some(Self {
            record: dir.join(name),
            evidence,
        })
    }

    fn checksum(&self, digest: ContentHash) -> ContentHash {
        let mut hash = KeyHasher::new("toolchain-record-v1");
        hash.hash_field("identity", b"", self.evidence);
        hash.hash_field("digest", b"", digest);
        hash.finish_hash()
    }

    pub(super) fn read(&self) -> Option<ContentHash> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.record)
            .ok()?;
        let meta = file.metadata().ok()?;
        let mut bytes = [0; 128];
        if !meta.is_file() || !private(&meta) || meta.len() != bytes.len() as u64 {
            return None;
        }
        file.read_exact(&mut bytes).ok()?;
        let digest = ContentHash::from_hex(std::str::from_utf8(&bytes[..64]).ok()?).ok()?;
        (self.checksum(digest).to_hex().as_str().as_bytes() == &bytes[64..]).then_some(digest)
    }

    pub(super) fn write(&self, digest: ContentHash) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.record.parent().unwrap())?;
        tmp.write_all(digest.to_hex().as_str().as_bytes())?;
        tmp.write_all(self.checksum(digest).to_hex().as_str().as_bytes())?;
        tmp.persist(&self.record)?;
        Ok(())
    }
}
