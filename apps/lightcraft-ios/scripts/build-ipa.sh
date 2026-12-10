#!/usr/bin/env bash
# Build an unsigned .ipa of the iOS preview app, for sideloading (docs/install-ios.md).
#
#   apps/lightcraft-ios/scripts/build-ipa.sh [OUT_DIR]     # default dist/release
#
# macOS only: it needs Xcode's command line tools and XcodeGen. The app is a preview — it has
# never been compiled on a device in this repository's history (docs/ios-preview.md) — so this
# script exists to make that first build reproducible, not to promise a working app.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$here/../../.." && pwd)
cd "$root"

out=${1:-dist/release}
mkdir -p "$out"
out=$(cd "$out" && pwd)

version=${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)}

command -v xcodebuild >/dev/null || { echo "build-ipa: run this on macOS (xcodebuild not found)" >&2; exit 1; }
if ! command -v xcodegen >/dev/null; then
    if command -v brew >/dev/null; then
        brew install xcodegen
    else
        echo "build-ipa: xcodegen is missing; install it (brew install xcodegen)" >&2
        exit 1
    fi
fi

rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
scripts/build-ios-xcframework.sh

app=apps/lightcraft-ios
(cd "$app" && xcodegen generate)
(cd "$app" && xcodebuild -project LightCraftSync.xcodeproj -scheme LightCraftSync \
    -configuration Release -sdk iphoneos -derivedDataPath build \
    CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO)

built="$app/build/Build/Products/Release-iphoneos/LightCraftSync.app"
[ -d "$built" ] || { echo "build-ipa: $built is missing" >&2; exit 1; }

# An .ipa is a zip whose Payload/ holds the .app; the sideload tool signs it on the Mac.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/Payload"
cp -R "$built" "$work/Payload/"
(cd "$work" && zip -qry "$out/LightCraftSync-${version}.ipa" Payload)
echo "$out/LightCraftSync-${version}.ipa"
