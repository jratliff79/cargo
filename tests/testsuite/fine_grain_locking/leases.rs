//! Cross-directory coordination through the local build cache.

use super::*;

fn library() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", r#"pub const VALUE: &str = env!("VARIANT");"#)
        .publish();
}

fn app(dir: &str) -> Project {
    project()
        .at(dir)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            bar = "1"
        "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", bar::VALUE); }"#,
        )
        .build()
}

fn build(p: &Project, controls: &WrapperControls, value: &str) -> Execs {
    // Use a recording driver so the compiler identity is the same for
    // both peers and the wrapper exclusion is still exercised elsewhere.
    let mut command = p.cargo("build -v -Zbuild-cache");
    command
        .masquerade_as_nightly_cargo(&["build-cache", "fine-grain-locking"])
        .env("RUSTC", recording_wrapper())
        .env(
            "WRAPPER_DRIVER",
            std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()),
        )
        .env("WRAPPER_DIR", &controls.dir)
        .env("VARIANT", value)
        .env("CARGO_LOG", "cargo::compiler::job_queue=debug")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#);
    command
}

#[cargo_test]
fn cold_worktrees_share_a_compilation() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "same");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");

    let mut cmd = build(&second, &follower, "same");
    cmd.arg("-j1").arg("-Zfine-grain-locking");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    assert!(!follower.compiled("bar"));
    leader.resume("bar");
    owner.wait_success();
    waiter.wait_success();

    assert!(leader.compiled("bar"));
    assert!(!follower.compiled("bar"));
    for p in [&first, &second] {
        p.process(p.bin("app")).with_stdout_data("same\n").run();
        let controls = WrapperControls::new();
        build(p, &controls, "same").run();
        assert!(controls.invocations().is_empty());
    }
}

#[cargo_test]
fn contender_rechecks_environment_after_owner_publication() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "alpha");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut waiter = CargoProcess::spawn(build(&second, &follower, "beta"), &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    leader.resume("bar");
    owner.wait_success();
    waiter.wait_success();
    assert!(follower.compiled("bar"));
    first
        .process(first.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("beta\n")
        .run();
}

#[cargo_test]
fn known_environment_variants_make_independent_progress() {
    if !locking_supported() {
        return;
    }
    library();
    let seed = WrapperControls::new();
    build(&app("seed"), &seed, "seed").run();
    let first = app("first");
    let second = app("second");
    let third = app("third");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let independent = WrapperControls::new();
    let mut cmd = build(&first, &leader, "alpha");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut waiter = CargoProcess::spawn(build(&second, &follower, "alpha"), &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    let mut cmd = build(&third, &independent, "beta");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut other = CargoProcess::spawn(cmd, &independent);
    other.wait_entered("bar");
    assert!(!other.stderr().contains("waiting for build cache lease"));
    independent.resume("bar");
    leader.resume("bar");
    owner.wait_success();
    other.wait_success();
    waiter.wait_success();
    assert!(!follower.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    third
        .process(third.bin("app"))
        .with_stdout_data("beta\n")
        .run();
}

// The extra edge through middle gives bar priority over other.
fn app_with_independent_work() -> Project {
    Package::new("middle", "1.0.0")
        .dep("bar", "1")
        .file("src/lib.rs", "extern crate bar; pub use bar::VALUE;")
        .publish();
    Package::new("other", "1.0.0")
        .file(
            "src/lib.rs",
            r#"pub const VALUE: u8 = 7; const _: &str = env!("VARIANT");"#,
        )
        .publish();
    project()
        .at("second")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            middle = "1"
            other = "1"
        "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{} {}", middle::VALUE, other::VALUE); }"#,
        )
        .build()
}

#[cargo_test]
fn parked_job_yields_the_only_slot_and_replaces_a_failed_owner() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app_with_independent_work();
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "ok");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "ok");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "other");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    waiter.wait_entered("other");
    assert!(!follower.compiled("bar"));
    follower.resume("other");
    leader.abort("bar");
    assert!(!owner.wait().status.success());
    waiter.wait_success();
    assert_eq!(
        follower
            .invocations()
            .iter()
            .filter(|c| *c == "bar")
            .count(),
        1
    );
    second
        .process(second.bin("app"))
        .with_stdout_data("ok 7\n")
        .run();
    let retry = WrapperControls::new();
    build(&first, &retry, "ok").run();
    assert!(!retry.compiled("bar"));
}

