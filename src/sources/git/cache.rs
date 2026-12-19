//! A source snapshot contains precisely the commit, trees and blobs needed
//! for one checkout. It carries no refs, parent history, repository config,
//! hooks, alternates, checkout paths or untracked files. Gitlinks are part of
//! the tree hash. Cargo resolves each of them through its normal submodule
//! machinery, which independently requests the pinned child revision.

use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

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
    identity: &'a str,
    remote: &'a str,
    history: &'static str,
}

impl<'a> Cache<'a> {
    pub(super) fn new(gctx: &'a GlobalContext, source: &'a SourceId) -> Option<Self> {
        let storage = gctx.source_cache()?;
        let identity = source::identity(source)?;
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
            identity,
            remote: source.url().as_str(),
            history,
        })
    }

    fn key(&self, id: gix::ObjectId) -> LookupKey {
        source::key(
            "git-commit",
            &[self.identity, &id.to_string(), self.history],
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
    let mut links = BTreeSet::new();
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
            let path = format!("{prefix}{name}");
            ensure!(path.len() <= 4096 && path.len() <= path_budget);
            path_budget -= path.len();
            match entry.filemode_raw() {
                0o040000 => stack.push((entry.id(), format!("{path}/"))),
                0o160000 => {
                    links.insert(path);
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
                // In particular, do not materialize symlinks from a snapshot.
                _ => anyhow::bail!("unsupported Git tree mode"),
            }
        }
    }
    ensure!(links == modules);
    Ok(())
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
