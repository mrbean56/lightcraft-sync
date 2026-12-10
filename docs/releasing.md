# Releasing LightCraft Sync

The release pipeline is [`.github/workflows/release.yml`](../.github/workflows/release.yml). It runs
on every tag matching `v*`, builds the desktop apps, the sync hub, the Android APK and (when it
exists) the iOS app, and leaves a **draft** GitHub Release named `LightCraft Sync v<version>` with
all artifacts plus `SHA256SUMS`.

A `workflow_dispatch` run is a dry run: it builds everything but never creates a release (only a tag
push does), so the pipeline can be checked without publishing.

## Before tagging

The version exists in three places and the `prepare` job refuses to build when they disagree:

| Where | What |
| --- | --- |
| `Cargo.toml` | `[workspace.package] version` — every crate's version, and the artifact names |
| `apps/lightcraft-android/android/gradle.properties` | `lightcraft.version` **and** `lightcraft.versionCode` (the build checks that the code matches the version; see `app/build.gradle.kts`) |
| the tag | `v<version>`, for example `v0.22.0-sync.1` |

Also write the release notes at `docs/release-notes/<version>.md`. The workflow uses that file as the
release body; without it the draft gets a one-line body with a warning in the job log.

Versions with a hyphen (`0.22.0-sync.1`, `1.0.0-rc.1`) are marked as GitHub pre-releases, which also
keeps the Docker image from moving `latest` (`0.22.0` alone publishes both tags).

## Tagging

```sh
git switch main
git pull
# bump the version in Cargo.toml, gradle.properties (version and versionCode), and add the notes
cargo build --locked -p lightcraft-sync   # refreshes Cargo.lock if the bump changed it
git add Cargo.toml Cargo.lock apps/lightcraft-android/android/gradle.properties docs/release-notes
git commit -m "Release 0.22.0-sync.1"
git tag -a v0.22.0-sync.1 -m "LightCraft Sync 0.22.0-sync.1"
git push origin main
git push origin v0.22.0-sync.1
```

Pushing the tag starts the workflow. Watch it under Actions; when it is green, review the draft
release (assets, checksums, notes) and publish it.

Re-running the workflow on the same tag (Actions ▸ Release ▸ Re-run all jobs) replaces the assets of
the existing draft. Once the release is published, GitHub refuses the upload and the release job
fails on purpose — bump the version instead of overwriting a published release.

## Builds and artifacts

| Job | Runner | Artifacts |
| --- | --- | --- |
| `desktop-linux` | ubuntu-22.04 | `lightcraft-<version>-linux-x86_64.{AppImage,AppImage.zsync,deb,rpm}` and `.tar.gz` |
| `desktop-windows` | windows-latest | `lightcraft-<version>-windows-x64.msi` and `-portable.zip` |
| `desktop-macos` | macos-latest | `lightcraft-<version>-macos-universal.dmg` and `lightcraft-cli-<version>-macos-universal.zip` |
| `hub-binaries` | ubuntu-latest | `lightcraft-sync-<version>-linux-{amd64,arm64}-musl` and their `.tar.gz` (static, no libc) |
| `hub-packages` | ubuntu-latest | `.deb` and `.rpm` for both architectures (from `packaging/native/build-packages.sh`) |
| `hub-docker` | ubuntu-latest | `ghcr.io/<owner>/lightcraft-sync:<version>` and, for a stable version, `:latest` (linux/amd64 + linux/arm64) |
| `android` | ubuntu-latest | `lightcraft-sync-<version>-android-arm64-v8a.apk` |
| `ios` | macos-latest | `*.ipa` from `apps/lightcraft-ios/scripts/build-ipa.sh` (preview, unsigned) |

