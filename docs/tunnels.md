# Reaching the hub through a tunnel

The hub is built for a LAN or a private network: it serves TLS on port 7991 with its own
self-signed certificate, and every client pins that certificate's SHA-256 fingerprint from the QR
code or the PIN exchange. Port 7991 is deliberately not a public web port.

This page covers the two supported ways to reach it from outside the LAN without forwarding 7991
on the router:

- **Tailscale** — the hub joins your tailnet (or a sidecar does); Serve adds an HTTPS name with a
  MagicDNS certificate, and Funnel can publish it to the internet.
- **Cloudflare Tunnel** — `cloudflared` dials out to Cloudflare and maps a hostname you own to the
  hub. No inbound port, no public IP.

| | Certificate a client sees | Pinning | Funnel / public internet |
|---|---|---|---|
| Tailnet directly at `:7991` | the hub's self-signed certificate | works as designed | no |
| Tailscale Serve / Funnel (HTTPS) | Tailscale's MagicDNS certificate | not possible | Funnel only |
| Cloudflare Tunnel | Cloudflare's edge certificate for your hostname | not possible | yes |

Whenever TLS terminates at the edge (Serve, Funnel, Cloudflare), the client must run in the
**public-certificate trust mode** (`LCS_TLS_MODE=public`, the TLS piece — see
`docs/configuration.md`) and must trust the hub through the name the certificate is for. The
pairing QR then has to advertise that name, which is what `--public-url` / `LCS_PUBLIC_URL` does.
The hub itself keeps listening with its self-signed certificate either way; the edge proxies to it
over `https+insecure` / `noTLSVerify`.

## Tell the hub what to advertise

```sh
lightcraft-sync serve --data /var/lib/lightcraft-sync \
    --public-url https://sync.example.com
# or, for the packaged service:
#   LCS_PUBLIC_URL=https://sync.example.com
```

`--public-url` (or the `LCS_PUBLIC_URL` environment variable; a flag wins) accepts
`https://host[:port][/path]` (port 443), `http://…` (port 80) or a bare `host[:port]` (443). The hub
stores only the host and port; the scheme is not used on the wire.

Effects:

- `lightcraft-sync pair qr --data DIR` without `--host` advertises `lcsync://<public host>:<port>/…`
  (from the running hub's `status`, so the environment variable does not have to be set in the shell
  that pairs).
- `--host` / `--port` still override it, so the same hub can print a LAN QR too.
- `lightcraft-sync status --data DIR` shows `public_url`, and startup logs a `public URL:` line.
- The admin Unix socket and the admin web UI are never advertised by pairing; keep the admin UI off
  the public name (see below).

The pairing URL does not carry the TLS mode. A client that has to trust the edge certificate gets
that from the public-certificate trust mode, not from `LCS_PUBLIC_URL`.

## Tailscale

### 1. Install and join

Native install (any Linux host, NAS or VM):

```sh
curl -fsSL https://tailscale.com/install.sh | sh
sudo tailscale up --auth-key tskey-auth-… --hostname lightcraft-sync
```

Create the key in the Tailscale admin console under **Settings → Keys**. A reusable key is fine; an
ephemeral one removes the node when it goes away. `--hostname` is the MagicDNS name clients will
use (`lightcraft-sync.<tailnet>.ts.net`).

Enable **HTTPS certificates** for the tailnet (admin console → **DNS**) before using Serve; that is
what provisions the MagicDNS certificate.

### 2. Tailnet only, certificate pinning kept

Nothing else to do: point clients at `lightcraft-sync.<tailnet>.ts.net:7991`. The connection is
TLS end-to-end to the hub and the QR fingerprint still matches. This is the fastest path and needs
no trust-mode change. Expose the admin UI only through the tailnet ACLs.

### 3. Serve (HTTPS on the tailnet)

```sh
# Sync at https://lightcraft-sync.<tailnet>.ts.net/  (hub WebSocket path is /sync)
sudo tailscale serve --bg --https=443 https+insecure://127.0.0.1:7991
# Admin UI on its own port, also tailnet-only
sudo tailscale serve --bg --https=8443 http://127.0.0.1:7990
```

`https+insecure` is Tailscale's pseudo-scheme for a backend with a certificate it cannot verify —
exactly the hub's self-signed identity. Serve terminates TLS with the MagicDNS certificate and
proxies the WebSocket upgrade at `/sync` transparently.

Then set `LCS_PUBLIC_URL=https://lightcraft-sync.<tailnet>.ts.net` and pair. Clients need the
public-certificate trust mode; with it, `wss://lightcraft-sync.<tailnet>.ts.net:443/sync` is what
they open.

