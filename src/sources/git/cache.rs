//! A source snapshot contains precisely the commit, trees and blobs needed
//! for one checkout. It carries no refs, parent history, repository config,
//! hooks, alternates, checkout paths or untracked files. Gitlinks are part of
//! the tree hash. Cargo resolves each of them through its normal submodule
//! machinery, which independently requests the pinned child revision.

use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::ensure;
use git2::{ObjectType, Oid, Repository};

use super::utils::{GitDatabase, GitRemote, gix_to_git2_oid, init};
use crate::shared_storage::keys::LookupKey;
use crate::shared_storage::source::{self, SourceCache};
use crate::workspace::SourceId;
use crate::{CargoResult, GlobalContext};

const MAX_SNAPSHOT: u64 = 128 << 20;

pub(super) struct Cache<'a> {
    storage: &'a SourceCache,
    remote: &'a str,
    history: &'static str,
}

impl<'a> Cache<'a> {
    pub(super) fn new(
        gctx: &'a GlobalContext,
        source: &'a SourceId,
        fetch: &GitRemote,
    ) -> Option<Self> {
        let storage = gctx.source_cache()?;
        let remote = source::identity(source)?;
        // SCP-style submodule URLs are converted to SSH for SourceId, but
        // Git interprets their paths differently. Leave them to normal fetch.
        if fetch.url() != remote {
            return None;
        }
        let git = gctx.cli_unstable().git;
        if git.is_some_and(|git| git.checkout) {
            // The CLI checkout backend may expect a full history.
            return None;
        }
        let history = if git.is_some_and(|git| git.shallow_deps) {
            "shallow"
        } else {
            "default"
        };
        Some(Self {
            storage,
            remote,
            history,
        })
    }

    fn key(&self, id: gix::ObjectId) -> LookupKey {
        source::key(
            "git-commit-v2",
            &[self.remote, &id.to_string(), self.history],
        )
    }

    pub(super) fn capture(&self, db: &GitDatabase, id: gix::ObjectId) -> CargoResult<()> {
        let key = self.key(id);
        let repo = db.repo();
        self.check_database(db)?;
        let data = encode(repo, gix_to_git2_oid(id)?)?;
        self.storage.record(key, &data);
        Ok(())
    }

    fn check_database(&self, db: &GitDatabase) -> CargoResult<()> {
        let repo = db.repo();
        ensure!(repo.is_bare() && db.path().symlink_metadata()?.is_dir());
        for file in ["alternates", "http-alternates"] {
            let path = db.path().join("objects/info").join(file);
            ensure!(
                matches!(path.symlink_metadata(), Err(err) if err.kind() == ErrorKind::NotFound)
            );
        }
        match repo.find_remote("origin") {
            Ok(remote) => ensure!(remote.url()? == self.remote),
            Err(error) if error.code() == git2::ErrorCode::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub(super) fn restore(
        &self,
        remote: &GitRemote,
        path: &Path,
        id: gix::ObjectId,
    ) -> CargoResult<Option<GitDatabase>> {
        // A second locked commit can coexist with a populated database.
        // Leave its refs, objects, config and shallow boundary alone.
        let root = path.parent().unwrap();
        fs::create_dir_all(root)?;
        ensure!(root.symlink_metadata()?.is_dir());
        let destination = match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                self.check_database(&remote.db_at(path)?)?;
                path.join(format!("cargo-snapshot-{id}"))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => path.to_owned(),
            _ => return Ok(None),
        };
        match destination.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                let db = remote.db_at(&destination)?;
                self.check_database(&db)?;
                return Ok(db.contains(id).then_some(db));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            _ => return Ok(None),
        }
        let Some(bytes) = self.storage.read(self.key(id), MAX_SNAPSHOT) else {
            return Ok(None);
        };
        let parent = destination.parent().unwrap();
        let stage = tempfile::tempdir_in(parent)?;
        {
            let repo = init(stage.path(), true)?;
            decode(&repo, gix_to_git2_oid(id)?, &bytes)?;
        }
        // The package-cache download lock covers the absence check, staging
        // and rename. A failed validation never exposes a partial repository.
        fs::rename(stage.path(), &destination)?;
        Ok(Some(remote.db_at(&destination)?))
    }
}

// Walk each tree in Git order and visit its subtrees in reverse order.
// Each record is a little-endian u32 size and the raw object. The consumer
// derives the expected type and digest from the authenticated parent.
fn encode(repo: &Repository, root: Oid) -> CargoResult<Vec<u8>> {
    let odb = repo.odb()?;
    let mut bytes = Vec::new();
    walk(repo, root, |id, kind| {
        let (size, actual) = odb.read_header(id)?;
        ensure!(kind == actual && size <= MAX_SNAPSHOT as usize);
        ensure!(bytes.len() + size + 4 <= MAX_SNAPSHOT as usize);
        let object = odb.read(id)?;
        ensure!(object.data().len() == size && Oid::hash_object(kind, object.data())? == id);
        bytes.extend_from_slice(&(size as u32).to_le_bytes());
        bytes.extend_from_slice(object.data());
        Ok(())
    })?;
    Ok(bytes)
}

