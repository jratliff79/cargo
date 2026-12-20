//! Tests for keeping source caches in shared storage with `-Zsource-cache`.

use std::fs;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, basic_lib_manifest, git, paths, project};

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

fn git_app(dep: &Project) -> Project {
    project()
        .file(
            "Cargo.toml",
            &format!(
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                dep = {{ git = "{}" }}
            "#,
                dep.url()
            ),
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", dep::answer()); }"#,
        )
        .build()
}

#[cargo_test]
fn git_nested_submodules_in_an_empty_home() {
    use std::path::Path;
    let leaf = git::new("leaf", |p| {
        p.file("answer.rs", "pub fn answer() -> u8 { 42 }")
    });
    let (middle, repo) = git::new_repo("middle", |p| p.file("README", ""));
    git::add_submodule(&repo, "../leaf", Path::new("leaf"));
    git::commit(&repo);
    drop(repo);
    let (dep, repo) = git::new_repo("dep", |p| {
        p.file("Cargo.toml", &basic_lib_manifest("dep"))
            .file("src/lib.rs", r#"include!("../middle/leaf/answer.rs");"#)
    });
    git::add_submodule(&repo, "../middle", Path::new("middle"));
    git::commit(&repo);
    drop(repo);
    let p = git_app(&dep);
    let transport = paths::root().join("transport");
    p.cargo("fetch -Zsource-cache")
        .env("CARGO_STORAGE_DIR", &transport)
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    assert_eq!(stored_roots(), 3);
    for repo in [leaf, middle, dep] {
        fs::remove_dir_all(repo.root()).unwrap();
    }
    fs::remove_dir_all(paths::cargo_home().join("git")).unwrap();
    let home = paths::root().join("relocated");
    for pass in 0..2 {
        let mut run = p.cargo("run -v --locked --offline -Zsource-cache");
        run.env("CARGO_HOME", &home)
            .env("CARGO_STORAGE_DIR", &transport)
            .masquerade_as_nightly_cargo(&["source-cache"])
            .with_stdout_data("42\n");
        if pass == 1 {
            run.with_stderr_does_not_contain("[COMPILING] [..]");
        }
        run.run();
    }
}

#[cargo_test]
fn git_locked_commits_share_a_home() {
    let (dep, repo) = git::new_repo("dep", |p| {
        p.file("Cargo.toml", &basic_lib_manifest("dep"))
            .file("src/lib.rs", "pub fn answer() -> u8 { 1 }")
    });
    let p = git_app(&dep);
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    let first = p.read_file("Cargo.lock");
    dep.change_file("src/lib.rs", "pub fn answer() -> u8 { 2 }");
    git::add(&repo);
    git::commit(&repo);
    drop(repo);
    p.cargo("update -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    let second = p.read_file("Cargo.lock");
    assert_ne!(first, second);
    assert_eq!(stored_roots(), 2);
    fs::remove_dir_all(paths::cargo_home().join("git")).unwrap();
    fs::remove_dir_all(dep.root()).unwrap();
    for (lock, answer) in [(&first, "1\n"), (&second, "2\n"), (&first, "1\n")] {
        p.change_file("Cargo.lock", lock);
        p.cargo("run --locked --offline -Zsource-cache")
            .masquerade_as_nightly_cargo(&["source-cache"])
            .with_stdout_data(answer)
            .run();
    }
}

#[cargo_test]
fn git_rejects_partial_data_and_same_prefix() {
    let (dep, repo) = git::new_repo("dep", |p| {
        p.file("Cargo.toml", &basic_lib_manifest("dep"))
            .file("src/lib.rs", "pub fn answer() -> u8 { 3 }")
    });
    let p = git_app(&dep);
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    fs::remove_dir_all(paths::cargo_home().join("git")).unwrap();
    let original = p.read_file("Cargo.lock");
    let oid = repo.head().unwrap().target().unwrap().to_string();
    let mut wrong = oid.clone();
    wrong.replace_range(38.., if oid.ends_with("ff") { "00" } else { "ff" });
    p.change_file("Cargo.lock", &original.replace(&oid, &wrong));
    let offline_error = || {
        p.cargo("fetch -Zsource-cache --locked --offline")
            .masquerade_as_nightly_cargo(&["source-cache"])
            .with_status(101)
            .with_stderr_contains("[..]you are in the offline mode [..]")
            .run();
    };
    offline_error();
    p.change_file("Cargo.lock", &original);
    fs::remove_dir_all(paths::cargo_home().join("storage/v2/objects")).unwrap();
    offline_error();
    p.cargo("run -Zsource-cache --locked")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stderr_contains("[UPDATING] git repository [..]")
        .with_stdout_data("3\n")
        .run();
}

#[cargo_test]
fn git_moving_tag_is_resolved_by_cargo() {
    let (dep, repo) = git::new_repo("dep", |p| {
        p.file("Cargo.toml", &basic_lib_manifest("dep"))
            .file("src/lib.rs", "pub fn answer() -> u8 { 4 }")
    });
    git::tag(&repo, "release");
    let p = git_app(&dep);
    let manifest = p
        .read_file("Cargo.toml")
        .replace("git =", "tag = 'release', git =");
    p.change_file("Cargo.toml", &manifest);
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    fs::remove_dir_all(paths::cargo_home().join("git")).unwrap();
    dep.change_file("src/lib.rs", "pub fn answer() -> u8 { 5 }");
    git::add(&repo);
    let updated = git::commit(&repo);
    let head = repo.find_object(updated, None).unwrap();
    repo.tag("release", &head, &repo.signature().unwrap(), "moved", true)
        .unwrap();
    p.cargo("run -Zsource-cache --locked --offline")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stdout_data("4\n")
        .run();
    p.cargo("update -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    assert!(p.read_file("Cargo.lock").contains(&updated.to_string()));
    p.cargo("run -Zsource-cache --locked --offline")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stdout_data("5\n")
        .run();
}

#[cargo_test]
fn git_ignores_checkout_metadata_and_rejects_an_unexpected_origin() {
    let dep = git::new("dep", |p| {
        p.file("Cargo.toml", &basic_lib_manifest("dep"))
            .file("src/lib.rs", "pub fn answer() -> u8 { 6 }")
    });
    let p = git_app(&dep);
    p.cargo("fetch").run();
    let git = paths::cargo_home().join("git");
    let db = fs::read_dir(git.join("db"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let repo = git2::Repository::open_bare(db).unwrap();
    repo.remote("origin", "https://synthetic-token@example.org/other")
        .unwrap();
    let fetch = || {
        p.cargo("fetch --locked --offline -Zsource-cache")
            .masquerade_as_nightly_cargo(&["source-cache"])
            .run();
    };
    fetch();
    assert_eq!(stored_roots(), 0);
    repo.remote_delete("origin").unwrap();
    let checkout = walkdir::WalkDir::new(git.join("checkouts"))
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == ".cargo-ok")
        .unwrap();
    let marker = checkout.path().with_file_name("local-only");
    fs::write(&marker, "synthetic-token").unwrap();
    fetch();
    assert!(marker.exists());
    assert_eq!(stored_roots(), 1);
    for file in walkdir::WalkDir::new(paths::cargo_home().join("storage/v2"))
        .into_iter()
        .flatten()
    {
        if file.file_type().is_file() {
            let data = fs::read(file.path()).unwrap();
            let text = String::from_utf8_lossy(&data);
            assert!(!text.contains("synthetic-token"));
            assert!(!text.contains(&*paths::cargo_home().to_string_lossy()));
        }
    }
}

#[cfg(unix)]
#[cargo_test]
fn git_restores_relative_file_symlinks_offline() {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    let (dep, repo) = git::new_repo("dep", |p| {
        p.file("Cargo.toml", &basic_lib_manifest("dep"))
            .file("src/lib.rs", r#"include!("answer.rs");"#)
            .file("answer.rs", "pub fn answer() -> u8 { 42 }")
            .file("README", "tracked")
    });
    symlink("../answer.rs", dep.root().join("src/answer.rs")).unwrap();
    symlink("README", dep.root().join("COPY")).unwrap();
    git::add(&repo);
    git::commit(&repo);
    drop(repo);
    let p = git_app(&dep);
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    assert_eq!(stored_roots(), 1);

    fs::remove_dir_all(dep.root()).unwrap();
    let git = paths::cargo_home().join("git");
    fs::remove_dir_all(&git).unwrap();
    p.cargo("run --locked --offline -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_stdout_data("42\n")
        .run();

    let copy = walkdir::WalkDir::new(git.join("checkouts"))
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == "COPY")
        .unwrap();
    assert_eq!(fs::read_link(copy.path()).unwrap(), Path::new("README"));
    assert_eq!(
        fs::read_link(copy.path().with_file_name("src").join("answer.rs")).unwrap(),
        Path::new("../answer.rs")
    );
}

/// Redirect the transport locally while keeping the manifest and lockfile URL intact.
fn redirected_git_app(remote: &str) -> Project {
    let dep = git::new("dep", |p| {
        p.file("Cargo.toml", &basic_lib_manifest("dep"))
            .file("src/lib.rs", "pub fn answer() -> u8 { 42 }")
    });
    let config = paths::home().join(".gitconfig");
    git2::Config::open(&config)
        .unwrap()
        .set_str(&format!("url.{}.insteadOf", dep.url()), remote)
        .unwrap();
    let app = git_app(&dep);
    let manifest = app
        .read_file("Cargo.toml")
        .replace(dep.url().as_str(), remote);
    app.change_file("Cargo.toml", &manifest);
    app
}

fn git_ssh_snapshot(fetch_args: &str, backend: &str) {
    let remote = "ssh://git@example.invalid:2222/team/dep.git";
    let app = redirected_git_app(remote);
    app.cargo("fetch -Zsource-cache")
        .arg_line(fetch_args)
        .masquerade_as_nightly_cargo(&["source-cache", "gitoxide=fetch"])
        .env("CARGO_LOG", "git-fetch=debug")
        .with_stderr_contains(format!(r#"[..]git-fetch: backend="{backend}"[..]"#))
        .run();
    assert!(app.read_file("Cargo.lock").contains(remote));
    assert_eq!(stored_roots(), 1);
    fs::remove_dir_all(paths::cargo_home().join("git")).unwrap();

    // The full-history checkout still requires a normal Git database.
    app.cargo("fetch --locked --offline -Zsource-cache -Zgit=checkout")
        .masquerade_as_nightly_cargo(&["source-cache", "git=checkout"])
        .with_status(101)
        .with_stderr_contains("[..]you are in the offline mode[..]")
        .run();
    app.cargo("run --locked --offline -Zsource-cache")
        .arg(if backend == "gitoxide" {
            "--config=net.git-fetch-with-cli=false"
        } else {
            "-Zgitoxide=fetch"
        })
        .masquerade_as_nightly_cargo(&["source-cache", "gitoxide=fetch"])
        .with_stdout_data("42\n")
        .run();
}

#[cargo_test(requires = "git")]
fn git_ssh_snapshot_cli() {
    git_ssh_snapshot("--config=net.git-fetch-with-cli=true", "git-cli");
}

#[cargo_test]
fn git_ssh_snapshot_libgit2() {
    git_ssh_snapshot("--config=net.git-fetch-with-cli=false", "libgit2");
}

#[cargo_test]
fn git_ssh_snapshot_gitoxide() {
    git_ssh_snapshot(
        "--config=net.git-fetch-with-cli=false -Zgitoxide=fetch",
        "gitoxide",
    );
}

#[cargo_test(requires = "git")]
fn git_credentials_bypass_snapshot() {
    let app = redirected_git_app("https://synthetic-token@example.invalid/team/dep");
    app.cargo("fetch -Zsource-cache --config=net.git-fetch-with-cli=true")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .run();
    assert_eq!(stored_roots(), 0);
    app.cargo("build -Zbuild-cache")
        .arg(r#"--config=profile.dev.trim-paths="all""#)
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .with_stderr_contains("[..]reason=SourceUrl[..]")
        .run();
}

#[cfg(unix)]
#[cargo_test(requires = "git")]
fn git_authentication_failure_does_not_seed_a_snapshot() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            dep = { git = "ssh://git@example.invalid/team/dep.git", rev = "1234567890123456789012345678901234567890" }
            "#,
        )
        .file("src/lib.rs", "")
        .build();
    p.cargo("fetch -Zsource-cache --config=net.git-fetch-with-cli=true")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .env("GIT_SSH_VARIANT", "ssh")
        .env(
            "GIT_SSH_COMMAND",
            "echo 'Permission denied (publickey)' >&2; exit 1 #",
        )
        .env("CARGO_NET_RETRY", "0")
        .with_status(101)
        .with_stderr_contains("[..]Permission denied (publickey)[..]")
        .run();
    assert_eq!(stored_roots(), 0);
}
