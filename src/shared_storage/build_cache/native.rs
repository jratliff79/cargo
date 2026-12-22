//! Directories with native libraries that build scripts pass to rustc.
//!
//! rustc does not read these directories to emit metadata. An rlib can contain
//! a copy of a native library that its source names, so its request covers the
//! contents of each directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::compiler::LibraryPath;

use super::{Bypass, KeyHasher, Product, snapshot};

#[derive(Default)]
pub(super) struct Directories {
    directories: BTreeMap<PathBuf, Directory>,
}

struct Directory {
    /// The location, relative to the build directory if it is inside.
    identity: PathBuf,
    coverage: Coverage,
}

#[derive(Clone, Copy)]
enum Coverage {
    Location,
    Contents,
}

impl Directories {
    pub(super) fn insert(
        &mut self,
        path: &LibraryPath,
        product: Product,
        build: &Path,
    ) -> Result<(), Bypass> {
        // Any other kind of directory can also contain Rust libraries.
        let path = path
            .as_ref()
            .to_str()
            .and_then(|path| path.strip_prefix("native="))
            .map(Path::new)
            .ok_or(Bypass::NativeLinks)?;
        let relative = path.strip_prefix(build).ok();
        let coverage = match product {
            Product::Metadata => Coverage::Location,
            // A directory of the system can have any size.
            Product::Library if relative.is_some() => Coverage::Contents,
            Product::Library | Product::ProcMacro | Product::BuildScript => {
                return Err(Bypass::NativeLinks);
            }
        };
        let directory = Directory {
            identity: relative.unwrap_or(path).to_owned(),
            coverage,
        };
        self.directories.insert(path.to_owned(), directory);
        Ok(())
    }

    /// Return the same path in each worktree for a directory of the build.
    pub(super) fn identity(&self, path: &Path) -> Option<&Path> {
        (self.directories.get(path)).map(|directory| directory.identity.as_path())
    }

    pub(super) fn hash_contents(&self, hash: &mut KeyHasher) -> Option<()> {
        for (path, directory) in &self.directories {
            match directory.coverage {
                Coverage::Location => {}
                Coverage::Contents => {
                    let identity = directory.identity.as_os_str().as_encoded_bytes();
                    hash.field("native-directory", identity);
                    for (file, digest) in snapshot(path, |_| true)? {
                        hash.hash_field("native", file.as_os_str().as_encoded_bytes(), digest);
                    }
                }
            }
        }
        Some(())
    }
}