The desktop, hub and Android jobs use the repository's own packaging scripts
(`packaging/linux/package.sh`, `packaging/windows/package.ps1`, `packaging/macos/package.sh`); they
fetch the pinned [craft-fonts](https://github.com/storytold/craft-fonts) checkout themselves
(`CRAFT_FONTS_REQUIRED=1`, so a bad pin fails the build instead of shipping tofu).

The hub's `.deb`/`.rpm` are made by `packaging/native/build-packages.sh` from the static musl
binaries (`BINARY=`), and the image is `packaging/docker/Dockerfile`. Every hub setting, port and
file layout is in [configuration.md](configuration.md).

## Required secrets

Set these in the repository's **release** environment (Settings ▸ Environments ▸ release) or as
repository secrets. The Windows, macOS and Android jobs declare `environment: release`, so a
protection rule on that environment must allow tag refs (`v*`) — and if it requires reviewers, a dry
run waits for that approval too.

| Secret | Needed for | Without it |
| --- | --- | --- |
| `ANDROID_KEYSTORE_BASE64` | signing the Android APK | unsigned release APK, with a warning |
| `ANDROID_KEYSTORE_PASSWORD` | " | " |
| `ANDROID_KEY_ALIAS` | " | " |
| `ANDROID_KEY_PASSWORD` | " | " |
| `MACOS_SIGN_IDENTITY` | signing and notarizing the macOS app | ad-hoc signed DMG, not notarized |
| `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `KEYCHAIN_PASSWORD` | importing the macOS certificate | as above |
| `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` | macOS notarization | signed but not notarized |
| `WINDOWS_CERTIFICATE`, `WINDOWS_CERTIFICATE_PASSWORD` | signing the MSI and portable ZIP | unsigned installer, with a warning |

`GITHUB_TOKEN` is the only token the workflow uses: `contents: write` for the draft release,
`packages: write` for GHCR. No PAT is needed.

### Creating the Android keystore (locally, once)

The release key is a PKCS12 keystore, alias `lightcraftsync`, RSA 4096, valid 10 000 days (to
2054-04-27). Its certificate SHA-256 fingerprint — what `apksigner verify --print-certs` must print
for a released APK — is:

```
14:28:BB:89:6E:95:D1:14:49:FD:33:88:C3:4B:F0:08:F6:5A:BF:09:49:36:D9:6B:75:DE:39:A4:FE:29:78:DF
```

The keystore, its password and that fingerprint are kept in the Vaultwarden item **“LightCraft Sync —
Android release keystore”** (attachments `android-release.p12` and `credentials.txt`). Create a
replacement the same way; **never commit the keystore, its passwords, or the base64 anywhere in the
repository.**

```sh
umask 077
openssl rand -base64 48 | tr -d '\n' > password
keytool -genkeypair -v \
  -keystore android-release.p12 \
  -storetype PKCS12 \
  -alias lightcraftsync \
  -keyalg RSA -keysize 4096 -validity 10000 \
  -dname "CN=LightCraft Sync, O=LightCraft Sync" \
  -storepass:file password -keypass:file password

# the base64 the secret expects
base64 -w0 android-release.p12 > android-release.p12.b64
```

Then set, in the release environment (PKCS12 keeps one password for the store and the key):

- `ANDROID_KEYSTORE_BASE64` — the single-line base64 above (`gh secret set … < android-release.p12.b64`);
- `ANDROID_KEYSTORE_PASSWORD` — the password file;
- `ANDROID_KEY_ALIAS` — `lightcraftsync`;
- `ANDROID_KEY_PASSWORD` — the same password file.

Back the `.p12` up somewhere safe and offline: an APK signed by a new key cannot update an app
installed from a release signed by the old one. `keytool -list -v -keystore …` prints the SHA-256
fingerprint to compare against the APK (`apksigner verify --print-certs app-release.apk`).

The Gradle build reads `LIGHTCRAFT_KEYSTORE`, `LIGHTCRAFT_KEYSTORE_PASSWORD`, `LIGHTCRAFT_KEY_ALIAS`
and `LIGHTCRAFT_KEY_PASSWORD`; the workflow decodes `ANDROID_KEYSTORE_BASE64` into
`$RUNNER_TEMP/release.keystore` and sets `LIGHTCRAFT_KEYSTORE` to it, and deletes the file in an
`always()` step. Without the base64 the workflow passes `-Plightcraft.unsigned=true`, which produces
an unsigned release build — never a debug-key-signed one.

### Unsigned desktop builds

The desktop artifacts are unsigned by default. On macOS the DMG is ad-hoc signed: the first launch
needs **right-click (or Control-click) ▸ Open ▸ Open**, or System Settings ▸ Privacy & Security ▸
Open Anyway; after that the app opens normally. On Windows an unsigned MSI triggers SmartScreen's
"More info ▸ Run anyway". The docs shipped with the release must say so, because Gatekeeper and
SmartScreen will.

## Local equivalents

Everything the workflow calls can be run by hand:

```sh
packaging/linux/package.sh                      # AppImage, .deb, .rpm, tar
packaging/macos/package.sh --arch universal     # needs both apple-darwin targets
pwsh packaging/windows/package.ps1 -Arch x64    # needs WiX 5.0.2
cargo build --release --locked -p lightcraft-sync
```

The macOS and Windows scripts pick up the same environment variables (`MACOS_SIGN_IDENTITY`,
`APPLE_*`, `WINDOWS_CERTIFICATE*`) when they are set, and warn when they are not.

## Checks

- `actionlint` validates every workflow; `packaging-lint.yml` runs it (with shellcheck and the
  packaging scripts' Python tests) on any change under `.github/workflows/`, `packaging/` or
  `scripts/`.
- `scripts/check-private.sh` must pass; the `Private content check` workflow runs it on every PR, and
  the release's `prepare` job runs it again before any tag builds.
- A dry run (`workflow_dispatch`) is the cheapest full check of the pipeline. GitHub Actions must be
  enabled and billing healthy on the account for any of this to run, so the first tag after a long
  pause should be treated as the real rehearsal.
