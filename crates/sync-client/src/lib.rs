//! Device-side network client for LightCraft sync — engine-agnostic, synchronous API.
//!
//! The desktop app and the Android app both call this from their UI thread: every command queues
//! work on a dedicated background thread (its own single-threaded tokio runtime, created here) and
//! every notification lands in a queue the app drains each frame with
//! [`SyncClient::poll_events`]. No async type appears in the public surface.
//!
//! # Pairing
//!
//! The hub's TLS endpoint is trusted one of two ways ([`TrustMode`], carried by the pairing link
//! and kept in [`PairedCredentials`]):
//!
//! * **Pinned** (default): the SHA-256 of the hub certificate's DER. A hub is trusted only because
//!   pairing said so; there is no PKI.
//! * **WebPKI**: a normal certificate for the hostname, because a reverse proxy, tunnel or web
//!   server terminates TLS in front of the hub (which listens plain WebSocket on a private port).
//!
//! Two ways in:
//!
//! * **QR** — [`pair_qr`] takes a link ([`PairLink`]): `lcsync://host:port/pair?t=TOKEN&fp=FINGERPRINT`
//!   for a pinned hub, `lcsync://host/pair?t=TOKEN&trust=webpki` behind a proxy (plus `&p=PATH` when
//!   the hub serves another WebSocket path). The token is one-time; the hub answers
//!   [`lightcraft_sync_proto::HubMsg::Paired`] with this device's id and secret.
//! * **PIN** — [`pair_pin`] runs SPAKE2 (symmetric, `Identity::new(b"lightcraft-sync/1")`,
//!   password = the 6-digit PIN bytes) inside the TLS channel, so an eavesdropper that does not
//!   already hold the hub certificate fingerprint gains exactly one PIN guess per connection.
//!   The hub proves itself with `HMAC-SHA256(key, b"confirm-hub" ‖ fp)` and the device answers
//!   `HMAC-SHA256(key, b"confirm-client" ‖ fp)`, where `fp` is the raw 32-byte hub identity hash: the
//!   certificate's in pinned mode, the hash the hub sends in `PairPin` in WebPKI mode (where the
//!   certificate belongs to the proxy). When the caller already knows the fingerprint it is passed
//!   as `expected_fp` and pinned; when not, any certificate is accepted for the TLS handshake and
//!   the SPAKE2 MAC authenticates the hub instead. Both sides then show the same short
//!   **verification code**, computed by [`lightcraft_sync_proto::pin_verification_code`] as the
//!   first 8 hex characters of `SHA-256(fp ‖ client SPAKE2 message ‖ hub SPAKE2 message)`.
//!
//! Whatever the transport mode, the *device* is authenticated by its pairing: a hub that trusts no
//! certificate it should not still refuses every connection without a paired device key.
//!
//! # Session
//!
//! The client answers [`lightcraft_sync_proto::HubMsg::Challenge`] with
//! `HMAC-SHA256(device secret, base64-decoded nonce)`, sends its position (`have`), and reconnects
//! with exponential backoff (1 s → 30 s) for as long as it lives. While it holds the lease it
//! renews every `TTL/2`, retries every second, and declares the lease lost locally when less than
//! [`lightcraft_sync_proto::LOST_MARGIN_MS`] (at most a quarter TTL) remains — even when the hub is
//! unreachable — so the app has time to go read-only before another device may write.
//!
//! Records pushed while offline are not sent blindly on reconnect: the client emits
//! [`Event::Resend`] with the last acknowledged [`Position`], and the app re-reads its own records
//! from `catalog.log` and pushes them again. The hub's `prev` check makes the two paths safe.
//!
//! Files move over the same socket: [`SyncClient::want_file`] downloads through a `.lcsync-part`
//! temp file next to the destination and renames it only after the SHA-256 matches;
//! [`SyncClient::serve_file`] makes a local file available so the hub can pull it. Both resume
//! across reconnects by keeping written bytes and chunks carrying their offset (the protocol's
//! `FileWant` has no offset, so a resumed request may re-send bytes already on disk).
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod client;
mod net;

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio_tungstenite::tungstenite::Message;

