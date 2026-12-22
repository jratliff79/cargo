# Cargo with a shared build cache

This fork of [Cargo] shares compiled crates between worktrees and projects. A
crate that one worktree has compiled is restored in the next one. [Casita]
stores the results in a local, content-addressed repository.

## Try it

On Linux with Nix, start a shell with this Cargo, Casita and a Rust toolchain:

```sh
nix develop github:pveierland/cargo
```

Then use Cargo as usual. Nothing needs to be installed or started. To use your
own toolchain, put the package `github:pveierland/cargo#cargo-casita` before it
on `PATH`.

## Verify sharing

Build the same project in two worktrees and count the compiler runs:

```sh
git worktree add ../second
cargo build -v 2>&1 | grep -c 'Running.*rustc'
cd ../second
cargo build -v 2>&1 | grep -c 'Running.*rustc'
```

The second number is much lower. `Compiling` messages also appear for restored
crates, so only the `Running` lines count.

To confirm that the results come from Casita, repeat the second build with an
empty Cargo home and target directory:

```sh
CARGO_HOME=$(mktemp -d) cargo build -v --target-dir target/casita 2>&1 | grep -c 'Running.*rustc'
```

## Reports

Cargo records statistics if these variables are set during the build:

```sh
export CARGO_STORAGE_HISTORY=true CARGO_UNSTABLE_BUILD_ANALYSIS=true
```

| Command | Shows |
| --- | --- |
| `cargo report cache --all-projects --group-by worktree` | Reuse in each worktree |
| `cargo report cache --all-projects --misses` | Why crates were compiled |
| `cargo report cache --all-projects --health --storage --format html > cache.html` | A page with charts, storage use and integrity |

## Clean up

`cargo clean` leaves the cache alone. Results are kept in the Cargo home and in
Casita, and each has its own limit. Both commands only preview the removal.

```sh
# Cargo home. Remove --dry-run to apply.
cargo clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=10GiB --dry-run

# Casita. Add --apply to apply.
nix run github:pveierland/cargo#casita-cargo-storage -- \
  --repository ~/.local/state/cargo-casita/repository maintain --max-bytes 10000000000
```

Replace `maintain --max-bytes …` with `status` to see the size of the
repository, or with `health` to check its integrity.

## Share more

| Setting | Effect |
| --- | --- |
| `CARGO_PROFILE_DEV_TRIM_PATHS=all` | Share the crates of a workspace and its path dependencies, not only registry crates. The shell sets this. |
| `CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID=<id>` | Share procedural macros and compiled build scripts. The value must change with the native compiler, linker and libraries. |
| `CARGO_STORAGE_BUILD_CACHE_GENERATED=<packages>` | Share local packages that include code from `OUT_DIR`. |
| `share = false` in `[workspace.build-cache.package.<name>]` | Never share this package. |
| `CARGO_STORAGE_PROVIDER=` | Build without Casita. |

Build scripts still run in each worktree, and programs and tests are still
linked there. See [Build cache] for the details.

[Build cache]: ../doc/book/src/reference/unstable.md#build-cache
[Cargo]: https://github.com/rust-lang/cargo
[Casita]: https://github.com/pveierland/casita
