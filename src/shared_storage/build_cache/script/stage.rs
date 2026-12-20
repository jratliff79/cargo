//! Restore only into a fresh script run. Existing output is an input to an
//! ordinary rerun and must survive a cache miss intact.

use anyhow::ensure;
use tempfile::TempDir;

use super::*;
use crate::shared_storage::store::LoadedManifest;

pub(crate) struct Staged {
    pub(crate) entry: ContentHash,
    pub(crate) bytes: u64,
    root: TempDir,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) parsed: BuildOutput,
}

// A producer records every directory. Require its exact spelling before
// materialization can create a parent implicitly. The filesystem still
// checks aliases between two declared names when we create them.
fn declared_path(path: &Path, dirs: &BTreeSet<PathBuf>) -> bool {
    relative(path)
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
        && path
            .parent()
            .is_some_and(|parent| parent.as_os_str().is_empty() || dirs.contains(parent))
}

impl Request {
    pub(crate) fn stage(
        &self,
        cmd: &ProcessBuilder,
        run: &Path,
        parse: impl Fn(&[u8]) -> CargoResult<BuildOutput>,
    ) -> CargoResult<Option<Staged>> {
        if !empty_directory(run) {
            return Ok(None);
        }
        let recipe = &self.recipe;
        let store = &recipe.cache.store;
        for candidate in store.read_index(recipe.key).candidates {
            if candidate.request != Some(self.digest)
                || !candidate.files.is_empty()
                || candidate.env.iter().any(|var| {
                    !valid_env_name(&var.name) || var.value_hash != env_digest(cmd, &var.name)
                })
            {
                continue;
            }
            let LoadedManifest::Found(_pin, manifest) =
                store.load_manifest::<Manifest>(candidate.entry)
            else {
                continue;
            };
            ensure!(
                manifest.stdout.len() + manifest.stderr.len() <= MAX_STREAM_BYTES
                    && manifest.dirs.len() + manifest.files.len() <= MAX_ENTRIES
                    && manifest
                        .dirs
                        .iter()
                        .chain(manifest.files.keys())
                        .all(|name| declared_path(name, &manifest.dirs)),
                "invalid cached script output"
            );
            let parsed = parse(manifest.stdout.as_bytes())?;
            ensure!(
                manifest.request == self.digest
                    && manifest.env == candidate.env
                    && manifest.env == environment(cmd, &parsed)
                    && manifest.watched == parsed.rerun_if_changed
                    && recipe
                        .directives(&manifest.stdout, &parsed)
                        .is_some_and(|directives| directives.stdout == manifest.stdout)
                    && recipe.portable(&manifest.stderr),
                "invalid cached script directives"
            );
            let root = tempfile::tempdir_in(recipe.out.parent().unwrap())?;
            let out = root.path().join("out");
            fs::create_dir(&out)?;
            fs::create_dir(root.path().join("run"))?;
            for dir in &manifest.dirs {
                fs::create_dir(out.join(dir))?;
            }
            let mut bytes = 0;
            for (name, file) in &manifest.files {
                let path = out.join(name);
                bytes += store.materialize_object(file, &path)?;
                let metadata = path.symlink_metadata()?;
                ensure!(
                    metadata.len() <= MAX_GENERATED_BYTES
                        && !metadata.permissions().readonly()
                        && recipe.portable(&fs::read_to_string(&path)?),
                    "unsupported generated file"
                );
            }
            // Check the actual tree as well, e.g. for aliases introduced by
            // moving a result onto a case-insensitive filesystem.
            ensure!(
                Tree::read(&out).is_some_and(|tree| tree.dirs.iter().eq(&manifest.dirs)
                    && tree.files.iter().eq(manifest.files.keys())),
                "incomplete cached script output"
            );
            if recipe.command_digest(cmd) != Some(self.digest) {
                return Ok(None);
            }
            store.touch_index(recipe.key);
            return Ok(Some(Staged {
                entry: candidate.entry,
                bytes,
                root,
                stdout: manifest.stdout,
                stderr: manifest.stderr,
                parsed,
            }));
        }
        Ok(None)
    }
}

impl Staged {
    pub(crate) fn run_dir(&self) -> PathBuf {
        self.root.path().join("run")
    }

    pub(crate) fn install(&self, out: &Path, run: &Path) -> CargoResult<()> {
        install(self.root.path(), out, run)
    }
}

// The unit writer has invalidated the old fingerprint. Preserve both empty
// directories until both replacements are ready. Any installation or rollback
// error fails the build rather than running a script on partial results.
fn install(root: &Path, out: &Path, run: &Path) -> CargoResult<()> {
    ensure!(
        empty_directory(out) && empty_directory(run),
        "script output changed during restore"
    );
    let old_out = root.join("old-out");
    let old_run = root.join("old-run");
    fs::rename(out, &old_out)?;
    if let Err(error) = fs::rename(run, &old_run) {
        fs::rename(old_out, out)?;
        return Err(error.into());
    }
    let new_out = root.join("out");
    if let Err(error) = fs::rename(&new_out, out) {
        fs::rename(old_run, run)?;
        fs::rename(old_out, out)?;
        return Err(error.into());
    }
    if let Err(error) = fs::rename(root.join("run"), run) {
        fs::rename(out, new_out)?;
        fs::rename(old_out, out)?;
        fs::rename(old_run, run)?;
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_outputs_require_declared_parent_spelling() {
        let dirs = BTreeSet::from([PathBuf::from("A"), PathBuf::from("A").join("child")]);
        assert!(declared_path(Path::new("root.rs"), &dirs));
        assert!(declared_path(&Path::new("A").join("x"), &dirs));
        assert!(declared_path(
            &Path::new("A").join("child").join("x"),
            &dirs
        ));
        assert!(!declared_path(&Path::new("a").join("y"), &dirs));
        assert!(!declared_path(
            &Path::new("A").join("missing").join("x"),
            &dirs
        ));
        for invalid in ["A//x", "A/./x", "A/../x", "A/x/"] {
            assert!(!declared_path(Path::new(invalid), &dirs), "{invalid}");
        }
    }

    #[test]
    fn failed_last_rename_restores_both_directories() {
        let parent = tempfile::tempdir().unwrap();
        let out = parent.path().join("out");
        let run = parent.path().join("run");
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::create_dir(&out).unwrap();
        fs::create_dir(&run).unwrap();
        fs::create_dir(staging.path().join("out")).unwrap();
        fs::write(staging.path().join("out/generated"), "value").unwrap();

        assert!(install(staging.path(), &out, &run).is_err());
        assert!(empty_directory(&out));
        assert!(empty_directory(&run));
        assert!(staging.path().join("out/generated").is_file());
    }
}
