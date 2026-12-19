//! A stale crate root can rule out a transfer, never authorize a restore.
//! Read only the path selected by Cargo, never a provider-supplied path.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;

use cargo_util::paths;

use super::{CandidateFile, ContentHash, InputDigest, RootedPath, Unit};

const MAX_SOURCE: u64 = 256 * 1024;

pub(super) struct Source {
    path: PathBuf,
    relative: RootedPath,
    digest: OnceLock<Option<ContentHash>>,
}

impl Source {
    pub(super) fn new(unit: &Unit) -> Option<Self> {
        let path = unit.target.src_path().path()?;
        let relative = path.strip_prefix(unit.pkg.root()).ok()?;
        Some(Self {
            path: path.to_owned(),
            relative: RootedPath::Pkg(paths::path2bytes(relative).ok()?.to_vec()),
            digest: OnceLock::new(),
        })
    }

    fn read(&self) -> Option<ContentHash> {
        let meta = self.path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_SOURCE {
            return None;
        }
        let mut hasher = blake3::Hasher::new();
        hasher
            .update_reader(fs::File::open(&self.path).ok()?.take(MAX_SOURCE + 1))
            .ok()?;
        (hasher.count() == meta.len()).then(|| hasher.finalize().into())
    }

    pub(super) fn matches(&self, files: &[CandidateFile]) -> bool {
        files.iter().all(|file| {
            if file.path == self.relative
                && let InputDigest::Blake3(expected) = file.digest
                && let Some(actual) = self.digest.get_or_init(|| self.read())
            {
                return *actual == expected;
            }
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_only_known_stale_roots() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lib.rs");
        let source = || Source {
            path: path.clone(),
            relative: RootedPath::Pkg(b"lib.rs".to_vec()),
            digest: OnceLock::new(),
        };
        let input = |path: &str| CandidateFile {
            path: RootedPath::Pkg(path.as_bytes().to_vec()),
            digest: InputDigest::Blake3(ContentHash::of_bytes(b"old")),
        };
        assert!(source().matches(&[input("lib.rs")]));
        fs::write(&path, "old").unwrap();
        assert!(source().matches(&[input("lib.rs")]));
        fs::write(&path, "new").unwrap();
        let hint = source();
        assert!(hint.matches(&[input("../other")]));
        assert!(hint.digest.get().is_none());
        assert!(!hint.matches(&[input("lib.rs")]));
        fs::write(&path, vec![0; MAX_SOURCE as usize + 1]).unwrap();
        assert!(source().matches(&[input("lib.rs")]));
    }
}
