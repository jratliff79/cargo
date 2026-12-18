//! An active compiler leaves just one slot to service many blocked keys.

use super::*;

/// A pipelined consumer can wait for a worker before it ever tries
/// its lock. The first actual conflict should still be reported.
#[cargo_test]
fn first_conflict_after_a_worker_wait() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    let wrapper = recording_wrapper();
    let build = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(&p, &wrapper, controls, "build -j1 -Zfine-grain-locking");
        cmd.env("VARIANT", variant);
        cmd
    };
    build(&WrapperControls::new(), "old").run();
    let parent = UnitFiles::find(&p.build_dir(), "p");
    let writer = planning::lock_writer(&parent.unit_dir);

    let controls = WrapperControls::new();
    let mut cmd = build(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "d")
        .env("WRAPPER_PAUSE_AFTER", "d")
        .env(
            "CARGO_LOG",
            "cargo::compiler::job_queue=trace,cargo::util::flock=trace",
        );
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("d");
    build.wait_for_stderr(TOKEN_REQUEST);
    controls.resume("d");

    let path = build.stderr_path.clone();
    // Reuse probes as a reader. If the dependency still holds its
    // writer, the consumer has to build and probes as a writer.
    let lock = format!("path={}", parent.lock().display());
    let note = "waiting for unit lock on p";
    build.wait_until("another probe after reporting the blocked consumer", || {
        let stderr = fs::read(&path).unwrap();
        String::from_utf8_lossy(&stderr)
            .split_once(note)
            .is_some_and(|(_, after)| {
                after
                    .lines()
                    .any(|line| line.contains("probing unit lock") && log_contains(line, &lock))
            })
    });
    drop(writer);
    let CargoExit { status, stderr } = build.wait();
    assert!(status.success(), "{stderr}");
    assert_eq!(stderr.matches(note).count(), 1, "{stderr}");
}

/// A blocked job can lose its place as the representative of a lock key
/// when a local job starts writing an overlapping output.
#[cargo_test]
fn local_wait_preserves_a_previous_conflict() {
    if !locking_supported() {
        return;
    }
    let mut builder = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['a','b','other']\nresolver='2'",
        )
        .file("other/Cargo.toml", &basic_manifest("other", "1.0.0"))
        .file(
            "other/examples/slow.rs",
            r#"fn main() { let _ = env!("VARIANT"); }"#,
        );
    for name in ["a", "b"] {
        builder = builder
            .file(
                &format!("{name}/Cargo.toml"),
                &basic_manifest(name, "1.0.0"),
            )
            .file(
                &format!("{name}/examples/shared.rs"),
                r#"fn main() { let _ = env!("VARIANT"); }"#,
            );
    }
    let p = builder.build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        cargo(
            &p,
            &wrapper,
            controls,
            "build --workspace --examples -j3 -v -Zfine-grain-locking",
        )
    };
    check(&WrapperControls::new()).env("VARIANT", "old").run();

    let lock = |name: &str| {
        p.glob(&format!("target/debug/build/{name}/*/.lock"))
            .next()
            .unwrap()
            .unwrap()
    };
    let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let a = UnitReader::lock(&lock("a"));
    let b_path = lock("b");
    let b = UnitReader::lock(&b_path);
    let controls = WrapperControls::new();
    let mut cmd = check(&controls);
    cmd.env("VARIANT", "new")
        .env("WRAPPER_PAUSE", "slow,shared")
        .env(
            "CARGO_LOG",
            "cargo::compiler::job_queue=trace,cargo::util::flock=trace",
        );
    let mut build = CargoProcess::spawn(cmd, &controls);
    // Keep a worker active so the reader grace period never expires.
    build.wait_entered("slow");
    build.wait_for_stderr("waiting for unit lock on a");
    let note = "waiting for unit lock on b";
    build.wait_for_stderr(note);
    drop(a);
    build.wait_entered("shared");
    let overlap = "waiting for a job with overlapping outputs";
    build.wait_for_stderr(overlap);
    controls.resume("shared");
    let path = build.stderr_path.clone();
    let probe = format!("probing unit lock access=Write path={}", b_path.display());
    build.wait_until("retry after the local writer finishes", || {
        let stderr = fs::read(&path).unwrap();
        String::from_utf8_lossy(&stderr)
            .split_once(overlap)
            .is_some_and(|(_, after)| log_contains(after, &probe))
    });
    drop(b);
    drop(directory);
    controls.resume("slow");
    let CargoExit { status, stderr } = build.wait();
    assert!(status.success(), "{stderr}");
    assert_eq!(stderr.matches(note).count(), 1, "{stderr}");
}

