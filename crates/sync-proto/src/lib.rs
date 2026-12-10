//! LightCraft sync wire protocol (see `SYNC.md` beside the fork).
//!
//! One device at a time holds the **lease** and writes the catalog; every record it appends to
//! `catalog.log` is sent to the hub as soon as possible and fanned out to the other devices, which
//! apply it to their local read-only replica. Transport: TLS (hub cert pinned by fingerprint) +
//! WebSocket, one JSON text frame per message ([`ClientMsg`] up, [`HubMsg`] down). Binary file data
//! travels base64 in [`ClientMsg::FileChunk`] / [`HubMsg::FileChunk`].
//!
//! Records carry the **portable** form of a `catalog.log` line: the sender replaced its library
//! root with [`LIB_ROOT`]; the receiver puts its own root back (and recomputes the record CRC).
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Protocol version; bump on any incompatible change. Version 2 added file **flow control**: the
/// receiver grants credit for file chunks ([`ClientMsg::Credit`] / [`HubMsg::Credit`]), so a busy
/// connection never carries more than [`FLOW_WINDOW`] bytes of chunks ahead of a control message.
/// A 52 GB seed lost the lease five times with ~33 MB of chunks queued in front of each renewal.
/// Version 3 added file **removals** ([`ClientMsg::FileGone`] / [`HubMsg::FilesGone`]): the hub
/// used to keep a path for ever, so a file moved inside the library was re-downloaded to its old
/// path as a duplicate (177 originals, 3.5 GB, on the real seed).
pub const PROTOCOL: u32 = 3;
/// Oldest client protocol the hub still serves, and what it advertises in [`HubMsg::Challenge`]
/// (a version-1 client only accepts its own number). A version-1 client gets no flow control: the
/// hub neither sends it credit nor holds back its downloads, so it behaves exactly as before. A
/// version-2 client is served the same way as a version-1 one for removals: it is never sent
/// [`HubMsg::FilesGone`], so a moved file stays a duplicate on that device until it is rebuilt.
pub const PROTOCOL_MIN: u32 = 1;
/// File-chunk bytes allowed in flight on one connection in one direction before the receiver has
/// written them, counted as base64 length (the wire cost). Two 1 MiB chunks (2.8 MB base64) fit,
/// so a control message sits behind at most two chunks of writes: 2.5 s on the real hub's HDD
/// (1.6 MB/s), well inside the 30 s TTL, and never the 33 MB it used to be. One chunk of window
/// cost 10 % of a fast disk's upload throughput in one measurement (30.3 vs 33.9 MB/s on loopback,
/// 120 x 8 MiB) but the two-chunk window measured 35-37 MB/s: the drop was mostly noise.
pub const FLOW_WINDOW: u64 = 4 << 20;
/// Placeholder for the library root inside portable records.
pub const LIB_ROOT: &str = "@LIB";
/// `Hello` capability: the device wants the hub's whole file index (paths and hashes) while its
/// [`FilePolicy`] still decides what is downloaded — the phone asks for one original when a photo
/// is opened. A device without it gets only the paths its policy keeps, exactly as before.
pub const CAP_INDEX: &str = "index";