#[cargo_test]
fn changed_module_can_proceed_while_another_worktree_is_building() {
    if !locking_supported() {
        return;
    }
    let make = |dir| {
        project()
            .at(dir)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                bar = { path = "bar" }
                [profile.dev]
                incremental = false
            "#,
            )
            .file("src/main.rs", r#"fn main(){ println!("{}", bar::VALUE); }"#)
            .file("bar/Cargo.toml", &basic_manifest("bar", "1.0.0"))
            .file("bar/src/lib.rs", "mod data; pub use data::VALUE;")
            .file("bar/src/data.rs", "pub const VALUE: u8 = 1;")
            .build()
    };
    let first = make("first");
    let second = make("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "same");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "same");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    second.change_file("bar/src/data.rs", "pub const VALUE: u8 = 2;");
    waiter.wait_entered("bar");
    assert!(!waiter.stderr().contains("lease wait expired"));
    follower.resume("bar");
    waiter.wait_success();
    leader.resume("bar");
    owner.wait_success();
    first
        .process(first.bin("app"))
        .with_stdout_data("1\n")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("2\n")
        .run();
}
// Control files let the test pause the script without editing the package
// or its watched inputs. Only the generated file contributes to the result.
fn generator(root: &str) -> Project {
    project()
        .at(root)
        .file("Cargo.toml", r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [workspace]
            members = ["generator"]
            [dependencies]
            generator = { path = "generator" }
            [profile.dev]
            trim-paths = "all"
            incremental = false
        "#)
        .file("src/main.rs", r#"fn main() { println!("{}", generator::VALUE); }"#)
        .file("generator/Cargo.toml", &basic_manifest("generator", "1.0.0"))
        .file("generator/input", "one")
        .file("generator/src/lib.rs", r#"pub const VALUE: &str = include_str!(concat!(env!("OUT_DIR"), "/value"));"#)
        .file("generator/build.rs", r#"
            use std::{env, fs, path::PathBuf, time::{Duration, Instant}};
            fn main() {
                let dir = PathBuf::from(env::var_os("CONTROL").unwrap());
                fs::write(dir.join("script.entered"), "").unwrap();
                let deadline = Instant::now() + Duration::from_secs(120);
                while !dir.join("script.resume").exists() {
                    if dir.join("script.abort").exists() || dir.join("cancel").exists() || Instant::now() > deadline {
                        fs::write(dir.join("script.stopped"), "").unwrap();
                        std::process::exit(1);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                fs::copy("input", out.join("value")).unwrap();
                println!("cargo:rerun-if-changed=input");
                println!("cargo:warning=generated value");
            }
        "#)
        .build()
}

fn generate(p: &Project, controls: &WrapperControls) -> Execs {
    let mut cmd = p.cargo("build -v -j1 -Zbuild-cache -Zbuild-cache-script=generator");
    cmd.masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env("CONTROL", &controls.dir)
        .env("CARGO_LOG", "cargo::compiler::job_queue=debug");
    cmd
}

#[cargo_test]
fn script_wakes_on_a_changed_input_and_replays_unchanged_output() {
    if !locking_supported() {
        return;
    }
    let first = generator("first");
    let second = generator("second");
    let third = generator("third");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let changed = WrapperControls::new();
    let mut owner = CargoProcess::spawn(generate(&first, &leader), &leader);
    owner.wait_entered("script");
    let mut waiter = CargoProcess::spawn(generate(&second, &follower), &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    let mut other = CargoProcess::spawn(generate(&third, &changed), &changed);
    other.wait_for_stderr("waiting for build cache lease");
    third.change_file("generator/input", "two");
    other.wait_entered("script");
    assert!(!other.stderr().contains("lease wait expired"));
    changed.resume("script");
    other.wait_success();
    leader.resume("script");
    owner.wait_success();
    waiter.wait_success();
    assert!(!follower.entered("script"));
    for (p, expected) in [(&first, "one\n"), (&second, "one\n"), (&third, "two\n")] {
        p.process(p.bin("app")).with_stdout_data(expected).run();
        let fresh = WrapperControls::new();
        fresh.resume("script");
        generate(p, &fresh).run();
        assert!(!fresh.entered("script"));
    }
}

#[cargo_test]
fn cancelling_one_script_waiter_and_failing_the_owner_preserves_a_replacement() {
    if !locking_supported() {
        return;
    }
    let first = generator("first");
    let second = generator("second");
    let third = generator("third");
    let leader = WrapperControls::new();
    let cancelled = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut owner = CargoProcess::spawn(generate(&first, &leader), &leader);
    owner.wait_entered("script");
    let mut waiting = CargoProcess::spawn(generate(&second, &cancelled), &cancelled);
    waiting.wait_for_stderr("waiting for build cache lease");
    let mut replacement = CargoProcess::spawn(generate(&third, &follower), &follower);
    replacement.wait_for_stderr("waiting for build cache lease");
    waiting.kill();
    leader.abort("script");
    assert!(!owner.wait().status.success());
    replacement.wait_entered("script");
    follower.resume("script");
    replacement.wait_success();
    let retry = WrapperControls::new();
    retry.resume("script");
    generate(&second, &retry).run();
    assert!(!retry.entered("script"));
    for p in [&second, &third] {
        p.process(p.bin("app")).with_stdout_data("one\n").run();
    }
}

#[cargo_test]
fn fail_fast_retires_waiters_but_keep_going_dispatches_them() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app_with_independent_work();
    let leader = WrapperControls::new();
    let mut cmd = build(&first, &leader, "ok");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");

    let fail_fast = WrapperControls::new();
    let mut cmd = build(&second, &fail_fast, "ok");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "other");
    let mut failed = CargoProcess::spawn(cmd, &fail_fast);
    failed.wait_for_stderr("waiting for build cache lease");
    failed.wait_entered("other");
    fail_fast.abort("other");
    let result = failed.wait();
    assert!(!result.status.success());
    assert!(!result.stderr.contains("lease wait expired"));
    assert!(!fail_fast.compiled("bar"));

    let keep_going = WrapperControls::new();
    let mut cmd = build(&second, &keep_going, "ok");
    cmd.arg("-j2")
        .arg("--keep-going")
        .env("WRAPPER_PAUSE", "other");
    let mut continuing = CargoProcess::spawn(cmd, &keep_going);
    continuing.wait_for_stderr("waiting for build cache lease");
    continuing.wait_entered("other");
    keep_going.abort("other");
    continuing.wait_for_stderr("could not compile");
    leader.abort("bar");
    assert!(!owner.wait().status.success());
    assert!(!continuing.wait().status.success());
    assert!(keep_going.compiled("bar"));
    let retry = WrapperControls::new();
    build(&second, &retry, "ok").run();
    assert!(!retry.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("ok 7\n")
        .run();
}

#[cargo_test]
fn exclusive_retry_discards_waiters_before_replanning() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app_with_independent_work();
    build(&second, &WrapperControls::new(), "old")
        .arg("-Zfine-grain-locking")
        .run();
    let other = UnitFiles::find(&second.build_dir(), "other");
    let peer = ReadPeer::lock(&second.build_dir(), &other);
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "new");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "new");
    cmd.arg("-j1").arg("-Zfine-grain-locking");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    waiter.wait_for_stderr("waiting for file lock on build directory");
    assert!(!follower.compiled("bar"));
    leader.resume("bar");
    owner.wait_success();
    drop(peer);
    let result = waiter.wait();
    assert!(result.status.success(), "{}", result.stderr);
    assert_eq!(
        result
            .stderr
            .matches("build with exclusive directory access")
            .count(),
        1
    );
    assert!(!follower.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("new 7\n")
        .run();
}

#[cargo_test]
fn failed_replacement_cannot_publish_completed_compiler_files() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "ok");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "ok");
    cmd.env("WRAPPER_PAUSE", "bar")
        .env("WRAPPER_PAUSE_AFTER", "bar");
    let mut replacement = CargoProcess::spawn(cmd, &follower);
    replacement.wait_for_stderr("waiting for build cache lease");
    leader.abort("bar");
    assert!(!owner.wait().status.success());
    replacement.wait_entered("bar");
    follower.abort("bar");
    assert!(!replacement.wait().status.success());

    let retry = WrapperControls::new();
    build(&first, &retry, "ok").run();
    assert!(retry.compiled("bar"));
    let final_build = WrapperControls::new();
    build(&second, &final_build, "ok").run();
    assert!(!final_build.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("ok\n")
        .run();
}
