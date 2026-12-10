# Configuration reference

One reference for the names the whole release agrees on: the hub's flags and `LCS_*` environment
variables, its ports and files, the pairing link, the two TLS trust modes, the admin web UI, the
container environment and the package layouts.

**Every `serve` flag has an `LCS_*` environment variable of the same meaning, and a flag wins over
the environment.** Docker, systemd and `/etc/lightcraft-sync/config` set the variables; a command
line overrides them.

- Install methods: [install-hub.md](install-hub.md).
- Tunnels and public hostnames: [tunnels.md](tunnels.md).
- nginx / Caddy / Traefik: [reverse-proxy.md](reverse-proxy.md).
- Threat model: [security-model.md](security-model.md).

## Commands

| Command | What it does |
|---|---|
| `lightcraft-sync serve` | run the hub (the only long-running command) |
| `lightcraft-sync pair qr [--host H] [--port P]` | one-time 10-minute pairing token as a QR (terminal, PNG, SVG) |
| `lightcraft-sync pair pin` | 6-digit SPAKE2 PIN, valid 2 minutes, 5 attempts |
| `lightcraft-sync devices` | paired devices, their last position and online state |
| `lightcraft-sync revoke DEVICE` | revoke a device immediately |
| `lightcraft-sync status` | head, snapshot, lease, files, transport, public URL, devices |
| `lightcraft-sync health` | exit 0 when the running hub answers `status` on `admin.sock` |
| `lightcraft-sync gc` | remove store blobs no index path references (hub must be stopped) |
| `lightcraft-sync --version` | version and the git commit the binary was built from |

`pair`, `devices`, `revoke`, `status`, `health` and `gc` talk to the running hub over `admin.sock`
(0600) in the data directory. It accepts one request per connection.

## `serve` settings