/// Whether a portable path is one of the small JPEGs the other devices download (`@LIB/Previews/`).
pub fn is_preview(path: &str) -> bool {
    path.strip_prefix(LIB_ROOT).and_then(|rest| rest.strip_prefix('/')).is_some_and(|rest| rest.starts_with("Previews/"))
}
/// Default hub port (TLS WebSocket at path [`WS_PATH`]).
pub const DEFAULT_PORT: u16 = 7991;
pub const WS_PATH: &str = "/sync";
/// Lease timing (ms). Holder renews every `LEASE_TTL_MS / 2`, retries every `RETRY_MS`, and treats
/// the lease as lost (goes read-only) when less than `LOST_MARGIN_MS` remains. After expiry the hub
/// waits `LOCK_DELAY_MS` before granting another device.
pub const LEASE_TTL_MS: u64 = 30_000;
pub const RETRY_MS: u64 = 1_000;
pub const LOST_MARGIN_MS: u64 = 2_000;
pub const LOCK_DELAY_MS: u64 = 5_000;
/// A holder with no op for this long is "idle": a lease request is granted without a prompt.
pub const IDLE_MS: u64 = 180_000;
/// File chunk size before base64.
pub const CHUNK: usize = 1 << 20;
/// Largest WebSocket message (and frame) either side accepts; the hub and the client both build
/// their WebSocket config from this one constant. The biggest message is a whole catalog
/// snapshot ([`HubMsg::Snapshot`] / [`ClientMsg::SnapshotPut`], about 17 MB for a 50 GB
/// library in December 2026), so this leaves room for the catalog to grow about 15 times.
pub const MAX_MESSAGE: usize = 256 << 20;
/// SPAKE2 identity for PIN pairing (same on both sides).
pub const PAIR_IDENTITY: &str = "lightcraft-sync/1";
/// A QR pairing token is single-use and expires after this long.
pub const PAIR_QR_TTL_MS: u64 = 10 * 60_000;
/// A PIN is valid this long.
pub const PAIR_PIN_TTL_MS: u64 = 2 * 60_000;
/// PIN pairing attempts per PIN, wrong ones included.
pub const PAIR_PIN_ATTEMPTS: u32 = 5;
/// Length of a per-device secret (an HMAC-SHA256 key), in bytes.
pub const DEVICE_SECRET_LEN: usize = 32;

/// Where a replica is in the record stream: last applied `seq` and the rolling checksum after it.
/// `Position::ZERO` = empty library / nothing applied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Position {
    pub seq: u64,
    /// Hex is avoided on purpose: u64 is exact in serde_json.
    pub checksum: u64,
}

impl Position {
    pub const ZERO: Position = Position { seq: 0, checksum: 0 };

    /// The position after applying `record` (whose `seq` must be `self.seq + 1`).
    pub fn advance(self, record: &Record) -> Result<Position, ProtoError> {
        if record.seq != self.seq + 1 {
            return Err(ProtoError::Gap { have: self.seq, got: record.seq });
        }
        Ok(Position { seq: record.seq, checksum: chain(self.checksum, record.line.as_bytes()) })
    }
}

/// Rolling checksum: first 8 bytes (LE) of SHA-256(prev_le ‖ line).
pub fn chain(prev: u64, line: &[u8]) -> u64 {
    let mut h = Sha256::new();
    h.update(prev.to_le_bytes());
    h.update(line);
    let d = h.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&d[..8]);
    u64::from_le_bytes(first)
}

/// One portable `catalog.log` record: `line` is the full JSON line without the trailing newline,
/// `{"seq":N,"crc":C,"op":{…}}`, with the library root replaced by [`LIB_ROOT`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    pub line: String,
}

/// Lease as the hub sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseInfo {
    pub holder: DeviceId,
    pub holder_name: String,
    pub epoch: u64,
    /// Travel lease: no TTL, held until released (explicit checkout).
    pub travel: bool,
    /// Unix ms; `None` for a travel lease.
    pub expires_at: Option<u64>,
    /// Unix ms of the holder's last record (for "idle").
    pub last_write_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Desktop,
    Phone,
}

/// What a device wants of the library's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FilePolicy {
    /// Every synced file (desktop).
    Full,
    /// Previews only; originals on demand (phone).
    Previews,
}

/// A library file by content. `path` is relative to the library root, `/`-separated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
    pub path: String,
    /// SHA-256 hex of the content.
    pub hash: String,
    pub size: u64,
}

/// Pairing method.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "lowercase")]
pub enum PairMethod {
    /// One-time token from the QR code (`lcsync://host:port/pair?t=TOKEN&fp=FINGERPRINT`).
    Qr { token: String },
    /// SPAKE2 (symmetric, `Identity::new(b"lightcraft-sync/1")`, password = the 6-digit PIN as
    /// ASCII bytes) first message, base64: the 33-byte `Spake2::start_symmetric` output.
    Pin { spake: String },
}

