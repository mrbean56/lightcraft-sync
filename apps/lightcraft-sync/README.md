# lightcraft-sync — the sync hub

Headless hub for LightCraft Sync's single-writer live replication. One instance runs beside the
library (a home server, a NAS, a small VM). It owns:

- the **lease** (which device may write) with epochs as fencing tokens;
- the **record log** — every portable `catalog.log` line the holder appends, fsynced before it is
  acknowledged, fanned out to every other connected device;
- the latest **snapshot** (`catalog.snap` + its position) for catch-up and compaction;
- a **content-addressed file store** for originals and previews, resumable by offset;
- the list of **paired devices**, each with its own HMAC secret.

The hub never parses ops: record lines and snapshots are stored opaquely.

## Build

```sh
cargo build --release -p lightcraft-sync
# binary: target/release/lightcraft-sync
```

## Run

```sh
LCS_DATA=/var/lib/lightcraft-sync lightcraft-sync serve --listen 0.0.0.0:7991 --name lightcraft-sync
```

`--data`/`LCS_DATA`, `--listen`/`LCS_LISTEN` and `--name`/`LCS_NAME` set the same three values; a
flag wins over the environment. Every other `serve` flag works the same way — the full table is
[`docs/configuration.md`](../../docs/configuration.md).

On first start the hub generates `hub-cert.pem` / `hub-key.pem`
(0600) and prints the certificate fingerprint (SHA-256, hex). The client pins that fingerprint;
there is no PKI. Restarting keeps the certificate, so paired devices keep trusting the hub.

`--listen` should be a LAN or Tailscale address; port 7991 is deliberately not a public web port.
Binding `0.0.0.0` relies on the router/firewall not forwarding 7991. To reach it from outside the
LAN without a port forward, use a Tailscale Serve/Funnel or a Cloudflare Tunnel — see
[`docs/tunnels.md`](../../docs/tunnels.md).

### Behind a reverse proxy or tunnel

A hub that is reached through Cloudflare Tunnel, Tailscale Serve/Funnel, or nginx/Caddy/Traefik can
let the proxy terminate TLS and listen plain WebSocket on a loopback or private address:

```sh
lightcraft-sync serve --data /var/lib/lightcraft-sync \
    --listen 127.0.0.1:7991 --tls none --ws-path /sync --pair-trust webpki
lightcraft-sync pair qr --data /var/lib/lightcraft-sync --host hub.example.com --port 443
```

- `--tls none` serves plain WebSocket; the proxy answers `wss://hub.example.com/sync` and forwards to
  `ws://127.0.0.1:7991/sync`. Do not expose that port.
- `--pair-trust webpki` makes pairing links carry `trust=webpki` instead of a fingerprint: devices
  check the hostname's public certificate (Cloudflare's, Tailscale's, or a Let's Encrypt one) against
  the WebPKI roots instead of pinning the hub's own certificate.
- `--ws-path` is the one path the hub accepts (404 otherwise), so a proxy can route just that.
  Pairing links carry it (`&p=/sync`) when it is not the default.
- The hub still creates `hub-cert.pem`/`hub-key.pem` and keeps that identity across restarts: it is
  what PIN pairing binds, so switching modes needs no re-pairing.

Devices are authenticated the same way in both modes: pairing plus the per-device HMAC secret. A
plain hub is not an open library — see `docs/security-model.md` for the threat model and what the
proxy can and cannot see.

A private certificate authority is not trusted in `webpki` mode (the public roots are); on a LAN,
keep the default pinned mode instead.

### Public URL and message size

```sh
lightcraft-sync serve --data DIR --public-url https://sync.example.com --max-message 95MiB
# same as: LCS_PUBLIC_URL=… LCS_MAX_MESSAGE=95MiB
```

- `--public-url` makes a pairing QR advertise that host and port instead of the LAN guess. Without
  it, `pair qr` uses the address of the interface it sees. `--host` / `--port` on `pair qr` still
  override it, and `status` shows it.
- `--max-message` caps the largest accepted WebSocket message (default 256 MiB). Behind Cloudflare's
  free plan, keep it under the 100 MB request-body cap; file data already travels in 1 MiB chunks.


