//! Resolve an explicit destination before scheduling any provider work.
//!
//! Cargo merges config lists across files. Check the origin of every
//! argument, even when the executable and provider name are trusted.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, ensure};

use crate::config::{Definition, Scope, Value};
use crate::{CargoResult, GlobalContext};

pub(crate) enum Destination {
    Directory(PathBuf),
    Service {
        endpoint: PathBuf,
        command: Option<Command>,
    },
}

fn trusted(gctx: &GlobalContext, definition: &Definition) -> bool {
    match definition.scope() {
        Scope::Environment | Scope::Cli => true,
        Scope::Path => definition.origin().as_path().is_some_and(|path| {
            path.parent() == Some(gctx.cargo_home().as_path_unlocked())
                && matches!(
                    path.file_name().and_then(|s| s.to_str()),
                    Some("config" | "config.toml")
                )
        }),
        _ => false,
    }
}

fn setting(gctx: &GlobalContext, key: &[&str]) -> CargoResult<Option<String>> {
    let Some(value) = gctx.get_string(key)? else {
        return Ok(None);
    };
    ensure!(
        trusted(gctx, &value.definition),
        "{} must be configured by the user",
        key.join(".")
    );
    Ok(Some(value.val))
}

/// A script or macro may link native inputs that rustc does not list in
/// dep-info. Only the user can vouch for their immutable environment.
pub(crate) fn host_link_id(gctx: &GlobalContext) -> CargoResult<Option<String>> {
    identity(gctx, "build-cache-host-link-id")
}

/// A macro can read inputs that never appear in compiler dep-info.
pub(crate) fn macro_id(gctx: &GlobalContext) -> CargoResult<Option<String>> {
    identity(gctx, "build-cache-macro-id")
}

/// Workspace names are intentionally separate from audited registry trees.
/// A registry package shadowing a member name must never inherit its grant.
#[derive(Default)]
pub(crate) struct GeneratedPackages {
    pub(crate) workspace: std::collections::BTreeSet<String>,
    pub(crate) registry: std::collections::BTreeSet<(String, super::ContentHash)>,
}

pub(crate) fn generated_packages(gctx: &GlobalContext) -> CargoResult<GeneratedPackages> {
    let mut packages = GeneratedPackages::default();
    if let Some(names) = setting(gctx, &["storage", "build-cache-generated"])? {
        for grant in names.split(',').map(str::trim) {
            let (name, pin) = grant
                .split_once('@')
                .map_or((grant, None), |(name, pin)| (name, Some(pin)));
            ensure!(
                !name.is_empty(),
                "storage.build-cache-generated requires package names"
            );
            if let Some(pin) = pin {
                cargo_util_schemas::manifest::PackageName::new(name)?;
                packages
                    .registry
                    .insert((name.to_owned(), super::ContentHash::from_hex(pin)?));
            } else {
                packages.workspace.insert(name.to_owned());
            }
        }
    }
    Ok(packages)
}

fn identity(gctx: &GlobalContext, key: &str) -> CargoResult<Option<String>> {
    let id = setting(gctx, &["storage", key])?;
    ensure!(
        id.as_ref().is_none_or(|value| !value.trim().is_empty()),
        "storage.{key} cannot be empty"
    );
    Ok(id)
}

fn path(gctx: &GlobalContext, key: &[&str]) -> CargoResult<Option<PathBuf>> {
    let Some(value) = setting(gctx, key)? else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    ensure!(
        path.is_absolute(),
        "{} needs an absolute path",
        key.join(".")
    );
    Ok(Some(path))
}

/// A project cannot change how long a caller waits for a storage service.
pub(super) fn timeout(
    gctx: &GlobalContext,
    key: &str,
    default: Duration,
    maximum_ms: u32,
) -> CargoResult<Duration> {
    let Some(ms) = gctx.get::<Option<Value<u32>>>(["storage", key])? else {
        return Ok(default);
    };
    ensure!(
        trusted(gctx, &ms.definition),
        "storage.{key} must be configured by the user"
    );
    ensure!(
        (1..=maximum_ms).contains(&ms.val),
        "storage.{key} must be between 1 and {maximum_ms} milliseconds"
    );
    Ok(Duration::from_millis(ms.val.into()))
}