// More keys than a single dispatch batch.
const COUNT: usize = 20;
const TOKEN_REQUEST: &str = "requesting jobserver token";
const WRITER_PROBE: &str = "probing unit lock access=Write";

struct ContendedWorkspace {
    project: Project,
    wrapper: PathBuf,
}

impl ContendedWorkspace {
    fn check(&self, controls: &WrapperControls, variant: &str) -> Execs {
        let mut cmd = cargo(
            &self.project,
            &self.wrapper,
            controls,
            "check --workspace -j2 -Zfine-grain-locking",
        );
        cmd.env("VARIANT", variant).env(
            "CARGO_LOG",
            "cargo::compiler::job_queue=trace,cargo::util::flock=trace",
        );
        cmd
    }

    fn hold_directory(&self) -> UnitReader {
        UnitReader::lock(&self.project.build_dir().join("debug/.cargo-build-lock"))
    }

    fn hold_readers(&self) -> Vec<UnitReader> {
        (0..COUNT)
            .map(|i| {
                let unit = UnitFiles::find(&self.project.build_dir(), &format!("unit{i}"));
                UnitReader::lock(&unit.lock())
            })
            .collect()
    }

    fn new() -> Self {
        let mut builder = project()
            .file(
                "Cargo.toml",
                "[workspace]\nmembers=['units/*']\nresolver='2'",
            )
            .file("units/slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
            .file("units/slow/src/lib.rs", WARNING_LIB);
        for i in 0..COUNT {
            let name = format!("unit{i}");
            builder = builder
                .file(
                    &format!("units/{name}/Cargo.toml"),
                    &basic_manifest(&name, "1.0.0"),
                )
                .file(&format!("units/{name}/src/lib.rs"), WARNING_LIB);
        }
        let workspace = Self {
            project: builder.build(),
            wrapper: recording_wrapper(),
        };
        workspace.check(&WrapperControls::new(), "old").run();
        workspace
    }
}

/// Two ready targets of a package can be waiting for the same directory.
/// Joining the wait should leave one representative polling the writer.
#[cargo_test]
fn doc_targets_join_the_same_external_wait() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "1.0.0"))
        .file("src/bin/first.rs", "fn main() {}")
        .file("src/bin/second.rs", "fn main() {}")
        .build();
    let doc = |controls: &WrapperControls| {
        let mut cmd = cargo_doc(
            &p,
            controls,
            "doc --no-deps --bins -j2 -Zfine-grain-locking",
        );
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"]);
        cmd
    };
    doc(&WrapperControls::new()).run();
    let marker = p
        .glob("target/debug/build/foo/*/fingerprint/doc-bin-first")
        .next()
        .unwrap()
        .unwrap();
    let dir = marker.parent().unwrap().parent().unwrap();
    assert!(dir.join("fingerprint/doc-bin-second").is_file());
    let writer = planning::lock_writer(dir);
    let controls = WrapperControls::new();
    let mut cmd = doc(&controls);
    cmd.env(
        "CARGO_LOG",
        "cargo::util::flock=trace,cargo::compiler::job_queue=trace",
    );
    let mut build = CargoProcess::spawn(cmd, &controls);
    let stderr = build.stderr_path.clone();
    build.wait_until("multiple writer probes", || {
        String::from_utf8_lossy(&fs::read(&stderr).unwrap())
            .matches(WRITER_PROBE)
            .count()
            >= 3
    });
    assert!(controls.invocations().is_empty());
    drop(writer);
    let CargoExit { status, stderr } = build.wait();
    assert!(status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("waiting for unit lock").count(),
        1,
        "{stderr}"
    );
    // Only one target can run at a time. No sibling needs a token.
    assert!(!stderr.contains(TOKEN_REQUEST), "{stderr}");
    let mut names = controls.invocations();
    names.sort();
    assert_eq!(names, ["first", "second"]);
}

