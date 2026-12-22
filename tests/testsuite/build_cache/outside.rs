//! Reuse of path dependencies outside the workspace.

use crate::prelude::*;
use cargo_test_support::{Execs, Project, paths, project};

const SHARED: &str = "[RUNNING] [..]rustc --crate-name shared [..]";
const USER: &str = "[RUNNING] [..]rustc --crate-name user [..]";
const VALUE: &str = "pub fn value() -> u32 { 42 }";

/// Create a workspace whose member `user` depends on the package at
/// `location`, relative to the parent directory of the workspace.
fn workspace(root: &str, location: &str) -> Project {
    project()
        .at(root)
        .no_manifest()
        .file(
            "workspace/Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            user = { path = "user" }
            [profile.dev]
            trim-paths = "all"
            incremental = false
            "#,
        )
        .file(
            "workspace/src/main.rs",
            r#"fn main() { println!("{}", user::value()); }"#,
        )
        .file(
            "workspace/user/Cargo.toml",
            &format!(
                r#"
                [package]
                name = "user"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                shared = {{ path = "../../{location}" }}
                "#
            ),
        )
        .file(
            "workspace/user/src/lib.rs",
            "pub fn value() -> u32 { shared::value() }",
        )
        .build()
}

fn add_package(p: &Project, location: &str, source: &str) {
    p.change_file(
        format!("{location}/Cargo.toml"),
        r#"
        [package]
        name = "shared"
        version = "0.1.0"
        edition = "2021"
        "#,
    );
    p.change_file(format!("{location}/src/lib.rs"), source);
}

/// Create a workspace next to the package.
fn siblings(root: &str, source: &str) -> Project {
    let p = workspace(root, "shared");
    add_package(&p, "shared", source);
    p
}

fn cargo(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{command} -v -Zbuild-cache"));
    cmd.cwd(p.root().join("workspace"))
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
    cmd
}

fn assert_value(p: &Project, value: u32) {
    p.process(p.root().join("workspace/target/debug/app"))
        .with_stdout_data(&format!("{value}\n"))
        .run();
}

#[cargo_test]
fn package_next_to_the_workspace() {
    for command in ["check", "build"] {
        let first = siblings(&format!("{command}-first"), VALUE);
        cargo(&first, command)
            .with_stderr_contains(SHARED)
            .with_stderr_contains(USER)
            .run();
        let second = siblings(&format!("{command}-second"), VALUE);
        cargo(&second, command)
            .with_stderr_does_not_contain(SHARED)
            .with_stderr_does_not_contain(USER)
            .run();
        // A restored result is fresh.
        cargo(&second, command)
            .with_stderr_contains("[FRESH] shared [..]")
            .with_stderr_contains("[FRESH] user [..]")
            .run();
        if command == "build" {
            assert_value(&second, 42);
        }
    }
}

/// Another manifest declares the dependency, so only the package is shared.
#[cargo_test]
fn other_distance_from_the_workspace() {
    cargo(&siblings("first", VALUE), "build").run();
    let p = workspace("second", "deps/nested/shared");
    add_package(&p, "deps/nested/shared", VALUE);
    cargo(&p, "build")
        .with_stderr_does_not_contain(SHARED)
        .with_stderr_contains(USER)
        .run();
    assert_value(&p, 42);
}

#[cargo_test]
fn changed_contents() {
    cargo(&siblings("first", VALUE), "build").run();
    let changed = siblings("changed", &VALUE.replace("42", "17"));
    cargo(&changed, "build").with_stderr_contains(SHARED).run();
    assert_value(&changed, 17);
}

/// The compiler can record the path without links.
#[cfg(unix)]
#[cargo_test]
fn linked_package() {
    use std::os::unix::fs::symlink;

    cargo(&siblings("first", VALUE), "build").run();
    for (root, link) in [("linked-package", "shared"), ("linked-parent", "deps")] {
        let storage = paths::root().join(format!("{root}-storage"));
        let location = match link {
            "shared" => "shared",
            _ => "deps/shared",
        };
        let p = workspace(root, location);
        let target = match link {
            "shared" => storage.join("shared"),
            _ => storage.clone(),
        };
        std::fs::create_dir_all(&storage).unwrap();
        symlink(target, p.root().join(link)).unwrap();
        std::fs::create_dir_all(storage.join("shared/src")).unwrap();
        add_package(&p, location, VALUE);
        cargo(&p, "build")
            .with_stderr_does_not_contain(SHARED)
            .run();
        assert_value(&p, 42);
    }
}

