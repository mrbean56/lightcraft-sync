# Release interfaces

Small, stable names that more than one release piece depends on. Append your piece under its own
heading; do not rewrite another heading. If you need a different name, say so here so the assembler
can reconcile it.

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
