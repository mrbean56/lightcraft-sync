#!/bin/sh
# deb and rpm run this after unpacking: create the system user, then enable and start the hub.
set -e

if command -v systemd-sysusers >/dev/null 2>&1; then
    systemd-sysusers /usr/lib/sysusers.d/lightcraft-sync.conf || true
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload || true
    systemctl enable --now lightcraft-sync.service || true
fi

exit 0
