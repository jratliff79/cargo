//! Supported library cases and their rejection controls.
//!
//! | Input class | Reuse | Compile |
//! | --- | --- | --- |
//! | Registry library | Pinned source | Changed package, tool, flags or environment |
//! | Git library | Same resolved commit | Different commit or source |
//! | Path dependency | Trimmed workspace library | Untrimmed, workspace wrapper |
//! | Explicit target | Object trimming at the same source path | Changed profile or target |
//! | Transitive dependencies | Complete metadata for unlinked Rust | Changed metadata or link inputs |
//! | Build script | Same stdout and generated files | Changed directives, files or missing evidence |
//! | Build script executable | Completed Rust libraries | Changed source, artifact or toolchain |
//! | Procedural macro | Completed Rust libraries | Changed source, artifact or toolchain |
//! | Macro consumer | Same macro library and environment | Changed library or uncovered inputs |
//! | Check | Metadata-only tests and binaries | Linked applications and test harnesses |

use cargo_test_support::{Execs, Project, git, project};

use crate::prelude::*;

fn fixture(root: &str, leaf: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            mid = { path = "mid" }
            [profile.dev]
            trim-paths = "all"
            incremental = false
        "#,
        )
        .file(
            "src/main.rs",
            r#"fn main(){ println!("{} {}",mid::value(),env!("CARGO_MANIFEST_DIR")); }"#,
        )
        .file(
            "mid/Cargo.toml",
            r#"
            [package]
            name = "mid"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            leaf = { path = "../leaf" }
            [features]
            leaf-variant = ["leaf/variant"]
        "#,
        )
        .file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value() }")
        .file(
            "leaf/Cargo.toml",
            r#"
            [package]
            name = "leaf"
            version = "0.1.0"
            edition = "2021"
            [features]
            variant = []
        "#,
        )
        .file("leaf/src/lib.rs", leaf)
        .build()
}

fn check(p: &Project) -> Execs {
    let mut cmd = p.cargo("check -v -Zbuild-cache");
    cmd.masquerade_as_nightly_cargo(&["build-cache"]);
    cmd
}

const SOURCE: &str = "pub const fn value()->u32 {42}";
const LEAF: &str = "[RUNNING] [..]rustc --crate-name leaf [..]";
const MID: &str = "[RUNNING] [..]rustc --crate-name mid [..]";

#[cargo_test]
fn prefetch_starts_with_runnable_dependencies() {
    let output = check(&fixture("consumer", SOURCE))
        .env(
            "CARGO_STORAGE_DIR",
            cargo_test_support::paths::root().join("shared"),
        )
        .env("CARGO_LOG", "cargo::shared_storage=trace")
        .run();
    let log = String::from_utf8(output.stderr).unwrap();
    let lookups: Vec<_> = log
        .lines()
        .filter_map(|line| {
            line.split_once("build cache lookup target=")
                .and_then(|(_, fields)| fields.split_once(" key="))
                .map(|(name, _)| name)
        })
        .collect();
    assert_eq!(lookups, ["leaf", "mid", "app"]);
}

#[cargo_test]
fn path_and_finished_dependency_inputs() {
    check(&fixture("one", SOURCE))
        .with_stderr_contains(LEAF)
        .with_stderr_contains(MID)
        .run();
    check(&fixture("two space", SOURCE))
        .with_stderr_does_not_contain(LEAF)
        .with_stderr_does_not_contain(MID)
        .run();

    // Additional files change the package, but not this dependency's metadata.
    let extra = fixture("extra", SOURCE);
    extra.change_file("leaf/src/extra.rs", "");
    check(&extra)
        .with_stderr_contains(LEAF)
        .with_stderr_does_not_contain(MID)
        .run();

    check(&fixture("changed", "pub const fn value()->u32 {1}"))
        .with_stderr_contains(LEAF)
        .with_stderr_contains(MID)
        .run();
    check(&fixture("reverted", SOURCE))
        .with_stderr_does_not_contain(LEAF)
        .with_stderr_does_not_contain(MID)
        .run();
}

#[cargo_test]
fn incremental_session_stays_local_across_restore_edit_and_revert() {
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache -Zfine-grain-locking");
        cmd.masquerade_as_nightly_cargo(&["build-cache", "fine-grain-locking"])
            .env("CARGO_INCREMENTAL", "1");
        cmd
    };
    let writer = fixture("writer", SOURCE);
    let reader = fixture("reader", SOURCE);
    build(&writer).with_stderr_contains(LEAF).run();
    build(&reader).with_stderr_does_not_contain(LEAF).run();
    let sessions = || reader.glob("target/debug/incremental/leaf-*").count();
    assert_eq!(sessions(), 0);
    let verify = |n: u32| {
        reader
            .process(reader.bin("app"))
            .with_stdout_data(&format!("{n} [ROOT]/reader\n"))
            .run();
    };
    verify(42);
    build(&reader)
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
    reader.change_file("leaf/src/lib.rs", "pub const fn value()->u32 { 7 }");
    build(&reader).with_stderr_contains(LEAF).run();
    assert_eq!(sessions(), 1);
    verify(7);
    reader.change_file("leaf/src/lib.rs", SOURCE);
    build(&reader).with_stderr_does_not_contain(LEAF).run();
    assert_eq!(sessions(), 1);
    verify(42);
    reader.change_file("leaf/src/lib.rs", "pub const fn value()->u32 { 13 }");
    build(&reader).with_stderr_contains(LEAF).run();
    verify(13);

    let separate = fixture("separate", SOURCE);
    build(&separate)
        .env("CARGO_INCREMENTAL", "0")
        .with_stderr_contains(LEAF)
        .run();
}

#[cargo_test]
fn moved_application_keeps_its_own_paths() {
    for name in ["first", "second"] {
        let p = fixture(name, SOURCE);
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        if name == "second" {
            cmd.with_stderr_does_not_contain(LEAF);
        }
        cmd.with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("42 [ROOT]/{name}\n"))
            .run();
    }
    check(&fixture("no-trim", SOURCE))
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="none""#)
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .with_stderr_contains("[..]build cache bypass[..]reason=UntrimmedPaths[..]")
        .with_stderr_contains(LEAF)
        .run();
}

