# Running the hub at home

Templates for the usual homelab hosts. All of them run the same image or package, expose the same
port, and keep the library in one data directory:

| | Value |
|---|---|
| Sync port | `7991/tcp` — TLS WebSocket, clients pin the hub's certificate |
| Admin UI port | `7992/tcp` — plain HTTP, **LAN only** (hub web UI, shipped in the same release) |
| Data directory | `/data` in a container, `/var/lib/lightcraft-sync` on a native install |
| Environment | `LCS_DATA_DIR`, `LCS_LISTEN`, `LCS_NAME`, `LCS_ADMIN_LISTEN`, `LCS_PUID`, `LCS_PGID`, `LCS_UMASK` (`docs/release-interfaces.md`) |

The data directory is the library replica: certificate and key, paired devices, the record log, the
latest snapshot and a content-addressed copy of every original and preview. Back it up, and do not
share it between two hubs.

Pairing happens on the hub, through the admin socket in that directory — so it runs *inside* the
container or LXC:

```sh
lightcraft-sync pair qr --data /data --host 203.0.113.10     # container
pct exec 105 -- lightcraft-sync pair qr --data /var/lib/lightcraft-sync --host 203.0.113.10
```

`--host` is the address the device uses. For a LAN-only install that is the host's address; behind a
reverse proxy it is the proxy name (see [docs/reverse-proxy.md](../../docs/reverse-proxy.md)) — but
the QR embeds the hub's listen port, so through a proxy on 443 pair with `pair pin` instead. The
certificate is generated on first start and kept, so a restarted or moved hub keeps the pairing.

## Docker — Portainer or Dockge

[`portainer/docker-compose.yml`](portainer/docker-compose.yml). Paste it as a new stack; it runs
unedited with `./lightcraft-sync-data` as the data directory. Set `LCS_DATA` to an absolute path and
`LCS_PUID`/`LCS_PGID` to the owner you want on a NAS.

Plain compose: `docker compose -f portainer/docker-compose.yml up -d`.

## Unraid

[`unraid/lightcraft-sync.xml`](unraid/lightcraft-sync.xml) is a Community Applications template.

1. Apps → Docker → **Template repositories** (or install the *CA* plugin's "install from URL").
2. Add `https://raw.githubusercontent.com/mrbean56/lightcraft-sync/main/packaging/homelab/unraid/lightcraft-sync.xml`,
   or put the file in `/boot/config/plugins/dockerMan/templates-user/` on the flash drive.
3. Install **lightcraft-sync**, keeping `/mnt/user/appdata/lightcraft-sync` as the data path.

Defaults: sync port 7991, admin 7992, `LCS_PUID=99` (`nobody`), `LCS_PGID=100` (`users`), so the hub
writes files the array can read. The template pins the release tag; edit `Repository` for `:latest`.

## TrueNAS SCALE

[`truenas/compose.yaml`](truenas/compose.yaml) is a custom-app YAML for Apps → **Custom App**
(24.10+ "Install via YAML"). Create a dataset first, for example
`/mnt/tank/apps/lightcraft-sync`, and use its path in the file; TrueNAS needs absolute host paths.
Set `LCS_PUID`/`LCS_PGID` to the dataset owner (TrueNAS runs custom apps as root unless told
otherwise; `0`/`0` is a valid choice on a single-user box).

Add the dataset to a periodic snapshot task: that is the backup of the library.

## Proxmox VE — Debian 12 LXC

[`proxmox/ct/lightcraft-sync.sh`](proxmox/ct/lightcraft-sync.sh) creates an unprivileged Debian 12
container and installs the hub from the GitHub release; it needs no helper download and no
`build.func`. Run it on the Proxmox host as root:

```sh
bash lightcraft-sync.sh                       # defaults: 2 vCPU, 2 GiB RAM, 8 GiB disk, DHCP
var_ctid=105 var_ip=203.0.113.10/24 var_gw=203.0.113.1 bash lightcraft-sync.sh
bash lightcraft-sync.sh update 105            # re-run the installer inside 105
```

It picks the newest `debian-12-standard` template (downloading it if needed), a thin rootfs storage
(`local-lvm`/`local-zfs`, else `local`), creates the container, waits for DNS, then runs
[`proxmox/install/lightcraft-sync-install.sh`](proxmox/install/lightcraft-sync-install.sh) inside
it. That script installs the `.deb` for the release and enables `lightcraft-sync.service`; it is
idempotent, so running it again upgrades.

The installer resolves the package by asset pattern
(`lightcraft-sync_*_<arch>.deb`) instead of building the file name, because a pre-release version is
normalized inside the package (`0.22.0-sync.1` → `0.22.0~sync.1`). Set `LCS_VERSION` to pin a
release, `LCS_VERSION=` (empty) for the newest, and `LCS_REPO`/`LCS_ARCH` to override the source.

Things worth doing on the container afterwards:

- DHCP reservation (or a static address) so `--host` in the pairing URL stays true.
- Add it to the backup job — `/var/lib/lightcraft-sync` is the only state.
- Raise the disk before the library does; the content store grows with the originals.

The Debian 12 container is not where the desktop app runs: the hub is headless and needs no GUI
libraries, so 2 GiB of RAM is ample.

## After installing

```sh
lightcraft-sync status  --data /var/lib/lightcraft-sync   # fingerprint, head, lease, devices
lightcraft-sync devices --data /var/lib/lightcraft-sync
lightcraft-sync revoke <device> --data /var/lib/lightcraft-sync
```

- **Public name?** Stop here and read `docs/reverse-proxy.md` before publishing 7991. A reverse
  proxy in front of the hub needs websocket upgrade, long read timeouts and a LAN-only admin vhost.
- **Admin UI?** Keep 7992 on the LAN. It is an admin surface, not a client port.
- **Tailscale or a tunnel?** Those pieces have their own notes; the interface is the same host/port
  (`7991`) and the `--host` value you pass to `pair qr`.
- **Upgrades** replace the binary only; the data directory and the pinned certificate survive, so
  paired devices stay paired.
