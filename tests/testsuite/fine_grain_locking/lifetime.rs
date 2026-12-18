//! Protection of completed branches while unrelated commands are active.

use super::*;

fn available(path: &Path) -> bool {
    Probe::Exclusive.try_lock(path).is_some()
}

#[cargo_test]
fn check_retains_cdylibs_and_artifact_dependencies() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['free','plugin','slow']\nexclude=['tool']\nresolver='2'",
        )
        .file(
            "free/Cargo.toml",
            &(basic_manifest("free", "1.0.0")
                + "\n[dependencies]\ntool={path='../tool',artifact='bin'}\n"),
        )
        .file("free/src/lib.rs", "")
        .file("tool/Cargo.toml", &basic_manifest("tool", "1.0.0"))
        .file("tool/src/main.rs", "fn main() {}")
        .file(
            "plugin/Cargo.toml",
            &(basic_manifest("plugin", "1.0.0") + "\n[lib]\ncrate-type=['cdylib']\n"),
        )
        .file("plugin/src/lib.rs", "")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "check --workspace -j3 -Zbindeps -Zfine-grain-locking",
    );
    cmd.masquerade_as_nightly_cargo(&["fine-grain-locking", "bindeps"])
        .env("WRAPPER_PAUSE", "slow")
        .env("CARGO_LOG", "cargo::compiler::locking=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_until("free library publication", || {
        published(&p, "free", "lib-free")
    });
    let free = UnitFiles::find(&p.build_dir(), "free");
    build.wait_until("release of the artifact consumer", || {
        available(&free.lock())
    });
    for name in ["plugin", "tool"] {
        let lock = p
            .glob(&format!("target/debug/build/{name}/*/.lock"))
            .next()
            .unwrap()
            .unwrap();
        build.wait_for_stderr(&format!("completed unit lock {}", lock.display()));
        assert!(!available(&lock), "released {name}");
    }
    controls.resume("slow");
    build.wait_success();
}

/// These checks have independent branches, but only the second has a
/// complete multi-root graph with new work and no overlapping outputs.
#[cargo_test]
fn collisions_and_fresh_graphs_keep_finished_keys() {
    if !locking_supported() {
        return;
    }
    let mut p = project().file(
        "Cargo.toml",
        "[workspace]\nmembers=['left','right']\nresolver='2'",
    );
    for name in ["left", "right"] {
        p = p
            .file(
                &format!("{name}/Cargo.toml"),
                &basic_manifest(name, "1.0.0"),
            )
            .file(&format!("{name}/src/lib.rs"), "")
            .file(&format!("{name}/examples/shared.rs"), "fn main() {}");
    }
    let p = p.build();
    let released = |command: &str| {
        let mut cmd = p.cargo(command);
        cmd.arg("-Zfine-grain-locking")
            .masquerade_as_nightly_cargo(&["fine-grain-locking"])
            .env("CARGO_LOG", "cargo::compiler::locking=trace");
        let exit = CargoProcess::spawn(cmd, &WrapperControls::new()).wait();
        assert!(exit.status.success(), "{}", exit.stderr);
        exit.stderr.contains("(released after last use)")
    };
    assert!(!released("check -p left"));
    assert!(released("check --workspace"));
    assert!(!released("check --workspace"));
    assert!(!released("build --workspace --lib --examples"));
}