#[cargo_test]
fn unused_dependency_lint_survives_relocation() {
    for root in ["producer", "consumer"] {
        let p = fixture(root, SOURCE);
        p.change_file(
            "Cargo.toml",
            &(p.read_file("Cargo.toml") + "\n[workspace]\nmembers = ['mid', 'leaf']\n"),
        );
        p.change_file("mid/src/lib.rs", SOURCE);
        p.change_file(
            "mid/Cargo.toml",
            &(p.read_file("mid/Cargo.toml") + "\n[lints.cargo]\nunused_dependencies = 'warn'\n"),
        );
        let mut cmd = check(&p);
        cmd.arg("--all-targets").arg("-p").arg("mid");
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(
                "[RUNNING] [..]rustc --crate-name mid [..]--crate-type lib [..]",
            );
        }
        cmd.with_stderr_contains("[WARNING] unused dependency `leaf`")
            .run();
    }
}

#[cargo_test]
fn executed_script_contributes_files_and_directives() {
    let run = |root, input, directive| {
        let p = fixture(root, SOURCE);
        p.change_file(
            "leaf/build.rs",
            r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("generated"),std::env::var("INPUT").unwrap()).unwrap();
                println!("cargo:rerun-if-env-changed=INPUT");
                println!("cargo:rerun-if-env-changed=DIRECTIVE");
                println!("cargo:rustc-env=GENERATED={}", std::env::var("DIRECTIVE").unwrap());
            }
        "#,
        );
        let mut cmd = check(&p);
        cmd.env("INPUT", input)
            .env("DIRECTIVE", directive)
            .with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]");
        cmd
    };
    run("one", "a", "x").with_stderr_contains(LEAF).run();
    run("two", "a", "x")
        .with_stderr_does_not_contain(LEAF)
        .run();
    run("three", "b", "x")
        .with_stderr_contains(LEAF)
        .with_stderr_does_not_contain(MID)
        .run();
    run("four", "a", "y").with_stderr_contains(LEAF).run();
}

#[cargo_test]
fn compilation_context() {
    check(&fixture("initial", SOURCE))
        .with_stderr_contains(LEAF)
        .run();
    check(&fixture("feature", SOURCE))
        .arg("--features")
        .arg("mid/leaf-variant")
        .with_stderr_contains(LEAF)
        .run();
    for root in ["explicit", "explicit-again"] {
        let mut cmd = check(&fixture(root, SOURCE));
        cmd.arg("--target").arg(cargo_test_support::rustc_host());
        if root == "explicit" {
            cmd.with_stderr_contains(LEAF);
        } else {
            cmd.with_stderr_does_not_contain(LEAF);
        }
        cmd.run();
    }
}

fn chain(root: &str, source: &str) -> Project {
    let p = fixture(root, source);
    p.change_file(
        "upper/Cargo.toml",
        r#"
        [package]
        name = "upper"
        version = "0.1.0"
        edition = "2021"
        [dependencies]
        mid = { path = "../mid" }
    "#,
    );
    p.change_file("upper/src/lib.rs", "pub fn value()->u32 { mid::value() }");
    p.change_file(
        "Cargo.toml",
        &p.read_file("Cargo.toml").replace("mid", "upper"),
    );
    p.change_file(
        "src/main.rs",
        &p.read_file("src/main.rs").replace("mid", "upper"),
    );
    p
}

const UPPER: &str = "[RUNNING] [..]rustc --crate-name upper [..]";

#[cargo_test]
fn transitive_library_inputs() {
    check(&chain("producer", SOURCE))
        .with_stderr_contains(UPPER)
        .run();
    check(&chain("consumer", SOURCE))
        .with_stderr_does_not_contain(UPPER)
        .run();
    check(&chain("changed", "pub const fn value()->u32 {17}"))
        .with_stderr_contains(UPPER)
        .run();
}

#[cargo_test]
fn pipelined_library_with_completed_inputs() {
    for (root, leaf) in [
        ("producer", SOURCE),
        ("consumer", SOURCE),
        ("changed", "pub const fn value()->u32 {17}"),
    ] {
        let p = fixture(root, leaf);
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        if root == "producer" {
            cmd.arg("-j2").with_stderr_contains(MID);
        } else if root == "consumer" {
            cmd.arg("-j1").with_stderr_does_not_contain(MID);
        } else {
            cmd.arg("-j1").with_stderr_contains(MID);
        }
        cmd.run();
        let expected = if root == "changed" { 17 } else { 42 };
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{expected} [ROOT]/{root}\n"))
            .run();
    }
}