### Data directory

```
hub-cert.pem, hub-key.pem      TLS identity (0600; the fingerprint is its SHA-256)
devices.json                   paired devices: id, name, kind, HMAC secret (0600 file), last seen, position
state.json                     last granted epoch and the current/persisted lease
records.log                    append-only portable records, one JSON per line, fsynced per batch
snapshot.meta, catalog.snap    latest snapshot and its position
index.json                     library path -> {sha256, size}, as announced by the holder
files/ab/cd/<sha256>           file content (two-level directories)
files/tmp/<sha256>             partial uploads, resumed after a reconnect
admin.sock                     0600 unix socket for the CLI
admin.json                     0600 administrator password hash and optional TOTP secret
```

Every file is replaced by temp + fsync + rename; a record batch is `Ack`ed only after its fsync.

## Admin web UI

`serve` also runs a small server-rendered HTTP admin interface, by default on `127.0.0.1:7990`
(next to the sync listener on 7991):

```sh
lightcraft-sync serve --data /var/lib/lightcraft-sync --listen 0.0.0.0:7991 \
    --admin-listen 0.0.0.0:7990
```

Pages: **dashboard** (head position, index and blob counts, storage used, lease holder, devices
online), **pairing** (a QR code for the real `lcsync://` URI, and a 6-digit SPAKE2 PIN with the
verification code), **devices** (list, rename, revoke), **lease** (show, force-release), **storage**
(usage and an online clean-up), **logs** (recent hub log lines, newest first), **settings** (read-only
effective configuration) and **account** (password change, TOTP enrollment). Everything is plain
HTML with a little inline CSS/JS — no node build step, no external asset.

**Authentication.** There is one administrator account. Its password is hashed with argon2id in
`admin.json` (0600); sessions live in memory and survive as an `HttpOnly`, `SameSite=Strict` cookie
(restarting the hub signs every browser out). Every POST carries a per-session CSRF token; the login
and setup forms use a one-request token cookie as well, and a request whose `Origin` names another
host is refused. Five failed logins from one address in five minutes lock that address for a minute.
TOTP (RFC 6238, SHA-1, 6 digits, 30 s) is optional: Account ▸ Set up two-factor shows the QR code,
and the authenticator code is then required at sign-in.

**First run.** With no account yet, the hub prints a one-time setup token in its log (and on
stdout); open `/setup`, paste it and choose the password. Or set the first password in the
environment before the first start:

```sh
LCS_ADMIN_PASSWORD='…' lightcraft-sync serve --data /var/lib/lightcraft-sync
```

`LCS_ADMIN_PASSWORD` is read only while `admin.json` does not exist; it never changes an existing
account (change that on the Account page).

| Setting | CLI flag | Environment variable |
|---|---|---|
| Admin listener (or `off`) | `--admin-listen 127.0.0.1:7990` | `LCS_ADMIN_LISTEN` |
| `Secure` on the cookies | `--admin-secure-cookies` | `LCS_ADMIN_SECURE_COOKIES=1` |
| First-run password | — | `LCS_ADMIN_PASSWORD` |

From a library, the same settings are `Config::admin: Option<AdminConfig>` (`listen`,
`secure_cookies`, `session_ttl`, `gc_grace`, `initial_password`); `None` disables the UI.

**Revoking is a protocol-level cut.** The Devices page calls the same hub operation as
`lightcraft-sync revoke`: the device's secret is deleted, its live connections receive a final
`Error { BadProof }` and are closed, the file and record streams stop, and a reconnect with the old
secret is refused.

**TLS.** The admin UI is plain HTTP, meant for `127.0.0.1` or a trusted LAN; it does not speak the
sync protocol and needs no certificate. To reach it from outside, put it behind a TLS reverse proxy
or tunnel, forward the client's `Host` (the pairing page builds the `lcsync://` URI from it, using
the sync port or the `LCS_PUBLIC_URL` port when that host matches), and start the hub with
`--admin-secure-cookies`. Never publish 7990
directly. The sync listener keeps its pinned self-signed certificate.