/// A busy group should request just one worker even before it has
/// made its first writer probe. The independent dependency outranks
/// both documentation targets and starts in the implicit slot.
#[cargo_test]
fn busy_doc_targets_request_one_worker() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['app','foo','slow']\nresolver='2'",
        )
        .file(
            "app/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nslow={{path='../slow'}}",
                basic_manifest("app", "1.0.0")
            ),
        )
        .file("app/src/main.rs", "fn main() {}")
        .file("foo/Cargo.toml", &basic_manifest("foo", "1.0.0"))
        .file("foo/src/bin/first.rs", "fn main() {}")
        .file("foo/src/bin/second.rs", "fn main() {}")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    p.cargo("doc -p foo --no-deps --bins -Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .run();
    let marker = p
        .glob("target/debug/build/foo/*/fingerprint/doc-bin-first")
        .next()
        .unwrap()
        .unwrap();
    let dir = marker.parent().unwrap().parent().unwrap();
    assert!(dir.join("fingerprint/doc-bin-second").is_file());
    p.change_file("foo/src/bin/first.rs", "//! New first docs\nfn main() {}");
    p.change_file("foo/src/bin/second.rs", "//! New second docs\nfn main() {}");
    let writer = planning::lock_writer(dir);
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &recording_wrapper(),
        &controls,
        "doc --workspace --no-deps --bins -j1 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "slow")
        .env("CARGO_LOG", "cargo::compiler::job_queue=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_for_stderr(TOKEN_REQUEST);
    controls.resume("slow");
    build.wait_for_stderr("job_queue: end:");
    let during = build.stderr();
    let (initial, _) = during.split_once("job_queue: end:").unwrap();
    assert_eq!(initial.matches(TOKEN_REQUEST).count(), 1, "{during}");
    build.wait_for_stderr("waiting for unit lock on foo");
    drop(writer);
    let CargoExit { status, stderr } = build.wait();
    assert!(status.success(), "{stderr}");
    for name in ["first", "second"] {
        let index = p.root().join(format!("target/doc/{name}/index.html"));
        let html = fs::read_to_string(index).unwrap();
        assert!(html.contains(&format!("New {name} docs")), "{stderr}");
    }
}

#[cargo_test]
fn final_pass_checks_every_key_before_escalating() {
    if !locking_supported() {
        return;
    }
    let workspace = ContendedWorkspace::new();
    // Leave more than one batch of keys blocked until the final pass.
    // The exclusive retry cannot start until the directory reader drops.
    let directory = workspace.hold_directory();
    let readers = workspace.hold_readers();
    let controls = WrapperControls::new();
    let mut blocked = workspace.check(&controls, "next");
    blocked.args(&["--exclude", "slow", "-v", "--keep-going"]);
    let mut build = CargoProcess::spawn(blocked, &controls);
    build.wait_for_stderr("waiting for file lock on build directory");
    let stderr = build.stderr();
    let (_, final_pass) = stderr
        .split_once("checking blocked unit locks before retry")
        .unwrap();
    assert_eq!(
        final_pass.matches(WRITER_PROBE).count(),
        COUNT,
        "{final_pass}"
    );
    assert_eq!(
        stderr.matches("waiting for unit lock").count(),
        COUNT,
        "{stderr}"
    );
    assert_eq!(
        stderr
            .matches("build with exclusive directory access")
            .count(),
        1,
        "{stderr}"
    );
    assert!(controls.invocations().is_empty());
    drop(readers);
    drop(directory);
    build.wait_success();
    assert_eq!(controls.invocations().len(), COUNT);
}

#[cargo_test]
fn released_keys_run_while_other_writers_are_still_blocked() {
    if !locking_supported() {
        return;
    }
    let workspace = ContendedWorkspace::new();
    let directory = workspace.hold_directory();
    let mut readers = workspace.hold_readers();
    let controls = WrapperControls::new();
    let mut cmd = workspace.check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "slow");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    wait_for_writer_probes(&mut build);
    for i in (COUNT - 3..COUNT).rev() {
        drop(readers.pop().unwrap());
        let name = format!("unit{i}");
        build.wait_until(&name, || controls.compiled(&name));
    }
    assert_eq!(controls.invocations().len(), 4);
    drop(readers);
    drop(directory);
    controls.resume("slow");
    let result = build.wait();
    assert!(result.status.success(), "{}", result.stderr);
    assert_eq!(
        result.stderr.matches("waiting for unit lock").count(),
        COUNT
    );
    assert_eq!(controls.invocations().len(), COUNT + 1);

    let controls = WrapperControls::new();
    let warm = workspace.check(&controls, "new");
    let result = CargoProcess::spawn(warm, &controls).wait();
    assert!(result.status.success(), "{}", result.stderr);
    assert!(controls.invocations().is_empty());
    assert!(!result.stderr.contains(TOKEN_REQUEST), "{}", result.stderr);
}