#[cargo_test]
fn file_outside_the_package() {
    const SOURCE: &str =
        r#"pub fn value() -> u32 { include_str!("../../value").trim().parse().unwrap() }"#;
    for (root, value) in [("first", 42), ("second", 17)] {
        let p = siblings(root, SOURCE);
        p.change_file("value", &value.to_string());
        cargo(&p, "build").with_stderr_contains(SHARED).run();
        assert_value(&p, value);
    }
}

#[cargo_test]
fn recorded_location() {
    const SOURCE: &str = r#"pub fn value() -> u32 { env!("CARGO_MANIFEST_DIR").len() as u32 }"#;
    for root in ["first", "a-longer-name"] {
        let p = siblings(root, SOURCE);
        cargo(&p, "build").with_stderr_contains(SHARED).run();
        let location = p.root().join("shared");
        assert_value(&p, location.as_os_str().len() as u32);
    }
}

/// Without full trimming, results contain the location.
#[cargo_test]
fn partially_trimmed_paths() {
    for root in ["first", "second"] {
        cargo(&siblings(root, VALUE), "build")
            .args(&["--config", "profile.dev.trim-paths='object'"])
            .with_stderr_contains(SHARED)
            .run();
    }
}

#[cargo_test]
fn generated_code() {
    const SOURCE: &str =
        r#"pub fn value() -> u32 { include!(concat!(env!("OUT_DIR"), "/value.rs")) }"#;
    let build = |root: &str, value: u32, granted: &str| {
        let p = siblings(root, SOURCE);
        p.change_file(
            "shared/build.rs",
            r#"
            fn main() {
                let dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(dir.join("value.rs"), std::env::var("VALUE").unwrap()).unwrap();
            }
            "#,
        );
        let mut cmd = cargo(&p, "build");
        cmd.env("VALUE", value.to_string())
            .env("CARGO_STORAGE_BUILD_CACHE_GENERATED", granted);
        (p, cmd)
    };
    build("first", 42, "shared").1.run();
    let (p, mut cmd) = build("second", 42, "shared");
    cmd.with_stderr_does_not_contain(SHARED).run();
    assert_value(&p, 42);
    for (root, value, granted) in [("changed", 17, "shared"), ("not-granted", 42, "other")] {
        let (p, mut cmd) = build(root, value, granted);
        cmd.with_stderr_contains(SHARED).run();
        assert_value(&p, value);
    }
}

/// The package can have a build directory of its own.
#[cargo_test]
fn build_directory_of_the_package() {
    let build = |root: &str| {
        let p = siblings(root, VALUE);
        p.cargo("check").cwd(p.root().join("shared")).run();
        p.change_file("shared/target/location", root);
        cargo(&p, "build")
    };
    build("first").with_stderr_contains(SHARED).run();
    build("second").with_stderr_does_not_contain(SHARED).run();
}

/// Observation and verification use the location of the package as well.
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn macro_in_the_package() {
    let build = |root: &str| {
        let p = siblings(root, "pub fn value() -> u32 { probe::value!() }");
        p.change_file(
            "shared/Cargo.toml",
            &(p.read_file("shared/Cargo.toml") + "[dependencies]\nprobe = { path = '../probe' }\n"),
        );
        p.change_file("shared/limit", "42");
        p.change_file(
            "probe/Cargo.toml",
            "[package]\nname = 'probe'\nversion = '0.1.0'\nedition = '2021'\n\
             [lib]\nproc-macro = true\n",
        );
        p.change_file(
            "probe/src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                let path = std::path::Path::new(&root).join("limit");
                std::fs::read_to_string(path).unwrap().parse().unwrap()
            }
            "#,
        );
        (cargo(&p, "build"), p)
    };
    build("first").0.with_stderr_contains(SHARED).run();
    let (mut cmd, p) = build("second");
    cmd.with_stderr_does_not_contain(SHARED)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name probe [..]")
        .run();
    assert_value(&p, 42);
    build("third")
        .0
        .args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
        )
        .run();
}

/// Two locations have the same file names in a common target directory.
#[cargo_test]
fn common_target_directory() {
    let target = paths::root().join("common-target");
    let first = siblings("first", VALUE);
    let second = siblings("second", &VALUE.replace("42", "17"));
    for (p, value) in [(&first, 42), (&second, 17), (&first, 42)] {
        for flags in ["", "-Zbuild-cache"] {
            p.cargo(&format!("build {flags}"))
                .cwd(p.root().join("workspace"))
                .masquerade_as_nightly_cargo(&["build-cache"])
                .env("CARGO_TARGET_DIR", &target)
                .run();
            p.process(target.join("debug/app"))
                .with_stdout_data(&format!("{value}\n"))
                .run();
        }
    }
}
