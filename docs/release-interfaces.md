# Release interfaces

Names that more than one piece of the 0.22.0-sync.1 release has to agree on. Each piece appends its
own section; the assembler reconciles them into `docs/configuration.md`.

## Hub web UI + admin auth

The admin UI is a second listener on the hub process, separate from the sync WebSocket listener. It
is plain HTTP and never speaks the sync protocol.

- **Config key** (library): `lightcraft_sync::Config::admin: Option<AdminConfig>` with `listen`,
  `secure_cookies`, `session_ttl`, `gc_grace`, `initial_password`. `None` disables the UI.
- **Default**: `127.0.0.1:7990` in the `lightcraft-sync serve` command; the library default is an
  ephemeral loopback port so tests and embedders do not fight over 7990.
- **Environment**: `LCS_ADMIN_LISTEN` (an address or `off`), `LCS_ADMIN_SECURE_COOKIES`
  (`1`/`true`/`yes`/`on`), `LCS_ADMIN_PASSWORD` (read only on first run, while `admin.json` does not
  exist).
- **CLI**: `--admin-listen ADDR|off`, `--admin-secure-cookies`. The setup token is printed on stdout
  and in the log at first start.
- **Files**: `admin.json` (0600) in the hub data directory holds the administrator password hash and
  the optional TOTP secret. Sessions, the pending setup token and the TOTP enrollment secret are in
  memory only.
- **Reverse proxy / tunnel**: forward the original `Host` header — the pairing page builds the
  `lcsync://` URI (sync port, certificate fingerprint) from it — and start the hub with
  `--admin-secure-cookies` when the browser reaches it over HTTPS. The UI sets no HSTS of its own;
  it is plain HTTP unless a proxy fronts it, so 7990 must not be published directly.
- **Packaging**: the `serve` command binds 7990 by default; a unit that must not expose it can pass
  `--admin-listen off`, and one that publishes it behind a proxy should use `--admin-secure-cookies`.
- **No new wire messages**: the UI calls `HubState::admin_simple` (`status`, `devices`, `revoke`,
  `rename`, `lease-release`, `pair-qr`) and `HubState::start_pin`, exactly like the admin unix
  socket. Revoking cuts a device off at the protocol level through the existing revoke path.

# Release interfaces between pieces

Each piece of the first public release is prepared separately. This page records the small
interfaces pieces define for each other, so the assembler can reconcile them. Append your own
section; do not rewrite another piece's.

## Public-certificate trust mode (reverse proxy / tunnel)

Piece: trust mode for reverse proxies and tunnels (branch `phase2/public-cert`).

### Hub flags and config keys

`lightcraft-sync serve` accepts, next to `--data`, `--listen` and `--name`:

| Flag | Values | Default | Meaning |
|---|---|---|---|
| `--tls` | `self-signed`, `none` (also accepted: `none-behind-proxy`) | `self-signed` | `none` serves plain WebSocket (no TLS) for a proxy that terminates TLS in front. The hub still creates `hub-cert.pem`/`hub-key.pem`: they are its identity for pairing. |
| `--ws-path` | a path starting with `/` | `/sync` | The one WebSocket path the hub accepts. Any other path is refused with HTTP 404 at the upgrade. |
| `--pair-trust` | `pinned`, `webpki` | `pinned` | What `pair qr` links tell devices to check: the hub's own certificate (pinned) or the hostname's public certificate (webpki). |

The same three are fields on `lightcraft_sync::Config` (`tls: TlsMode`, `ws_path: String`,
`pair_trust: TrustMode`), for packaging that starts the hub in-process or writes a config file.
`TlsMode` is `lightcraft_sync::TlsMode`; `TrustMode` is `lightcraft_sync_proto::TrustMode`
(re-exported by `lightcraft_sync_client`). `lightcraft-sync status` reports them as `tls`,
`ws_path` and `pair_trust`.

