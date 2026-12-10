# LightCraft Sync

**LightCraft Sync** is a fork of [LightCraft](https://github.com/storytold/lightcraft), a
non-destructive photo library and raw developer, that adds **live, multi-device sync**: one library
shared by a desktop, a phone and any number of read-only replicas, through a small hub you run
yourself.

Version: `0.22.0-sync.1` (pre-release). The repository is private while the first release is
prepared; nothing here is an ArtCraft product.

## What it does

- **One writer at a time, every device sees the change.** A device takes a short-lived lease on the
  library; its catalog changes are streamed to the hub and fanned out to every other connected
  device as they happen, instead of syncing whole files through a cloud folder.
- **The hub owns the shared state.** It stores the record log, the latest catalog snapshot, a
  content-addressed copy of every original and preview, and the list of paired devices. It runs on a
  home server, a NAS or a small VM and never talks to a third party.
- **Pairing without a PKI.** Add a device by scanning the hub's QR code or typing a 6-digit PIN,
  protected by SPAKE2. The client pins the hub's self-signed certificate; the two screens show the
  same verification code.
- **The phone is a real editor, not a viewer.** The Android app runs the same Rust engine as the
  desktop: import, crop, preset, mask, heal, merge to HDR or panorama, export, and edit on the hub
  when it holds the lease. It keeps small previews for the whole library and fetches an original
  when you open it.
- **Desktop, CLI and hub from one engine.** The desktop app, `lightcraft-cli` and the hub are built
  from the same workspace crates, at catalog v14, so a library opened by one is the same library for
  the others.

## Repository layout

```
apps/
  lightcraft/          desktop app (egui)
  lightcraft-cli/      headless CLI and control API
  lightcraft-sync/     the sync hub
  lightcraft-android/  Android app + its Rust/UniFFI library
  lightcraft-web/      browser build of the editor
crates/                the shared engine, catalog, pipeline, sync client and protocol
packaging/             desktop installers and packages
docs/                  engine, format and protocol documentation
scripts/               repository checks (see scripts/check-private.sh)
.github/workflows/     CI
```

An iOS app (SwiftUI over the same Rust core, via UniFFI) is planned for a later phase.

## Build

Requirements: a recent Rust toolchain (edition 2024, `rust-version` 1.95), a C toolchain and the
usual GUI libraries for the desktop app (on Debian/Ubuntu: `pkg-config libxkbcommon-dev
libwayland-dev libx11-dev libxcb1-dev libxcursor-dev libxrandr-dev libxi-dev libfontconfig1-dev
libfreetype-dev libgl1-mesa-dev libdbus-1-dev`, plus a Vulkan driver to run it).

```sh
# the workspace (the browser app needs the wasm32 target as well)
cargo build --workspace

# the pieces
cargo build --release -p lightcraft        # desktop
cargo build --release -p lightcraft-cli    # CLI
cargo build --release -p lightcraft-sync   # hub
```

The Android app is built by Gradle, which invokes cargo-ndk for the Rust library:

```sh
cd apps/lightcraft-android/android
./gradlew assembleDebug                    # app/build/outputs/apk/debug/app-debug.apk
```

`android/local.properties` must point at your SDK (`sdk.dir=...`) and the NDK version in
`app/build.gradle.kts` must be installed.

Tests:

```sh
cargo test --workspace
cargo test -p lightcraft-sync              # hub unit + integration tests
```

## Install

> These sections are stubs for the first release; the packaging work fills them in.

### Hub — native binary

```sh
cargo build --release -p lightcraft-sync
sudo install -m 0755 target/release/lightcraft-sync /usr/local/bin/
lightcraft-sync serve --data /var/lib/lightcraft-sync --listen 0.0.0.0:7991
```

A systemd unit is in `apps/lightcraft-sync/lightcraft-sync.service`; its README documents pairing,
the data directory and the admin commands.

### Hub — Docker

```sh
# TODO: image, compose file, volume, PUID/PGID and healthcheck (Phase 2)
```

### Hub — native packages

```sh
# TODO: .deb / .rpm / static musl binary, systemd unit and env file (Phase 2)
```

### Desktop

```sh
# TODO: Windows installer, macOS .dmg and Linux packages (Phase 2)
```

Development builds run from `cargo build --release -p lightcraft`.

### Android

```sh
# TODO: release APK download (Phase 2); debug builds as in "Build" above
```

## Credits

LightCraft Sync is built on the work of the **ArtCraft Team and the LightCraft contributors**
([storytold/lightcraft](https://github.com/storytold/lightcraft)) and on the **LightCraft Android
app** ([storytold/lightcraft-android](https://github.com/storytold/lightcraft-android)). The upstream
project is not affiliated with this fork, and this fork is not an ArtCraft product. The ArtCraft
name, wordmark and logos are their trademarks and are not part of this repository.

The engine also carries third-party material under its own licences; see `NOTICE` and
`assets/ATTRIBUTION.md`.

## Licence

MIT or Apache-2.0, at your option (`LICENSE-MIT`, `LICENSE-APACHE`). The sync additions are under
the same terms. See `NOTICE` for upstream and third-party attribution.
