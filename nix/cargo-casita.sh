#!@shell@
# Run Cargo with its build cache enabled and a Casita repository as the storage
# provider. Cargo starts the provider when nothing listens on the socket.
set -euo pipefail

export CARGO_UNSTABLE_BUILD_CACHE="${CARGO_UNSTABLE_BUILD_CACHE-true}"

# Keep a destination chosen in the environment. An empty provider name selects
# none, which leaves only the storage in the Cargo home.
if [[ -v CARGO_STORAGE_DIR || -v CARGO_STORAGE_ENDPOINT || -n ${CARGO_STORAGE_PROVIDER-} ]]; then
    exec @cargo@ "$@"
elif [[ -v CARGO_STORAGE_PROVIDER ]]; then
    unset CARGO_STORAGE_PROVIDER
    exec @cargo@ "$@"
fi

state="${XDG_STATE_HOME:-${HOME-}/.local/state}/cargo-casita"

# The path becomes part of a quoted TOML string. Build without a provider when
# it cannot, or when the directories cannot be private to this user.
if [[ $state != /* || $state == *[\"\\[:cntrl:]]* ]] ||
    ! @install@ -d -m 700 "$state" "$state/repository" "$state/socket" 2>/dev/null; then
    echo "warning: building without Casita because its directory is not usable: $state" >&2
    exec @cargo@ "$@"
fi

# Nested Cargo processes inherit the environment and use the same service. The
# command is accepted only from the Cargo home or the command line.
export CARGO_STORAGE_PROVIDER=casita
export CARGO_STORAGE_PROVIDERS_CASITA_ENDPOINT="$state/socket/cargo.sock"

# Opening a repository or reading a large artifact can take longer than the
# default limits.
export CARGO_STORAGE_PREFETCH_TIMEOUT_MS="${CARGO_STORAGE_PREFETCH_TIMEOUT_MS-10000}"
export CARGO_STORAGE_REQUEST_TIMEOUT_MS="${CARGO_STORAGE_REQUEST_TIMEOUT_MS-5000}"

exec @cargo@ --config \
    "storage.providers.casita.command = [\"@provider@\", \"--repository\", \"$state/repository\", \"--max-timeout-ms\", \"5000\"]" \
    "$@"