#[cargo_test]
fn git_library_revision() {
    let (dep, repo) = git::new_repo("repository", |p| {
        p.file(
            "Cargo.toml",
            &cargo_test_support::basic_manifest("leaf", "0.1.0"),
        )
        .file("src/lib.rs", SOURCE)
    });
    let run = |root, revision, expected| {
        let p = fixture(root, SOURCE);
        p.change_file(
            "mid/Cargo.toml",
            &format!(
                r#"
            [package]
            name = "mid"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            leaf = {{ git = "{}", rev = "{revision}" }}
        "#,
                dep.url()
            ),
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{expected} [ROOT]/{root}\n"))
            .run();
    };
    let rev = repo.head().unwrap().target().unwrap();
    run("producer", rev, 42);
    run("consumer", rev, 42);
    // A new revision matters even when its source tree is identical.
    run("new-revision", git::commit(&repo), 42);
    dep.change_file("src/lib.rs", "pub const fn value()->u32 {17}");
    git::add(&repo);
    run("changed", git::commit(&repo), 17);
}

#[cfg(unix)]
#[cargo_test]
fn git_library_with_a_relative_link() {
    use cargo_test_support::paths;
    use std::fs;
    use std::os::unix::fs::symlink;

    let (dep, repo) = git::new_repo("repository", |p| {
        p.file(
            "leaf/Cargo.toml",
            &cargo_test_support::basic_lib_manifest("leaf"),
        )
        .file("leaf/src/lib.rs", r#"include!("value.rs");"#)
        .file("answer.rs", SOURCE)
        .file("same.rs", SOURCE)
    });
    symlink("../../answer.rs", dep.root().join("leaf/src/value.rs")).unwrap();
    git::add(&repo);
    let rev = git::commit(&repo);
    let run = |root: &str, expected| {
        let p = fixture(root, SOURCE);
        p.change_file(
            "mid/Cargo.toml",
            &format!(
                r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                leaf = {{ git = "{}", rev = "{rev}" }}
                "#,
                dep.url()
            ),
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{expected} [ROOT]/{root}\n"))
            .run();
    };
    run("producer", 42);
    run("consumer", 42);
    let link = walkdir::WalkDir::new(paths::cargo_home().join("git/checkouts"))
        .into_iter()
        .flatten()
        .find(|e| e.file_name() == "value.rs")
        .unwrap()
        .into_path();
    fs::remove_file(&link).unwrap();
    symlink("../../same.rs", &link).unwrap();
    run("retargeted", 42);
    fs::write(
        link.parent().unwrap().join("../../same.rs"),
        "pub const fn value()->u32 {17}",
    )
    .unwrap();
    run("changed", 17);
}

#[cargo_test]
fn primary_compiler_override_runs_even_with_a_cached_library() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [profile.dev]
            trim-paths = "all"
            incremental = false
        "#,
        )
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .build();
    let out = p.root().with_file_name("output");
    p.cargo("check --lib -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_TARGET_DIR", &out)
        .run();
    p.cargo("fix --lib --allow-no-vcs -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_TARGET_DIR", &out)
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .with_stderr_contains("[..]build cache bypass[..]reason=Primary[..]")
        .run();
}

#[cargo_test]
fn debug_path_maps_use_local_paths_on_a_hit() {
    for root in ["producer", "consumer"] {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "local_maps"
                version = "0.1.0"
                edition = "2021"
                [profile.dev]
                trim-paths = "all"
                debug = "line-tables-only"
            "#,
            )
            .file("src/lib.rs", SOURCE)
            .file(
                "src/main.rs",
                "fn main() { println!(\"{}\", local_maps::value()); }",
            )
            .build();
        let lib = "[RUNNING] [..]rustc --crate-name local_maps [..]--crate-type lib [..]";
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(lib);
        } else {
            cmd.with_stderr_contains(lib);
        }
        cmd.run();
        let map = p
            .glob("target/debug/build/local_maps/*/out/*.rlib.trim-paths.json")
            .next()
            .unwrap()
            .unwrap();
        let map = p.read_file(map);
        let map: serde_json::Value = serde_json::from_str(&map).unwrap();
        assert_eq!(map["workspace_root"], p.root().to_str().unwrap());
        assert!(map["remaps"].as_array().unwrap().iter().any(|entry| {
            entry["from"] == "/cargo/build-dir"
                && entry["to"] == p.root().join("target").to_str().unwrap()
        }));
        p.process(p.bin("local_maps"))
            .with_stdout_data("42\n")
            .run();
        p.cargo("build -v -Zbuild-cache")
            .masquerade_as_nightly_cargo(&["build-cache"])
            .with_stderr_does_not_contain("[RUNNING] [..]")
            .run();
    }
}

#[cargo_test]
fn primary_workspace_library() {
    const APP: &str = "[RUNNING] [..]rustc --crate-name app [..]--crate-type lib [..]";
    for (root, source) in [
        ("producer", SOURCE),
        ("consumer", SOURCE),
        ("changed", "pub const fn value()->u32 {17}"),
        (
            "sensitive",
            "pub fn value()->&'static str {env!(\"CARGO_MANIFEST_DIR\")}",
        ),
        (
            "relocated",
            "pub fn value()->&'static str {env!(\"CARGO_MANIFEST_DIR\")}",
        ),
    ] {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [profile.dev]
                trim-paths = "all"
                debug = false
                incremental = false
            "#,
            )
            .file("src/lib.rs", source)
            .file("src/main.rs", r#"fn main(){println!("{}",app::value());}"#)
            .build();
        let out = p.root().with_file_name(format!("{root}-out"));
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_TARGET_DIR", &out);
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(APP);
        } else {
            cmd.with_stderr_contains(APP);
        }
        cmd.run();
        let expected = match root {
            "producer" | "consumer" => "42".to_owned(),
            "changed" => "17".to_owned(),
            _ => format!("[ROOT]/{root}"),
        };
        p.process(out.join("debug").join(p.bin("app").file_name().unwrap()))
            .with_stdout_data(&format!("{expected}\n"))
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn build_script_compilation_is_separate_from_execution() {
    const SCRIPT: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";
    for (root, offset, input) in [
        ("producer", 0, 42),
        ("consumer", 0, 17),
        ("changed", 1, 17),
        ("unknown", 0, 17),
        ("explicit", 0, 17),
        ("explicit_again", 0, 17),
        ("new_link_inputs", 0, 17),
        ("custom", 0, 17),
        ("repeated", 0, 17),
    ] {
        let p = fixture(
            root,
            r#"pub fn value()->u32 {env!("RESULT").parse().unwrap()}"#,
        );
        p.change_file(
            "leaf/build.rs",
            &format!(
                r#"
            fn main() {{
                let input = std::env::var("INPUT").unwrap().parse::<u32>().unwrap();
                println!("cargo:rustc-env=RESULT={{}}", input + {offset});
            }}
        "#
            ),
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .arg("--config")
            .arg("profile.dev.debug=false")
            .env("INPUT", input.to_string());
        if root != "unknown" {
            let id = if root == "new_link_inputs" {
                "changed"
            } else {
                "fixture"
            };
            cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", id);
        }
        if matches!(root, "custom" | "repeated") {
            cmd.env("LIBRARY_PATH", p.root().with_file_name("native"));
        }
        if root.starts_with("explicit") {
            cmd.env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER", "cc");
        }
        if matches!(root, "consumer" | "explicit_again") {
            cmd.with_stderr_does_not_contain(SCRIPT);
        } else {
            cmd.with_stderr_contains(SCRIPT);
        }
        cmd.with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]")
            .run();

        let expected = input + offset;
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{expected} [ROOT]/{root}\n"))
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn build_script_tracks_explicit_linker() {
    use std::env;

    const SCRIPT: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";
    let tools = project()
        .at("tools")
        .executable("ld.bfd", "#!/bin/sh\nexec ld \"$@\"\n")
        .build();
    let current = env::var_os("PATH").unwrap();
    let path =
        env::join_paths(std::iter::once(tools.root()).chain(env::split_paths(&current))).unwrap();
    for root in [
        "producer",
        "consumer",
        "changed",
        "again",
        "untrusted",
        "different",
    ] {
        if root == "changed" {
            // Keep the path and the user-provided link identity unchanged.
            std::fs::write(
                tools.root().join("ld.bfd"),
                "#!/bin/sh\n# updated\nexec ld \"$@\"\n",
            )
            .unwrap();
        }
        let p = fixture(root, SOURCE);
        p.change_file("leaf/build.rs", "fn main() {}");
        let mut cmd = p.cargo("build -v -Zbuild-cache --config profile.dev.debug=false");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("PATH", &path)
            .env("RUSTFLAGS", "--cfg custom -C link-arg=-fuse-ld=bfd");
        match root {
            "untrusted" => cmd.env_remove("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID"),
            "different" => cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "changed"),
            _ => cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture"),
        };
        if matches!(root, "consumer" | "again") {
            cmd.with_stderr_does_not_contain(SCRIPT);
        } else {
            cmd.with_stderr_contains(SCRIPT);
        }
        cmd.with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]")
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("42 [ROOT]/{root}\n"))
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn proc_macro_compilation_preserves_expansion() {
    for (root, offset, input) in [("producer", 0, 42), ("consumer", 0, 17), ("changed", 1, 17)] {
        let p = fixture(
            root,
            &format!(
                r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{
                let n = std::env::var("INPUT").unwrap().parse::<u32>().unwrap();
                (n + {offset}).to_string().parse().unwrap()
            }}
        "#
            ),
        );
        p.change_file(
            "leaf/Cargo.toml",
            &(p.read_file("leaf/Cargo.toml") + "\n[lib]\nproc-macro = true\n"),
        );
        p.change_file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value!() }");
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .arg("--config")
            .arg("profile.dev.debug=false")
            .env("INPUT", input.to_string());
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.with_stderr_contains(MID).run();
        let expected = input + offset;
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{expected} [ROOT]/{root}\n"))
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn macro_consumers_require_matching_binary() {
    let run = |root: &str, value: u32| {
        let p = macro_project(root, value);
        p.change_file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value!() }");
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .arg("--config")
            .arg("profile.dev.debug=false")
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(MID);
        } else {
            cmd.with_stderr_contains(MID);
        }
        cmd.run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{value} [ROOT]/{root}\n"))
            .run();
    };
    run("producer", 42);
    run("consumer", 42);
    run("changed", 17);
}