/// A workspace cannot force callers to wait for a remote publication.
pub(crate) fn publication_wait(gctx: &GlobalContext) -> CargoResult<Option<std::time::Duration>> {
    let Some(seconds) = gctx.get::<Option<Value<u32>>>(["storage", "build-cache-wait"])? else {
        return Ok(None);
    };
    ensure!(
        trusted(gctx, &seconds.definition),
        "storage.build-cache-wait must be configured by the user"
    );
    ensure!(
        (1..=300).contains(&seconds.val),
        "storage.build-cache-wait must be between 1 and 300 seconds"
    );
    Ok(Some(std::time::Duration::from_secs(seconds.val.into())))
}

fn command(gctx: &GlobalContext, name: &str) -> CargoResult<Option<Command>> {
    let Some(args) =
        gctx.get::<Option<Vec<Value<String>>>>(["storage", "providers", name, "command"])?
    else {
        return Ok(None);
    };
    ensure!(
        args.iter()
            .all(|arg| trusted(gctx, &arg.definition)
                && arg.definition.scope() != Scope::Environment),
        "storage provider command must be configured by the user in a file or on the command line"
    );
    let Some((program, args)) = args.split_first() else {
        bail!("empty storage provider command")
    };
    let program = PathBuf::from(&program.val);
    ensure!(
        program.is_absolute(),
        "storage provider command needs an absolute path"
    );
    let mut command = Command::new(program);
    command.args(args.iter().map(|arg| &arg.val));
    Ok(Some(command))
}

impl Destination {
    pub(crate) fn configured(gctx: &GlobalContext) -> CargoResult<Option<Self>> {
        let dir = path(gctx, &["storage", "dir"])?;
        let endpoint = path(gctx, &["storage", "endpoint"])?;
        let provider = setting(gctx, &["storage", "provider"])?;
        let Some(name) = provider else {
            return Ok(match (dir, endpoint) {
                (Some(_), Some(_)) => {
                    bail!("configure only one of storage.dir and storage.endpoint")
                }
                (Some(dir), None) => Some(Destination::Directory(dir)),
                (None, Some(endpoint)) => Some(Destination::Service {
                    endpoint,
                    command: None,
                }),
                (None, None) => None,
            });
        };
        ensure!(
            dir.is_none() && endpoint.is_none(),
            "storage.provider conflicts with storage.dir and storage.endpoint"
        );
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid storage provider name"
        );
        let dir = path(gctx, &["storage", "providers", &name, "dir"])?;
        let endpoint = path(gctx, &["storage", "providers", &name, "endpoint"])?;
        let command = command(gctx, &name)?;
        match (dir, endpoint, command) {
            (Some(dir), None, None) => Ok(Some(Destination::Directory(dir))),
            (None, Some(endpoint), command) => Ok(Some(Destination::Service { endpoint, command })),
            _ => bail!(
                "storage provider `{name}` needs either a directory or an endpoint with an optional command"
            ),
        }
    }
}

pub(crate) fn history_settings(
    gctx: &GlobalContext,
) -> CargoResult<Option<super::super::analysis::Settings>> {
    let Some(enabled) = gctx.get::<Option<Value<bool>>>(["storage", "history"])? else {
        return Ok(None);
    };
    if !enabled.val {
        return Ok(None);
    }
    ensure!(
        trusted(gctx, &enabled.definition),
        "storage.history must be configured by the user"
    );
    fn limit(gctx: &GlobalContext, key: &str, default: u32) -> CargoResult<u32> {
        let Some(value) = gctx.get::<Option<Value<u32>>>(["storage", key])? else {
            return Ok(default);
        };
        ensure!(
            trusted(gctx, &value.definition) && value.val > 0,
            "storage.{key} must be a positive integer configured by the user"
        );
        Ok(value.val)
    }
    Ok(Some(super::super::analysis::Settings {
        project: history_project(gctx)?,
        days: limit(gctx, "history-max-days", 30)?,
        mib: limit(gctx, "history-max-mib", 128)?,
    }))
}

pub(crate) fn history_project(gctx: &GlobalContext) -> CargoResult<Option<String>> {
    let project = setting(gctx, &["storage", "history-project"])?;
    if let Some(name) = &project {
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
            "storage.history-project must be a short project name"
        );
    }
    Ok(project)
}
