//! Prepare a complete replacement privately. A failed stage has no effects
//! on the output directory, diagnostics or translated dep-info.

use std::fmt::Write as _;
use tempfile::TempDir;

use super::*;

pub(crate) struct Staged {
    pub(crate) entry: ContentHash,
    pub(crate) bytes: u64,
    /// Variables that the compiler reported in dep-info.
    pub(super) environment: BTreeSet<String>,
    pub(super) dir: TempDir,
    raw: PathBuf,
    message: Option<String>,
}

impl Staged {
    pub(crate) fn install(
        self,
        output: &Path,
        dep_info: &Path,
        translate: impl FnOnce(&Path, &Path) -> CargoResult<()>,
        write_companions: impl FnOnce(&Path) -> CargoResult<()>,
    ) -> CargoResult<Option<String>> {
        match dep_info.symlink_metadata() {
            Ok(meta) => anyhow::ensure!(
                meta.is_file(),
                "invalid dep-info destination: {}",
                dep_info.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let translated =
            tempfile::NamedTempFile::new_in(dep_info.parent().unwrap())?.into_temp_path();
        translate(&self.raw, &translated)?;
        write_companions(self.dir.path())?;
        // The dirty job created an empty directory. One rename installs all
        // compiler outputs. No compiler may run after this mutation fails.
        fs::remove_dir(output)?;
        fs::rename(self.dir.path(), output)?;
        translated.persist(dep_info)?;
        Ok(self.message)
    }
}

impl Request {
    pub(crate) fn stage(
        &self,
        cmd: &ProcessBuilder,
        dep_info: &Path,
    ) -> CargoResult<Restore<Staged>> {
        let Matched { entry, manifest } = match self.lookup(cmd) {
            Ok(manifest) => manifest,
            Err(reason) => return Ok(Restore::Miss(reason)),
        };
        let recipe = &self.recipe;
        anyhow::ensure!(
            recipe
                .outputs
                .iter()
                .map(|path| path.as_os_str())
                .eq(manifest.files.keys().map(|path| path.as_os_str())),
            "unexpected compiler outputs"
        );
        let dir = tempfile::tempdir_in(recipe.output.parent().unwrap())?;
        let mut bytes = 0;
        for (name, file) in &manifest.files {
            if recipe.product == Product::BuildScript {
                anyhow::ensure!(
                    file.mode.is_some_and(|mode| mode & 0o100 != 0),
                    "non-executable build script"
                );
            }
            bytes += recipe
                .cache
                .store
                .materialize_object(file, &dir.path().join(name))?;
        }
        let contents = self.dep_info(&manifest, cmd, dep_info)?;
        let raw = dir.path().join(dep_info.file_name().unwrap());
        use std::io::Write as _;
        fs::File::create_new(&raw)?.write_all(contents.as_bytes())?;
        if !self.unchanged() {
            return Ok(Restore::Miss(Miss::ChangedInputs));
        }
        recipe.cache.store.touch_index(recipe.key);
        Ok(Restore::Staged(Staged {
            entry,
            bytes,
            environment: manifest.env.iter().map(|env| env.name.clone()).collect(),
            dir,
            raw,
            message: manifest.diagnostics.message()?,
        }))
    }

    /// Reconstruct the makefile for this invocation. Never move a producer's
    /// absolute paths or environment values into another build.
    fn dep_info(
        &self,
        manifest: &Manifest,
        cmd: &ProcessBuilder,
        path: &Path,
    ) -> CargoResult<String> {
        let mut inputs = Vec::new();
        for file in &manifest.inputs {
            let InputDigest::Blake3(digest) = &file.digest else {
                anyhow::bail!("invalid source digest");
            };
            let input = match &file.path {
                RootedPath::Pkg(bytes) => {
                    let relative = Path::new(std::str::from_utf8(bytes)?);
                    anyhow::ensure!(
                        verified_input(&self.recipe.package, relative, &self.sources.files)
                            == Some(digest),
                        "unknown source"
                    );
                    let path = self.recipe.package.join(relative);
                    if self.recipe.source.is_relative() {
                        path.strip_prefix(&self.recipe.cwd)?.to_owned()
                    } else {
                        path
                    }
                }
                RootedPath::Build(bytes) => {
                    let relative = Path::new(std::str::from_utf8(bytes)?);
                    anyhow::ensure!(
                        verified_input(&self.recipe.build, relative, &self.dependencies.generated)
                            == Some(digest),
                        "unknown generated source"
                    );
                    self.recipe.build.join(relative)
                }
                // The compiler does not report these files.
                RootedPath::Ws(_) | RootedPath::BuildScriptOut { .. } => continue,
            };
            inputs.push(
                input
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid input path"))?
                    .replace(' ', "\\ "),
            );
        }
        anyhow::ensure!(!inputs.is_empty(), "missing dep-info");
        let prerequisites = inputs.join(" ");
        let mut text = String::new();
        writeln!(text, "{}: {prerequisites}\n", path.display())?;
        for name in &self.recipe.outputs {
            writeln!(
                text,
                "{}: {prerequisites}\n",
                self.recipe.output.join(name).display()
            )?;
        }
        for input in inputs {
            writeln!(text, "{input}:")?;
        }
        for var in &manifest.env {
            let name = &var.name;
            anyhow::ensure!(valid_env_name(name), "invalid variable");
            write!(text, "\n# env-dep:{name}")?;
            if let Some(value) = cmd.get_env(name) {
                let value = value
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid environment value"))?;
                write!(
                    text,
                    "={}",
                    value
                        .replace('\\', "\\\\")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r")
                )?;
            }
            text.push('\n');
        }
        Ok(text)
    }
}
