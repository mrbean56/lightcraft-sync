#!/usr/bin/env bash
# LightCraft Sync hub in a Debian 12 LXC, community-scripts style but self-contained: no build.func,
# no helper download, everything it does is in this file. Run it on a Proxmox VE host as root.
#
#   bash lightcraft-sync.sh                 create a container with the defaults below
#   bash lightcraft-sync.sh update 105      re-run the installer inside container 105
#
# Overrides (environment variables, same names as the community-scripts helpers):
#   var_ctid  var_hostname  var_cpu  var_ram (MiB)  var_disk (GiB)  var_bridge
#   var_ip (dhcp or CIDR)  var_gw  var_nameserver  var_rootfs_storage  var_template_storage
#   var_unprivileged (1)  var_install_url
set -euo pipefail

APP="LightCraft-Sync"
var_ctid="${var_ctid:-}"
var_hostname="${var_hostname:-lightcraft-sync}"
var_cpu="${var_cpu:-2}"
var_ram="${var_ram:-2048}"
var_disk="${var_disk:-8}"
var_bridge="${var_bridge:-vmbr0}"
var_ip="${var_ip:-dhcp}"
var_gw="${var_gw:-}"
var_nameserver="${var_nameserver:-1.1.1.1}"
var_rootfs_storage="${var_rootfs_storage:-}"
var_template_storage="${var_template_storage:-local}"
var_unprivileged="${var_unprivileged:-1}"
var_install_url="${var_install_url:-https://raw.githubusercontent.com/mrbean56/lightcraft-sync/main/packaging/homelab/proxmox/install/lightcraft-sync-install.sh}"

GN=$'\033[1;92m'; YW=$'\033[1;93m'; RD=$'\033[1;91m'; BL=$'\033[1;94m'; CL=$'\033[0m'
msg_info() { printf '%s[INFO]%s %s\n' "$YW" "$CL" "$*"; }
msg_ok()   { printf '%s[ OK ]%s %s\n' "$GN" "$CL" "$*"; }
msg_error(){ printf '%s[FAIL]%s %s\n' "$RD" "$CL" "$*" >&2; exit 1; }
header()   { printf '\n%s%s%s\n%sDebian 12 LXC, unprivileged, hub from the GitHub release%s\n\n' "$BL" "$APP" "$CL" "$BL" "$CL"; }

[ "$(id -u)" -eq 0 ] || msg_error "run this on the Proxmox VE host as root"
command -v pct >/dev/null 2>&1 || msg_error "pct not found: this script creates a container, run it on the Proxmox VE host"
[ -d /etc/pve ] || msg_error "/etc/pve missing: this is not a Proxmox VE host"

install_in() { # $1 = ctid
  local ctid=$1
  # Single quotes: the body must run inside the container, with the variable passed through env.
  # shellcheck disable=SC2016
  pct exec "$ctid" -- env "LCS_INSTALL_URL=$var_install_url" bash -lc '
    set -euo pipefail
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq ca-certificates curl >/dev/null
    curl -fsSL --retry 3 "$LCS_INSTALL_URL" -o /root/lightcraft-sync-install.sh
    bash /root/lightcraft-sync-install.sh'
}

wait_for_network() { # $1 = ctid
  local ctid=$1
  msg_info "Waiting for the container network"
  for _ in $(seq 1 30); do
    if pct exec "$ctid" -- getent hosts github.com >/dev/null 2>&1; then
      msg_ok "Network is up"
      return 0
    fi
    sleep 2
  done
  msg_error "the container has no DNS/network after 60s (check the bridge and gateway)"
}

container_ip() { # $1 = ctid
  pct exec "$1" -- hostname -I 2>/dev/null | awk '{print $1}'
}

