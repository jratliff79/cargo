//! Decide whether a compilation that expanded procedural macros may be shared.
//!
//! A macro is a program that runs inside the compiler. It can read inputs that
//! neither the request nor dep-info mentions. Observe such a compilation and
//! keep its result local unless the request already covers everything it used.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use cargo_util::collections::HashSet;
use cargo_util::{Access, AccessRecorder, Observation, paths};
use serde::{Deserialize, Serialize};

use super::{Recipe, Request, RootedPath};
use crate::workspace::PackageId;

/// The macro libraries that a compilation can load.
#[derive(Default)]
pub(super) struct Macros {
    packages: BTreeSet<PackageId>,
    libraries: BTreeSet<PathBuf>,
    /// The library directory of the host, which macros are linked against.
    host_libraries: PathBuf,
}

impl Macros {
    pub(super) fn new(host_libraries: PathBuf) -> Self {
        Self {
            host_libraries,
            ..Self::default()
        }
    }

    pub(super) fn names(&self) -> Vec<String> {
        self.packages
            .iter()
            .map(|id| format!("{}@{}", id.name(), id.version()))
            .collect()
    }

    pub(super) fn libraries(&self) -> impl Iterator<Item = &Path> {
        self.libraries.iter().map(PathBuf::as_path)
    }

    pub(super) fn host_libraries(&self) -> &Path {
        &self.host_libraries
    }

    pub(super) fn insert(&mut self, package: PackageId, library: PathBuf) {
        self.packages.insert(package);
        self.libraries.insert(library);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.libraries.is_empty()
    }
}

/// An input of an expansion that the request does not cover.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum UncoveredInput {
    File(PathBuf),
    Program(PathBuf),
    Socket,
    /// Nothing is known about the inputs.
    Unobserved,
}

impl fmt::Display for UncoveredInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(f, "used `{}`", path.display()),
            Self::Program(path) => write!(f, "ran `{}`", path.display()),
            Self::Socket => write!(f, "opened a socket"),
            Self::Unobserved => write!(f, "could not be observed"),
        }
    }
}

/// Explains why the result of a compilation stays local.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Withheld {
    /// The macros the compilation could have expanded. The operating system
    /// cannot tell which of them used the input.
    pub(crate) macros: Vec<String>,
    pub(crate) input: UncoveredInput,
}

impl fmt::Display for Withheld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let subject = match self.macros.as_slice() {
            [_] => "its macro",
            _ => "one of its macros",
        };
        write!(f, "{subject} ({}) {}", self.macros.join(", "), self.input)
    }
}

impl Request {
    /// Observe the compiler if it can load macros.
    pub(crate) fn observer(&self) -> Option<AccessRecorder> {
        if self.recipe.dependencies.macros().is_empty() {
            return None;
        }
        let recorder = AccessRecorder::new();
        // The request covers the linker, and the host link identity covers
        // everything it reads.
        let linker = (self.recipe.product.links_host_tool())
            .then(|| paths::resolve_executable(Path::new("cc")).ok())
            .flatten();
        Some(match linker {
            Some(linker) => recorder.delegate(linker),
            None => recorder,
        })
    }

    /// Return the files of dependencies that the compilation used. The result
    /// is only valid for their contents.
    ///
    /// The error names the first input that nothing covers.
    pub(super) fn review(
        &self,
        observation: Observation,
        projection: Option<&Path>,
    ) -> Result<BTreeSet<RootedPath>, Withheld> {
        let mut dependency_files = BTreeSet::new();
        let macros = self.recipe.dependencies.macros();
        if macros.is_empty() {
            return Ok(dependency_files);
        }
        let withheld = |input| Withheld {
            macros: macros.names(),
            input,
        };
        let accesses = match observation {
            Observation::Complete(accesses) => accesses,
            Observation::Unavailable(reason) => {
                tracing::debug!(?reason, "macro inputs unknown");
                return Err(withheld(UncoveredInput::Unobserved));
            }
        };
        let known = Known::new(self, projection);
        // No macro can run before the compiler opens its library. Earlier
        // requests belong to the compiler, which can already have expanded a
        // macro that a dependency declares.
        let loaded = (accesses.iter())
            .position(|access| match access {
                Access::Open(path) => known.libraries.contains(&Location::of(path).path),
                _ => false,
            })
            .unwrap_or(accesses.len());
        let mut accesses = accesses.into_iter();
        for access in accesses.by_ref().take(loaded) {
            if let Some(UncoveredInput::File(path)) = known.uncovered(access) {
                dependency_files.extend(known.dependency_file(&path));
            }
        }
        let mut seen = HashSet::default();
        let mut uncovered = accesses
            .filter(|access| seen.insert(access.clone()))
            .filter_map(|access| match known.uncovered(access)? {
                UncoveredInput::File(path) => match known.dependency_file(&path) {
                    Some(file) => {
                        dependency_files.insert(file);
                        None
                    }
                    None => Some(UncoveredInput::File(path)),
                },
                input => Some(input),
            });
        match uncovered.next() {
            None => {
                drop(uncovered);
                Ok(dependency_files)
            }
            Some(UncoveredInput::Program(first)) => {
                // A search through `PATH` can try several directories.
                let program = uncovered
                    .map_while(|input| match input {
                        UncoveredInput::Program(path) => Some(path),
                        _ => None,
                    })
                    .take_while(|path| path.file_name() == first.file_name())
                    .last();
                Err(withheld(UncoveredInput::Program(program.unwrap_or(first))))
            }
            Some(input) => Err(withheld(input)),
        }
    }
}

