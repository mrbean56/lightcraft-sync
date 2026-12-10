#!/usr/bin/env bash
# Build the LightCraft Sync hub .deb and .rpm with nfpm.
#
#   packaging/native/build-packages.sh                 # deb + rpm for this machine
#   packaging/native/build-packages.sh deb             # one format
#   TARGET=aarch64-unknown-linux-gnu packaging/native/build-packages.sh
#
# The release pipeline hands in a static binary it already built:
#   BINARY=dist/release/lightcraft-sync-0.22.0-sync.1-linux-arm64-musl \
#     TARGET=aarch64-unknown-linux-musl packaging/native/build-packages.sh all
#
# Requires: a Rust toolchain, the target installed (`rustup target add …`), a C toolchain for ring,
# and nfpm (https://nfpm.goreleaser.com, $NFPM or on PATH). Packages land in dist/release/.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"

format=${1:-all}
case "$format" in deb|rpm|all) ;; *) echo "usage: $0 [deb|rpm|all]" >&2; exit 2 ;; esac

target=${TARGET:-$(rustc -vV | sed -n 's/^host: //p')}
case "$target" in
    x86_64-*) arch=amd64 ;;
    aarch64-*) arch=arm64 ;;
    armv7*) arch=armhf ;;
    riscv64-*) arch=riscv64 ;;
    *) echo "unsupported target $target" >&2; exit 2 ;;
esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
[ -n "$version" ] || { echo "cannot read the workspace version from Cargo.toml" >&2; exit 1; }

nfpm=${NFPM:-nfpm}
command -v "$nfpm" >/dev/null 2>&1 || { echo "nfpm not found: install it or set NFPM=/path/to/nfpm" >&2; exit 1; }

mkdir -p dist/native dist/release
if [ -n "${BINARY:-}" ]; then
    # A binary someone else built (the release workflow's static musl one): package it as is.
    [ -x "$BINARY" ] || { echo "BINARY=$BINARY is not executable" >&2; exit 1; }
    echo "packaging ${BINARY} as ${version} for ${target}"
    # The release pipeline passes the staging path itself, so copying would be self-to-self.
    [ "$(readlink -f "$BINARY")" = "$(readlink -f dist/native/lightcraft-sync)" ] \
        || install -m 0755 "$BINARY" dist/native/lightcraft-sync
else
    echo "building lightcraft-sync ${version} for ${target}"
    cargo build --release --locked -p lightcraft-sync --target "$target"
    binary="target/${target}/release/lightcraft-sync"
    [ -x "$binary" ] || { echo "missing $binary" >&2; exit 1; }
    install -m 0755 "$binary" dist/native/lightcraft-sync
fi

export VERSION="$version" NFPM_ARCH="$arch"
for packager in deb rpm; do
    [ "$format" = all ] || [ "$format" = "$packager" ] || continue
    "$nfpm" package --config packaging/native/nfpm.yaml --packager "$packager" --target dist/release/
done

echo
ls -l dist/release/lightcraft-sync_* 2>/dev/null || ls -l dist/release/