if [ "${1:-}" = "update" ]; then
  header
  ctid="${2:-$var_ctid}"
  [ -n "$ctid" ] || msg_error "usage: $0 update CTID"
  pct status "$ctid" >/dev/null 2>&1 || msg_error "container $ctid does not exist"
  pct status "$ctid" | grep -q running || pct start "$ctid"
  wait_for_network "$ctid"
  install_in "$ctid"
  ip=$(container_ip "$ctid")
  msg_ok "Updated $APP in container $ctid"
  printf '  Pair a device: pct exec %s -- lightcraft-sync pair qr --data /var/lib/lightcraft-sync --host %s\n' "$ctid" "$ip"
  exit 0
fi

header

# Template
template=$(pveam list 2>/dev/null | awk '/debian-12-standard/ {print $1}' | sort -V | tail -1 || true)
if [ -z "$template" ]; then
  msg_info "Downloading the Debian 12 template into $var_template_storage"
  pveam update >/dev/null
  name=$(pveam available --section system | awk '/debian-12-standard/ {print $1}' | sort -V | tail -1 || true)
  [ -n "$name" ] || msg_error "no debian-12-standard template available (pveam available --section system)"
  pveam download "$var_template_storage" "$name" >/dev/null
  template="${var_template_storage}:vztmpl/${name}"
fi
msg_ok "Template: $template"

# Rootfs storage: prefer a thin LVM pool, fall back to the template storage.
if [ -z "$var_rootfs_storage" ]; then
  for candidate in local-lvm local-zfs; do
    if pvesm status -content rootdir 2>/dev/null | awk '{print $1}' | grep -qx "$candidate"; then
      var_rootfs_storage=$candidate
      break
    fi
  done
  var_rootfs_storage="${var_rootfs_storage:-$var_template_storage}"
fi

# Container id
if [ -z "$var_ctid" ]; then
  var_ctid=$(pct nextid)
fi
if pct status "$var_ctid" >/dev/null 2>&1; then
  msg_error "container $var_ctid already exists (pass var_ctid=...)"
fi

net0="name=eth0,bridge=${var_bridge},ip=${var_ip}"
if [ -n "$var_gw" ]; then net0="${net0},gw=${var_gw}"; fi
if [ "$var_unprivileged" = "1" ]; then unpriv=1; else unpriv=0; fi

msg_info "Creating container $var_ctid ($var_hostname: ${var_cpu} vCPU, ${var_ram} MiB, ${var_disk} GiB)"
pct create "$var_ctid" "$template" \
  --hostname "$var_hostname" \
  --cores "$var_cpu" \
  --memory "$var_ram" \
  --swap "$var_ram" \
  --rootfs "${var_rootfs_storage}:${var_disk}" \
  --unprivileged "$unpriv" \
  --features nesting=1 \
  --ostype debian \
  --net0 "$net0" \
  --nameserver "$var_nameserver" \
  --onboot 1 \
  --description "LightCraft Sync hub (https://github.com/mrbean56/lightcraft-sync)" >/dev/null
msg_ok "Container created"

pct start "$var_ctid"
wait_for_network "$var_ctid"
install_in "$var_ctid"

ip=$(container_ip "$var_ctid")
printf '\n%s%s is ready.%s\n' "$GN" "$APP" "$CL"
printf '  Container:   %s (%s, %s vCPU, %s MiB RAM, %s GiB disk)\n' "$var_ctid" "$var_hostname" "$var_cpu" "$var_ram" "$var_disk"
printf '  Sync:        %s:7991 — TLS WebSocket with the hub certificate; devices pin it.\n' "$ip"
printf '  Pair:        pct exec %s -- lightcraft-sync pair qr --data /var/lib/lightcraft-sync --host %s\n' "$var_ctid" "$ip"
printf '  Devices:     pct exec %s -- lightcraft-sync devices --data /var/lib/lightcraft-sync\n' "$var_ctid"
printf '  Public name: docs/reverse-proxy.md (nginx, Caddy, Traefik)\n'
printf '  Update:      bash %s update %s\n' "$0" "$var_ctid"
printf '  Notes:       give the container a DHCP reservation, and add it to your backup job.\n\n'
