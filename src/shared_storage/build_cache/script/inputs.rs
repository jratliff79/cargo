//! Bound the generator's reads before execution. Watches only describe when
//! to rerun the script locally and cannot grant additional read authority.

use super::*;

pub(super) fn hash_tree(
    root: &Path,
    hash: &mut KeyHasher,
    digest: &mut impl FnMut(&Path) -> Option<ContentHash>,
    remaining: &mut usize,
) -> Option<()> {
    let tree = Tree::read(root)?;
    *remaining = remaining.checked_sub(tree.dirs.len() + tree.files.len())?;
    hash.field("input-tree", b"");
    for path in tree.dirs {
        hash.field("input-dir", path.as_os_str().as_encoded_bytes());
    }
    for path in tree.files {
        hash.hash_field(
            "input-member",
            path.as_os_str().as_encoded_bytes(),
            digest(&root.join(&path))?,
        );
    }
    Some(())
}

pub(super) struct Directives {
    pub(super) stdout: String,
    pub(super) watched: Vec<PathBuf>,
}

impl Recipe {
    pub(super) fn hash_inputs(
        &self,
        hash: &mut KeyHasher,
        digest: &mut impl FnMut(&Path) -> Option<ContentHash>,
    ) -> Option<()> {
        if !self.inputs.is_empty() && !plain_path(&self.package) {
            return None;
        }
        let mut remaining = MAX_ENTRIES;
        for input in &self.inputs {
            // WalkDir skips ancestors above its root. Check those too, even
            // for a single file whose parent could redirect outside the tree.
            if !plain_path(input) {
                return None;
            }
            let metadata = input.symlink_metadata().ok()?;
            remaining = remaining.checked_sub(1)?;
            if metadata.is_file() {
                hash.hash_field("input-file", b"", digest(input)?);
            } else {
                hash_tree(input, hash, digest, &mut remaining)?;
            }
        }
        Some(())
    }

    // Store workspace watches relative to the package, which is how Cargo
    // resolves them for local freshness. Leave pinned external paths intact.
    fn watch(&self, path: &Path) -> Option<PathBuf> {
        if relative(path) {
            return Some(path.to_owned());
        }
        if path
            .components()
            .any(|component| matches!(component, Component::Normal(name) if !valid_component(name)))
        {
            return None;
        }
        if self.inputs.is_empty() {
            return None;
        }
        let original = self.package.join(path);
        let resolved = paths::normalize_path(&original);
        if !resolved.starts_with(&self.package)
            && !self.inputs.iter().any(|root| resolved.starts_with(root))
        {
            return None;
        }
        // Keep parent traversal within the workspace. Verify directories
        // cancelled by `..` as well, since they could redirect the watch.
        if path.components().any(|c| c == Component::ParentDir) {
            let mut cursor = self.workspace.clone();
            for part in original.strip_prefix(&self.workspace).ok()?.components() {
                if part == Component::ParentDir {
                    if cursor == self.workspace {
                        return None;
                    }
                    // Package ancestors were verified with the input tree.
                    if !self.package.starts_with(&cursor)
                        && (!plain_path(&cursor) || !cursor.symlink_metadata().ok()?.is_dir())
                    {
                        return None;
                    }
                    cursor.pop();
                } else {
                    cursor.push(part);
                }
            }
            if cursor != resolved {
                return None;
            }
        }
        if let Ok(local) = resolved.strip_prefix(&self.package) {
            return relative(local).then(|| local.to_owned());
        }
        let Ok(local) = resolved.strip_prefix(&self.workspace) else {
            return Some(resolved);
        };
        let mut watch = PathBuf::new();
        for _ in self
            .package
            .strip_prefix(&self.workspace)
            .ok()?
            .components()
        {
            watch.push("..");
        }
        watch.push(local);
        Some(watch)
    }

    pub(super) fn directives(&self, stdout: &str, parsed: &BuildOutput) -> Option<Directives> {
        if parsed.rerun_if_changed.is_empty()
            || parsed
                .rerun_if_env_changed
                .iter()
                .any(|name| !valid_env_name(name) || location_specific(name))
        {
            return None;
        }
        let mut portable = String::with_capacity(stdout.len());
        let mut watched = Vec::new();
        let mut paths = parsed.rerun_if_changed.iter();
        for line in stdout.split_inclusive('\n') {
            let (key, value) = line.split_once('=')?;
            let directive = key
                .strip_prefix("cargo::")
                .or_else(|| key.strip_prefix("cargo:"))?;
            match directive {
                "rerun-if-changed" => {}
                "rerun-if-env-changed"
                | "rustc-env"
                | "rustc-cfg"
                | "rustc-check-cfg"
                | "warning" => {
                    portable.push_str(line);
                    continue;
                }
                _ => return None,
            }
            let path = paths.next()?;
            let original = path.to_str()?;
            if original != value.trim_end() {
                return None;
            }
            let watch = self.watch(path)?;
            portable.push_str(key);
            portable.push('=');
            portable.push_str(watch.to_str()?);
            portable.push_str(&value[original.len()..]);
            if portable.len() > MAX_STREAM_BYTES {
                return None;
            }
            watched.push(watch);
        }
        if paths.next().is_some() || !self.portable(&portable) {
            return None;
        }
        Some(Directives {
            stdout: portable,
            watched,
        })
    }
}

fn plain_path(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| !s.contains(['\n', '\r', '\0']))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
        && path.components().all(|part| match part {
            Component::Normal(name) => valid_component(name),
            Component::ParentDir | Component::CurDir => false,
            _ => true,
        })
        && path
            .ancestors()
            .skip(1)
            .all(|dir| dir.symlink_metadata().is_ok_and(|m| m.is_dir()))
}
