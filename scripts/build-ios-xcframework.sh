#!/usr/bin/env bash
# Build the Rust core (apps/lightcraft-android, the UniFFI crate the Android app also uses) for
# iOS, generate the Swift bindings with the pinned UniFFI release, and package the static library
# as an XCFramework the Xcode project links.
#
# Run on macOS with Xcode command line tools. One-time setup:
#   rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
#
# Usage: scripts/build-ios-xcframework.sh [--debug]
# Outputs (all derived, git-ignored):
#   apps/lightcraft-ios/Frameworks/LightCraftCore.xcframework
#   apps/lightcraft-ios/LightCraftSync/Core/Generated/   (Swift, header, modulemap)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

APP="apps/lightcraft-ios"
GEN="$APP/LightCraftSync/Core/Generated"
OUT="$APP/Frameworks/LightCraftCore.xcframework"
LIB=liblightcraft_android.a

PROFILE=release
# bash 3.2 on macOS cannot expand an empty array under `set -u`, so this stays a string and is
# split on purpose (it is either "" or "--release").
CARGO_FLAGS="--release"
if [ "${1:-}" = "--debug" ]; then
    PROFILE=debug
    CARGO_FLAGS=""
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

if ! command -v xcodebuild >/dev/null; then
    echo "build-ios-xcframework: run this on macOS (xcodebuild not found)" >&2
    exit 1
fi

# Device and simulator slices (the simulator's arm64 and Intel are one fat archive).
for target in aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios; do
    echo "==> cargo build $target"
    cargo build $CARGO_FLAGS -p lightcraft-android --target "$target"
done

DEVICE_LIB="$CARGO_TARGET_DIR/aarch64-apple-ios/$PROFILE/$LIB"
SIM_ARM_LIB="$CARGO_TARGET_DIR/aarch64-apple-ios-sim/$PROFILE/$LIB"
SIM_X86_LIB="$CARGO_TARGET_DIR/x86_64-apple-ios/$PROFILE/$LIB"
for lib in "$DEVICE_LIB" "$SIM_ARM_LIB" "$SIM_X86_LIB"; do
    [ -f "$lib" ] || { echo "missing $lib (is the staticlib crate-type still set?)" >&2; exit 1; }
done

# The Swift bindings: library mode against the device archive, so the generated API is exactly the
# one compiled into the XCFramework.
mkdir -p "$GEN"
echo "==> uniffi-bindgen generate (swift)"
cargo run --quiet -p lightcraft-android-bindgen -- generate --library "$DEVICE_LIB" --language swift --out-dir "$GEN"
# Swift needs the C module map under the name clang looks for when it sits in a search path.
if [ -f "$GEN/lightcraft_androidFFI.modulemap" ]; then
    cp "$GEN/lightcraft_androidFFI.modulemap" "$GEN/module.modulemap"
fi

rm -rf "$OUT"
mkdir -p "$APP/Frameworks" "$CARGO_TARGET_DIR/ios-sim-fat"
# only the C header and the module map go into the XCFramework's Headers (not the Swift file)
HEADERS="$CARGO_TARGET_DIR/ios-headers"
rm -rf "$HEADERS"
mkdir -p "$HEADERS"
cp "$GEN/lightcraft_androidFFI.h" "$GEN/module.modulemap" "$HEADERS/"
echo "==> lipo the simulator slices"
lipo -create "$SIM_ARM_LIB" "$SIM_X86_LIB" -output "$CARGO_TARGET_DIR/ios-sim-fat/$LIB"
echo "==> xcodebuild -create-xcframework"
xcodebuild -create-xcframework \
    -library "$DEVICE_LIB" -headers "$HEADERS" \
    -library "$CARGO_TARGET_DIR/ios-sim-fat/$LIB" -headers "$HEADERS" \
    -output "$OUT"

echo
echo "Built $OUT"
echo "Next: cd $APP && xcodegen generate && open LightCraftSync.xcodeproj"
