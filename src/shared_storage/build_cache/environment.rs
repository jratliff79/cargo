//! Find the environment variables that a macro can read.
//!
//! Reading a variable needs no system call, so observing the compiler cannot
//! reveal it. The library of a macro does contain every name that its source
//! spells out. Add the values of these variables to the request.
//!
//! This misses names assembled at run time and macros that enumerate the whole
//! environment. A name that also occurs in the standard library would match
//! every macro and is ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aho_corasick::AhoCorasick;
use cargo_util::{ProcessBuilder, paths};

use super::{ContentHash, KeyHasher, Recipe};

/// Variables that the compiler reads without listing them in dep-info.
pub(super) const COMPILER_ENVIRONMENT: [&str; 10] = [
    "RUSTC_BOOTSTRAP",
    "SOURCE_DATE_EPOCH",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    "SDKROOT",
    "DEVELOPER_DIR",
    "RUSTC_FORCE_UNSTABLE",
];

/// Names searched for in libraries during this build.
#[derive(Default)]
pub(super) struct Mentions {
    libraries: Mutex<BTreeMap<ContentHash, Arc<Mutex<Library>>>>,
}

#[derive(Default)]
struct Library {
    mentioned: BTreeSet<OsString>,
    absent: BTreeSet<OsString>,
}

impl Mentions {
    /// Return the `names` that occur in a library with the given digest.
    fn find(
        &self,
        path: &Path,
        digest: ContentHash,
        names: &BTreeSet<OsString>,
    ) -> Option<BTreeSet<OsString>> {
        let library = self
            .libraries
            .lock()
            .unwrap()
            .entry(digest)
            .or_default()
            .clone();
        // Another consumer of the same library waits instead of repeating
        // the search.
        let mut library = library.lock().unwrap();
        let unknown: Vec<_> = names
            .iter()
            .filter(|name| !library.mentioned.contains(*name) && !library.absent.contains(*name))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            let bytes = paths::read_bytes(path).ok()?;
            let patterns = unknown.iter().map(|name| name.as_encoded_bytes());
            let mut found = vec![Mention::Absent; unknown.len()];
            // A name can be part of a longer one.
            for occurrence in AhoCorasick::new(patterns)
                .ok()?
                .try_find_overlapping_iter(&bytes)
                .ok()?
            {
                found[occurrence.pattern().as_usize()] = Mention::Present;
            }
            for (name, mention) in unknown.into_iter().zip(found) {
                match mention {
                    Mention::Present => library.mentioned.insert(name),
                    Mention::Absent => library.absent.insert(name),
                };
            }
        }
        Some(names & &library.mentioned)
    }
}

#[derive(Clone, Copy)]
enum Mention {
    Present,
    Absent,
}

impl Recipe {
    /// Add the variables that the macros of this compilation mention.
    pub(super) fn hash_macro_environment(
        &self,
        hash: &mut KeyHasher,
        cmd: &ProcessBuilder,
    ) -> Option<()> {
        for name in self.mentioned_environment(cmd)? {
            // The name can be set for Cargo and removed for the compiler.
            let Some(value) = cmd.get_env(name.to_str()?) else {
                continue;
            };
            hash.field("macro-env", name.as_encoded_bytes());
            let (root, value) = self.relocate(&value);
            hash.field(root, value.as_encoded_bytes());
        }
        Some(())
    }

    /// Return the names of variables that occur in macros but not in the
    /// standard library.
    pub(super) fn mentioned_environment(&self, cmd: &ProcessBuilder) -> Option<BTreeSet<OsString>> {
        let macros = self.dependencies.macros();
        if macros.is_empty() {
            return Some(BTreeSet::new());
        }
        let digest = |path: &Path| {
            let storage = &self.cache.store.layout.root;
            self.cache.artifacts.digest(path, storage)
        };
        let mut names: BTreeSet<_> = (self.cache.inherited.keys_str())
            .chain(cmd.get_envs().keys().map(String::as_str))
            .map(OsString::from)
            // Cargo sets the library search path. Observation covers what the
            // compiler loads through it.
            .filter(|name| !name.is_empty() && name != paths::dylib_path_envvar())
            .collect();
        if let Some(path) = standard_library(macros.host_libraries()) {
            let mentions = &self.cache.mentions;
            for name in mentions.find(&path, digest(&path)?, &names)? {
                names.remove(&name);
            }
        }
        let mut mentioned = BTreeSet::new();
        for path in macros.libraries() {
            mentioned.append(&mut self.cache.mentions.find(path, digest(path)?, &names)?);
        }
        Some(mentioned)
    }

    /// Cargo describes locations of this worktree in variables such as
    /// `CARGO_MANIFEST_DIR`. Observation covers the files found through them,
    /// and publication rejects outputs that contain them.
    fn relocate<'a>(&self, value: &'a OsStr) -> (&'static str, &'a OsStr) {
        for (name, root) in [
            ("build", &self.build),
            ("package", &self.package),
            ("workspace", &self.cwd),
        ] {
            if let Ok(relative) = Path::new(value).strip_prefix(root) {
                return (name, relative.as_os_str());
            }
        }
        ("value", value)
    }
}

/// The shared standard library contains the same names as the copy that is
/// linked into each macro.
fn standard_library(directory: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(directory).ok()?;
    entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| {
            path.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with("libstd-") && name.ends_with(".so"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentioned_names() {
        let file = tempfile::NamedTempFile::new().unwrap();
        // Literals follow each other without a separator.
        std::fs::write(file.path(), b"\0LIMITEDOTHERsettings/limit\0").unwrap();
        let mentions = Mentions::default();
        let find = |names: &[&str]| {
            let names = names.iter().map(OsString::from).collect();
            let digest = ContentHash::of_bytes(b"library");
            mentions.find(file.path(), digest, &names).unwrap()
        };
        let expected = |names: &[&str]| names.iter().map(OsString::from).collect();
        assert_eq!(
            find(&["LIMIT", "LIMITED", "limit", "Limit"]),
            expected(&["LIMIT", "LIMITED", "limit"])
        );
        // The library is only read again for names it was not searched for.
        std::fs::remove_file(file.path()).unwrap();
        assert_eq!(find(&["LIMIT", "Limit"]), expected(&["LIMIT"]));
        let new = BTreeSet::from([OsString::from("NEW")]);
        let digest = ContentHash::of_bytes(b"library");
        assert!(mentions.find(file.path(), digest, &new).is_none());
    }
}
