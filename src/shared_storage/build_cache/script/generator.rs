//! Evidence for explicitly pinned generators that can embed checkout paths.
//! Keep workspace sources and their generated inputs independently verifiable.

use super::*;

#[derive(Default)]
pub(super) struct Dependencies {
    scripts: BTreeMap<ContentHash, ScriptOutput>,
}

struct ScriptOutput {
    stdout: PathBuf,
    out: PathBuf,
}

impl Dependencies {
    pub(super) fn ready_at_planning(&self) -> bool {
        self.scripts.is_empty()
    }

    // Bind generated inputs from workspace build dependencies independently
    // of their sources. Rerun directives are local freshness predicates.
    pub(super) fn hash_outputs(
        &self,
        hash: &mut KeyHasher,
        digest: &mut impl FnMut(&Path) -> Option<ContentHash>,
    ) -> Option<()> {
        let mut remaining = MAX_ENTRIES;
        for (id, script) in &self.scripts {
            hash.hash_field("dependency-script", b"", *id);
            if script.stdout.symlink_metadata().ok()?.len() > MAX_STREAM_BYTES as u64 {
                return None;
            }
            for line in fs::read_to_string(&script.stdout).ok()?.lines() {
                let Some(line) = line.trim().strip_prefix("cargo:") else {
                    continue;
                };
                let line = line.strip_prefix(':').unwrap_or(line);
                if !line.starts_with("rerun-if-changed=")
                    && !line.starts_with("rerun-if-env-changed=")
                {
                    hash.str_field("directive", line);
                }
            }
            inputs::hash_tree(&script.out, hash, digest, &mut remaining)?;
        }
        Some(())
    }
}

// A generator identity covers the immutable toolchain and dependency
// closure. Check editable sources independently, including path dependencies
// reached through other generators, proc macros and patched dependencies.
pub(super) fn bind_dependencies(
    runner: &BuildRunner<'_, '_>,
    script: &Unit,
    inputs: &mut BTreeSet<PathBuf>,
    key: &mut KeyHasher,
) -> Option<Dependencies> {
    let workspace = runner.bcx.ws;
    if workspace.requested_lockfile_path().is_some() {
        return None;
    }
    inputs.insert(PathBuf::from("Cargo.toml"));
    inputs.insert(PathBuf::from("Cargo.lock"));
    let mut dependencies = Dependencies::default();
    let mut graph = BTreeSet::new();
    let mut pending = vec![script];
    let mut visited = BTreeSet::new();
    while let Some(unit) = pending.pop() {
        if !visited.insert(runner.bcx.unit_to_index[unit]) {
            continue;
        }
        if unit.artifact.is_true() {
            return None;
        }
        let mut node = KeyHasher::new("generator-unit-v2");
        node.str_field("unit", &runner.files().metadata(unit).unit_id().to_string());
        node.str_field("package", unit.pkg.name().as_str());
        node.str_field("version", &unit.pkg.version().to_string());
        for feature in &unit.features {
            node.str_field("feature", feature.as_str());
        }
        for flag in &*unit.rustflags {
            node.str_field("rustflag", flag);
        }
        for flag in runner.bcx.extra_args_for(unit).into_iter().flatten() {
            node.str_field("extra", flag);
        }
        // Include actual edges, not just the set of reachable nodes.
        // An alias or reassignment can change generated code with the
        // same versions, features and set of units.
        for edge in runner.unit_deps(unit) {
            node.str_field(
                "edge",
                &runner.files().metadata(&edge.unit).unit_id().to_string(),
            );
            node.str_field("alias", edge.extern_crate_name.as_str());
        }
        if let Some(checksum) = unit.pkg.summary().checksum() {
            node.str_field("checksum", checksum);
        }
        let id = node.finish_hash();
        graph.insert(id);
        if unit.pkg.package_id() != script.pkg.package_id()
            && unit.pkg.package_id().source_id().is_path()
        {
            let relative = unit.pkg.root().strip_prefix(workspace.root()).ok()?;
            inputs.insert(relative.to_owned());
            if unit.mode.is_run_custom_build() {
                let output = ScriptOutput {
                    stdout: runner.files().build_script_run_dir(unit).join("stdout"),
                    out: runner.files().out_dir(unit),
                };
                if dependencies.scripts.insert(id, output).is_some() {
                    return None;
                }
            }
        }
        pending.extend(runner.unit_deps(unit).iter().map(|dep| &dep.unit));
    }
    for id in graph {
        key.hash_field("dependency", b"", id);
    }
    Some(dependencies)
}
