#!/bin/sh
# Run the hub as PUID:PGID (default 1000:1000) and make the data volume writable for it.
set -eu

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"
: "${LCS_DATA:=/data}"

if [ "$(id -u)" = "0" ]; then
    if [ "$PGID" != "$(id -g lightcraft-sync)" ]; then
        groupmod -o -g "$PGID" lightcraft-sync
    fi
    if [ "$PUID" != "$(id -u lightcraft-sync)" ]; then
        usermod -o -u "$PUID" lightcraft-sync
    fi
    mkdir -p "$LCS_DATA"
    # Top level only: the store can hold a whole photo library, so a recursive chown on every start
    # would be slow. Existing files owned by a previous PUID need one manual `chown -R`.
    chown "$PUID:$PGID" "$LCS_DATA"
    exec gosu "$PUID:$PGID" lightcraft-sync "$@"
fi

exec lightcraft-sync "$@"
