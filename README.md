# LightCraft Sync

**LightCraft Sync** is a fork of [LightCraft](https://github.com/storytold/lightcraft), a
non-destructive photo library and raw developer, that adds **live, multi-device sync**: one library
shared by a desktop, a phone and any number of read-only replicas, through a small hub you run
yourself.

Version: `0.22.0-sync.1` (pre-release). Nothing here is an ArtCraft product; see
[Credits](#credits) and [docs/release-notes/0.22.0-sync.1.md](docs/release-notes/0.22.0-sync.1.md).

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
  lightcraft-ios/      iPhone app (SwiftUI preview over the same library)
  lightcraft-web/      browser build of the editor
crates/                the shared engine, catalog, pipeline, sync client and protocol
packaging/             desktop installers and packages
docs/                  engine, format and protocol documentation
scripts/               repository checks (see scripts/check-private.sh)
.github/workflows/     CI
```

The iPhone app is a preview: it shares the Rust library through UniFFI with Android, but it has not
been run on a device yet (see [docs/ios-preview.md](docs/ios-preview.md)).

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

Every hub setting, port and file is in **[docs/configuration.md](docs/configuration.md)**; the
guides are [docs/install-hub.md](docs/install-hub.md) (Docker, packages, static binary),
[docs/tunnels.md](docs/tunnels.md) (Tailscale, Cloudflare Tunnel),
[docs/reverse-proxy.md](docs/reverse-proxy.md) (nginx, Caddy, Traefik) and
[docs/install-ios.md](docs/install-ios.md) (iPhone, sideloaded). Release artifacts are built by
[docs/releasing.md](docs/releasing.md).

### Hub — native binary

```sh
cargo build --release -p lightcraft-sync
sudo install -m 0755 target/release/lightcraft-sync /usr/local/bin/
sudo useradd --system --home /var/lib/lightcraft-sync --shell /usr/sbin/nologin lightcraft-sync
sudo install -d -o lightcraft-sync -g lightcraft-sync -m 0700 /var/lib/lightcraft-sync
sudo install -m 0644 apps/lightcraft-sync/lightcraft-sync.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now lightcraft-sync
```

The unit sets `LCS_DATA=/var/lib/lightcraft-sync` and listens on `0.0.0.0:7991`; override any
`LCS_*` setting in `/etc/lightcraft-sync/config` ([docs/configuration.md](docs/configuration.md)).
A static musl build is available too: `packaging/native/build-static.sh`. The full guide, including
pairing and backups, is [docs/install-hub.md](docs/install-hub.md).

### Hub — Docker

```sh
docker build -f packaging/docker/Dockerfile -t lightcraft-sync:0.22.0-sync.1 .
docker run -d --name lightcraft-sync --restart unless-stopped \
  -p 7991:7991 -p 127.0.0.1:7990:7990 \
  -e PUID="$(id -u)" -e PGID="$(id -g)" -v "$PWD/data:/data" \
  lightcraft-sync:0.22.0-sync.1
```

The image is multi-arch (amd64/arm64), runs the hub as a non-root user, stores everything in
`/data`, and has a `lightcraft-sync health` healthcheck. The admin UI is on
`127.0.0.1:7990`. A compose example and `.env.example` are in `packaging/docker/`; the homelab
templates (Unraid, TrueNAS, Portainer, a Proxmox LXC installer) are in `packaging/homelab/`.

### Hub — native packages

```sh
packaging/native/build-packages.sh          # .deb and .rpm in dist/release/
sudo apt install ./dist/release/lightcraft-sync_*.deb
```

The packages install `/usr/bin/lightcraft-sync`, the hardened systemd unit, a `lightcraft-sync`
system user, `/etc/lightcraft-sync/config` and the data directory
`/var/lib/lightcraft-sync`. See [docs/install-hub.md](docs/install-hub.md).

### Desktop

The release workflow builds a Windows MSI and portable ZIP, a macOS universal `.dmg` (unsigned), and
a Linux AppImage, `.deb`, `.rpm` and tarball; they are attached to the GitHub release. Development
builds run from `cargo build --release -p lightcraft`.

macOS builds are not notarised: open the `.dmg` and allow the app in System Settings ▸
Privacy & Security on first launch.

### Android

The release workflow builds a signed arm64 APK (`lightcraft-sync-<version>-android-arm64-v8a.apk`)
attached to the GitHub release; `adb install` it, or open it on the phone. Debug builds are in
"Build" above.

### iPhone

There is no App Store or TestFlight build. The iPhone app is a preview built and signed on a Mac,
then sideloaded with AltStore or Sideloadly: [docs/install-ios.md](docs/install-ios.md).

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
