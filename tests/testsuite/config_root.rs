//! Tests for the `root` config field.

use cargo_test_support::paths;
use cargo_test_support::str;

use super::config::GlobalContextBuilder;
use super::config::assert_error;
use super::config::write_config_at;
use crate::prelude::*;
use crate::utils::cargo_process;

/// Writes one config file per level, from the user's home to a nested checkout.
fn write_hierarchy(nested: &str) {
    write_config_at(
        "home/.cargo/config.toml",
        "
        home = 'home'
        nearest = 'home'
        list = ['home']
        ",
    );
    write_config_at(
        "outer/.cargo/config.toml",
        "
        outer = 'outer'
        nearest = 'outer'
        list = ['outer']
        ",
    );
    write_config_at("outer/nested/.cargo/config.toml", nested);
}

const NESTED_ROOT: &str = "
    root = true
    nearest = 'nested'
    list = ['nested']
";

#[cargo_test]
fn stops_at_root_and_keeps_cargo_home() {
    write_hierarchy(NESTED_ROOT);
    let gctx = GlobalContextBuilder::new()
        .cwd("outer/nested/member")
        .unstable_flag("config-root")
        .build();
    assert_eq!(gctx.get::<String>(["nearest"]).unwrap(), "nested");
    assert_eq!(gctx.get::<String>(["home"]).unwrap(), "home");
    assert_eq!(gctx.get::<Option<String>>(["outer"]).unwrap(), None);
    assert_eq!(
        gctx.get::<Vec<String>>(["list"]).unwrap(),
        ["home", "nested"]
    );
}

#[cargo_test]
fn ignored_without_the_flag() {
    write_hierarchy(NESTED_ROOT);
    let gctx = GlobalContextBuilder::new().cwd("outer/nested").build();
    assert_eq!(
        gctx.get::<Vec<String>>(["list"]).unwrap(),
        ["home", "outer", "nested"]
    );
}

#[cargo_test]
fn enabled_from_environment() {
    write_hierarchy(NESTED_ROOT);
    let gctx = GlobalContextBuilder::new()
        .cwd("outer/nested")
        .nightly_features_allowed(true)
        .env("CARGO_UNSTABLE_CONFIG_ROOT", "true")
        .build();
    assert_eq!(
        gctx.get::<Vec<String>>(["list"]).unwrap(),
        ["home", "nested"]
    );
}

#[cargo_test]
fn false_continues_the_search() {
    write_hierarchy("root = false\nlist = ['nested']");
    let gctx = GlobalContextBuilder::new()
        .cwd("outer/nested")
        .unstable_flag("config-root")
        .build();
    assert_eq!(
        gctx.get::<Vec<String>>(["list"]).unwrap(),
        ["home", "outer", "nested"]
    );
}

#[cargo_test]
fn included_file_does_not_stop_the_search() {
    write_hierarchy("include = ['shared.toml']\nlist = ['nested']");
    write_config_at("outer/nested/.cargo/shared.toml", "root = true");
    let gctx = GlobalContextBuilder::new()
        .cwd("outer/nested")
        .unstable_flag("config-root")
        .build();
    assert_eq!(
        gctx.get::<Vec<String>>(["list"]).unwrap(),
        ["home", "outer", "nested"]
    );
}

#[cargo_test]
fn rejects_other_types() {
    write_hierarchy("root = 'nested'");
    let error = GlobalContextBuilder::new()
        .cwd("outer/nested")
        .unstable_flag("config-root")
        .build_err()
        .unwrap_err();
    assert_error(
        error,
        str![[r#"
could not load Cargo configuration

Caused by:
  error in [ROOT]/outer/nested/.cargo/config.toml: `root` expected true/false, but found a string
"#]],
    );
}

#[cargo_test]
fn unmerged_config_omits_enclosing_files() {
    write_hierarchy(NESTED_ROOT);
    cargo_process("config get list --merged=no -Zunstable-options -Zconfig-root")
        .cwd(paths::root().join("outer/nested"))
        .masquerade_as_nightly_cargo(&["cargo-config", "config-root"])
        .with_stdout_data(str![[r##"
# [ROOT]/outer/nested/.cargo/config.toml
list = ["nested"]

# [ROOT]/home/.cargo/config.toml
list = ["home"]


"##]])
        .run();
}
