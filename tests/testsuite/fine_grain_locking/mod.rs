//! Tests for how a unit's files are protected from other Cargo processes
//! while it is rebuilt, mostly with `-Zfine-grain-locking`.

#[cfg(not(target_os = "solaris"))]
use std::fs::TryLockError;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, basic_manifest, paths, project, str};

mod admission;
mod executor;
mod inspection;
mod layout;
#[cfg(not(target_os = "solaris"))]
mod leases;
mod lifetime;
mod planning;
mod polling;
mod preparation;
mod recovery;
mod reuse;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod sharing;
mod storage;
mod write;

/// How long a test waits for anything it expects to happen.
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// How often a test checks whether something it waits for has happened.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A library that warns and whose output depends on the `VARIANT`
/// environment variable, so that changing it makes the unit dirty without
/// changing its location.
const WARNING_LIB: &str = r#"
    pub fn f() -> &'static str {
        let unused = 1;
        env!("VARIANT")
    }
"#;

/// The ways a unit can be protected while it is rebuilt.
#[derive(Clone, Copy, Debug)]
enum Locking {
    /// The build directory lock.
    Directory,
    /// A lock per unit, with `-Zfine-grain-locking`.
    PerUnit,
}

impl Locking {
    fn args(self) -> &'static [&'static str] {
        match self {
            Locking::Directory => &[],
            Locking::PerUnit => &["-Zfine-grain-locking"],
        }
    }
}

/// The files through which a test observes and controls the recording
/// wrapper of one Cargo invocation.
#[derive(Clone)]
struct WrapperControls {
    dir: PathBuf,
}

impl WrapperControls {
    /// Makes the paused wrapper of `name` exit without running rustc.
    fn abort(&self, name: &str) {
        fs::write(self.path(&format!("{name}.abort")), "").unwrap();
    }

    /// Makes every paused wrapper exit without running rustc.
    fn cancel(&self) -> io::Result<()> {
        fs::write(self.path("cancel"), "")
    }

    fn compiled(&self, name: &str) -> bool {
        self.invocations().iter().any(|c| c == name)
    }

    fn entered(&self, name: &str) -> bool {
        exists(&self.path(&format!("{name}.entered")))
    }

    /// The crates compiled by the invocation, in order.
    fn invocations(&self) -> Vec<String> {
        match read_optional(&self.path("invocations")) {
            Some(invocations) => String::from_utf8(invocations)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect(),
            None => Vec::new(),
        }
    }

    /// Keeps control files outside the sources watched by build scripts.
    fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = paths::root().join(format!("wrapper-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// The crates whose wrappers paused, and have neither been resumed nor
    /// stopped.
    fn pending(&self) -> io::Result<Vec<String>> {
        let mut pending = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let file_name = entry?.file_name();
            let Some(name) = file_name.to_str().and_then(|f| f.strip_suffix(".entered")) else {
                continue;
            };
            let resumed = fs::exists(self.path(&format!("{name}.resume")))?;
            let stopped = fs::exists(self.path(&format!("{name}.stopped")))?;
            if !resumed && !stopped {
                pending.push(name.to_string());
            }
        }
        Ok(pending)
    }

    fn resume(&self, name: &str) {
        fs::write(self.path(&format!("{name}.resume")), "").unwrap();
    }

    fn stopped(&self, name: &str) -> bool {
        exists(&self.path(&format!("{name}.stopped")))
    }
}

/// A Cargo process running in the background, with its stderr written to a
/// file.
///
/// Dropping a process that has not been waited for, for example when a test
/// fails, stops the paused wrappers of its invocation, kills Cargo and waits
/// for it to exit.
struct CargoProcess {
    /// The process, until it is reaped.
    child: Option<Child>,
    controls: WrapperControls,
    stderr_path: PathBuf,
    /// How long to wait for anything the process is expected to do.
    timeout: Duration,
}

/// How a [`CargoProcess`] exited.
struct CargoExit {
    status: ExitStatus,
    stderr: String,
}

impl CargoProcess {
    #[track_caller]
    fn assert_running(&mut self) {
        if let Some(status) = self.try_wait() {
            panic!("cargo exited with {status}:\n{}", self.stderr());
        }
    }

