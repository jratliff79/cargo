# Unstable Features

Experimental Cargo features are only available on the [nightly channel]. You
are encouraged to experiment with these features to see if they meet your
needs, and if there are any issues or problems. Check the linked tracking
issues listed below for more information on the feature, and click the GitHub
subscribe button if you want future updates.

After some period of time, if the feature does not have any major concerns, it
can be [stabilized], which will make it available on stable once the current
nightly release reaches the stable channel (anywhere from 6 to 12 weeks).

There are three different ways that unstable features can be enabled based on
how the feature works:

* New syntax in `Cargo.toml` requires a `cargo-features` key at the top of
  `Cargo.toml`, before any tables. For example:

  ```toml
  # This specifies which new Cargo.toml features are enabled.
  cargo-features = ["test-dummy-unstable"]

  [package]
  name = "my-package"
  version = "0.1.0"
  im-a-teapot = true  # This is a new option enabled by test-dummy-unstable.
  ```

* New command-line flags, options, and subcommands require the `-Z
  unstable-options` CLI option to also be included. For example, the new
  `--artifact-dir` option is only available on nightly:

  ```cargo +nightly build --artifact-dir=out -Z unstable-options```

* `-Z` command-line flags are used to enable new functionality that may not
  have an interface, or the interface has not yet been designed, or for more
  complex features that affect multiple parts of Cargo. For example, the
  [mtime-on-use](#mtime-on-use) feature can be enabled with:

  ```cargo +nightly build -Z mtime-on-use```

  Run `cargo -Z help` to see a list of flags available.

  Anything which can be configured with a `-Z` flag can also be set in the
  cargo [config file] (`.cargo/config.toml`) in the `unstable` table. For
  example:

  ```toml
  [unstable]
  mtime-on-use = true
  build-std = ["core", "alloc"]
  ```

Each new feature described below should explain how to use it.

*For the latest nightly, see the [nightly version] of this page.*

[config file]: config.md
[nightly channel]: ../../book/appendix-07-nightly-rust.html
[stabilized]: https://doc.crates.io/contrib/process/unstable.html#stabilization
[nightly version]: https://doc.rust-lang.org/nightly/cargo/reference/unstable.html

## List of unstable features

* Unstable-specific features
    * [-Z allow-features](#allow-features) --- Provides a way to restrict which unstable features are used.
* Build scripts and linking
    * [Metabuild](#metabuild) --- Provides declarative build scripts.
    * [Multiple Build Scripts](#multiple-build-scripts) --- Allows use of multiple build scripts.
    * [Any Build Script Metadata](#any-build-script-metadata) --- Allow any build script to specify env vars via `cargo::metadata=key=value`
* Resolver and features
    * [no-index-update](#no-index-update) --- Prevents cargo from updating the index cache.
    * [avoid-dev-deps](#avoid-dev-deps) --- Prevents the resolver from including dev-dependencies during resolution.
    * [minimal-versions](#minimal-versions) --- Forces the resolver to use the lowest compatible version instead of the highest.
    * [direct-minimal-versions](#direct-minimal-versions) — Forces the resolver to use the lowest compatible version instead of the highest.
    * [public-dependency](#public-dependency) --- Allows dependencies to be classified as either public or private.
    * [msrv-policy](#msrv-policy) --- MSRV-aware resolver and version selection
    * [prerelease](#prerelease) --- Allows pre-release versions to be selected with `update --precise`
    * [sbom](#sbom) --- Generates SBOM pre-cursor files for compiled artifacts
    * [feature-unification](#feature-unification) --- Enable new feature unification modes in workspaces
    * [lockfile-publish-time](#lockfile-publish-time) --- Limit resolver to packages older than the specified time
    * [version-availability](#version-availability) --- Consider availability during version selection.
* Output behavior
    * [artifact-dir](#artifact-dir) --- Adds a directory where artifacts are copied to.
    * [Different binary name](#different-binary-name) --- Assign a name to the built binary that is separate from the crate name.
    * [root-dir](#root-dir) --- Controls the root directory relative to which paths are printed
* Compile behavior
    * [mtime-on-use](#mtime-on-use) --- Updates the last-modified timestamp on every dependency every time it is used, to provide a mechanism to delete unused artifacts.
    * [build-std](#build-std) --- Builds the standard library instead of using pre-built binaries.
    * [build-std-features](#build-std-features) --- Sets features to use with the standard library.
    * [binary-dep-depinfo](#binary-dep-depinfo) --- Causes the dep-info file to track binary dependencies.
    * [checksum-freshness](#checksum-freshness) --- When passed, the decision as to whether a crate needs to be rebuilt is made using file checksums instead of the file mtime.
    * [panic-abort-tests](#panic-abort-tests) --- Allows running tests with the "abort" panic strategy.
    * [host-config](#host-config) --- Allows setting `[target]`-like configuration settings for host build targets.
    * [embed-metadata](#embed-metadata) --- If set to `no`, cargo will pass `-Zembed-metadata=no` to the compiler, which avoid embedding metadata into rlib and dylib artifacts, to save disk space.
    * [target-applies-to-host](#target-applies-to-host) --- Alters whether certain flags will be passed to host build targets.
    * [gc](#gc) --- Global cache garbage collection.
    * [open-namespaces](#open-namespaces) --- Allow multiple packages to participate in the same API namespace
    * [panic-immediate-abort](#panic-immediate-abort) --- Passes `-Cpanic=immediate-abort` to the compiler.
    * [compile-time-deps](#compile-time-deps) --- Perma-unstable feature for rust-analyzer
    * [fine-grain-locking](#fine-grain-locking) --- Use fine grain locking instead of locking the entire build cache
    * [json-target-spec](#json-target-spec) --- Allows the use of `.json` custom target specs.
    * [hint-msrv](#hint-msrv) --- Allows Cargo to set `-Zhint-msrv`
    * [shared-object-storage](#shared-object-storage) --- Deduplicates build artifacts between workspaces
    * [build-cache](#build-cache) --- Reuses compiled libraries across build directories.
    * [build-cache-script](#trusting-a-deterministic-build-script) --- Allows reuse of a trusted workspace build script's outputs.
    * [source-cache](#source-cache) --- Shares registry archives, offline index data and pinned Git sources.
* Configuration
    * [config-root](#config-root) --- Stops the search for config files at a chosen directory.
* rustdoc
    * [rustdoc-map](#rustdoc-map) --- Provides mappings for documentation to link to external sites like [docs.rs](https://docs.rs/).
    * [scrape-examples](#scrape-examples) --- Shows examples within documentation.
    * [output-format](#output-format-for-rustdoc) --- Allows documentation to also be emitted in the experimental [JSON format](https://doc.rust-lang.org/nightly/nightly-rustc/rustdoc_json_types/).
    * [rustdoc-depinfo](#rustdoc-depinfo) --- Use dep-info files in rustdoc rebuild detection.
    * [rustdoc-mergeable-info](#rustdoc-mergeable-info) --- Use rustdoc mergeable cross-crate-info files.
* `Cargo.toml` extensions
    * [Profile `rustflags` option](#profile-rustflags-option) --- Passed directly to rustc.
    * [Profile `hint-mostly-unused` option](#profile-hint-mostly-unused-option) --- Hint that a dependency is mostly unused, to optimize compilation time.
    * [Package `min-opt-level` hint](#package-min-opt-level-hint) --- Request a numeric optimization floor for one package.
    * [codegen-backend](#codegen-backend) --- Select the codegen backend used by rustc.
    * [per-package-target](#per-package-target) --- Sets the `--target` to use for each individual package.
    * [artifact dependencies](#artifact-dependencies) --- Allow build artifacts to be included into other build artifacts and build them for different targets.
    * [path bases](#path-bases) --- Named base directories for path dependencies.
    * [feature-metadata](#feature-metadata) --- Table syntax for feature definitions.
    * [`unstable-editions`](#unstable-editions) --- Allows use of editions that are not yet stable.
    * [builtin-dependencies](#builtin-dependencies) --- Allow specifying dependencies on standard library crates.
* Information and metadata
    * [unit-graph](#unit-graph) --- Emits JSON for Cargo's internal graph structure.
    * [`cargo rustc --print`](#rustc---print) --- Calls rustc with `--print` to display information from rustc.
    * [Build analysis](#build-analysis) --- Record and persist detailed build metrics across runs, with new commands to query past builds.
    * [`rustc-unicode`](#rustc-unicode) --- Enables `rustc`'s unicode error format in Cargo's error messages
    * [`term-graphics`](#term-graphics) --- Controls  graphics in its terminal output
* Configuration
    * [`cargo config`](#cargo-config) --- Adds a new subcommand for viewing config files.
* Registries
    * [publish-timeout](#publish-timeout) --- Controls the timeout between uploading the crate and being available in the index
* Other
    * [gitoxide](#gitoxide) --- Use `gitoxide` instead of `git2` for a set of operations.
    * [script](#script) --- Enable support for single-file `.rs` packages.
    * [native-completions](#native-completions) --- Move cargo shell completions to native completions.
    * [Package message format](#package-message-format) --- Message format for `cargo package`.
    * [`fix-edition`](#fix-edition) --- A permanently unstable edition migration helper.
    * [Plumbing subcommands](https://github.com/crate-ci/cargo-plumbing) --- Low, level commands that act as APIs for Cargo, like `cargo metadata`

## allow-features

This permanently-unstable flag makes it so that only a listed set of
unstable features can be used. Specifically, if you pass
`-Zallow-features=foo,bar`, you'll continue to be able to pass `-Zfoo`
and `-Zbar` to `cargo`, but you will be unable to pass `-Zbaz`. You can
pass an empty string (`-Zallow-features=`) to disallow all unstable
features.

`-Zallow-features` also restricts which unstable features can be passed
to the `cargo-features` entry in `Cargo.toml`. If, for example, you want
to allow

```toml
cargo-features = ["test-dummy-unstable"]
```

where `test-dummy-unstable` is unstable, that features would also be
disallowed by `-Zallow-features=`, and allowed with
`-Zallow-features=test-dummy-unstable`.

The list of features passed to cargo's `-Zallow-features` is also passed
to any Rust tools that cargo ends up calling (like `rustc` or
`rustdoc`). Thus, if you run `cargo -Zallow-features=`, no unstable
Cargo _or_ Rust features can be used.

## version-availability

* Tracking Issue: [#17821](https://github.com/rust-lang/cargo/issues/17821)
* RFC: [#4016](https://rust-lang.github.io/rfcs/4016-registry-crate-unavailability.html)

The `-Z version-availability` flag considers the `availability` field for index entries.
Any value for this field besides `available` or unset will be treated as unavailable.
Unavailable versions are skipped during resolution. Resolution fails if no available
version satisfies the requirement, or an unavailable version is pinned in a `Cargo.lock`.

### Added to Registry Index

#### Unavailable versions

A registry may withhold a package version by setting the `availability` field
in its index entry to a value besides `available` and also setting `"yanked": true`,
so that tools unaware of `availability` avoid the version. Yanking a package directly
does not change the value of `availability`.

An unavailable package version's `.crate` file is not served. The endpoint should
respond 404 and serve a body explaining the status and linking to a webpage about
the crate's status and/or registry policies. The body should not not name an 
alternative  download location.

When a period of unavailability ends, the registry restores the author's requested
yank state. A yank or unyank requested while the package version is unavailable
is recorded and takes effect on release.

The value of `pubtime` is not impacted by changes to the `availability` field.

### Added to Dependency Resolution

#### Unavailable versions

Unavailable versions are those that a registry has marked as
not accessible for usage. When the resolver is building the graph, it will
ignore all unavailable versions, including those that already exist
in the `Cargo.lock` file, and report an error if no other
version satisfies the requirement.

### Edit to Index Format / JSON Schema

The JSON objects should not be modified after they are added, except for the
`yanked` and `availability` fields, whose value may change at any time.

## no-index-update
* Original Issue: [#3479](https://github.com/rust-lang/cargo/issues/3479)
* Tracking Issue: [#7404](https://github.com/rust-lang/cargo/issues/7404)

The `-Z no-index-update` flag ensures that Cargo does not attempt to update
the registry index. This is intended for tools such as Crater that issue many
Cargo commands, and you want to avoid the network latency for updating the
index each time.

## mtime-on-use
* Original Issue: [#6477](https://github.com/rust-lang/cargo/pull/6477)
* Cache usage meta tracking issue: [#7150](https://github.com/rust-lang/cargo/issues/7150)

The `-Z mtime-on-use` flag is an experiment to have Cargo update the mtime of
used files to make it easier for tools like cargo-sweep to detect which files
are stale. For many workflows this needs to be set on *all* invocations of cargo.
To make this more practical setting the `unstable.mtime_on_use` flag in `.cargo/config.toml`
or the corresponding ENV variable will apply the `-Z mtime-on-use` to all
invocations of nightly cargo. (the config flag is ignored by stable)

## avoid-dev-deps
* Original Issue: [#4988](https://github.com/rust-lang/cargo/issues/4988)
* Tracking Issue: [#5133](https://github.com/rust-lang/cargo/issues/5133)

When running commands such as `cargo install` or `cargo build`, Cargo
currently requires dev-dependencies to be downloaded, even if they are not
used. The `-Z avoid-dev-deps` flag allows Cargo to avoid downloading
dev-dependencies if they are not needed. The `Cargo.lock` file will not be
generated if dev-dependencies are skipped.

## minimal-versions
* Original Issue: [#4100](https://github.com/rust-lang/cargo/issues/4100)
* Tracking Issue: [#5657](https://github.com/rust-lang/cargo/issues/5657)

> [!WARNING]
> It is not recommended to use this feature. Because it enforces minimal
> versions for all transitive dependencies, its usefulness is limited since
> not all external dependencies declare proper lower version bounds. It is
> intended that it will be changed in the future to only enforce minimal
> versions for direct dependencies.

When a `Cargo.lock` file is generated, the `-Z minimal-versions` flag will
resolve the dependencies to the minimum SemVer version that will satisfy the
requirements (instead of the greatest version).

The intended use-case of this flag is to check, during continuous integration,
that the versions specified in Cargo.toml are a correct reflection of the
minimum versions that you are actually using. That is, if Cargo.toml says
`foo = "1.0.0"` that you don't accidentally depend on features added only in
`foo 1.5.0`.

## direct-minimal-versions
* Original Issue: [#4100](https://github.com/rust-lang/cargo/issues/4100)
* Tracking Issue: [#5657](https://github.com/rust-lang/cargo/issues/5657)

When a `Cargo.lock` file is generated, the `-Z direct-minimal-versions` flag will
resolve the dependencies to the minimum SemVer version that will satisfy the
requirements (instead of the greatest version) for direct dependencies only.

The intended use-case of this flag is to check, during continuous integration,
that the versions specified in Cargo.toml are a correct reflection of the
minimum versions that you are actually using. That is, if Cargo.toml says
`foo = "1.0.0"` that you don't accidentally depend on features added only in
`foo 1.5.0`.

Indirect dependencies are resolved as normal so as not to be blocked on their
minimal version validation.

## artifact-dir
* Original Issue: [#4875](https://github.com/rust-lang/cargo/issues/4875)
* Tracking Issue: [#6790](https://github.com/rust-lang/cargo/issues/6790)

This feature allows you to specify the directory where artifacts will be copied
to after they are built. Typically artifacts are only written to the
`target/release` or `target/debug` directories. However, determining the exact
filename can be tricky since you need to parse JSON output. The `--artifact-dir`
flag makes it easier to predictably access the artifacts. Note that the
artifacts are copied, so the originals are still in the `target` directory.
Example:

```sh
cargo +nightly build --artifact-dir=out -Z unstable-options
```

This can also be specified in `.cargo/config.toml` files.

```toml
[build]
artifact-dir = "out"
```

## root-dir
* Original Issue: [#9887](https://github.com/rust-lang/cargo/issues/9887)
* Tracking Issue: None (not currently slated for stabilization)

The `-Zroot-dir` flag sets the root directory relative to which paths are printed.
This affects both diagnostics and paths emitted by the `file!()` macro.

## Metabuild
* Tracking Issue: [rust-lang/rust#49803](https://github.com/rust-lang/rust/issues/49803)
* RFC: [#2196](https://github.com/rust-lang/rfcs/blob/master/text/2196-metabuild.md)

Metabuild is a feature to have declarative build scripts. Instead of writing
a `build.rs` script, you specify a list of build dependencies in the
`metabuild` key in `Cargo.toml`. A build script is automatically generated
that runs each build dependency in order. Metabuild packages can then read
metadata from `Cargo.toml` to specify their behavior.

Include `cargo-features` at the top of `Cargo.toml`, a `metabuild` key in the
`package`, list the dependencies in `build-dependencies`, and add any metadata
that the metabuild packages require under `package.metadata`. Example:

```toml
cargo-features = ["metabuild"]

[package]
name = "mypackage"
version = "0.0.1"
metabuild = ["foo", "bar"]

[build-dependencies]
foo = "1.0"
bar = "1.0"

[package.metadata.foo]
extra-info = "qwerty"
```

Metabuild packages should have a public function called `metabuild` that
performs the same actions as a regular `build.rs` script would perform.

## Multiple Build Scripts
* Tracking Issue: [#14903](https://github.com/rust-lang/cargo/issues/14903)
* Original Pull Request: [#15630](https://github.com/rust-lang/cargo/pull/15630)

Multiple Build Scripts feature allows you to have multiple build scripts in your package.

Include `cargo-features` at the top of `Cargo.toml` and add `multiple-build-scripts` to enable feature.
Add the paths of the build scripts as an array in `package.build`. For example:

```toml
cargo-features = ["multiple-build-scripts"]

[package]
name = "mypackage"
version = "0.0.1"
build = ["foo.rs", "bar.rs"]
```

**Accessing Output Directories**:  Output directory of each build script can be accessed by using `<script-name>_OUT_DIR`
  where the `<script-name>` is the file-stem of the build script, exactly as-is.
  For example, `bar_OUT_DIR` for script at `foo/bar.rs`. (Only set during compilation, can be accessed via `env!` macro)

## Any Build Script Metadata
* Tracking Issue: [#14903](https://github.com/rust-lang/cargo/issues/3544)

Allow any build script to specify env vars via `cargo::metadata=key=value`

Depedant build scripts can access these key/value pair by reading the `CARGO_DEP_<dep>_<key>` env variable at runtime.
For build scripts of crates with a `links`, both `DEP_<links>_<key>` and `CARGO_DEP_<dep>_<key>` will be set.

Note that `dep` and `key` in `CARGO_DEP_<dep>_<key>` are uppercased and hyphens (`-`) replaced with underscores (`_`).

## public-dependency
* Tracking Issue: [#44663](https://github.com/rust-lang/rust/issues/44663)

The 'public-dependency' feature allows marking dependencies as 'public'
or 'private'. When this feature is enabled, additional information is passed to rustc to allow
the [exported_private_dependencies](../../rustc/lints/listing/warn-by-default.html#exported-private-dependencies) lint to function properly.

To enable this feature, you can either use `-Zpublic-dependency`

```sh
cargo +nightly run -Zpublic-dependency
```

or `[unstable]` table, for example,

```toml
# .cargo/config.toml
[unstable]
public-dependency = true
```

`public-dependency` could also be enabled in `cargo-features`, **though this is deprecated and will be removed soon**.

```toml
cargo-features = ["public-dependency"]

[dependencies]
my_dep = { version = "1.2.3", public = true }
private_dep = "2.0.0" # Will be 'private' by default
```

Documentation updates:
- For workspace's "The `dependencies` table" section, include `public` as an unsupported field for `workspace.dependencies`
- Required MSRV for use of `public` is 1.83 (see [#14507](https://github.com/rust-lang/cargo/pull/14507))

## msrv-policy
- [RFC: MSRV-aware Resolver](https://rust-lang.github.io/rfcs/3537-msrv-resolver.html)
- [#9930](https://github.com/rust-lang/cargo/issues/9930) (MSRV-aware resolver)

Catch-all unstable feature for MSRV-aware cargo features under
[RFC 2495](https://github.com/rust-lang/rfcs/pull/2495).

### MSRV-aware cargo add

This was stabilized in 1.79 in [#13608](https://github.com/rust-lang/cargo/pull/13608).

### MSRV-aware resolver

This was stabilized in 1.84 in [#14639](https://github.com/rust-lang/cargo/pull/14639).

### Convert `incompatible_toolchain` error into a lint

Unimplemented

### `--update-rust-version` flag for `cargo add`, `cargo update`

Unimplemented

### `package.rust-version = "toolchain"`

Unimplemented

### Update `cargo new` template to set `package.rust-version = "toolchain"`

Unimplemented

## prerelease

* Tracking Issue: [#13290](https://github.com/rust-lang/cargo/issues/13290)
* RFC: [#3493](https://github.com/rust-lang/rfcs/pull/3493)

The `-Zprerelease` flag allows pre-release versions to be selected with `update --precise`
even when a pre-release is not specified by a projects `Cargo.toml`.

Take for example this `Cargo.toml`.

```toml
[dependencies]
my-dependency = "0.1.1"
```

It's possible to update `my-dependency` to a pre-release with `update -Zprerelease my-dependency --precise 0.1.2-pre.0`.
This is because `0.1.2-pre.0` is considered compatible with `0.1.1`.
It would not be possible to upgrade to `0.2.0-pre.0` from `0.1.1` in the same way.
Subsequent `cargo` commands must also pass `-Zprerelease` to keep the locked pre-release.
Without the flag, Cargo considers `0.1.2-pre.0` incompatible with `0.1.1` again
and may either downgrade `my-dependency` back to `0.1.1` or fail with a resolution error.

The same pre-release matching also applies when matching `[patch]` entries against dependency requirements.

## sbom
* Tracking Issue: [#13709](https://github.com/rust-lang/cargo/pull/13709)
* RFC: [#3553](https://github.com/rust-lang/rfcs/pull/3553)

The `sbom` build config allows to generate so-called SBOM pre-cursor files
alongside each compiled artifact. A Software Bill Of Material (SBOM) tool can
incorporate these generated files to collect important information from the cargo
build process that are difficult or impossible to obtain in another way.

To enable this feature either set the `sbom` field in the `.cargo/config.toml`

```toml
[unstable]
sbom = true

[build]
sbom = true
```

or set the `CARGO_BUILD_SBOM` environment variable to `true`. The functionality
is available behind the flag `-Z sbom`.

The generated output files are in JSON format and follow the naming scheme
`<artifact>.cargo-sbom.json`. The JSON file contains information about dependencies,
target, features and the used `rustc` compiler.

SBOM pre-cursor files are generated for all executable and linkable outputs
that are uplifted into the target or artifact directories.

### Environment variables Cargo sets for crates

* `CARGO_SBOM_PATH` -- a list of generated SBOM precursor files, separated by the platform PATH separator. The list can be split with `std::env::split_paths`.

### SBOM pre-cursor schema

```json5
{
  // Schema version.
  "version": 1,
  // Index into the crates array for the root crate.
  "root": 0,
  // Array of all crates. There may be duplicates of the same crate if that
  // crate is compiled differently (different opt-level, features, etc).
  "crates": [
    {
      // Fully qualified package ID specification
      "id": "path+file:///sample-package#0.1.0",
      // List of target kinds: bin, lib, rlib, dylib, cdylib, staticlib, proc-macro, example, test, bench, custom-build
      "kind": ["bin"],
      // Enabled feature flags.
      "features": [],
      // Dependencies for this crate.
      "dependencies": [
        {
          // Index in to the crates array.
          "index": 1,
          // Dependency kind:
          // Normal: A dependency linked to the artifact produced by this crate.
          // Build: A compile-time dependency used to build this crate (build-script or proc-macro).
          "kind": "normal"
        },
        {
          // A crate can depend on another crate with both normal and build edges.
          "index": 1,
          "kind": "build"
        }
      ]
    },
    {
      "id": "registry+https://github.com/rust-lang/crates.io-index#zerocopy@0.8.16",
      "kind": ["bin"],
      "features": [],
      "dependencies": []
    }
  ],
  // Information about rustc used to perform the compilation.
  "rustc": {
    // Compiler version
    "version": "1.86.0-nightly",
    // Compiler wrapper
    "wrapper": null,
    // Compiler workspace wrapper
    "workspace_wrapper": null,
    // Commit hash for rustc
    "commit_hash": "bef3c3b01f690de16738b1c9f36470fbfc6ac623",
    // Host target tuple
    "host": "x86_64-pc-windows-msvc",
    // Verbose version string: `rustc -vV`
    "verbose_version": "rustc 1.86.0-nightly (bef3c3b01 2025-02-04)\nbinary: rustc\ncommit-hash: bef3c3b01f690de16738b1c9f36470fbfc6ac623\ncommit-date: 2025-02-04\nhost: x86_64-pc-windows-msvc\nrelease: 1.86.0-nightly\nLLVM version: 19.1.7\n"
  }
}
```

## build-std
* Tracking Repository: <https://github.com/rust-lang/wg-cargo-std-aware>

The `build-std` feature enables Cargo to compile the standard library itself as
part of a crate graph compilation. This feature has also historically been known
as "std-aware Cargo". This feature is still in very early stages of development,
and is also a possible massive feature addition to Cargo. This is a very large
feature to document, even in the minimal form that it exists in today, so if
you're curious to stay up to date you'll want to follow the [tracking
repository](https://github.com/rust-lang/wg-cargo-std-aware) and its set of
issues.

The functionality implemented today is behind a flag called `-Z build-std`. This
flag indicates that Cargo should compile the standard library from source code
using the same profile as the main build itself. Note that for this to work you
need to have the source code for the standard library available, and at this
time the only supported method of doing so is to add the `rust-src` rust rustup
component:

```console
$ rustup component add rust-src --toolchain nightly
```

Usage looks like:

```console
$ cargo new foo
$ cd foo
$ cargo +nightly run -Z build-std --target x86_64-unknown-linux-gnu
   Compiling core v0.0.0 (...)
   ...
   Compiling foo v0.1.0 (...)
    Finished dev [unoptimized + debuginfo] target(s) in 21.00s
     Running `target/x86_64-unknown-linux-gnu/debug/foo`
Hello, world!
```

Here we recompiled the standard library in debug mode with debug assertions
(like `src/main.rs` is compiled) and everything was linked together at the end.

Using `-Z build-std` will implicitly compile the stable crates `core`, `std`,
`alloc`, and `proc_macro`. If you're using `cargo test` it will also compile the
`test` crate. If you're working with an environment which does not support some
of these crates, then you can pass an argument to `-Zbuild-std` as well:

```console
$ cargo +nightly build -Z build-std=core,alloc
```

The value here is a comma-separated list of standard library crates to build.

### Requirements

As a summary, a list of requirements today to use `-Z build-std` are:

* You must install libstd's source code through `rustup component add rust-src`
* You must use both a nightly Cargo and a nightly rustc
* The `-Z build-std` flag must be passed to all `cargo` invocations.

### Reporting bugs and helping out

The `-Z build-std` feature is in the very early stages of development! This
feature for Cargo has an extremely long history and is very large in scope, and
this is just the beginning. If you'd like to report bugs please either report
them to:

* Cargo --- <https://github.com/rust-lang/cargo/issues/new> --- for implementation bugs
* The tracking repository ---
  <https://github.com/rust-lang/wg-cargo-std-aware/issues/new> --- for larger design
  questions.

Also if you'd like to see a feature that's not yet implemented and/or if
something doesn't quite work the way you'd like it to, feel free to check out
the [issue tracker](https://github.com/rust-lang/wg-cargo-std-aware/issues) of
the tracking repository, and if it's not there please file a new issue!

### `build-std=always`

Build-std is currently in the process of migrating its implementation. The UI
will consist of cargo configuration keys that will replace `-Zbuild-std`:

```
[build]
build-std = { when = "always", crates = "std" }
```

See the [`build-std=always` RFC](https://rust-lang.github.io/rfcs/3874-build-std-always.html#standard-library-crate-stability) for more details.

## build-std-features
* Tracking Repository: <https://github.com/rust-lang/wg-cargo-std-aware>

This flag is a sibling to the `-Zbuild-std` feature flag. This will configure
the features enabled for the standard library itself when building the standard
library. The default enabled features, at this time, are `backtrace` and
`panic-unwind`. This flag expects a comma-separated list and, if provided, will
override the default list of features enabled.

## binary-dep-depinfo
* Tracking rustc issue: [#63012](https://github.com/rust-lang/rust/issues/63012)

The `-Z binary-dep-depinfo` flag causes Cargo to forward the same flag to
`rustc` which will then cause `rustc` to include the paths of all binary
dependencies in the "dep info" file (with the `.d` extension). Cargo then uses
that information for change-detection (if any binary dependency changes, then
the crate will be rebuilt). The primary use case is for building the compiler
itself, which has implicit dependencies on the standard library that would
otherwise be untracked for change-detection.

## checksum-freshness
* Tracking issue: [#14136](https://github.com/rust-lang/cargo/issues/14136)

The `-Z checksum-freshness` flag will replace the use of file mtimes in cargo's
fingerprints with a file checksum value. This is most useful on systems with a poor
mtime implementation, or in CI/CD. The checksum algorithm can change without notice
between cargo versions. Fingerprints are used by cargo to determine when a crate needs to be rebuilt.

For the time being files ingested by build script will continue to use mtimes, even when `checksum-freshness`
is enabled. This is not intended as a long term solution.

```toml
# .cargo/config.toml
[unstable]
checksum-freshness = true

[build]
fingerprint = "content"
```

### `build.fingerprint`

* Type: string
* Default: `"mtime"`
* Environment: `CARGO_BUILD_FINGERPRINT`

Select the method used for detecting when a build should occur based on source input changes.

* `mtime`: Last modified time of the input
* `content`: Checksum of the input

> [!NOTE]
> This does not affect the build script `cargo::rerun-if-changed` directive.

## panic-abort-tests
* Tracking Issue: [#67650](https://github.com/rust-lang/rust/issues/67650)
* Original Pull Request: [#7460](https://github.com/rust-lang/cargo/pull/7460)

The `-Z panic-abort-tests` flag will enable nightly support to compile test
harness crates with `-Cpanic=abort`. Without this flag Cargo will compile tests,
and everything they depend on, with `-Cpanic=unwind` because it's the only way
`test`-the-crate knows how to operate. As of [rust-lang/rust#64158], however,
the `test` crate supports `-C panic=abort` with a test-per-process, and can help
avoid compiling crate graphs multiple times.

It's currently unclear how this feature will be stabilized in Cargo, but we'd
like to stabilize it somehow!

[rust-lang/rust#64158]: https://github.com/rust-lang/rust/pull/64158

## target-applies-to-host
* Original Pull Request: [#9322](https://github.com/rust-lang/cargo/pull/9322)
* Tracking Issue: [#9453](https://github.com/rust-lang/cargo/issues/9453)

Historically, Cargo's behavior for whether the `linker` and `rustflags`
configuration options from environment variables and
[`[target]`](config.md#target) are respected for build scripts, plugins,
and other artifacts that are _always_ built for the host platform has
been somewhat inconsistent.
When `--target` is _not_ passed, Cargo respects the same `linker` and
`rustflags` for build scripts as for all other compile artifacts. When
`--target` _is_ passed, however, Cargo respects `linker` from
[`[target.<host tuple>]`](config.md#targettuplelinker), and does not
pick up any `rustflags` configuration.
This dual behavior is confusing, but also makes it difficult to correctly
configure builds where the host tuple and the [target tuple] happen to
be the same, but artifacts intended to run on the build host should still
be configured differently.

`-Ztarget-applies-to-host` enables the top-level
`target-applies-to-host` setting in Cargo configuration files which
allows users to opt into different (and more consistent) behavior for
these properties. When `target-applies-to-host` is unset, or set to
`true`, in the configuration file, the existing Cargo behavior is
preserved (though see `-Zhost-config`, which changes that default). When
it is set to `false`, no options from `[target.<host tuple>]`,
`RUSTFLAGS`, or `[build]` are respected for host artifacts regardless of
whether `--target` is passed to Cargo. To customize artifacts intended
to be run on the host, use `[host]` ([`host-config`](#host-config)).

In the future, `target-applies-to-host` may end up defaulting to `false`
to provide more sane and consistent default behavior.

```toml
# config.toml
target-applies-to-host = false
```

```console
cargo +nightly -Ztarget-applies-to-host build --target x86_64-unknown-linux-gnu
```

## host-config
* Original Pull Request: [#9322](https://github.com/rust-lang/cargo/pull/9322)
* Tracking Issue: [#9452](https://github.com/rust-lang/cargo/issues/9452)

The `host` key in a config file can be used to pass flags to host build targets
such as build scripts that must run on the host system instead of the target
system when cross compiling. It supports both generic and host arch specific
tables. Matching host arch tables take precedence over generic host tables.

It requires the `-Zhost-config` and `-Ztarget-applies-to-host`
command-line options to be set, and that `target-applies-to-host =
false` is set in the Cargo configuration file.

```toml
# config.toml
[host]
linker = "/path/to/host/linker"
runner = "host-runner"
[host.x86_64-unknown-linux-gnu]
linker = "/path/to/host/arch/linker"
runner = "host-arch-runner"
rustflags = ["-Clink-arg=--verbose"]
[target.x86_64-unknown-linux-gnu]
linker = "/path/to/target/linker"
```

The `host.runner` setting wraps execution of host build targets such as build
scripts, similar to how `target.<tuple>.runner` wraps `cargo run`/`test`/`bench`.

The generic `host` table above will be entirely ignored when building on an
`x86_64-unknown-linux-gnu` host as the `host.x86_64-unknown-linux-gnu` table
takes precedence.

Setting `-Zhost-config` changes the default for `target-applies-to-host` to
`false` from `true`.

```console
cargo +nightly -Ztarget-applies-to-host -Zhost-config build --target x86_64-unknown-linux-gnu
```

## unit-graph
* Tracking Issue: [#8002](https://github.com/rust-lang/cargo/issues/8002)

The `--unit-graph` flag can be passed to any build command (`build`, `check`,
`run`, `test`, `bench`, `doc`, etc.) to emit a JSON object to stdout which
represents Cargo's internal unit graph. Nothing is actually built, and the
command returns immediately after printing. Each "unit" corresponds to an
execution of the compiler. These objects also include which unit each unit
depends on.

```
cargo +nightly build --unit-graph -Z unstable-options
```

This structure provides a more complete view of the dependency relationship as
Cargo sees it. In particular, the "features" field supports the new feature
resolver where a dependency can be built multiple times with different
features. `cargo metadata` fundamentally cannot represent the relationship of
features between different dependency kinds, and features now depend on which
command is run and which packages and targets are selected. Additionally it
can provide details about intra-package dependencies like build scripts or
tests.

The following is a description of the JSON structure:

```javascript
{
  /* Version of the JSON output structure. If any backwards incompatible
     changes are made, this value will be increased.
  */
  "version": 1,
  /* Array of all build units. */
  "units": [
    {
      /* An opaque string which indicates the package.
         Information about the package can be obtained from `cargo metadata`.
      */
      "pkg_id": "my-package 0.1.0 (path+file:///path/to/my-package)",
      /* The Cargo target. See the `cargo metadata` documentation for more
         information about these fields.
         https://doc.rust-lang.org/cargo/commands/cargo-metadata.html
      */
      "target": {
        "kind": ["lib"],
        "crate_types": ["lib"],
        "name": "my_package",
        "src_path": "/path/to/my-package/src/lib.rs",
        "edition": "2018",
        "test": true,
        "doctest": true
      },
      /* The profile settings for this unit.
         These values may not match the profile defined in the manifest.
         Units can use modified profile settings. For example, the "panic"
         setting can be overridden for tests to force it to "unwind".
      */
      "profile": {
        /* The profile name these settings are derived from. */
        "name": "dev",
        /* The optimization level as a string. */
        "opt_level": "0",
        /* The LTO setting as a string. */
        "lto": "false",
        /* The codegen units as an integer.
           `null` if it should use the compiler's default.
        */
        "codegen_units": null,
        /* The debug information level as an integer.
           `null` if it should use the compiler's default (0).
        */
        "debuginfo": 2,
        /* Whether or not debug-assertions are enabled. */
        "debug_assertions": true,
        /* Whether or not overflow-checks are enabled. */
        "overflow_checks": true,
        /* Whether or not rpath is enabled. */
        "rpath": false,
        /* Whether or not incremental is enabled. */
        "incremental": true,
        /* The panic strategy, "unwind" or "abort". */
        "panic": "unwind"
      },
      /* Which platform this target is being built for.
         A value of `null` indicates it is for the host.
         Otherwise it is a string of the target tuple (such as
         "x86_64-unknown-linux-gnu").
      */
      "platform": null,
      /* The "mode" for this unit. Valid values:

         * "test" --- Build using `rustc` as a test.
         * "build" --- Build using `rustc`.
         * "check" --- Build using `rustc` in "check" mode.
         * "doc" --- Build using `rustdoc`.
         * "doctest" --- Test using `rustdoc`.
         * "run-custom-build" --- Represents the execution of a build script.
      */
      "mode": "build",
      /* Array of features enabled on this unit as strings. */
      "features": ["somefeat"],
      /* Whether or not this is a standard-library unit,
         part of the unstable build-std feature.
         If not set, treat as `false`.
      */
      "is_std": false,
      /* Array of dependencies of this unit. */
      "dependencies": [
        {
          /* Index in the "units" array for the dependency. */
          "index": 1,
          /* The name that this dependency will be referred as. */
          "extern_crate_name": "unicode_xid",
          /* Whether or not this dependency is "public",
             part of the unstable public-dependency feature.
             If not set, the public-dependency feature is not enabled.
          */
          "public": false,
          /* Whether or not this dependency is injected into the prelude,
             currently used by the build-std feature.
             If not set, treat as `false`.
          */
          "noprelude": false
        }
      ]
    },
    // ...
  ],
  /* Array of indices in the "units" array that are the "roots" of the
     dependency graph.
  */
  "roots": [0],
}
```

## Profile `rustflags` option
* Original Issue: [rust-lang/cargo#7878](https://github.com/rust-lang/cargo/issues/7878)
* Tracking Issue: [rust-lang/cargo#10271](https://github.com/rust-lang/cargo/issues/10271)

This feature provides a new option in the `[profile]` section to specify flags
that are passed directly to rustc.
This can be enabled like so:

```toml
cargo-features = ["profile-rustflags"]

[package]
# ...

[profile.release]
rustflags = [ "-C", "..." ]
```

To set this in a profile in Cargo configuration, you need to use either
`-Z profile-rustflags` or `[unstable]` table to enable it. For example,

```toml
# .cargo/config.toml
[unstable]
profile-rustflags = true

[profile.release]
rustflags = [ "-C", "..." ]
```

## Profile `hint-mostly-unused` option
* Tracking Issue: [#15644](https://github.com/rust-lang/cargo/issues/15644)

This feature provides a new option in the `[profile]` section to enable the
rustc `hint-mostly-unused` option. This is primarily useful to enable for
specific dependencies:

```toml
[profile.dev.package.huge-mostly-unused-dependency]
hint-mostly-unused = true
```

To enable this feature, pass `-Zprofile-hint-mostly-unused`. However, since
this option is a hint, using it without passing `-Zprofile-hint-mostly-unused`
will only warn and ignore the profile option. Versions of Cargo prior to the
introduction of this feature will give an "unused manifest key" warning, but
will otherwise function without erroring. This allows using the hint in a
crate's `Cargo.toml` without mandating the use of a newer Cargo to build it.

A crate can also provide this hint automatically for crates that depend on it,
using the `[hints]` table (which will likewise be ignored by older Cargo):

```toml
[hints]
mostly-unused = true
```

This will cause the crate to default to hint-mostly-unused, unless overridden
via `profile`, which takes precedence, and which can only be specified in the
top-level crate being built.

### Documentation updates

#### hint-mostly-unused

*as a new ["Profile settings" entry](./profiles.html#profile-settings)*

The `hint-mostly-unused` setting controls the [`-Zhint-mostly-unused` flag]
which indicates that most of a crate's API surface will go unused by anything
depending on it. This hint can speed up the build by attempting to minimize
compilation time for items that aren't used at all. Misapplication to crates
that don't fit that criteria can slow down the build rather than speeding it
up.

The valid options are:

* `true`: enabled
* `false`: disabled

The default is the crate's [`mostly-unused` hint](#mostly-unused), or `false`
if the crate does not set the hint.

This is primarily useful to enable for specific dependencies:

```toml
[profile.dev.package.huge-mostly-unused-dependency]
hint-mostly-unused = true
```

The [`blanket_hint_mostly_unused`] lint warns when this setting is applied to
all dependencies.

[`-Zhint-mostly-unused` flag]: ../../unstable-book/compiler-flags/hint-mostly-unused.html
[`blanket_hint_mostly_unused`]: lints.md#blanket_hint_mostly_unused

#### `mostly-unused`

*as a new subsection of ["The `[hints]` section"](./manifest.html#the-hints-section),
which would gain one subsection per hint*

The `mostly-unused` hint indicates that most of this crate's API surface will
go unused by anything depending on it. A crate can provide this hint
automatically for crates that depend on it:

```toml
# In example-dependency's Cargo.toml
[hints]
mostly-unused = true
```

This will cause the crate to default to
[`hint-mostly-unused`](#hint-mostly-unused). A `hint-mostly-unused` setting in
a [profile](profiles.md) takes precedence over the hint. Only the workspace
root `Cargo.toml` and [Cargo configuration](config.md#profile) can set
profiles:

```toml
# This package uses most of `example-dependency`, so the hint does not apply.
[profile.dev.package.example-dependency]
hint-mostly-unused = false
```

The valid values are `true` and `false`. Cargo warns about and ignores any
other value.

A hint only applies to the package that sets it, not to its dependencies.

Only use this hint when you expect most dependents to use a small part of the
crate. Otherwise, the hint may slow down their builds.

## Package `min-opt-level` hint
* Tracking Issue: [#17334](https://github.com/rust-lang/cargo/issues/17334)
* RFC: [#3924](https://github.com/rust-lang/rfcs/pull/3924)

This feature adds the `min-opt-level` key to the `[hints]` table. It lets a
package set the lowest optimization level that Cargo will use to build it:

```toml
[hints]
min-opt-level = 2
```

To enable this feature, pass `-Zhint-min-opt-level`. Without the flag, Cargo
warns and ignores the hint. Versions of Cargo prior to the introduction of this
feature will give an "unused manifest key" warning, but will otherwise function
without erroring. This means using the hint does not change the package's MSRV.

### Documentation updates

#### `min-opt-level`

*as a new subsection of ["The `[hints]` section"](./manifest.html#the-hints-section),
which would gain one subsection per hint*

The `min-opt-level` hint sets the lowest [`opt-level`](profiles.md#opt-level)
that Cargo will use to build this package. Some packages are very slow without
optimization, or take longer to build without it. Such a package can ask for a
minimum optimization level:

```toml
# In example-dependency's Cargo.toml
[hints]
min-opt-level = 2
```

The valid values are `0`, `1`, `2`, and `3`. Cargo warns about and ignores any
other value. The `"s"` and `"z"` levels are not valid, because they cannot be
compared with the numeric levels, and the top-level package is in a better
position to choose them.

When the selected [profile](profiles.md) has a lower `opt-level` than the hint,
Cargo builds the package at the hinted level instead. When the profile has a
higher `opt-level`, Cargo keeps the higher level. This is true whether the
profile's `opt-level` is the default or is set by the user. It also applies to
the `opt-level = 0` default for
[build dependencies](profiles.md#build-dependencies).

The top-level package can override a hint with a profile
[override](profiles.md#overrides). Any `opt-level` set in a `package` table, in
the `"*"` package, or in the `build-override` table takes precedence over the
hint. Setting `opt-level = "s"` or `"z"` in the profile also takes precedence,
because a package that optimizes for size usually wants its dependencies to do
the same.

```toml
# Does not lower the `opt-level` below a dependency's hint.
[profile.dev]
opt-level = 0

# Overrides the hint for the `example-dependency` package.
[profile.dev.package.example-dependency]
opt-level = 0

# Overrides the hint for all dependencies.
[profile.dev.package."*"]
opt-level = 1
```

A hint only applies to the package that sets it, not to its dependencies. If
the slow code is in a dependency, that dependency needs to set its own hint.

Only use this hint when optimizing the package makes a full build faster, or
when the package is many times slower without optimization.

## rustdoc-map
* Tracking Issue: [#8296](https://github.com/rust-lang/cargo/issues/8296)

This feature adds configuration settings that are passed to `rustdoc` so that
it can generate links to dependencies whose documentation is hosted elsewhere
when the dependency is not documented. First, add this to `.cargo/config`:

```toml
[doc.extern-map.registries]
crates-io = "https://docs.rs/"
```

Then, when building documentation, use the following flags to cause links
to dependencies to link to [docs.rs](https://docs.rs/):

```
cargo +nightly doc --no-deps -Zrustdoc-map
```

The `registries` table contains a mapping of registry name to the URL to link
to. The URL may have the markers `{pkg_name}` and `{version}` which will get
replaced with the corresponding values. If neither are specified, then Cargo
defaults to appending `{pkg_name}/{version}/` to the end of the URL.

Another config setting is available to redirect standard library links. By
default, rustdoc creates links to <https://doc.rust-lang.org/nightly/>. To
change this behavior, use the `doc.extern-map.std` setting:

```toml
[doc.extern-map]
std = "local"
```

A value of `"local"` means to link to the documentation found in the `rustc`
sysroot. If you are using rustup, this documentation can be installed with
`rustup component add rust-docs`.

The default value is `"remote"`.

The value may also take a URL for a custom location.

## per-package-target
* Tracking Issue: [#9406](https://github.com/rust-lang/cargo/pull/9406)
* Original Pull Request: [#9030](https://github.com/rust-lang/cargo/pull/9030)
* Original Issue: [#7004](https://github.com/rust-lang/cargo/pull/7004)

The `per-package-target` feature adds two keys to the manifest:
`package.default-target` and `package.forced-target`. The first makes
the package be compiled by default (ie. when no `--target` argument is
passed) for some target. The second one makes the package always be
compiled for the target.

Example:

```toml
[package]
forced-target = "wasm32-unknown-unknown"
```

In this example, the crate is always built for
`wasm32-unknown-unknown`, for instance because it is going to be used
as a plugin for a main program that runs on the host (or provided on
the command line) target.

## artifact-dependencies

* Tracking Issue: [#9096](https://github.com/rust-lang/cargo/pull/9096)
* Original Pull Request: [#9992](https://github.com/rust-lang/cargo/pull/9992)

Artifact dependencies allow Cargo packages to depend on `bin`, `cdylib`, and `staticlib` crates,
and use the artifacts built by those crates at compile time.

Run `cargo` with `-Z bindeps` to enable this functionality.

### artifact-dependencies: Dependency declarations

Artifact-dependencies adds the following keys to a dependency declaration in `Cargo.toml`:

- `artifact` --- This specifies the [Cargo Target](cargo-targets.md) to build.
  Normally without this field, Cargo will only build the `[lib]` target from a dependency.
  This field allows specifying which target will be built, and made available as a binary at build time:

  * `"bin"` --- Compiled executable binaries, corresponding to all of the `[[bin]]` sections in the dependency's manifest.
  * `"bin:<bin-name>"` --- Compiled executable binary, corresponding to a specific binary target specified by the given `<bin-name>`.
  * `"cdylib"` --- A C-compatible dynamic library, corresponding to a `[lib]` section with `crate-type = ["cdylib"]` in the dependency's manifest.
  * `"staticlib"` --- A C-compatible static library, corresponding to a `[lib]` section with `crate-type = ["staticlib"]` in the dependency's manifest.

  The `artifact` value can be a string, or it can be an array of strings to specify multiple targets.

  Example:

  ```toml
  [dependencies]
  bar = { version = "1.0", artifact = "staticlib" }
  zoo = { version = "1.0", artifact = ["bin:cat", "bin:dog"]}
  ```

- `lib` --- This is a Boolean value which indicates whether or not to also build the dependency's library as a normal Rust `lib` dependency.
  This field can only be specified when `artifact` is specified.

  The default for this field is `false` when `artifact` is specified.
  If this is set to `true`, then the dependency's `[lib]` target will also be built for the platform target the declaring package is being built for.
  This allows the package to use the dependency from Rust code like a normal dependency in addition to an artifact dependency.

  Example:

  ```toml
  [dependencies]
  bar = { version = "1.0", artifact = "bin", lib = true }
  ```

- `target` --- The platform target to build the dependency for.
  This field can only be specified when `artifact` is specified.

  The default if this is not specified depends on the dependency kind.
  For build dependencies, it will be built for the host target.
  For all other dependencies, it will be built for the same targets the declaring package is built for.

  For a build dependency, this can also take the special value of `"target"` which means to build the dependency for the same targets that the package is being built for.

  ```toml
  [build-dependencies]
  bar = { version = "1.0", artifact = "cdylib", target = "wasm32-unknown-unknown"}
  same-target = { version = "1.0", artifact = "bin", target = "target" }
  ```

### artifact-dependencies: Environment variables

After building an artifact dependency, Cargo provides the following environment variables that you can use to access the artifact:

- `CARGO_<ARTIFACT-TYPE>_DIR_<DEP>` --- This is the directory containing all the artifacts from the dependency.

  `<ARTIFACT-TYPE>` is the `artifact` specified for the dependency (uppercased as in `CDYLIB`, `STATICLIB`, or `BIN`) and `<DEP>` is the name of the dependency.
  As with other Cargo environment variables, dependency names are converted to uppercase, with dashes replaced by underscores.

  If your manifest renames the dependency, `<DEP>` corresponds to the name you specify, not the original package name.

- `CARGO_<ARTIFACT-TYPE>_FILE_<DEP>_<NAME>` --- This is the full path to the artifact.

  `<ARTIFACT-TYPE>` is the `artifact` specified for the dependency (uppercased as above), `<DEP>` is the name of the dependency (transformed as above), and `<NAME>` is the name of the artifact from the dependency.

  Note that `<NAME>` is not modified in any way from the `name` specified in the crate supplying the artifact, or the crate name if not specified; for instance, it may be in lowercase, or contain dashes.

  For convenience, if the artifact name matches the original package name, cargo additionally supplies a copy of this variable with the `_<NAME>` suffix omitted.
  For instance, if the `cmake` crate supplies a binary named `cmake`, Cargo supplies both `CARGO_BIN_FILE_CMAKE` and `CARGO_BIN_FILE_CMAKE_cmake`.

For each kind of dependency, these variables are supplied to the same part of the build process that has access to that kind of dependency:

- For build-dependencies, these variables are supplied to the `build.rs` script, and can be accessed using [`std::env::var_os`](https://doc.rust-lang.org/std/env/fn.var_os.html).
  (As with any OS file path, these may or may not be valid UTF-8.)
- For normal dependencies, these variables are supplied during the compilation of the crate, and can be accessed using the [`env!`] macro.
- For dev-dependencies, these variables are supplied during the compilation of examples, tests, and benchmarks, and can be accessed using the [`env!`] macro.

[`env!`]: https://doc.rust-lang.org/std/macro.env.html

### artifact-dependencies: Examples

#### Example: use a binary executable from a build script

In the `Cargo.toml` file, you can specify a dependency on a binary to make available for a build script:

```toml
[build-dependencies]
some-build-tool = { version = "1.0", artifact = "bin" }
```

Then inside the build script, the binary can be executed at build time:

```rust
fn main() {
    let build_tool = std::env::var_os("CARGO_BIN_FILE_SOME_BUILD_TOOL").unwrap();
    let status = std::process::Command::new(build_tool)
        .arg("do-stuff")
        .status()
        .unwrap();
    if !status.success() {
        eprintln!("failed!");
        std::process::exit(1);
    }
}
```

#### Example: use _cdylib_ artifact in build script

The `Cargo.toml` in the consuming package, building the `bar` library as `cdylib`
for a specific build target…

```toml
[build-dependencies]
bar = { artifact = "cdylib", version = "1.0", target = "wasm32-unknown-unknown" }
```

…along with the build script in `build.rs`.

```rust
fn main() {
    wasm::run_file(std::env::var("CARGO_CDYLIB_FILE_BAR").unwrap());
}
```

#### Example: use _binary_ artifact and its library in a binary

The `Cargo.toml` in the consuming package, building the `bar` binary for inclusion
as artifact while making it available as library as well…

```toml
[dependencies]
bar = { artifact = "bin", version = "1.0", lib = true }
```

…along with the executable using `main.rs`.

```rust
fn main() {
    bar::init();
    command::run(env!("CARGO_BIN_FILE_BAR"));
}
```

## publish-timeout
* Tracking Issue: [11222](https://github.com/rust-lang/cargo/issues/11222)

The `publish.timeout` key in a config file can be used to control how long
`cargo publish` waits between posting a package to the registry and it being
available in the local index.

A timeout of `0` prevents any checks from occurring. The current default is
`60` seconds.

It requires the `-Zpublish-timeout` command-line options to be set.

```toml
# config.toml
[publish]
timeout = 300  # in seconds
```

## `cargo config`

* Original Issue: [#2362](https://github.com/rust-lang/cargo/issues/2362)
* Tracking Issue: [#9301](https://github.com/rust-lang/cargo/issues/9301)

The `cargo config` subcommand provides a way to display the configuration
files that cargo loads. It currently includes the `get` subcommand which
can take an optional config value to display.

```console
cargo +nightly -Zunstable-options config get build.rustflags
```

If no config value is included, it will display all config values. See the
`--help` output for more options available.

## rustc `--print`

* Tracking Issue: [#9357](https://github.com/rust-lang/cargo/issues/9357)

`cargo rustc --print=VAL` forwards the `--print` flag to `rustc` in order to
extract information from `rustc`. This runs `rustc` with the corresponding
[`--print`](https://doc.rust-lang.org/rustc/command-line-arguments.html#--print-print-compiler-information)
flag, and then immediately exits without compiling. Exposing this as a cargo
flag allows cargo to inject the correct target and RUSTFLAGS based on the
current configuration.

The primary use case is to run `cargo rustc --print=cfg` to get config values
for the appropriate target and influenced by any other RUSTFLAGS.


## Different binary name

* Tracking Issue: [#9778](https://github.com/rust-lang/cargo/issues/9778)
* PR: [#9627](https://github.com/rust-lang/cargo/pull/9627)

The `different-binary-name` feature allows setting the filename of the binary without having to obey the
restrictions placed on crate names. For example, the crate name must use only `alphanumeric` characters
or `-` or `_`, and cannot be empty.

The `filename` parameter should **not** include the binary extension, `cargo` will figure out the appropriate
extension and use that for the binary on its own.

The `filename` parameter is only available in the `[[bin]]` section of the manifest.

```toml
cargo-features = ["different-binary-name"]

[package]
name =  "foo"
version = "0.0.1"

[[bin]]
name = "foo"
filename = "007bar"
path = "src/main.rs"
```

## scrape-examples

* RFC: [#3123](https://github.com/rust-lang/rfcs/pull/3123)
* Tracking Issue: [#9910](https://github.com/rust-lang/cargo/issues/9910)

The `-Z rustdoc-scrape-examples` flag tells Rustdoc to search crates in the current workspace
for calls to functions. Those call-sites are then included as documentation. You can use the flag
like this:

```
cargo doc -Z unstable-options -Z rustdoc-scrape-examples
```

By default, Cargo will scrape examples from the example targets of packages being documented.
You can individually enable or disable targets from being scraped with the `doc-scrape-examples` flag, such as:

```toml
# Enable scraping examples from a library
[lib]
doc-scrape-examples = true

# Disable scraping examples from an example target
[[example]]
name = "my-example"
doc-scrape-examples = false
```

**Note on tests:** enabling `doc-scrape-examples` on test targets will not currently have any effect. Scraping
examples from tests is a work-in-progress.

**Note on dev-dependencies:** documenting a library does not normally require the crate's dev-dependencies. However,
example targets require dev-deps. For backwards compatibility, `-Z rustdoc-scrape-examples` will *not* introduce a
dev-deps requirement for `cargo doc`. Therefore examples will *not* be scraped from example targets under the
following conditions:

1. No target being documented requires dev-deps, AND
2. At least one crate with targets being documented has dev-deps, AND
3. The `doc-scrape-examples` parameter is unset or false for all `[[example]]` targets.

If you want examples to be scraped from example targets, then you must not satisfy one of the above conditions.
For example, you can set `doc-scrape-examples` to true for one example target, and that signals to Cargo that
you are ok with dev-deps being build for `cargo doc`.

## output-format for rustdoc

* Tracking Issue: [#13283](https://github.com/rust-lang/cargo/issues/13283)

This flag determines the output format of `cargo rustdoc` and `cargo doc`, accepting `html` or `json`, providing tools with a way to lean on [rustdoc's experimental JSON format](https://doc.rust-lang.org/nightly/nightly-rustc/rustdoc_json_types/).

You can use the flag like this:

```
cargo rustdoc -Z unstable-options --output-format json
cargo doc -Z unstable-options --output-format json
```

## config-root

The `-Zconfig-root` flag enables the `root` key in `.cargo/config.toml`.

```toml
root = true
```

Cargo does not search the parent directories of a file that sets `root = true`.
`$CARGO_HOME/config.toml` still applies. This keeps the configuration of a
checkout separate from that of a checkout which encloses it. Without the key,
the arrays of both are joined, which passes flags such as `build.rustflags` to
the compiler twice.

Only a file found by the [hierarchical search](config.md#hierarchical-structure)
can set the key. It has no effect in a file loaded by `include` or `--config`.

Enable the flag on the command line, with `CARGO_UNSTABLE_CONFIG_ROOT=true`, in
the `[unstable]` table of the same file, or in `$CARGO_HOME/config.toml`.

## codegen-backend

The `codegen-backend` feature makes it possible to select the codegen backend used by rustc using a profile.

Example:

```toml
[package]
name = "foo"

[dependencies]
serde = "1.0.117"

[profile.dev.package.foo]
codegen-backend = "cranelift"
```

To set this in a profile in Cargo configuration, you need to use either
`-Z codegen-backend` or `[unstable]` table to enable it. For example,

```toml
# .cargo/config.toml
[unstable]
codegen-backend = true

[profile.dev.package.foo]
codegen-backend = "cranelift"
```

## gitoxide

* Tracking Issue: [#11813](https://github.com/rust-lang/cargo/issues/11813)

With the 'gitoxide' unstable feature, all or the specified git operations will be performed by
the `gitoxide` crate instead of `git2`.

While `-Zgitoxide` enables all currently implemented features, one can individually select git operations
to run with `gitoxide` with the `-Zgitoxide=operation[,operationN]` syntax.

Valid operations are the following:

* `fetch` - All fetches are done with `gitoxide`, which includes git dependencies as well as the crates index.
* `checkout` *(planned)* - checkout the worktree, with support for filters and submodules.

## git

* Tracking Issue: [#13285](https://github.com/rust-lang/cargo/issues/13285)

With the 'git' unstable feature, both `gitoxide` and `git2` will perform shallow fetches of the crate
index and git dependencies.

While `-Zgit` enables all currently implemented features, one can individually select
operations with the `-Zgit=operation[,operationN]` syntax.

Valid operations are the following:

* `shallow-index` - perform a shallow clone of the index.
* `shallow-deps` - perform a shallow clone of git dependencies.
* `checkout` - check out git dependencies with the `git` CLI
* `resolve-ref` - resolve git references (branches, tags, revs) with the `git` CLI

**Details on shallow clones**

* To enable shallow clones, add `-Zgit=shallow-deps` for fetching git dependencies or `-Zgit=shallow-index` for fetching registry index.
* Shallow-cloned and shallow-checked-out git repositories reside at their own `-shallow` suffixed directories, i.e,
  - `~/.cargo/registry/index/*-shallow`
  - `~/.cargo/git/db/*-shallow`
  - `~/.cargo/git/checkouts/*-shallow`
* When the unstable feature is on, fetching/cloning a git repository is always a shallow fetch. This roughly equals to `git fetch --depth 1` everywhere.
* Even with the presence of `Cargo.lock` or specifying a commit `{ rev = "…" }`, gitoxide and libgit2 are still smart enough to shallow fetch without unshallowing the existing repository.

## script

* Tracking Issue: [#12207](https://github.com/rust-lang/cargo/issues/12207)

Cargo can directly run `.rs` files as:
```console
$ cargo +nightly -Zscript file.rs
```
where `file.rs` can be as simple as:
```rust
fn main() {}
```

A user may optionally specify a manifest in a `cargo` code fence in a module-level comment, like:
````rust
#!/usr/bin/env -S cargo +nightly -Zscript
---cargo
[dependencies]
clap = { version = "4.2", features = ["derive"] }
---

use clap::Parser;

#[derive(Parser, Debug)]
#[clap(version)]
struct Args {
    #[clap(short, long, help = "Path to config")]
    config: Option<std::path::PathBuf>,
}

fn main() {
    let args = Args::parse();
    println!("{:?}", args);
}
````

### Single-file packages

In addition to today's multi-file packages (`Cargo.toml` file with other `.rs`
files), we are adding the concept of single-file packages which may contain an
embedded manifest.  There is no required distinguishment for a single-file
`.rs` package from any other `.rs` file.

Single-file packages may be selected via `--manifest-path`, like
`cargo test --manifest-path foo.rs`. Unlike `Cargo.toml`, these files cannot be auto-discovered.

A single-file package may contain an embedded manifest.  An embedded manifest
is stored using `TOML` in rust "frontmatter", a markdown code-fence with `cargo`
at the start of the infostring at the top of the file.

Inferred / defaulted manifest fields:
- `package.name = <slugified file stem>`
- `package.edition = <current>` to avoid always having to add an embedded
  manifest at the cost of potentially breaking scripts on rust upgrades
  - Warn when `edition` is unspecified to raise awareness of this

Disallowed manifest fields:
- `[workspace]`, `[lib]`, `[[bin]]`, `[[example]]`, `[[test]]`, `[[bench]]`
- `package.workspace`, `package.build`, `package.links`, `package.autolib`, `package.autobins`, `package.autoexamples`, `package.autotests`, `package.autobenches`

The default `CARGO_TARGET_DIR` for single-file packages is at `$CARGO_HOME/target/<hash>`:
- Avoid conflicts from multiple single-file packages being in the same directory
- Avoid problems with the single-file package's parent directory being read-only
- Avoid cluttering the user's directory

The lockfile for single-file packages will be placed in `CARGO_TARGET_DIR`.  In
the future, when workspaces are supported, that will allow a user to have a
persistent lockfile.

### Manifest-commands

You may pass a manifest directly to the `cargo` command, without a subcommand,
like `foo/Cargo.toml` or a single-file package like `foo.rs`.  This is mostly
intended for being put in `#!` lines.

The precedence for how to interpret `cargo <subcommand>` is
1. Built-in xor single-file packages
2. Aliases
3. External subcommands

A parameter is identified as a manifest-command if it has one of:
- Path separators
- A `.rs` extension
- The file name is `Cargo.toml`

Differences between `cargo run --manifest-path <path>` and `cargo <path>`
- `cargo <path>` runs with the config for `<path>` and not the current dir, more like `cargo install --path <path>`
- `cargo <path>` is at a verbosity level below the normal default.  Pass `-v` to get normal output.

When running a package with an embedded manifest,
[`arg0`](https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html#tymethod.arg0) will be the scripts path.
To get the executable's path, see [`current_exe`](https://doc.rust-lang.org/std/env/fn.current_exe.html).

### Documentation Updates

## gc

* Tracking Issue: [#12633](https://github.com/rust-lang/cargo/issues/12633)

The `-Zgc` flag is used to enable certain features related to garbage-collection of cargo's global cache within the cargo home directory.

#### Automatic gc configuration

The `-Zgc` flag will enable Cargo to read extra configuration options related to garbage collection.
The settings available are:

```toml
# Example config.toml file.

# Sub-table for defining specific settings for cleaning the global cache.
[cache.global-clean]
# Anything older than this duration will be deleted in the source cache.
max-src-age = "1 month"
# Anything older than this duration will be deleted in the compressed crate cache.
max-crate-age = "3 months"
# Any index older than this duration will be deleted from the index cache.
max-index-age = "3 months"
# Any git checkout older than this duration will be deleted from the checkout cache.
max-git-co-age = "1 month"
# Any git clone older than this duration will be deleted from the git cache.
max-git-db-age = "3 months"
```

Note that the [`cache.auto-clean-frequency`] option was stabilized in Rust 1.88.

[`cache.auto-clean-frequency`]: config.md#cacheauto-clean-frequency

### Manual garbage collection with `cargo clean`

Manual deletion can be done with the `cargo clean gc -Zgc` command.
Deletion of cache contents can be performed by passing one of the cache options:

- `--max-src-age=DURATION` --- Deletes source cache files that have not been used since the given age.
- `--max-crate-age=DURATION` --- Deletes crate cache files that have not been used since the given age.
- `--max-index-age=DURATION` --- Deletes registry indexes that have not been used since then given age (including their `.crate` and `src` files).
- `--max-git-co-age=DURATION` --- Deletes git dependency checkouts that have not been used since then given age.
- `--max-git-db-age=DURATION` --- Deletes git dependency clones that have not been used since then given age.
- `--max-download-age=DURATION` --- Deletes any downloaded cache data that has not been used since then given age.
- `--max-src-size=SIZE` --- Deletes the oldest source cache files until the cache is under the given size.
- `--max-crate-size=SIZE` --- Deletes the oldest crate cache files until the cache is under the given size.
- `--max-git-size=SIZE` --- Deletes the oldest git dependency caches until the cache is under the given size.
- `--max-download-size=SIZE` --- Deletes the oldest downloaded cache data until the cache is under the given size.

A DURATION is specified in the form "N seconds/minutes/days/weeks/months" where N is an integer.

A SIZE is specified in the form "N *suffix*" where *suffix* is B, kB, MB, GB, kiB, MiB, or GiB, and N is an integer or floating point number. If no suffix is specified, the number is the number of bytes.

```sh
cargo clean gc -Zgc
cargo clean gc -Zgc --max-download-age=1week
cargo clean gc -Zgc --max-git-size=0 --max-download-size=100MB
```

## open-namespaces

* Tracking Issue: [#13576](https://github.com/rust-lang/cargo/issues/13576)

Allow multiple packages to participate in the same API namespace

This can be enabled like so:
```toml
cargo-features = ["open-namespaces"]

[package]
# ...
```

## panic-immediate-abort

* Tracking Issue: [#16042](https://github.com/rust-lang/cargo/issues/16042)
* Upstream Tracking Issue: [rust-lang/rust#147286](https://github.com/rust-lang/rust/issues/147286)

Extends the `panic` profile setting to support the
[`immediate-abort`](../../rustc/codegen-options/index.html#panic) panic strategy.
This can be enabled like so:

```toml
# Cargo.toml
cargo-features = ["panic-immediate-abort"]

[package]
# ...

[profile.release]
panic = "immediate-abort"
```

To set this in a profile in Cargo configuration,
you need to use either `-Z panic-immediate-abort` CLI flag
or the `[unstable]` table to enable it.
For example,

```toml
# .cargo/config.toml
[unstable]
panic-immediate-abort = true

[profile.release]
panic = "immediate-abort"
```

## fine-grain-locking

* Tracking Issue: [#4282](https://github.com/rust-lang/cargo/issues/4282)

With `-Zfine-grain-locking`, Cargo can share the build directory with other
builds. Cargo takes a shared lock before inspecting a unit's existing files
and an exclusive lock before rebuilding it. Cargo runs units that share a
lock, such as documentation targets in the same package, one at a time.
Cargo keeps the locks protecting completed outputs until it finishes using
them.

On Linux with glibc, once every unit sharing a lock has finished
successfully, Cargo can let other builds read the outputs while their
dependents are still running. Cargo keeps exclusive access on other
platforms and on unsupported kernels or filesystems.

When building or checking multiple targets, Cargo can release a unit's
lock after its last use. On any platform, another build can then replace
that unit's outputs before the rest of the command finishes.

If another build is writing a unit, Cargo can continue planning and building
independent units while it waits. Once the lock becomes available, Cargo
can reuse the other build's output if it is fresh and accounts for changes
to its dependencies. If Cargo cannot establish this, it rebuilds the unit.
For example, another build may still hold exclusive locks on both a unit
and its dependency when Cargo first checks them. Even if that build has
finished writing both, Cargo may have to rebuild the unit with identical
inputs.

Cargo can postpone setting up a command until it knows the unit needs
rebuilding. A setup error can therefore surface after other commands
have run, even on a clean build.

Cargo can retry once with exclusive access to the build directory if
concurrent builds might be waiting on one another, if Cargo cannot safely
check a dependency with `--compile-time-deps`, or if there are too few
file descriptors for the unit locks. Cargo waits for running commands to
finish and releases its locks before retrying. Build commands may run
again, and Cargo may repeat diagnostics and JSON messages for individual
units.

A low file descriptor limit can also reduce the number of jobs Cargo runs
at once, including during the retry. Use `-v` to see when Cargo limits
parallel jobs or retries. `cargo fix` requests exclusive access from the
start.

On filesystems where Cargo skips locking, such as NFS, other builds may
still change files concurrently. If Cargo needs to retry and cannot lock
every required build directory exclusively, the build fails.

A build can fail or be interrupted after rebuilding a dependency but before
starting a dependent. The next build relies on filesystem timestamps to
detect that change. On filesystems with coarse timestamps, or when clocks
move backwards, Cargo can incorrectly reuse the dependent's old output.
If Cargo is terminated while a build command continues running, that
command can still change files used by a later build.

## Path Bases

* Tracking Issue: [#14355](https://github.com/rust-lang/cargo/issues/14355)

A `path` dependency may optionally specify a base by setting the `base` key to
the name of a path base from the `[path-bases]` table in either the
[configuration](config.md) or one of the [built-in path bases](#built-in-path-bases).
The value of that path base is prepended to the `path` value (along with a path
separator if necessary) to produce the actual location where Cargo will look for
the dependency.

For example, if the `Cargo.toml` contains:

```toml
cargo-features = ["path-bases"]

[dependencies]
foo = { base = "dev", path = "foo" }
```

Given a `[path-bases]` table in the configuration that contains:

```toml
[path-bases]
dev = "/home/user/dev/rust/libraries/"
```

This will produce a `path` dependency `foo` located at
`/home/user/dev/rust/libraries/foo`.

Path bases can be either absolute or relative. Relative path bases are relative
to the parent directory of the configuration file that declared that path base.

The name of a path base must use only [alphanumeric](https://doc.rust-lang.org/std/primitive.char.html#method.is_alphanumeric)
characters or `-` or `_`, must start with an [alphabetic](https://doc.rust-lang.org/std/primitive.char.html#method.is_alphabetic)
character, and must not be empty.

If the name of path base used in a dependency is neither in the configuration
nor one of the built-in path base, then Cargo will raise an error.

#### Built-in path bases

Cargo provides implicit path bases that can be used without the need to specify
them in a `[path-bases]` table.

* `workspace` - If a project is [a workspace or workspace member](workspaces.md)
then this path base is defined as the parent directory of the root `Cargo.toml`
of the workspace.

If a built-in path base name is also declared in the configuration, then Cargo
will prefer the value in the configuration. The allows Cargo to add new built-in
path bases without compatibility issues (as existing uses will shadow the
built-in name).

## native-completions
* Original Issue: [#6645](https://github.com/rust-lang/cargo/issues/6645)
* Tracking Issue: [#14520](https://github.com/rust-lang/cargo/issues/14520)

This feature moves the handwritten completion scripts to Rust native, making it
easier for us to add, extend and test new completions. This feature is enabled with the
nightly channel, without requiring additional `-Z` options.

Areas of particular interest for feedback
- Arguments that need escaping or quoting that aren't handled correctly
- Inaccuracies in the information
- Bugs in parsing of the command-line
- Arguments that don't report their completions
- If a known issue is being problematic

Feedback can be broken down into
- What completion candidates are reported
  - Known issues: [#14520](https://github.com/rust-lang/cargo/issues/14520), [`A-completions`](https://github.com/rust-lang/cargo/labels/A-completions)
  - [Report an issue](https://github.com/rust-lang/cargo/issues/new) or [discuss the behavior](https://github.com/rust-lang/cargo/issues/14520)
- Shell integration, command-line parsing, and completion filtering
  - Known issues: [clap#3166](https://github.com/clap-rs/clap/issues/3166), [clap's `A-completions`](https://github.com/clap-rs/clap/labels/A-completion)
  - [Report an issue](https://github.com/clap-rs/clap/issues/new/choose) or [discuss the behavior](https://github.com/clap-rs/clap/discussions/new/choose)

When in doubt, you can discuss this in [#14520](https://github.com/rust-lang/cargo/issues/14520) or on [zulip](https://rust-lang.zulipchat.com/#narrow/stream/246057-t-cargo)

### How to use native-completions feature:
- bash:
  Add `source <(CARGO_COMPLETE=bash cargo +nightly)` to `~/.local/share/bash-completion/completions/cargo`.

- zsh:
  Add `source <(CARGO_COMPLETE=zsh cargo +nightly)` to your `.zshrc`.

- fish:
  Add `source (CARGO_COMPLETE=fish cargo +nightly | psub)` to `$XDG_CONFIG_HOME/fish/completions/cargo.fish`

- elvish:
  Add `eval (E:CARGO_COMPLETE=elvish cargo +nightly | slurp)` to `$XDG_CONFIG_HOME/elvish/rc.elv`

- powershell:
  Add `CARGO_COMPLETE=powershell cargo +nightly | Invoke-Expression` to `$PROFILE`.

## feature unification

* RFC: [#3692](https://github.com/rust-lang/rfcs/blob/master/text/3692-feature-unification.md)
* Tracking Issue: [#14774](https://github.com/rust-lang/cargo/issues/14774)

The `-Z feature-unification` enables the `resolver.feature-unification`
configuration option to control how features are unified across a workspace.
If the `-Z feature-unification` unstable flag is not enabled,
then the `resolver.feature-unification` configuration will be ignored.

### `resolver.feature-unification`

* Type: string
* Default: `"selected"`
* Environment: `CARGO_RESOLVER_FEATURE_UNIFICATION`

Specify which packages participate in [feature unification](../reference/features.html#feature-unification).

* `selected`: Merge dependency features from all packages specified for the current build.
* `workspace`: Merge dependency features across all workspace members,
  regardless of which packages are specified for the current build.
* `package`: Dependency features are considered on a package-by-package basis,
  preferring duplicate builds of dependencies when different sets of features are activated by the packages.

## lockfile-publish-time

* Original Issue: [#5221](https://github.com/rust-lang/cargo/issues/5221)
* Tracking Issue: [#16271](https://github.com/rust-lang/cargo/issues/16271)

With `cargo generate-lockfile -Zunstable-options --publish-time <time>`,
package resolution will not consider any package newer than the specified time.

## Package message format

* Original Issue: [#11666](https://github.com/rust-lang/cargo/issues/11666)
* Tracking Issue: [#15353](https://github.com/rust-lang/cargo/issues/15353)

The `--message-format` flag in `cargo package` controls the output message format.
Currently, it only works with the `--list` flag and affects the file listing format,
Requires `-Zunstable-options`.
See [`cargo package --message-format`](../commands/cargo-package.md#option-cargo-package---message-format)
for more information.

## rustdoc depinfo

* Original Issue: [#12266](https://github.com/rust-lang/cargo/issues/12266)
* Tracking Issue: [#15370](https://github.com/rust-lang/cargo/issues/15370)

The `-Z rustdoc-depinfo` flag leverages rustdoc's dep-info files to determine
whether documentations are required to re-generate. This can be combined with
`-Z checksum-freshness` to detect checksum changes rather than file mtime.

## embed-metadata
* Original Pull Request: [#15378](https://github.com/rust-lang/cargo/pull/15378)
* Tracking Issue: [#15495](https://github.com/rust-lang/cargo/issues/15495)

The default behavior of Rust is to embed crate metadata into `rlib` and `dylib` artifacts.
Since Cargo also passes `--emit=metadata` to these intermediate artifacts to enable pipelined
compilation, this means that a lot of metadata ends up being duplicated on disk, which wastes
disk space in the target directory.

If you pass `-Zembed-metadata=no` to Cago, it will then pass the `-Zembed-metadata=no` flag to the compiler, which instructs it not to embed metadata within rlib and dylib artifacts. In this case, the metadata will only
be stored in `.rmeta` files.

```console
cargo +nightly -Zembed-metadata=no build
```

> Note that this flag is planned to be removed in the future, as the `no` behavior should become the default.

## `unstable-editions`

The `unstable-editions` value in the `cargo-features` list allows a `Cargo.toml` manifest to specify an edition that is not yet stable.

```toml
cargo-features = ["unstable-editions"]

[package]
name = "my-package"
edition = "future"
```

When new editions are introduced, the `unstable-editions` feature is required until the edition is stabilized.

The special "future" edition is a home for new features that are under development, and is permanently unstable. The "future" edition also has no new behavior by itself. Each change in the future edition requires an opt-in such as a `#![feature(...)]` attribute.

## `fix-edition`

`-Zfix-edition` is a permanently unstable flag to assist with testing edition migrations, particularly with the use of crater. It only works with the `cargo fix` subcommand. It takes two different forms:

- `-Zfix-edition=start=$INITIAL` --- This form checks if the current edition is equal to the given number. If not, it exits with success (because we want to ignore older editions). If it is, then it runs the equivalent of `cargo check`. This is intended to be used with crater's "start" toolchain to set a baseline for the "before" toolchain.
- `-Zfix-edition=end=$INITIAL,$NEXT` --- This form checks if the current edition is equal to the given `$INITIAL` value. If not, it exits with success. If it is, then it performs an edition migration to the edition specified in `$NEXT`. Afterwards, it will modify `Cargo.toml` to add the appropriate `cargo-features = ["unstable-edition"]`, update the `edition` field, and run the equivalent of `cargo check` to verify that the migration works on the new edition.

For example:

```console
cargo +nightly fix -Zfix-edition=end=2024,future
```

## section-timings
* Original Pull Request: [#15780](https://github.com/rust-lang/cargo/pull/15780)
* Tracking Issue: [#15817](https://github.com/rust-lang/cargo/issues/15817)

This feature can be used to extend the output of `cargo build --timings`. It will tell rustc
to produce timings of individual compilation sections, which will be then displayed in the timings
HTML/JSON output.

```console
cargo +nightly -Zsection-timings build --timings
```

## Build analysis

* Original Issue: [rust-lang/rust-project-goals#332](https://github.com/rust-lang/rust-project-goals/pull/332)
* Tracking Issue: [#15844](https://github.com/rust-lang/cargo/issues/15844)

The `-Zbuild-analysis` feature records and persists detailed build metrics on disk,
with new commands to query past builds.

When enabled,
Cargo writes build logs in JSONL format to the `$CARGO_HOME/log/` directory
Each cargo invocation produces a log file named with a unique session ID.
These logs contain timing information, rebuild reasons, and other build metadata
that can be analyzed with the `cargo report` subcommands.

To enable build analysis, add the following [Cargo configuration](config.md):

```toml
# Example config.toml file.

[unstable]
build-analysis = true

# Enable the build metric collection
[build.analysis]
enabled = true
```

Setting it on a stable toolchain only emits an unknown config warning,
so it's safe to keep enabled in your Cargo configuration.

### `cargo report` commands

The following commands are available under `-Zbuild-analysis`:

- `cargo report sessions` --- Lists previous build sessions.
  Use this to find session IDs for other report commands.
- `cargo report timings` --- Generates an HTML timing report from a previous session,
  similar to `cargo build --timings` but without rebuilding.
- `cargo report rebuilds` --- Reports why crates were rebuilt,
  helping diagnose unexpected recompilations.

## compile-time-deps

This permanently-unstable flag to only build proc-macros and build scripts (and their required dependencies),
as well as run the build scripts.

It is intended for use by tools like rust-analyzer and will never be stabilized.

Example:

```console
cargo +nightly build --compile-time-deps -Z unstable-options
cargo +nightly check --compile-time-deps --all-targets -Z unstable-options
```

## `rustc-unicode`
* Tracking Issue: [rust#148607](https://github.com/rust-lang/rust/issues/148607)

Enable `rustc`'s unicode error format in Cargo's error messages

## rustdoc mergeable info

* Original Pull Request: [#16309](https://github.com/rust-lang/cargo/pull/16309)
* Tracking issue: [#16306](https://github.com/rust-lang/cargo/issues/16306)
* Tracking rustc issue: [rust-lang/rust#130676](https://github.com/rust-lang/rust/issues/130676)

The `-Z rustdoc-mergeable-info` leverage rustdoc's mergeable crate info,
so that `cargo doc` can merge cross-crate information
(like the search index, source files index, etc.)
from separate output directories,
and run `rustdoc` in parallel.

## json-target-spec
* Tracking Issue: [rust-lang/rust#151528](https://github.com/rust-lang/rust/issues/151528)

The `-Z json-target-spec` CLI flag enables the ability to use [custom target spec JSON files](https://doc.rust-lang.org/nightly/rustc/targets/custom.html) as a target.

```console
cargo +nightly build --target my-target.json -Z json-target-spec
```

This usually must be combined with [build-std](#build-std).

## hint-msrv
* Tracking Issue: [rust-lang/rust#157574](https://github.com/rust-lang/rust/issues/157574)

The -`Z hint-msrv` CLI flag enables Cargo to pass `package.rust-version` to rustc which can affect which lints are emitted.

You can set this via your global `~/.cargo/config.toml`, and nightly Cargo will
automatically use it, while stable Cargo will silently ignore the unstable
option:

```toml
[unstable]
hint-msrv = true
```

## shared-object-storage
* Tracking Issue: [rust-lang/cargo#17453](https://github.com/rust-lang/cargo/issues/17453)

Enables Cargo to automatically deduplicate files across build units and workspaces by hardlink/[reflinking](https://btrfs.readthedocs.io/en/latest/Reflink.html)
against a shared content addressable object storage located in `~/.cargo/storage`.

You can set this via your global `~/.cargo/config.toml`, and nightly Cargo will
automatically use it, while stable Cargo will silently ignore the unstable
option:

```toml
[unstable]
shared-object-storage = true
```

Cargo can reuse an existing storage entry for a fresh unit. It creates a
missing entry only when rebuilding that unit or when it holds the build
directory lock exclusively. With [fine-grain locking](#fine-grain-locking)
or on a filesystem where Cargo skips locking, a fresh unit can therefore
remain outside shared storage across builds.

Note that some configuration options can improve or degrade the storage reduction rate.
A notable example of this [`profile.trim-paths`](profiles.md#trim-paths) which helps by reducing the number of absolute paths in compiler outputs making more deduplication possible.

The current local format lives in `$CARGO_HOME/storage/v2`. Older storage
directories remain separate. Let any older Cargo processes finish before
removing an unused directory. To collect unpinned data in the current
store, preview the effects before removing `--dry-run` from this command.

```console
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=0 --dry-run
```

Use `--max-shared-storage-age=30days` to expire old entries, or
`--max-shared-storage-size=2GiB` to retain at most 2 GiB of content.
Cargo considers the most recently used roots first and charges each
shared file once. A root that will not fit can be evicted in its entirety.
Collection can evict entries used by other workspaces and discard pending
uploads for evicted indexes. It leaves the configured provider alone.
A later build can fetch those entries again. Collection skips a busy store.

To inspect usage without collecting anything, run the following command
when no builds are using this store.

```console
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --storage-report
```

The JSON object counts `build_roots`, `named_roots`, `objects` and `manifests`.
`pending_uploads` counts valid pending records across all destinations,
including obsolete requests awaiting cleanup. The report never contacts
a destination. Use [publication and recovery](#waiting-for-build-cache-publication)
to drain the queue for one destination before collecting local entries.
`content_bytes` is the sum of logical object and manifest lengths, including
unreferenced files awaiting collection. Indexes, locks, pending uploads,
staging space and provider data are excluded. Disk usage can differ due to
compression, hard links and copy-on-write. The report does not verify file
contents and cannot be combined with collection limits.

The detailed local inventory also traces the records reachable from each root.
For example, if two roots share a 10 MiB object, it contributes 20 MiB to
`referenced_content_bytes` and 10 MiB to `unique_referenced_content_bytes`.
Repeated references within one root count once. The difference measures
logical sharing across roots. On Unix, `allocated_content_bytes` sums file
blocks once per inode, including unreferenced content. Shared extents can
still overlap. Other platforms report `null`. Missing or damaged manifests
can hide further references, so `missing_records` covers only distinct
absent records that Cargo could identify.

Local cache health counters count events. Reading a damaged object and
then replacing it can record two observations of corruption and one repair.
A mismatch between stored and expected contents counts as corruption.
Missing files, unreadable records and unrecognized index formats have
separate counters. A missing file alone cannot establish an eviction.
During collection, `evicted_roots` counts removed indexes and
`removed_content_bytes` counts logical object and manifest lengths removed,
even if other links keep the space allocated. Dry runs record no removals.

After an interrupted build, retry with the same Cargo home. Cargo verifies
restored files and can replace damaged objects and manifests on republication.
If repeated failures point to this cache, compare a clean uncached build
and try a new Cargo home. Keep the same toolchain and dependency sources.
Changing Cargo homes can also change configuration and credentials.
Do not copy indexes between storage versions. Each version repopulates
independently. To roll back, keep the previous version directory until
all users have switched. Local storage and the shared directory provider
have independent version numbers. A client that cannot decode a provider
index leaves it alone and can still compile locally. If an upgrade requires
a different provider format, use a separate destination and let each client
finish publishing to its original destination before retiring it.

## source-cache

With `-Zsource-cache`, Cargo can recover missing registry archives and
pinned Git dependencies from shared storage. This works independently of
[build caching](#build-cache). Use the same trusted [directory](#sharing-compiled-libraries-through-a-directory)
or [local service](#sharing-compiled-libraries-through-a-local-service)
to share sources across Cargo homes. The store can contain private source
code. Only share it with readers and publishers you trust.

```console
$ cargo +nightly fetch --locked -Zsource-cache
$ cargo +nightly build --locked --offline -Zsource-cache
```

Keep the lockfile and the same source configuration. Cargo checks archives
against the registry checksum. Offline, a trusted index entry can fill a
gap in the local index. A seed cannot update an existing entry. Online
index updates still use the registry. A missing or invalid snapshot leaves
the usual fetch path and offline restrictions in effect. Offline builds
can read local directories and never contact the storage service.

Git snapshots contain the pinned commit, trees and blobs. Cargo checks the
full object IDs, constructs a local repository and checks out the requested
revision. Each submodule needs its own matching revision. Snapshots do not
supply repository history, hooks or configuration. Cargo skips unsupported
sources, including URLs containing credentials and checkouts using `-Zgit=checkout`.
The `git` transport account in `ssh://git@host/path` is supported. The
snapshot key includes the parsed remote URL, including its scheme, account,
port and path. Other usernames, passwords, queries and fragments prevent
reuse. Authentication settings remain local. `net.git-fetch-with-cli`
and Gitoxide fetch work with the same snapshots as libgit2.
On Unix a symbolic link may point directly to a tracked regular file in
the same repository. Link paths and targets must use ASCII. Absolute links,
chains, directory links and links through submodules prevent reuse. The
build cache checks both the link text and file contents for Git packages.
Keep a normal source of dependencies
available when resolving new revisions.

## build-cache

With `-Zbuild-cache`, Cargo can skip a rustc invocation by restoring a matching
library from `$CARGO_HOME/storage`. Each workspace keeps its own target and
build directories. This option works independently of
[shared object storage](#shared-object-storage).

```console
$ cargo +nightly build -Zbuild-cache
```

The experiment covers `build` and `check` for library
dependencies. It also covers metadata-only checks of binaries, examples,
unit and integration tests, and benchmarks. For example, with a workspace
that sets `trim-paths = "all"` in `[profile.dev]`,
run the following command from two checkouts sharing a Cargo home.

```console
$ cargo +nightly check -Zbuild-cache --workspace --all-targets --message-format=json
```

Cargo distinguishes test harness checks from ordinary checks. The
metadata from either check cannot replace linking an executable.
`cargo test --no-run` and test runners still build their own harnesses.
A `build.rustc-wrapper` prevents reuse of every compilation. A
`build.rustc-workspace-wrapper`, which Clippy uses, only affects workspace
members. Their dependencies are ordinary compilations, so `cargo clippy` and
`cargo check` share them. An editor that runs Cargo with a compiler wrapper
can have different eligibility from a shell invocation.

Library dependencies may be registry libraries with a package checksum, or
Git libraries resolved to a full commit and workspace libraries with
`trim-paths = "all"`. A workspace library can be a primary target, including
at the workspace root. Target and build directories can be outside the
package or direct children of its root. Cargo omits these output directories
from the package snapshot. Reading untracked source inputs there prevents
publication.

A path dependency outside the workspace is shared as well. Cargo identifies it
by its name, version and contents, so it can be at another location in each
workspace, including behind a symbolic link. Two repositories can share the
result if they compile the package in the same way. Cargo also omits
directories at the root of such a package that contain a `CACHEDIR.TAG` file.

Incremental library compilations can share finished artifacts. Cargo
keeps incremental and non-incremental results separate. It does not
restore, erase, or upload rustc's incremental working directory. The first
edit after restoring a library into a new worktree may therefore require
a full local compilation. Later edits can use the local incremental state.
For a root library with debug information Cargo recreates the
`.trim-paths.json` companion file from the current checkout's paths. Explicit
reads of `CARGO_MANIFEST_DIR` remain sensitive to relocation.
With `trim-paths = "object"`, Cargo can reuse workspace
libraries across output directories at the same source location, including
with an explicit target triple. Metadata can retain absolute paths, so
moving the workspace still requires compilation in this profile.
This also applies to builds with debug information. A configured target
linker can be used with library checks that emit metadata alone. Changing
its argument invalidates a match, including when checking another target.

Cargo accepts `--cfg` rustflags such as `--cfg foo`, `--cfg=foo`, and
`--cfg key="value"`. For library compilations that emit only an rlib or
metadata, Cargo also accepts one linker selection such as
`-C link-arg=-fuse-ld=mold` or `-Clink-arg=-fuse-ld=lld`. The supported
names are `mold`, `lld`, and `bfd`. These compilations do not invoke the
native linker. Cargo compares the exact spelling and order of the flags,
including flags supplied by a profile. Other rustflags prevent reuse.

Cargo checks the files visible to each compilation. On Unix, eligible
libraries and metadata checks use exact direct and transitive Rust metadata
and finished procedural macro binaries. On a miss Cargo projects indirect
search paths into temporary directories containing only these inputs, in
the same order. It keeps full dependency archives for links. It checks the
consumer's own script directives and generated files. An upstream library's
private generated files do not affect a metadata-only consumer.

A library or metadata check can depend on a package whose build script adds a
native library directory with `cargo::rustc-link-search=native=PATH`. rustc
does not read this directory to emit metadata. To compile an rlib, it can copy
a native library from there, so Cargo also compares the contents of the
directory and requires it to be inside the build directory. Search paths of
any other kind, including those without a `KIND=` prefix, can contain Rust
libraries and prevent reuse. The package that adds the directory is always
compiled in the worktree.

A consumer can restore or compile as soon as its metadata is ready. If it
finishes before a producer, its candidate remains private until the producers
succeed and Cargo verifies the inputs again. A failed producer or a retry
discards the affected pending candidates. Cache history records the final
publication outcome with the original job timings. Generated reads in
compiler dep-info must belong
to a verified script output tree. By default such a read binds the result to
the physical build directory.

To reuse code generated in a different worktree, set
`storage.build-cache-generated` to a comma-separated string of audited
package names. A name applies to a workspace package or a path dependency.
Supply it on the command line, in Cargo home,
or via `CARGO_STORAGE_BUILD_CACHE_GENERATED`. It applies to the library of a
package and to checks of its programs. This asserts that the package
uses `OUT_DIR` only to locate its own generated files. It must never
compute a value from the absolute directory name or use literal paths
to read generated inputs. Breaking this promise can silently reuse stale
code. Full path trimming is required. Cargo checks the current script
output and reconstructs local dep-info. This permission is independent of
build script replay.

For a registry library or procedural macro, use `NAME@DIGEST` in the same
setting. Review the source and generated files before granting permission.
With `CARGO_LOG=cargo::shared_storage::build_cache=trace`, look for
`generated source pin` in a first build. The 64 lowercase hex characters
bind the release checksum and every unpacked source file. An edit or new
release requires another review. A bare member name cannot authorize a
registry package. Host link and macro restrictions still apply.

Cargo checks the compiler, command, package contents and environment variables
reported by rustc. It preserves parent-relative includes in local dep-info and
checks the cancelled directories on publication and restore. A missing
directory, root escape or symlink traversal prevents reuse. Cargo ignores
its own terminal width only for replayable compilations. Silence and
structured unused-extern reports are supported. Rendered warnings prevent
publication.

Local cache history can identify the first differing compiler request
component, such as a dependency, command argument, source or generated path.
Cargo keeps up to 4096 diagnostic records of prefix digests locally. Missing
records produce a generic request mismatch. Diagnostic records never
authorize a restore or supply paths or environment values to the report.

By default, Cargo links host executables and procedural macros normally.
On `x86_64-unknown-linux-gnu`, users with a reproducible native toolchain
can opt into reusing build script executables and procedural macros
compiled with `trim-paths = "all"`. Embedded debug information is supported.
Split debug information and runtime library paths prevent reuse. Set
`storage.build-cache-host-link-id` in Cargo home configuration, via
`CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID` or on the command line. A project
cannot set this value.

The nonempty string identifies **all native link inputs**. Use a digest of
an immutable environment that covers the linker, system libraries, native
objects and linker configuration, including inputs referenced by Rust
dependencies. Change it whenever any input changes. Omit this setting when
inputs can change independently. Reusing an identifier for different
native inputs can cause a stale executable to be restored.
The compilation can depend on completed Rust libraries, including transitive
dependencies with build scripts. A `links` namespace used only for metadata
is supported. Native library directives, search paths, link arguments and
unverified overrides prevent reuse. An incremental host tool can reuse
its finished executable or macro library under the same link contract.
Its incremental session stays local.
Scripts still run under the usual freshness rules. Only share linked outputs between
hosts with the same system libraries and default linker installation.
An explicit selection of `cc` or its absolute path is supported when
it matches the default driver. A `-C link-arg=-fuse-ld=` selection of
`mold`, `lld` or `bfd` also requires an executable `ld.mold`, `ld.lld` or
`ld.bfd` on `PATH`. Cargo checks that executable in addition to the driver
and bundled tools. Repeated identical selections are supported. Conflicting
selections, relative `PATH` entries and custom library search paths prevent
reuse. Include any wrappers and tools located through the driver's internal
search paths in the native link identity.
Cargo checks the compiler driver, linker binaries, and search paths, but
does not track every native library or linker configuration file. Application
binaries and test harnesses still require ordinary linking.

A procedural macro runs inside the compiler and can use inputs that dep-info
does not list. On `x86_64-unknown-linux-gnu` Cargo observes each compilation
that can expand macros. It shares the result only if every file used after
loading the first macro belongs to the package, its dependencies, generated
files or the toolchain. If a macro uses another file, looks for a missing
one, starts a program or opens a socket, the result stays in the worktree.
The compiler itself reads the source of some `macro_rules!` macros, so Cargo
accepts files of path dependencies in the workspace and files that their
build scripts generate. It records their contents and reuses the result only
where they are the same.
Results also stay local if Cargo cannot observe the compiler, for example
below a tool that already observes system calls. Cargo compiles macro
consumers normally on other hosts.

The request contains the bytes of each macro library. It also contains the
value of every environment variable with a name that occurs in one of these
libraries. Pass `-v` to learn why a package is not shared. With history
enabled, `cargo report cache` lists these packages, their macros and the
first input that was not covered.

Observation prevents mistakes. It does not contain a malicious macro. Cargo
cannot detect a macro that reads a variable with a name it computes, lists
the whole environment, or depends on the clock, a random number or the
location of the package. [Compare the expansions](#verifying-macro-expansions)
to find such a macro, and disable
[sharing](#keeping-the-results-of-a-package-local) for it.

The registry source path normally affects the result. To make results portable
across registry directories, consider setting
[`trim-paths`](profiles.md#trim-paths) to `"all"` in the selected profile.
Cargo preserves the requested path and debugging settings.

Only use a cache whose writers you trust to supply executable code. Cargo
checks stored files for corruption. Anyone able to replace both the files and
their recorded hashes can supply a different build. Compiled artifacts can
also contain paths or values read from the environment.

`cargo clean` removes local build outputs and leaves the shared cache available.
To force a local rebuild, clean the workspace and build with the cache disabled.
If you enabled it in Cargo configuration, set `unstable.build-cache = false`.

### Concurrent builds

Two builds with a shared Cargo home and separate build directories can
coordinate a cache miss. An eligible compilation or trusted script can
wait up to ten seconds while another build produces a result. Cargo
rechecks the result before use. Builds can still do duplicate work if
inputs differ, the wait expires or coordination is unavailable. A common
provider alone does not coordinate builds with separate Cargo homes.

For per-worker counters, set `CARGO_LOG=cargo::storage_summary=debug`.
Read the JSON object following `storage-summary-v1 ` on stderr. Ignore
unknown fields. The record contains no paths, package names or cache keys.
`writable` indicates whether Cargo opened an outbox. `pending` counts
outstanding intents and `unqueued` counts failed attempts to enqueue.
`totals` contains worker counts, including `index_reads`, `index_writes`,
`blob_reads`, `blob_writes`, `bytes_read`, `bytes_written`, `misses`,
`conflicts` and `uploads`. If no worker result arrived, `totals` is null.
A build without a storage worker has no such record. A successful prefetch
does not guarantee that Cargo reused a compilation.

Use `-v` to see which commands actually run. With
`CARGO_LOG=cargo::shared_storage=trace`, Cargo also reports skipped
lookups, hashing and storage transfers. The `build cache bypass` event
identifies the package, target, mode, kind and first exclusion. An eligible
unit can still report `build cache request rejected` under its lookup key
when Cargo cannot verify the final command or its inputs. Lease probes do
not emit a second eligibility decision. At shutdown the storage worker
reports bytes read and written, uploads, misses, conflicts, cancellations
and pending work. Read and write counts include completed index and blob
operations, including absent keys and conflicting writes. I/O time sums the
time spent on each operation, including failures. At most four concurrent
readers prefetch later results, bounded by the build's job count. Cargo
reduces concurrency on sustained latency, falling throughput with rising
latency, or repeated failures. Bytes count payloads, excluding framing.
By default Cargo waits up to 250 ms for the first four lookups. It can continue
prefetching in groups of 128 while compilation runs. Cargo ranks up to
4,096 pending keys at a time and admits another key as each read starts.
The first reads favor ready units with more transitive consumers,
then code generation and linking. Newly runnable units can move ahead
of speculative work. A waiting lookup yields its compiler
slot so that unrelated work can run. Each request is independent.
A prefetch only makes a candidate available for checking.
The `build cache summary` reports compiler and script hits after installation
and misses when an eligible request falls back to execution. Locally fresh
units and unsupported commands count as neither. A hit saves one command,
even if a later step in the build fails.

### Measuring build cache effectiveness

To record cache activity over several builds, enable local history in
`$CARGO_HOME/config.toml` and pass `-Zbuild-analysis` to each command.
History is off by default. Keep all `-Z` flags together after the command,
for example `cargo +nightly build -Zbuild-analysis -Zbuild-cache`.
The following settings can also come from the
environment or `--config`. A project cannot enable recording for you.

```toml
[storage]
history = true
history-project = "editor"  # optional label shared by related checkouts
history-max-days = 30
history-max-mib = 128
```

The cache history in `$CARGO_HOME/log/cache` is separate from `build.analysis`.
Each completed invocation records its command name, time, project label,
hashed workspace root and machine class, package names and versions, job
dependencies, decisions, timing, content digests and transfer counts.
The record also names a file or program that kept the expansion of a macro
local. Treat this data as private. It omits arguments, other paths,
environment values and diagnostics. It is never sent to a storage provider. Use a
different project label for unrelated work. Remove the directory to
clear history after closing Cargo.

Cargo publishes each record on completion and removes old records to meet
both limits. A full queue drops events and records the count. A failed
writer or an oversized run can leave a gap. A forced termination can leave
an unpublished temporary file. For `cargo run` recording ends before
launching the application. For one-off diagnostics, use the tracing target
below independently of history.

Query the last 30 days for the current workspace or configured project.
Pass `--since 7d` for a rolling seven-day window. Day groups use UTC.
Use `--project NAME` to combine labeled worktrees or `--all-projects` to
include every invocation in this Cargo home, including commands without
a workspace. Labels are assigned at collection time.

```console
$ cargo +nightly report cache -Zbuild-analysis --since 7d --group-by worktree
$ cargo +nightly report cache -Zbuild-analysis --project editor --misses
$ cargo +nightly report cache -Zbuild-analysis --all-projects --format json --redact
```

Group by `package` (name and version), `mode`, `project`, `worktree`, `day` or
`command`. Package and mode rows contain job measurements only. A run,
source lookup or transfer cannot be charged to a single package. Summed
job durations and run times can overlap. CPU samples count measured children,
including failures. Peak RSS reports the largest observed child.

The eligible hit rate divides installs by installs plus misses. The broader
reuse rate includes bypassed and undecided jobs in the denominator. Neither
rate includes locally fresh outputs. Use `--misses` to rank reasons by time
spent in commands. The JSON report includes this breakdown, daily totals,
publication outcomes, a worktree reuse table and each package that was
not shared because of an input of a macro. An install can match
both an import and an earlier publication in another checkout. These
associations use the same manifest digest and do not identify the writer
that supplied the bytes. A prefetch alone never counts as an install.

Use `--health` for recorded integrity checks, repairs, transfer failures
and collection activity. A single damaged file can be encountered several
times. Missing content, failed reads and verified mismatches are separate
observations. Counts cover local named records checked by the build and
source caches. Provider-side repair, the provider's own collection and
legacy build object checks are outside this scope.

Use `--storage` when no builds are using the store. This scans the entire
current Cargo home storage version once, independently of report filters.
It reports logical content, allocated blocks where available, bytes
referenced across roots, unique referenced bytes and missing records.
The difference between referenced and unique bytes measures duplicate
logical references. Physical savings depend on filesystem behavior.
Invalid manifests can hide further references. The scan never contacts a
provider or repairs data.

#### Estimating the effect of restores

```console
$ cargo +nightly report cache -Zbuild-analysis --project editor --estimates --since 14d
```

Only earlier, completed compilations of the same manifest within the selected
history can supply costs. The operating system, architecture, available
parallelism and job limit must match. Use a separate Cargo home per machine.
The machine class cannot detect a faster processor or changes in system load.
The model retains up to 32 samples for each of the last 65,536 distinct keys
in insertion order. A first restore from another machine may have no
comparable sample. Check coverage and the number of single observations.

Gross CPU avoided adds estimated child CPU for matched restores. This omits
the cost of restoring files and running Cargo or a provider. Elapsed savings
use two simulations of each eligible dependency graph with a fixed job
limit and priority by dispatch order. The first uses observed job durations.
The second replaces matched restores with earlier full miss durations,
including publication. Metadata readiness can release downstream jobs
early. Unmatched jobs retain observed costs. Failed, incomplete, retried or
ambiguous graphs cannot train the model. A negative estimate means a
possible slowdown.

Compare the replay baseline with the measured graph span and check the
sum of absolute errors. External jobserver contention, time outside the
graph and changes to downstream decisions are unmodeled. Overlapping
builds can save work simultaneously. Summed estimates across runs do
not measure a person's time saved. Ranges show sensitivity to the lower
quartile, median and upper quartile of known costs. They are not confidence
intervals. Validate important decisions with paired builds.

#### Exploring and sharing a report

Write an offline interactive report to a file. Open it locally in a
browser with JavaScript enabled. Use the breakdown menu to compare daily
totals, the selected grouping, miss and bypass reasons, and matches across
worktrees. The page embeds the same aggregate data as `--format json` and
loads no external scripts, styles or data.

```console
$ cargo +nightly report cache -Zbuild-analysis --project editor --estimates --health --storage --format html --redact >cache.html
```

For sharing, `--redact` assigns report-local aliases to project, workspace
and package labels. Counts, dates, command names and timings remain visible.
Review the report before sharing it. The report reads completed histories
locally. Unsupported or incomplete files are skipped and counted.

Run a producer, a build in another checkout and a warm repeat with the
same flags. Capture stderr separately for each invocation. For example:

```console
$ CARGO_LOG=cargo::build_cache_report=debug cargo +nightly build -Zbuild-cache 2>producer.log
```

Read the JSON following each `build-cache-unit-v1 ` marker. This target
exposes package names, versions, target names, kinds and compile modes in
`identity`. For check mode, `identity.test` distinguishes test harnesses
from ordinary checks. The numeric `identity.unit` is local to the graph. Compare
packages across builds by name, version, target and mode. Separate feature
sets or profiles can produce multiple units. The records omit paths,
arguments, environment values and cache keys. Other stderr messages can
include private information.

`decision.outcome` records the action taken for each dispatched job:

* `fresh` reuses local outputs, including work completed by a concurrent build.
* `bypass` gives the exclusion in `decision.reason`. For example,
  `request-rejected` means Cargo could not verify the final request.
* `miss` runs an eligible command. For compiler candidates Cargo reports
  the furthest match, from `empty-index` through `request-mismatch`,
  `environment-mismatch` and `manifest-unavailable`. A request includes
  compiler, arguments, dependencies and source snapshots. Other reasons
  include `changed-inputs`, `stage-error`, `no-match` for scripts and
  `pipelined` when dependencies are still producing objects.
* `installed` replaces one compiler or build script command.
* `undecided` includes other jobs and failures before a decision.

`success` describes the job result. A later failure can follow an installation.
`job_us` measures elapsed microseconds from dispatch through job completion.
`decision_us` measures the portion through the decision, including startup,
final command preparation and any synchronous lookup and installation.
It is zero for undecided jobs. Within `timings`, `request_us` covers final
request verification, `restore_us` covers lookup through staging and
installation, `command_us` covers compiler or script execution, and
`record_us` covers capturing a result. Skipped phases report zero.
Background transfers overlap jobs. Use the separate storage summary for
worker totals because several units can share a transfer.

`cpu_user_us` and `cpu_system_us` give CPU time in microseconds spent in
user and kernel mode by the command. Multiple threads can accumulate
more CPU time than the elapsed `command_us`. On Unix, usage can include
descendants the command waited for. Windows counts only the command
process. `peak_rss` gives peak resident memory in bytes. These fields
are null when no process ran or the operating system supplied no
measurement. A measured CPU time of zero is valid for short commands.

`publication` reports local publication (`local`), submission to the storage
worker (`submitted`), or a reason Cargo could not record or publish an
eligible result, such as `embedded-path`, `macro-inputs`, `unverified-input`
or `diagnostics`. Submission does not confirm delivery. A null value means
no publication decision was recorded.

The `build-cache-summary-v1 ` JSON groups job counts (`jobs`) and sums of both
durations by outcome. Absent groups have zero jobs. Divide installed jobs
by installed plus missed jobs to measure reuse among eligible commands
when that denominator is positive. Group misses and bypasses by package
and sort by total job time to identify expensive work across a large graph.
Retries can dispatch a unit again. Parallel jobs overlap, so use a separate
wall clock for build duration and compare repeated runs to measure savings.
For example, group compiler and script time by package and target kind:

```console
$ sed -n 's/^.*build-cache-unit-v1 //p' producer.log | jq -s 'group_by(.identity.package,.identity.kind) | map({package: .[0].identity.package, kind: .[0].identity.kind, command_us: map(.timings.command_us) | add}) | sort_by(.command_us) | reverse'
```

### Verifying macro expansions

To check the results that Cargo restores for macro consumers, build into an
empty target directory with `build-cache.verify` set to `"macros"`:

```console
$ cargo +nightly build -Zbuild-cache --config 'build-cache.verify="macros"' --target-dir verify
```

Cargo compiles a copy of each restored package in a temporary directory,
without the environment variables that the request does not contain. It
compares the metadata, which covers all code of a library, or the finished
executable. If the results differ, Cargo names the macros and compiles the
package normally. It does not share the new result. The last line counts the
results that were equal, different or not comparable. An incremental build
script and a package that does not compile at another path are not comparable.

This takes longer than a build without a cache. Use it occasionally, for
example in a scheduled job or after adding a macro. A macro that depends on
the clock or a random number can still produce equal results by chance.

### Keeping the results of a package local

To keep the results of a package in each worktree, disable sharing in the
`Cargo.toml` at the root of the workspace:

```toml
[workspace.build-cache.package.tiny]
share = false
```

This applies to every version of `tiny`, also if it is a dependency. It
skips compilation caching and script replay, and takes precedence over
explicit script trust. If a procedural macro contains the package, Cargo
also compiles every package that can expand the macro. Use the setting for
a macro with inputs that Cargo cannot detect, or for a package that costs
less to compile than to verify and transfer. Cargo still checks local
freshness and can reuse other packages. Removing the setting makes existing
entries eligible again.

### Trusting a deterministic build script

`-Zbuild-cache-script=NAME` with `-Zbuild-cache` authorizes Cargo to reuse
the output of a **trusted workspace member** named `NAME`. To trust several
members with the same inputs, list their exact package names separated by
commas. The option is command-line only. On a match, Cargo restores private
writable files and replays the script directives and diagnostics. By default
Cargo checks the script executable's contents even when its compilation is
itself a cache hit. A missing or corrupt cache entry, or an existing output
tree, causes Cargo to run the script.

This option is an assertion by the user. Cargo cannot sandbox a script or
infer determinism from its rerun directives. Only use it for a script that:

* Is a pure function of file names and contents inside its package, Cargo's
  target, feature and profile settings, and declared environment values.
  It must declare all file and inherited environment reads with
  `rerun-if-changed` and `rerun-if-env-changed`.
* Uses `OUT_DIR` and manifest paths only to locate files. It must ignore
  prior outputs, file metadata, jobserver state, dynamic library paths and
  other machine-specific settings. It must never depend on the clock,
  randomness, subprocesses, external tools or the network.
* Writes only regular UTF-8 files and directories inside `OUT_DIR`, with
  no other side effects. Its output streams and generated data must be
  portable and safe to share with all readers of the cache.

Cargo limits this experiment to packages below the workspace root without
`links`. By default, Cargo excludes build dependencies and requires an empty
output directory and at least one relative file watch. Only rerun directives, `rustc-cfg`,
`rustc-check-cfg`, `rustc-env` and warnings are supported. Cargo checks
the executable, tools, package contents and directory membership, along
with the command environment and declared environment values. It leaves
overrides in effect and ignores scripts outside this subset.

Pass `-Zbuild-cache-script` before a Cargo alias or invoke the built-in
command directly. A workspace can define aliases, so Cargo rejects this
option when it appears in the expanded command.

#### Declaring generator inputs

To include linked build dependencies and additional inputs, append the complete
set of input files or directories to the package list. Separate paths with
`:` on Unix or `;` on Windows. For example, two generators might use the
same workspace schemas, configuration and immutable external compiler.

```console
$ cargo +nightly build -Zbuild-cache -Zbuild-cache-script=client,server:schemas:generator.toml:/opt/tools/v1/compiler
```

Relative inputs start at the workspace root. Use absolute paths for external
files and directories. Cargo binds those paths and their contents to the
request. It checks every declared tree, including directory membership, before
and after generation or restoration. Inputs must exist, with no symbolic links,
parent components or overlap with Cargo's target and build directories. Cargo
accepts up to 4096 additional entries, counting roots and their descendants.

In this mode, the trust assertion covers the linked dependencies and tools
as well as the script. The script may invoke the declared immutable tools.
Include all files they consult and keep their runtime environment fixed.
A private optimization cache must be disposable and have no observable
effect on generation.

The script must still declare its watches. Cargo accepts absolute watches
in the package and declared trees and rewrites workspace watches relative
to the package for replay. External watches retain their absolute paths.
Watches cannot extend the input set. Generated files, diagnostics and other
directives must remain independent of the checkout and output locations.
Cargo runs the script normally if it cannot verify the inputs or outputs.

#### Pinning a relocatable generator

A build dependency can embed a checkout path in the executable, for example
with `env!("CARGO_MANIFEST_DIR")`. The executable then differs across
checkouts. If the only effect of such paths is locating declared inputs,
you can explicitly vouch for equivalent generators across checkouts.
Append `@DIGEST` to the package list before the first input path.

```console
$ cargo +nightly build -Zbuild-cache "-Zbuild-cache-script=client,server@${GENERATOR_ID}:schemas:/opt/tools/v1/compiler"
```

**This changes the trust boundary.** Cargo uses your 64-character lowercase
hexadecimal digest and the checked inputs in place of the script executable
digest. Supply it from a trusted build environment. For example, hash a
canonical record of the toolchain and native environment, locked dependency
sources, build configuration and all generator inputs. Cover build scripts,
procedural macros, their tools and any environment they consult. Ensure that
all of these inputs stay fixed during the build. A constant label or the
lockfile alone cannot establish equivalence. Keep the default executable
check if you cannot audit this contract.

Cargo additionally binds the workspace manifest and lockfile, compiler,
compilation units, flags and features, and every path dependency of the
script, including transitive dependencies. It checks the output trees and
directives of workspace dependency build scripts that affect the generator.
Path dependencies must be inside the workspace and fit the input limits.
Artifact dependencies and custom lockfile paths cause a bypass. The digest
does not authorize any additional packages or external watches.

#### Planning generator reuse

Cargo can omit a pinned generator's executable and private prerequisites
when a local candidate matches the current command, environment, declared
inputs and graph. Shared prerequisites remain scheduled for other consumers.
With `@DIGEST`, any dependency script execution prevents early lookup,
including scripts from registry and Git dependencies. Compiler diagnostics
or script warnings in the skipped jobs also prevent pruning. Cargo restores
unused-dependency reports and includes verified generator sources and tools
in the output dep-info file. A worker checks all output objects and reparses
the directives under ordinary write admission. If the candidate disappears
or validation fails, Cargo drains the attempt and retries with the complete
graph.

Use `@closure-DIGEST` in place of `@DIGEST` only when you can vouch for
**every step in the generator dependency graph**. This includes deterministic
dependency scripts from all sources. All their inputs and effects must be covered
by the declared sources, explicit tool inputs and your digest. No skipped
command may have required side effects. The result must be independent of
the job count and build directory. Cargo can then use this evidence before
running the dependency scripts, and omits `NUM_JOBS` from the
command identity. It still validates explicit environment watches. Change
the digest whenever the toolchain, native environment or an otherwise
untracked input changes. Omit this permission if in doubt.

The cache report counts skipped generator prerequisites separately from
installed results. Skipped work is excluded from the hit-rate denominator.

### Choosing a trust boundary

A shared cache allows its writers to supply code to every reader.
For example, a pull request that runs arbitrary build scripts can also
modify files writable by that job. Give untrusted jobs separate Cargo
homes and separate destinations from release builds. Protect the socket,
provider executable and any configuration it reads. A read-only service
limits what a client can publish, but readers still trust every writer.

Use the [storage settings](config.md#storage) to choose a destination.
Avoid setting a destination globally if some projects contain private
source or generated data. Offline mode still permits directory sharing.
To stop sharing entirely, remove the destination from user configuration
and the environment. Before reusing a Cargo home, remember that selecting
the original destination again can replay pending uploads.

### Sharing compiled libraries through a directory

Set `storage.dir` in your Cargo home configuration, with `--config`, or
through `CARGO_STORAGE_DIR`. Use an absolute path to a trusted directory.
Project configuration cannot select a destination. Cargo uses a private
store in each Cargo home and copies verified files to and from a separate
`cargo/v1` directory under this path. This local option works offline.

Cargo tries to restore artifacts before admitting compiler work. It bounds
the wait and falls back to compilation on a miss or a storage failure.
After local publication, a background worker uploads complete entries.
Interrupted uploads can resume on the next build with the same directory
and repository identity. Replacing the directory disables replay of old
uploads. Deleting the local cache also removes its pending uploads.

Only share a directory with users you trust to provide executable code.
Artifacts can contain source paths, diagnostics and other private data.
Content digests detect damage but do not authenticate publishers.

### Sharing compiled libraries through a local service

On Unix, set `storage.endpoint` to the absolute path of a listening Unix
domain socket. The service must implement Cargo's experimental
[local storage protocol](storage-protocol.md). Configure the endpoint in
your Cargo home, via `CARGO_STORAGE_ENDPOINT` or with `--config`.
Set at most one of `storage.dir`, `storage.endpoint` and `storage.provider`.
Offline and frozen builds skip socket access and startup. An unavailable
service leaves the local store usable. A read-only service can supply
existing entries and receives no uploads. The identity returned by the
service and the endpoint path scope pending uploads. Selecting a different
destination leaves the old queue untouched.

### Storage timeouts

On a slower service you can extend the budget for one operation and the
time Cargo waits for initial lookups independently. For example, set these
values in `$CARGO_HOME/config.toml` if the service accepts two-second
requests.

```toml
[storage]
request-timeout-ms = 2000
prefetch-timeout-ms = 5000
```

`request-timeout-ms` accepts 1 to 5,000 milliseconds and defaults to 200.
It covers connection establishment, startup if needed, and request and
response I/O. `prefetch-timeout-ms` accepts 1 to 10,000 milliseconds and
defaults to 250. The latter bounds the caller's initial wait across requests.
An artifact can require several requests. Longer waits can delay a local
build when a service is unavailable. Neither setting changes the publication
wait. Cargo accepts these settings only from the user, environment or
command line.

### Waiting for build cache publication

By default Cargo makes a best effort to publish reusable results and leaves
pending uploads in the local store for a later invocation. Before discarding
a private Cargo home, use `--config storage.build-cache-wait=30` with
`-Zbuild-cache`, `-Zsource-cache` or both and a writable storage destination.
All builds in the command and the source worker share a 30-second
completion budget. Compilation time does not consume that budget.
A source-only command such as `cargo fetch -Zsource-cache` also honors
the setting. Cargo checks source publication before executing `cargo run`
programs. The setting accepts an integer from 1 to
300 seconds in user configuration, the environment or on the command line.
A project cannot request this wait.

Cargo reports an error if the local cache cannot be opened, the destination
is unavailable or read-only, uploads could not be queued, or delivery
still has pending work at the deadline. Failed transfers can leave work for another invocation. This
check covers queued build results and captured source snapshots for this
destination. Only eligible results are captured. A publication does not
guarantee retention or a future hit. When a source snapshot already exists,
Cargo checks the current index and reads and verifies its manifest and object
before skipping duplicate writes. Missing data can be uploaded again.

For daily use in a trusted environment, put both switches in a dedicated
Cargo home's `config.toml` and enable strict completion only for producers
that need it. For example, on nightly:

```toml
[unstable]
build-cache = true
source-cache = true

[storage]
dir = "/absolute/path/to/trusted/cache"
```

```console
$ cargo +nightly build --config storage.build-cache-wait=30
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --storage-report
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=2GiB --dry-run
```

Inspect `pending_uploads` and the collection preview before removing
`--dry-run`. A [build cache report](#measuring-build-cache-effectiveness)
shows which work the consumer reused.

To retry queued uploads without building or collecting anything, select the
same destination and use the same Cargo home. This also works outside a
workspace.

```console
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --storage-flush
```

This command waits up to 30 seconds by default. Set
`storage.build-cache-wait` to change the deadline. A service must be
writable and online. Offline and frozen commands never contact a service.
The command cannot be combined with `--dry-run`, collection limits or `--storage-report`.

### Named storage providers

You can name a provider in `$CARGO_HOME/config.toml`. Select it with
`storage.provider`, `CARGO_STORAGE_PROVIDER` or `--config`. Names use
lowercase ASCII letters, digits and hyphens. Merely defining a provider
does not enable it. Each provider needs either `dir` or `endpoint`.

```toml
[storage]
provider = "local"

[storage.providers.local]
endpoint = "/home/me/.cache/build-store/service.sock"
command = ["/home/me/bin/build-store", "serve"]

[storage.providers.files]
dir = "/home/me/.cache/shared-objects"
```

The optional `command` is an argument array. Its first element must be
an absolute executable path. Supply it only in Cargo home configuration
or with `--config`. Cargo checks where each argument came from. Project
configuration cannot choose a provider, authorize export or add arguments.
Cargo rejects storage settings from a command alias that supplies
`--config`. Use only a trusted executable and private paths outside the
source tree.
Cargo runs no shell and performs no executable discovery.

On Linux, Cargo can start the configured command when the socket is absent.
It creates the last directory component if needed. The directory must be
owned by the current user, accessible only to that user and free of symlink
components. Cargo serializes starts there. It leaves an existing endpoint
alone even if the service is unavailable or incompatible. Remove a stale
socket yourself after checking that the old service has stopped.

The program runs in the socket directory in a new session. Its environment
contains only `CARGO_STORAGE_ENDPOINT`. Standard streams point to the null
device. Cargo keeps no daemon logs. The kernel must support marking all
other descriptors close-on-exec with `close_range`. Otherwise startup
fails and the build continues locally. Other Unix platforms can connect to
a running service. They ignore the startup command.

The program should stay in the foreground and become ready for Connect
requests within the operation budget (200 ms by default). Cargo attempts to stop
a new process that fails readiness. A ready service can outlive Cargo and
manages its own lifetime. Use `CARGO_LOG=cargo::shared_storage=debug`
to inspect client failures, cancellation and shutdown counters.

## builtin-dependencies
* Tracking Issue: [rust-lang/cargo#16960](https://github.com/rust-lang/cargo/issues/16960)
- RFC: [rust-lang/rfcs#3875](https://rust-lang.github.io/rfcs/3875-build-std-explicit-dependencies.html)

Allows specifying dependencies on standard library crates, like so:

```toml
[dependencies]
std = { builtin = true, optional = true }
core = { builtin = true}
```

Specifying builtin dependencies explicitly pairs well with `-Zbuild-std` and is
also useful for `#[no_std]` crates. See the RFC for further details.

The Package ID specification can refer to builtin packages using the form
`builtin://.#<name>`. For example, `builtin://.#core` identifies the builtin
core package, distinguishing it from packages named "core" from other sources.

## term-graphics
* Tracking Issue: [rust-lang/rust#165164](https://github.com/rust-lang/rust/issues/165164)

The `-Z term-graphics` enables the `term.graphics` configuration option to
control whether Cargo and `rustc` use graphical decorations and source
snippets in their diagnostic output.
If the `-Z term-graphics` unstable flag is not enabled, then the
`term.term-graphics` configuration will be ignored.


### Added to Configuration

- Type: boolean
- Default: auto-detect
- Environment: `CARGO_TERM_GRAPHICS`

Controls the use of graphical decorations and source snippets in diagnostic
output. The output when this is `false`, was primarily designed to be usable by
users relying on Text-To-Speech and Braille displays.


# Stabilized and removed features

## Compile progress

The compile-progress feature has been stabilized in the 1.30 release.
Progress bars are now enabled by default.
See [`term.progress`](config.md#termprogresswhen) for more information about
controlling this feature.

## Edition

Specifying the `edition` in `Cargo.toml` has been stabilized in the 1.31 release.
See [the edition field](manifest.md#the-edition-field) for more information
about specifying this field.

## rename-dependency

Specifying renamed dependencies in `Cargo.toml` has been stabilized in the 1.31 release.
See [renaming dependencies](specifying-dependencies.md#renaming-dependencies-in-cargotoml)
for more information about renaming dependencies.

## Alternate Registries

Support for alternate registries has been stabilized in the 1.34 release.
See the [Registries chapter](registries.md) for more information about alternate registries.

## Offline Mode

The offline feature has been stabilized in the 1.36 release.
See the [`--offline` flag](../commands/cargo.md#option-cargo---offline) for
more information on using the offline mode.

## publish-lockfile

The `publish-lockfile` feature has been removed in the 1.37 release.
The `Cargo.lock` file is always included when a package is published if the
package contains a binary target. `cargo install` requires the `--locked` flag
to use the `Cargo.lock` file.
See [`cargo package`](../commands/cargo-package.md) and
[`cargo install`](../commands/cargo-install.md) for more information.

## default-run

The `default-run` feature has been stabilized in the 1.37 release.
See [the `default-run` field](manifest.md#the-default-run-field) for more
information about specifying the default target to run.

## cache-messages

Compiler message caching has been stabilized in the 1.40 release.
Compiler warnings are now cached by default and will be replayed automatically
when re-running Cargo.

## install-upgrade

The `install-upgrade` feature has been stabilized in the 1.41 release.
[`cargo install`] will now automatically upgrade packages if they appear to be
out-of-date. See the [`cargo install`] documentation for more information.

[`cargo install`]: ../commands/cargo-install.md

## Profile Overrides

Profile overrides have been stabilized in the 1.41 release.
See [Profile Overrides](profiles.md#overrides) for more information on using
overrides.

## Config Profiles

Specifying profiles in Cargo config files and environment variables has been
stabilized in the 1.43 release.
See the [config `[profile]` table](config.md#profile) for more information
about specifying [profiles](profiles.md) in config files.

## crate-versions

The `-Z crate-versions` flag has been stabilized in the 1.47 release.
The crate version is now automatically included in the
[`cargo doc`](../commands/cargo-doc.md) documentation sidebar.

## Features

The `-Z features` flag has been stabilized in the 1.51 release.
See [feature resolver version 2](features.md#feature-resolver-version-2)
for more information on using the new feature resolver.

## package-features

The `-Z package-features` flag has been stabilized in the 1.51 release.
See the [resolver version 2 command-line flags](features.md#resolver-version-2-command-line-flags)
for more information on using the features CLI options.

## Resolver

The `resolver` feature in `Cargo.toml` has been stabilized in the 1.51 release.
See the [resolver versions](resolver.md#resolver-versions) for more
information about specifying resolvers.

## extra-link-arg

The `extra-link-arg` feature to specify additional linker arguments in build
scripts has been stabilized in the 1.56 release. See the [build script
documentation](build-scripts.md#outputs-of-the-build-script) for more
information on specifying extra linker arguments.

## configurable-env

The `configurable-env` feature to specify environment variables in Cargo
configuration has been stabilized in the 1.56 release. See the [config
documentation](config.html#env) for more information about configuring
environment variables.

## rust-version

The `rust-version` field in `Cargo.toml` has been stabilized in the 1.56 release.
See the [rust-version field](manifest.html#the-rust-version-field) for more
information on using the `rust-version` field and the `--ignore-rust-version` option.

## patch-in-config

The `-Z patch-in-config` flag, and the corresponding support for
`[patch]` section in Cargo configuration files has been stabilized in
the 1.56 release. See the [patch field](config.html#patch) for more
information.

## edition 2021

The 2021 edition has been stabilized in the 1.56 release.
See the [`edition` field](manifest.md#the-edition-field) for more information on setting the edition.
See [`cargo fix --edition`](../commands/cargo-fix.md) and [The Edition Guide](../../edition-guide/index.html) for more information on migrating existing projects.


## Custom named profiles

Custom named profiles have been stabilized in the 1.57 release. See the
[profiles chapter](profiles.md#custom-profiles) for more information.

## Profile `strip` option

The profile `strip` option has been stabilized in the 1.59 release. See the
[profiles chapter](profiles.md#strip) for more information.

## Future incompat report

Support for generating a future-incompat report has been stabilized
in the 1.59 release. See the [future incompat report chapter](future-incompat-report.md)
for more information.

## Namespaced features

Namespaced features has been stabilized in the 1.60 release.
See the [Features chapter](features.md#optional-dependencies) for more information.

## Weak dependency features

Weak dependency features has been stabilized in the 1.60 release.
See the [Features chapter](features.md#dependency-features) for more information.

## timings

The `-Ztimings` option has been stabilized as `--timings` in the 1.60 release.
The timings output format option
(e.g., the `--timings=html` and the machine-readable `--timings=json` output)
has been removed in 1.94.0-nightly.

## config-cli

The `--config` CLI option has been stabilized in the 1.63 release. See
the [config documentation](config.html#command-line-overrides) for more
information.

## multitarget

The `-Z multitarget` option has been stabilized in the 1.64 release.
See [`build.target`](config.md#buildtarget) for more information about
setting the default [target platform tuples][target tuple].

## crate-type

The `--crate-type` flag for `cargo rustc` has been stabilized in the 1.64
release. See the [`cargo rustc` documentation](../commands/cargo-rustc.md)
for more information.


## Workspace Inheritance

Workspace Inheritance has been stabilized in the 1.64 release.
See [workspace.package](workspaces.md#the-package-table),
[workspace.dependencies](workspaces.md#the-dependencies-table),
and [inheriting-a-dependency-from-a-workspace](specifying-dependencies.md#inheriting-a-dependency-from-a-workspace)
for more information.

## terminal-width

The `-Z terminal-width` option has been stabilized in the 1.68 release.
The terminal width is always passed to the compiler when running from a
terminal where Cargo can automatically detect the width.

## sparse-registry

Sparse registry support has been stabilized in the 1.68 release.
See [Registry Protocols](registries.md#registry-protocols) for more information.

### `cargo logout`

The [`cargo logout`] command has been stabilized in the 1.70 release.

[target tuple]: ../appendix/glossary.md#target '"target" (glossary)'
[`cargo logout`]: ../commands/cargo-logout.md

## `doctest-in-workspace`

The `-Z doctest-in-workspace` option for `cargo test` has been stabilized and
enabled by default in the 1.72 release. See the
[`cargo test` documentation](../commands/cargo-test.md#working-directory-of-tests)
for more information about the working directory for compiling and running tests.

## keep-going

The `--keep-going` option has been stabilized in the 1.74 release. See the
[`--keep-going` flag](../commands/cargo-build.html#option-cargo-build---keep-going)
in `cargo build` as an example for more details.

## `[lints]`

[`[lints]`](manifest.html#the-lints-section) (enabled via `-Zlints`) has been stabilized in the 1.74 release.

## credential-process

The `-Z credential-process` feature has been stabilized in the 1.74 release.

See [Registry Authentication](registry-authentication.md) documentation for details.

## registry-auth

The `-Z registry-auth` feature has been stabilized in the 1.74 release with the additional
requirement that a credential-provider is configured.

See [Registry Authentication](registry-authentication.md) documentation for details.

## check-cfg

The `-Z check-cfg` feature has been stabilized in the 1.80 release by making it the
default behavior.

See the [build script documentation](build-scripts.md#rustc-check-cfg) for information
about specifying custom cfgs.

## Edition 2024

The 2024 edition has been stabilized in the 1.85 release.
See the [`edition` field](manifest.md#the-edition-field) for more information on setting the edition.
See [`cargo fix --edition`](../commands/cargo-fix.md) and [The Edition Guide](../../edition-guide/index.html) for more information on migrating existing projects.

## Automatic garbage collection

Support for automatically deleting old files was stabilized in Rust 1.88.
More information can be found in the [config chapter](config.md#cache).

## doctest-xcompile

Doctest cross-compiling is now unconditionally enabled starting in Rust 1.89. Running doctests with `cargo test` will now honor the `--target` flag.

## package-workspace

Multi-package publishing has been stabilized in Rust 1.90.0.

## build-dir

Support for `build.build-dir` was stabilized in the 1.91 release.
See the [config documentation](config.md#buildbuild-dir) for information about changing the build-dir

## Build-plan

The `--build-plan` argument for the `build` command has been removed in 1.93.0-nightly.
See <https://github.com/rust-lang/cargo/issues/7614> for the reason for its removal.

## config-include

Support for including extra configuration files via the `include` config key
has been stabilized in 1.93.0.
See the [`include` config documentation](config.md#include) for more.

## pubtime

The `pubtime` index field  has been stabilized in Rust 1.94.0.

## feature-metadata

* Tracking Issue: [#14157](https://github.com/rust-lang/cargo/issues/14157)
* RFC: [#3416](https://github.com/rust-lang/rfcs/blob/master/text/3416-feature-metadata.md)

This allows defining features with a metadata table.

```toml
cargo-features = ["feature-metadata"]

[package]
# ...

[features]
# same as `foo = []`
foo = { enables = [] }
```

The required `enables` field is equivalent to the array-of-strings syntax.

With `feature-metadata` enabled, `cargo metadata --format-version 1` includes a
`features_v2` field alongside the existing `features` field. It mirrors every
feature as an object with an `enables` array and other metadata fields:

```json
"features_v2": {
  "foo": { "enables": [] },
  "serde": {
    "enables": ["dep:serde"],
    "doc": "Enables support for serialization via serde."
  }
}
```

For other metadata fields, see the subsections below.

### feature-documentation

* Tracking Issue: [#17445](https://github.com/rust-lang/cargo/issues/17445)
* RFC: [#3485](https://github.com/rust-lang/rfcs/blob/master/text/3485-feature-documentation.md)

This adds a `doc` field to the feature table,
which provides documentation for the feature.

```toml
cargo-features = ["feature-metadata"]

[package]
# ...

[features.serde]
enables = []
doc = "Enables support for serialization and deserialization via serde."
```

The documentation can be consumed and displayed by tools.
It can be a multi-line TOML string, contain multiple paragraphs, and use Markdown markup,
similarly to Rust doc comments.
Tools may only display the first paragraph in some contexts, which should therefore be
relatively short and make sense without the rest of the description.

## lockfile-path

Support for `resolver.lockfile-path` config field has been stabilized in Rust 1.97.0.

## warnings

The `build.warnings` config field has been stabilized in Rust 1.97.

## update-breaking

The `cargo update -Zunstable-options --breaking` flag has been removed in 1.99-nightly.
See <https://github.com/rust-lang/cargo/pull/17333> for the reason for its removal.

## build-dir-new-layout

The new build-dir filesystem layout was stabilized in the 1.100.0 release.

## `[lints.cargo]`

Cargo's linting system and the `[lints.cargo]` table have been stabilized in Rust 1.100.
See the [lints chapter](lints.md) and [the lints section](manifest.md#the-lints-section)
for information about configuring Cargo lints.

## min-publish-age

Minimum publish-age configuration for dependency resolution was stabilized in Rust 1.100.
See the [minimum publish-age configuration](config.md#registryglobal-min-publish-age)
and [resolver behavior](resolver.md#publish-age) for more information.

## asymmetric-token

The `-Z asymmetric-token` flag and `cargo:paseto` credential provider have been removed in 1.100-nightly.
See <https://github.com/rust-lang/cargo/pull/17333> for the reason for its removal.

## trim-paths

The `trim-paths` profile option was stabilized in Rust 1.101.
See the [`trim-paths` profile setting](profiles.md#trim-paths)
for more information.

## mem-stats

Reporting peak memory usage in `--timings` HTML output was stabilized in Rust 1.103.
See [the timings doc](timings.md#reading-the-graphs) for more information.
