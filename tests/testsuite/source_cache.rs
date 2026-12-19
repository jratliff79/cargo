//! Tests for keeping source caches in shared storage with `-Zsource-cache`.

use std::fs;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, paths, project};

/// Number of entries stored in shared storage.
fn stored_roots() -> usize {
    walkdir::WalkDir::new(paths::cargo_home().join("storage/v2/index"))
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .count()
}

fn registry_project() -> Project {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", "pub fn bar() {}")
        .publish();
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                bar = "1.0"
            "#,
        )
        .file("src/lib.rs", "extern crate bar;")
        .build()
}

/// Removes the downloaded archives and their extracted sources.
fn remove_downloads() {
    let registry = paths::cargo_home().join("registry");
    fs::remove_dir_all(registry.join("cache")).unwrap();
    fs::remove_dir_all(registry.join("src")).unwrap();
}

#[cargo_test]
fn disabled_without_unstable_flag() {
    let p = registry_project();
    p.cargo("fetch").run();
    assert!(!paths::cargo_home().join("storage").exists());
    p.cargo("fetch -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .run();
    assert_eq!(stored_roots(), 0);
}

#[cargo_test]
fn registry_downloads_are_restored() {
    let p = registry_project();
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    assert_eq!(stored_roots(), 2, "the index and the archive");

    remove_downloads();
    p.cargo("check -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stderr_does_not_contain("[DOWNLOADED] [..]")
        .with_stderr_contains("[CHECKING] bar v1.0.0")
        .run();
}

#[cargo_test]
fn registry_is_restored_offline() {
    let p = registry_project();
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();

    fs::remove_dir_all(paths::cargo_home().join("registry")).unwrap();
    p.cargo("check -Zsource-cache --offline --locked")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stderr_does_not_contain("[DOWNLOADED] [..]")
        .with_stderr_contains("[CHECKING] bar v1.0.0")
        .run();
}

#[cargo_test]
fn corrupted_storage_falls_back_to_download() {
    let p = registry_project();
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();

    remove_downloads();
    let objects = paths::cargo_home().join("storage/v2/objects");
    for entry in walkdir::WalkDir::new(objects) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() {
            // Objects are read-only, so replace them rather than writing to them.
            fs::remove_file(entry.path()).unwrap();
            fs::write(entry.path(), b"corrupted").unwrap();
        }
    }
    p.cargo("check -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stderr_contains("[DOWNLOADED] bar v1.0.0 [..]")
        .with_stderr_contains("[CHECKING] bar v1.0.0")
        .run();
}

#[cargo_test]
fn sparse_seed_survives_in_an_independent_directory() {
    let token = "synthetic-credential-should-stay-local";
    let registry = cargo_test_support::registry::RegistryBuilder::new()
        .http_index()
        .token(token.to_owned())
        .build();
    let p = registry_project();
    let shared = paths::root().join("transport");
    p.cargo("fetch -Zsource-cache")
        .env("CARGO_STORAGE_DIR", &shared)
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    registry.join();
    let home = paths::root().join("fresh-home");
    fs::create_dir(&home).unwrap();
    fs::copy(
        paths::cargo_home().join("config.toml"),
        home.join("config.toml"),
    )
    .unwrap();
    p.cargo("check --offline --locked -Zsource-cache")
        .env("CARGO_HOME", &home)
        .env("CARGO_STORAGE_DIR", &shared)
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stderr_contains("[CHECKING] bar v1.0.0")
        .run();
    for entry in walkdir::WalkDir::new(&shared) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() {
            let bytes = fs::read(entry.path()).unwrap();
            assert!(!bytes.windows(token.len()).any(|w| w == token.as_bytes()));
        }
    }
}

#[cargo_test]
fn a_different_registry_cannot_use_the_seed() {
    let p = registry_project();
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    fs::remove_dir_all(paths::cargo_home().join("registry")).unwrap();
    let path = paths::cargo_home().join("config.toml");
    let config = fs::read_to_string(&path).unwrap();
    let changed = config.replace("/registry", "/different-source");
    assert_ne!(config, changed);
    fs::write(path, changed).unwrap();
    p.cargo("check --offline --locked -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] no matching package named `bar` found")
        .run();
}

#[cargo_test]
fn an_existing_index_wins_over_an_old_snapshot() {
    let p = registry_project();
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    Package::new("bar", "1.1.0")
        .file("src/lib.rs", "pub fn updated() {}")
        .publish();
    p.cargo("update -p bar").run();
    p.cargo("fetch").run();
    p.cargo("check --offline --locked -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stderr_contains("[CHECKING] bar v1.1.0")
        .run();
}

#[cargo_test]
fn publishes_before_running_the_program() {
    let p = registry_project();
    p.change_file("src/main.rs", "fn main() {}");
    p.cargo("run -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    assert_eq!(stored_roots(), 2);
}

#[cargo_test]
fn rejects_conflicting_storage_destinations() {
    registry_project()
        .cargo("fetch -Zsource-cache")
        .env("CARGO_STORAGE_DIR", paths::root().join("tier"))
        .env("CARGO_STORAGE_ENDPOINT", paths::root().join("socket"))
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] configure only one of storage.dir and storage.endpoint")
        .run();
}

#[cargo_test]
fn index_seed_without_an_archive_cannot_supply_a_download_url() {
    let p = registry_project();
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    let home = paths::cargo_home();
    fs::remove_dir_all(home.join("registry")).unwrap();
    for file in walkdir::WalkDir::new(home.join("storage/v2/objects")) {
        let file = file.unwrap();
        if file.file_type().is_file() && fs::read(file.path()).unwrap().starts_with(&[0x1f, 0x8b]) {
            fs::remove_file(file.path()).unwrap();
        }
    }
    p.cargo("fetch -Zsource-cache --offline --locked")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_status(101)
        .with_stderr_contains("[..]registry index is missing config.json")
        .run();
    assert!(!home.join("registry/cache").exists());
}