/// Device → hub.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientMsg {
    /// First message of an unpaired connection.
    Pair {
        pair: PairMethod,
        name: String,
        kind: DeviceKind,
    },
    /// PIN pairing, second step: base64 HMAC-SHA256(spake key, `b"confirm-client"` ‖ the hub
    /// certificate's SHA-256 of the DER, raw 32 bytes).
    PairConfirm {
        mac: String,
    },
    /// First message of a paired connection. `proof` = base64 HMAC-SHA256(device secret, the
    /// base64-decoded bytes of the nonce from [`HubMsg::Challenge`]). `app` is the device's name;
    /// `kind` and `caps` are optional so a build from before them still connects (the hub keeps
    /// what pairing said then).
    Hello {
        protocol: u32,
        device: DeviceId,
        proof: String,
        have: Position,
        app: String,
        files: FilePolicy,
        /// The name this device goes by now (the Sync page can rename it); the hub updates its
        /// record from it, so a rename needs no re-pairing.
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        kind: Option<DeviceKind>,
        #[serde(default)]
        caps: Vec<String>,
    },
    /// Records appended by the lease holder. `prev` = the position before the first item; the hub
    /// refuses a stale `epoch` or a `prev` that is not its head.
    Records {
        epoch: u64,
        prev: Position,
        items: Vec<Record>,
    },
    /// Ask for the lease. `travel` = no TTL.
    LeaseRequest {
        travel: bool,
    },
    LeaseRenew {
        epoch: u64,
    },
    /// Release after everything up to `at` was acknowledged.
    LeaseRelease {
        epoch: u64,
        at: Position,
    },
    /// Take the lease even though the holder did not answer (after expiry + lock delay, or a
    /// travel lease the user chose to break).
    LeaseForce,
    /// The holder's answer to [`HubMsg::HandoverPrompt`].
    HandoverAnswer {
        to: DeviceId,
        accept: bool,
    },
    /// Bring this device up to the hub's head: the records after the position it last reported, or
    /// a snapshot only when those records no longer chain onto it.
    CatchUp,
    /// Need a full snapshot (gap, checksum mismatch, fresh device).
    SnapshotWant,
    /// The holder uploads a snapshot: fresh library seeding or compaction. `at` must be the hub's
    /// head; the hub replaces its snapshot (and drops records up to `at`) and broadcasts
    /// [`HubMsg::Snapshot`]. `snap` = the portable `catalog.snap` content.
    SnapshotPut {
        epoch: u64,
        at: Position,
        snap: String,
    },
    /// Ask for a file's content from `offset` (resume).
    FileWant {
        hash: String,
        #[serde(default)]
        offset: u64,
    },
    /// Announce files this device has that the hub may lack (holder, after imports/saves).
    FileHave {
        files: Vec<FileRef>,
    },
    /// The lease holder's tree no longer has these paths: moved, renamed or deleted (the hash is
    /// the content, so a move is `FileGone` + a `FileHave` at the new path). Only the holder may
    /// send this; the hub drops the paths from its index and every replica moves its copy into
    /// `.sync/trash/<date>/` instead of deleting it.
    FileGone {
        epoch: u64,
        files: Vec<FileRef>,
    },
    FileChunk {
        hash: String,
        offset: u64,
        data: String,
        last: bool,
    },
    /// Flow control, downlink half: the client wrote `bytes` (base64 length) of file chunks and may
    /// be sent that much more. Only sent by a client that was welcomed with `flow: true`.
    Credit {
        bytes: u64,
    },
    Ping {
        t: u64,
    },
}

