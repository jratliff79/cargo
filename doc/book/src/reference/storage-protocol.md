# Local storage protocol

Cargo exchanges opaque build data with a trusted service on a Unix domain
stream socket. Both processes need access to the same private staging
directory. Use this experimental service only within one trust domain.
Content checks detect corruption. The publisher can supply executable code.

## Wire format

Use [Connect unary RPCs](https://connectrpc.com/docs/protocol/#unary-request)
over HTTP/1.1. Send a POST to `/cargo.storage.v1.StorageService/` followed
by the method name. Include `Connect-Protocol-Version: 1`,
`Content-Type: application/proto` and `Connect-Timeout-Ms`. The body is
one uncompressed binary Protobuf message without a length prefix.
Return HTTP 200 and `application/proto` on success. For errors use the
Connect error format and appropriate HTTP status. Cargo discards error
bodies and treats an invalid or failed exchange as a cache failure.

The schema in `src/shared_storage/tier/protocol/storage.proto` defines the
service. A provider can generate bindings directly from it.

```protobuf
{{#include ../../../../src/shared_storage/tier/protocol/storage.proto}}
```

## Negotiation and connection lifetime

Begin with `GetCapabilities`. Return the exact service name
`cargo.storage.v1.StorageService`, a stable repository identifier, and the
access level. The repository ID must distinguish unrelated repositories
even if they use the same socket at different times. Use 1 to 256 UTF-8
bytes without control characters. Check this ID on **every** transfer
before accessing staging. HTTP connections may be reused or replaced
between calls. A read-only service must support `Get`. A read-write service
must also support both write methods.

Cargo offers 65,536 bytes per control message and 1,024 bytes per token.
Select a message limit from 256 bytes up to the offered limit, and a
positive token limit up to the offered limit. Measure encoded message
bodies separately from the staged file. Tokens are opaque, nonempty UTF-8
strings without control characters. Compare tokens exactly.

Cargo applies a 200 ms operation budget by default. The user can
[configure timeouts](unstable.md#storage-timeouts) up to 5,000 ms per
operation. The service can enforce a shorter limit. Bound connection establishment,
request and response I/O, and retries by the time remaining. The peer
must tolerate a client closing the connection and removing the staging
directory during an operation. A lost write response leaves completion
unknown. A client can retry an immutable put. Before retrying a conditional
write after a conflict, fetch the current index and merge again.

## Keys and staging

Each key has a kind, `/`, and 64 lowercase hexadecimal digits.

| Kind | Name | Maximum bytes | Write method |
|---|---|---:|---|
| `object` | BLAKE3 of the contents | 2,147,483,648 | `Put` |
| `manifest` | BLAKE3 of the contents | 16,777,216 | `Put` |
| `index` | Opaque lookup key | 4,194,304 | `PutIf` |

The caller creates a fresh private directory with mode `0700`. Supply its
absolute UTF-8 path, up to 4,096 bytes, without parent components or
redundant separators. The only allowed child is a regular file named
`data`. Never follow a symlink or open a special file. Treat an invalid
key, repository, staging path, type, length or digest as an error. Never
write into a build directory, a target directory or a live store object.

* `Get` starts with an empty directory. For a miss return `MISSING` and
  leave it empty. For a hit create `data` exclusively, close it and return
  `PRESENT` with its exact size, including zero. An index hit also requires
  a token for the observed version. Other hits omit the token.
* `Put` requires a staged object or manifest. Verify the digest, publish
  atomically and return `STORED`. An identical existing value succeeds.
  Concurrent writers must validate the winning value.
* `PutIf` replaces an index atomically. With no `expected_token` the
  index must be absent. Otherwise require the exact current token. On a
  mismatch leave the index unchanged and return `CONFLICT`. On success
  install the staged bytes and return `STORED`. An old token must never
  authorize replacement of a different version.

Omit size and token from all other replies. Only `PutIf` accepts an
expected token. The provider must finish reading a staged upload before
acknowledging it. Cargo verifies downloads before local publication.
It publishes immutable members and the manifest before referencing them
in an index. Eviction can still leave an incomplete result, in which case
Cargo uses the ordinary build path.

## Checking interoperability

Start a service with an empty test repository and point Cargo at its socket
using `CARGO_STORAGE_ENDPOINT`. Use a trusted, disposable directory and a
nightly Cargo with `-Zbuild-cache`. To exercise the directory backend with
the same inputs, unset the endpoint and set `CARGO_STORAGE_DIR` instead.
This example uses a registry library with no dependencies or build script.
It requires access to the registry for the initial source downloads. Keep
the toolchain and path trimming identical in both builds.

```sh
root=$(mktemp -d)
cd "$root"
cargo new --bin --vcs none producer
printf 'itoa = "=1.0.18"\n' >> producer/Cargo.toml
cat > producer/src/main.rs <<'RS'
fn main() {
    println!("{} {}", itoa::Buffer::new().format(42), env!("CARGO_MANIFEST_DIR"));
}
RS
cp -R producer consumer
for name in producer consumer; do
    export CARGO_HOME="$root/home-$name"
    export CARGO_TARGET_DIR="$root/target-$name"
    cargo build -v -Zbuild-cache --config 'profile.dev.trim-paths="all"' \
        --manifest-path "$name/Cargo.toml"
    "$CARGO_TARGET_DIR/debug/producer"
done
cargo build -v -Zbuild-cache --config 'profile.dev.trim-paths="all"' \
    --manifest-path consumer/Cargo.toml
```

The first build should run rustc for both crates. Confirm that the service
received immutable members and a manifest before the conditional index
update. The consumer should fetch the index, manifest and missing objects,
run rustc only for the binary and print `42` followed by its own directory.
The last build should be fresh. Repeat with a new empty repository and a
fresh consumer home and target directory to confirm that rustc runs again
for the library. A successful build alone does not establish a cache hit.
