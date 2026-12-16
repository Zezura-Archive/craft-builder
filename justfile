set shell := ["bash", "-euo", "pipefail", "-c"]
set positional-arguments

# List recipes
default:
    @just --list

# Clone, sync, build, release and delete the default caches, after asking; extra options pass through (e.g. --only filmcraft -j 8)
[confirm]
release *args:
    nix run . -- --config config.toml --release "$@"

# Clone, sync and build the forks; no releases
build-forks *args:
    nix run . -- --config config.toml --build "$@"

# Clone and sync only
sync *args:
    nix run . -- --config config.toml --sync "$@"

# Build the Nix package
build *args:
    nix build "$@"

# Build with cargo
compile *args:
    cargo build "$@"

# Run craft-builder's tests
test *args:
    cargo test "$@"

# Format all files
fmt:
    #!/usr/bin/env bash
    set -euo pipefail
    run() {
        local out status=0
        out=$("$@" 2>&1) || status=$?
        if ((status)); then
            printf '%s\n' "$out" >&2
            return "$status"
        fi
    }
    run cargo fmt
    run alejandra --quiet .
    run tombi format .
    run rumdl fmt .
    run shfmt --write .envrc
    run just --fmt --unstable

# Check formatting of all files
check:
    cargo fmt --check
    alejandra --quiet --check .
    tombi format --check .
    rumdl fmt --check .
    shfmt --diff .envrc
    just --fmt --check --unstable

# Delete CARGO_TARGET_DIR and SCCACHE_DIR
[confirm]
clean:
    nix run . -- --config config.toml --clean