| Flag | Environment | Default | Meaning |
|---|---|---|---|
| `--data DIR` | `LCS_DATA` | — (required) | store directory: certificates, devices, records, snapshot, files |
| `--listen ADDR` | `LCS_LISTEN` | `0.0.0.0:7991` | sync listener; the port is the protocol's `DEFAULT_PORT` |
| `--name NAME` | `LCS_NAME` | `lightcraft-sync` | hub name shown on devices and in `status` |
| `--tls MODE` | `LCS_TLS` | `self-signed` | `self-signed` (the hub's own certificate, clients pin it) or `none` (plain WebSocket for a TLS-terminating proxy) |
| `--ws-path PATH` | `LCS_WS_PATH` | `/sync` | the one WebSocket path the hub accepts; anything else is refused with 404 |
| `--pair-trust MODE` | `LCS_PAIR_TRUST` | `pinned` | what a pairing link says to check: `pinned` (the hub's certificate fingerprint) or `webpki` (the hostname's public certificate) |
| `--public-url URL` | `LCS_PUBLIC_URL` | none | host and port a pairing QR advertises (`https://h[:p][/path]`, `http://…`, or `h[:p]`; default port 443/80), instead of the LAN guess |
| `--max-message SIZE` | `LCS_MAX_MESSAGE` | `256MiB` | largest accepted WebSocket message (bytes, or a `Ki`/`Mi`/`Gi` / `K`/`M`/`G` suffix) |
| `--admin-listen ADDR\|off` | `LCS_ADMIN_LISTEN` | `127.0.0.1:7990` | admin web UI listener; `off` disables the UI |
| `--admin-secure-cookies` | `LCS_ADMIN_SECURE_COOKIES` (`1`) | off | mark session cookies `Secure`; set it when a browser reaches the UI over HTTPS |
| — | `LCS_ADMIN_PASSWORD` | none | first-run administrator password; read only while `admin.json` does not exist |

`--tls none` only warns when the listen address is not private or loopback; it does not refuse.
Keep it on `127.0.0.1` (or a private address) with the proxy in front.

The hub's library default (`lightcraft_sync::Config`) binds the admin UI on an ephemeral loopback
port so embedders and tests never fight over 7990; the `serve` command's default is 7990.

## Ports

| Port | Proto | Purpose |
|---|---|---|
| 7991 | TCP | hub: TLS + WebSocket (`--tls self-signed`) or plain WebSocket (`--tls none`); clients pin the certificate in pinned mode |
| 7990 | TCP | admin web UI, plain HTTP; loopback by default, never publish it directly |

## Data directory

```
hub-cert.pem, hub-key.pem   TLS identity, 0600; the fingerprint is its SHA-256.
                            Created in `--tls none` mode too: it is the hub's pairing identity.
devices.json                paired devices: id, name, kind, HMAC secret, last position
state.json                  last granted epoch and the current/persisted lease
records.log                 append-only portable records, one JSON per line
snapshot.meta, catalog.snap latest catalog snapshot and its position
index.json, gone.json       content-addressed file index and removal tombstones
files/<ab>/<cd>/<sha256>    stored content, named by its SHA-256
admin.json                  administrator password hash and optional TOTP secret, 0600
admin.sock                  admin command socket, 0600
pair-qr.png, pair-qr.svg    last pairing QR printed by `pair qr`
```

A hub stores one library. Back the directory up: it is the full replica and every device secret.

## Pairing

Canonical link, in the QR code and pasted into the desktop, Android or iOS app:

```
lcsync://HOST[:PORT]/pair?t=TOKEN[&fp=FINGERPRINT][&trust=webpki][&p=PATH]
```

- **Pinned mode** (default): `fp` is the hub certificate's SHA-256 (64 lowercase hex); `trust` and
  `p` are omitted when they are the defaults, so old links and apps keep working.
- **WebPKI mode**: `trust=webpki`, no `fp`; `p=` carries the WebSocket path when it is not `/sync`.
- A missing port is 443 for `trust=webpki` and 7991 for a pinned link (the hub always writes one).

`pair qr` uses the hub's `--public-url` when one is configured, otherwise the LAN address it sees;
`--host` / `--port` override both. The admin UI's pairing page builds the same link from the
request's `Host` header, so a reverse proxy must forward the original host.

Parser: `lightcraft_sync_proto::PairLink::parse` / `.to_url()`.

## Trust modes and transports

| Setup | Hub | Pairing | Client |
|---|---|---|---|
| LAN or tailnet, direct TCP to 7991 | `--tls self-signed` (default) | `pinned` (default) | pins the hub certificate (`fp` in the link) |
| Reverse proxy / tunnel terminates TLS | `--listen 127.0.0.1:7991 --tls none --pair-trust webpki [--public-url https://name]` | `webpki` | checks the hostname's public certificate against the WebPKI roots |
| Proxy keeps TLS end to end (stream pass-through) | defaults | `pinned` | still pins the hub certificate |

WebPKI mode needs a **publicly trusted** certificate (Cloudflare Tunnel, Tailscale Serve/Funnel, a
Let's Encrypt certificate on the proxy). A private CA is not trusted: use pinned mode on the LAN.
In `--tls none` mode the hub still creates `hub-cert.pem`/`hub-key.pem`, and PIN pairing still binds
that identity, so switching modes never needs re-pairing.

Behind Cloudflare's free plan a request body is capped at 100 MB; set `LCS_MAX_MESSAGE=95MiB` there.
File data already travels in 1 MiB chunks, so the only large single message is a catalog snapshot
(~17 MB for a 50 GB library).

Tailscale Serve/Funnel and Cloudflare Tunnel recipes, plus the systemd drop-ins:
[tunnels.md](tunnels.md). nginx, Caddy and Traefik: [reverse-proxy.md](reverse-proxy.md).

## Admin web UI

A second HTTP listener on the hub process, separate from the sync WebSocket. Plain HTTP; it sets no
HSTS of its own, so it belongs behind an authenticating proxy when it is not on loopback. Pages:
status, devices (rename, revoke, release the lease), pairing (QR and PIN), storage with an online
clean-up, logs and read-only settings.

- **First run**: the hub prints a one-time setup token (`admin setup token: …`) and stores nothing
  until the setup page uses it. `LCS_ADMIN_PASSWORD` is an alternative for unattended installs and is
  ignored once `admin.json` exists.
- **Auth**: argon2id password, in-memory sessions, CSRF token on every POST, optional TOTP.
  Login is rate-limited.
- **Files**: `admin.json` (0600) holds the password hash and the TOTP secret. Sessions and the
  pending setup token are memory only.
- **Clean-up** (`gc`): removes store blobs no index path references, without stopping the hub; blobs
  younger than a grace period are kept so an upload that has not reached the index yet is safe.
  Referenced content is never removed. The stopped-hub `lightcraft-sync gc` subcommand remains for a
  full pass.
- **Proxy**: forward the original `Host` header and set `--admin-secure-cookies` (or
  `LCS_ADMIN_SECURE_COOKIES=1`) when the browser reaches it over HTTPS.

## Container environment

The image (`ghcr.io/mrbean56/lightcraft-sync:<version>`) runs the hub as a non-root user and reads
the same `LCS_*` variables as the binary.

| Variable | Default in the image | Meaning |
|---|---|---|
| `LCS_DATA` | `/data` | store root (a volume) |
| `LCS_LISTEN` | `0.0.0.0:7991` | sync listener |
| `LCS_NAME` | `lightcraft-sync` | hub name |
| `LCS_ADMIN_LISTEN` | `0.0.0.0:7990` | admin UI; all interfaces inside the container, the publish address decides who can connect |
| `PUID` / `PGID` | `1000` / `1000` | owner of `/data`; the entrypoint chowns the top level only |

Compose-side variables in `packaging/docker/.env.example`: `LCS_TAG`, `LCS_PORT`, `LCS_ADMIN_PORT`,
`LCS_DATA_DIR` (host bind path), `LCS_NAME`, `PUID`, `PGID` — these select the image, the published
ports and the data path, and are not read by the hub.

The healthcheck is `lightcraft-sync health`. `STOPSIGNAL` is the default: the hub handles SIGTERM
and exits cleanly, so `docker stop` and `systemctl stop` both work.

## Package layouts

| Path | Content |
|---|---|
| `/usr/bin/lightcraft-sync` (image: `/usr/local/bin/lightcraft-sync`) | the hub binary |
| `/usr/lib/systemd/system/lightcraft-sync.service` | unit: `User=lightcraft-sync`, `StateDirectory=lightcraft-sync`, `ExecStart=/usr/bin/lightcraft-sync serve` |
| `/etc/lightcraft-sync/config` | `EnvironmentFile`, `LCS_*` key=value lines, mode 0640 |
| `/var/lib/lightcraft-sync` | store, mode 0700, owner `lightcraft-sync` (created by systemd-sysusers) |

Release assets: `lightcraft-sync-<version>-linux-{amd64,arm64}-musl` (static, no libc),
`lightcraft-sync_<version>-1_<arch>.deb`, `lightcraft-sync-<version>-1.<arch>.rpm`, and the image.
nfpm maps the pre-release `0.22.0-sync.1` to `0.22.0~sync.1`, so a later final release sorts after
it. The Android APK is `lightcraft-sync-<version>-android-<abi>.apk`; the iOS app ships as an
unsigned `.ipa` preview.