use lightcraft_sync_proto::{
    ClientMsg, DeviceId, DeviceInfo, DeviceKind, ErrorCode, FilePolicy, FileRef, HubMsg, LeaseInfo, PairLink, PairMethod, Position, Record, WS_PATH,
    pin_verification_code,
};

use net::Pin;

pub use client::{DOWNLOAD_BATCH, SyncClient, UPLOAD_BATCH, UploadStats};
pub use lightcraft_sync_proto::TrustMode;

/// The hub and this device, as pairing left them. The app persists this (desktop: a 0600 file;
/// Android: Keystore-wrapped storage) and passes it to [`SyncClient::start`].
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PairedCredentials {
    pub host: String,
    pub port: u16,
    /// The WebSocket path the hub serves; empty means `/sync`. A reverse proxy may route another
    /// one (the pairing link's `p=` parameter).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// How the hub's TLS endpoint is trusted. Files written before this field existed have no
    /// value and read as [`TrustMode::Pinned`], which is what they were.
    #[serde(default)]
    pub trust: TrustMode,
    /// Lowercase hex of the hub certificate's SHA-256 (of the DER): the TLS pin in pinned mode
    /// (the same value as the hub's identity hash). Empty for a WebPKI hub paired by QR; PIN
    /// pairing records the hub identity hash the hub sent.
    pub fingerprint: String,
    pub device: DeviceId,
    /// Base64 32-byte device secret; the app must keep it secret.
    pub secret: String,
}

impl PairedCredentials {
    /// The path a connection opens, `/sync` when the credentials predate the field.
    pub fn ws_path(&self) -> &str {
        if self.path.is_empty() { WS_PATH } else { &self.path }
    }

    /// What the transport accepts: the pinned certificate in pinned mode, a WebPKI certificate for
    /// `host` in WebPKI mode.
    fn pin(&self) -> Result<Pin, Error> {
        match self.trust {
            TrustMode::Pinned => match net::unhex32(&self.fingerprint) {
                Some(pin) => Ok(Pin::Pinned(pin)),
                None => Err(Error::Fingerprint("credentials hold no 32-byte fingerprint".into())),
            },
            TrustMode::WebPki => Ok(Pin::WebPki),
        }
    }
}

impl std::fmt::Debug for PairedCredentials {
    /// Redacts the device secret: credentials end up in logs by accident otherwise.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairedCredentials")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path", &self.ws_path())
            .field("trust", &self.trust)
            .field("fingerprint", &self.fingerprint)
            .field("device", &self.device)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// How this device joins the library.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// Human name shown to the other devices.
    pub name: String,
    pub kind: DeviceKind,
    /// What of the library's files to keep (phone: previews only).
    pub files: FilePolicy,
    /// What this device can do beyond the policy (see `CAP_INDEX`): the phone asks for the whole
    /// file index so it can fetch one original when a photo is opened.
    pub caps: Vec<String>,
    /// The position the app's local catalog is at (see [`Position::ZERO`] for an empty one).
    pub have: Position,
}