`packaging/tunnels/systemd/lightcraft-sync-tailscale-serve.service` applies both commands at boot
and `lightcraft-sync-tailscale.conf` is a drop-in for the hub unit that sets `LCS_PUBLIC_URL` and
`LCS_PAIR_TRUST=webpki`.

To keep pinning and skip the trust-mode change, use TCP passthrough instead of Serve:

```sh
sudo tailscale serve --bg --tcp=7991 tcp://127.0.0.1:7991
```

Clients then use `lightcraft-sync.<tailnet>.ts.net:7991` exactly as in step 2. Funnel cannot forward
a raw TCP port, so passthrough and Funnel are mutually exclusive.

### 4. Funnel (public internet)

Funnel terminates TLS and publishes port 443 to everyone; it cannot publish 8443 or 7991. Keep the
admin UI off it.

```sh
sudo tailscale serve --bg --https=443 https+insecure://127.0.0.1:7991
sudo tailscale funnel --bg --https=443 on
```

Or set `AllowFunnel` for the 443 key in `packaging/docker/tailscale/serve.json`. Only 443, 8443 and
10000 can be Funneled, and your tailnet policy must allow it. Treat the result as a public
endpoint: device authentication (HMAC proof) and the pairing flow are still required, but the TLS
session is Tailscale's, so pinning is replaced by the public-certificate trust mode. Restrict who
can reach the admin listener with tailnet ACLs regardless.

### 5. Docker sidecar

`packaging/docker/compose.tailscale.yml` runs `tailscale/tailscale` and gives the hub its network
namespace; `packaging/docker/tailscale/serve.json` configures Serve on 443 (Sync) and 8443 (admin)
with Funnel off:

```sh
export TS_AUTHKEY=tskey-auth-…
export LCS_PUBLIC_URL=https://lightcraft-sync.example.ts.net
docker compose -f packaging/docker/docker-compose.yml \
               -f packaging/docker/compose.tailscale.yml \
               --profile tailscale up -d
docker compose -f packaging/docker/docker-compose.yml -f packaging/docker/compose.tailscale.yml \
               --profile tailscale exec hub lightcraft-sync pair qr --data /data
```

The hub keeps its certificate and fingerprint; because it shares the sidecar's namespace, tailnet
peers also reach it directly at `:7991`, which keeps pinning available. Editing a key's
`AllowFunnel` value in `serve.json` and restarting the `tailscale` service turns Funnel on.

> The overlay needs Docker Compose 2.24 or newer for `ports: !reset []`; the base file
> `packaging/docker/docker-compose.yml` names the service `lightcraft-sync`, which the overlay uses.

## Cloudflare Tunnel

### 1. Create the tunnel

Zero Trust dashboard → **Networks → Tunnels → Create a tunnel → Cloudflared**, name it, and copy the
token. The token is a secret; keep it in `packaging/docker/.env` (never committed) or in the
systemd unit's environment, not on a command line that ends up in shell history.

Add two public hostnames to the tunnel:

| Public hostname | Service | Notes |
|---|---|---|
| `sync.example.com` | `https://lightcraft-sync:7991` (native: `https://127.0.0.1:7991`) | **No TLS Verify** on: the hub's certificate is self-signed |
| `admin.example.com` | `http://lightcraft-sync:7990` (native: `http://127.0.0.1:7990`) | put **Cloudflare Access** in front |

If you use a locally-managed tunnel instead of a token, the same ingress is in
`packaging/docker/cloudflared/config.example.yml`; install it at `/etc/cloudflared/config.yml`.

### 2. Run it

```sh
# Docker
TUNNEL_TOKEN=… LCS_PUBLIC_URL=https://sync.example.com \
  docker compose -f packaging/docker/docker-compose.yml \
                 -f packaging/docker/compose.cloudflared.yml \
                 --profile cloudflared up -d

# Native
sudo cloudflared service install <TUNNEL_TOKEN>
# or, with /etc/cloudflared/config.yml present:
sudo cloudflared --config /etc/cloudflared/config.yml tunnel run
```

Set `LCS_PUBLIC_URL=https://sync.example.com` on the hub (drop-in:
`packaging/tunnels/systemd/lightcraft-sync-cloudflared.conf`) and pair. Clients open
`wss://sync.example.com/sync` and need the public-certificate trust mode, because Cloudflare's edge
certificate is what they see.

### 3. WebSockets

Cloudflare proxies WebSocket upgrades on the same hostname, so `/sync` needs no extra setting. The
hub pings every 20 s and a client treats 60 s of silence as a dead link; Cloudflare does not drop an
idle WebSocket that fast. Keep the proxy's idle timeout well above a minute if you have a custom
configuration.

### 4. Protect the admin UI with Cloudflare Access