**Online clean-up.** Storage ▸ Run clean-up removes content no index path references any more (a
deleted or moved file's old bits). It is safe while the hub serves: the referenced set is read under
the state lock before and after the directory walk, and a blob written in the last ten minutes is
kept, because a finished upload lands in `files/` a moment before its path reaches the index.
Partial uploads in `files/tmp` are never touched. The `gc` subcommand remains for a stopped hub.

## Pairing

**QR** (10-minute, single-use token):

```sh
lightcraft-sync pair qr --data /var/lib/lightcraft-sync [--host HUB_ADDRESS] [--port PORT]
```

Prints `lcsync://HUB_ADDRESS:7991/pair?t=…&fp=…` as a terminal QR (unicode), and saves
`pair-qr.png` + `pair-qr.svg` in the data directory. Without `--host` the hub's public URL is used
when one is configured (`--public-url`), and otherwise the LAN address is guessed from the routing
table; pass `--host` when that guess is wrong. Behind a proxy, pass the public hostname and
`--port 443`; with `--pair-trust webpki` the link is `lcsync://HOST:443/pair?t=…&trust=webpki`
(no fingerprint).

**PIN** (6 digits, 2 minutes, 5 attempts in total, SPAKE2 so the PIN cannot be brute-forced
offline):

```sh
lightcraft-sync pair pin --data /var/lib/lightcraft-sync
PIN: 123456
…
Paired "phone" (d3f…)
Verification code: 9c1a04be — the device shows the same 8 hex digits.
```

The verification code is the first 8 hex digits of
`sha256(hub certificate SHA-256 ‖ client SPAKE2 message ‖ hub SPAKE2 message)`, where the first
value is the raw 32-byte hash of the certificate DER (the same bytes the TLS pin compares). Comparing
it on both screens proves the exchange was not relayed.

Other commands (they talk to the running hub over `admin.sock`):

```sh
lightcraft-sync devices --data DIR          # devices, online state and position
lightcraft-sync status  --data DIR          # head position, snapshot/log/files, lease, devices
lightcraft-sync health  --data DIR          # exit 0 when the running hub answers
lightcraft-sync revoke DEVICE --data DIR    # forget a device, close its connections, free the lease
lightcraft-sync gc --data DIR               # remove file blobs no path references (hub stopped)
```

Revoking the lease holder clears the lease; the next `LeaseRequest` gets a fresh epoch.

## systemd

`lightcraft-sync.service` in this directory is the hardened unit shipped by the .deb/.rpm (see
`docs/install-hub.md`). Install it by hand as:

```sh
sudo install -m 0755 target/release/lightcraft-sync /usr/bin/lightcraft-sync
sudo useradd --system --home /var/lib/lightcraft-sync --shell /usr/sbin/nologin lightcraft-sync
sudo install -d -o lightcraft-sync -g lightcraft-sync -m 0700 /var/lib/lightcraft-sync
sudo install -m 0644 apps/lightcraft-sync/lightcraft-sync.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now lightcraft-sync
journalctl -u lightcraft-sync -f
```

Overrides (`LCS_LISTEN`, `LCS_NAME`, `LCS_DATA`) go in `/etc/lightcraft-sync/config`. Docker and
native packages are documented in `docs/install-hub.md`.

## Protocol contract for client implementers

`crates/sync-proto/src/lib.rs` is the wire definition. Details the hub implements:

- **After `Paired`** the hub immediately sends `Welcome`, `FileList` and the catch-up
  (`Snapshot` or `Records`) as if the new device had sent `Hello` with `have = Position::ZERO`.
  A `Hello` on the same connection is still accepted (idempotent re-attach).
- **Auth proof** is `base64(HMAC-SHA256(device_secret, nonce))`, nonce from `Challenge` (base64).
  Helper: `lightcraft_sync_proto::device_proof`.
- **Pairing MACs**: `base64(HMAC-SHA256(spake_key, "confirm-hub"‖fp_raw))` from the hub,
  `"confirm-client"‖fp_raw` from the client, where `fp_raw` is the raw 32-byte SHA-256 of the hub
  certificate DER (helpers `pair_mac`, `pin_verification_code`). The hub also sends that hash as
  `PairPin.id` (lowercase hex), because a device behind a TLS-terminating proxy sees the proxy's
  certificate: a `webpki` client checks the MAC and the code against `id`.
- **Pairing link**: `lcsync://HOST[:PORT]/pair?t=TOKEN[&fp=HEX][&trust=webpki][&p=PATH]` — `fp` for a
  pinned hub, `trust=webpki` for a proxy or tunnel, `p` for a non-default WebSocket path
  (`lightcraft_sync_proto::PairLink`).
- **Catch-up**: `have` ahead of the hub, same seq with another checksum, or behind the snapshot’s
  position all get `Snapshot`; otherwise `Records { prev: have, … }`.
- **Records** must carry the current lease epoch and `prev == hub head`; otherwise `StaleEpoch` /
  `PositionMismatch`. `Ack { at }` means the batch is durable.
- **Lease**: epoch increments on every grant. `LeaseRequest` is granted when the lease is free or
  past expiry + lock delay. A **connected** holder is never displaced without its answer: an idle
  one (no record for `IDLE_MS`) gets `HandoverPrompt { auto: true }` and should flush and accept
  without user input; an active one gets `auto: false` (ask the user). The requester gets
  `LeaseDenied` either way. If an automatic prompt is unanswered for 10 s the hub treats the holder
  as unreachable — requests are denied without a new prompt until expiry + lock delay, then grant,
  and `LeaseForce` follows the same delay. A disconnected holder takes the expiry path directly.
  A travel lease has no TTL and can be broken with `LeaseForce`. Every change is broadcast as
  `LeaseState`.
- **Snapshot upload** (`ClientMsg::SnapshotPut { epoch, at, snap }`): `at` must equal the hub
  head. The hub stores the snapshot, drops the log up to `at`, broadcasts `Snapshot`, and `Ack`s.
- **Ping**: a `Ping { t }` is answered with `Pong { t }`; clients ping every 20 s and treat 60 s of
  silence as a dead link.
- **Files**: `FileWant` carries `offset` in both directions (resume; `#[serde(default)]`, so an
  older sender that omits it means 0). The hub asks the holder for a missing file at the offset of
  the partial it already holds; it streams one `FileChunk` per 1 MiB when a client downloads from
  an offset. SHA-256 is verified before a file enters the store. A `Phone` device’s automatic
  `FileList` is previews only (`Previews/…`); it can `FileWant` any original on demand.

## Tests

`cargo test -p lightcraft-sync` runs unit tests (QR/PNG, protocol, argon2/TOTP/base32, the online
clean-up) and `tests/it/main.rs`: an in-process hub with a TLS client that pins the certificate,
covering QR and PIN pairing (including wrong PIN and the attempt limit), auth failure, lease
grant/deny/renew/expiry + lock delay, idle and prompt handover, force-take with
`LeaseLost`/`StaleEpoch`, fan-out to two replicas, catch-up, snapshot fallback, resumable file
transfer, hub restart, the admin socket, web-UI rename/revoke/force-release and online clean-up
against a live store. It also runs a hub in `--tls none` mode behind a local TLS-terminating test
proxy (a test CA, QR and PIN pairing, a lease), checks that the plain transport refuses everything
without a paired device key, and checks that only the configured WebSocket path upgrades.
`tests/webui/main.rs` drives the admin HTTP interface with a one-request HTTP client: first-run
setup token, login and its rate limit, cookie flags, CSRF on every POST, the pages, QR/PIN pairing
and the clean-up button.

## Notes

- The per-device secret is an HMAC key, so it is stored as a key (base64) in `devices.json`, not
  hashed; the file and its directory are 0600/0700. Revoking a device invalidates it immediately.
- Back up the data directory: it is the hub’s full replica (records, latest snapshot, files).
- The hub assumes one library. A client from another library would diverge; the rolling checksum
  turns that into a snapshot, and the holder is the only writer.