/// Hub → device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum HubMsg {
    /// Sent first on every connection; nonce base64.
    Challenge {
        protocol: u32,
        nonce: String,
    },
    /// PIN pairing: the hub's SPAKE2 message (base64, same shape as [`PairMethod::Pin`]) +
    /// base64 HMAC-SHA256(spake key, `b"confirm-hub"` ‖ the hub certificate's SHA-256 of the DER,
    /// raw 32 bytes).
    PairPin {
        spake: String,
        mac: String,
    },
    /// Pairing done: store `device` and `secret` (base64, 32 bytes) securely.
    Paired {
        device: DeviceId,
        secret: String,
    },
    Welcome {
        head: Position,
        lease: Option<LeaseInfo>,
        devices: Vec<DeviceInfo>,
        /// This connection has file flow control ([`FLOW_WINDOW`]) in both directions: the hub will
        /// send [`HubMsg::Credit`] for uploads and hold its downloads to the client's
        /// [`ClientMsg::Credit`]. Absent (version-1 client): chunks are unbounded, as before.
        #[serde(default)]
        flow: bool,
    },
    /// Records after `prev` (catch-up or live fan-out).
    Records {
        prev: Position,
        items: Vec<Record>,
    },
    /// Full catalog: `snap` = the portable `catalog.snap` content at `at`; then live records follow.
    Snapshot {
        at: Position,
        snap: String,
    },
    /// Records up to `at` are durable on the hub.
    Ack {
        at: Position,
    },
    LeaseGranted {
        epoch: u64,
        travel: bool,
        ttl_ms: Option<u64>,
    },
    LeaseDenied {
        holder: Option<LeaseInfo>,
        reason: String,
    },
    /// Lease state changed (sent to everyone).
    LeaseState {
        lease: Option<LeaseInfo>,
    },
    /// Your lease is gone (expired or force-taken): stop writing; unsent records stay local as a conflict copy.
    LeaseLost {
        epoch: u64,
        reason: String,
    },
    /// Another device asks for the lease. `auto` is true when the hub found the holder idle: the
    /// holder must flush its records and answer accept within 10 s without asking the user (no
    /// answer falls back to the unreachable-holder path: expiry + lock delay, or force).
    HandoverPrompt {
        from: DeviceId,
        from_name: String,
        #[serde(default)]
        auto: bool,
    },
    /// Files the replica should have (sent after Welcome and when the holder announces new ones).
    FileList {
        files: Vec<FileRef>,
    },
    /// Paths removed from the library: sent after [`HubMsg::FileList`] on connect (the hub keeps
    /// every removal) and on each new one. Never download one; a device holding the file moves it
    /// into `.sync/trash/<date>/`. Only sent to protocol-3 connections.
    FilesGone {
        files: Vec<FileRef>,
    },
    /// Ask the other side to send a file from `offset` (the hub asks the holder for a missing file,
    /// resuming at the bytes it already has).
    FileWant {
        hash: String,
        #[serde(default)]
        offset: u64,
    },
    FileChunk {
        hash: String,
        offset: u64,
        data: String,
        last: bool,
    },
    /// Flow control, uplink half: the hub wrote `bytes` (base64 length) of upload chunks and the
    /// client may send that much more. Only sent to a connection welcomed with `flow: true`.
    Credit {
        bytes: u64,
    },
    Pong {
        t: u64,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    pub online: bool,
    pub at: Position,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    BadProof,
    BadPairing,
    Protocol,
    StaleEpoch,
    NotHolder,
    PositionMismatch,
    UnknownFile,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    Gap { have: u64, got: u64 },
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoError::Gap { have, got } => write!(f, "record {got} does not follow {have}"),
        }
    }
}
impl std::error::Error for ProtoError {}