#[cargo_test]
fn object_trimming_with_explicit_target() {
    let target = cargo_test_support::rustc_host();
    let original = fixture("original", SOURCE);
    let moved = fixture("moved", SOURCE);
    for case in ["producer", "consumer", "profile", "implicit", "relocated"] {
        let (root, p) = if case == "relocated" {
            ("moved", &moved)
        } else {
            ("original", &original)
        };
        let out = p.root().with_file_name(format!("{case}-out"));
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_TARGET_DIR", &out)
            .arg("--config")
            .arg(r#"profile.dev.trim-paths="object""#)
            .arg("--config")
            .arg("profile.dev.debug=false");
        if case != "implicit" {
            cmd.arg("--target").arg(target);
        }
        if case == "profile" {
            cmd.arg("--config").arg("profile.dev.opt-level=1");
        }
        if case == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.run();
        let out = if case == "implicit" {
            out
        } else {
            out.join(target)
        };
        let bin = out.join("debug").join(p.bin("app").file_name().unwrap());
        p.process(bin)
            .with_stdout_data(&format!("42 [ROOT]/{root}\n"))
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn add_helpers(p: &Project, section: &str, value: u32) {
    p.change_file(
        "leaf/Cargo.toml",
        &(p.read_file("leaf/Cargo.toml")
            + &format!("\n[{section}]\nhelper = {{ path = \"../helper\" }}\n")),
    );
    p.change_file(
        "helper/Cargo.toml",
        r#"
        [package]
        name = "helper"
        version = "0.1.0"
        edition = "2021"
        [dependencies]
        base = { path = "../base" }
    "#,
    );
    p.change_file(
        "helper/src/lib.rs",
        "pub fn value() -> u32 { base::value() }",
    );
    p.change_file(
        "base/Cargo.toml",
        "[package]\nname = \"base\"\nversion = \"0.1.0\"\n",
    );
    p.change_file(
        "base/src/lib.rs",
        &format!("pub fn value() -> u32 {{ {value} }}"),
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn build_script_tracks_transitive_build_dependencies() {
    const SCRIPT: &str =
        "[RUNNING] [..]rustc --crate-name build_script_build [..]leaf/build.rs[..]";
    for (root, value) in [("producer", 42), ("consumer", 42), ("changed", 17)] {
        let p = fixture(
            root,
            r#"pub fn value()->u32 {env!("RESULT").parse().unwrap()}"#,
        );
        add_helpers(&p, "build-dependencies", value);
        p.change_file(
            "base/build.rs",
            r#"fn main() { println!("cargo:rustc-env=BASE={}", std::env::var("BASE").unwrap()); }"#,
        );
        p.change_file(
            "base/src/lib.rs",
            r#"pub fn value() -> u32 { env!("BASE").parse().unwrap() }"#,
        );
        p.change_file(
            "leaf/build.rs",
            r#"fn main() { println!("cargo:rustc-env=RESULT={}", helper::value()); }"#,
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.env("BASE", value.to_string());
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .arg("--config")
            .arg("profile.dev.debug=false");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(SCRIPT);
        } else {
            cmd.with_stderr_contains(SCRIPT);
        }
        cmd.with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{value} [ROOT]/{root}\n"))
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn macro_project(root: &str, value: u32) -> Project {
    let p = fixture(
        root,
        r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                helper::value().to_string().parse().unwrap()
            }
        "#,
    );
    add_helpers(&p, "dependencies", value);
    p.change_file(
        "leaf/Cargo.toml",
        &(p.read_file("leaf/Cargo.toml") + "\n[lib]\nproc-macro = true\n"),
    );
    p
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn proc_macro_tracks_transitive_dependencies() {
    for (root, value) in [("producer", 42), ("consumer", 42), ("changed", 17)] {
        let p = macro_project(root, value);
        p.change_file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value!() }");
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .arg("--config")
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .arg("profile.dev.debug=false");
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF)
                .with_stderr_does_not_contain(MID);
        } else {
            cmd.with_stderr_contains(LEAF).with_stderr_contains(MID);
        }
        cmd.run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{value} [ROOT]/{root}\n"))
            .run();
    }
}

#[cargo_test]
fn output_directory_cannot_hide_an_ambiguous_module() {
    for root in ["producer", "consumer"] {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "local"
                version = "0.1.0"
                edition = "2021"
                [lib]
                path = "lib.rs"
                [profile.dev]
                trim-paths = "all"
                incremental = false
                debug = false
            "#,
            )
            .file("lib.rs", "pub mod target;")
            .file("target.rs", "")
            .build();
        let mut cmd = p.cargo("build -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        if root == "consumer" {
            p.change_file("target/mod.rs", "");
            cmd.with_status(101)
                .with_stderr_contains("error[E0761]: file for module `target` found at both [..]");
        }
        cmd.run();
    }
}

#[cargo_test]
fn primary_library_with_internal_output_directories() {
    const LIB: &str = "[RUNNING] [..]rustc --crate-name local [..]";
    for (root, data) in [
        ("producer", "42"),
        ("consumer", "42"),
        ("changed", "17"),
        ("reads_target", "17"),
        ("changed_target", "12"),
    ] {
        let reads_target = root.ends_with("target");
        let input = if reads_target {
            "../target/value"
        } else {
            "target/value"
        };
        let file = if reads_target {
            "target/value"
        } else {
            "src/target/value"
        };
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "local"
                version = "0.1.0"
                edition = "2021"
                [profile.dev]
                trim-paths = "all"
                incremental = false
                debug = false
            "#,
            )
            .file(
                "src/lib.rs",
                &format!("pub const VALUE: &str = include_str!(\"{input}\");"),
            )
            .file(file, data)
            .build();
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_BUILD_BUILD_DIR", p.root().join("build"));
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LIB);
        } else {
            cmd.with_stderr_contains(LIB);
        }
        cmd.run();
    }
}

