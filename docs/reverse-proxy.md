# Running the hub behind a reverse proxy

The hub is one WebSocket listener (port 7991, TLS by default) plus an admin UI listener (port 7990,
plain HTTP, added with the hub web UI). Both can sit behind nginx, Caddy or Traefik, but the sync port
needs three things that a default web-proxy config does not give it:

- **WebSocket upgrade** passed through, both headers and the connection itself.
- **No short idle timeout.** Clients ping every 20 s and treat 60 s of silence as a dead link; a
  proxy that closes after 60 s will look like a flaky link rather than a disconnected one.
- **Message size.** A snapshot is one WebSocket message, up to 256 MiB (`MAX_MESSAGE` in
  `crates/sync-proto`). Websocket frames are not HTTP request bodies, so the body limit is only a
  safety net — but if it is small, an upload or a future plain-HTTP endpoint fails with an
  unhelpful 413.

## First: does the proxy terminate TLS?

Clients normally **pin the hub's certificate** (`hub-cert.pem`, SHA-256 fingerprint printed at first
start and in `lightcraft-sync status`). Two workable topologies:

| | A. Proxy terminates TLS | B. Proxy passes TLS through (default) |
|---|---|---|
| Public certificate | the proxy's (Let's Encrypt etc.) | the hub's self-signed one, unchanged |
| Hub setting | `serve --tls none --pair-trust webpki` on a loopback or private address (optionally `--public-url`) | nothing; TLS and pinning as shipped |
| Proxy layer | HTTP: upgrade headers, timeouts, body size | TCP: SNI routing, no HTTP knowledge |
| Pairing | `pair qr --host <name> --port 443` (or none: `--public-url` supplies both), or `pair pin` | `pair pin`, or `pair qr --host <name>` |
| Admin UI | HTTP proxy to 7990, separate LAN-only vhost | same, and nothing else changes |

Mode B keeps pinning end to end, so the fingerprint on the hub and in the app still match. Mode A is
what most people want behind Caddy or a tunnel: the proxy owns the certificate and renewal, the hub
speaks plain WebSocket where only the proxy can reach it, and clients check the proxy's public
certificate (`--pair-trust webpki`) instead of pinning the hub's.

The configs below show mode A. Mode B is at the end; it cannot share port 443 with an
HTTP-terminating vhost, because nginx cannot both read and forward the same TLS stream.

## Ports and paths

| Port | Protocol | What |
|------|----------|------|
| 7991 | WebSocket over TLS, or plain with `--tls none` | clients; the one that is proxied |
| 7990 | HTTP | admin UI and API; loopback on a container host, LAN only elsewhere |

With TLS on (the default), the hub's certificate lives in the data directory (`hub-cert.pem`,
`hub-key.pem`) and never needs to leave it. With `--tls none` the hub has none: keep that listener on
a loopback or private address, because the proxy is then the only thing standing between clients and
a plain socket.

In a container the admin UI is published on the host loopback by default, so the proxy has to run on
the same host. A proxy on another machine needs `LCS_ADMIN_PORT` published on a LAN address instead
(the sync port has no such problem: it is published normally).

## nginx

Two server blocks, one name each. `map` goes in the `http` block.

Start the hub so the proxy, not the internet, owns TLS:
`lightcraft-sync serve --data … --listen 127.0.0.1:7991 --tls none` (in a container, bind
`0.0.0.0:7991` and publish it on the host loopback).

```nginx
# /etc/nginx/conf.d/lightcraft-websocket.conf  (http context)
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

# /etc/nginx/sites-available/lightcraft-sync
server {
    listen 443 ssl;
    server_name sync.example.com;

    ssl_certificate     /etc/letsencrypt/live/sync.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/sync.example.com/privkey.pem;

    # Snapshots arrive as single WebSocket messages up to 256 MiB; frames are not bodies, but keep
    # this unlimited so no future plain-HTTP upload surprises you with a 413.
    client_max_body_size 0;

    location / {
        proxy_pass http://203.0.113.10:7991;   # the hub with --tls none, plain WebSocket
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # Well above the clients' 60 s dead-link threshold.
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_buffering off;
    }
}

server {
    listen 443 ssl;
    server_name lightcraft-admin.example.com;

    ssl_certificate     /etc/letsencrypt/live/lightcraft-admin.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/lightcraft-admin.example.com/privkey.pem;

    location / {
        # Admin UI is LAN only by default. Replace this documentation range with your own subnet.
        allow 203.0.113.0/24;
        deny all;

        proxy_pass http://203.0.113.10:7990;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 300s;
    }
}
```

`proxy_buffering off` matters: with buffering on, nginx holds chunks until its buffer fills, which
turns a live edit stream into bursts. Do not add `proxy_cache` to these locations.

## Caddy

Caddy adds the upgrade headers itself and does not limit body size by default; the timeouts and the
TLS skip are what needs saying.

```caddyfile
sync.example.com {
	reverse_proxy http://203.0.113.10:7991 {
		transport http {
			read_timeout 1h
			write_timeout 1h
		}
		flush_interval -1
	}
}

lightcraft-admin.example.com {
	@lan remote_ip 203.0.113.0/24 # replace with your LAN; documentation range
	handle @lan {
		reverse_proxy http://203.0.113.10:7990
	}
	handle {
		respond "not available" 403
	}
}
```

`flush_interval -1` disables the response buffer, same reason as nginx's `proxy_buffering off`. The
`remote_ip` matcher sees the client address; behind another proxy in front of Caddy, set
`trusted_proxies` so it sees the real one instead of that proxy.

## Traefik