A Docker/packaging piece that wants a proxy template only needs: listen on a private/loopback
address with `--tls none`, forward `wss://<public host><path>` to `ws://<container>:7991<path>`,
and create pairing links with `--pair-trust webpki --ws-path <path>`.

### Pairing links

Canonical form, carried in the QR code and pasted into the desktop or phone app:

```
lcsync://HOST[:PORT]/pair?t=TOKEN[&fp=FINGERPRINT][&trust=webpki][&p=PATH]
```

- Pinned mode: `fp` is required (64 lowercase hex), `trust` is omitted, `PATH` is omitted when it is
  `/sync`. Exactly the old `lcsync://host:port/pair?t=…&fp=…` shape, so old links and apps still work.
- WebPKI mode: `trust=webpki`, no `fp`; `p=` carries the WebSocket path when it is not `/sync`.
- A missing port is 443 for `trust=webpki` and 7991 for a pinned link (the hub always writes one).
- Parser: `lightcraft_sync_proto::PairLink::parse` / `.to_url()`.

`lightcraft-sync pair qr --host HUB [--port PUBLIC_PORT]`: `--port` is new; it defaults to the hub's
listen port and should be 443 (or the tunnel's port) behind a proxy.

### Client API (for the desktop and phone pieces)

- `lightcraft_sync_client::PairedCredentials` gains `path: String` (empty means `/sync`) and
  `trust: TrustMode`. Both are `#[serde(default)]`: `credentials.json` files written before this
  change read as `path: ""`, `trust: pinned`, and keep working.
- `pair_qr(url)` / `pair_qr_as(url, …)` take the new link and honour its mode and path.
- `pair_pin(host, port, pin, expected_fp)` and `pair_pin_as` are unchanged (pinned behaviour).
  `pair_pin_trust(host, port, path, pin, trust, expected_fp, name, kind)` is the WebPKI/path form.
- Android FFI: `MobileSession::sync_pair_pin_trust(host, port, path, pin, trust, expected_fp)` and
  `sync_pair_link(link, name)` next to the existing `sync_pair_pin`.
- `HubMsg::PairPin` gains `id: Option<String>` (the hub certificate hash, lowercase hex). A WebPKI
  client checks the SPAKE2 MAC and the verification code against it, since the certificate it sees
  belongs to the proxy. Old clients ignore the field.

### Files and paths

- Hub data directory: unchanged names. `hub-cert.pem` / `hub-key.pem` are still created in
  `--tls none` mode (identity for pairing), so a hub can switch modes without re-pairing devices.
- Device credentials: `<library>/.sync/credentials.json`, same file, two new optional keys
  (`path`, `trust`).
- Security model and threat model: `docs/security-model.md`.

### What other pieces must not assume

- The hub does not serve any other WebSocket path; the proxy must forward the configured one
  verbatim (path and query are not rewritten by the hub).
- `--tls none` must be paired with a private/loopback `--listen`; the hub only warns, it does not
  enforce. Packaging/templates should render `--listen 127.0.0.1:7991` for proxy setups.
- WebPKI mode needs a publicly trusted certificate for the hostname (Cloudflare Tunnel, Tailscale
  Serve/Funnel, or a Let's Encrypt certificate on the operator's proxy). A private CA is not
  trusted: use pinned mode on the LAN, or a public certificate.

## Public-certificate trust mode (reverse proxy / tunnel)

Piece: trust mode for reverse proxies and tunnels (branch `phase2/public-cert`).

### Hub flags and config keys

`lightcraft-sync serve` accepts, next to `--data`, `--listen` and `--name`:

| Flag | Values | Default | Meaning |
|---|---|---|---|
| `--tls` | `self-signed`, `none` (also accepted: `none-behind-proxy`) | `self-signed` | `none` serves plain WebSocket (no TLS) for a proxy that terminates TLS in front. The hub still creates `hub-cert.pem`/`hub-key.pem`: they are its identity for pairing. |
| `--ws-path` | a path starting with `/` | `/sync` | The one WebSocket path the hub accepts. Any other path is refused with HTTP 404 at the upgrade. |
| `--pair-trust` | `pinned`, `webpki` | `pinned` | What `pair qr` links tell devices to check: the hub's own certificate (pinned) or the hostname's public certificate (webpki). |

The same three are fields on `lightcraft_sync::Config` (`tls: TlsMode`, `ws_path: String`,
`pair_trust: TrustMode`), for packaging that starts the hub in-process or writes a config file.
`TlsMode` is `lightcraft_sync::TlsMode`; `TrustMode` is `lightcraft_sync_proto::TrustMode`
(re-exported by `lightcraft_sync_client`). `lightcraft-sync status` reports them as `tls`,
`ws_path` and `pair_trust`.

A Docker/packaging piece that wants a proxy template only needs: listen on a private/loopback
address with `--tls none`, forward `wss://<public host><path>` to `ws://<container>:7991<path>`,
and create pairing links with `--pair-trust webpki --ws-path <path>`.

### Pairing links

Canonical form, carried in the QR code and pasted into the desktop or phone app:

```
lcsync://HOST[:PORT]/pair?t=TOKEN[&fp=FINGERPRINT][&trust=webpki][&p=PATH]
```

- Pinned mode: `fp` is required (64 lowercase hex), `trust` is omitted, `PATH` is omitted when it is
  `/sync`. Exactly the old `lcsync://host:port/pair?t=…&fp=…` shape, so old links and apps still work.
- WebPKI mode: `trust=webpki`, no `fp`; `p=` carries the WebSocket path when it is not `/sync`.
- A missing port is 443 for `trust=webpki` and 7991 for a pinned link (the hub always writes one).
- Parser: `lightcraft_sync_proto::PairLink::parse` / `.to_url()`.

`lightcraft-sync pair qr --host HUB [--port PUBLIC_PORT]`: `--port` is new; it defaults to the hub's
listen port and should be 443 (or the tunnel's port) behind a proxy.

### Client API (for the desktop and phone pieces)

- `lightcraft_sync_client::PairedCredentials` gains `path: String` (empty means `/sync`) and
  `trust: TrustMode`. Both are `#[serde(default)]`: `credentials.json` files written before this
  change read as `path: ""`, `trust: pinned`, and keep working.
- `pair_qr(url)` / `pair_qr_as(url, …)` take the new link and honour its mode and path.
- `pair_pin(host, port, pin, expected_fp)` and `pair_pin_as` are unchanged (pinned behaviour).
  `pair_pin_trust(host, port, path, pin, trust, expected_fp, name, kind)` is the WebPKI/path form.
- Android FFI: `MobileSession::sync_pair_pin_trust(host, port, path, pin, trust, expected_fp)` and
  `sync_pair_link(link, name)` next to the existing `sync_pair_pin`.
- `HubMsg::PairPin` gains `id: Option<String>` (the hub certificate hash, lowercase hex). A WebPKI
  client checks the SPAKE2 MAC and the verification code against it, since the certificate it sees
  belongs to the proxy. Old clients ignore the field.

### Files and paths

- Hub data directory: unchanged names. `hub-cert.pem` / `hub-key.pem` are still created in
  `--tls none` mode (identity for pairing), so a hub can switch modes without re-pairing devices.
- Device credentials: `<library>/.sync/credentials.json`, same file, two new optional keys
  (`path`, `trust`).
- Security model and threat model: `docs/security-model.md`.

### What other pieces must not assume

- The hub does not serve any other WebSocket path; the proxy must forward the configured one
  verbatim (path and query are not rewritten by the hub).
- `--tls none` must be paired with a private/loopback `--listen`; the hub only warns, it does not
  enforce. Packaging/templates should render `--listen 127.0.0.1:7991` for proxy setups.
- WebPKI mode needs a publicly trusted certificate for the hostname (Cloudflare Tunnel, Tailscale
  Serve/Funnel, or a Let's Encrypt certificate on the operator's proxy). A private CA is not
  trusted: use pinned mode on the LAN, or a public certificate.
