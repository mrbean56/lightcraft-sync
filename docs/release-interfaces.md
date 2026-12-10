# Release interfaces

Shared names the Phase 2 pieces must agree on. Each piece appends its own section; do not rewrite
another piece's section. Where a name was needed before the owning piece existed, it is marked
**proposal** — the owner either keeps it or changes it here and updates its own files.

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
