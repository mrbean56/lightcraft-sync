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
lightcraft-sync serve --data /var/lib/lightcraft-sync --listen 0.0.0.0:7991 --name lightcraft-sync
```

On first start it generates `hub-cert.pem` / `hub-key.pem` (0600) and prints the certificate
fingerprint (SHA-256, hex). The client pins that fingerprint; there is no PKI. Restarting keeps the
certificate, so paired devices keep trusting the hub.

`--listen` should be a LAN or Tailscale address; port 7991 is deliberately not a public web port.
Binding `0.0.0.0` relies on the router/firewall not forwarding 7991. To reach it from outside the
LAN without a port forward, use a Tailscale Serve/Funnel or a Cloudflare Tunnel — see
[`docs/tunnels.md`](../../docs/tunnels.md). A TLS-terminating tunnel needs the client's
public-certificate trust mode; the hub keeps its own certificate either way.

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
```

Every file is replaced by temp + fsync + rename; a record batch is `Ack`ed only after its fsync.

## Pairing

**QR** (10-minute, single-use token):

```sh
lightcraft-sync pair qr --data /var/lib/lightcraft-sync [--host HUB_ADDRESS] [--port PORT]
```

Prints `lcsync://HUB_ADDRESS:7991/pair?t=…&fp=…` as a terminal QR (unicode), and saves
`pair-qr.png` + `pair-qr.svg` in the data directory. Without `--host` the hub's public URL is used
when one is configured (`--public-url`), and otherwise the LAN address is guessed from the routing
table; pass `--host` (and `--port` when the tunnel listens on 443) when that guess is wrong.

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
lightcraft-sync revoke DEVICE --data DIR    # forget a device, close its connections, free the lease
lightcraft-sync gc --data DIR               # remove file blobs no path references (hub stopped)
```

Revoking the lease holder clears the lease; the next `LeaseRequest` gets a fresh epoch.

## systemd

See `lightcraft-sync.service` in this directory. Install as:

```sh
sudo install -m 0755 target/release/lightcraft-sync /usr/local/bin/lightcraft-sync
sudo useradd --system --home /var/lib/lightcraft-sync --shell /usr/sbin/nologin lightcraft
sudo install -d -o lightcraft -g lightcraft -m 0700 /var/lib/lightcraft-sync
sudo install -m 0644 apps/lightcraft-sync/lightcraft-sync.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now lightcraft-sync
journalctl -u lightcraft-sync -f
```

Docker and other install methods are stubbed in the root README.

## Protocol contract for client implementers

`crates/sync-proto/src/lib.rs` is the wire definition. Details the hub implements:

- **After `Paired`** the hub immediately sends `Welcome`, `FileList` and the catch-up
  (`Snapshot` or `Records`) as if the new device had sent `Hello` with `have = Position::ZERO`.
  A `Hello` on the same connection is still accepted (idempotent re-attach).
- **Auth proof** is `base64(HMAC-SHA256(device_secret, nonce))`, nonce from `Challenge` (base64).
  Helper: `lightcraft_sync_proto::device_proof`.
- **Pairing MACs**: `base64(HMAC-SHA256(spake_key, "confirm-hub"‖fp_raw))` from the hub,
  `"confirm-client"‖fp_raw` from the client, where `fp_raw` is the raw 32-byte SHA-256 of the hub
  certificate DER (helpers `pair_mac`, `pin_verification_code`).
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

`cargo test -p lightcraft-sync` runs unit tests (QR/PNG, protocol) and `tests/it/main.rs`: an
in-process hub with a TLS client that pins the certificate, covering QR and PIN pairing (including
wrong PIN and the attempt limit), auth failure, lease grant/deny/renew/expiry + lock delay, idle and
prompt handover, force-take with `LeaseLost`/`StaleEpoch`, fan-out to two replicas, catch-up,
snapshot fallback, resumable file transfer, hub restart, and the admin socket.

## Notes

- The per-device secret is an HMAC key, so it is stored as a key (base64) in `devices.json`, not
  hashed; the file and its directory are 0600/0700. Revoking a device invalidates it immediately.
- Back up the data directory: it is the hub’s full replica (records, latest snapshot, files).
- The hub assumes one library. A client from another library would diverge; the rolling checksum
  turns that into a snapshot, and the holder is the only writer.