The admin web UI is a local-trust interface. Put an Access application on `admin.example.com`
(Zero Trust → **Access → Applications → Add an application → Self-hosted**), allow only your
identity provider account or a small group, and set a session duration you are comfortable with.
Do not put Access in front of `sync.example.com`: the desktop, CLI and phone clients authenticate
with device secrets and cannot complete a browser login. The tunnel exposes the sync endpoint to
the internet, but it still refuses unpaired devices, and the pairing PIN is bound to the admin
socket (run `pair pin` on the host).

### 5. The 100 MB upload limit, and chunk sizes

Cloudflare's free plan caps a **request body** at 100 MB. Responses are not subject to the same cap.
A WebSocket connection has its own edge limits rather than an HTTP body, so the safe rule is the
same: keep every message well under 100 MB.

What travels:

- **File data** is already chunked: `CHUNK = 1 MiB` before base64 (about 1.4 MB on the wire), one
  chunk per message, resumed by offset. A large original is many small messages, so it never
  approaches 100 MB.
- **The largest single message is a catalog snapshot.** A 50 GB library's snapshot is about 17 MB;
  the protocol's `MAX_MESSAGE` ceiling is 256 MiB, which leaves room for the catalog to grow many
  times over but is above Cloudflare's cap.
- **Records, lease and control messages** are small.

So behind Cloudflare, cap what the hub accepts below the limit:

```sh
LCS_MAX_MESSAGE=95MiB     # or: lightcraft-sync serve --max-message 95MiB
```

The hub then refuses a message larger than that instead of letting Cloudflare cut the connection
mid-upload. If a library's snapshot ever grows past the cap, the options are a paid Cloudflare plan
(larger body limit), Tailscale instead of Cloudflare, or exposing the hub directly on the LAN/VPN
for the initial seed and keeping the tunnel for daily use.

The client's own accepted message size stays at `MAX_MESSAGE`; it receives snapshots down the same
100 MB-capped path, so the hub's cap is the one that matters. If you add a Cloudflare Worker in
front of the tunnel (Access alone is not a Worker), its WebSocket messages are capped at 32 MiB, so
the hub's cap must stay below that instead.

## Verifying a tunnel

```sh
# what the hub advertises
lightcraft-sync status --data /var/lib/lightcraft-sync | grep public
lightcraft-sync pair qr --data /var/lib/lightcraft-sync | head -1
# expected: lcsync://sync.example.com:443/pair?t=…&fp=…

# Tailscale
tailscale status
tailscale serve status
tailscale cert lightcraft-sync.example.ts.net      # certificate can be issued
curl -vk https://lightcraft-sync.example.ts.net/    # 426/upgrade or a TLS alert from the hub is fine

# Cloudflare
cloudflared tunnel info <name>
curl -vk https://sync.example.com/                  # Cloudflare edge certificate, then the hub's answer
```

Then pair a throwaway client through the published name, not the LAN address. The QR in the log and
the `lcsync://` line must both show the edge hostname.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| Client reports a certificate mismatch after Serve/Funnel/Cloudflare | Edge terminates TLS; enable the public-certificate trust mode and advertise the edge with `LCS_PUBLIC_URL` |
| QR still shows a private LAN address | `LCS_PUBLIC_URL` not set on the **hub** process, or it was set only in the shell running `pair qr` |
| `tailscale serve` fails with "HTTPS is not enabled" | Enable HTTPS certificates for the tailnet in the admin console |
| Funnel reports the port is not allowed | Funnel accepts 443, 8443 and 10000 only; serve Sync on 443 |
| Cloudflare returns 502/526 | Origin unreachable or certificate rejected: use `https://lightcraft-sync:7991` with **No TLS Verify** `noTLSVerify: true` |
| WebSocket closes immediately through Cloudflare | Access is intercepting `sync.example.com`; remove the Access application for that hostname |
| `WebSocket: message too big` / connection reset on a large upload | Lower `LCS_MAX_MESSAGE` below the plan's body cap; see above |
| Admin UI reachable from the internet | Remove the Funnel/ingress for the admin port; keep it tailnet- or Access-protected |
| Hub starts but logs `public URL: none` | No `--public-url` / `LCS_PUBLIC_URL`; pairing QRs will use the LAN address |

## Security notes

- Pair from the LAN or the tailnet when you can. The six-digit PIN is rate-limited and SPAKE2-bound,
  but a QR or PIN exposed on a public Funnel is still a pairing attempt anyone can make.
- Never publish port 7990 (admin UI) or the `admin.sock` socket through a tunnel. The admin UI is
  LAN-trust by design; Access or tailnet ACLs are the outer wall, not a substitute for it.
- Certificate pinning is the strongest option. Use it wherever the client can reach the hub
  directly (LAN, tailnet at `:7991`, TCP passthrough) and use the public-certificate trust mode
  only for edges that must terminate TLS.
- The hub's data directory holds every device secret. Back it up encrypted.
