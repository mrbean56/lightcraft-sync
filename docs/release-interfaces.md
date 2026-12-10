# Release interfaces

Shared names the Phase 2 pieces must agree on. Each piece appends its own section; do not rewrite
another piece's section. Where a name was needed before the owning piece existed, it is marked
**proposal** — the owner either keeps it or changes it here and updates its own files.

## Tailscale and Cloudflare tunnels (piece 3)

### Files this piece adds (proposals for piece 4's Docker packaging)

| Path | What it is |
|------|------------|
| `packaging/docker/compose.tailscale.yml` | overlay: Tailscale sidecar + hub in its network namespace; profile `tailscale` |
| `packaging/docker/compose.cloudflared.yml` | overlay: `cloudflare/cloudflared` sidecar; profile `cloudflared` |
| `packaging/docker/tailscale/serve.json` | `TS_SERVE_CONFIG`: HTTPS 443 → hub 7991, HTTPS 8443 → admin 7992, Funnel off |
| `packaging/docker/cloudflared/config.example.yml` | ingress for a locally-managed tunnel (token mode is the default) |
| `packaging/docker/tunnels.env.example` | the variables both overlays read |
| `packaging/tunnels/systemd/` | drop-ins for the hub units, and a unit that applies Tailscale Serve |

Assumed base (piece 4 owns `packaging/docker/compose.yml`):

- the hub service is named **`hub`** (the overlays address it);
- it publishes 7991 and does not use `network_mode: host` or an explicit `container_name`;
- it is on the default compose network (if the base file uses a named one, the cloudflared overlay
  must name the same network: `networks: [<name>]`);
- the image is `ghcr.io/mrbean56/lightcraft-sync:<version>`, data volume at `/data`;
- the entrypoint maps `LCS_DATA_DIR` / `LCS_LISTEN` / `LCS_NAME` (piece 5's table) to `serve` flags.

`compose.tailscale.yml` sets `network_mode: "service:tailscale"` and `ports: !reset []`, so it needs
Docker Compose **2.24** or newer. The hub shares the sidecar's namespace: it is reachable on the
tailnet at `:7991` (pinning preserved) and Serve publishes 443/8443.

### Hub settings this piece implements

| Name | `serve` flag | Meaning |
|------|--------------|---------|
| `LCS_PUBLIC_URL` | `--public-url URL` | host/port a pairing QR advertises; `https://h[:p][/path]`, `http://…`, or `h[:p]`; default port 443/80 |
| `LCS_MAX_MESSAGE` | `--max-message SIZE` | largest accepted WebSocket message; bytes or `Ki/Mi/Gi`/`K/M/G` suffix; default 256MiB |

Both are read by the binary itself, so the compose overlays (and the systemd drop-ins) work without
the image entrypoint translating anything; a flag wins over the environment variable.

Admin protocol additions (the Unix socket; client `lightcraft-sync` only):

- `{"cmd":"status"}` gains `"public_url"` (`"host:port"` or `null`) and `"max_message"` (bytes).
- `{"cmd":"pair-qr"}` accepts an optional `"port"`; an empty `"host"` now means "the hub's public
  URL, else loopback". `pair qr --host/--port` still overrides both.

Pairing URL shape is unchanged (`lcsync://host:port/pair?t=…&fp=…`); the public host and port are
what change.

### Dependency on the public-certificate trust mode (piece 2)

Tailscale Serve/Funnel and Cloudflare terminate TLS at the edge, so the client never sees the hub's
self-signed certificate and cannot pin it. Those two paths require `LCS_TLS_MODE=public` (piece 2's
name) on both hub and client, and the pairing QR must advertise the edge name (above). The hub keeps
speaking TLS on 7991; edges proxy to it with `https+insecure://127.0.0.1:7991` (Tailscale) or
`https://hub:7991` + `noTLSVerify` (Cloudflare). Tailnet access at `:7991` and TCP passthrough keep
pinning and need nothing from piece 2. If piece 2 instead adds a plain-HTTP listen mode for proxies,
only the two origin strings above change.

### Admin UI (piece 1) assumption

The admin web UI is plain HTTP on `LCS_ADMIN_LISTEN` (`0.0.0.0:7992` in the container) at the root
path `/`. The tunnels map it on a separate port (Tailscale 8443) or a separate hostname
(`admin.example.com` in Cloudflare), never on the Sync public name, and it is expected to sit behind
tailnet ACLs / Cloudflare Access.

Cloudflare note: use `LCS_MAX_MESSAGE=95MiB` behind the free plan (100 MB request-body cap). File
data is already 1 MiB chunks; the only large single message is a catalog snapshot (~17 MB for a
50 GB library).
