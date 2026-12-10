# Release interfaces

Names that more than one piece of the 0.22.0-sync.1 release has to agree on. Each piece appends its
own section; the assembler reconciles them into `docs/configuration.md`.

## Hub web UI + admin auth

The admin UI is a second listener on the hub process, separate from the sync WebSocket listener. It
is plain HTTP and never speaks the sync protocol.

- **Config key** (library): `lightcraft_sync::Config::admin: Option<AdminConfig>` with `listen`,
  `secure_cookies`, `session_ttl`, `gc_grace`, `initial_password`. `None` disables the UI.
- **Default**: `127.0.0.1:7990` in the `lightcraft-sync serve` command; the library default is an
  ephemeral loopback port so tests and embedders do not fight over 7990.
- **Environment**: `LCS_ADMIN_LISTEN` (an address or `off`), `LCS_ADMIN_SECURE_COOKIES`
  (`1`/`true`/`yes`/`on`), `LCS_ADMIN_PASSWORD` (read only on first run, while `admin.json` does not
  exist).
- **CLI**: `--admin-listen ADDR|off`, `--admin-secure-cookies`. The setup token is printed on stdout
  and in the log at first start.
- **Files**: `admin.json` (0600) in the hub data directory holds the administrator password hash and
  the optional TOTP secret. Sessions, the pending setup token and the TOTP enrollment secret are in
  memory only.
- **Reverse proxy / tunnel**: forward the original `Host` header — the pairing page builds the
  `lcsync://` URI (sync port, certificate fingerprint) from it — and start the hub with
  `--admin-secure-cookies` when the browser reaches it over HTTPS. The UI sets no HSTS of its own;
  it is plain HTTP unless a proxy fronts it, so 7990 must not be published directly.
- **Packaging**: the `serve` command binds 7990 by default; a unit that must not expose it can pass
  `--admin-listen off`, and one that publishes it behind a proxy should use `--admin-secure-cookies`.
- **No new wire messages**: the UI calls `HubState::admin_simple` (`status`, `devices`, `revoke`,
  `rename`, `lease-release`, `pair-qr`) and `HubState::start_pin`, exactly like the admin unix
  socket. Revoking cuts a device off at the protocol level through the existing revoke path.

## Public-certificate trust mode (reverse proxy / tunnel)

Piece: trust mode for reverse proxies and tunnels (branch `phase2/public-cert`).

### Hub flags and config keys

`lightcraft-sync serve` accepts, next to `--data`, `--listen` and `--name`:

| Flag | Values | Default | Meaning |
|---|---|---|---|
| `--tls` | `self-signed`, `none` (also accepted: `none-behind-proxy`) | `self-signed` | `none` serves plain WebSocket (no TLS) for a proxy that terminates TLS in front. The hub still creates `hub-cert.pem`/`hub-key.pem`: they are its identity for pairing. |
| `--ws-path` | a path starting with `/` | `/sync` | The one WebSocket path the hub accepts. Any other path is refused with HTTP 404 at the upgrade. |
| `--pair-trust` | `pinned`, `webpki` | `pinned` | What `pair qr` links tell devices to check: the hub's own certificate (pinned) or the hostname's public certificate (webpki). |

The same three are fields on `lightcraft_sync::Config` (`tls: TlsMode`, `ws_path: String`,
`pair_trust: TrustMode`), for packaging that starts the hub in-process or writes a config file.
`TlsMode` is `lightcraft_sync::TlsMode`; `TrustMode` is `lightcraft_sync_proto::TrustMode`
(re-exported by `lightcraft_sync_client`). `lightcraft-sync status` reports them as `tls`,
`ws_path` and `pair_trust`.

A Docker/packaging piece that wants a proxy template only needs: listen on a private/loopback
address with `--tls none`, forward `wss://<public host><path>` to `ws://<container>:7991<path>`,
and create pairing links with `--pair-trust webpki --ws-path <path>`.

### Pairing links

Canonical form, carried in the QR code and pasted into the desktop or phone app:

```
lcsync://HOST[:PORT]/pair?t=TOKEN[&fp=FINGERPRINT][&trust=webpki][&p=PATH]
```