fn decode(repo: &Repository, root: Oid, mut bytes: &[u8]) -> CargoResult<()> {
    let odb = repo.odb()?;
    walk(repo, root, |id, kind| {
        let mut len = [0; 4];
        bytes.read_exact(&mut len)?;
        let Some((data, rest)) = bytes.split_at_checked(u32::from_le_bytes(len) as usize) else {
            anyhow::bail!("truncated Git object");
        };
        ensure!(Oid::hash_object(kind, data)? == id);
        ensure!(odb.write(kind, data)? == id);
        bytes = rest;
        Ok(())
    })?;
    ensure!(bytes.is_empty());
    if repo.find_commit(root)?.parent_count() != 0 {
        fs::write(repo.path().join("shallow"), format!("{root}\n"))?;
    }
    repo.set_head_detached(root)?;
    Ok(())
}

fn walk(
    repo: &Repository,
    root: Oid,
    mut object: impl FnMut(Oid, ObjectType) -> CargoResult<()>,
) -> CargoResult<()> {
    object(root, ObjectType::Commit)?;
    let tree = repo.find_commit(root)?.tree_id();
    let mut modules = BTreeSet::new();
    let mut gitlinks = BTreeSet::new();
    let mut targets = BTreeSet::new();
    let mut ascii = true;
    let mut remaining = 100_000usize;
    let mut path_budget = MAX_SNAPSHOT as usize;
    let mut stack = vec![(tree, String::new())];
    while let Some((tree, prefix)) = stack.pop() {
        object(tree, ObjectType::Tree)?;
        let tree = repo.find_tree(tree)?;
        ensure!(tree.len() <= remaining);
        remaining -= tree.len();
        let mut names = BTreeSet::new();
        for entry in tree.iter() {
            let name = entry.name()?;
            ensure!(safe_component(name) && names.insert(name.to_lowercase()));
            ascii &= name.is_ascii();
            let path = format!("{prefix}{name}");
            ensure!(path.len() <= 4096 && path.len() <= path_budget);
            path_budget -= path.len();
            match entry.filemode_raw() {
                0o040000 => stack.push((entry.id(), format!("{path}/"))),
                0o160000 => {
                    gitlinks.insert(path);
                }
                0o120000 => {
                    object(entry.id(), ObjectType::Blob)?;
                    let blob = repo.find_blob(entry.id())?;
                    ensure!(blob.size() <= 4096);
                    let target = symlink_target(&path, std::str::from_utf8(blob.content())?)?;
                    ensure!(target.len() <= path_budget);
                    path_budget -= target.len();
                    targets.insert(target);
                }
                0o100644 | 0o100755 => {
                    object(entry.id(), ObjectType::Blob)?;
                    if name.eq_ignore_ascii_case(".gitmodules") {
                        ensure!(path == ".gitmodules");
                        let blob = repo.find_blob(entry.id())?;
                        ensure!(blob.size() <= 1 << 20);
                        modules = module_paths(blob.content())?;
                    }
                }
                _ => anyhow::bail!("unsupported Git tree mode"),
            }
        }
    }
    ensure!(gitlinks == modules);
    // Exact membership in the complete tree proves that every ancestor is
    // a directory and the leaf is a regular file. Never follow chains, enter
    // submodules or rely on filesystem case folding or Unicode normalization.
    if cfg!(target_vendor = "apple") && !targets.is_empty() {
        ensure!(ascii);
    }
    if !targets.is_empty() {
        let root = repo.find_tree(tree)?;
        for target in targets {
            check_link_target(&root, &target)?;
        }
    }
    Ok(())
}