    /// Kills cargo, which must not be running a paused wrapper, and waits for
    /// it to exit.
    #[track_caller]
    fn kill(mut self) {
        assert_eq!(self.controls.pending().unwrap(), Vec::<String>::new());
        let mut child = self.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    fn spawn(mut execs: Execs, controls: &WrapperControls) -> Self {
        let stderr_path = controls.path("stderr");
        let stderr = File::create(&stderr_path).unwrap();
        let mut cmd: Command = execs.arg("--color=never").build_command();
        cmd.stdout(File::create(controls.path("stdout")).unwrap())
            .stderr(stderr);
        let child = cmd.spawn().expect("failed to spawn cargo");
        Self {
            child: Some(child),
            controls: controls.clone(),
            stderr_path,
            timeout: WAIT_TIMEOUT,
        }
    }

    /// Everything cargo has written to stderr so far.
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.stderr_path).unwrap()).into_owned()
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        let child = self.child.as_mut().expect("cargo was already reaped");
        child.try_wait().unwrap()
    }

    /// Waits for cargo to exit.
    #[track_caller]
    fn wait(mut self) -> CargoExit {
        let deadline = Instant::now() + self.timeout;
        loop {
            if let Some(status) = self.try_wait() {
                self.child = None;
                return CargoExit {
                    status,
                    stderr: self.stderr(),
                };
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for cargo to exit, with paused wrappers {:?}:\n{}",
                    self.controls.pending(),
                    self.stderr()
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Waits for the wrapper of `name` to pause.
    #[track_caller]
    fn wait_entered(&mut self, name: &str) {
        let controls = self.controls.clone();
        self.wait_until(&format!("wrapper entry for `{name}`"), || {
            controls.entered(name)
        });
    }

    /// Waits for a line of stderr that contains `needle`.
    #[track_caller]
    fn wait_for_stderr(&mut self, needle: &str) {
        let stderr_path = self.stderr_path.clone();
        self.wait_until(&format!("`{needle}` on stderr"), || {
            let stderr = fs::read(&stderr_path).unwrap();
            String::from_utf8_lossy(&stderr)
                .lines()
                .any(|line| log_contains(line, needle))
        });
    }

    #[track_caller]
    fn wait_success(self) {
        let CargoExit { status, stderr } = self.wait();
        assert!(status.success(), "cargo failed with {status}:\n{stderr}");
    }

    /// Waits until `condition` holds, while cargo keeps running.
    #[track_caller]
    fn wait_until(&mut self, desc: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + self.timeout;
        while !condition() {
            if let Some(status) = self.try_wait() {
                // Whatever cargo did before exiting counts.
                if condition() {
                    return;
                }
                panic!(
                    "cargo exited with {status} before {desc}:\n{}",
                    self.stderr()
                );
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for {desc}, with paused wrappers {:?}:\n{}",
                    self.controls.pending(),
                    self.stderr()
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for CargoProcess {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // On Windows, killing Cargo can terminate its wrappers with the job
        // object. Let paused wrappers acknowledge cancellation first.
        if self.controls.cancel().is_ok() {
            let deadline = Instant::now() + WAIT_TIMEOUT;
            while self.controls.pending().is_ok_and(|p| !p.is_empty()) && Instant::now() < deadline
            {
                thread::sleep(POLL_INTERVAL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// A peer keeps the build directory shared until it has released the unit.
struct ReadPeer {
    _unit: UnitReader,
    _directory: UnitReader,
}

impl ReadPeer {
    fn lock(build_dir: &Path, unit: &UnitFiles) -> Self {
        let directory = UnitReader::lock(&build_dir.join("debug/.cargo-build-lock"));
        Self {
            _unit: UnitReader::lock(&unit.lock()),
            _directory: directory,
        }
    }
}

#[cfg(not(target_os = "solaris"))]
struct ProbeGuard(File);

#[cfg(not(target_os = "solaris"))]
impl Drop for ProbeGuard {
    #[expect(clippy::disallowed_methods, reason = "independent process lock probes")]
    fn drop(&mut self) {
        // A parallel test can fork while this descriptor is open. Closing
        // just our copy can leave the lock held until the child calls exec.
        let _ = self.0.unlock();
    }
}

#[cfg(target_os = "solaris")]
type ProbeGuard = cargo::util::FileLock;

enum Probe {
    Shared,
    Exclusive,
}

impl Probe {
    #[cfg(not(target_os = "solaris"))]
    #[expect(clippy::disallowed_methods, reason = "independent process lock probes")]
    fn try_lock(self, path: &Path) -> Option<ProbeGuard> {
        let file = File::options()
            .read(true)
            .write(matches!(self, Self::Exclusive))
            .open(path)
            .unwrap();
        let result = match self {
            Self::Shared => file.try_lock_shared(),
            Self::Exclusive => file.try_lock(),
        };
        match result {
            Ok(()) => Some(ProbeGuard(file)),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Error(err)) => panic!("failed to lock `{}`: {err}", path.display()),
        }
    }

    // std does not implement file locks on Solaris. Use Cargo's fcntl
    // shim in this process to probe the locks held by the child.
    #[cfg(target_os = "solaris")]
    fn try_lock(self, path: &Path) -> Option<ProbeGuard> {
        assert!(path.is_file(), "missing {}", path.display());
        let fs = cargo::util::Filesystem::new(PathBuf::new());
        match self {
            Self::Shared => fs.try_open_ro_shared_create(path),
            Self::Exclusive => fs.try_open_rw_exclusive_create(path),
        }
        .unwrap()
    }
}

/// Holds a shared lock on a unit, as a concurrent build reading the unit does.
struct UnitReader {
    _file: ProbeGuard,
}

impl UnitReader {
    fn lock(lock_path: &Path) -> Self {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            if let Some(file) = Probe::Shared.try_lock(lock_path) {
                return Self { _file: file };
            }
            assert!(
                Instant::now() < deadline,
                "timed out locking `{}`",
                lock_path.display()
            );
            thread::sleep(POLL_INTERVAL);
        }
    }
}

/// The files of the library unit of a package in the build directory.
struct UnitFiles {
    unit_dir: PathBuf,
    name: String,
}

impl UnitFiles {
    #[track_caller]
    fn assert_invalid(&self) {
        if let Some(fingerprint_hash) = read_optional(&self.fingerprint_hash()) {
            assert_eq!(
                fingerprint_hash, b"",
                "fingerprint hash of `{}` is valid",
                self.name
            );
        }
    }

    #[track_caller]
    fn assert_published(&self) {
        let fingerprint_hash = fs::read(self.fingerprint_hash()).unwrap();
        assert!(
            is_lower_hex(&fingerprint_hash, 16),
            "fingerprint hash of `{}` is invalid: {fingerprint_hash:?}",
            self.name
        );
    }

    /// Finds the only library unit of `name` under `build_dir`.
    fn find(build_dir: &Path, name: &str) -> Self {
        let pattern = build_dir.join(format!("debug/build/{name}/*/fingerprint/lib-{name}"));
        let mut hash_paths = glob::glob(pattern.to_str().unwrap())
            .unwrap()
            .map(Result::unwrap);
        let hash_path = hash_paths
            .next()
            .unwrap_or_else(|| panic!("missing fingerprint for `{name}`"));
        assert!(hash_paths.next().is_none(), "multiple units for `{name}`");
        Self {
            unit_dir: hash_path.parent().unwrap().parent().unwrap().to_path_buf(),
            name: name.to_string(),
        }
    }

    fn fingerprint_dir(&self) -> PathBuf {
        self.unit_dir.join("fingerprint")
    }

    fn fingerprint_hash(&self) -> PathBuf {
        self.fingerprint_dir().join(format!("lib-{}", self.name))
    }

    fn json(&self) -> PathBuf {
        self.fingerprint_hash().with_extension("json")
    }

    fn lock(&self) -> PathBuf {
        self.unit_dir.join(".lock")
    }

    fn message_cache(&self) -> PathBuf {
        self.fingerprint_dir()
            .join(format!("output-lib-{}", self.name))
    }

    fn output_hash(&self) -> PathBuf {
        self.fingerprint_dir().join("output-hash")
    }

    /// Reads the files that make up a published unit.
    fn snapshot(&self) -> UnitSnapshot {
        UnitSnapshot {
            fingerprint_hash: read_optional(&self.fingerprint_hash()),
            json: read_optional(&self.json()),
            message_cache: read_optional(&self.message_cache()),
            output_hash: read_optional(&self.output_hash()),
        }
    }

    fn timestamp(&self) -> PathBuf {
        self.fingerprint_hash().with_extension("timestamp")
    }
}

#[derive(Debug, PartialEq)]
struct UnitSnapshot {
    fingerprint_hash: Option<Vec<u8>>,
    json: Option<Vec<u8>>,
    message_cache: Option<Vec<u8>>,
    output_hash: Option<Vec<u8>>,
}

/// Which kind of package the dependency `d` is.
#[derive(Clone, Copy)]
enum DependencyKind {
    /// A path dependency, which caches its warning.
    Path,
    /// A registry dependency, whose output goes to shared storage.
    Registry,
}

/// Check one analysis record per unit in a graph with distinct target names.
fn assert_fingerprint_log(expected: serde_json::Value) {
    let log = fs::read_to_string(paths::log_file(0)).unwrap();
    let mut targets = std::collections::BTreeMap::new();
    let mut statuses = serde_json::json!({});
    for line in log.lines() {
        let msg: serde_json::Value = serde_json::from_str(line).unwrap();
        let Some(index) = msg["index"].as_u64() else {
            continue;
        };
        match msg["reason"].as_str().unwrap() {
            "unit-registered" => {
                targets.insert(index, msg["target"]["name"].as_str().unwrap().to_owned());
            }
            "unit-fingerprint" => {
                let name = &targets[&index];
                assert!(
                    statuses[name].is_null(),
                    "duplicate record for {name}\n{log}"
                );
                statuses[name] = msg["status"].clone();
            }
            "unit-started" => assert!(!statuses[&targets[&index]].is_null(), "{log}"),
            _ => {}
        }
    }
    assert_eq!(statuses, expected, "{log}");
}

/// The unit outputs registered by each build manifest recorded since the
/// build index was last cleared.
fn build_manifests() -> Vec<Vec<String>> {
    let index = storage_dir().join("build-index");
    let prefixes = match fs::read_dir(&index) {
        Ok(prefixes) => prefixes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(err) => panic!("failed to read `{}`: {err}", index.display()),
    };
    let mut manifests = Vec::new();
    for prefix in prefixes {
        let prefix = prefix.unwrap();
        for entry in fs::read_dir(prefix.path()).unwrap() {
            let hash = format!(
                "{}{}",
                prefix.file_name().to_str().unwrap(),
                entry.unwrap().file_name().to_str().unwrap()
            );
            let manifest = fs::read(storage_object(&hash)).unwrap();
            assert_eq!(blake3::hash(&manifest).to_hex().as_str(), hash);
            let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
            let unit_outputs = manifest["unit_outputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|hash| hash.as_str().unwrap().to_string())
                .collect();
            manifests.push(unit_outputs);
        }
    }
    manifests
}

fn build_recording_wrapper() -> PathBuf {
    let wrapper = project()
        .at("recording-wrapper")
        .file("Cargo.toml", &basic_manifest("recording-wrapper", "1.0.0"))
        .file(
            "src/main.rs",
            r#"
                use std::io::Write;
                use std::path::Path;
                use std::time::{Duration, Instant};

                fn main() {
                    let mut args = std::env::args_os().skip(1).collect::<Vec<_>>();
                    // RUSTC and RUSTDOC select the driver itself, unlike RUSTC_WRAPPER.
                    if let Some(driver) = std::env::var_os("WRAPPER_DRIVER") {
                        args.insert(0, driver);
                    }
                    let crate_name = args
                        .windows(2)
                        .find(|w| w[0] == "--crate-name")
                        .map(|w| w[1].to_str().unwrap().to_string())
                        // Skip the probe for target information.
                        .filter(|name| name != "___");
                    let run = || std::process::Command::new(&args[0])
                        .args(&args[1..])
                        .status()
                        .unwrap();
                    let compiled = std::env::var("WRAPPER_PAUSE_AFTER")
                        .is_ok_and(|name| crate_name.as_ref() == Some(&name))
                        .then(run);
                    let fail_after = std::env::var("WRAPPER_FAIL_AFTER")
                        .is_ok_and(|name| crate_name.as_ref() == Some(&name));
                    if let (Some(name), Some(dir)) = (crate_name, std::env::var_os("WRAPPER_DIR")) {
                        let dir = Path::new(&dir);
                        let mut log = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(dir.join("invocations"))
                            .unwrap();
                        log.write_all(format!("{name}\n").as_bytes()).unwrap();
                        drop(log);

                        let pause = std::env::var("WRAPPER_PAUSE").unwrap_or_default();
                        if pause.split(',').any(|c| c == name) {
                            std::fs::write(dir.join(format!("{name}.entered")), "").unwrap();
                            let resume = dir.join(format!("{name}.resume"));
                            let abort = dir.join(format!("{name}.abort"));
                            let cancel = dir.join("cancel");
                            let deadline = Instant::now() + Duration::from_secs(120);
                            while !resume.exists() {
                                if abort.exists() || cancel.exists() || Instant::now() > deadline {
                                    std::fs::write(dir.join(format!("{name}.stopped")), "")
                                        .unwrap();
                                    eprintln!("stopped waiting for {}", resume.display());
                                    std::process::exit(1);
                                }
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        if std::env::var("WRAPPER_FAIL").is_ok_and(|c| c == name) {
                            eprintln!("wrapper failed to compile {name}");
                            std::process::exit(1);
                        }
                    }
                    let status = compiled.unwrap_or_else(run);
                    if fail_after && status.success() {
                        eprintln!("wrapper failed after compilation");
                        std::process::exit(1);
                    }
                    std::process::exit(status.code().unwrap_or(1));
                }
            "#,
        )
        .build();
    wrapper.cargo("build").run();
    wrapper.bin("recording-wrapper")
}

/// Builds a command that compiles through the recording wrapper.
fn cargo(p: &Project, wrapper: &Path, controls: &WrapperControls, cmd: &str) -> Execs {
    let mut execs = p.cargo(cmd);
    execs
        .env("RUSTC_WRAPPER", wrapper)
        .env("WRAPPER_DIR", &controls.dir)
        .masquerade_as_nightly_cargo(&["fine-grain-locking", "shared-object-storage"]);
    execs
}

/// Runs rustdoc through the recording wrapper.
fn cargo_doc(p: &Project, controls: &WrapperControls, cmd: &str) -> Execs {
    let mut execs = p.cargo(cmd);
    execs
        .env("RUSTDOC", recording_wrapper())
        .env(
            "WRAPPER_DRIVER",
            std::env::var_os("RUSTDOC").unwrap_or_else(|| "rustdoc".into()),
        )
        .env("WRAPPER_DIR", &controls.dir);
    execs
}

/// Forgets the build manifests recorded so far, keeping the stored objects,
/// so that [`build_manifests`] returns only those of later builds.
fn clear_build_index() {
    let index = storage_dir().join("build-index");
    match fs::remove_dir_all(&index) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => panic!("failed to remove `{}`: {err}", index.display()),
    }
}

/// Whether `path` exists, failing on anything but its absence.
fn exists(path: &Path) -> bool {
    fs::exists(path).unwrap_or_else(|err| panic!("failed to check `{}`: {err}", path.display()))
}

fn is_lower_hex(contents: &[u8], len: usize) -> bool {
    contents.len() == len
        && contents
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A successful open can mean Cargo skipped locking. Check that an
/// independent open actually conflicts before testing contention.
fn locking_supported() -> bool {
    let root = paths::root();
    let fs = cargo::util::Filesystem::new(root.clone());
    let _guard = fs.try_open_rw_exclusive_create("probe").unwrap().unwrap();
    let supported = if cfg!(target_os = "solaris") {
        // Solaris locks belong to the process, including both opens here.
        !cargo::util::flock::is_on_nfs_mount(&root)
    } else {
        fs.try_open_ro_shared_create("probe").unwrap().is_none()
    };
    if !supported {
        eprintln!("file locking is unavailable in {}", root.display());
    }
    supported
}

/// Cargo can log mixed separators on Windows, while glob returns native paths.
fn log_contains(log: &str, needle: &str) -> bool {
    if cfg!(windows) && needle.contains(['/', '\\']) {
        use snapbox::filter::normalize_paths;

        normalize_paths(log).contains(&normalize_paths(needle))
    } else {
        log.contains(needle)
    }
}

/// Returns the message of the panic in `f`.
fn panic_message(f: impl FnOnce()) -> String {
    let payload = panic::catch_unwind(AssertUnwindSafe(f)).expect_err("expected a panic");
    match payload.downcast::<String>() {
        Ok(message) => *message,
        Err(payload) => payload.downcast_ref::<&str>().unwrap().to_string(),
    }
}

fn parent_and_dependency_project(kind: DependencyKind) -> Project {
    let d_lib = WARNING_LIB;
    let d_dep = match kind {
        DependencyKind::Path => r#"d = { path = "d" }"#,
        DependencyKind::Registry => {
            Package::new("d", "0.1.0")
                .file("src/lib.rs", d_lib)
                .publish();
            r#"d = "0.1.0""#
        }
    };
    project()
        .file(
            "Cargo.toml",
            &format!(
                r#"
                    [package]
                    name = "p"
                    version = "0.1.0"
                    edition = "2015"

                    [dependencies]
                    {d_dep}
                "#
            ),
        )
        .file("src/lib.rs", "pub fn g() -> &'static str { d::f() }")
        .file("d/Cargo.toml", &basic_manifest("d", "0.1.0"))
        .file("d/src/lib.rs", d_lib)
        .build()
}

#[cargo_test]
fn process_harness_cleans_up() {
    let p = warning_project();
    let wrapper = recording_wrapper();

    // Cargo exits before printing what the test waits for.
    let controls = WrapperControls::new();
    let mut build = CargoProcess::spawn(
        cargo(&p, &wrapper, &controls, "check --no-such-flag"),
        &controls,
    );
    let message = panic_message(|| build.wait_for_stderr("Checking foo"));
    assert!(message.starts_with("cargo exited with"), "{message}");

    // Cargo takes too long, and the test fails while a wrapper is paused.
    let controls = WrapperControls::new();
    let mut execs = cargo(&p, &wrapper, &controls, "check");
    execs.env("VARIANT", "old").env("WRAPPER_PAUSE", "foo");
    let mut build = CargoProcess::spawn(execs, &controls);
    build.wait_entered("foo");
    build.timeout = Duration::from_millis(100);
    let message = panic_message(move || {
        build.wait();
    });
    assert!(
        message.starts_with("timed out waiting for cargo"),
        "{message}"
    );

    // Unwinding stopped the wrapper before it ran rustc.
    assert!(controls.stopped("foo"));
    assert_eq!(controls.pending().unwrap(), Vec::<String>::new());
    assert_eq!(controls.invocations(), ["foo"]);
    assert_eq!(
        p.glob("target/debug/build/foo/*/out/libfoo-*.rmeta")
            .count(),
        0
    );
}

/// Reads `path`, which may be absent, failing on any other error.
fn read_optional(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => panic!("failed to read `{}`: {err}", path.display()),
    }
}

/// Builds a `RUSTC_WRAPPER` that records which crates are compiled, and can
/// pause or fail the compilation of chosen crates.
///
/// The wrapper only acts when `WRAPPER_DIR` is set:
///
/// * It appends the name of every crate it compiles to `WRAPPER_DIR/invocations`,
///   ignoring the probe for target information.
/// * For crates listed in `WRAPPER_PAUSE`, it creates `WRAPPER_DIR/<crate>.entered`
///   and waits for `WRAPPER_DIR/<crate>.resume` before running rustc. If
///   `WRAPPER_DIR/<crate>.abort` or `WRAPPER_DIR/cancel` appears instead, or
///   it waits too long, it creates `WRAPPER_DIR/<crate>.stopped` and fails
///   without running rustc.
/// * `WRAPPER_PAUSE_AFTER` delays a selected pause until rustc has finished.
/// * For the crate named by `WRAPPER_FAIL`, it fails before running rustc.
///   `WRAPPER_FAIL_AFTER` instead fails after forwarding the compiler output.
fn recording_wrapper() -> PathBuf {
    static WRAPPER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    WRAPPER.get_or_init(build_recording_wrapper).clone()
}

/// Reads the reference of `unit` to its output directory, checking that it
/// names a stored object.
#[track_caller]
fn reference_to_existing_object(unit: &UnitFiles) -> String {
    let hash = fs::read(unit.output_hash()).unwrap();
    assert!(is_lower_hex(&hash, 64), "invalid reference {hash:?}");
    let hash = String::from_utf8(hash).unwrap();
    let object = fs::metadata(storage_object(&hash)).unwrap();
    assert!(object.is_file(), "object {hash} is not a file");
    hash
}

/// A project depending on the registry package `bar`, whose output depends
/// on the `VARIANT` environment variable.
fn registry_project() -> Project {
    Package::new("bar", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub const VARIANT: &str = env!("VARIANT");"#,
        )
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
                bar = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "pub const VARIANT: &str = bar::VARIANT;")
        .build()
}

fn storage_dir() -> PathBuf {
    paths::home().join(".cargo/storage/v2")
}

fn storage_object(hash: &str) -> PathBuf {
    storage_dir()
        .join("objects")
        .join(&hash[..2])
        .join(&hash[2..])
}

/// Waits until `condition` holds.
#[track_caller]
fn wait_for(desc: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {desc}");
        thread::sleep(POLL_INTERVAL);
    }
}

fn warning_project() -> Project {
    project().file("src/lib.rs", WARNING_LIB).build()
}
