use std::path::Path;

use cargo_util_terminal::report::AnnotationKind;
use cargo_util_terminal::report::Group;
use cargo_util_terminal::report::Level;
use cargo_util_terminal::report::Origin;
use cargo_util_terminal::report::Snippet;
use tracing::instrument;

use crate::CargoResult;
use crate::GlobalContext;
use crate::diagnostics::ScopedDiagnosticStats;
use crate::diagnostics::get_key_value_span;
use crate::diagnostics::workspace_rel_path;
use crate::workspace::MaybePackage;
use crate::workspace::Workspace;

/// Reports a `workspace.build-cache` table that is ignored without `-Zbuild-cache`.
#[instrument(skip_all)]
pub(crate) fn diagnose_workspace(
    ws: &Workspace<'_>,
    maybe_pkg: &MaybePackage,
    path: &Path,
    pkg_stats: &mut ScopedDiagnosticStats<'_>,
    gctx: &GlobalContext,
) -> CargoResult<()> {
    if gctx.cli_unstable().build_cache || maybe_pkg.build_cache().is_none() {
        return Ok(());
    }
    let manifest_path = workspace_rel_path(ws, path);
    let group = Group::with_title(Level::WARNING.primary_title("ignoring `workspace.build-cache`"));
    let group = if let Some(contents) = maybe_pkg.contents()
        && let Some(document) = maybe_pkg.document()
        && let Some(span) = get_key_value_span(document, &["workspace", "build-cache"])
    {
        group.element(
            Snippet::source(contents)
                .path(&manifest_path)
                .annotation(AnnotationKind::Primary.span(span.key)),
        )
    } else {
        group.element(Origin::path(&manifest_path))
    };
    let group = group.element(Level::HELP.message("pass `-Zbuild-cache` to enable it"));
    pkg_stats.record_warning();
    gctx.shell().print_report(&[group], false)?;
    Ok(())
}