#[cargo_test]
fn object_trimming_with_debug_info_is_location_and_profile_specific() {
    let p = fixture("original", SOURCE);
    let moved = fixture("moved", SOURCE);
    for profile in ["dev", "release"] {
        for case in ["producer", "consumer", "changed", "moved"] {
            let project = if case == "moved" { &moved } else { &p };
            let mut cmd = project.cargo("build -v -Zbuild-cache");
            cmd.masquerade_as_nightly_cargo(&["build-cache"])
                .env(
                    "CARGO_TARGET_DIR",
                    p.root().with_file_name(format!("{profile}-{case}")),
                )
                .arg("--profile")
                .arg(profile)
                .arg("--config")
                .arg(format!(r#"profile.{profile}.trim-paths="object""#))
                .arg("--config")
                .arg(format!(
                    "profile.{profile}.debug={}",
                    if case == "changed" { 1 } else { 2 }
                ));
            if case == "consumer" {
                cmd.with_stderr_does_not_contain(LEAF);
            } else {
                cmd.with_stderr_contains(LEAF);
            }
            cmd.run();
        }
    }
}

fn check_target_linker(target: &str) {
    for (root, linker) in [
        ("producer", "first"),
        ("consumer", "first"),
        ("changed", "second"),
    ] {
        let p = fixture(root, SOURCE);
        let mut cmd = check(&p);
        cmd.arg("--target")
            .arg(target)
            .arg("--config")
            .arg(format!(r#"target.{target}.linker="{linker}""#));
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.run();
    }
}

#[cargo_test]
fn metadata_only_with_target_linker() {
    check_target_linker(cargo_test_support::rustc_host());
}

#[cargo_test]
fn metadata_only_with_cross_linker() {
    if !crate::utils::cross_compile::disabled() {
        check_target_linker(cargo_test_support::cross_compile::alternate());
    }
}

#[cargo_test]
fn application_and_harness_links_require_complete_link_inputs() {
    for root in ["producer", "consumer"] {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [profile.dev]
                trim-paths = "all"
                incremental = false
                debug = false
            "#,
            )
            .file(
                "src/main.rs",
                r#"
                fn main() { println!("local"); }
                #[test]
                fn runs() { assert!(cfg!(test)); }
            "#,
            )
            .build();
        for command in ["build", "test --bin app"] {
            p.cargo(&format!("{command} -v -Zbuild-cache"))
                .masquerade_as_nightly_cargo(&["build-cache"])
                .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
                .with_stderr_contains("[..]build cache bypass[..]reason=ExecutableLinkInputs[..]")
                .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
                .run();
        }
        p.process(p.bin("app")).with_stdout_data("local\n").run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn shared_host_dependency_feeds_script_and_macro_in_application() {
    const SCRIPT: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";
    for (root, value) in [("producer", 42), ("consumer", 42), ("changed", 17)] {
        let p = macro_project(root, value);
        p.change_file(
            "mid/Cargo.toml",
            &(p.read_file("mid/Cargo.toml")
                + r#"
            [build-dependencies]
            helper = { path = "../helper" }
        "#),
        );
        p.change_file(
            "mid/build.rs",
            r#"
            fn main() {
                println!("cargo:rustc-env=RESULT={}", helper::value());
                println!("cargo:rerun-if-changed=build.rs");
            }
        "#,
        );
        p.change_file(
            "mid/src/lib.rs",
            r#"
            pub fn value()->u32 { leaf::value!() + env!("RESULT").parse::<u32>().unwrap() }
        "#,
        );
        let build = || {
            let mut cmd = p.cargo("build -v -Zbuild-cache");
            cmd.masquerade_as_nightly_cargo(&["build-cache"])
                .arg("--config")
                .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
                .arg("profile.dev.debug=false");
            cmd
        };
        let mut cmd = build();
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(SCRIPT)
                .with_stderr_does_not_contain(LEAF)
                .with_stderr_does_not_contain(MID);
        } else {
            cmd.with_stderr_contains(SCRIPT)
                .with_stderr_contains(LEAF)
                .with_stderr_contains(MID);
        }
        cmd.with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{} [ROOT]/{root}\n", value * 2))
            .run();
        build().with_stderr_does_not_contain("[RUNNING] [..]").run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn explain_host_link_eligibility() {
    let p = macro_project("producer", 42);
    p.change_file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value!() }");
    p.cargo("build -v -Zbuild-cache --config profile.dev.debug=false")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env_remove("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID")
        .env("CARGO_LOG", "cargo::shared_storage=trace")
        .with_stderr_contains(
            "[..]build cache bypass[..]reason=HostLinkIdentity[..]package=leaf[..]",
        )
        .with_stderr_contains("[..]build cache eligible[..]key=[..]package=base[..]")
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn macro_tracks_script_outputs_below_helpers() {
    for (root, value) in [("producer", 42), ("consumer", 42), ("changed", 17)] {
        let p = macro_project(root, 42);
        p.change_file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value!() }");
        p.change_file(
            "base/build.rs",
            r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("value"), std::env::var("VALUE").unwrap()).unwrap();
            }
        "#,
        );
        p.change_file(
            "base/src/lib.rs",
            r#"pub fn value() -> u32 {
            include_str!(concat!(env!("OUT_DIR"), "/value")).parse().unwrap()
        }"#,
        );
        p.change_file(
            "helper/build.rs",
            r#"fn main(){ println!("cargo:rustc-cfg=helper"); }"#,
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache --config profile.dev.debug=false");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("VALUE", value.to_string());
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF)
                .with_stderr_does_not_contain(MID);
        } else {
            cmd.with_stderr_contains(LEAF).with_stderr_contains(MID);
        }
        cmd.with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{value} [ROOT]/{root}\n"))
            .run();
    }
}

#[cargo_test]
fn literal_generated_input_keeps_its_original_location() {
    let p = fixture("project", SOURCE);
    p.change_file(
        "leaf/build.rs",
        r#"
        fn main() {
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            std::fs::write(out.join("value.rs"), "42").unwrap();
        }
    "#,
    );
    let build = || {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    build().run();
    let original = p
        .glob("target/debug/build/leaf/*/out/value.rs")
        .next()
        .unwrap()
        .unwrap();
    p.change_file(
        "leaf/src/lib.rs",
        &format!("pub fn value()->u32 {{ include!({original:?}) }}"),
    );
    build().with_stderr_contains(LEAF).run();
    p.cargo("clean").run();
    build().with_stderr_does_not_contain(LEAF).run();

    // The next build script writes 42 under a new target directory.
    // The unchanged literal still refers to the file in the original tree.
    p.change_file(&original, "17");
    let target = p.root().join("another-target");
    build()
        .arg("--target-dir")
        .arg(&target)
        .with_stderr_contains(LEAF)
        .run();
    p.process(target.join("debug").join(p.bin("app").file_name().unwrap()))
        .with_stdout_data("17 [ROOT]/project\n")
        .run();
}

#[cargo_test]
fn declared_generated_inputs_follow_the_receiving_worktree() {
    for (root, value) in [
        ("producer", 42),
        ("consumer", 42),
        ("changed", 17),
        ("untrusted", 42),
    ] {
        let p = fixture(
            root,
            r#"pub fn value()->u32 { include!(concat!(env!("OUT_DIR"), "/value.rs")) }"#,
        );
        p.change_file(
            "Cargo.toml",
            &(p.read_file("Cargo.toml") + "\n[workspace]\nmembers = ['mid', 'leaf']\n"),
        );
        p.change_file("leaf/build.rs", r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("value.rs"), std::env::var("VALUE").unwrap()).unwrap();
                println!("cargo::rerun-if-env-changed=VALUE");
                println!("cargo::rerun-if-changed={}/src", std::env::var("CARGO_MANIFEST_DIR").unwrap());
            }
        "#);
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("VALUE", value.to_string());
        if root != "untrusted" {
            cmd.env("CARGO_STORAGE_BUILD_CACHE_GENERATED", "other,leaf");
        }
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{value} [ROOT]/{root}\n"))
            .run();
        if root == "consumer" {
            let generated = p
                .glob("target/debug/build/leaf/*/out/value.rs")
                .next()
                .unwrap()
                .unwrap();
            p.change_file(&generated, "9");
            p.cargo("build -v -Zbuild-cache")
                .masquerade_as_nightly_cargo(&["build-cache"])
                .env("VALUE", "42")
                .env("CARGO_STORAGE_BUILD_CACHE_GENERATED", "leaf")
                .with_stderr_contains(LEAF)
                .run();
            p.process(p.bin("app"))
                .with_stdout_data("9 [ROOT]/consumer\n")
                .run();
        }
    }
}

/// A check of a program doesn't link, so its generated code can move as well.
#[cargo_test]
fn check_of_a_program_with_generated_code() {
    const APP: &str = "[RUNNING] [..]rustc --crate-name app [..]";
    for (root, value) in [
        ("producer", 42),
        ("consumer", 42),
        ("changed", 17),
        ("untrusted", 42),
    ] {
        let p = fixture(root, SOURCE);
        p.change_file(
            "build.rs",
            r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("value.rs"), std::env::var("VALUE").unwrap()).unwrap();
                println!("cargo::rerun-if-env-changed=VALUE");
            }
        "#,
        );
        p.change_file(
            "src/main.rs",
            r#"
            const VALUE: u32 = include!(concat!(env!("OUT_DIR"), "/value.rs"));
            fn main() { println!("{}", VALUE + mid::value()); }
        "#,
        );
        let mut cmd = check(&p);
        cmd.env("VALUE", value.to_string());
        if root != "untrusted" {
            cmd.env("CARGO_STORAGE_BUILD_CACHE_GENERATED", "app");
        }
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(APP);
        } else {
            cmd.with_stderr_contains(APP);
        }
        cmd.run();
    }
}