/// A pipelined library can finish while its input has only published metadata.
#[cargo_test]
fn consumer_finishes_before_its_input() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['input','consumer']\nresolver='2'",
        )
        .file("input/Cargo.toml", &basic_manifest("input", "1.0.0"))
        .file("input/src/lib.rs", "pub struct Item;")
        .file(
            "consumer/Cargo.toml",
            &(basic_manifest("consumer", "1.0.0") + "\n[dependencies]\ninput={path='../input'}\n"),
        )
        .file(
            "consumer/src/lib.rs",
            "extern crate input; pub use input::Item;",
        )
        .build();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &recording_wrapper(),
        &controls,
        "build --workspace -j2 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "input")
        .env("WRAPPER_PAUSE_AFTER", "input")
        .env("CARGO_LOG", "cargo::compiler::locking=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("input");
    build.wait_until("the consumer publication", || {
        published(&p, "consumer", "lib-consumer")
    });
    let consumer = UnitFiles::find(&p.build_dir(), "consumer");
    build.wait_for_stderr(&format!(
        "completed unit lock {} (released after last use)",
        consumer.lock().display()
    ));
    assert!(available(&consumer.lock()));
    let input = p
        .glob("target/debug/build/input/*/.lock")
        .next()
        .unwrap()
        .unwrap();
    assert!(!available(&input));
    controls.resume("input");
    build.wait_success();
    assert!(available(&input));
}

#[cargo_test]
fn denied_warning_shares_but_does_not_release_a_successful_publication() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['warn','slow']\nresolver='2'",
        )
        .file("warn/Cargo.toml", &basic_manifest("warn", "1.0.0"))
        .file("warn/src/lib.rs", WARNING_LIB)
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "check --workspace -j2 -Zfine-grain-locking",
    );
    cmd.env("VARIANT", "same")
        .env("WRAPPER_PAUSE", "warn,slow")
        .env("CARGO_BUILD_WARNINGS", "deny")
        .env("CARGO_LOG", "cargo::compiler::locking=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_entered("warn");
    controls.resume("warn");
    build.wait_for_stderr("warnings are denied");
    let warn = UnitFiles::find(&p.build_dir(), "warn");
    warn.assert_published();
    build.wait_for_stderr(&format!("completed unit lock {}", warn.lock().display()));
    assert!(!available(&warn.lock()));
    controls.resume("slow");
    let exit = build.wait();
    assert_eq!(exit.status.code(), Some(101), "{}", exit.stderr);
    assert!(available(&warn.lock()));
}

#[cargo_test]
fn documentation_keeps_finished_roots_protected() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['left','slow']\nresolver='2'",
        )
        .file("left/Cargo.toml", &basic_manifest("left", "1.0.0"))
        .file("left/src/lib.rs", "")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let controls = WrapperControls::new();
    let mut cmd = cargo_doc(
        &p,
        &controls,
        "doc --workspace --no-deps -j2 -Zfine-grain-locking",
    );
    cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .env("WRAPPER_PAUSE", "slow")
        .env("CARGO_LOG", "cargo::compiler::locking=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    let lock = p
        .glob("target/debug/build/left/*/.lock")
        .next()
        .unwrap()
        .unwrap();
    build.wait_for_stderr(&format!("completed unit lock {}", lock.display()));
    assert!(!available(&lock));
    controls.resume("slow");
    build.wait_success();
    assert!(available(&lock));
}

#[cargo_test]
fn failed_consumer_keeps_its_input_while_other_jobs_run() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['broken','input','slow']\nresolver='2'",
        )
        .file(
            "broken/Cargo.toml",
            &format!(
                "{}\n[dependencies]\ninput={{path='../input'}}",
                basic_manifest("broken", "1.0.0")
            ),
        )
        .file("broken/src/lib.rs", r#"compile_error!("broken consumer");"#)
        .file("input/Cargo.toml", &basic_manifest("input", "1.0.0"))
        .file("input/src/lib.rs", "")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &recording_wrapper(),
        &controls,
        "check --workspace --keep-going -j2 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "slow");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_for_stderr("could not compile `broken`");
    let input = UnitFiles::find(&p.build_dir(), "input");
    input.assert_published();
    assert!(!available(&input.lock()));
    controls.resume("slow");
    let exit = build.wait();
    assert_eq!(exit.status.code(), Some(101), "{}", exit.stderr);
    assert!(exit.stderr.contains("broken consumer"), "{}", exit.stderr);
    assert!(available(&input.lock()));
}