fn link_component(name: &str) -> bool {
    name.is_ascii()
        && safe_component(name)
        && ![".gitmodules", ".gitattributes", ".gitignore", ".mailmap"]
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// Resolve a relative link in a Git tree. The caller must check that the
/// result names a tracked regular file in this same tree.
fn symlink_target(link: &str, mut target: &str) -> CargoResult<String> {
    ensure!(cfg!(unix) && link.len() <= 4096 && target.len() <= 4096);
    ensure!(link.split('/').all(link_component));
    let mut location = link;
    // Collapsing an internal `dir/..` could skip a symlink or submodule.
    while let Some((head, tail)) = target.split_once('/') {
        match head {
            "." => {}
            ".." => {
                location = location
                    .rsplit_once('/')
                    .ok_or_else(|| anyhow::format_err!("link outside Git tree"))?
                    .0;
            }
            _ => break,
        }
        target = tail;
    }
    ensure!(target.split('/').all(link_component));
    let prefix = &location[..location.rfind('/').map_or(0, |i| i + 1)];
    ensure!(prefix.len() + target.len() <= 4096);
    Ok(format!("{prefix}{target}"))
}

fn check_link_target(tree: &git2::Tree<'_>, target: &str) -> CargoResult<()> {
    let entry = tree.get_path(Path::new(target))?;
    ensure!(matches!(entry.filemode_raw(), 0o100644 | 0o100755));
    Ok(())
}

/// Check a compiler input against the checked-out tree too. Compilation
/// can use a pre-existing checkout without ever requesting a snapshot.
pub(crate) struct CheckoutLinks<'a> {
    root: &'a Path,
    repo: Repository,
    tree: Oid,
}

impl<'a> CheckoutLinks<'a> {
    pub(crate) fn new(root: &'a Path) -> Option<Self> {
        let repo = Repository::open(root).ok()?;
        let tree = repo.head().ok()?.peel_to_tree().ok()?.id();
        Some(Self { root, repo, tree })
    }

    pub(crate) fn open(&self, link: &Path, payload: &Path) -> Option<fs::File> {
        let relative = link.strip_prefix(self.root).ok()?;
        let target = symlink_target(relative.to_str()?, payload.to_str()?).ok()?;
        let tree = self.repo.find_tree(self.tree).ok()?;
        if tree.get_path(relative).ok()?.filemode_raw() != 0o120000 {
            return None;
        }
        check_link_target(&tree, &target).ok()?;

        // A local edit may have redirected either side of the link.
        // Check from the checkout root, including ancestors of the package.
        self.checked_path(relative)?;
        let path = self.checked_path(Path::new(&target))?;
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        fs::File::open(path).ok()
    }

    fn checked_path(&self, relative: &Path) -> Option<PathBuf> {
        let mut path = self.root.to_owned();
        for component in relative {
            if !path.symlink_metadata().ok()?.is_dir() {
                return None;
            }
            path.push(component);
        }
        Some(path)
    }
}

fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.chars().any(char::is_control)
        && !name.contains(['/', '\\', ':'])
        && !name.ends_with(['.', ' '])
        && !name.eq_ignore_ascii_case(".git")
        && !name.eq_ignore_ascii_case(".cargo-ok")
        && !name.eq_ignore_ascii_case("git~1")
        && !crate::util::restricted_names::is_windows_reserved_path(Path::new(name))
}

