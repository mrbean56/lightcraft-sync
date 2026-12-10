# Running the hub at home

Templates for the usual homelab hosts. All of them run the same image or package, expose the same
ports, and keep the library in one data directory:

| | Value |
|---|---|
| Sync port | `7991/tcp` — TLS WebSocket, clients pin the hub's certificate |
| Admin UI port | `7990/tcp` — plain HTTP, **LAN only** (hub web UI, shipped in the same release) |
| Data directory | `/data` in a container, `/var/lib/lightcraft-sync` on a native install |
| Container environment | `LCS_DATA`, `LCS_LISTEN`, `LCS_NAME`, `LCS_ADMIN_LISTEN`, `PUID`, `PGID` (`docs/configuration.md`) |
| Health | `lightcraft-sync health --data <dir>`; the image ships it as its `HEALTHCHECK` |

The data directory is the library replica: certificate and key, paired devices, the record log, the
latest snapshot and a content-addressed copy of every original and preview. Back it up, and do not
share it between two hubs.

Pairing happens on the hub, through the admin socket in that directory — so it runs *inside* the
container or LXC:

```sh
docker exec -it lightcraft-sync lightcraft-sync pair pin --data /data         # 6-digit PIN
docker exec -it lightcraft-sync lightcraft-sync pair qr --data /data --host 203.0.113.10
```

`--host` is the address the device uses and `--port` the port in the pairing URL; without `--host`
the hub's `LCS_PUBLIC_URL` (a tunnel) or its LAN address is used. A hub behind a TLS-terminating
proxy runs with `LCS_TLS=none` and `LCS_PAIR_TRUST=webpki` — see
[docs/reverse-proxy.md](../../docs/reverse-proxy.md) and [docs/configuration.md](../../docs/configuration.md).
For a LAN-only install the defaults are right. The certificate is generated on first start and kept,
so a restarted or moved hub keeps the pairing.

## Docker — Portainer or Dockge

[`portainer/docker-compose.yml`](portainer/docker-compose.yml). Paste it as a new stack; it runs
unedited with `./lightcraft-sync-data` as the data directory, publishes the sync port on `7991` and
the admin UI on `127.0.0.1:7990` only. Set `LCS_DATA_DIR` to an absolute path and `PUID`/`PGID` to
the owner you want on a NAS.

Plain compose: `docker compose -f portainer/docker-compose.yml up -d`. The image's own compose file
(`packaging/docker/docker-compose.yml`) is the same thing for a repository checkout.

## Unraid

[`unraid/lightcraft-sync.xml`](unraid/lightcraft-sync.xml) is a Community Applications template.

1. Apps → Docker → **Template repositories** (or install the *CA* plugin's "install from URL").
2. Add `https://raw.githubusercontent.com/mrbean56/lightcraft-sync/main/packaging/homelab/unraid/lightcraft-sync.xml`,
   or put the file in `/boot/config/plugins/dockerMan/templates-user/` on the flash drive.
3. Install **lightcraft-sync**, keeping `/mnt/user/appdata/lightcraft-sync` as the data path.

Defaults: sync port 7991, admin 7990, `PUID=99` (`nobody`), `PGID=100` (`users`), so the hub writes
files the array can read. The template pins the release tag; edit `Repository` for `:latest`.

## TrueNAS SCALE

[`truenas/compose.yaml`](truenas/compose.yaml) is a custom-app YAML for Apps → **Custom App**
(24.10+ "Install via YAML"). Create a dataset first, for example
`/mnt/tank/apps/lightcraft-sync`, and use its path in the file; TrueNAS needs absolute host paths.
Set `PUID`/`PGID` to the dataset owner (TrueNAS runs custom apps as root, so `0`/`0` is also valid on
a single-user box).

TrueNAS publishes ports on every interface, so keep 7990 on the LAN with a firewall rule, or put the
proxy of `docs/reverse-proxy.md` in front of it. Add the dataset to a periodic snapshot task: that is
the backup of the library.

## Proxmox VE — Debian 12 LXC

[`proxmox/ct/lightcraft-sync.sh`](proxmox/ct/lightcraft-sync.sh) creates an unprivileged Debian 12
container and installs the hub from the GitHub release; it needs no helper download and no
`build.func`. Run it on the Proxmox host as root:

```sh
bash lightcraft-sync.sh                       # defaults: 2 vCPU, 2 GiB RAM, 8 GiB disk, DHCP
var_ctid=105 var_ip=203.0.113.10/24 var_gw=203.0.113.1 bash lightcraft-sync.sh
bash lightcraft-sync.sh update 105            # re-run the installer inside 105
```

It picks the newest `debian-12-standard` template (downloading it if needed) and a thin rootfs
storage (`local-lvm`/`local-zfs`, else `local`), creates the container, waits for DNS, then runs
[`proxmox/install/lightcraft-sync-install.sh`](proxmox/install/lightcraft-sync-install.sh) inside it.
That script installs the `.deb` for the release; the package creates the `lightcraft-sync` user, the
store under `/var/lib/lightcraft-sync` (0700) and enables `lightcraft-sync.service`. The installer is
idempotent, so running it again upgrades.

It resolves the package by asset pattern (`lightcraft-sync_*_<arch>.deb`) instead of building the
file name, because a pre-release version is normalized inside the package (`0.22.0-sync.1` →
`0.22.0~sync.1`). Set `LCS_VERSION` to pin a release, `LCS_VERSION=` (empty) for the newest, and
`LCS_REPO`/`LCS_ARCH` to override the source.

Things worth doing on the container afterwards:

- DHCP reservation (or a static address) so `--host` in the pairing URL stays true.
- Add it to the backup job — `/var/lib/lightcraft-sync` is the only state.
- Raise the disk before the library does; the content store grows with the originals.
- Change the name, listen address or admin listener in `/etc/lightcraft-sync/config`, then
  `systemctl restart lightcraft-sync` (the unit reads it as an `EnvironmentFile`).

The hub is headless and needs no GUI libraries, so 2 GiB of RAM is ample even for a large library;
the disk is what grows.

## After installing

```sh
lightcraft-sync status  --data /var/lib/lightcraft-sync   # fingerprint, head, lease, devices
lightcraft-sync devices --data /var/lib/lightcraft-sync
lightcraft-sync revoke <device> --data /var/lib/lightcraft-sync
```

- **Public name?** Stop here and read `docs/reverse-proxy.md` before publishing 7991. A reverse
  proxy in front of the hub needs websocket upgrade, long read timeouts and a LAN-only admin vhost.
- **Admin UI?** Keep 7990 on the LAN. It is an admin surface, not a client port.
- **Tailscale or a tunnel?** Those pieces have their own notes; the interface is the same host and
  port (`7991`) and the `--host` value you pass to `pair qr`.
- **Upgrades** replace the binary only; the data directory and the pinned certificate survive, so
  paired devices stay paired.