File-provider dynamic configuration (v2 and v3). The static side needs the entrypoint and the file
provider only. As in mode A, the hub runs with `--tls none` on a private address.

```yaml
# dynamic.yml
http:
  routers:
    lightcraft:
      rule: Host(`sync.example.com`)
      entryPoints: [websecure]
      service: lightcraft
      tls:
        certResolver: le
    lightcraft-admin:
      rule: Host(`lightcraft-admin.example.com`)
      entryPoints: [websecure]
      service: lightcraft-admin
      middlewares: [lan-only]
      tls:
        certResolver: le

  services:
    lightcraft:
      loadBalancer:
        servers:
          - url: http://203.0.113.10:7991     # the hub with --tls none
    lightcraft-admin:
      loadBalancer:
        servers:
          - url: http://203.0.113.10:7990

  middlewares:
    lan-only:
      ipAllowList:
        sourceRange:
          - 203.0.113.0/24          # replace with your LAN; documentation range
```

Traefik forwards the upgrade automatically; its timeouts are entrypoint-wide, so disable the ones
that would cut an idle socket (static configuration):

```yaml
# traefik.yml (static)
entryPoints:
  websecure:
    address: ":443"
    transport:
      respondingTimeouts:
        readTimeout: 0        # no read timeout; the hub's own ping detects dead links
        idleTimeout: 0
```

If you prefer labels on the hub container instead of a file, the same four pieces are
`traefik.http.routers….tls.certresolver`, `…middlewares`, the `loadbalancer.server.url` with
`serversTransport`, and `traefik.http.middlewares.lan-only.ipallowlist.sourcerange`.

## Mode B: pass TLS through (pinning stays end to end)

This is the shipped behaviour: the hub serves TLS with its own certificate (`--tls self-signed`, the
default) and clients pin the fingerprint. Forward the TCP stream and route by SNI; the proxy does not
need the certificate (and must not replace it). nginx' `stream` module does this without extra packages:

```nginx
# nginx.conf: stream { include /etc/nginx/stream.d/*.conf; }
# /etc/nginx/stream.d/lightcraft.conf
server {
    listen 443;                     # needs its own address if an HTTP vhost also uses 443
    ssl_preread on;
    proxy_pass 203.0.113.10:7991;
    proxy_timeout 1h;
}
```

`proxy_timeout` replaces the HTTP read timeout here. Caddy needs `caddy-l4` for the same thing;
Traefik uses a TCP router:

```yaml
tcp:
  routers:
    lightcraft:
      rule: HostSNI(`sync.example.com`)
      entryPoints: [websecure]
      service: lightcraft
      tls:
        passthrough: true
  services:
    lightcraft:
      loadBalancer:
        servers:
          - address: 203.0.113.10:7991
```

The admin UI is a separate HTTP vhost in both modes; it has no pinning to preserve.

## Pairing with a public name

The QR pairing URL is `lcsync://HOST:PORT/pair?…`. `--host` sets the name and `--port` the port in
that URL, so a proxy on 443 gets a URL that works from outside. In mode A the hub runs with
`--pair-trust webpki`, so the link carries `trust=webpki` and the device checks the proxy's public
certificate instead of pinning the hub's; `--public-url https://sync.example.com` supplies the host
and port for every `pair qr` and for the admin UI's pairing page.

```sh
# Mode A, behind the proxy on 443 (the hub has --pair-trust webpki set)
lightcraft-sync pair qr --data /var/lib/lightcraft-sync \
    --host sync.example.com --port 443

# Either mode, no URL at all: the device connects to the name and port the user types
lightcraft-sync pair pin --data /var/lib/lightcraft-sync
```

In a container the commands run inside it:
`docker exec -it lightcraft-sync lightcraft-sync pair pin --data /data`.
Without `--host` the hub uses its `LCS_PUBLIC_URL` when one is set, and otherwise guesses its LAN
address (right only for LAN-only setups).

## Checking it works

Run these from outside the LAN, replacing names and addresses:

```sh
# 1. The upgrade reaches the hub: 101 is a real handshake, 400 from the hub's WebSocket library
#    also proves the request arrived (it rejects this fake key/version pair after the upgrade).
curl -sk --http1.1 -o /dev/null -w '%{http_code}\n' \
  -H 'Connection: Upgrade' -H 'Upgrade: websocket' \
  -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' \
  https://sync.example.com/

# 2. Idle survival: pair a device, leave it for two minutes, then edit on the other device. A drop
#    after ~60 s means the read timeout is still the default.

# 3. Big upload: import a folder with one large raw on the lease holder and watch /data fill. A 413
#    in the proxy log means client_max_body_size (nginx) is set.

# 4. Fingerprint, mode B only: must equal `lightcraft-sync status` on the hub.
openssl s_client -connect sync.example.com:443 -servername sync.example.com </dev/null 2>/dev/null \
  | openssl x509 -noout -fingerprint -sha256
```

In mode A the certificate in step 4 is the proxy's, which is expected — the hub was told to accept a
public certificate. If a device still refuses to connect, its stored trust is a pin: remove the
pairing and pair it again against the new name.

## Notes

- The sync port is not a web port: do not serve it from the same name as the admin UI, and do not
  put a cache, WAF or compression layer in front of it. Compression will corrupt nothing but will
  waste CPU on already-compressed media chunks.
- Keep `client_max_body_size`/body limits at or above one snapshot (256 MiB) even though websocket
  frames bypass them; a limit that is lower only fails later, on the first non-WebSocket request.
- Pair from the LAN or through the proxy, never by exposing `admin.sock` — it is a Unix socket in the
  data directory, not a network service.
