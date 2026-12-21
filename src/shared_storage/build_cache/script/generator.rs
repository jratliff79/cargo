//! Evidence for explicitly pinned generators that can embed checkout paths.
//! Keep workspace sources and their generated inputs independently verifiable.

use super::*;

use super::super::Diagnostics;
use crate::compiler::{BuildScriptOutputs, UnitHash};

pub(super) struct Dependencies {
    scripts: BTreeMap<ContentHash, ScriptOutput>,
    compiler: BTreeMap<ContentHash, (UnitIndex, PathBuf)>,
    runs: Vec<(UnitHash, PathBuf)>,
    outputs: Arc<std::sync::Mutex<BuildScriptOutputs>>,
    nested_plan: bool,
}

/// Absence means the generator can still replay after ordinary compilation,
/// but we cannot skip the jobs that produced its executable.
#[derive(Serialize, Deserialize)]
pub(super) struct Evidence {
    externs: Vec<(ContentHash, Vec<String>)>,
}

struct ScriptOutput {
    stdout: PathBuf,
    out: PathBuf,
}

impl Dependencies {
    pub(super) fn ready_at_planning(&self) -> bool {
        self.runs.is_empty()
    }

    pub(super) fn evidence(&self) -> Option<Evidence> {
        // An independently pruned subtree has no local diagnostic files.
        if self.nested_plan {
            return None;
        }
        for (id, dir) in &self.runs {
            if !self
                .outputs
                .lock()
                .unwrap()
                .get(*id)?
                .log_messages
                .is_empty()
                || fs::metadata(dir.join("stderr")).ok()?.len() != 0
            {
                return None;
            }
        }
        let mut externs = Vec::new();
        for (id, (_, messages)) in &self.compiler {
            match Diagnostics::read(messages)? {
                Diagnostics::Silent => {}
                Diagnostics::EmptyUnusedExterns => externs.push((*id, Vec::new())),
                Diagnostics::UnusedExterns(names) => externs.push((*id, names)),
            }
        }
        Some(Evidence { externs })
    }

    pub(super) fn reports(&self, evidence: Evidence) -> Option<Vec<(UnitIndex, Vec<String>)>> {
        evidence
            .externs
            .into_iter()
            .map(|(id, names)| {
                let (unit, _) = self.compiler.get(&id)?;
                Diagnostics::UnusedExterns(names.clone()).message().ok()?;
                Some((*unit, names))
            })
            .collect()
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
    let mut dependencies = Dependencies {
        scripts: BTreeMap::new(),
        compiler: BTreeMap::new(),
        runs: Vec::new(),
        outputs: runner.build_script_outputs.clone(),
        nested_plan: false,
    };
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
        let mut node = KeyHasher::new("generator-unit-v3");
        if runner.is_primary_package(unit) {
            node.field("primary", b"");
        }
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
        if !graph.insert(id) {
            return None;
        }
        if unit.mode.is_run_custom_build() {
            dependencies.nested_plan |= runner.planned_scripts.contains_key(unit);
            dependencies.runs.push((
                runner.get_run_build_script_metadata(unit),
                runner.files().build_script_run_dir(unit),
            ));
        } else {
            dependencies.compiler.insert(
                id,
                (
                    runner.bcx.unit_to_index[unit],
                    runner.files().message_cache_path(unit),
                ),
            );
        }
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
