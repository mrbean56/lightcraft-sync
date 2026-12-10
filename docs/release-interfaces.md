# Release interfaces

Shared names the Phase 2 pieces must agree on. Each piece appends its own section; do not rewrite
another piece's section. Where a name was needed before the owning piece existed, it is marked
**proposal** — the owner either keeps it or changes it here and updates its own files.

## Homelab templates and reverse proxy (piece 5)

### Ports

| Port | Proto | Purpose | Owner |
|------|-------|---------|-------|
| 7991 | TCP | hub: TLS + WebSocket, clients pin the certificate | fixed (`DEFAULT_PORT` in `crates/sync-proto`) |
| 7992 | TCP | admin web UI + API, plain HTTP, meant for the LAN | hub web UI (piece 1) — **proposal** |

The admin listener stays off the hub's public name. Every reverse-proxy example in
`docs/reverse-proxy.md` restricts the admin host to the LAN by default.

### Container environment variables

Implemented by the image entrypoint (piece 4); the homelab templates pass only these. Until the
entrypoint exists, the same values are the `serve` arguments:

| Variable | Default in container | `serve` argument |
|----------|----------------------|------------------|
| `LCS_DATA_DIR` | `/data` | `--data` |
| `LCS_LISTEN` | `0.0.0.0:7991` | `--listen` |
| `LCS_NAME` | `lightcraft-sync` | `--name` |
| `LCS_ADMIN_LISTEN` | `0.0.0.0:7992` (in container; the host port decides exposure) | — (piece 1) |
| `LCS_PUID` / `LCS_PGID` | `1000` / `1000` | — (file ownership) |
| `LCS_UMASK` | `0077` | — |

`LCS_TLS_MODE` (`pin` | `public`) belongs to the public-certificate piece; the proxy examples use
`public` when TLS terminates at the proxy, and L4 passthrough when it is `pin`. Nothing in this
piece sets it.

Pairing is local by design (the admin Unix socket, `admin.sock`, inside the data directory). In a
container it runs as
`docker exec -it lightcraft-sync lightcraft-sync pair qr --data /data --host <public host>`, and
`--host` must be the name clients use (the proxy name), not the container address.

### Pairing URL port (proposal)

`pair qr` builds `lcsync://<host>:<hub listen port>/pair?…`, so behind a proxy on 443 the QR points at
7991 unless that port is also published. Proposal: `pair qr --port <u16>` (default: the listen port)
or `--host <name:port>`. Until it exists, `pair pin` is the way to pair through a proxy: the PIN
carries no address, and the device connects to the name and port the user types.

### Native layout (the `.deb` the LXC installer consumes)

| Path | Content |
|------|---------|
| `/usr/bin/lightcraft-sync` | hub binary |
| `/lib/systemd/system/lightcraft-sync.service` | unit, `User=lightcraft`, `ExecStart=/usr/bin/lightcraft-sync serve --data /var/lib/lightcraft-sync --listen 0.0.0.0:7991` |
| `/etc/lightcraft-sync/env` | optional `EnvironmentFile`; the unit must tolerate it missing |
| `/var/lib/lightcraft-sync` | data directory, mode 0700, owner `lightcraft` |

Package asset name: `lightcraft-sync_<deb-version>_<arch>.deb`, arch `amd64` or `arm64`, attached to
the GitHub release (tag `v<version>`). The LXC installer resolves the asset by that pattern from the
GitHub API instead of building the file name, because a pre-release version such as
`0.22.0-sync.1` is normalized to `0.22.0~sync.1` inside the `.deb` name.

### Container image

`ghcr.io/mrbean56/lightcraft-sync:<version>` and `:latest` (piece 4). The homelab templates pin the
version tag and document `:latest` as the rolling option.