#[cargo_test]
fn finalization_keeps_script_and_dep_info_inputs() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers = ['app', 'leaf', 'free', 'slow']\nresolver = '2'",
        )
        .file(
            "app/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nleaf = {{ path = '../leaf' }}",
                basic_manifest("app", "1.0.0")
            ),
        )
        .file("app/src/main.rs", "fn main() { leaf::f(); }")
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "1.0.0"))
        .file("leaf/src/lib.rs", "pub fn f() {}")
        .file("free/Cargo.toml", &basic_manifest("free", "1.0.0"))
        .file("free/src/lib.rs", r#"pub const V: &str = env!("V");"#)
        .file(
            "free/build.rs",
            r#"fn main() { println!("cargo:rustc-env=V=one"); }"#,
        )
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "build --workspace -j4 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "free,slow");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_entered("free");
    build.wait_until("the executable publication", || {
        published(&p, "app", "bin-app")
    });
    controls.resume("free");
    build.wait_until("the library publication", || {
        published(&p, "free", "lib-free")
    });
    let free = UnitFiles::find(&p.build_dir(), "free");
    build.wait_until("the library release", || available(&free.lock()));

    let leaf = UnitFiles::find(&p.build_dir(), "leaf");
    let script = p
        .glob("target/debug/build/free/*/fingerprint/run-build-script-build-script-build")
        .next()
        .unwrap()
        .unwrap();
    let lock = script.parent().unwrap().parent().unwrap().join(".lock");
    assert!(!available(&leaf.lock()));
    assert!(!available(&lock));
    controls.resume("slow");
    build.wait_success();
    assert!(available(&leaf.lock()));
    assert!(available(&lock));
    let dep_info = p.read_file("target/debug/app.d").replace('\\', "/");
    assert!(dep_info.contains("leaf/src/lib.rs"), "{dep_info}");
}

#[cargo_test]
fn last_transitive_consumer_releases_input() {
    if !locking_supported() {
        return;
    }
    let mut p = project().file(
        "Cargo.toml",
        "[workspace]\nmembers = ['base', 'mid', 'top', 'right', 'slow']\nresolver = '2'",
    );
    for (name, dependency, var) in [
        ("base", None, "INPUT"),
        ("mid", Some("base"), "INPUT"),
        ("top", Some("mid"), "VARIANT"),
        ("right", Some("base"), "VARIANT"),
        ("slow", None, "VARIANT"),
    ] {
        let mut manifest = basic_manifest(name, "1.0.0");
        if let Some(dep) = dependency {
            manifest.push_str(&format!(
                "\n[dependencies]\n{dep} = {{ path = '../{dep}' }}\n"
            ));
        }
        p = p.file(&format!("{name}/Cargo.toml"), &manifest).file(
            &format!("{name}/src/lib.rs"),
            &format!(r#"pub const INPUT: &str = env!("{var}");"#),
        );
    }
    let p = p.build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check --workspace -j3 -Zfine-grain-locking",
        );
        cmd.env("INPUT", "old").env("VARIANT", variant);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let base = UnitFiles::find(&p.build_dir(), "base");
    let mid = UnitFiles::find(&p.build_dir(), "mid");
    let right = UnitFiles::find(&p.build_dir(), "right");
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "top,right,slow");
    let mut build = CargoProcess::spawn(cmd, &controls);
    for name in ["top", "right", "slow"] {
        build.wait_entered(name);
    }
    // base and mid were fresh. Both must remain protected for top.
    assert!(!available(&mid.lock()));
    assert!(!available(&base.lock()));
    controls.resume("right");
    build.wait_until("right to release its writer", || available(&right.lock()));
    assert!(!available(&base.lock()));

    controls.resume("top");
    build.wait_until("top to release the entire branch", || {
        available(&base.lock())
    });
    assert!(available(&mid.lock()));
    let peer = WrapperControls::new();
    let mut cmd = cargo(&p, &wrapper, &peer, "check -p base -Zfine-grain-locking");
    cmd.env("INPUT", "new");
    CargoProcess::spawn(cmd, &peer).wait_success();
    assert_eq!(peer.invocations(), ["base"]);
    build.assert_running();
    controls.resume("slow");
    build.wait_success();
}

