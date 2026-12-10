# Installing the LightCraft Sync hub

The hub is a single binary. It owns the shared state for one photo library: the edit lease, the
record log, the latest snapshot, a content-addressed copy of originals and previews, and the list of
paired devices. It speaks TLS + WebSocket on **7991**; the admin web UI (optional, and owned by a
separate piece) uses **7990**.

Pick one install method:

- [Docker](#docker) — the quickest, and the same image on amd64 and arm64.
- [Native packages](#deb-and-rpm) — `.deb` / `.rpm`, systemd unit and `/etc/lightcraft-sync/config`.
- [Static binary](#static-binary) — no package manager, musl build, systemd unit by hand.

See [release-interfaces.md](release-interfaces.md) for the names other pieces rely on.

## Docker

The image is built from `packaging/docker/Dockerfile`: a Rust builder stage, then a Debian slim
runtime that runs the hub as a non-root user. The data directory is `/data`.

```sh
docker build -f packaging/docker/Dockerfile -t lightcraft-sync:0.22.0-sync.1 .
mkdir -p data
docker run -d --name lightcraft-sync \
  --restart unless-stopped \
  --security-opt no-new-privileges:true \
  -p 7991:7991 \
  -p 127.0.0.1:7990:7990 \
  -e PUID="$(id -u)" -e PGID="$(id -g)" \
  -e LCS_NAME=lightcraft-sync \
  -v "$PWD/data:/data" \
  lightcraft-sync:0.22.0-sync.1
```

- **Non-root.** The entrypoint starts as root only to apply `PUID`/`PGID` (default `1000:1000`) and
  `chown` the top of `/data`, then execs the hub as that user. Changing `PUID` on a store that
  already holds files needs one manual `chown -R` on the host.
- **Volume.** `/data` holds the whole replica and every device secret. Back it up.
- **Healthcheck.** `lightcraft-sync health` asks the running hub over its admin socket; the image
  marks itself unhealthy when that stops answering. `docker inspect --format '{{.State.Health.Status}}'`.
- **Ports.** 7991 is the sync protocol. Keep it on the LAN, Tailscale or a tunnel; it is deliberately
  not a public web port. 7990 is the admin UI and is published on the host loopback in the example.

### Compose

`packaging/docker/docker-compose.yml` is a working example:

```sh
cd packaging/docker
cp .env.example .env          # set PUID/PGID to the owner of the data directory
docker compose up -d
docker compose logs -f
```

`LCS_DATA_DIR` (default `./data`) selects the host directory. The admin UI stays on
`127.0.0.1:7990`; put an authenticating reverse proxy in front before exposing it.

### Admin commands inside the container

The hub's `pair`, `devices`, `status`, `revoke`, `gc` and `health` subcommands talk to the running
process over `admin.sock` in the data directory, so they work from another container process:

```sh
docker compose exec lightcraft-sync lightcraft-sync status
docker compose exec lightcraft-sync lightcraft-sync pair pin
docker compose exec lightcraft-sync lightcraft-sync pair qr --host 203.0.113.10
```

Pass `--host` when the guessed LAN address is not the one devices can reach (common behind a
bridge network or a tunnel).

## .deb and .rpm

Build both from a checkout with [nfpm](https://nfpm.goreleaser.com):

```sh
# targets: this machine's, or TARGET=aarch64-unknown-linux-gnu
packaging/native/build-packages.sh                 # deb + rpm -> dist/release/
packaging/native/build-packages.sh deb
```

The packages install:

| Path | What |
| --- | --- |
| `/usr/bin/lightcraft-sync` | the hub |
| `/usr/lib/systemd/system/lightcraft-sync.service` | the unit |
| `/etc/lightcraft-sync/config` | `LCS_*` settings (conffile) |
| `/usr/lib/sysusers.d/lightcraft-sync.conf` | the `lightcraft-sync` system user |
| `/usr/share/doc/lightcraft-sync/` | licence and NOTICE |

Install and start:

```sh
sudo apt install ./lightcraft-sync_0.22.0~sync.1-1_amd64.deb     # or dnf install ./lightcraft-sync-*.rpm
sudo systemctl status lightcraft-sync
journalctl -u lightcraft-sync -f
```

The postinstall creates the system user (falling back to `systemd-sysusers`), reloads systemd and
enables/starts the unit. The store is `/var/lib/lightcraft-sync`, mode 0700, declared as
`StateDirectory=`; the service runs with `ProtectSystem=strict`, `NoNewPrivileges=yes`,
`PrivateTmp=yes` and only the state directory writable. Removing the package stops and disables the
unit but leaves the data directory: delete `/var/lib/lightcraft-sync` yourself when you mean it.

### Settings

`/etc/lightcraft-sync/config` is a systemd `EnvironmentFile` (plain `KEY=value`, no `export`):

```sh
LCS_LISTEN=0.0.0.0:7991
LCS_NAME=lightcraft-sync
#LCS_DATA=/var/lib/lightcraft-sync
#LCS_ADMIN_LISTEN=127.0.0.1:7990
```

After editing: `sudo systemctl restart lightcraft-sync`.

## Static binary

`packaging/native/build-static.sh` produces a musl build with no glibc dependency:

```sh
packaging/native/build-static.sh                         # x86_64-unknown-linux-musl
packaging/native/build-static.sh aarch64-unknown-linux-musl
```

It writes `dist/release/lightcraft-sync-<version>-linux-<arch>-musl`. The TLS stack (`ring`)
contains C: the x86_64 target normally builds with Rust's self-contained toolchain (install
`musl-tools` if your host lacks the musl startup objects). A cross aarch64 build needs an aarch64
musl C compiler and the `CC_aarch64_unknown_linux_musl` /
`CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER` variables; the `rust:1.95-alpine` image has a native
toolchain instead.

Run it by hand:

```sh
sudo install -m 0755 lightcraft-sync-0.22.0-sync.1-linux-amd64-musl /usr/local/bin/lightcraft-sync
sudo useradd --system --home /var/lib/lightcraft-sync --shell /usr/sbin/nologin lightcraft-sync
sudo install -d -o lightcraft-sync -g lightcraft-sync -m 0700 /var/lib/lightcraft-sync
sudo install -m 0644 apps/lightcraft-sync/lightcraft-sync.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now lightcraft-sync
```

The packaged unit expects `/usr/bin/lightcraft-sync`; adjust `ExecStart=` if you install elsewhere.

## After install: pair the first device

```sh
# desktop or phone: scan a one-time QR (10 minutes, single use)
lightcraft-sync pair qr --data /var/lib/lightcraft-sync

# or type a 6-digit PIN (2 minutes, 5 attempts, SPAKE2)
lightcraft-sync pair pin --data /var/lib/lightcraft-sync
```

Both screens show the same 8 hex digits: compare them. The client pins the certificate fingerprint
printed at startup; the certificate persists in the data directory, so paired devices keep trusting
the hub across restarts. Other commands:

```sh
lightcraft-sync status   [--data DIR]   # head, snapshot, records, lease, devices
lightcraft-sync devices  [--data DIR]
lightcraft-sync revoke DEVICE [--data DIR]
lightcraft-sync health   [--data DIR]   # exit 0 when the hub answers
lightcraft-sync gc       [--data DIR]   # hub stopped: drop blobs no path references
```

## Environment variables

The hub reads these; a command-line flag wins over the environment.

| Variable | Default | Meaning |
| --- | --- | --- |
| `LCS_DATA` | none (required) | Data directory: certificate, `devices.json`, `records.log`, `snapshot.*`, `index.json`, `files/`, `admin.sock` |
| `LCS_LISTEN` | `0.0.0.0:7991` | Sync listen address |
| `LCS_NAME` | `lightcraft-sync` | Name shown to clients and in `status` |
| `LCS_ADMIN_LISTEN` | `127.0.0.1:7990` | Admin web UI listener, provided by the web UI piece; the hub ignores it until then |
| `PUID` / `PGID` | `1000` / `1000` | Docker only: UID/GID the hub runs as |

## Backup and upgrades

The data directory *is* the hub's replica. Stop the hub (or pause writes) and copy it whole,
including `hub-key.pem`; losing the key invalidates every paired device. `lightcraft-sync gc` only
after stopping the hub. Upgrading the package or image keeps `/data` and
`/var/lib/lightcraft-sync`.