/// Accept only simple, relocatable submodule declarations. Leave includes,
/// commands, credentials and implementation-specific extensions to Git.
fn module_paths(bytes: &[u8]) -> CargoResult<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    let mut section = None;
    let mut urls = 0;
    for line in std::str::from_utf8(bytes)?
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(name) = line
            .strip_prefix("[submodule \"")
            .and_then(|s| s.strip_suffix("\"]"))
        {
            ensure!(section.is_none() && urls == paths.len());
            ensure!(name.split('/').all(safe_component) && !name.contains('"'));
            section = Some(name);
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| anyhow::format_err!("invalid Git submodule"))?;
        let value = value.trim();
        match key.trim() {
            "path" => {
                ensure!(section.take() == Some(value));
                ensure!(paths.insert(value.to_owned()));
            }
            "url" => {
                ensure!(paths.len() == urls + 1 && !value.contains(['@', '?', '#', '\\', '"']));
                if value.starts_with("../") || value.starts_with("./") {
                    ensure!(
                        value
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"./-_".contains(&c))
                    );
                } else {
                    let url = url::Url::parse(value)?;
                    ensure!(
                        url.scheme() == "https"
                            && url.username().is_empty()
                            && url.password().is_none()
                    );
                }
                urls += 1;
            }
            _ => anyhow::bail!("unsupported Git submodule setting"),
        }
    }
    ensure!(section.is_none() && urls == paths.len());
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_cache_rejects_unsafe_submodules() {
        for line in [
            "url = https://token@example.org/repo",
            "url = https://example.org/repo?secret",
            "url = /home/producer/repo",
            "url = file:///home/producer/repo",
            "url = ../ok\nupdate = !command",
            "url = ../ok\n[include]\npath = ../config",
        ] {
            let modules = format!("[submodule \"x\"]\npath = x\n{line}\n");
            assert!(module_paths(modules.as_bytes()).is_err());
        }
        assert!(module_paths(b"[submodule \"../x\"]\npath = ../x\nurl = ../ok").is_err());
        for name in [
            ".",
            "..",
            "a/b",
            ".GIT",
            ".cargo-ok",
            "git~1",
            r"..\x",
            "c:ads",
        ] {
            assert!(!safe_component(name), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn source_cache_rejects_redirected_checkout_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = init(root, false).unwrap();
        let sig = git2::Signature::now("author", "author@example.org").unwrap();
        fs::create_dir_all(root.join("a/pkg")).unwrap();
        fs::write(root.join("answer"), b"42").unwrap();
        let link = root.join("a/pkg/value");
        let target = Path::new("../../answer");
        std::os::unix::fs::symlink(target, &link).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("a/pkg/value")).unwrap();
        index.add_path(Path::new("answer")).unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "message", &tree, &[])
            .unwrap();
        let links = CheckoutLinks::new(root).unwrap();
        assert!(links.open(&link, target).is_some());
        fs::rename(root.join("a"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink("moved", root.join("a")).unwrap();
        assert!(links.open(&link, target).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn source_cache_resolves_relative_file_links() {
        let link = "a/b/file";
        assert_eq!(symlink_target(link, "./other").unwrap(), "a/b/other");
        assert_eq!(
            symlink_target(link, "../sibling/file").unwrap(),
            "a/sibling/file"
        );
        assert_eq!(symlink_target(link, "../../file").unwrap(), "file");
        for target in [
            "",
            "../../../escape",
            "/file",
            "C:/file",
            r"..\file",
            "a/../file",
            "a//file",
            "a/",
            "a/./file",
            "../.git/config",
            ".cargo-ok",
            "git~1/config",
            ".GitModules",
            "../.gitmodules/file",
            "file\0",
            "file\n",
            "FILE.",
            "café",
        ] {
            assert!(symlink_target(link, target).is_err(), "{target:?}");
        }
        for link in [
            ".gitmodules",
            "a/.gitmodules/b",
            ".gitattributes",
            ".git/file",
            ".cargo-ok",
        ] {
            assert!(symlink_target(link, "file").is_err(), "{link:?}");
        }
    }

    #[test]
    fn source_cache_rejects_indirect_links_on_restore() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(dir.path(), true).unwrap();
        let sig = git2::Signature::now("author", "author@example.org").unwrap();
        let odb = repo.odb().unwrap();
        for target in ["file", "first", "second", "missing", "../file", "FILE"] {
            let mut builder = repo.treebuilder(None).unwrap();
            builder
                .insert("file", repo.blob(b"payload").unwrap(), 0o100644)
                .unwrap();
            builder
                .insert("first", repo.blob(target.as_bytes()).unwrap(), 0o120000)
                .unwrap();
            if matches!(target, "file" | "second") {
                builder
                    .insert("second", repo.blob(b"first").unwrap(), 0o120000)
                    .unwrap();
            }
            let tree = repo.find_tree(builder.write().unwrap()).unwrap();
            let rev = repo
                .commit(None, &sig, &sig, "message", &tree, &[])
                .unwrap();
            assert!(encode(&repo, rev).is_err(), "{target}");

            // Simulate a producer that omits link validation. Even a complete
            // stream with the expected digest must fail before publishing HEAD.
            let mut bytes = Vec::new();
            for id in [rev, tree.id()]
                .into_iter()
                .chain(tree.iter().map(|e| e.id()))
            {
                let object = odb.read(id).unwrap();
                bytes.extend_from_slice(&(object.data().len() as u32).to_le_bytes());
                bytes.extend_from_slice(object.data());
            }
            let dst = tempfile::tempdir().unwrap();
            let restored = init(dst.path(), true).unwrap();
            assert!(decode(&restored, rev, &bytes).is_err(), "{target}");
            assert!(restored.head().is_err());
        }
    }

    #[test]
    fn source_cache_checks_every_object() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init(dir.path(), true).unwrap();
        let id = repo.blob(b"payload").unwrap();
        let commit = |mode| {
            let mut builder = repo.treebuilder(None).unwrap();
            builder.insert("file", id, mode).unwrap();
            let tree = repo.find_tree(builder.write().unwrap()).unwrap();
            let sig = git2::Signature::now("author", "author@example.org").unwrap();
            repo.commit(None, &sig, &sig, "message", &tree, &[])
                .unwrap()
        };
        assert!(encode(&repo, commit(0o120000)).is_err());
        let rev = commit(0o100644);
        let bytes = encode(&repo, rev).unwrap();
        let bad = |data: &[u8]| {
            let dir = tempfile::tempdir().unwrap();
            assert!(decode(&init(dir.path(), true).unwrap(), rev, data).is_err());
        };
        bad(&bytes[..bytes.len() - 1]);
        let mut corrupt = bytes.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        bad(&corrupt);
        let mut trailing = bytes.clone();
        trailing.push(0);
        bad(&trailing);
        bad(&u32::MAX.to_le_bytes());
    }
}
