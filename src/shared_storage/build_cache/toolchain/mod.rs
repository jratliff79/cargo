//! Include the libraries rustc can select implicitly. The host and each
//! compilation target have their own library directory even in one build.

#[cfg(target_os = "linux")]
mod memo;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cargo_util::{ProcessBuilder, paths};

use super::{ContentHash, KeyHasher, file_digest};

#[derive(Default)]
pub(super) struct Toolchains {
    digests: Mutex<BTreeMap<Toolchain, Option<ContentHash>>>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Toolchain {
    executable: PathBuf,
    sysroot: PathBuf,
    target_libdir: PathBuf,
}

impl Toolchains {
    pub(super) fn digest(
        &self,
        cmd: &ProcessBuilder,
        sysroot: &Path,
        target_libdir: &Path,
        storage: &Path,
    ) -> Option<ContentHash> {
        let tools = Toolchain {
            executable: paths::resolve_executable(Path::new(cmd.get_program())).ok()?,
            sysroot: sysroot.to_owned(),
            target_libdir: target_libdir.to_owned(),
        };
        *self
            .digests
            .lock()
            .unwrap()
            .entry(tools)
            .or_insert_with_key(|tools| tools.digest(storage))
    }
}

impl Toolchain {
    fn digest(&self, storage: &Path) -> Option<ContentHash> {
        let libraries = self.libraries()?;
        #[cfg(target_os = "linux")]
        if let Some(memo) = memo::Memo::open(storage, self, &libraries) {
            return memo.digest(self, &libraries);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = storage;
        self.hash_inputs(&libraries)
    }

    fn hash_inputs(&self, libraries: &[PathBuf]) -> Option<ContentHash> {
        let mut hash = KeyHasher::new("rustc-tools-v2");
        hash.field("sysroot", self.sysroot.as_os_str().as_encoded_bytes());
        hash.field(
            "target-libdir",
            self.target_libdir.as_os_str().as_encoded_bytes(),
        );
        hash.hash_field("program", b"", file_digest(&self.executable)?);
        for (path, digest) in libraries.iter().zip(library_digests(libraries)?) {
            let relative = path.strip_prefix(&self.sysroot).ok()?;
            hash.hash_field("library", relative.as_os_str().as_encoded_bytes(), digest);
        }
        Some(hash.finish_hash())
    }

    fn libraries(&self) -> Option<Vec<PathBuf>> {
        let mut files = Vec::new();
        for subdir in ["lib", "bin"] {
            for entry in fs::read_dir(self.sysroot.join(subdir)).ok()? {
                let entry = entry.ok()?;
                if entry.file_name().to_str()?.contains("rustc_driver") {
                    if !entry.path().is_file() {
                        return None;
                    }
                    files.push(entry.path());
                }
            }
        }
        if files.is_empty() {
            return None;
        }

        let drivers = files.len();
        for entry in walkdir::WalkDir::new(&self.target_libdir).follow_root_links(false) {
            let entry = entry.ok()?;
            if entry.file_type().is_dir() {
                continue;
            }
            // Packaged toolchains may link each library into the sysroot.
            // Hash the target under its original name without following directories.
            if !entry.file_type().is_file()
                && !(entry.file_type().is_symlink() && entry.path().is_file())
            {
                return None;
            }
            files.push(entry.into_path());
        }
        if files.len() == drivers {
            return None;
        }

        // A launcher such as rustup can select another executable.
        let rustc = self
            .sysroot
            .join("bin")
            .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        if rustc != self.executable {
            files.push(rustc);
        }
        files.sort();
        Some(files)
    }
}

/// Hash the largest libraries first, then fold in canonical path order.
/// The caller serializes cold toolchain checks. Bound temporary helpers
/// even on large hosts and let the caller drain the queue if spawning fails.
fn library_digests(paths: &[PathBuf]) -> Option<Vec<ContentHash>> {
    struct Input<'a> {
        path: &'a Path,
        size: u64,
        digest: Option<ContentHash>,
    }

    let mut inputs = Vec::with_capacity(paths.len());
    for path in paths {
        let meta = path.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        inputs.push(Input {
            path,
            size: meta.len(),
            digest: None,
        });
    }
    let mut pending: Vec<_> = inputs.iter_mut().collect();
    pending.sort_unstable_by_key(|input| std::cmp::Reverse(input.size));
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(3)
        .min(pending.len());
    let queue = Mutex::new(pending.into_iter());
    let drain = || loop {
        let Some(input) = queue.lock().unwrap().next() else {
            break;
        };
        input.digest = file_digest(input.path);
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            if std::thread::Builder::new()
                .spawn_scoped(scope, drain)
                .is_err()
            {
                break;
            }
        }
        drain();
    });
    inputs.into_iter().map(|input| input.digest).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_hashes_keep_input_order_and_require_all_files() {
        let temp = tempfile::tempdir().unwrap();
        let files = [
            temp.path().join("a"),
            temp.path().join("b"),
            temp.path().join("c"),
        ];
        for (file, size) in files.iter().zip([1, 300_000, 80_000]) {
            fs::write(file, vec![42; size]).unwrap();
        }
        assert_eq!(
            library_digests(&files).unwrap(),
            files.each_ref().map(|path| file_digest(path).unwrap())
        );
        fs::remove_file(&files[1]).unwrap();
        assert!(library_digests(&files).is_none());
    }

    #[test]
    fn compiler_driver_and_target_library_changes_invalidate() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let rustc = bin.join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        let driver = root.join("lib/librustc_driver.so");
        let target = root.join("lib/rustlib/target/lib");
        let host = root.join("lib/rustlib/host/lib");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&host).unwrap();
        let core = target.join("libcore.rlib");
        let cmd = ProcessBuilder::new(&rustc);
        let digest = || Toolchains::default().digest(&cmd, root, &target, root);
        for path in [&rustc, &driver, &core] {
            fs::write(path, "before").unwrap();
        }
        fs::write(host.join("libcore.rlib"), "host").unwrap();
        let tools = Toolchains::default();
        let initial = tools.digest(&cmd, root, &target, root).unwrap();
        assert_ne!(initial, tools.digest(&cmd, root, &host, root).unwrap());
        for path in [&rustc, &driver, &core] {
            fs::write(path, "change").unwrap();
            assert_ne!(initial, digest().unwrap());
            fs::write(path, "before").unwrap();
        }
        let extra = target.join("libstd.rmeta");
        fs::write(&extra, "extra").unwrap();
        assert_ne!(initial, digest().unwrap());
        fs::remove_file(extra).unwrap();
        assert_eq!(initial, digest().unwrap());
        fs::remove_file(core).unwrap();
        assert!(digest().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn library_symlinks_follow_regular_targets_only() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let target = root.join("lib/rustlib/target/lib");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        let rustc = root.join("bin/rustc");
        fs::write(&rustc, "compiler").unwrap();
        fs::write(root.join("lib/librustc_driver.so"), "driver").unwrap();
        let cmd = ProcessBuilder::new(&rustc);
        let digest = || Toolchains::default().digest(&cmd, root, &target, root);
        let link = target.join("libcore.rlib");
        let first = root.join("first");
        let second = root.join("second");
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();
        symlink(&first, &link).unwrap();
        let initial = digest().unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&second, &link).unwrap();
        assert_ne!(digest().unwrap(), initial);
        fs::remove_file(&second).unwrap();
        assert!(digest().is_none());
        fs::create_dir(&second).unwrap();
        assert!(digest().is_none());
    }
}
