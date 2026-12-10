#!/bin/sh
# Stop and disable the unit on removal or purge (deb) / erase (rpm: $1 = 0). An upgrade keeps it
# running. The data directory is left in place (it is the library replica): remove
# /var/lib/lightcraft-sync yourself when you really mean to delete it.
set -e

case "${1:-}" in
    0|remove|purge) ;;
    *) exit 0 ;;
esac

if command -v systemctl >/dev/null 2>&1; then
    systemctl stop lightcraft-sync.service >/dev/null 2>&1 || true
    systemctl disable lightcraft-sync.service >/dev/null 2>&1 || true
    systemctl daemon-reload || true
fi

exit 0