/// Where a path leads once symbolic links are followed.
struct Location {
    path: PathBuf,
    kind: Kind,
}

#[derive(PartialEq, Eq)]
enum Kind {
    Directory,
    File,
    Missing,
    /// The path cannot be resolved, for example below an unreadable directory.
    Unknown,
}

impl Location {
    fn of(path: &Path) -> Self {
        // Resolve the deepest part that exists. Without links or parent
        // components, the remaining names are then literal.
        let mut existing = path;
        loop {
            match existing.canonicalize() {
                Ok(real) => {
                    let rest = path.strip_prefix(existing).unwrap();
                    let kind = if !rest.as_os_str().is_empty() {
                        if rest.components().all(|c| matches!(c, Component::Normal(_))) {
                            Kind::Missing
                        } else {
                            Kind::Unknown
                        }
                    } else if real.is_dir() {
                        Kind::Directory
                    } else {
                        Kind::File
                    };
                    return Self {
                        path: real.join(rest),
                        kind,
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {}
                Err(_) => break,
            }
            let Some(parent) = existing.parent() else {
                break;
            };
            existing = parent;
        }
        Self {
            path: path.to_owned(),
            kind: Kind::Unknown,
        }
    }
}

/// The part of the file system that a request covers. Paths are resolved
/// unless noted otherwise.
struct Known<'a> {
    request: &'a Request,
    /// The library directories of the toolchain, as given. Links in them can
    /// lead to other immutable locations.
    toolchain: Vec<PathBuf>,
    /// The spelling of the other locations, which can contain links.
    unresolved: Vec<PathBuf>,
    package: PathBuf,
    excluded: Vec<PathBuf>,
    /// Trees that are immutable, private to this compilation or recorded in
    /// the request together with their file names.
    trees: Vec<PathBuf>,
    /// Outputs of producers. The compiler searches the directories they are in.
    artifacts: BTreeSet<PathBuf>,
    search: BTreeSet<PathBuf>,
    libraries: BTreeSet<PathBuf>,
}

impl<'a> Known<'a> {
    fn new(request: &'a Request, projection: Option<&Path>) -> Self {
        let real = |path: &Path| Location::of(path).path;
        let recipe: &Recipe = &request.recipe;
        let artifacts: BTreeSet<_> = recipe.dependencies.artifacts().map(real).collect();
        // The compiler probes for the library directory of the sysroot.
        let toolchain: Vec<_> = ["lib/rustlib", "lib64/rustlib"]
            .map(|dir| recipe.sysroot.join(dir))
            .into_iter()
            .chain([recipe.target_libdir.clone()])
            .collect();
        let locations: Vec<_> = [recipe.output.as_path()]
            .into_iter()
            .chain(recipe.incremental.as_deref())
            .chain(projection)
            .chain(recipe.dependencies.immutable_sources())
            .chain(recipe.dependencies.generated_trees())
            .collect();
        let trees = (locations.iter().copied())
            .chain(toolchain.iter().map(PathBuf::as_path))
            .map(real)
            // A packaged toolchain can link each library into the sysroot.
            .chain(toolchain_storage(&recipe.target_libdir))
            .collect();
        let unresolved = (locations.into_iter())
            .chain(recipe.dependencies.artifacts().filter_map(Path::parent))
            .chain([recipe.package.as_path()])
            .map(Path::to_owned)
            .collect();
        Self {
            request,
            toolchain,
            unresolved,
            package: real(&recipe.package),
            excluded: recipe.excluded.iter().map(|path| real(path)).collect(),
            trees,
            search: artifacts
                .iter()
                .filter_map(|path| path.parent().map(Path::to_owned))
                .collect(),
            artifacts,
            libraries: recipe.dependencies.macros().libraries().map(real).collect(),
        }
    }

    fn uncovered(&self, access: Access) -> Option<UncoveredInput> {
        match access {
            Access::Open(path) => (!self.covers(&path)).then_some(UncoveredInput::File(path)),
            Access::Inspect(path) => (!self.covers(&path) && !self.is_ancestor(&path))
                .then_some(UncoveredInput::File(path)),
            Access::Execute(path) => Some(UncoveredInput::Program(path)),
            Access::Socket => Some(UncoveredInput::Socket),
        }
    }