/// Something that happened on the background thread, in order. `poll_events` drains them.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The handshake finished; the session is usable.
    Connected,
    /// The session ended. A reconnect is already scheduled unless the client was shut down.
    Disconnected(String),
    Welcome {
        head: Position,
        lease: Option<LeaseInfo>,
        devices: Vec<DeviceInfo>,
    },
    /// Records from the hub, already checked against our position; apply them in order.
    Records {
        prev: Position,
        items: Vec<Record>,
    },
    /// Full catalog replacement (`snap` = the portable `catalog.snap` at `at`).
    Snapshot {
        at: Position,
        snap: String,
    },
    /// Records up to `at` are durable on the hub.
    Acked(Position),
    LeaseGranted {
        epoch: u64,
        travel: bool,
        ttl_ms: Option<u64>,
    },
    LeaseDenied {
        holder: Option<LeaseInfo>,
        reason: String,
    },
    /// Lease state changed for the library (someone else may hold it now).
    LeaseState(Option<LeaseInfo>),
    /// Our lease is gone: stop writing. Unsent records stay local (conflict copy).
    LeaseLost {
        epoch: u64,
        reason: String,
    },
    /// Another device asks for the lease while we are active; answer with `answer_handover`.
    /// `auto`: the hub already decided (the holder was idle): flush and accept without asking.
    HandoverPrompt {
        from: DeviceId,
        from_name: String,
        auto: bool,
    },
    /// Files the replica should have.
    FileList(Vec<FileRef>),
    /// Paths the lease holder removed: never download one, and a copy this device holds belongs in
    /// `.sync/trash/<date>/` (the hub keeps these, so a device that was offline gets them too).
    FilesGone(Vec<FileRef>),
    FileDone {
        hash: String,
        path: PathBuf,
    },
    FileProgress {
        hash: String,
        received: u64,
    },
    /// Reconnected: re-read your own records since `from` (the last acknowledged position) and
    /// push them again.
    Resend {
        from: Position,
    },
    /// A protocol error, or a failure that does not end the session (`code` is the hub's when it
    /// came from the hub).
    Error {
        code: Option<ErrorCode>,
        message: String,
    },
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Tls(String),
    Ws(String),
    Protocol(String),
    /// The hub rejected us (bad proof, stale epoch...).
    Hub(ErrorCode, String),
    Fingerprint(String),
    Unreachable(String),
    /// PIN pairing failed: wrong PIN, or the hub could not prove it knows it.
    PinFailed(String),
    Timeout,
    Keepalive,
    Runtime(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Tls(e) => write!(f, "TLS: {e}"),
            Error::Ws(e) => write!(f, "WebSocket: {e}"),
            Error::Protocol(e) => write!(f, "{e}"),
            Error::Hub(code, message) => write!(f, "hub refused: {message} ({code:?})"),
            Error::Fingerprint(e) => write!(f, "certificate pin: {e}"),
            Error::Unreachable(e) => write!(f, "cannot reach the hub: {e}"),
            Error::PinFailed(e) => write!(f, "PIN pairing failed: {e}"),
            Error::Timeout => write!(f, "timed out"),
            Error::Keepalive => write!(f, "hub stopped answering"),
            Error::Runtime(e) => write!(f, "cannot start a runtime: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// Pair by scanning the hub's QR code ([`PairLink`]).
pub fn pair_qr(url: &str) -> Result<PairedCredentials, Error> {
    pair_qr_as(url, None, None)
}

/// [`pair_qr`], with the device name and kind the hub will show (the phone passes `Phone`).
pub fn pair_qr_as(url: &str, name: Option<String>, kind: Option<DeviceKind>) -> Result<PairedCredentials, Error> {
    let parsed = parse_pair_url(url)?;
    let name = name.unwrap_or_else(default_name);
    let kind = kind.unwrap_or(DeviceKind::Desktop);
    blocking(qr_flow(parsed, name, kind))?
}

/// Pair with the hub's 6-digit PIN. Returns the credentials and the verification code both screens
/// must show (equal = no man in the middle).
///
/// `expected_fp` is the hub's fingerprint (hex) when the user already has it; without it the
/// certificate is not pinned, and the SPAKE2 MAC is what authenticates the hub.
pub fn pair_pin(host: &str, port: u16, pin: &str, expected_fp: Option<&str>) -> Result<(PairedCredentials, String), Error> {
    pair_pin_as(host, port, pin, expected_fp, None, None)
}

/// [`pair_pin`], with the device name and kind the hub will show.
pub fn pair_pin_as(
    host: &str,
    port: u16,
    pin: &str,
    expected_fp: Option<&str>,
    name: Option<String>,
    kind: Option<DeviceKind>,
) -> Result<(PairedCredentials, String), Error> {
    pair_pin_trust(host, port, WS_PATH, pin, TrustMode::Pinned, expected_fp, name, kind)
}

/// PIN pairing with an explicit trust mode and WebSocket path: a hub behind a reverse proxy or
/// tunnel listens plain on a private port and is reached as `wss://host[:port]/path` with a WebPKI
/// certificate ([`TrustMode::WebPki`]). `expected_fp` only applies to a pinned hub.
#[allow(clippy::too_many_arguments)]
pub fn pair_pin_trust(
    host: &str,
    port: u16,
    path: &str,
    pin: &str,
    trust: TrustMode,
    expected_fp: Option<&str>,
    name: Option<String>,
    kind: Option<DeviceKind>,
) -> Result<(PairedCredentials, String), Error> {
    let expected = match expected_fp {
        Some(fp) => Some(net::unhex32(fp).ok_or_else(|| Error::Fingerprint("expected_fp is not 64 hex characters".into()))?),
        None => None,
    };
    let name = name.unwrap_or_else(default_name);
    let kind = kind.unwrap_or(DeviceKind::Desktop);
    blocking(pin_flow(host, port, path, pin, trust, expected, name, kind))?
}

/// SHA-256 of a file, as lowercase hex (the file-transfer hash).
pub(crate) fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(net::hex(&hasher.finalize()))
}

/// A blocking thread-pool-free runtime for the one-off pairing exchanges.
fn blocking<F: std::future::Future>(future: F) -> Result<F::Output, Error> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| Error::Runtime(e.to_string()))?;
    Ok(rt.block_on(future))
}