#[cargo_test]
fn generated_library_reuses_metadata_and_its_own_script_inputs() {
    for root in ["producer", "consumer", "edited"] {
        let leaf = if root == "edited" {
            "pub const fn value()->u32 {17}"
        } else {
            SOURCE
        };
        let p = fixture(root, leaf);
        p.change_file(
            "Cargo.toml",
            &(p.read_file("Cargo.toml") + "\n[workspace]\nmembers = ['mid', 'leaf']\n"),
        );
        p.change_file(
            "mid/build.rs",
            r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("value.rs"), "leaf::value()").unwrap();
            }
        "#,
        );
        p.change_file(
            "mid/src/lib.rs",
            r#"pub fn value()->u32 { include!(concat!(env!("OUT_DIR"), "/value.rs")) }"#,
        );
        let mut cmd = p.cargo("build -v -j4 -Zbuild-cache -Zfine-grain-locking");
        cmd.masquerade_as_nightly_cargo(&["build-cache", "fine-grain-locking"])
            .env("CARGO_STORAGE_BUILD_CACHE_GENERATED", "mid");
        if root == "consumer" {
            cmd.with_stderr_does_not_contain(MID);
        } else {
            cmd.with_stderr_contains(MID);
        }
        cmd.run();
        let value = if root == "edited" { 17 } else { 42 };
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{value} [ROOT]/{root}\n"))
            .run();
    }
}