    fn covers(&self, path: &Path) -> bool {
        // A program without input or output often gets the null device.
        if is_virtual(path) || path == Path::new("/dev/null") {
            return true;
        }
        let Location { path: real, kind } = Location::of(path);
        if kind == Kind::Unknown {
            return false;
        }
        let literal = !path.components().any(|part| part == Component::ParentDir);
        if (literal && self.toolchain.iter().any(|dir| path.starts_with(dir)))
            || self.artifacts.contains(&real)
            || self.search.contains(&real)
            || (kind == Kind::Missing
                && real
                    .parent()
                    .is_some_and(|parent| self.search.contains(parent)))
            || self.trees.iter().any(|tree| real.starts_with(tree))
        {
            return true;
        }
        let Ok(relative) = real.strip_prefix(&self.package) else {
            return false;
        };
        if self.excluded.iter().any(|path| real.starts_with(path)) || relative.starts_with(".git") {
            return false;
        }
        match kind {
            Kind::File => self.request.sources.files.contains_key(relative),
            // The request lists every file, so it also covers absent names.
            Kind::Directory | Kind::Missing => true,
            Kind::Unknown => false,
        }
    }

    /// Identify a source file or a generated file of a dependency.
    ///
    /// The compiler reads the source of a `macro_rules!` macro that expands to
    /// a format string. It does not list this file in dep-info, and its output
    /// depends on whether the file still matches the metadata.
    fn dependency_file(&self, path: &Path) -> Option<RootedPath> {
        let recipe = &self.request.recipe;
        let dependencies = &recipe.dependencies;
        for (index, dir) in dependencies.script_outputs().enumerate() {
            if let Some(relative) = direct_file(dir, path) {
                let rel = paths::path2bytes(relative).ok()?.to_vec();
                return Some(RootedPath::BuildScriptOut { index, rel });
            }
        }
        // The build directory is often inside the workspace.
        if path.starts_with(&recipe.build)
            || !(dependencies.mutable_sources()).any(|package| path.starts_with(package))
        {
            return None;
        }
        let relative = direct_file(&recipe.cwd, path)?;
        Some(RootedPath::Ws(paths::path2bytes(relative).ok()?.to_vec()))
    }

    /// Resolving a covered path inspects each directory and link that leads
    /// to it.
    fn is_ancestor(&self, path: &Path) -> bool {
        let real = Location::of(path).path;
        (self.unresolved.iter().chain(&self.toolchain)).any(|known| known.starts_with(path))
            || self
                .trees
                .iter()
                .chain(&self.search)
                .chain([&self.package])
                .any(|known| known.starts_with(&real))
    }
}

/// Return the relative path of a file that no link or parent component leads
/// to. Those can have another meaning in the next worktree.
fn direct_file<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    let relative = path.strip_prefix(root).ok()?;
    let literal = (relative.components()).all(|part| matches!(part, Component::Normal(_)));
    if !literal {
        return None;
    }
    let Location { path: real, kind } = Location::of(path);
    (kind == Kind::File && real == Location::of(root).path.join(relative)).then_some(relative)
}

/// Trimmed metadata names the sources of dependencies by paths that do not
/// exist. The compiler still tries to read them.
fn is_virtual(path: &Path) -> bool {
    [
        "/cargo/build-dir",
        "/cargo/deps",
        "/cargo/git",
        "/cargo/registry",
        "/rustc",
    ]
    .into_iter()
    .map(Path::new)
    .any(|root| !root.exists() && paths::normalize_path(path).starts_with(root))
}

/// Directories that hold the actual files of a linked library directory.
fn toolchain_storage(libraries: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(libraries)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path().canonicalize().ok()?.parent()?.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn direct_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a/b"), "").unwrap();
        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        std::os::unix::fs::symlink(&root, dir.path().join("alias")).unwrap();
        let file = |path: &str| direct_file(&root, &root.join(path)).map(Path::to_owned);
        assert_eq!(file("a/b"), Some("a/b".into()));
        for other in ["a", "a/missing", "a/../a/b", "link/b", "../root/a/b"] {
            assert_eq!(file(other), None, "{other}");
        }
        // The root itself can be reached through a link.
        let alias = dir.path().join("alias");
        assert_eq!(
            direct_file(&alias, &alias.join("a/b")),
            Some(Path::new("a/b"))
        );
    }

    #[test]
    fn virtual_sources() {
        assert!(is_virtual(Path::new(
            "/cargo/registry/1/a-1.0.0/src/lib.rs"
        )));
        assert!(is_virtual(Path::new(
            "/cargo/registry/1/a-1.0.0/src/../data/b"
        )));
        assert!(is_virtual(Path::new("/cargo/build-dir/debug/out/a.rs")));
        assert!(is_virtual(Path::new("/cargo/deps/a-1.0.0/src/lib.rs")));
        assert!(!is_virtual(Path::new("/cargo/registry/../other")));
        assert!(!is_virtual(Path::new("/other")));
    }
}