/// KDE-Connect-style verification code shown on both screens after PIN pairing: the first 8 hex
/// characters of `sha256(hub cert DER SHA-256 ‖ client SPAKE2 message ‖ hub SPAKE2 message)`.
/// `fingerprint` is the raw 32-byte hash the TLS pin uses; both SPAKE2 messages are the raw 33-byte
/// values (client first), not their base64 form.
pub fn pin_verification_code(fingerprint: &[u8; 32], client_msg: &[u8], hub_msg: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(fingerprint);
    h.update(client_msg);
    h.update(hub_msg);
    let d = h.finalize();
    d[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// QR payload for pairing.
pub fn pair_url(host: &str, port: u16, token: &str, fingerprint_hex: &str) -> String {
    format!("lcsync://{host}:{port}/pair?t={token}&fp={fingerprint_hex}")
}

/// Lowercase hex SHA-256 of a certificate's DER: the hub fingerprint in the QR payload and on both
/// pairing screens.
pub fn cert_fingerprint(der: &[u8]) -> String {
    hex(&Sha256::digest(der))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Base64 HMAC-SHA256 over the concatenation of `parts` (standard alphabet, padded).
pub fn hmac_b64(key: &[u8], parts: &[&[u8]]) -> String {
    let Ok(mut mac) = <Hmac<Sha256> as Mac>::new_from_slice(key) else {
        // HMAC accepts a key of every length; this cannot happen.
        return String::new();
    };
    for part in parts {
        mac.update(part);
    }
    STANDARD.encode(mac.finalize().into_bytes())
}

/// Auth proof for [`HubMsg::Challenge`]: base64 HMAC-SHA256(device secret, nonce).
pub fn device_proof(secret: &[u8], nonce: &[u8]) -> String {
    hmac_b64(secret, &[nonce])
}

/// Which side of the pairing exchange a confirmation MAC belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairSide {
    Hub,
    Client,
}

impl PairSide {
    fn label(self) -> &'static [u8] {
        match self {
            PairSide::Hub => b"confirm-hub",
            PairSide::Client => b"confirm-client",
        }
    }
}

/// PIN pairing confirmation MAC: base64 HMAC-SHA256(spake key, label ‖ raw 32-byte certificate
/// SHA-256). The hub sends [`PairSide::Hub`] in [`HubMsg::PairPin`]; the client answers with
/// [`PairSide::Client`] in [`ClientMsg::PairConfirm`].
pub fn pair_mac(key: &[u8], side: PairSide, fingerprint: &[u8; 32]) -> String {
    hmac_b64(key, &[side.label(), fingerprint])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_chain_and_refuse_gaps() {
        let r1 = Record { seq: 1, line: "{\"seq\":1}".into() };
        let r2 = Record { seq: 2, line: "{\"seq\":2}".into() };
        let p1 = Position::ZERO.advance(&r1).unwrap();
        let p2 = p1.advance(&r2).unwrap();
        assert_eq!(p2.seq, 2);
        assert_ne!(p1.checksum, p2.checksum);
        assert!(Position::ZERO.advance(&r2).is_err());
        // Same records, same checksum on every device.
        assert_eq!(Position::ZERO.advance(&r1).unwrap().advance(&r2).unwrap(), p2);
    }

    #[test]
    fn pairing_helpers_are_deterministic_and_side_bound() {
        let key = [7u8; 32];
        let fp = cert_fingerprint(b"der");
        assert_eq!(fp.len(), 64);
        let raw: [u8; 32] = Sha256::digest(b"der").into();
        assert_ne!(pair_mac(&key, PairSide::Hub, &raw), pair_mac(&key, PairSide::Client, &raw));
        let raw: [u8; 32] = Sha256::digest(b"der").into();
        let code = pin_verification_code(&raw, &[1; 33], &[2; 33]);
        assert_eq!(code.len(), 8);
        assert_eq!(code, pin_verification_code(&raw, &[1; 33], &[2; 33]));
        assert_ne!(code, pin_verification_code(&raw, &[2; 33], &[1; 33]));
        // different PINs (different spake messages) give different codes
        assert_ne!(code, pin_verification_code(&raw, &[3; 33], &[2; 33]));
        assert_eq!(device_proof(&key, b"nonce").len(), 44);
    }

    /// The previews the phone downloads are `@LIB/Previews/…`; the hub used to look for
    /// `Previews/…` and sent the phone an empty file list (no photo could ever open).
    #[test]
    fn previews_are_recognized_under_the_library_root() {
        assert!(is_preview("@LIB/Previews/ab/01ab.lcthumb"));
        assert!(!is_preview("@LIB/Originals/2026/a.NEF"));
        assert!(!is_preview("Previews/ab/01ab.lcthumb"));
        assert!(!is_preview("@LIB/Previews2/a"));
    }

    /// A `Hello` from before the name, kind and caps fields still parses (no re-pairing), and the
    /// new ones round-trip.
    #[test]
    fn hello_takes_a_name_kind_and_caps_and_an_old_one_still_parses() {
        let old = r#"{"type":"hello","protocol":3,"device":"d1","proof":"p","have":{"seq":0,"checksum":0},"app":"x","files":"full"}"#;
        match serde_json::from_str::<ClientMsg>(old).expect("old hello") {
            ClientMsg::Hello { name, kind, caps, .. } => {
                assert_eq!(name, None);
                assert_eq!(kind, None);
                assert!(caps.is_empty());
            }
            other => panic!("{other:?}"),
        }
        let hello = ClientMsg::Hello {
            protocol: PROTOCOL,
            device: DeviceId("d1".into()),
            proof: "p".into(),
            have: Position::ZERO,
            app: "lightcraft-sync-client".into(),
            files: FilePolicy::Previews,
            name: Some("Galaxy S24".into()),
            kind: Some(DeviceKind::Phone),
            caps: vec![CAP_INDEX.into()],
        };
        let json = serde_json::to_string(&hello).expect("serialize");
        assert!(json.contains("\"kind\":\"phone\""), "{json}");
        assert_eq!(serde_json::from_str::<ClientMsg>(&json).expect("parse"), hello);
    }

    /// A removal carries a path and its content hash, nothing else: the hub keeps the blob and
    /// every replica knows which path to keep (in `.sync/trash`) and which one to stop wanting.
    #[test]
    fn removals_round_trip_in_both_directions_and_a_version_1_hub_simply_has_none() {
        let file = FileRef { path: "@LIB/Imports/2026/IMG_1.NEF".into(), hash: "ab".repeat(32), size: 12 };
        let up = ClientMsg::FileGone { epoch: 3, files: vec![file.clone()] };
        let json = serde_json::to_string(&up).expect("serialize");
        assert!(json.contains("\"type\":\"fileGone\""), "{json}");
        assert_eq!(serde_json::from_str::<ClientMsg>(&json).expect("parse"), up);
        let down = HubMsg::FilesGone { files: vec![file] };
        let json = serde_json::to_string(&down).expect("serialize");
        assert_eq!(serde_json::from_str::<HubMsg>(&json).expect("parse"), down);
        // an older client has no such variant and fails to decode it, which is why the hub only
        // ever sends this to a protocol-3 connection
    }

    #[test]
    fn handover_prompt_defaults_to_manual() {
        let json = r#"{"type":"handoverPrompt","from":"d1","from_name":"laptop"}"#;
        match serde_json::from_str::<HubMsg>(json).unwrap() {
            HubMsg::HandoverPrompt { auto, from, .. } => {
                assert!(!auto);
                assert_eq!(from, DeviceId("d1".into()));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn catch_up_is_a_unit_message() {
        let m = ClientMsg::CatchUp;
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"type":"catchUp"}"#);
        assert_eq!(serde_json::from_str::<ClientMsg>(&s).unwrap(), m);
    }

    #[test]
    fn snapshot_put_round_trips() {
        let m = ClientMsg::SnapshotPut { epoch: 2, at: Position { seq: 9, checksum: 5 }, snap: "{}".into() };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<ClientMsg>(&s).unwrap(), m);
    }

    #[test]
    fn messages_round_trip_as_tagged_json() {
        let m = ClientMsg::LeaseRequest { travel: false };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"type":"leaseRequest","travel":false}"#);
        assert_eq!(serde_json::from_str::<ClientMsg>(&s).unwrap(), m);
        let h = HubMsg::Ack { at: Position { seq: 3, checksum: u64::MAX } };
        let s = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<HubMsg>(&s).unwrap(), h);
    }

    /// Flow control is the version-2 addition: both halves of the credit and the Welcome flag.
    #[test]
    fn credit_and_the_flow_flag_round_trip() {
        let m = ClientMsg::Credit { bytes: 1_398_104 };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"type":"credit","bytes":1398104}"#);
        assert_eq!(serde_json::from_str::<ClientMsg>(&s).unwrap(), m);
        let h = HubMsg::Credit { bytes: 7 };
        assert_eq!(serde_json::from_str::<HubMsg>(&serde_json::to_string(&h).unwrap()).unwrap(), h);

        // A version-1 hub's Welcome has no `flow` field and must still parse (old client or new).
        let old = r#"{"type":"welcome","head":{"seq":0,"checksum":0},"lease":null,"devices":[]}"#;
        match serde_json::from_str::<HubMsg>(old).unwrap() {
            HubMsg::Welcome { flow, .. } => assert!(!flow),
            other => panic!("{other:?}"),
        }
        let new = r#"{"type":"welcome","head":{"seq":0,"checksum":0},"lease":null,"devices":[],"flow":true}"#;
        match serde_json::from_str::<HubMsg>(new).unwrap() {
            HubMsg::Welcome { flow, .. } => assert!(flow),
            other => panic!("{other:?}"),
        }
    }
}