#[cargo_test]
fn generated_source_preserves_out_dir_and_invalidation() {
    let p = fixture(
        "project",
        r#"pub fn value()->u32 { include!(concat!(env!("OUT_DIR"), "/value.rs")) }"#,
    );
    p.change_file(
        "leaf/build.rs",
        r#"
        fn main() {
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            std::fs::write(out.join("value.rs"), std::env::var("VALUE").unwrap()).unwrap();
            println!("cargo:rerun-if-env-changed=VALUE");
        }
    "#,
    );
    let build = |value: &str| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("VALUE", value);
        cmd
    };
    build("42").with_stderr_contains(LEAF).run();
    p.cargo("clean").run();
    build("42").with_stderr_does_not_contain(LEAF).run();
    build("42")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
    build("17").with_stderr_contains(LEAF).run();
    p.process(p.bin("app"))
        .with_stdout_data("17 [ROOT]/project\n")
        .run();
    build("17")
        .arg("--target-dir")
        .arg("elsewhere")
        .with_stderr_contains(LEAF)
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn embedded_host_debug_info_is_profile_specific() {
    for profile in ["dev", "release"] {
        for role in ["producer", "consumer", "changed"] {
            let root = format!("{profile}-{role}");
            let p = macro_project(&root, 42);
            p.change_file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value!() }");
            let mut cmd = p.cargo("build -v -Zbuild-cache");
            let debug = if role == "changed" { 1 } else { 2 };
            cmd.masquerade_as_nightly_cargo(&["build-cache"])
                .arg("--profile")
                .arg(profile)
                .arg("--config")
                .arg(format!("profile.{profile}.trim-paths='all'"))
                .arg("--config")
                .arg(format!("profile.{profile}.build-override.debug={debug}"))
                .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
            if role == "consumer" {
                cmd.with_stderr_does_not_contain(LEAF)
                    .with_stderr_does_not_contain(MID);
            } else {
                cmd.with_stderr_contains(LEAF).with_stderr_contains(MID);
            }
            cmd.run();
            let bin = if profile == "dev" {
                p.bin("app")
            } else {
                p.release_bin("app")
            };
            p.process(bin)
                .with_stdout_data(&format!("42 [ROOT]/{root}\n"))
                .run();
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn macro_rechecks_indirect_outputs_and_rejects_native_directives() {
    // Rust library sources and their return value stay constant. Only
    // the script's generated tree and native link instructions vary.
    for (root, data) in [
        ("producer", "first"),
        ("consumer", "first"),
        ("edited", "second"),
        ("native", "first"),
        ("native_again", "first"),
        ("original", "first"),
    ] {
        let p = macro_project(root, 42);
        p.change_file("mid/src/lib.rs", "pub fn value()->u32 { leaf::value!() }");
        p.change_file(
            "base/build.rs",
            r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("data"), std::env::var("DATA").unwrap()).unwrap();
                if std::env::var_os("USE_NATIVE").is_some() {
                    println!("cargo::rustc-link-lib=m");
                }
            }
        "#,
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache --config profile.dev.debug=false");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("DATA", data);
        if root.starts_with("native") {
            cmd.env("USE_NATIVE", "1");
        } else {
            cmd.env_remove("USE_NATIVE");
        }
        if matches!(root, "consumer" | "original") {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("42 [ROOT]/{root}\n"))
            .run();
    }
}

#[cargo_test]
fn check_all_targets_reuses_metadata_and_rechecks_test_inputs() {
    let workspace = |dir: &str| {
        project()
            .at(dir)
            .file(
                "Cargo.toml",
                r#"
            [workspace]
            members = ["app"]
            resolver = "2"
            [profile.dev]
            trim-paths = "all"
            incremental = false
        "#,
            )
            .file(
                "app/Cargo.toml",
                r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
        "#,
            )
            .file("app/src/lib.rs", "pub fn value() -> u8 { 1 }")
            .file("app/src/main.rs", "fn main() { let _ = app::value(); }")
            .file(
                "app/examples/demo.rs",
                "fn main() { let _ = app::value(); }",
            )
            .file(
                "app/tests/it.rs",
                "#[test] fn check() { assert_eq!(app::value(), 1); }",
            )
            .file(
                "app/benches/load.rs",
                "#[test] fn bench() { assert_eq!(app::value(), 1); }",
            )
            .build()
    };
    let all = |p: &Project| {
        let mut cmd = check(p);
        cmd.args(&["--workspace", "--all-targets", "--message-format=json"])
            .env("CARGO_LOG", "cargo::build_cache_report=debug");
        cmd
    };
    let first = workspace("producer");
    all(&first)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]--test [..]")
        .run();
    let second = workspace("consumer");
    all(&second)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .with_stderr_contains(r#"[..]build-cache-summary-v1 [..]"installed":[..]"jobs":7[..]"#)
        .run();
    second
        .cargo("test -v --workspace --no-run -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name it [..]--test [..]")
        .run();
    let changed = workspace("changed");
    changed.change_file(
        "app/src/lib.rs",
        r#"#[cfg(test)] compile_error!("test input changed"); pub fn value() -> u8 { 1 }"#,
    );
    all(&changed)
        .with_status(101)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]--test [..]")
        .with_stdout_contains("[..]test input changed[..]")
        .run();
}

