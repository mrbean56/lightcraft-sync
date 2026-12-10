#!/usr/bin/env bash
# Build a static musl binary of the LightCraft Sync hub.
#
#   packaging/native/build-static.sh                        # x86_64-unknown-linux-musl
#   packaging/native/build-static.sh aarch64-unknown-linux-musl
#
# The output is dist/release/lightcraft-sync-<version>-linux-<arch>-musl. It has no glibc
# dependency, so it runs on any Linux of that architecture (Alpine, old distros, a scratch image).
#
# ring (the TLS provider) contains C. On x86_64 the musl target usually builds with Rust's
# self-contained toolchain; if cc cannot find the startup objects, install musl-tools. A cross
# aarch64 build needs an aarch64 musl C compiler and these variables:
#   CC_aarch64_unknown_linux_musl / CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER.
# The release pipeline uses the rust:1.95-alpine image instead, which has both natively.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"

target=${1:-x86_64-unknown-linux-musl}
case "$target" in
    x86_64-unknown-linux-musl) arch=amd64 ;;
    aarch64-unknown-linux-musl) arch=arm64 ;;
    *) echo "unsupported target $target" >&2; exit 2 ;;
esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
rustup target add "$target" >/dev/null 2>&1 || true
cargo build --release --locked -p lightcraft-sync --target "$target"

mkdir -p dist/release
out="dist/release/lightcraft-sync-${version}-linux-${arch}-musl"
install -m 0755 "target/${target}/release/lightcraft-sync" "$out"
if command -v file >/dev/null 2>&1; then file "$out"; fi
echo "$out"