- Pinned mode: `fp` is required (64 lowercase hex), `trust` is omitted, `PATH` is omitted when it is
  `/sync`. Exactly the old `lcsync://host:port/pair?t=…&fp=…` shape, so old links and apps still work.
- WebPKI mode: `trust=webpki`, no `fp`; `p=` carries the WebSocket path when it is not `/sync`.
- A missing port is 443 for `trust=webpki` and 7991 for a pinned link (the hub always writes one).
- Parser: `lightcraft_sync_proto::PairLink::parse` / `.to_url()`.

`lightcraft-sync pair qr --host HUB [--port PUBLIC_PORT]`: `--port` is new; it defaults to the hub's
listen port and should be 443 (or the tunnel's port) behind a proxy.

### Client API (for the desktop and phone pieces)

- `lightcraft_sync_client::PairedCredentials` gains `path: String` (empty means `/sync`) and
  `trust: TrustMode`. Both are `#[serde(default)]`: `credentials.json` files written before this
  change read as `path: ""`, `trust: pinned`, and keep working.
- `pair_qr(url)` / `pair_qr_as(url, …)` take the new link and honour its mode and path.
- `pair_pin(host, port, pin, expected_fp)` and `pair_pin_as` are unchanged (pinned behaviour).
  `pair_pin_trust(host, port, path, pin, trust, expected_fp, name, kind)` is the WebPKI/path form.
- Android FFI: `MobileSession::sync_pair_pin_trust(host, port, path, pin, trust, expected_fp)` and
  `sync_pair_link(link, name)` next to the existing `sync_pair_pin`.
- `HubMsg::PairPin` gains `id: Option<String>` (the hub certificate hash, lowercase hex). A WebPKI
  client checks the SPAKE2 MAC and the verification code against it, since the certificate it sees
  belongs to the proxy. Old clients ignore the field.

### Files and paths

- Hub data directory: unchanged names. `hub-cert.pem` / `hub-key.pem` are still created in
  `--tls none` mode (identity for pairing), so a hub can switch modes without re-pairing devices.
- Device credentials: `<library>/.sync/credentials.json`, same file, two new optional keys
  (`path`, `trust`).
- Security model and threat model: `docs/security-model.md`.

### What other pieces must not assume

- The hub does not serve any other WebSocket path; the proxy must forward the configured one
  verbatim (path and query are not rewritten by the hub).
- `--tls none` must be paired with a private/loopback `--listen`; the hub only warns, it does not
  enforce. Packaging/templates should render `--listen 127.0.0.1:7991` for proxy setups.
- WebPKI mode needs a publicly trusted certificate for the hostname (Cloudflare Tunnel, Tailscale
  Serve/Funnel, or a Let's Encrypt certificate on the operator's proxy). A private CA is not
  trusted: use pinned mode on the LAN, or a public certificate.

## Tailscale and Cloudflare tunnels (piece 3)

### Files this piece adds (proposals for piece 4's Docker packaging)

| Path | What it is |
|------|------------|
| `packaging/docker/compose.tailscale.yml` | overlay: Tailscale sidecar + hub in its network namespace; profile `tailscale` |
| `packaging/docker/compose.cloudflared.yml` | overlay: `cloudflare/cloudflared` sidecar; profile `cloudflared` |
| `packaging/docker/tailscale/serve.json` | `TS_SERVE_CONFIG`: HTTPS 443 → hub 7991, HTTPS 8443 → admin 7992, Funnel off |
| `packaging/docker/cloudflared/config.example.yml` | ingress for a locally-managed tunnel (token mode is the default) |
| `packaging/docker/tunnels.env.example` | the variables both overlays read |
| `packaging/tunnels/systemd/` | drop-ins for the hub units, and a unit that applies Tailscale Serve |

Assumed base (piece 4 owns `packaging/docker/compose.yml`):

- the hub service is named **`hub`** (the overlays address it);
- it publishes 7991 and does not use `network_mode: host` or an explicit `container_name`;
- it is on the default compose network (if the base file uses a named one, the cloudflared overlay
  must name the same network: `networks: [<name>]`);
- the image is `ghcr.io/mrbean56/lightcraft-sync:<version>`, data volume at `/data`;
- the entrypoint maps `LCS_DATA_DIR` / `LCS_LISTEN` / `LCS_NAME` (piece 5's table) to `serve` flags.

`compose.tailscale.yml` sets `network_mode: "service:tailscale"` and `ports: !reset []`, so it needs
Docker Compose **2.24** or newer. The hub shares the sidecar's namespace: it is reachable on the
tailnet at `:7991` (pinning preserved) and Serve publishes 443/8443.

### Hub settings this piece implements

| Name | `serve` flag | Meaning |
|------|--------------|---------|
| `LCS_PUBLIC_URL` | `--public-url URL` | host/port a pairing QR advertises; `https://h[:p][/path]`, `http://…`, or `h[:p]`; default port 443/80 |
| `LCS_MAX_MESSAGE` | `--max-message SIZE` | largest accepted WebSocket message; bytes or `Ki/Mi/Gi`/`K/M/G` suffix; default 256MiB |

Both are read by the binary itself, so the compose overlays (and the systemd drop-ins) work without
the image entrypoint translating anything; a flag wins over the environment variable.

Admin protocol additions (the Unix socket; client `lightcraft-sync` only):

- `{"cmd":"status"}` gains `"public_url"` (`"host:port"` or `null`) and `"max_message"` (bytes).
- `{"cmd":"pair-qr"}` accepts an optional `"port"`; an empty `"host"` now means "the hub's public
  URL, else loopback". `pair qr --host/--port` still overrides both.

Pairing URL shape is unchanged (`lcsync://host:port/pair?t=…&fp=…`); the public host and port are
what change.

### Dependency on the public-certificate trust mode (piece 2)

Tailscale Serve/Funnel and Cloudflare terminate TLS at the edge, so the client never sees the hub's
self-signed certificate and cannot pin it. Those two paths require `LCS_TLS_MODE=public` (piece 2's
name) on both hub and client, and the pairing QR must advertise the edge name (above). The hub keeps
speaking TLS on 7991; edges proxy to it with `https+insecure://127.0.0.1:7991` (Tailscale) or
`https://hub:7991` + `noTLSVerify` (Cloudflare). Tailnet access at `:7991` and TCP passthrough keep
pinning and need nothing from piece 2. If piece 2 instead adds a plain-HTTP listen mode for proxies,
only the two origin strings above change.

### Admin UI (piece 1) assumption

The admin web UI is plain HTTP on `LCS_ADMIN_LISTEN` (`0.0.0.0:7992` in the container) at the root
path `/`. The tunnels map it on a separate port (Tailscale 8443) or a separate hostname
(`admin.example.com` in Cloudflare), never on the Sync public name, and it is expected to sit behind
tailnet ACLs / Cloudflare Access.

Cloudflare note: use `LCS_MAX_MESSAGE=95MiB` behind the free plan (100 MB request-body cap). File
data is already 1 MiB chunks; the only large single message is a catalog snapshot (~17 MB for a
50 GB library).

## Docker and native packaging (piece 4: Docker + native packaging)

Implemented by `packaging/docker/`, `packaging/native/` and the hub binary itself.

- **Image name** `ghcr.io/mrbean56/lightcraft-sync:<version>`, built from
  `packaging/docker/Dockerfile` with the repository root as context. Multi-arch: build the builder
  stage for the target platform (buildx + QEMU), or pass `--build-arg CARGO_TARGET`.
- **Ports** `7991` = sync protocol (TLS + WebSocket, always the hub's own listener), `7990` = admin
  web UI. The image `EXPOSE`s both; compose publishes 7991 on all interfaces and 7990 on host
  loopback.
- **Data volume** `/data` (env `LCS_DATA`). The `.deb`/`.rpm` use `/var/lib/lightcraft-sync`
  (`StateDirectory=lightcraft-sync`). Both hold the same layout: certificates, `devices.json`,
  `records.log`, `snapshot.meta`, `catalog.snap`, `index.json`, `files/`, `admin.sock`.
- **Hub environment** (implemented, flag overrides env):
  - `LCS_DATA` — data directory (required when no `--data`).
  - `LCS_LISTEN` — default `0.0.0.0:7991`.
  - `LCS_NAME` — default `lightcraft-sync`.
  - `PUID`, `PGID` — Docker entrypoint only, default `1000:1000`.
- **Health contract** `lightcraft-sync health [--data DIR]` exits 0 when the running hub answers
  `status` on `admin.sock`, non-zero with a reason otherwise. The Docker `HEALTHCHECK` and the docs
  use it. It needs no network port and no extra tool in the image.

### Hand-off to the hub web UI piece (admin auth)

The container and compose file reserve **7990** and publish it on the host loopback,
`127.0.0.1:${LCS_ADMIN_PORT:-7990}:7990`. This piece expects the web UI to bind **`LCS_ADMIN_LISTEN`**
(default `127.0.0.1:7990` when unset) and to read any auth/session settings it needs from its own
env vars. Those var names are owned by the web UI piece: add them here and to
`/etc/lightcraft-sync/config` and `packaging/docker/.env.example` when they exist. Nothing else in the
image assumes an admin credential name.

### Hand-off to the public-certificate trust piece

The image passes the environment through unchanged, so a new `LCS_*` trust-mode variable works in
Docker without an image change. Say its name and default here; add it to the packaged config template
and the compose example. Do not rename `LCS_LISTEN`/`LCS_DATA`, and do not move the sync port off
7991 (compose, docs and the firewall examples assume it).

### Hand-off to the Tailscale / cloudflared piece

In compose the hub is reachable at `lightcraft-sync:7991` on the compose network; the tunnel sidecar
does not need host networking. The health command is `lightcraft-sync health` (inside the container).
The data volume is `/data`; a tunnel or tailnet is the recommended way to reach 7991 from outside
the LAN, because the hub's certificate is self-signed and pinned.

### Hand-off to the release pipeline piece

- Commands: `packaging/native/build-packages.sh [deb|rpm|all]` (env `TARGET`, `NFPM`), and
  `packaging/docker/Dockerfile` (`docker buildx build --platform linux/amd64,linux/arm64`).
  `packaging/native/build-static.sh [musl-target]` writes a static binary.
- Artifacts land in `dist/release/`: `lightcraft-sync_<version>-1_<debarch>.deb`,
  `lightcraft-sync-<version>-1.<rpmarch>.rpm`, `lightcraft-sync-<version>-linux-<arch>-musl`.
  nfpm maps pre-release `0.22.0-sync.1` to `0.22.0~sync.1` so package managers sort it before the
  final release. The Debian arch names are `amd64`/`arm64`.
- The package and image both install the binary at `/usr/bin/lightcraft-sync` (image:
  `/usr/local/bin/lightcraft-sync`), the systemd unit as `lightcraft-sync.service`, and the system
  user as `lightcraft-sync`.

### Windows MSI rename (desktop app)

The MSI now installs under `%ProgramFiles%\LightCraft Sync` (or
`%LOCALAPPDATA%\Programs\LightCraft Sync` for a per-user install), writes
`HKCU/HKLM\Software\LightCraft Sync\{InstallFolder,InstallDir}`, and uses the new UpgradeCode
`3F2A9C1E-6D4B-4E57-9A83-1C5B7D2E4F60`. `App Paths\lightcraft.exe` is unchanged. The Nightly
profile-root fence in `apps/lightcraft/src/profile_root.rs` now names the new folders. This is a new
product identity: it does not upgrade an upstream LightCraft MSI, and there is no public release to
migrate from.

## Homelab templates and reverse proxy (piece 5)

The names below are the ones the container image and the native package already implement (piece 4).
The templates under `packaging/homelab/` and `docs/reverse-proxy.md` use them verbatim.

### Ports

| Port | Proto | Purpose | Owner |
|------|-------|---------|-------|
| 7991 | TCP | hub: TLS + WebSocket, clients pin the certificate | fixed (`DEFAULT_PORT` in `crates/sync-proto`) |
| 7990 | TCP | admin web UI, plain HTTP | hub web UI (piece 1), `LCS_ADMIN_LISTEN` |

In a container the admin UI listens on `0.0.0.0:7990` and is published on the **host loopback**
(`127.0.0.1:7990`) by default, so a reverse proxy on the same host can reach it and nothing else can.
On a native install it defaults to `127.0.0.1:7990`. Every proxy example in `docs/reverse-proxy.md`
restricts the admin name to the LAN as well.

The image of 2026-12-10 exposes 7990 but does not listen on it yet: the admin UI is the hub web UI
piece, and `lightcraft-sync health` is what the image's `HEALTHCHECK` calls today.

### Container environment

Passed to the image; `PUID`/`PGID` are consumed by the entrypoint, the rest become `serve` arguments.

| Variable | Default in container | Meaning |
|----------|----------------------|---------|
| `LCS_DATA` | `/data` | store root (`devices.json`, `records.log`, `files/…`) |
| `LCS_LISTEN` | `0.0.0.0:7991` | sync listener |
| `LCS_NAME` | `lightcraft-sync` | name shown to clients and in `status` |
| `LCS_ADMIN_LISTEN` | `127.0.0.1:7990` upstream; set `0.0.0.0:7990` in a container so the published port reaches it | admin UI (piece 1) |
| `PUID` / `PGID` | `1000` / `1000` | owner of `/data`; the entrypoint chowns the top level only |

Health: the image ships `HEALTHCHECK CMD ["lightcraft-sync", "health"]`. Host-side compose variables
(`packaging/docker/.env.example`): `LCS_TAG`, `LCS_PORT`, `LCS_ADMIN_PORT`, `LCS_DATA_DIR` (host bind
path), `LCS_NAME`, `PUID`, `PGID` — not passed to the hub except where they name the same thing.

Pairing goes through the admin Unix socket inside the store, so in a container it runs as
`docker exec -it lightcraft-sync lightcraft-sync pair pin --data /data` (or `pair qr --host <name>`).

### TLS, path and pairing flags (piece 2)

`serve [--tls self-signed|none] [--ws-path PATH]` and
`pair qr [--host HOST] [--port PORT] [--pair-trust pinned|webpki]`.

- `--tls none` serves plain WebSocket for a TLS-terminating proxy or tunnel; it must stay on a
  loopback or private address, and `docs/reverse-proxy.md` mode A is built on it.
- `pair qr --port` sets the port in the pairing URL, so a proxy on 443 mints a URL that works.
- `--pair-trust webpki` makes the device check the hostname's public certificate instead of pinning
  the hub's; leave it at `pinned` when TLS passes through.

These are flags only so far, with no environment variable. A container behind a proxy passes them as
the command, which overrides the image's default `serve`:
`command: ["serve", "--tls", "none", "--pair-trust", "webpki"]`. If piece 4 adds variables, the names
to use are `LCS_TLS` and `LCS_PAIR_TRUST` (plus `LCS_WS_PATH`); add them here first.

### Native layout (the `.deb` the LXC installer consumes)

| Path | Content |
|------|---------|
| `/usr/bin/lightcraft-sync` | hub binary (`serve`, `pair`, `devices`, `revoke`, `status`, `health`, `gc`) |
| `/usr/lib/systemd/system/lightcraft-sync.service` | unit; `User=lightcraft-sync`, `StateDirectory=lightcraft-sync`, `ExecStart=/usr/bin/lightcraft-sync serve` |
| `/etc/lightcraft-sync/config` | `EnvironmentFile`, `LCS_*` key=value lines, mode 0640 |
| `/var/lib/lightcraft-sync` | store, mode 0700, owner `lightcraft-sync` (sysusers) |

The package's postinst enables and starts the unit; the installer only has to install the file.
Asset name: `lightcraft-sync_<deb-version>_<arch>.deb`, arch `amd64`, `arm64`, `armhf` or `riscv64`,
attached to the GitHub release (tag `v<version>`). The LXC installer resolves the asset by that
pattern from the GitHub API instead of building the file name, because a pre-release is normalized
inside the package (`0.22.0-sync.1` → `0.22.0~sync.1`).

### Container image

`ghcr.io/mrbean56/lightcraft-sync:<version>` and `:latest` (piece 4). The homelab templates pin the
version tag and document `:latest` as the rolling option.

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
