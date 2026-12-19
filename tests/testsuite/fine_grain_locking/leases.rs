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
