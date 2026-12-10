#!/usr/bin/env bash
# LightCraft Sync hub installer — runs inside a Debian 12 LXC as root.
#
# Downloads the lightcraft-sync .deb from the GitHub release, installs it (the package creates the
# lightcraft user and /var/lib/lightcraft-sync), and enables lightcraft-sync.service.
#
#   LCS_VERSION=0.22.0-sync.1  pin a release (default; empty means the newest release)
#   LCS_REPO=owner/name        override the repository
#   LCS_ARCH=amd64|arm64       override the package architecture
#
# It is idempotent: running it again upgrades the installed package.
set -euo pipefail

LCS_REPO="${LCS_REPO:-mrbean56/lightcraft-sync}"
LCS_VERSION="${LCS_VERSION-0.22.0-sync.1}"
LCS_ARCH="${LCS_ARCH:-$(dpkg --print-architecture)}"
DATA_DIR=/var/lib/lightcraft-sync

GN=$'\033[1;92m'; YW=$'\033[1;93m'; RD=$'\033[1;91m'; CL=$'\033[0m'
msg_info() { printf '%s[INFO]%s %s\n' "$YW" "$CL" "$*"; }
msg_ok()   { printf '%s[ OK ]%s %s\n' "$GN" "$CL" "$*"; }
msg_error(){ printf '%s[FAIL]%s %s\n' "$RD" "$CL" "$*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || msg_error "run this as root (inside the container)"
[ -f /etc/debian_version ] || msg_error "this installer targets Debian 12; create a Debian 12 LXC"
. /etc/os-release
[ "${VERSION_ID:-}" = "12" ] || msg_info "tested on Debian 12, found ${PRETTY_NAME:-unknown}"
case "$LCS_ARCH" in amd64|arm64) ;; *) msg_error "unsupported architecture $LCS_ARCH (amd64 or arm64)" ;; esac

msg_info "Installing dependencies"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq ca-certificates curl >/dev/null
msg_ok "Dependencies installed"

# The .deb is named lightcraft-sync_<debian version>_<arch>.deb, and a pre-release is normalized
# (0.22.0-sync.1 -> 0.22.0~sync.1), so the asset is resolved by pattern instead of built by hand.
api="https://api.github.com/repos/${LCS_REPO}/releases"
if [ -n "$LCS_VERSION" ]; then
  tag="v${LCS_VERSION#v}"
  api="${api}/tags/${tag}"
  msg_info "Looking for release ${tag}"
else
  api="${api}?per_page=20"
  msg_info "Looking for the newest release"
fi

url=$(curl -fsSL --retry 3 --retry-delay 2 "$api" \
  | grep -o '"browser_download_url": *"[^"]*"' \
  | cut -d'"' -f4 \
  | grep -E "/lightcraft-sync_[^/]*_${LCS_ARCH}\.deb$" \
  | head -1 || true)
[ -n "$url" ] || msg_error "no lightcraft-sync_*_${LCS_ARCH}.deb in that release (see https://github.com/${LCS_REPO}/releases)"
msg_ok "Found $(basename "$url")"

msg_info "Downloading the hub package"
curl -fL --retry 3 --retry-delay 2 -o /tmp/lightcraft-sync.deb "$url"
msg_ok "Downloaded"

msg_info "Installing the hub package"
apt-get install -y /tmp/lightcraft-sync.deb >/dev/null
rm -f /tmp/lightcraft-sync.deb
msg_ok "Package installed"

msg_info "Enabling the service"
systemctl enable --now lightcraft-sync.service >/dev/null 2>&1
for _ in $(seq 1 20); do
  systemctl is-active --quiet lightcraft-sync.service && break
  sleep 1
done
systemctl is-active --quiet lightcraft-sync.service \
  || msg_error "the hub did not start; see: journalctl -u lightcraft-sync -n 50"
msg_ok "lightcraft-sync.service is running"

ip=$(hostname -I | awk '{print $1}')
fingerprint=$(lightcraft-sync status --data "$DATA_DIR" 2>/dev/null | awk -F'[: ]+' '/^fingerprint:/ {print $2}' || true)

printf '\n%sLightCraft Sync hub is installed.%s\n' "$GN" "$CL"
if [ -n "$fingerprint" ]; then
  printf '  Certificate fingerprint: %s\n' "$fingerprint"
  printf '  Devices pin this value; the same one appears in the app.\n'
fi
printf '  Data directory:          %s\n' "$DATA_DIR"
printf '  Sync port:               7991 (TLS WebSocket, self-signed certificate)\n'
printf '  Pair a device:           lightcraft-sync pair qr --data %s --host %s\n' "$DATA_DIR" "$ip"
printf '  Devices, revoke:         lightcraft-sync devices --data %s\n' "$DATA_DIR"
printf '  Public name / proxy:     docs/reverse-proxy.md in the repository\n'
printf '  Back up:                 %s (records, snapshot, files, device secrets)\n' "$DATA_DIR"

cat >/etc/motd.d/lightcraft-sync <<EOF
LightCraft Sync hub: systemctl status lightcraft-sync
Pair: lightcraft-sync pair qr --data ${DATA_DIR} --host ${ip}
EOF
msg_ok "Done"
