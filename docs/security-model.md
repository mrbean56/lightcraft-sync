# LightCraft Sync security model

This page states what protects a synced library, in both TLS trust modes, and what it does not.
The short version: **the devices are the security boundary, not the transport.** The hub's
certificate decides who the *client* is talking to; the pairing and the per-device HMAC secret
decide who may *use* the library.

## Assets and trust

- The library: originals, previews, the catalog and its record log. All of it is the user's private
  data.
- The hub's data directory: the record log, the snapshot, the file store, and `devices.json` with
  each device's HMAC secret. It is the hub's full replica, so it should be protected like the
  library itself (0600/0700, backed up, not world-readable).
- Each device's `.sync/credentials.json`: the hub address, the trust mode, the device id and the
  device secret (0600 on disk; the phone stores it in its app-private storage).

The hub is assumed to be operated by the person whose library it is (a home server, a NAS, a small
VM). Anyone who controls the hub controls the library.

## Two TLS trust modes

| Mode | What the client checks | Typical setup |
|---|---|---|
| `pinned` (default) | The SHA-256 of the hub's self-signed certificate, taken from the pairing link | Hub and devices on the same LAN or Tailscale network, direct connection to the hub port |
| `webpki` | That the server's certificate chains to the public WebPKI roots for the hostname (Mozilla root set, `webpki-roots`) | Hub behind Cloudflare Tunnel, Tailscale Serve/Funnel, or nginx/Caddy/Traefik terminating TLS |

The mode, the hostname, the port and the WebSocket path travel in the pairing link
(`lcsync://HOST[:PORT]/pair?t=TOKEN[&fp=HEX][&trust=webpki][&p=PATH]`) and are stored with the
credentials. A connection never silently downgrades: a `pinned` credential with no fingerprint is an
error, not "trust anything", and a `webpki` credential refuses a self-signed hub certificate.

`pinned` mode needs no PKI and no public name, and a proxy cannot read the session because it cannot
terminate TLS without being detected (the certificate would not hash to the pin).

## Device authentication (both modes)

1. **Pairing** is the only way a device gets in.
   - **QR**: a single-use token, valid 10 minutes, carried by the QR code or link. Whoever holds the
     token can pair, so it is a bearer secret: show it only to the device being paired.
   - **PIN**: 6 digits, 2 minutes, 5 attempts in total, over SPAKE2. SPAKE2 means an eavesdropper
     gets at most one PIN guess per connection and learns nothing offline. Both screens show the
     same 8-hex-digit verification code, computed from the SPAKE2 transcript and the hub's identity
     hash, so a relayed exchange is visible to the person comparing them.
2. **Every connection** starts with the hub's `Challenge` (a random nonce) and the device answers
   with `HMAC-SHA256(device_secret, nonce)`. The secret is 32 random bytes, created at pairing,
   stored only on the device and (as the HMAC key) in the hub's `devices.json`. Nothing else is
   accepted: an unauthenticated connection may send `Ping` and nothing else; `Hello` with a wrong
   proof, a `LeaseRequest`, a `SnapshotWant`, a file upload or a record batch all get
   `Error(BadProof)`.
3. **Revocation** (`lightcraft-sync revoke DEVICE`) deletes the secret and closes that device's
   connections, including a lease it held. A revoked device cannot reconnect without pairing again.

This is why a hub in `--tls none` mode is not an open library: the transport is plain, but every
frame that touches the library still requires a paired device's key. The integration test
`a_plain_hub_serves_nothing_without_a_paired_device_key` asserts exactly that, including that
knowing a paired device's id is not enough.

## What each mode protects against

**`pinned` mode**

- Passive network eavesdropping: TLS.
- An impostor hub (wrong certificate, wrong DNS, ARP spoofing, a hostile Wi-Fi): the pin fails.
- An active relay/ MITM that terminates TLS: the certificate hash differs, so the connection fails;
  during PIN pairing the verification code would also differ between the two screens.
- Brute-forcing the PIN: SPAKE2 plus the 5-attempt cap.

**`webpki` mode**

- Someone without a certificate for the hostname cannot impersonate the hub (the public roots do not
  vouch for them).
- Brute-forcing the PIN: as above. The hub's pairing MAC is checked against the hub identity hash
  the hub sends (`PairPin.id`), because the certificate on the wire belongs to the proxy, not the
  hub.

**What `webpki` mode does not protect:** the TLS-terminating proxy (Cloudflare, Tailscale, the
operator's nginx/Caddy) sees the session in plaintext between itself and the hub — the pairing
exchange and the record stream. That is the point of the mode: the proxy is trusted infrastructure,
like the hub. A compromised proxy can read the library's traffic and could forge the hub to a
device (but still could not use the library without a device secret, and could not read the device
secret of an already-paired device unless it also impersonated the hub during pairing — which the
PIN verification code, or the QR token's secrecy, is there to catch).

In `webpki` mode the proxy must therefore be the operator's own, and the hub must listen on a
loopback or private address (`--listen 127.0.0.1:7991` or a LAN/Tailscale address), never on a
public port. The hub logs a warning when `--tls none` is combined with a non-private listen address.

## Other properties

- The hub stores record lines and snapshots opaquely: it never parses ops, so a malicious record
  cannot make the hub execute anything. Devices apply them to their own catalog, which is the same
  trust boundary as opening a local catalog file.
- File content is addressed by its SHA-256 and verified before it enters the store or a replica;
  a hub or proxy cannot substitute different bytes under the same hash.
- The lease is a coordination mechanism (one writer at a time), not an authorization mechanism: a
  device that holds it is still a paired device. Epochs are fencing tokens against a stale writer.
- The admin socket (`admin.sock`) is a 0600 Unix socket in the hub's data directory: local access
  only, and it is how `pair qr`, `pair pin`, `devices`, `revoke` and `status` work.
- Nothing here protects against a compromised device, a stolen unlocked phone, or an operator who
  gives the library away. Pairing secrets and the hub's data directory are the crown jewels.

## Limits worth knowing

- The QR token is a bearer credential for 10 minutes: anyone who photographs the screen can pair.
  Pair when the screen is not visible to others, or use the PIN.
- The phone keeps the device secret in app-private storage, not the Android Keystore, in this
  release.
- A `webpki` hub has no channel binding between the TLS session and the pairing exchange: the hub
  cannot see the proxy's certificate, so the verification code binds the hub's identity hash
  instead. Relaying a PIN pairing therefore does not change the code — but the relay still cannot
  learn the PIN guess or the resulting device secret beyond what the proxy already sees.
- Plain `--tls none` transport means a network observer between the proxy and the hub reads the
  session. Keep that leg on loopback or a private network.
