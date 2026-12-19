use std::path::{Path, PathBuf};

use super::super::file_identity::identity;
use super::super::memo::Memo;
use super::{ContentHash, KeyHasher, Toolchain};

fn evidence(tools: &Toolchain, libraries: &[PathBuf]) -> Option<ContentHash> {
    let mut hash = KeyHasher::new("rustc-tools-v2-evidence");
    hash.field("sysroot", tools.sysroot.as_os_str().as_encoded_bytes());
    hash.field("target", tools.target_libdir.as_os_str().as_encoded_bytes());
    for path in std::iter::once(&tools.executable).chain(libraries) {
        hash.hash_field("input", b"", identity(path)?);
    }
    Some(hash.finish_hash())
}

pub(super) fn digest(root: &Path, tools: &Toolchain, libraries: &[PathBuf]) -> Option<ContentHash> {
    let name = ContentHash::of_bytes(tools.target_libdir.as_os_str().as_encoded_bytes());
    let Some(before) = evidence(tools, libraries) else {
        return tools.hash_inputs(libraries);
    };
    let Some(memo) = Memo::open(root.join(".toolchains"), name.to_hex().as_str(), before) else {
        return tools.hash_inputs(libraries);
    };
    let hit = memo.read();
    let digest = hit.or_else(|| tools.hash_inputs(libraries))?;
    // A replacement, addition or removal while checking invalidates both
    // the memo and this lookup. Avoid publishing an unstable observation.
    if evidence(tools, &tools.libraries()?)? != before {
        return None;
    }
    if hit.is_none() {
        let _ = memo.write(digest);
    }
    tracing::trace!(hit = hit.is_some(), "toolchain digest");
    Some(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn record(root: &Path, tools: &Toolchain, libraries: &[PathBuf]) -> Option<Memo> {
        let name = ContentHash::of_bytes(tools.target_libdir.as_os_str().as_encoded_bytes());
        Memo::open(
            root.join(".toolchains"),
            name.to_hex().as_str(),
            evidence(tools, libraries)?,
        )
    }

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
        let Some(memo) = record(root, &tools, &tools.libraries().unwrap()) else {
            // Second-resolution filesystems always rehash.
            return;
        };
        let expected = tools.digest(root).unwrap();
        assert_eq!(memo.read(), Some(expected));
        fs::write(
            fs::read_dir(root.join(".toolchains"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path(),
            [b'0'; 128],
        )
        .unwrap();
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
        assert!(record(root, &tools, &tools.libraries().unwrap()).is_none());
    }
}
