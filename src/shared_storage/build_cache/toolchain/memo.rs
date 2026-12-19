//! Best-effort local memo. Only a private storage directory may supply
//! evidence, and a checksum binds that evidence to this exact toolchain.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::super::file_identity::identity;
use super::{ContentHash, KeyHasher, Toolchain};

pub(super) struct Memo {
    record: PathBuf,
    evidence: ContentHash,
}

fn private(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.uid() == uid && meta.mode() & 0o077 == 0
}

fn evidence(tools: &Toolchain, libraries: &[PathBuf]) -> Option<ContentHash> {
    let mut hash = KeyHasher::new("rustc-tools-v2-evidence");
    hash.field("sysroot", tools.sysroot.as_os_str().as_encoded_bytes());
    hash.field("target", tools.target_libdir.as_os_str().as_encoded_bytes());
    for path in std::iter::once(&tools.executable).chain(libraries) {
        hash.hash_field("input", b"", identity(path)?);
    }
    Some(hash.finish_hash())
}

impl Memo {
    pub(super) fn open(root: &Path, tools: &Toolchain, libraries: &[PathBuf]) -> Option<Self> {
        let dir = root.join(".toolchains");
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        let meta = dir.symlink_metadata().ok()?;
        if !meta.is_dir() || !private(&meta) {
            return None;
        }
        let name = ContentHash::of_bytes(tools.target_libdir.as_os_str().as_encoded_bytes());
        Some(Self {
            record: dir.join(name.to_hex().as_str()),
            evidence: evidence(tools, libraries)?,
        })
    }

    fn checksum(&self, digest: ContentHash) -> ContentHash {
        let mut hash = KeyHasher::new("toolchain-record-v1");
        hash.hash_field("identity", b"", self.evidence);
        hash.hash_field("digest", b"", digest);
        hash.finish_hash()
    }

    fn read(&self) -> Option<ContentHash> {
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

    fn write(&self, digest: ContentHash) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.record.parent().unwrap())?;
        tmp.write_all(digest.to_hex().as_str().as_bytes())?;
        tmp.write_all(self.checksum(digest).to_hex().as_str().as_bytes())?;
        tmp.persist(&self.record)?;
        Ok(())
    }

    pub(super) fn digest(&self, tools: &Toolchain, libraries: &[PathBuf]) -> Option<ContentHash> {
        let hit = self.read();
        let digest = hit.or_else(|| tools.hash_inputs(libraries))?;
        // A replacement, addition or removal while checking invalidates both
        // the memo and this lookup. Avoid publishing an unstable observation.
        if evidence(tools, &tools.libraries()?)? != self.evidence {
            return None;
        }
        if hit.is_none() {
            let _ = self.write(digest);
        }
        tracing::trace!(hit = hit.is_some(), "toolchain digest");
        Some(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn invalid_records_and_preserved_mtime_do_not_authorize_reuse() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let bin = root.join("bin");
        let target = root.join("lib/rustlib/host/lib");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir(&bin).unwrap();
        let tools = Toolchain {
            executable: bin.join("rustc"),
            sysroot: root.into(),
            target_libdir: target.clone(),
        };
        let library = target.join("libcore.rlib");
        fs::write(&library, "before").unwrap();
        fs::write(&tools.executable, "compiler").unwrap();
        fs::write(root.join("lib/librustc_driver.so"), "driver").unwrap();
        // Give freshly created inputs a chance to leave the current
        // timestamp tick. Until then the safe path always rehashes.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let Some(memo) = Memo::open(root, &tools, &tools.libraries().unwrap()) else {
            // Second-resolution filesystems always rehash.
            return;
        };
        let expected = tools.digest(root).unwrap();
        assert_eq!(memo.read(), Some(expected));
        fs::write(&memo.record, [b'0'; 128]).unwrap();
        assert!(memo.read().is_none());
        assert_eq!(tools.digest(root), Some(expected));
        assert_eq!(memo.read(), Some(expected));
        let mtime = library.metadata().unwrap().modified().unwrap();
        let rewrite = |path: &Path, bytes: &str| {
            fs::write(path, bytes).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        };
        rewrite(&library, "edited");
        let edited = tools.digest(root).unwrap();
        assert_ne!(edited, expected);
        let new = root.join("new");
        rewrite(&new, "newest");
        fs::rename(new, &library).unwrap();
        assert_ne!(tools.digest(root).unwrap(), edited);
        fs::set_permissions(root.join(".toolchains"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Memo::open(root, &tools, &tools.libraries().unwrap()).is_none());
    }
}
