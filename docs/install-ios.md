# Install LightCraft Sync on an iPhone (preview, unsigned)

There is no App Store build and no TestFlight build for `0.22.0-sync.1`. The iPhone app is a
**preview**: it has never been compiled (see [ios-preview.md](ios-preview.md)), so the first step is
always building it on a Mac.

This page assumes a Mac with Xcode 15 or newer, and an iPhone running iOS 17 or newer.

## 1. Build the app (on the Mac)

```sh
# in the repository root
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
brew install xcodegen

scripts/build-ios-xcframework.sh          # Rust core, Swift bindings, Frameworks/LightCraftCore.xcframework
cd apps/lightcraft-ios
xcodegen generate
```

Two ways from here:

**Run from Xcode (quickest).** Open `LightCraftSync.xcodeproj`, select the `LightCraftSync` target →
Signing & Capabilities → choose your personal team (a free Apple ID works), pick your iPhone, Run.
A free team's build expires after 7 days; rebuild to renew it.

**Build unsigned, then sideload.** For AltStore or Sideloadly, which sign on the computer:

```sh
cd apps/lightcraft-ios
xcodebuild -project LightCraftSync.xcodeproj -scheme LightCraftSync \
  -configuration Release -sdk iphoneos -derivedDataPath build \
  CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO

# wrap the .app into an .ipa (a zip with a Payload/ folder)
mkdir -p ipa/Payload
cp -R build/Build/Products/Release-iphoneos/LightCraftSync.app ipa/Payload/
cd ipa && zip -qry LightCraftSync.ipa Payload
```

The bundle id is `io.github.mrbean56.lightcraftsync`. It is fixed in `project.yml`; change it there
(and regenerate) if it collides with another app signed by the same Apple ID.

## 2. Sideload

Either tool signs the `.ipa` with an Apple ID on the Mac (a free account is enough; it expires after
7 days, paid developer accounts last a year):

- **[Sideloadly](https://sideloadly.io/)**: drag `LightCraftSync.ipa` in, enter the Apple ID, Start.
  It installs straight to the connected iPhone and can keep re-signing.
- **[AltStore](https://altstore.io/)**: install AltServer on the Mac, install AltStore on the iPhone,
  then use AltStore's “My Apps → +” with the `.ipa`. With AltServer running on the same network,
  AltStore renews the 7-day signature automatically.

Both require trusting the developer certificate on the iPhone (Settings → General → VPN & Device
Management) the first time, and enabling Developer Mode (Settings → Privacy & Security → Developer
Mode) on iOS 16 and newer.

## 3. First run

1. The app opens a library in its own storage, with a few demo photos on a first launch. That
   library is local; nothing syncs until it is paired.
2. Tap the antenna button (top right) → Sync.
3. On the hub, print a pairing code (the hub must be reachable from the iPhone's network):

   ```sh
   # on the hub
   lightcraft-sync pair qr --data /var/lib/lightcraft-sync --host 203.0.113.10
   ```

   It prints a terminal QR code and a `lcsync://203.0.113.10:7991/pair?t=…&fp=…` URL. Scan it with
   “Scan QR code”. Alternatively, `lightcraft-sync pair pin --data /var/lib/lightcraft-sync` prints
   a 6-digit PIN: type it with the hub's host and port, then compare the 8-hex verification code the
   app shows with the one the hub printed.

   Use the hub's LAN address (or its Tailscale name, if the iPhone is on the tailnet); `7991` is the
   default port. The hub's certificate is self-signed and the app pins it — there is no certificate
   authority to install.
4. iOS asks for **local network** access the first time; without it the app cannot reach the hub.
   The camera permission is only for the QR scanner.

## 4. Use

- The grid shows small previews synced from a device that has the originals. Opening a photo
  downloads just that original; it is kept up to the cache size on the Sync page.
- Editing is allowed only while this device holds the edit lease. If another device is editing, the
  photo is read-only; tap **Request Edit** on the Sync page.
- **Wi-Fi only** (on by default) makes uploads and downloads wait for a non-metered network;
  picking or starring photos can queue their originals for a download the app asks about on mobile
  data.
- Import with the **+** button (Photos). Imported photos upload at the next connection.
- Backgrounding the app stops sync (iOS suspends it anyway). The library catches up the next time
  the app is opened; a best-effort background task may also run (see
  [ios-preview.md](ios-preview.md#where-the-preview-differs-from-android)).

## Troubleshooting

| Symptom | What to check |
|---|---|
| “Unable to connect” when pairing | Hub reachable from the iPhone (`http://203.0.113.10:7991` should fail differently — TCP accepted, TLS untrusted); local network permission granted; no port forwarding needed on the LAN |
| Pairing says the certificate is wrong | The QR/PIN came from a different hub, or the hub's certificate was regenerated (`hub-cert.pem` deleted); pair again with the new code |
| Grid empty after pairing | The hub needs a device with the originals to upload previews; wait for its next scan (every 10 s while it holds the lease) |
| Editing says read-only | Another device holds the lease: Request Edit, and answer the prompt on the holder if it is active |
| Builds expire | Free Apple ID signatures last 7 days; rebuild or let AltStore renew |

## What is missing from this install flow

- No `.ipa`, TestFlight or App Store artifact is produced by this repository's release pipeline yet.
- No app icon or launch artwork (Xcode uses the placeholder).
- No notarisation or provisioning profiles are stored; every person signs with their own Apple ID.