#[cargo_test]
fn worktree_terminal_formatting() {
    const WIDTH: &str = "__CARGO_TEST_TTY_WIDTH_DO_NOT_USE_THIS";
    check(&fixture("wide", SOURCE))
        .env(WIDTH, "236")
        .with_stderr_contains(LEAF)
        .run();
    check(&fixture("narrow", SOURCE))
        .env(WIDTH, "76")
        .with_stderr_does_not_contain(LEAF)
        .run();
    check(&fixture("pipe", SOURCE))
        .env_remove(WIDTH)
        .with_stderr_does_not_contain(LEAF)
        .run();
    check(&fixture("cfg", SOURCE))
        .env("RUSTFLAGS", "--cfg other")
        .with_stderr_contains(LEAF)
        .run();
}

#[cargo_test]
fn worktree_parent_include() {
    let make = |name: &str, contents: &str| {
        let p = fixture(
            name,
            r#"pub fn value()->u32 { include_str!("../README.md").len() as u32 }"#,
        );
        p.change_file("leaf/README.md", contents);
        p
    };
    check(&make("first", "old"))
        .with_stderr_contains(LEAF)
        .run();
    let restored = make("other path", "old");
    check(&restored).with_stderr_does_not_contain(LEAF).run();
    restored.change_file("leaf/README.md", "new bytes");
    check(&restored).with_stderr_contains(LEAF).run();
    check(&make("reverted", "old"))
        .with_stderr_does_not_contain(LEAF)
        .run();
}

#[cargo_test]
fn metadata_namespace_without_native_link_effects() {
    for root in ["seed", "copy", "native", "native2"] {
        let p = fixture(root, SOURCE);
        p.change_file(
            "leaf/Cargo.toml",
            &p.read_file("leaf/Cargo.toml")
                .replace("[package]", "[package]\nlinks='version_namespace'"),
        );
        p.change_file(
            "leaf/build.rs",
            r#"
            fn main() {
                println!("cargo:VERSION=1");
                if std::env::var_os("NATIVE").is_some() {
                    println!("cargo::rustc-link-lib=m");
                }
            }
        "#,
        );
        let mut cmd = check(&p);
        if root.starts_with("native") {
            cmd.env("NATIVE", "1");
        } else {
            cmd.env_remove("NATIVE");
        }
        if root == "copy" {
            cmd.with_stderr_does_not_contain(LEAF);
        } else {
            cmd.with_stderr_contains(LEAF);
        }
        cmd.run();
    }
}

#[cargo_test]
fn report_identifies_the_first_differing_request_component() {
    check(&fixture("old", SOURCE)).run();
    let output = check(&fixture("new", "pub const fn value()->u32 {17}"))
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .run();
    let log = String::from_utf8(output.stderr).unwrap();
    let records: Vec<serde_json::Value> = log
        .lines()
        .filter_map(|line| {
            let json = line.split_once("build-cache-unit-v1 ")?.1;
            Some(serde_json::from_str(json).unwrap())
        })
        .collect();
    let reason = |name| {
        records
            .iter()
            .find(|unit| unit["identity"]["package"] == name)
            .unwrap()["decision"]["reason"]
            .clone()
    };
    assert_eq!(reason("leaf"), "source-mismatch");
    assert_eq!(reason("mid"), "dependency-mismatch");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn incremental_build_script_reuses_only_the_finished_binary() {
    const SCRIPT: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache --config profile.dev.debug=false");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        cmd
    };
    for root in ["seed", "other"] {
        let p = fixture(
            root,
            r#"pub fn value()->u32 { env!("VALUE").parse().unwrap() }"#,
        );
        p.change_file(
            "leaf/build.rs",
            r#"fn main(){ println!("cargo::rustc-env=VALUE=42"); }"#,
        );
        if root == "seed" {
            build(&p).with_stderr_contains(SCRIPT).run();
            continue;
        }
        build(&p)
            .with_stderr_does_not_contain(SCRIPT)
            .with_stderr_contains("[RUNNING] [..]/out/build_script_build[..]")
            .run();
        assert_eq!(
            p.glob("target/debug/incremental/build_script_build-*")
                .count(),
            0
        );
        p.process(p.bin("app"))
            .with_stdout_data("42 [ROOT]/other\n")
            .run();
        p.change_file(
            "leaf/build.rs",
            r#"fn main(){ println!("cargo::rustc-env=VALUE=17"); }"#,
        );
        build(&p).with_stderr_contains(SCRIPT).run();
        p.process(p.bin("app"))
            .with_stdout_data("17 [ROOT]/other\n")
            .run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn cancelled_parent_is_rechecked_after_local_restore() {
    let make = |root| {
        let p = fixture(
            root,
            r#"pub fn value()->u32 { include_str!("empty/../data").len() as u32 }"#,
        );
        p.change_file("leaf/src/data", "original");
        std::fs::create_dir(p.root().join("leaf/src/empty")).unwrap();
        p
    };
    check(&make("seed")).with_stderr_contains(LEAF).run();
    for root in ["removed", "redirected"] {
        let p = make(root);
        check(&p).with_stderr_does_not_contain(LEAF).run();
        let empty = p.root().join("leaf/src/empty");
        std::fs::remove_dir(&empty).unwrap();
        if root == "redirected" {
            std::os::unix::fs::symlink(p.root().join("leaf/src"), &empty).unwrap();
        }
        check(&p).with_status(101).with_stderr_contains(LEAF).run();
    }
}
