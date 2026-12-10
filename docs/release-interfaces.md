# Release interfaces

Pieces of the first release that meet at a seam (an environment variable, a config key, a file path
or a script) record it here. Append to this file; keep each piece's contract in its own section.

## GitHub Actions release pipeline (ci-release)

`release.yml` runs on tags `v*` (and as a dry run on `workflow_dispatch`). It resolves the version
from the tag and checks it against `Cargo.toml` and `apps/lightcraft-android/android/gradle.properties`
before building anything.

What this piece provides to the others:

- **Tag format**: `v<version>`, where `<version>` is the workspace version (`0.22.0-sync.1`). A
  version containing `-` is published as a GitHub pre-release.
- **Release body**: `docs/release-notes/<version>.md`. Missing file = one-line body plus a warning.
- **Secrets** (release environment): `ANDROID_KEYSTORE_BASE64`, `ANDROID_KEYSTORE_PASSWORD`,
  `ANDROID_KEY_ALIAS`, `ANDROID_KEY_PASSWORD`; optional `MACOS_SIGN_IDENTITY`,
  `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `KEYCHAIN_PASSWORD`, `APPLE_ID`,
  `APPLE_PASSWORD`, `APPLE_TEAM_ID`, `WINDOWS_CERTIFICATE`, `WINDOWS_CERTIFICATE_PASSWORD`. Only
  `GITHUB_TOKEN` is used for GitHub and GHCR (`contents: write`, `packages: write`).
- **Artifacts**: every job uploads with `actions/upload-artifact@v4`; the release job downloads them
  all with `merge-multiple: true` into one flat `artifacts/` directory, writes `SHA256SUMS` over its
  contents, and attaches everything to the draft release. A new artifact therefore needs no change in
  the release job — but its file names must not collide with another job's.

What this piece expects from the others:

- **Native packaging (hub)**: an executable `packaging/hub/package.sh` (bash shebang) called as
  `packaging/hub/package.sh <dist-dir>` with `VERSION` set. The static binaries
  `lightcraft-sync-<version>-linux-x86_64-musl` and `lightcraft-sync-<version>-linux-aarch64-musl`
  are already in `<dist-dir>`; the script writes the `.deb` and `.rpm` (any file names) into the same
  directory and exits 0. The job is skipped with a notice while the script is missing.
- **Docker (hub)**: `packaging/hub/Dockerfile`, built with context `.` and build-arg `VERSION`, for
  `linux/amd64` and `linux/arm64` (the Dockerfile builds the hub itself per `TARGETARCH`; QEMU is set
  up for it), pushed to `ghcr.io/<repository owner>/lightcraft-sync` with tags `<version>` and, for a
  stable version, `latest`. The job is skipped with a notice while the file is missing. Keep the
  image's data volume and port consistent with what the docs promise (`/data`, 7991).
- **iOS**: an executable `apps/lightcraft-ios/scripts/build-ipa.sh <out-dir>` that builds the app
  unsigned (`CODE_SIGNING_ALLOWED=NO`) and writes one or more `.ipa` files into `<out-dir>`. The job
  is skipped with a notice while the script is missing. Add the Rust targets it needs to that job.
- **Hub trust mode / proxy pieces**: nothing in the pipeline depends on it. If a piece ships an extra
  doc or example config, add it under `docs/`; release assets are only build outputs.
