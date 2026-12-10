#!/usr/bin/env bash
# Checks the macOS client's crates from Linux: clippy for
# aarch64-apple-darwin on the crates that build for macOS, in a rust
# container with podman, since Fedora's Rust has no macOS standard
# library. Checking needs no macOS SDK or linker.
#
#   tools/dev/check-macos.sh
#
# The working tree is mounted read-only (so Cargo.lock must be current).
# rustup's toolchains, cargo's registry, and the build output live in
# named volumes, so later runs download and rebuild only what changed.
# The image's Rust matches rust-toolchain.toml; bump it with that file.
set -euo pipefail

cd "$(dirname "$0")/../.."

podman run --rm \
    --security-opt label=disable \
    -v "$PWD:/src:ro" \
    -v niox-macos-rustup:/usr/local/rustup \
    -v niox-macos-cargo:/usr/local/cargo/registry \
    -v niox-macos-target:/target \
    -e CARGO_TARGET_DIR=/target \
    -w /src \
    docker.io/library/rust:1.100-slim-trixie sh -euc '
        rustup component add clippy >/dev/null 2>&1
        rustup target add aarch64-apple-darwin >/dev/null 2>&1
        cargo clippy --locked --target aarch64-apple-darwin \
            -p niox-config -p niox-transport -p niox-km -p niox-mac --all-targets -- -D warnings
    '
