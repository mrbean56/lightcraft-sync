# Release interfaces between pieces

Each parallel piece of the first release writes down here the smallest contract another piece or a
packager needs: an env var, a config key, a file path, a command. Append under your piece's heading;
do not rewrite another heading.

## iOS app (apps/lightcraft-ios)

**Status:** preview, uncompiled (see [ios-preview.md](ios-preview.md)).

### Files another piece may need

| Path | Who reads it | Contract |
|---|---|---|
| `scripts/build-ios-xcframework.sh` | release pipeline (macOS job) | Runs on macOS only. Builds Rust for `aarch64-apple-ios`, `aarch64-apple-ios-sim`, `x86_64-apple-ios`; regenerates `apps/lightcraft-ios/LightCraftSync/Core/Generated/`; writes `apps/lightcraft-ios/Frameworks/LightCraftCore.xcframework`. Honour `CARGO_TARGET_DIR`; `--debug` builds the debug profile. |
| `apps/lightcraft-ios/project.yml` | XcodeGen | `xcodegen generate` in `apps/lightcraft-ios` writes `LightCraftSync.xcodeproj` (git-ignored) and `LightCraftSync/Info.plist` (git-ignored). Needs `Frameworks/LightCraftCore.xcframework` to exist first. |
| `apps/lightcraft-ios/LightCraftSync/Core/Generated/lightcraft_android.swift` (+ `lightcraft_androidFFI.h`, `module.modulemap`) | the Xcode target | Committed output of `uniffi-bindgen` **0.32.2** (the version the Kotlin bindings are pinned to). Regenerate, never hand-edit. |

### Build inputs

- `CARGO_TARGET_DIR` — optional, defaults to `<repo>/target` (same as the rest of the workspace).
- Rust targets `aarch64-apple-ios`, `aarch64-apple-ios-sim`, `x86_64-apple-ios` must be installed
  (`rustup target add …`).
- `xcodegen` (Homebrew) and Xcode 15+ / iOS 17 SDK.
- For an unsigned sideload build:
  `xcodebuild … -sdk iphoneos CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO`, then zip
  `LightCraftSync.app` into `Payload/` as `LightCraftSync.ipa` (see [install-ios.md](install-ios.md)).

### Values fixed in the app

| Value | Where | Note |
|---|---|---|
| Bundle id `io.github.mrbean56.lightcraftsync` | `project.yml` | change + regenerate if it collides |
| Background task ids `io.github.mrbean56.lightcraftsync.refresh` / `.process` | `BackgroundSync.swift`, `project.yml` (Info.plist) | both must stay identical or iOS drops registration |
| Library folder | Application Support/`LightCraft Library` | created on first launch; the app's whole state is there |
| Pairing URL | `lcsync://HOST:PORT/pair?t=…&fp=…` from `lightcraft-sync pair qr` | unchanged protocol; the app passes the whole URL to the Rust client |

### Rust surface added for iOS (shared with Android)

- `MobileSession::sync_pair_qr(url: String, device_name: String)` in
  `apps/lightcraft-android/src/{lib,sync}.rs` — QR pairing (the client already had `pair_qr_as`;
  UniFFI did not expose it). Kotlin is unchanged and can call it later.
- `apps/lightcraft-android/Cargo.toml` `crate-type = ["cdylib", "staticlib", "lib"]` — the
  `staticlib` is what the XCFramework links; Android still uses the `cdylib`.
- Workspace `Cargo.toml`: `exclude = ["apps/lightcraft-ios"]` so cargo does not look for a crate
  manifest in the Xcode folder.

### Dependencies on other pieces

- **Release pipeline (piece 6):** optional macOS job: `scripts/build-ios-xcframework.sh` →
  `xcodegen generate` → unsigned `xcodebuild` → attach `LightCraftSync-<version>.ipa` (or
  `.app.zip`) to the draft release, marked unverified/preview. If the job is not added for
  `0.22.0-sync.1`, the docs still stand and the app is built by hand on a Mac.
- **Public-certificate trust mode (piece 2):** the iOS client uses the same pinned-certificate
  transport as Android; a TLS-terminating reverse proxy or tunnel will fail the pin unless that
  piece gives clients a way to trust the proxy's certificate. Direct TCP/TLS passthrough to the hub
  works as is.
- **Hub web UI / admin auth (piece 1):** if the web UI shows a pairing QR, it must encode the same
  `lcsync://HOST:PORT/pair?t=…&fp=…` URL `lightcraft-sync pair qr` produces.
- **Reverse proxy / homelab templates (piece 5):** the iPhone reaches the hub on port 7991 directly;
  a proxy example must keep TLS end-to-end (stream, not `http` termination) or the iOS pin refuses it.
- **Docker / packaging (piece 4):** nothing.
