# The iPhone app: what the preview does

> **Status: PREVIEW, unverified.** The code exists so the port can start from something real, not
> from an empty folder. It has never been compiled: no Mac was available (the Swift bindings were
> generated on Linux with `uniffi-bindgen`, which does not need Apple tools; the app itself does).
> Treat the first macOS build as the real start of the port.

The app lives in [`apps/lightcraft-ios`](../apps/lightcraft-ios). It is an XcodeGen project over the
same UniFFI crate as the Android app (`apps/lightcraft-android`), so the engine, the sync client, the
lease and the file store are not reimplemented — only the UI is.

## What the preview does, stage by stage

| Stage | What works in the code | Android counterpart it mirrors |
|---|---|---|
| (a) Library grid | `MobileSession.photos()` and `renderThumbnail(id:longEdge:384)` in a `LazyVGrid`; a photo whose original is not on the device comes from the hub's synced preview (the Rust side already falls back to it) | `AppViewModel.refreshPhotos`, `thumbnail`, `LibraryScreen` |
| (b) Open a photo | `openPhoto`, `syncPhotoLocal` → `syncFetchPhoto` + polling `syncPhotoFetch`, `renderQuickView`, `renderView(2048×2048)`; progress over the photo while the original downloads | `maybeFetchOriginal`, `ensureOriginal`, `requestView` |
| (c) Basic edit | Every `developControls()` slider grouped by panel, `beginAdjustment`/`endAdjustment` around a drag, `setControl`, `resetControl`; rating (`photo.rate`), flag (`photo.flag`), undo/redo with their labels; read-only banner naming the lease holder | `DevelopSlider`, `rateSelected`, `flagSelected`, `undo`/`redo`, `readOnlyMessage` |
| (d) Sync settings | PIN pairing with the 8-hex verification code, QR pairing via the camera, live status (connection, position, pending, holder), Request Edit, Unpair, device name, Wi-Fi only, cache cap, keep picked & starred, pinned size, mobile-data prompt | `SyncPage`, `syncPairPin`, `syncResume`, `syncRequestEdit`, `syncSetWifiOnly`, … |
| (e) Import | `PhotosPicker` → data written to an app staging folder → `import(paths:moveFiles:true)` → toast summary, grid refresh | `importUris`, `importFiles`, `importSummary` |

The sync calls are the Android ones, in the same order: `syncStart(name, "previews")` on open and
after pairing, `syncSetForeground`, `syncSetUnmetered` from `NWPathMonitor`, `syncNudge` when the
network returns, `syncStop` on background. `sync_request_edit` → `syncRequestEdit`.

## Where the preview differs from Android

- **Background sync.** Android keeps a foreground service and a live WebSocket while the app is away.
  iOS cannot: the process is suspended, there is no foreground-service equivalent, and the hub's file
  transfer is not HTTP, so `URLSession` background transfers do not apply. The app stops sync when it
  is backgrounded and registers one `BGAppRefreshTask` and one `BGProcessingTask`
  (`io.github.mrbean56.lightcraftsync.refresh` / `.process`) that, when iOS chooses to run them, open
  sync for up to ~25 s, wait for the hub's records to be applied and this device's pending records to
  be acknowledged, then stop. iOS decides if and when (never in Low Power Mode, typically minutes to
  hours later), so the practical guarantee is: **the library catches up when the person opens the
  app**, and imported photos upload then.
- **Sync in background toggle** is absent: it has no iOS meaning. The engine's stored `background`
  setting is left alone.
- **Battery-optimisation screen** (Android) has no counterpart; nothing needs it here.
- **The phone look** migration (`rendered_tone = "lightroom"`) is Rust-side, so it applies to photos
  imported on iOS too; the marker file is written in the library folder the same way.

## Not ported (deliberately, preview scope)

Crop/straighten, masks, Remove/heal/clone, curves and grading, presets and profile browsers, HDR and
panorama merge, export/share, slideshow, albums, views (Edited/Recently added/Deleted), filters,
sorting, search, the Device gallery tab, versions/info screens, camera capture, RAW import through
the Files picker (PhotosPicker hands over images only; HEIC and JPEG import), localisation, and the
About/GPU/storage screens. The Rust API for all of it is already in the generated bindings — those
screens are UI work, not engine work.

## What was added to Rust for iOS

`apps/lightcraft-android` changed in three small ways; Kotlin is untouched:

1. `MobileSession::sync_pair_qr(url, device_name)` — the hub's QR pairing (`lcsync://…` token, the
   certificate fingerprint in the URL pins the hub, no verification code). The QR flow existed in
   `lightcraft-sync-client`; only the UniFFI surface was missing.
2. `crate-type` gains `staticlib`, which the XCFramework links.
3. The workspace `Cargo.toml` excludes `apps/lightcraft-ios` (`apps/*` would otherwise treat the
   Xcode folder as a crate).

`init_logging()` is a no-op outside Android, so Rust logs are not visible on iOS in the preview
(launching from Xcode still shows stdout if a logger is added later).

## Checks run on this machine

- `cargo build -p lightcraft-android` (host, Linux) — the crate compiles with the QR method and the
  staticlib target type.
- `cargo test -p lightcraft-android` — unchanged Rust tests still pass.
- `cargo run -p lightcraft-android-bindgen -- generate --library target/debug/liblightcraft_android.so --language swift`
  — the committed Swift bindings are this output (UniFFI 0.32.2, the same release as the Kotlin ones).
- `scripts/check-private.sh` — clean.

Not run, and not runnable here: `cargo build --target aarch64-apple-ios` (Apple target not
installed), `xcodegen`, `xcodebuild`, any Swift compilation, and anything on a device or simulator.
