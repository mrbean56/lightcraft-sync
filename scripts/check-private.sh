#!/usr/bin/env bash
# Refuse private material in this tree: home-network addresses, the maintainer's hosts and names,
# personal e-mail addresses, known device ids and certificate fingerprints, and obvious secrets.
#
# Runs locally and as the `Private content check` CI job. Add a pattern here before relying on a
# new file being safe; this gate is a floor, not a proof.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

self="scripts/check-private.sh"
failed=0

if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    mapfile -d '' files < <(git ls-files -z)
else
    mapfile -d '' files < <(find . -type f -not -path './.git/*' -print0)
fi

# Binary files, generated dependency metadata and third-party attribution lists are not scanned:
# the vendored crate manifests legitimately carry their authors' public e-mail addresses.
skip() {
    case "$1" in
        Cargo.lock|packaging/linux/flatpak/cargo-sources.json|NOTICE|assets/ATTRIBUTION.md|"$self") return 0 ;;
        *) return 1 ;;
    esac
}

scan() {
    local label="$1" pattern="$2"
    local file line found=0
    for file in "${files[@]}"; do
        skip "$file" && continue
        [ -f "$file" ] || continue
        while IFS= read -r line; do
            printf '%s: %s\n' "$file" "$line"
            found=1
            failed=1
        done < <(grep -nIE -- "$pattern" "$file" 2>/dev/null | grep -vI '^$' || true)
    done
    [ "$found" -eq 0 ] || echo "  ^ $label" >&2
}

# Home, CGNAT/Tailscale, private and link-local ranges (use 203.0.113.x in examples).
scan "private IPv4 address" '(^|[^0-9])(192\.168\.|10\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}|172\.(1[6-9]|2[0-9]|3[01])\.|100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.)'
scan "private host or person" '(^|[^0-9A-Za-z])(beansden|mrbean([^0-9]|$)|Benoit|Pelletier|ct111|nebula7)'
scan "known device id or certificate fingerprint" '(0ecd2d4d|d9dc4814|d41144df|f5c586f7|d8013ecdf94dfb636|da2c28f8323ebe0e8|d1e0a8de509db27cb)'
scan "private key" 'BEGIN ([A-Z]+ )?PRIVATE KEY'
scan "cloud or API token" '(ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|sk-[A-Za-z0-9]{20,})'

# E-mail addresses: only upstream's public address and documentation/fixture domains are allowed.
for file in "${files[@]}"; do
    skip "$file" && continue
    [ -f "$file" ] || continue
    while IFS= read -r address; do
        case "$address" in
            *@storyteller.ai|*@example.com|*@example.org|*@example.invalid|*@2x.png|*@3x.png) ;;
            *) printf '%s: unexpected e-mail address: %s\n' "$file" "$address"; failed=1 ;;
        esac
    done < <(grep -oIE '[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}' "$file" 2>/dev/null | sort -u || true)
done

if [ "$failed" -ne 0 ]; then
    echo "check-private: FAILED — remove or replace the lines above." >&2
    exit 1
fi
echo "check-private: ok (${#files[@]} files)"