struct QrPair {
    host: String,
    port: u16,
    path: String,
    token: String,
    trust: TrustMode,
    fingerprint: [u8; 32],
}

/// The link checked against the transport rules (the fields [`QrPair`] needs).
fn parse_pair_url(url: &str) -> Result<QrPair, Error> {
    let link = PairLink::parse(url).map_err(Error::Protocol)?;
    let fingerprint = match (link.trust, link.fingerprint) {
        (TrustMode::Pinned, Some(hex)) => net::unhex32(&hex).ok_or_else(|| Error::Fingerprint("pairing URL's fp is not 64 hex characters".into()))?,
        // WebPKI: no certificate to pin; the hostname's certificate is what TLS checks
        (TrustMode::WebPki, _) => [0u8; 32],
        (TrustMode::Pinned, None) => return Err(Error::Fingerprint("pairing URL has no fp".into())),
    };
    Ok(QrPair { host: link.host, port: link.port, path: link.path, token: link.token, trust: link.trust, fingerprint })
}

/// Hostname for the hub's device list; the app can override it with `pair_*_as`.
fn default_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "LightCraft".into())
}

async fn qr_flow(parsed: QrPair, name: String, kind: DeviceKind) -> Result<PairedCredentials, Error> {
    let pin = match parsed.trust {
        TrustMode::Pinned => Pin::Pinned(parsed.fingerprint),
        TrustMode::WebPki => Pin::WebPki,
    };
    let (ws, fp) = net::connect(&parsed.host, parsed.port, &parsed.path, pin).await?;
    let (mut sink, mut stream) = ws.split();
    send(&mut sink, &ClientMsg::Pair { pair: PairMethod::Qr { token: parsed.token.clone() }, name, kind }).await?;
    loop {
        match next(&mut stream, &mut sink).await? {
            HubMsg::Paired { device, secret } => {
                // a pinned link records the certificate it pinned; a WebPKI one records what the
                // proxy presented, for information only (it is re-checked by the roots each time)
                let fingerprint = match parsed.trust {
                    TrustMode::Pinned => net::hex(&fp),
                    TrustMode::WebPki => String::new(),
                };
                return Ok(PairedCredentials {
                    host: parsed.host,
                    port: parsed.port,
                    path: if parsed.path == WS_PATH { String::new() } else { parsed.path },
                    trust: parsed.trust,
                    fingerprint,
                    device,
                    secret,
                });
            }
            HubMsg::Error { message, .. } => {
                return Err(Error::Protocol(format!("hub refused the pairing: {message}")));
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pin_flow(
    host: &str,
    port: u16,
    path: &str,
    pin: &str,
    trust: TrustMode,
    expected: Option<[u8; 32]>,
    name: String,
    kind: DeviceKind,
) -> Result<(PairedCredentials, String), Error> {
    let pin_text = pin;
    let transport = match trust {
        TrustMode::Pinned => expected.map_or(Pin::Any, Pin::Pinned),
        // the proxy's certificate belongs to the hostname; the SPAKE2 MAC proves the hub instead
        TrustMode::WebPki => Pin::WebPki,
    };
    let (ws, tls_fp) = net::connect(host, port, path, transport).await?;
    if trust == TrustMode::Pinned && expected.is_some_and(|want| want != tls_fp) {
        return Err(Error::Fingerprint("hub presented a different certificate".into()));
    }
    let (mut sink, mut stream) = ws.split();
    let (state, msg1) = Spake2::<Ed25519Group>::start_symmetric(&Password::new(pin_text.as_bytes()), &Identity::new(SPAKE_ID));
    send(&mut sink, &ClientMsg::Pair { pair: PairMethod::Pin { spake: B64.encode(&msg1) }, name, kind }).await?;
    let (msg2, mac, hub_id) = loop {
        match next(&mut stream, &mut sink).await? {
            HubMsg::PairPin { spake, mac, id } => break (net::b64_decode(&spake)?, mac, id),
            HubMsg::Error { message, .. } => {
                return Err(Error::PinFailed(format!("hub refused: {message}")));
            }
            _ => {}
        }
    };
    // The MAC and the code bind the hub's identity hash: the certificate we see when the hub
    // terminates TLS itself, and the hash the hub sends when a proxy does (we cannot see it).
    let identity = match trust {
        TrustMode::Pinned => tls_fp,
        TrustMode::WebPki => {
            let id = hub_id.ok_or_else(|| Error::PinFailed("the hub did not identify itself".into()))?;
            net::unhex32(&id).ok_or_else(|| Error::PinFailed("the hub's id is not 64 hex characters".into()))?
        }
    };
    let key = state.finish(&msg2).map_err(|e| Error::PinFailed(e.to_string()))?;
    if !net::mac_matches(&key, &[b"confirm-hub", &identity], &mac) {
        return Err(Error::PinFailed("the hub could not prove it knows the PIN".into()));
    }
    send(&mut sink, &ClientMsg::PairConfirm { mac: net::hmac_b64(&key, &[b"confirm-client", &identity]) }).await?;
    let (device, secret) = loop {
        match next(&mut stream, &mut sink).await? {
            HubMsg::Paired { device, secret } => break (device, secret),
            HubMsg::Error { message, .. } => {
                return Err(Error::PinFailed(format!("hub refused: {message}")));
            }
            _ => {}
        }
    };
    let code = pin_verification_code(&identity, &msg1, &msg2);
    let creds = PairedCredentials {
        host: host.to_string(),
        port,
        path: if path.is_empty() || path == WS_PATH { String::new() } else { path.to_string() },
        trust,
        fingerprint: net::hex(&identity),
        device,
        secret,
    };
    Ok((creds, code))
}

const SPAKE_ID: &[u8] = b"lightcraft-sync/1";
const PAIR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

async fn send(sink: &mut net::Writer, msg: &ClientMsg) -> Result<(), Error> {
    let frame = net::encode_client(msg)?;
    sink.send(frame).await.map_err(|e| Error::Ws(e.to_string()))
}

/// Next hub message, skipping WebSocket control frames and answering pings.
async fn next(stream: &mut net::Reader, sink: &mut net::Writer) -> Result<HubMsg, Error> {
    loop {
        let Some(message) = net::read(stream, PAIR_TIMEOUT).await? else {
            return Err(Error::Protocol("hub closed the connection while pairing".into()));
        };
        match message {
            Message::Text(text) => return net::decode_hub(text.as_str()),
            Message::Ping(payload) => {
                let _ = sink.send(Message::Pong(payload)).await;
            }
            Message::Close(_) => {
                return Err(Error::Protocol("hub closed the connection while pairing".into()));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