fn wait_for_writer_probes(build: &mut CargoProcess) {
    let stderr = build.stderr_path.clone();
    build.wait_until("all keys blocked", || {
        String::from_utf8_lossy(&fs::read(&stderr).unwrap())
            .matches("waiting for unit lock")
            .count()
            == COUNT
    });
    // The paused worker owns the implicit slot. Once all keys have
    // blocked, the other token should fund at most one batch of probes,
    // even when more keys are due immediately.
    build.wait_until("two rounds of writer probes", || {
        let log = fs::read(&stderr).unwrap();
        let text = String::from_utf8_lossy(&log);
        let blocked = text.rsplit_once("waiting for unit lock").unwrap().1;
        let mut requests = blocked.split(TOKEN_REQUEST).skip(1).peekable();
        let mut rounds = 0;
        while let Some(batch) = requests.next() {
            if requests.peek().is_some() {
                let probes = batch.matches(WRITER_PROBE).count();
                assert!(
                    (1..=16).contains(&probes),
                    "{probes} writer probes for one token: {batch}"
                );
                rounds += 1;
            }
        }
        rounds >= 2
    });
}

/// The dependency on the critical path is checked before two independent
/// commands. One runs and the other needs a token. Replay can still run.
#[cargo_test]
fn peer_replay_needs_no_free_job_slot() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['dep','consumer','slow','other']\nresolver='2'",
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "1.0.0"))
        .file("dep/src/lib.rs", "pub fn f() {}")
        .file(
            "consumer/Cargo.toml",
            &format!(
                "{}\n[dependencies]\ndep={{path='../dep'}}",
                basic_manifest("consumer", "1.0.0")
            ),
        )
        .file(
            "consumer/src/lib.rs",
            "extern crate dep; pub fn f() { dep::f() }",
        )
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .file("other/Cargo.toml", &basic_manifest("other", "1.0.0"))
        .file("other/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let producer = WrapperControls::new();
    let mut cmd = cargo(&p, &wrapper, &producer, "check -p dep -Zfine-grain-locking");
    cmd.env("WRAPPER_PAUSE", "dep");
    let mut peer = CargoProcess::spawn(cmd, &producer);
    peer.wait_entered("dep");

    let follower = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &follower,
        "check --workspace -v -j1 -Zfine-grain-locking",
    );
    // One command owns the implicit slot. The other waits for a token.
    cmd.env("WRAPPER_PAUSE", "slow,other");
    let mut build = CargoProcess::spawn(cmd, &follower);
    build.wait_for_stderr("waiting for unit lock");
    build.wait_until("one paused compiler", || {
        follower.entered("slow") || follower.entered("other")
    });
    producer.resume("dep");
    peer.wait_success();
    build.wait_for_stderr("Fresh dep ");
    assert_eq!(follower.invocations().len(), 1);
    follower.resume("slow");
    follower.resume("other");
    build.wait_success();
    let mut invocations = follower.invocations();
    invocations.sort();
    assert_eq!(invocations, ["consumer", "other", "slow"]);
}

/// A busy root ranks behind a dependency which gets the only worker.
/// The first publication is incompatible. A second peer supplies a hit
/// while the same worker is still busy.
#[cargo_test]
fn recheck_peer_publications_while_waiting_for_a_worker() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['dep','parent','slow']\nresolver='2'",
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "1.0.0"))
        .file(
            "dep/src/lib.rs",
            r#"pub const INPUT: &str = env!("VARIANT");"#,
        )
        .file(
            "parent/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nslow={{path='../slow'}}",
                basic_manifest("parent", "1.0.0")
            ),
        )
        .file("parent/src/lib.rs", "")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let publish = |controls: &WrapperControls| {
        cargo(&p, &wrapper, controls, "check -p dep -Zfine-grain-locking")
    };
    let producer = WrapperControls::new();
    let mut cmd = publish(&producer);
    cmd.env("VARIANT", "old").env("WRAPPER_PAUSE", "dep");
    let mut peer = CargoProcess::spawn(cmd, &producer);
    peer.wait_entered("dep");

    let follower = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &follower,
        "check --workspace -v -j1 -Zfine-grain-locking",
    );
    cmd.env("VARIANT", "new")
        .env("WRAPPER_PAUSE", "slow")
        .env("CARGO_LOG", "cargo::compiler::job_queue=trace");
    let mut build = CargoProcess::spawn(cmd, &follower);
    build.wait_entered("slow");
    build.wait_for_stderr("waiting for unit lock on dep");
    producer.resume("dep");
    peer.wait_success();
    build.wait_for_stderr("waiting for a worker after a shared unit lock miss");

    publish(&WrapperControls::new()).env("VARIANT", "new").run();
    build.wait_for_stderr("Fresh dep ");
    assert_eq!(follower.invocations(), ["slow"]);
    assert_eq!(build.stderr().matches(TOKEN_REQUEST).count(), 1);
    follower.resume("slow");
    build.wait_success();
    assert_eq!(follower.invocations(), ["slow", "parent"]);
}