/// `cargo build --tests` collects test executables during finalization,
/// even when the targets are libraries and their outputs are not uplifted.
#[cargo_test]
fn library_test_binary_stays_protected_until_finalization() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers = ['left', 'right']\nresolver = '2'",
        )
        .file("left/Cargo.toml", &basic_manifest("left", "1.0.0"))
        .file("left/src/lib.rs", "")
        .file("right/Cargo.toml", &basic_manifest("right", "1.0.0"))
        .file("right/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "build --workspace --tests -j1 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "left,right");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_until("the first test build", || {
        controls.entered("left") || controls.entered("right")
    });
    let (first, second) = if controls.entered("left") {
        ("left", "right")
    } else {
        ("right", "left")
    };
    controls.resume(first);
    // A single slot ensures the first terminal event has been processed.
    build.wait_entered(second);
    let marker = p
        .glob(&format!(
            "target/debug/build/{first}/*/fingerprint/test-lib-{first}"
        ))
        .next()
        .unwrap()
        .unwrap();
    let lock = marker.parent().unwrap().parent().unwrap().join(".lock");
    assert!(!available(&lock));
    controls.resume(second);
    build.wait_success();
    assert!(available(&lock));
}

#[cargo_test]
fn mixed_roots_release_the_library_but_keep_its_test_binary() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['left','slow']\nresolver='2'",
        )
        .file("left/Cargo.toml", &basic_manifest("left", "1.0.0"))
        .file("left/src/lib.rs", "")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "build --workspace --all-targets -j4 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "slow")
        .env("CARGO_LOG", "cargo::compiler::locking=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_until("library and test publication", || {
        published(&p, "left", "lib-left") && published(&p, "left", "test-lib-left")
    });
    let library = UnitFiles::find(&p.build_dir(), "left");
    let marker = p
        .glob("target/debug/build/left/*/fingerprint/test-lib-left")
        .next()
        .unwrap()
        .unwrap();
    let test = marker.parent().unwrap().parent().unwrap().join(".lock");
    build.wait_for_stderr(&format!("completed unit lock {}", test.display()));
    build.wait_until("the library release", || available(&library.lock()));
    assert!(!available(&test));
    controls.resume("slow");
    build.wait_success();
    assert!(available(&test));
}

fn published(p: &Project, name: &str, marker: &str) -> bool {
    p.glob(&format!("target/debug/build/{name}/*/fingerprint/{marker}"))
        .any(|path| read_optional(&path.unwrap()).is_some_and(|bytes| is_lower_hex(&bytes, 16)))
}

/// A later writer may replace the local reference before an independent
/// job finishes. Each build must register the object it actually used.
#[cargo_test]
fn released_input_keeps_its_storage_object() {
    if !locking_supported() {
        return;
    }
    let p = registry_project();
    p.change_file(
        "Cargo.toml",
        &format!(
            "{}\n[workspace]\nmembers = ['slow']",
            p.read_file("Cargo.toml")
        ),
    );
    p.change_file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"));
    p.change_file("slow/src/lib.rs", "");
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, selection: &str, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            &format!("check -j2 -Zfine-grain-locking -Zshared-object-storage {selection}"),
        );
        cmd.env("VARIANT", variant);
        cmd
    };
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "--workspace", "old");
    cmd.env("WRAPPER_PAUSE", "slow");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_until("the registry dependency publication", || {
        published(&p, "bar", "lib-bar")
    });
    let bar = UnitFiles::find(&p.build_dir(), "bar");
    build.wait_until("the registry dependency release", || available(&bar.lock()));
    let old = reference_to_existing_object(&bar);
    let peer = WrapperControls::new();
    CargoProcess::spawn(check(&peer, "-p foo", "new"), &peer).wait_success();
    let new = reference_to_existing_object(&bar);
    assert_ne!(old, new);
    assert_eq!(build_manifests(), [[new]]);
    clear_build_index();
    controls.resume("slow");
    build.wait_success();
    assert_eq!(build_manifests(), [[old]]);
}

/// An exclusive retry must inspect the current publication, even if
/// this invocation built the same root before releasing its key.
#[cargo_test]
fn retry_rechecks_a_released_branch() {
    if !locking_supported() {
        return;
    }
    let mut p = project().file(
        "Cargo.toml",
        "[workspace]\nmembers=['blocked','free','slow']\nresolver='2'",
    );
    for name in ["blocked", "free", "slow"] {
        p = p
            .file(
                &format!("{name}/Cargo.toml"),
                &basic_manifest(name, "1.0.0"),
            )
            .file(
                &format!("{name}/src/lib.rs"),
                r#"pub const INPUT: &str = env!("VARIANT");"#,
            );
    }
    let p = p.build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check -v --workspace -j2 -Zfine-grain-locking",
        );
        cmd.env("VARIANT", variant);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let blocked = UnitFiles::find(&p.build_dir(), "blocked");
    let free = UnitFiles::find(&p.build_dir(), "free");
    let reader = ReadPeer::lock(&p.build_dir(), &blocked);
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "slow")
        .env("CARGO_LOG", "cargo::compiler::locking=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_for_stderr(&format!("completed unit lock {}", free.lock().display()));
    assert!(available(&free.lock()));

    let peer = WrapperControls::new();
    let mut cmd = check(&peer, "peer");
    cmd.args(&["--exclude", "blocked", "--exclude", "slow"]);
    CargoProcess::spawn(cmd, &peer).wait_success();
    assert_eq!(peer.invocations(), ["free"]);

    controls.resume("slow");
    build.wait_for_stderr("waiting for file lock on build directory");
    drop(reader);
    build.wait_success();
    let mut invocations = controls.invocations();
    invocations.sort();
    assert_eq!(invocations, ["blocked", "free", "free", "slow"]);
}

/// A skipped unit lock has a last use even though there is no file to unlock.
#[cfg(debug_assertions)]
#[cargo_test]
fn unsupported_units_preserve_final_dep_info() {
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['app','leaf','free']\nresolver='2'",
        )
        .file(
            "app/Cargo.toml",
            &(basic_manifest("app", "1.0.0") + "\n[dependencies]\nleaf={path='../leaf'}\n"),
        )
        .file(
            "app/src/main.rs",
            "extern crate leaf; fn main() { leaf::f(); }",
        )
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "1.0.0"))
        .file("leaf/src/lib.rs", "pub fn f() {}")
        .file("free/Cargo.toml", &basic_manifest("free", "1.0.0"))
        .file("free/src/lib.rs", "")
        .build();

    let result = p
        .cargo("build --workspace -Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .env("__CARGO_TEST_FILE_LOCKING_UNSUPPORTED", ".lock")
        .env("CARGO_LOG", "cargo::compiler::locking=trace")
        .build_command()
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    let free = UnitFiles::find(&p.build_dir(), "free");
    assert!(!free.lock().exists());
    let release = format!(
        "completed unit lock {} (released after last use)",
        free.lock().display()
    );
    assert!(log_contains(&stderr, &release), "{stderr}");
    assert_eq!(
        stderr.matches("released after last use").count(),
        1,
        "{stderr}"
    );
    let dep_info = p.read_file("target/debug/app.d").replace('\\', "/");
    assert!(dep_info.contains("leaf/src/lib.rs"), "{dep_info}");
}
