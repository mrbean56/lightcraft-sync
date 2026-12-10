//! The sync hub: one TLS WebSocket server, the lease state machine, record fan-out and catch-up,
//! pairings, and the local admin socket.
//!
//! All hub state sits behind one mutex. Every mutation happens under it, and outgoing frames go
//! through per-connection unbounded channels, so ordering per connection matches state order.
//!
//! Nothing that waits on a disk may run under that mutex: a 50 GB copy test lost the lease six
//! times because chunk writes, upload finalize and whole-file reads sat behind it while lease
//! renewals waited, and the socket queue grew to 33 MB. Each upload therefore writes through its
//! own [`UploadFile`] on a blocking thread, [`HubState::handle`] returns the remaining disk work as
//! a [`Job`] for another blocking thread, and a connection's read loop only decodes and hands
//! chunks over — it never waits for a disk either.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use lightcraft_sync_proto::{
    CAP_INDEX, CHUNK, ClientMsg, DEFAULT_PORT, DeviceId, DeviceInfo, DeviceKind, ErrorCode, FLOW_WINDOW, FilePolicy, FileRef, HubMsg, IDLE_MS,
    LEASE_TTL_MS, LOCK_DELAY_MS, LeaseInfo, MAX_MESSAGE, PAIR_PIN_ATTEMPTS, PAIR_PIN_TTL_MS, PAIR_QR_TTL_MS, PROTOCOL, PROTOCOL_MIN, PairLink,
    PairMethod, PairSide, Position, Record, TrustMode, WS_PATH, device_proof, is_preview, pair_mac, pin_verification_code,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::files::{self, valid_hash};
use crate::pairing::{self, ct_eq};
use crate::storage::{DeviceRec, PersistedLease, Store};
use crate::tls;

pub const ADMIN_SOCKET: &str = "admin.sock";

/// How the hub's listener speaks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsMode {
    /// The hub's own self-signed certificate (the default): clients pin its fingerprint.
    #[default]
    SelfSigned,
    /// Plain WebSocket, no TLS: for a hub the operator exposes through a reverse proxy, a tunnel or
    /// `tailscale serve`, which terminates TLS in front of it. It must stay on a loopback or private
    /// address; devices are still authenticated by their pairing, never by the transport.
    None,
}

impl TlsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TlsMode::SelfSigned => "self-signed",
            TlsMode::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<TlsMode> {
        match s {
            "self-signed" | "selfsigned" | "tls" => Some(TlsMode::SelfSigned),
            "none" | "none-behind-proxy" | "plain" | "off" => Some(TlsMode::None),
            _ => None,
        }
    }
}

use crate::web::AdminConfig;

/// Hub timings. Production values come from the protocol constants; tests shrink them.
#[derive(Clone, Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub name: String,
    /// The listener's TLS: its own certificate, or none behind a TLS-terminating proxy.
    pub tls: TlsMode,
    /// The WebSocket path clients ask for. A proxy routes this path here; the hub refuses any
    /// other one.
    pub ws_path: String,
    /// What a pairing link tells a device to trust: the hub certificate it pins, or the public
    /// certificate of the hostname the proxy answers on.
    pub pair_trust: TrustMode,
    pub ttl: Duration,
    pub lock_delay: Duration,
    pub idle: Duration,
    pub qr_ttl: Duration,
    pub pin_ttl: Duration,
    pub pin_attempts: u32,
    /// How long an idle holder has to answer an automatic handover prompt before the hub treats it
    /// as unreachable (expiry + lock delay, or force).
    pub handover_wait: Duration,
    /// File chunk size before base64.
    pub chunk: usize,
    /// Largest WebSocket message accepted (a snapshot can be tens of MB). Defaults to the
    /// protocol's [`MAX_MESSAGE`], which the client also uses.
    pub max_frame: usize,
    /// Public host and port a pairing QR advertises when the hub is reached through a tunnel
    /// (`--public-url` / `LCS_PUBLIC_URL`), e.g. `("sync.example.com", 443)`. `None` keeps the
    /// address the `pair qr` command guesses on the LAN.
    pub public_url: Option<(String, u16)>,
    /// Test hook: every upload chunk write takes at least this long, standing in for the copy
    /// test's HDD. Zero in production.
    pub disk_pause: Duration,
    /// The HTTP admin UI. `Some` by default (an ephemeral loopback port in a library, 7990 in the
    /// `serve` command); `None` disables it.
    pub admin: Option<AdminConfig>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            listen: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            name: "lightcraft".into(),
            tls: TlsMode::SelfSigned,
            ws_path: WS_PATH.to_string(),
            pair_trust: TrustMode::Pinned,
            ttl: Duration::from_millis(LEASE_TTL_MS),
            lock_delay: Duration::from_millis(LOCK_DELAY_MS),
            idle: Duration::from_millis(IDLE_MS),
            qr_ttl: Duration::from_millis(PAIR_QR_TTL_MS),
            pin_ttl: Duration::from_millis(PAIR_PIN_TTL_MS),
            pin_attempts: PAIR_PIN_ATTEMPTS,
            handover_wait: Duration::from_secs(10),
            chunk: CHUNK,
            max_frame: MAX_MESSAGE,
            public_url: None,
            disk_pause: Duration::ZERO,
            admin: Some(AdminConfig { listen: SocketAddr::from(([127, 0, 0, 1], 0)), ..AdminConfig::default() }),
        }
    }
}

/// Result handed to `lightcraft-sync pair pin`.
#[derive(Debug)]
pub enum PinOutcome {
    Paired { device: String, name: String, verification: String },
    Failed(String),
}

struct Lease {
    holder: DeviceId,
    epoch: u64,
    travel: bool,
    expires_at: Option<Instant>,
    last_write_at: Instant,
    /// When this lease was last granted or renewed *while the holder stayed connected*: the renewal
    /// log line says how long it took, which is how a renewal queued behind upload chunks shows up.
    /// `None` after the holder reconnects (a restart re-observes a half-spent lease and renews at
    /// half of what is left on purpose, so that interval says nothing about delays).
    last_refresh_at: Option<Instant>,
}

struct PinConfirm {
    key: Vec<u8>,
    client_msg: Vec<u8>,
    hub_msg: Vec<u8>,
}

struct PendingPin {
    pin: String,
    expires_at: Instant,
    attempts_left: u32,
    result: Option<oneshot::Sender<PinOutcome>>,
}

struct PendingRequest {
    travel: bool,
    /// Set for an automatic (idle-holder) prompt: an unanswered prompt by then falls back to the
    /// unreachable-holder path.
    auto_deadline: Option<Instant>,
}

/// Disk work a message needs, handed back to the connection loop to run on a blocking thread (see
/// the module docs): sending a stored file to a peer. Chunk writes have a writer task of their own
/// ([`write_upload`]) so the read loop never waits on them.
enum Job {
    /// Send a stored file to a peer from `offset`.
    Serve { hash: String, offset: u64 },
    /// Write the file index and the removal tombstones (a full file plus an fsync each) off the
    /// state lock.
    SaveFiles { version: u64, index: Vec<u8>, gone: Vec<u8> },
}

/// One chunk on its way to an upload's [`files::UploadFile`].
struct Chunk {
    offset: u64,
    data: String,
    last: bool,
}

/// The writer task feeding one upload. Dropping it (the connection ended) lets the task finish its
/// queue and leave `files/tmp/<hash>` for a resume.
struct Upload {
    tx: mpsc::Sender<Chunk>,
}

/// Chunks queued per upload before the read loop waits for the disk. This is the backpressure that
/// keeps the hub's receive queue near empty: the client's socket stops feeding near a slow disk,
/// while a control frame it already sent is at most this much write time away.
const UPLOAD_QUEUE: usize = 4;

struct Peer {
    device: Option<DeviceId>,
    policy: FilePolicy,
    have: Position,
    nonce: Vec<u8>,
    tx: mpsc::UnboundedSender<HubMsg>,
    /// Protocol the client announced in its `Hello`; `None` before that. A version-1 client gets
    /// no flow control at all (see [`Peer::credit`]).
    protocol: Option<u32>,
    /// Download credit of a flow-controlled connection: [`files::serve`] may not have more than
    /// [`lightcraft_sync_proto::FLOW_WINDOW`] bytes of chunks sent and not yet written by the
    /// client, so a replica downloading a file never puts a lease broadcast behind megabytes of
    /// chunks. `None` for a version-1 client.
    credit: Option<Arc<Credit>>,
    /// Name and kind from `Pair`, kept until PIN confirmation.
    pair: Option<(String, DeviceKind)>,
    pin: Option<PinConfirm>,
    /// The device asked for the whole file index in its `Hello` (`CAP_INDEX`) while its policy
    /// still keeps the download list: the phone fetches one original when a photo is opened.
    list_all: bool,
}

impl Peer {
    /// Whether file chunks on this connection are flow-controlled (protocol 2 and later).
    fn flows(&self) -> bool {
        self.protocol.is_some_and(|p| p >= 2)
    }

    /// Whether this connection understands file removals (protocol 3 and later): an older client
    /// fails to decode the message, so it is never sent one.
    fn removals(&self) -> bool {
        self.protocol.is_some_and(|p| p >= 3)
    }
}

/// Download credit of one connection, for the blocking thread sending a file: `take` waits until
/// the client has written enough for another chunk, `give` is the client's
/// [`ClientMsg::Credit`].
pub(crate) struct Credit {
    window: Mutex<usize>,
    cv: Condvar,
    closed: AtomicBool,
}

impl Credit {
    fn new(window: u64) -> Credit {
        Credit { window: Mutex::new(window as usize), cv: Condvar::new(), closed: AtomicBool::new(false) }
    }

    /// Wait until `n` bytes of credit are free; false when the connection went away.
    pub(crate) fn take(&self, n: usize) -> bool {
        let mut left = match self.window.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while *left < n {
            if self.closed.load(Ordering::SeqCst) {
                return false;
            }
            // a timeout as well as the notify: a lost wakeup must not park this thread for ever
            left = match self.cv.wait_timeout(left, Duration::from_secs(5)) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        *left -= n;
        true
    }

    fn give(&self, n: u64) {
        {
            let mut left = match self.window.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *left += n as usize;
        }
        self.cv.notify_all();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }
}

pub(crate) struct HubState {
    cfg: Config,
    fingerprint: String,
    fingerprint_raw: [u8; 32],
    store: Store,
    peers: HashMap<u64, Peer>,
    next_peer: u64,
    qr_tokens: HashMap<String, Instant>,
    pin: Option<PendingPin>,
    lease: Option<Lease>,
    /// Devices that asked for the lease while another holds it.
    pending_requests: HashMap<DeviceId, PendingRequest>,
    /// Epoch whose holder stopped answering a handover prompt: treat it as unreachable until the
    /// lease changes.
    unresponsive_epoch: Option<u64>,
}

impl HubState {
    fn new(cfg: Config, store: Store, fingerprint: String, fingerprint_raw: [u8; 32]) -> HubState {
        let restored = store_lease(&store);
        HubState {
            cfg,
            fingerprint,
            fingerprint_raw,
            store,
            peers: HashMap::new(),
            next_peer: 0,
            qr_tokens: HashMap::new(),
            pin: None,
            lease: restored,
            pending_requests: HashMap::new(),
            unresponsive_epoch: None,
        }
    }

    // ---- plumbing -------------------------------------------------------------------------

    fn send(&self, peer: u64, msg: HubMsg) {
        if let Some(p) = self.peers.get(&peer) {
            let _ = p.tx.send(msg);
        }
    }

    fn send_device(&self, device: &DeviceId, msg: HubMsg) {
        for p in self.peers.values() {
            if p.device.as_ref() == Some(device) {
                let _ = p.tx.send(msg.clone());
            }
        }
    }

    fn broadcast(&self, msg: &HubMsg, except: Option<&DeviceId>) {
        for p in self.peers.values() {
            if p.device.is_none() || p.device.as_ref() == except {
                continue;
            }
            let _ = p.tx.send(msg.clone());
        }
    }

    fn online(&self, device: &DeviceId) -> bool {
        self.peers.values().any(|p| p.device.as_ref() == Some(device))
    }

    fn save_lease(&self) {
        let persisted = self.lease.as_ref().map(|l| PersistedLease {
            holder: l.holder.clone(),
            epoch: l.epoch,
            travel: l.travel,
            expires_at: l.expires_at.map(expiry_ms),
            last_write_at: wall_ms(l.last_write_at),
        });
        if let Err(e) = self.store.save_state(persisted.as_ref()) {
            log::warn!("cannot persist lease state: {e}");
        }
    }

    fn lease_info(&self) -> Option<LeaseInfo> {
        let lease = self.lease.as_ref()?;
        let holder_name = self.store.devices.get(&lease.holder).map(|d| d.name.clone()).unwrap_or_else(|| lease.holder.0.clone());
        Some(LeaseInfo {
            holder: lease.holder.clone(),
            holder_name,
            epoch: lease.epoch,
            travel: lease.travel,
            expires_at: lease.expires_at.map(expiry_ms),
            last_write_at: Some(wall_ms(lease.last_write_at)),
        })
    }

    fn device_infos(&self) -> Vec<DeviceInfo> {
        self.store
            .devices
            .values()
            .map(|d| DeviceInfo { device: d.device.clone(), name: d.name.clone(), kind: d.kind, online: self.online(&d.device), at: d.at })
            .collect()
    }

    fn broadcast_lease(&self) {
        let msg = HubMsg::LeaseState { lease: self.lease_info() };
        self.broadcast(&msg, None);
    }

    fn error(&self, peer: u64, code: ErrorCode, message: &str) {
        log::warn!("{}: {code:?}: {message}", self.who(peer));
        self.send(peer, HubMsg::Error { code, message: message.to_string() });
    }

    /// `name (device id)` of a connection, for the log.
    fn who(&self, peer: u64) -> String {
        match self.peers.get(&peer).and_then(|p| p.device.as_ref()) {
            Some(device) => self.name_of(device),
            None => format!("connection {peer}"),
        }
    }

    fn name_of(&self, device: &DeviceId) -> String {
        match self.store.devices.get(device) {
            Some(d) => format!("{} ({})", d.name, device.0),
            None => device.0.clone(),
        }
    }

    /// Whether this connection has authenticated as a paired device.
    fn authenticated(&self, peer: u64) -> bool {
        self.peers.get(&peer).and_then(|p| p.device.as_ref()).is_some()
    }

    // ---- connection life ------------------------------------------------------------------

    fn handle(&mut self, peer: u64, msg: ClientMsg) -> Option<Job> {
        if !self.peers.contains_key(&peer) {
            return None;
        }
        match msg {
            ClientMsg::Pair { pair, name, kind } => self.handle_pair(peer, pair, name, kind),
            ClientMsg::PairConfirm { mac } => self.handle_pair_confirm(peer, &mac),
            ClientMsg::Hello { protocol, device, proof, have, app: _, files, name, kind, caps } => {
                self.handle_hello(peer, protocol, device, proof, have, files, name, kind, caps)
            }
            ClientMsg::Records { epoch, prev, items } => self.handle_records(peer, epoch, prev, items),
            ClientMsg::LeaseRequest { travel } => self.handle_lease_request(peer, travel),
            ClientMsg::LeaseRenew { epoch } => self.handle_lease_renew(peer, epoch),
            ClientMsg::LeaseRelease { epoch, at } => self.handle_lease_release(peer, epoch, at),
            ClientMsg::LeaseForce => self.handle_lease_force(peer),
            ClientMsg::HandoverAnswer { to, accept } => self.handle_handover_answer(peer, to, accept),
            ClientMsg::SnapshotWant => {
                if !self.authenticated(peer) {
                    self.error(peer, ErrorCode::BadProof, "not authenticated");
                    return None;
                }
                let have = self.peers.get(&peer).map(|p| p.have).unwrap_or(Position::ZERO);
                self.send_snapshot_or_error(peer, have);
            }
            ClientMsg::CatchUp => {
                if !self.authenticated(peer) {
                    self.error(peer, ErrorCode::BadProof, "not authenticated");
                    return None;
                }
                // A device that lost the lease alone is not behind: it wants the records after its
                // own position, not a 15 MB snapshot (the copy test fetched five mid-seed).
                let have = self.peers.get(&peer).map(|p| p.have).unwrap_or(Position::ZERO);
                self.catch_up(peer, have);
            }
            ClientMsg::SnapshotPut { epoch, at, snap } => self.handle_snapshot_put(peer, epoch, at, snap),
            ClientMsg::FileWant { hash, offset } => {
                if !self.authenticated(peer) {
                    self.error(peer, ErrorCode::BadProof, "not authenticated");
                    return None;
                }
                return self.handle_file_want(peer, &hash, offset);
            }
            ClientMsg::FileHave { files } => {
                if !self.authenticated(peer) {
                    self.error(peer, ErrorCode::BadProof, "not authenticated");
                    return None;
                }
                return self.handle_file_have(peer, files);
            }
            ClientMsg::FileGone { epoch, files } => {
                if !self.authenticated(peer) {
                    self.error(peer, ErrorCode::BadProof, "not authenticated");
                    return None;
                }
                return self.handle_file_gone(peer, epoch, files);
            }
            ClientMsg::FileChunk { .. } => {
                // never here: the connection loop hands chunks to the upload's writer task before
                // taking the state lock (see `serve_conn`)
            }
            ClientMsg::Credit { bytes } => {
                // downlink flow control: the client wrote that much of the chunks we sent it
                if let Some(p) = self.peers.get(&peer)
                    && let Some(credit) = p.credit.as_ref()
                {
                    credit.give(bytes);
                }
            }
            ClientMsg::Ping { t } => self.send(peer, HubMsg::Pong { t }),
        }
        None
    }

    fn disconnect(&mut self, peer: u64) {
        log::info!("{} disconnected", self.who(peer));
        if let Some(p) = self.peers.remove(&peer)
            && let Some(device) = p.device
        {
            if let Some(credit) = p.credit.as_ref() {
                // a serve thread waits on this credit: it must stop, not park for ever
                credit.close();
            }
            if let Some(lease) = self.lease.as_mut()
                && lease.holder == device
            {
                // a reconnect re-observes this lease and renews at half of what is left: the next
                // interval says nothing about renewal delays
                lease.last_refresh_at = None;
            }
            self.pending_requests.remove(&device);
            if let Some(d) = self.store.devices.get_mut(&device) {
                d.last_seen = unix_ms();
            }
            let _ = self.store.save_devices();
        }
    }

    // ---- pairing --------------------------------------------------------------------------

    fn handle_pair(&mut self, peer: u64, pair: PairMethod, name: String, kind: DeviceKind) {
        if self.peers.get(&peer).and_then(|p| p.device.clone()).is_some() {
            self.error(peer, ErrorCode::Protocol, "connection is already paired");
            return;
        }
        let name = name.trim().to_string();
        if let Some(p) = self.peers.get_mut(&peer) {
            p.pair = Some((name, kind));
        }
        match pair {
            PairMethod::Qr { token } => {
                let valid = self.qr_tokens.remove(&token).is_some_and(|expires| expires > Instant::now());
                if !valid {
                    self.error(peer, ErrorCode::BadPairing, "invalid or expired pairing token");
                    return;
                }
                self.finish_pairing(peer);
            }
            PairMethod::Pin { spake } => self.handle_pin_message(peer, &spake),
        }
    }

    fn finish_pairing(&mut self, peer: u64) -> Option<(DeviceId, String)> {
        let Some((name, kind)) = self.peers.get(&peer).and_then(|p| p.pair.clone()) else {
            self.error(peer, ErrorCode::BadPairing, "pairing was not started");
            return None;
        };
        let (device, secret) = match self.create_device(name, kind) {
            Ok(pair) => pair,
            Err(e) => {
                self.error(peer, ErrorCode::Internal, &format!("cannot store the device: {e}"));
                return None;
            }
        };
        if let Some(p) = self.peers.get_mut(&peer) {
            p.device = Some(device.clone());
            p.pair = None;
        }
        log::info!(
            "paired {} as {}",
            self.name_of(&device),
            match kind {
                DeviceKind::Phone => "a phone",
                DeviceKind::Desktop => "a desktop",
            }
        );
        self.send(peer, HubMsg::Paired { device: device.clone(), secret });
        let policy = match kind {
            DeviceKind::Phone => FilePolicy::Previews,
            DeviceKind::Desktop => FilePolicy::Full,
        };
        let name = self.store.devices.get(&device).map(|d| d.name.clone()).unwrap_or_default();
        self.attach(peer, device.clone(), Position::ZERO, policy);
        Some((device, name))
    }

    fn create_device(&mut self, name: String, kind: DeviceKind) -> std::io::Result<(DeviceId, String)> {
        let id = DeviceId(pairing::device_id()?);
        let secret = STANDARD.encode(pairing::secret()?);
        let name = if name.is_empty() { id.0.clone() } else { name };
        let record = DeviceRec { device: id.clone(), name, kind, secret: secret.clone(), last_seen: unix_ms(), at: Position::ZERO };
        self.store.devices.insert(id.clone(), record);
        self.store.save_devices()?;
        Ok((id, secret))
    }

    fn handle_pin_message(&mut self, peer: u64, spake_b64: &str) {
        let now = Instant::now();
        if let Some(pin) = self.pin.as_ref() {
            if now >= pin.expires_at {
                self.fail_pin("PIN timed out");
            } else if pin.attempts_left == 0 {
                self.fail_pin("too many PIN attempts");
            }
        }
        let Some(pin) = self.pin.as_mut() else {
            self.error(peer, ErrorCode::BadPairing, "no PIN pairing is in progress");
            return;
        };
        let pin_text = pin.pin.clone();
        pin.attempts_left -= 1;
        let Ok(client_msg) = STANDARD.decode(spake_b64) else {
            self.pin_failed("wrong PIN");
            self.error(peer, ErrorCode::BadPairing, "bad SPAKE2 message");
            return;
        };
        let (state, hub_msg) = pairing::spake_start(&pin_text);
        let Some(key) = pairing::spake_finish(state, &client_msg) else {
            self.pin_failed("wrong PIN");
            self.error(peer, ErrorCode::BadPairing, "SPAKE2 exchange failed");
            return;
        };
        if let Some(p) = self.peers.get_mut(&peer) {
            p.pin = Some(PinConfirm { key: key.clone(), client_msg, hub_msg: hub_msg.clone() });
        }
        let mac = pair_mac(&key, PairSide::Hub, &self.fingerprint_raw);
        self.send(peer, HubMsg::PairPin { spake: STANDARD.encode(&hub_msg), mac, id: Some(self.fingerprint.clone()) });
    }

    fn handle_pair_confirm(&mut self, peer: u64, mac: &str) {
        let Some(confirm) = self.peers.get_mut(&peer).and_then(|p| p.pin.take()) else {
            self.error(peer, ErrorCode::BadPairing, "no PIN exchange to confirm");
            return;
        };
        let expected = pair_mac(&confirm.key, PairSide::Client, &self.fingerprint_raw);
        if !ct_eq(expected.as_bytes(), mac.as_bytes()) {
            self.pin_failed("wrong PIN");
            self.error(peer, ErrorCode::BadPairing, "PIN confirmation failed");
            return;
        }
        let verification = pin_verification_code(&self.fingerprint_raw, &confirm.client_msg, &confirm.hub_msg);
        let paired = self.finish_pairing(peer);
        let Some(pin) = self.pin.take() else { return };
        if let Some((device, name)) = paired
            && let Some(tx) = pin.result
        {
            let _ = tx.send(PinOutcome::Paired { device: device.0, name, verification });
        }
    }

    fn pin_failed(&mut self, reason: &str) {
        let exhausted = self.pin.as_ref().is_some_and(|p| p.attempts_left == 0);
        if exhausted {
            self.fail_pin(reason);
        }
    }

    fn fail_pin(&mut self, reason: &str) {
        if let Some(pin) = self.pin.take()
            && let Some(tx) = pin.result
        {
            let _ = tx.send(PinOutcome::Failed(reason.to_string()));
        }
    }

    // ---- auth and catch-up ----------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn handle_hello(
        &mut self,
        peer: u64,
        protocol: u32,
        device: DeviceId,
        proof: String,
        have: Position,
        files: FilePolicy,
        name: Option<String>,
        kind: Option<DeviceKind>,
        caps: Vec<String>,
    ) {
        if !(PROTOCOL_MIN..=PROTOCOL).contains(&protocol) {
            self.error(peer, ErrorCode::Protocol, &format!("protocol {protocol} is not supported (this hub serves {PROTOCOL_MIN}..={PROTOCOL})"));
            return;
        }
        let Some(record) = self.store.devices.get(&device).cloned() else {
            self.error(peer, ErrorCode::BadProof, "unknown device");
            return;
        };
        let Some(nonce) = self.peers.get(&peer).map(|p| p.nonce.clone()) else { return };
        let Ok(secret) = STANDARD.decode(&record.secret) else {
            self.error(peer, ErrorCode::Internal, "stored device secret is not base64");
            return;
        };
        let expected = device_proof(&secret, &nonce);
        if !ct_eq(expected.as_bytes(), proof.as_bytes()) {
            self.error(peer, ErrorCode::BadProof, "bad device proof");
            return;
        }
        if let Some(existing) = self.peers.get(&peer).and_then(|p| p.device.clone())
            && existing != device
        {
            self.error(peer, ErrorCode::Protocol, "connection is already authenticated as another device");
            return;
        }
        if let Some(p) = self.peers.get_mut(&peer) {
            p.device = Some(device.clone());
            p.pin = None;
            p.pair = None;
            p.protocol = Some(protocol);
            p.list_all = caps.iter().any(|c| c == CAP_INDEX);
        }
        // a phone names itself (its model, or the Sync page's rename) without a re-pairing; a
        // desktop keeps the name it was paired under, so a custom one is not overwritten by its
        // hostname on every connection
        let rename = name.filter(|_| kind == Some(DeviceKind::Phone)).map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        if let Some(d) = self.store.devices.get_mut(&device) {
            let mut changed = false;
            if let Some(name) = rename.filter(|n| *n != d.name) {
                log::info!("device {} is now called {name}", d.name);
                d.name = name;
                changed = true;
            }
            if let Some(kind) = kind.filter(|k| *k != d.kind) {
                d.kind = kind;
                changed = true;
            }
            if changed && let Err(e) = self.store.save_devices() {
                log::warn!("cannot persist devices: {e}");
            }
        }
        self.attach(peer, device, have, files);
    }

    fn attach(&mut self, peer: u64, device: DeviceId, have: Position, policy: FilePolicy) {
        if let Some(p) = self.peers.get_mut(&peer) {
            p.device = Some(device.clone());
            p.have = have;
            p.policy = policy;
            if p.flows() {
                if p.credit.is_none() {
                    p.credit = Some(Arc::new(Credit::new(FLOW_WINDOW)));
                }
            } else if let Some(protocol) = p.protocol {
                log::info!("{device:?} speaks protocol {protocol}: file chunks are not flow-controlled");
            }
        }
        if let Some(d) = self.store.devices.get_mut(&device) {
            d.last_seen = unix_ms();
            d.at = have;
        }
        if let Err(e) = self.store.save_devices() {
            log::warn!("cannot persist devices: {e}");
        }
        let head = self.store.head;
        log::info!("{} connected at {} (hub head {})", self.name_of(&device), have.seq, head.seq);
        let lease = self.lease_info();
        let devices = self.device_infos();
        let flow = self.peers.get(&peer).is_some_and(Peer::flows);
        self.send(peer, HubMsg::Welcome { head, lease, devices, flow });
        // the download list follows the policy; a device that asked for the index gets every path
        // (with its hash) so it can want one file, while its policy still says what it keeps
        let files =
            if self.peers.get(&peer).is_some_and(|p| p.list_all) { self.store.files.files(FilePolicy::Full) } else { self.store.files.files(policy) };
        self.send(peer, HubMsg::FileList { files });
        // a device that connects after a removal learns it here, however long ago it happened
        if let Some(p) = self.peers.get(&peer)
            && p.removals()
            && !self.store.files.gone().is_empty()
        {
            let list_all = self.peers.get(&peer).is_some_and(|p| p.list_all);
            let files: Vec<FileRef> =
                self.store.files.gone().iter().filter(|f| list_all || policy == FilePolicy::Full || is_preview(&f.path)).cloned().collect();
            if !files.is_empty() {
                log::info!("telling {} about {} removed path(s)", self.who(peer), files.len());
                self.send(peer, HubMsg::FilesGone { files });
            }
        }
        self.catch_up(peer, have);
    }

    fn catch_up(&mut self, peer: u64, have: Position) {
        if have == self.store.head {
            return;
        }
        let head = self.store.head;
        let base = self.store.base;
        let snapshot_needed = if have.seq >= head.seq {
            // Ahead, or same seq with another checksum: this replica diverged.
            true
        } else if have.seq < base.seq || (have.seq == base.seq && have != base) {
            true
        } else {
            let idx = (have.seq - base.seq) as usize;
            idx > 0 && self.store.positions.get(idx - 1) != Some(&have)
        };
        if snapshot_needed {
            self.send_snapshot_or_error(peer, have);
            return;
        }
        let idx = (have.seq - base.seq) as usize;
        let items = self.store.records[idx..].to_vec();
        if items.is_empty() {
            return;
        }
        if let Some(p) = self.peers.get_mut(&peer) {
            p.have = head;
        }
        self.send(peer, HubMsg::Records { prev: have, items });
    }

    fn send_snapshot_or_error(&mut self, peer: u64, have: Position) {
        if let Some(snap) = self.store.snapshot.clone() {
            let at = self.store.base;
            if let Some(p) = self.peers.get_mut(&peer) {
                p.have = at;
            }
            log::info!("sending the snapshot at {} ({} bytes) to {}", at.seq, snap.len(), self.who(peer));
            self.send(peer, HubMsg::Snapshot { at, snap });
            // The snapshot stops at its base. The records after it are the only way the replica
            // reaches the head — it has no reason to reconnect and ask again — so they follow.
            self.catch_up(peer, at);
        } else if have != self.store.head && have.seq < self.store.head.seq {
            // No snapshot to send; replay from the start of the retained log.
            let base = self.store.base;
            let idx = (have.seq - base.seq) as usize;
            let items = self.store.records.get(idx..).map(<[Record]>::to_vec).unwrap_or_default();
            if !items.is_empty() {
                if let Some(p) = self.peers.get_mut(&peer) {
                    p.have = self.store.head;
                }
                self.send(peer, HubMsg::Records { prev: have, items });
            }
        } else {
            self.error(peer, ErrorCode::Internal, "a snapshot is required but the hub has none");
        }
    }

    // ---- records --------------------------------------------------------------------------

    fn check_holder(&self, peer: u64, epoch: u64) -> Option<DeviceId> {
        let Some(device) = self.peers.get(&peer).and_then(|p| p.device.clone()) else {
            self.error(peer, ErrorCode::BadProof, "not authenticated");
            return None;
        };
        let now = Instant::now();
        let valid = self.lease.as_ref().is_some_and(|l| l.holder == device && l.epoch == epoch && l.expires_at.is_none_or(|e| now < e));
        if valid {
            return Some(device);
        }
        let current = self.lease.as_ref().map(|l| l.epoch).unwrap_or(epoch);
        self.send(peer, HubMsg::LeaseLost { epoch: current, reason: "not the current lease holder".into() });
        self.error(peer, ErrorCode::StaleEpoch, "stale lease epoch");
        None
    }

    fn handle_records(&mut self, peer: u64, epoch: u64, prev: Position, items: Vec<Record>) {
        let Some(device) = self.check_holder(peer, epoch) else { return };
        if prev != self.store.head {
            self.error(peer, ErrorCode::PositionMismatch, "prev is not the hub head; catch up first");
            return;
        }
        if items.is_empty() {
            self.send(peer, HubMsg::Ack { at: self.store.head });
            return;
        }
        if items.iter().any(|r| r.line.contains('\n')) {
            self.error(peer, ErrorCode::Protocol, "a record line contains a newline");
            return;
        }
        let mut cursor = prev;
        for record in &items {
            match cursor.advance(record) {
                Ok(next) => cursor = next,
                Err(_) => {
                    self.error(peer, ErrorCode::PositionMismatch, "records are not consecutive");
                    return;
                }
            }
        }
        let head = match self.store.append(&items) {
            Ok(head) => head,
            Err(e) => {
                self.error(peer, ErrorCode::Internal, &format!("cannot append records: {e}"));
                return;
            }
        };
        if let Some(lease) = self.lease.as_mut() {
            lease.last_write_at = Instant::now();
        }
        if let Some(d) = self.store.devices.get_mut(&device) {
            d.at = head;
            d.last_seen = unix_ms();
        }
        self.send(peer, HubMsg::Ack { at: head });
        let msg = HubMsg::Records { prev, items };
        self.broadcast(&msg, Some(&device));
    }

    fn handle_snapshot_put(&mut self, peer: u64, epoch: u64, at: Position, snap: String) {
        let Some(device) = self.check_holder(peer, epoch) else { return };
        // shortcut: this write and fsync (14.79 MB for the copy test's library, seconds on its
        // disk) run under the state lock. It is once per seed, before any file traffic; move it to
        // a job that acks afterwards if a snapshot put ever coincides with an import.
        // The holder's snapshot is its own content: it starts an empty hub (a library whose log was
        // compacted has no records to resend) and repairs a hub that lost its tail. It may never be
        // behind what the hub already holds.
        if at.seq < self.store.head.seq {
            self.error(peer, ErrorCode::PositionMismatch, "snapshot position is not the hub head");
            return;
        }
        if let Err(e) = self.store.put_snapshot(at, snap.clone()) {
            self.error(peer, ErrorCode::Internal, &format!("cannot store the snapshot: {e}"));
            return;
        }
        log::info!("{} seeded the snapshot at {} ({} bytes)", self.name_of(&device), at.seq, snap.len());
        self.send(peer, HubMsg::Ack { at });
        let msg = HubMsg::Snapshot { at, snap };
        for p in self.peers.values() {
            if p.device.is_none() || p.device.as_ref() == Some(&device) {
                continue;
            }
            let _ = p.tx.send(msg.clone());
        }
        for p in self.peers.values_mut() {
            if p.device.is_some() {
                p.have = at;
            }
        }
    }

    // ---- lease ----------------------------------------------------------------------------

    fn grant(&mut self, device: DeviceId, travel: bool, displaced: &str) {
        let previous = self.lease.take();
        let epoch = self.store.epoch + 1;
        self.store.epoch = epoch;
        let now = Instant::now();
        let expires_at = if travel { None } else { Some(now + self.cfg.ttl) };
        self.lease = Some(Lease { holder: device.clone(), epoch, travel, expires_at, last_write_at: now, last_refresh_at: Some(now) });
        self.pending_requests.clear();
        self.unresponsive_epoch = None;
        self.save_lease();
        log::info!("lease epoch {epoch} granted to {}{}", self.name_of(&device), if travel { " (travel)" } else { "" });
        let ttl_ms = if travel { None } else { Some(self.cfg.ttl.as_millis() as u64) };
        self.send_device(&device, HubMsg::LeaseGranted { epoch, travel, ttl_ms });
        if let Some(prev) = previous
            && prev.holder != device
        {
            self.send_device(&prev.holder, HubMsg::LeaseLost { epoch: prev.epoch, reason: displaced.to_string() });
        }
        self.broadcast_lease();
    }

    fn refresh_grant(&mut self, device: DeviceId) {
        let now = Instant::now();
        let Some(lease) = self.lease.as_mut() else { return };
        if lease.holder != device {
            return;
        }
        // How much TTL was left when this renewal arrived is the number that matters: the client
        // goes read-only below 2 s, so a renewal queued behind upload chunks arrives late and
        // eventually too late (the 52 GB seed: ~33 MB of chunks in front of each renewal).
        let left = lease.expires_at.map(|e| e.saturating_duration_since(now).as_secs_f64());
        let gap = lease.last_refresh_at.map(|last| now.saturating_duration_since(last).as_secs_f64());
        let (epoch, travel) = (lease.epoch, lease.travel);
        if !lease.travel {
            lease.expires_at = Some(now + self.cfg.ttl);
        }
        lease.last_refresh_at = Some(now);
        let name = self.name_of(&device);
        let left = match left {
            Some(left) => format!("{left:.1} s left"),
            None => "travel".into(),
        };
        match gap {
            Some(gap) => log::info!("lease epoch {epoch} refreshed for {name} after {gap:.1} s with {left}"),
            None => log::info!("lease epoch {epoch} refreshed for {name} with {left} (after a reconnect)"),
        }
        let ttl_ms = if travel { None } else { Some(self.cfg.ttl.as_millis() as u64) };
        self.send_device(&device, HubMsg::LeaseGranted { epoch, travel, ttl_ms });
    }

    fn handle_lease_request(&mut self, peer: u64, travel: bool) {
        let Some(device) = self.peers.get(&peer).and_then(|p| p.device.clone()) else {
            self.error(peer, ErrorCode::BadProof, "not authenticated");
            return;
        };
        let now = Instant::now();
        let current = self.lease.as_ref().map(|l| (l.holder.clone(), l.epoch, l.travel, l.expires_at, l.last_write_at));
        if let Some((holder, held_epoch, held_travel, expires_at, last_write_at)) = current {
            if holder == device {
                self.refresh_grant(device);
                return;
            }
            match expires_at {
                Some(expires) if now >= expires => {
                    if now < expires + self.cfg.lock_delay {
                        let holder = self.lease_info();
                        self.send(peer, HubMsg::LeaseDenied { holder, reason: "lock delay after the holder expired".into() });
                        return;
                    }
                    // Expired and past the lock delay: grant below.
                }
                _ => {
                    if self.unresponsive_epoch == Some(held_epoch) {
                        let holder = self.lease_info();
                        self.send(peer, HubMsg::LeaseDenied { holder, reason: "the holder is not answering; wait for expiry or force".into() });
                        return;
                    }
                    if held_travel {
                        self.send(peer, HubMsg::LeaseDenied { holder: self.lease_info(), reason: "the holder has a travel lease".into() });
                        return;
                    }
                    if !self.online(&holder) {
                        self.send(peer, HubMsg::LeaseDenied { holder: self.lease_info(), reason: "holder is offline".into() });
                        return;
                    }
                    if self.pending_requests.contains_key(&device) {
                        let holder = self.lease_info();
                        self.send(peer, HubMsg::LeaseDenied { holder, reason: "a handover request is already pending".into() });
                        return;
                    }
                    // An online holder is never displaced without its answer: idle holders get an
                    // automatic prompt (flush + accept), active holders a user prompt.
                    let idle = now.duration_since(last_write_at) >= self.cfg.idle;
                    let auto_deadline = if idle { Some(now + self.cfg.handover_wait) } else { None };
                    let from_name = self.store.devices.get(&device).map(|d| d.name.clone()).unwrap_or_default();
                    self.pending_requests.insert(device.clone(), PendingRequest { travel, auto_deadline });
                    self.send_device(&holder, HubMsg::HandoverPrompt { from: device, from_name, auto: idle });
                    let holder = self.lease_info();
                    let reason =
                        if idle { "the idle holder was asked to hand over without a prompt" } else { "holder is active; handover requested" };
                    self.send(peer, HubMsg::LeaseDenied { holder, reason: reason.into() });
                    return;
                }
            }
        }
        self.grant(device, travel, "lease taken over by another device");
    }

    fn handle_lease_renew(&mut self, peer: u64, epoch: u64) {
        let Some(device) = self.peers.get(&peer).and_then(|p| p.device.clone()) else {
            self.error(peer, ErrorCode::BadProof, "not authenticated");
            return;
        };
        let now = Instant::now();
        let valid = self.lease.as_ref().is_some_and(|l| l.holder == device && l.epoch == epoch && l.expires_at.is_none_or(|e| now < e));
        if valid {
            // The holder is alive: a stale automatic-prompt timeout no longer applies.
            self.unresponsive_epoch = None;
            self.refresh_grant(device);
            return;
        }
        let current = self.lease.as_ref().map(|l| l.epoch).unwrap_or(epoch);
        self.send(peer, HubMsg::LeaseLost { epoch: current, reason: "lease expired or was taken".into() });
    }

    fn handle_lease_release(&mut self, peer: u64, epoch: u64, at: Position) {
        let Some(device) = self.peers.get(&peer).and_then(|p| p.device.clone()) else { return };
        let Some(lease) = &self.lease else {
            self.send(peer, HubMsg::LeaseLost { epoch, reason: "there is no lease to release".into() });
            return;
        };
        if lease.holder != device || lease.epoch != epoch {
            self.send(peer, HubMsg::LeaseLost { epoch: lease.epoch, reason: "not the current lease holder".into() });
            return;
        }
        if at != self.store.head {
            self.error(peer, ErrorCode::PositionMismatch, "release position is not the hub head");
            return;
        }
        log::info!("lease epoch {epoch} released by {}", self.name_of(&device));
        self.lease = None;
        self.pending_requests.clear();
        self.unresponsive_epoch = None;
        self.save_lease();
        self.broadcast_lease();
    }

    fn handle_lease_force(&mut self, peer: u64) {
        let Some(device) = self.peers.get(&peer).and_then(|p| p.device.clone()) else {
            self.error(peer, ErrorCode::BadProof, "not authenticated");
            return;
        };
        if let Some(lease) = &self.lease {
            if lease.holder == device {
                self.refresh_grant(device);
                return;
            }
            let now = Instant::now();
            let can_break = lease.travel || lease.expires_at.is_some_and(|e| now >= e + self.cfg.lock_delay);
            if !can_break {
                let reason = match lease.expires_at {
                    Some(e) if now >= e => "lock delay after the holder expired",
                    _ => "the holder still holds the lease",
                };
                self.send(peer, HubMsg::LeaseDenied { holder: self.lease_info(), reason: reason.into() });
                return;
            }
        }
        self.grant(device, false, "lease force-taken");
    }

    fn handle_handover_answer(&mut self, peer: u64, to: DeviceId, accept: bool) {
        let Some(device) = self.peers.get(&peer).and_then(|p| p.device.clone()) else { return };
        if !self.lease.as_ref().is_some_and(|l| l.holder == device) {
            self.error(peer, ErrorCode::NotHolder, "only the holder answers a handover prompt");
            return;
        }
        let Some(pending) = self.pending_requests.remove(&to) else {
            self.error(peer, ErrorCode::Protocol, "no handover request from that device");
            return;
        };
        if accept {
            self.grant(to, pending.travel, "handover accepted by the holder");
        } else {
            let holder = self.lease_info();
            self.send_device(&to, HubMsg::LeaseDenied { holder, reason: "the holder refused the handover".into() });
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        // An idle holder that did not answer its automatic prompt in time is treated as
        // unreachable: the requester must wait for expiry + lock delay, or force.
        let epoch = self.lease.as_ref().map(|l| l.epoch);
        let overdue: Vec<DeviceId> = self
            .pending_requests
            .iter()
            .filter(|(_, request)| request.auto_deadline.is_some_and(|deadline| now >= deadline))
            .map(|(device, _)| device.clone())
            .collect();
        for device in overdue {
            self.pending_requests.remove(&device);
            self.unresponsive_epoch = epoch;
            let holder = self.lease_info();
            self.send_device(
                &device,
                HubMsg::LeaseDenied { holder, reason: "the holder did not answer the handover prompt; wait for expiry or force".into() },
            );
        }
        let expired = match self.lease.as_ref().and_then(|l| l.expires_at) {
            Some(expires) if now >= expires + self.cfg.lock_delay => self.lease.as_ref().map(|l| (l.holder.clone(), l.epoch)),
            _ => None,
        };
        if let Some((holder, epoch)) = expired {
            log::info!("lease epoch {epoch} of {} expired", self.name_of(&holder));
            self.lease = None;
            self.pending_requests.clear();
            self.unresponsive_epoch = None;
            self.save_lease();
            self.broadcast_lease();
            self.send_device(&holder, HubMsg::LeaseLost { epoch, reason: "lease expired".into() });
        }
        self.qr_tokens.retain(|_, expires| *expires > now);
        if self.pin.as_ref().is_some_and(|p| now >= p.expires_at) {
            self.fail_pin("PIN timed out");
        }
    }

    // ---- files ----------------------------------------------------------------------------

    fn handle_file_have(&mut self, peer: u64, files: Vec<FileRef>) -> Option<Job> {
        let mut changed = false;
        let mut added = Vec::new();
        let mut wants = Vec::new();
        for reference in files {
            if !valid_hash(&reference.hash) {
                self.error(peer, ErrorCode::Protocol, "file hash is not a lowercase sha256");
                continue;
            }
            if self.store.files.has(&reference.hash) {
                if self.store.files.add_ref(reference.clone()) {
                    changed = true;
                    added.push(reference.hash.clone());
                }
            } else {
                self.store.files.add_pending(&reference);
                wants.push(reference.hash);
            }
        }
        let mut save = None;
        if changed {
            // the content is already stored: a crash before this index write only costs a path
            // refresh on the holder's next scan, so the save goes to a blocking thread
            save = self.store.files.save_json().ok().map(|(version, index, gone)| Job::SaveFiles { version, index, gone });
            // a new path for content that was removed (a move): the removal goes out first, so a
            // replica moves its copy to the trash and then takes those bytes for the new path
            let moved = self.store.files.gone_with_hashes(added.iter().map(String::as_str));
            if !moved.is_empty() {
                self.announce_gone(moved);
            }
            self.broadcast_files();
        }
        if !wants.is_empty() {
            log::info!("{} announced files; asking for {} the hub lacks", self.who(peer), wants.len());
        }
        for hash in wants {
            let offset = self.store.files.partial_len(&hash);
            if offset > 0 {
                log::info!("resuming {hash} from byte {offset} of {}", self.who(peer));
            }
            self.send(peer, HubMsg::FileWant { hash, offset });
        }
        save
    }

    /// The lease holder's tree no longer has these paths. Only the holder may remove: a replica is
    /// read-only by construction, and a stale holder (another epoch) must not prune what the
    /// current one added. A move is a removal at the old path plus a `FileHave` at the new one; the
    /// content stays as long as a path references it, so the move costs no transfer.
    fn handle_file_gone(&mut self, peer: u64, epoch: u64, files: Vec<FileRef>) -> Option<Job> {
        let device = self.peers.get(&peer).and_then(|p| p.device.clone())?;
        if !self.lease.as_ref().is_some_and(|l| l.holder == device && l.epoch == epoch) {
            self.error(peer, ErrorCode::NotHolder, "only the lease holder removes files");
            return None;
        }
        let mut removed = Vec::new();
        for reference in files {
            if !valid_hash(&reference.hash) {
                self.error(peer, ErrorCode::Protocol, "file hash is not a lowercase sha256");
                continue;
            }
            if let Some(gone) = self.store.files.remove_path(&reference.path) {
                log::info!("removed {} ({}) from the index at the holder's request", gone.path, gone.hash);
                removed.push(gone);
            }
        }
        if removed.is_empty() {
            return None;
        }
        self.announce_gone(removed);
        self.store.files.save_json().ok().map(|(version, index, gone)| Job::SaveFiles { version, index, gone })
    }

    /// Tell every device that can decode it that these paths are gone. A protocol-1 or -2 client
    /// has no such message: it keeps whatever it has, as before, until it is rebuilt.
    fn announce_gone(&self, files: Vec<FileRef>) {
        for p in self.peers.values() {
            if p.device.is_none() || !p.removals() {
                continue;
            }
            let files: Vec<FileRef> = files.iter().filter(|f| p.policy == FilePolicy::Full || is_preview(&f.path)).cloned().collect();
            if !files.is_empty() {
                let _ = p.tx.send(HubMsg::FilesGone { files });
            }
        }
    }

    /// Check that this connection may upload `hash`; the bytes themselves go to the upload's writer
    /// task, outside the lock (see [`write_upload`]).
    fn begin_chunk(&mut self, peer: u64, hash: &str) -> bool {
        if !self.authenticated(peer) {
            self.error(peer, ErrorCode::BadProof, "not authenticated");
            return false;
        }
        if !valid_hash(hash) {
            self.error(peer, ErrorCode::Protocol, "file chunk names a hash that is not a lowercase sha256");
            return false;
        }
        true
    }

    /// A finished upload, in memory: index it and hand back the entry and the index JSON. The
    /// caller writes the JSON and then tells the replicas (see [`files::write_index`]): the write is
    /// a full file plus an fsync, which must not happen under the state lock.
    fn file_stored(&mut self, peer: u64, hash: &str, size: u64) -> Option<(FileRef, u64, Vec<u8>, Vec<u8>)> {
        let announced = self.store.files.take_pending(hash);
        let reference = FileRef { path: announced.map(|f| f.path).unwrap_or_default(), hash: hash.to_string(), size };
        log::info!("stored {} ({} bytes) from {}", if reference.path.is_empty() { hash } else { reference.path.as_str() }, size, self.who(peer));
        if !self.store.files.add_ref(reference.clone()) {
            return None;
        }
        let (version, index, gone) = self.store.files.save_json().ok()?;
        Some((reference, version, index, gone))
    }

    /// The index is durable: tell the replicas about that one file (a full list per stored file is
    /// 400 KB × 2658 files). The sender hears about it too, even when its policy keeps the path
    /// out of its list: that is how it learns the hub has what it just sent (its upload badge).
    fn announce_stored(&mut self, from: u64, reference: FileRef) {
        for (&id, p) in &self.peers {
            if p.device.is_some() && (id == from || p.policy == FilePolicy::Full || is_preview(&reference.path)) {
                let _ = p.tx.send(HubMsg::FileList { files: vec![reference.clone()] });
            }
        }
    }

    fn handle_file_want(&mut self, peer: u64, hash: &str, offset: u64) -> Option<Job> {
        let Some(size) = self.store.files.size_of(hash) else {
            self.error(peer, ErrorCode::UnknownFile, "the hub does not have that file");
            return None;
        };
        if offset > size {
            self.error(peer, ErrorCode::Protocol, "file offset is past the end");
            return None;
        }
        log::info!("sending {hash} ({size} bytes, from {offset}) to {}", self.who(peer));
        Some(Job::Serve { hash: hash.to_string(), offset })
    }

    fn broadcast_files(&self) {
        for p in self.peers.values() {
            if p.device.is_none() {
                continue;
            }
            let files = self.store.files.files(p.policy);
            let _ = p.tx.send(HubMsg::FileList { files });
        }
    }

    // ---- admin ----------------------------------------------------------------------------

    pub(crate) fn admin_simple(&mut self, request: &Value) -> Value {
        match request["cmd"].as_str().unwrap_or("") {
            "status" => self.admin_status(),
            "devices" => json!({ "ok": true, "devices": self.device_json() }),
            "revoke" => self.admin_revoke(request["device"].as_str().unwrap_or("")),
            "rename" => self.admin_rename(request["device"].as_str().unwrap_or(""), request["name"].as_str().unwrap_or("")),
            "lease-release" => self.admin_lease_release(),
            "pair-qr" => self.admin_pair_qr(request["host"].as_str().unwrap_or(""), request["port"].as_u64()),
            other => json!({ "ok": false, "error": format!("unknown command {other:?}") }),
        }
    }

    /// The effective configuration, for the admin UI's read-only settings page. No secret is in
    /// here: the device secrets and the account live in files, and the setup token is never shown.
    pub(crate) fn admin_settings(&self) -> Value {
        let admin = self.cfg.admin.as_ref();
        json!({
            "name": self.cfg.name,
            "listen": self.cfg.listen.to_string(),
            "admin_listen": admin.map(|a| a.listen.to_string()).unwrap_or_else(|| "off".into()),
            "fingerprint": self.fingerprint,
            "protocol": PROTOCOL,
            "lease_ttl_ms": self.cfg.ttl.as_millis() as u64,
            "lock_delay_ms": self.cfg.lock_delay.as_millis() as u64,
            "idle_ms": self.cfg.idle.as_millis() as u64,
            "handover_wait_ms": self.cfg.handover_wait.as_millis() as u64,
            "qr_ttl_s": self.cfg.qr_ttl.as_secs(),
            "pin_ttl_s": self.cfg.pin_ttl.as_secs(),
            "pin_attempts": self.cfg.pin_attempts,
            "session_ttl_s": admin.map(|a| a.session_ttl.as_secs()).unwrap_or(0),
            "secure_cookies": admin.is_some_and(|a| a.secure_cookies),
            "gc_grace_s": admin.map(|a| a.gc_grace.as_secs()).unwrap_or(0),
            "version": env!("CARGO_PKG_VERSION"),
        })
    }

    /// Every hash a path in the index references: the protected set an online clean-up may not
    /// touch. Read under the state lock so a move (remove + add) is seen before or after, never
    /// between.
    pub(crate) fn file_hashes(&self) -> Vec<String> {
        self.store.files.files(FilePolicy::Full).into_iter().map(|file| file.hash).collect()
    }

    fn admin_rename(&mut self, device: &str, name: &str) -> Value {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
            return json!({ "ok": false, "error": "a device name is 1 to 64 printable characters" });
        }
        let id = DeviceId(device.trim().to_string());
        let Some(record) = self.store.devices.get_mut(&id) else {
            return json!({ "ok": false, "error": "unknown device" });
        };
        let previous = std::mem::replace(&mut record.name, name.to_string());
        if let Err(e) = self.store.save_devices() {
            if let Some(record) = self.store.devices.get_mut(&id) {
                record.name = previous;
            }
            return json!({ "ok": false, "error": format!("cannot save devices: {e}") });
        }
        log::info!("device {device} renamed to {name:?} by the administrator");
        json!({ "ok": true })
    }

    /// Release the lease as the holder would: the holder is told it lost it and stops writing, the
    /// epoch is spent, and the next request gets a fresh one.
    fn admin_lease_release(&mut self) -> Value {
        let Some(lease) = self.lease.take() else {
            return json!({ "ok": false, "error": "no device holds the lease" });
        };
        self.pending_requests.clear();
        self.unresponsive_epoch = None;
        self.save_lease();
        log::info!("lease epoch {} of {} released by the administrator", lease.epoch, self.name_of(&lease.holder));
        self.broadcast_lease();
        self.send_device(&lease.holder, HubMsg::LeaseLost { epoch: lease.epoch, reason: "released by the administrator".into() });
        json!({ "ok": true, "epoch": lease.epoch })
    }

    fn admin_status(&self) -> Value {
        json!({
            "ok": true,
            "name": self.cfg.name,
            "listen": self.cfg.listen.to_string(),
            "tls": self.cfg.tls.as_str(),
            "ws_path": self.cfg.ws_path,
            "pair_trust": self.cfg.pair_trust,
            "fingerprint": self.fingerprint,
            "head": self.store.head,
            "base": self.store.base,
            "records": self.store.records.len(),
            "snapshot": self.store.snapshot.is_some(),
            "files": self.store.files.files(FilePolicy::Full).len(),
            "epoch": self.store.epoch,
            "public_url": self.cfg.public_url.as_ref().map(|(host, port)| format!("{host}:{port}")),
            "max_message": self.cfg.max_frame,
            "lease": self.lease_info(),
            "devices": self.device_json(),
        })
    }

    fn device_json(&self) -> Vec<Value> {
        self.store
            .devices
            .values()
            .map(|d| {
                // A replica applies records without telling the hub, so its stored position only
                // moves on connect: while it is here, show what the hub has actually sent it.
                let at = self.peers.values().find(|p| p.device.as_ref() == Some(&d.device)).map_or(d.at, |p| p.have);
                json!({
                    "device": d.device.0,
                    "name": d.name,
                    "kind": d.kind,
                    "online": self.online(&d.device),
                    "at": at,
                    "last_seen": d.last_seen,
                })
            })
            .collect()
    }

    fn admin_revoke(&mut self, device: &str) -> Value {
        let id = DeviceId(device.to_string());
        if self.store.devices.remove(&id).is_none() {
            return json!({ "ok": false, "error": "unknown device" });
        }
        if self.lease.as_ref().is_some_and(|l| l.holder == id) {
            self.lease = None;
            self.pending_requests.clear();
            self.unresponsive_epoch = None;
            self.save_lease();
            self.broadcast_lease();
        }
        let peers: Vec<u64> = self.peers.iter().filter(|(_, p)| p.device.as_ref() == Some(&id)).map(|(k, _)| *k).collect();
        for peer in &peers {
            self.error(*peer, ErrorCode::BadProof, "device revoked");
        }
        for peer in peers {
            self.peers.remove(&peer);
        }
        if let Err(e) = self.store.save_devices() {
            return json!({ "ok": false, "error": format!("cannot save devices: {e}") });
        }
        json!({ "ok": true })
    }

    /// `host` (and `port`, when the proxy answers on another one than the hub listens on) is where
    /// the device should reach the hub; the link carries what it must trust there.
    fn admin_pair_qr(&mut self, host: &str, port: Option<u64>) -> Value {
        // An empty host means "the address this hub advertises": the tunnel's public host when one
        // is configured, the loopback address otherwise (the CLI fills in the LAN guess). Without a
        // port, the public port applies to the public host — the admin UI knows only the Host the
        // proxy forwarded, which usually carries no port.
        let host = match (host.is_empty(), &self.cfg.public_url) {
            (false, _) => host.to_string(),
            (true, Some((public_host, _))) => public_host.clone(),
            (true, None) => "127.0.0.1".to_string(),
        };
        let port = match port {
            Some(port) => port,
            None => match &self.cfg.public_url {
                Some((public_host, public_port)) if *public_host == host => u64::from(*public_port),
                _ => u64::from(self.cfg.listen.port()),
            },
        };
        match pairing::token() {
            Ok(token) => {
                self.qr_tokens.insert(token.clone(), Instant::now() + self.cfg.qr_ttl);
                let port = match u16::try_from(port) {
                    Ok(port) => port,
                    Err(_) => return json!({ "ok": false, "error": format!("bad pairing port {port}") }),
                };
                let link = PairLink {
                    host: host.to_string(),
                    port,
                    path: self.cfg.ws_path.clone(),
                    token: token.clone(),
                    trust: self.cfg.pair_trust,
                    fingerprint: (self.cfg.pair_trust == TrustMode::Pinned).then(|| self.fingerprint.clone()),
                };
                json!({
                    "ok": true,
                    "url": link.to_url(),
                    "token": token,
                    "fingerprint": self.fingerprint,
                    "trust": self.cfg.pair_trust,
                    "expires_in": self.cfg.qr_ttl.as_secs(),
                })
            }
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        }
    }

    pub(crate) fn start_pin(&mut self) -> Result<(Value, oneshot::Receiver<PinOutcome>), String> {
        if let Some(old) = self.pin.take()
            && let Some(tx) = old.result
        {
            let _ = tx.send(PinOutcome::Failed("superseded by a new PIN".into()));
        }
        let pin = pairing::pin().map_err(|e| e.to_string())?;
        let (tx, rx) = oneshot::channel();
        self.pin = Some(PendingPin {
            pin: pin.clone(),
            expires_at: Instant::now() + self.cfg.pin_ttl,
            attempts_left: self.cfg.pin_attempts,
            result: Some(tx),
        });
        let line = json!({
            "ok": true,
            "pin": pin,
            "expires_in": self.cfg.pin_ttl.as_secs(),
            "attempts": self.cfg.pin_attempts,
            "fingerprint": self.fingerprint,
        });
        Ok((line, rx))
    }
}

// ---- server ---------------------------------------------------------------------------------

pub struct Hub {
    state: Arc<Mutex<HubState>>,
    addr: SocketAddr,
    fingerprint: String,
    data_dir: PathBuf,
    shutdown: broadcast::Sender<()>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    web: Option<Arc<crate::web::WebState>>,
    web_addr: Option<SocketAddr>,
}

impl Hub {
    pub async fn start(config: Config, data_dir: impl Into<PathBuf>) -> std::io::Result<Hub> {
        let data_dir = data_dir.into();
        tls::install_crypto_provider();
        fs::create_dir_all(&data_dir)?;
        let _ = fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700));
        // The identity is the hub's certificate even when it does not terminate TLS itself: PIN
        // pairing binds it, and a WebPKI client checks the hub's pairing MAC against it.
        let identity = tls::ensure_identity(&data_dir)?;
        let store = Store::open(&data_dir)?;
        let listener = TcpListener::bind(config.listen).await?;
        let addr = listener.local_addr()?;
        let mut config = config;
        config.listen = addr;
        let admin = config.admin.clone();
        if config.ws_path.trim().is_empty() {
            config.ws_path = WS_PATH.to_string();
        }
        if !config.ws_path.starts_with('/') {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("the websocket path {:?} must start with /", config.ws_path)));
        }
        if config.tls == TlsMode::None && !private_address(addr.ip()) {
            log::warn!("the hub serves plain WebSocket on {addr}: keep it on a loopback or private address and put the TLS proxy in front");
        }
        let acceptor = match config.tls {
            TlsMode::SelfSigned => Some(tokio_rustls::TlsAcceptor::from(tls::server_config(&identity)?)),
            TlsMode::None => None,
        };
        let fingerprint = identity.fingerprint.clone();
        if let Some((host, port)) = &config.public_url {
            log::info!(
                "public URL: {host}:{port} — pairing QRs advertise it; a TLS-terminating tunnel (Tailscale Serve/Funnel, Cloudflare) needs the client's public-certificate trust mode"
            );
        } else {
            log::info!("public URL: none (pairing QRs use the LAN address; see docs/tunnels.md)");
        }
        let state = Arc::new(Mutex::new(HubState::new(config, store, fingerprint.clone(), identity.fingerprint_raw)));
        let (shutdown, _) = broadcast::channel::<()>(1);
        // Bind the admin UI before anything else is spawned: a port already in use is a start
        // failure, not a hub with a silently missing UI.
        let (web, web_addr, web_task) = match admin {
            Some(admin) => {
                let (web, web_addr, task) = crate::web::start(Arc::clone(&state), &data_dir, &admin, shutdown.subscribe()).await?;
                (Some(web), Some(web_addr), Some(task))
            }
            None => (None, None, None),
        };
        let mut tasks = vec![
            tokio::spawn(accept_loop(state.clone(), listener, acceptor, shutdown.subscribe())),
            tokio::spawn(lease_ticker(state.clone(), shutdown.subscribe())),
            tokio::spawn(admin_loop(state.clone(), data_dir.join(ADMIN_SOCKET), shutdown.subscribe())),
        ];
        if let Some(task) = web_task {
            tasks.push(task);
        }
        Ok(Hub { state, addr, fingerprint, data_dir, shutdown, tasks: Mutex::new(tasks), web, web_addr })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Where the HTTP admin UI is listening, if it was started.
    pub fn admin_web_addr(&self) -> Option<SocketAddr> {
        self.web_addr
    }

    /// The one-time token for the first-run setup page, while no administrator account exists.
    pub fn setup_token(&self) -> Option<String> {
        self.web.as_ref().and_then(|web| web.setup_token())
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Run a command that answers with one JSON line (everything except `pair-pin`).
    pub fn admin(&self, request: Value) -> Value {
        lock(&self.state).admin_simple(&request)
    }

    /// Begin PIN pairing; the receiver resolves on success, exhaustion, timeout or replacement.
    pub fn start_pin(&self) -> Result<(Value, oneshot::Receiver<PinOutcome>), String> {
        lock(&self.state).start_pin()
    }

    /// Remove store blobs no index path references, without stopping the hub. Blobs younger than
    /// `grace` are kept (see [`files::gc_online`]); referenced content is never removed.
    pub async fn gc_online(&self, grace: Duration) -> std::io::Result<files::GcReport> {
        gc_shared(&self.state, &self.data_dir, grace).await
    }

    pub async fn stop(self) {
        let _ = self.shutdown.send(());
        let tasks = match self.tasks.into_inner() {
            Ok(tasks) => tasks,
            Err(poisoned) => poisoned.into_inner(),
        };
        for task in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
        let _ = fs::remove_file(self.data_dir.join(ADMIN_SOCKET));
    }
}

async fn accept_loop(
    state: Arc<Mutex<HubState>>,
    listener: TcpListener,
    acceptor: Option<tokio_rustls::TlsAcceptor>,
    mut shutdown: broadcast::Receiver<()>,
) {
    loop {
        tokio::select! {
            _ = shutdown.recv() => break,
            accepted = listener.accept() => match accepted {
                Ok((tcp, _)) => {
                    let state = state.clone();
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        match acceptor {
                            Some(acceptor) => match acceptor.accept(tcp).await {
                                Ok(tls) => serve_conn(state, tls).await,
                                Err(e) => log::info!("TLS handshake failed: {e}"),
                            },
                            None => serve_conn(state, tcp).await,
                        }
                    });
                }
                Err(e) => {
                    log::warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
        }
    }
}

async fn serve_conn<S>(state: Arc<Mutex<HubState>>, stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (max_frame, want_path) = {
        let st = lock(&state);
        (st.cfg.max_frame, st.cfg.ws_path.clone())
    };
    let config = WebSocketConfig::default().max_message_size(Some(max_frame)).max_frame_size(Some(max_frame));
    // The proxy routes one path here; a handshake asking for another is refused (and a proxy that
    // forwards everything still leaves one address where only the sync WebSocket answers).
    #[allow(clippy::result_large_err)] // tungstenite's own refusal type, returned once per bad handshake
    let check_path = move |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
        if req.uri().path() == want_path.as_str() {
            Ok(response)
        } else {
            log::info!("WebSocket handshake for {} refused: this hub serves {want_path}", req.uri().path());
            let mut refusal = ErrorResponse::new(Some(format!("this hub serves {want_path}")));
            *refusal.status_mut() = StatusCode::NOT_FOUND;
            Err(refusal)
        }
    };
    let ws: WebSocketStream<S> = match tokio_tungstenite::accept_hdr_async_with_config(stream, check_path, Some(config)).await {
        Ok(ws) => ws,
        Err(e) => {
            log::info!("WebSocket handshake failed: {e}");
            return;
        }
    };
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (peer_id, nonce) = {
        let mut st = lock(&state);
        let nonce = pairing::random_bytes(16).unwrap_or_default();
        let id = st.next_peer;
        st.next_peer += 1;
        st.peers.insert(
            id,
            Peer {
                device: None,
                policy: FilePolicy::Full,
                have: Position::ZERO,
                nonce: nonce.clone(),
                tx,
                protocol: None,
                credit: None,
                pair: None,
                pin: None,
                list_all: false,
            },
        );
        (id, nonce)
    };
    {
        let st = lock(&state);
        st.send(peer_id, HubMsg::Challenge { protocol: PROTOCOL_MIN, nonce: STANDARD.encode(&nonce) });
    }
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let Ok(text) = serde_json::to_string(&msg) else { continue };
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    // this connection's uploads, by hash: each has a task writing its temp file off the lock
    let mut uploads: HashMap<String, Upload> = HashMap::new();
    loop {
        let incoming = stream.next().await;
        match incoming {
            Some(Ok(Message::Text(text))) => match serde_json::from_str::<ClientMsg>(&text) {
                Ok(ClientMsg::FileChunk { hash, offset, data, last }) => {
                    if !lock(&state).begin_chunk(peer_id, &hash) {
                        continue;
                    }
                    let upload = uploads.entry(hash.clone()).or_insert_with(|| write_upload(Arc::clone(&state), peer_id, hash.clone()));
                    // waits only when this upload is already UPLOAD_QUEUE chunks behind the disk
                    let sent = upload.tx.send(Chunk { offset, data, last }).await.is_ok();
                    if last || !sent {
                        // the last chunk ends the upload; a broken writer is replaced on the next one
                        uploads.remove(&hash);
                    }
                    if !sent {
                        lock(&state).error(peer_id, ErrorCode::Internal, "the upload writer stopped");
                    }
                }
                Ok(msg) => {
                    let job = lock(&state).handle(peer_id, msg);
                    if let Some(job) = job {
                        spawn_job(&state, peer_id, job);
                    }
                }
                Err(e) => {
                    let st = lock(&state);
                    st.error(peer_id, ErrorCode::Protocol, &format!("bad message: {e}"));
                }
            },
            Some(Ok(Message::Binary(_))) => {
                let st = lock(&state);
                st.error(peer_id, ErrorCode::Protocol, "binary frames are not used");
            }
            Some(Ok(Message::Close(_))) | None => break,
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                log::info!("connection {peer_id}: {e}");
                break;
            }
        }
    }
    lock(&state).disconnect(peer_id);
    writer.abort();
}

/// Run a [`Job`] on a blocking thread, off the state lock. The peer's channel is taken now so a
/// disconnect mid-transfer only loses its tail, and the connection keeps reading.
fn spawn_job(state: &Arc<Mutex<HubState>>, peer: u64, job: Job) {
    let (dir, chunk, tx, credit) = {
        let st = lock(state);
        (
            st.store.files.dir().to_path_buf(),
            st.cfg.chunk,
            st.peers.get(&peer).map(|p| p.tx.clone()),
            st.peers.get(&peer).and_then(|p| p.credit.clone()),
        )
    };
    match job {
        Job::Serve { hash, offset } => {
            let Some(tx) = tx else { return };
            drop(tokio::task::spawn_blocking(move || files::serve(&dir, &hash, offset, chunk, &tx, credit.as_deref())));
        }
        Job::SaveFiles { version, index, gone } => {
            drop(tokio::task::spawn_blocking(move || {
                if let Err(e) = files::write_index(&dir, version, &index) {
                    log::warn!("cannot save the file index: {e}");
                }
                if let Err(e) = files::write_gone(&dir, version, &gone) {
                    log::warn!("cannot save the removed paths: {e}");
                }
            }));
        }
    }
}

/// Start the writer task of one upload: it owns `files/tmp/<hash>`, appends its chunks in order and
/// finishes the file (fsync, verify, move into place, index) on the last one. All of that is disk
/// time, so it runs on a blocking thread and takes the state lock only to report a result.
fn write_upload(state: Arc<Mutex<HubState>>, peer: u64, hash: String) -> Upload {
    let (tx, mut rx) = mpsc::channel::<Chunk>(UPLOAD_QUEUE);
    let (dir, pause, flow) = {
        let st = lock(&state);
        (st.store.files.dir().to_path_buf(), st.cfg.disk_pause, st.peers.get(&peer).is_some_and(Peer::flows))
    };
    let task_state = Arc::clone(&state);
    drop(tokio::task::spawn_blocking(move || {
        // Uplink flow control: the client sends no more than FLOW_WINDOW bytes of chunks it has not
        // seen written here, so a renewal is never behind more than that (a 52 GB seed queued
        // ~33 MB of chunks in front of each one and lost the lease five times).
        let refund = |bytes: u64| {
            if flow && bytes > 0 {
                lock(&task_state).send(peer, HubMsg::Credit { bytes });
            }
        };
        let mut file = match files::UploadFile::open(&dir, &hash, pause) {
            Ok(file) => file,
            Err(e) => {
                lock(&task_state).error(peer, ErrorCode::Internal, &format!("cannot store file chunk: {e}"));
                refund(queued_credit(&mut rx));
                return;
            }
        };
        while let Some(chunk) = rx.blocking_recv() {
            let Ok(bytes) = STANDARD.decode(&chunk.data) else {
                lock(&task_state).error(peer, ErrorCode::Protocol, "file chunk is not base64");
                refund(queued_credit(&mut rx));
                return;
            };
            if let Err(e) = file.write_at(chunk.offset, &bytes) {
                lock(&task_state).error(peer, ErrorCode::Internal, &format!("cannot store file chunk: {e}"));
                refund(queued_credit(&mut rx));
                return;
            }
            let written = chunk.data.len() as u64;
            // credit before any finalize work: the bytes are in the file, and an fsync + full read
            // of a 17 MB photo must not hold a quarter of the window
            refund(written);
            if chunk.last {
                drop(file);
                match files::finalize(&dir, &hash) {
                    Ok(size) => {
                        let stored = lock(&task_state).file_stored(peer, &hash, size);
                        if let Some((reference, version, index, gone)) = stored {
                            // durable before the replicas hear about it, off the state lock
                            if let Err(e) = files::write_index(&dir, version, &index) {
                                log::warn!("cannot save the file index: {e}");
                            }
                            if let Err(e) = files::write_gone(&dir, version, &gone) {
                                log::warn!("cannot save the removed paths: {e}");
                            }
                            lock(&task_state).announce_stored(peer, reference);
                        }
                    }
                    Err(e) => lock(&task_state).error(peer, ErrorCode::Internal, &format!("cannot store file chunk: {e}")),
                }
                return;
            }
        }
    }));
    Upload { tx }
}

/// Credit for the chunks still queued to an upload writer that is giving up: the client already
/// spent it, and nothing will ever write those bytes.
fn queued_credit(rx: &mut mpsc::Receiver<Chunk>) -> u64 {
    let mut bytes = 0;
    while let Ok(chunk) = rx.try_recv() {
        bytes += chunk.data.len() as u64;
    }
    bytes
}

async fn lease_ticker(state: Arc<Mutex<HubState>>, mut shutdown: broadcast::Receiver<()>) {
    loop {
        let wait = {
            let st = lock(&state);
            (st.cfg.ttl / 4).clamp(Duration::from_millis(20), Duration::from_millis(200))
        };
        tokio::select! {
            _ = shutdown.recv() => break,
            _ = tokio::time::sleep(wait) => {}
        }
        lock(&state).tick();
    }
}

async fn admin_loop(state: Arc<Mutex<HubState>>, path: PathBuf, mut shutdown: broadcast::Receiver<()>) {
    let _ = fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            log::error!("cannot listen on {}: {e}", path.display());
            return;
        }
    };
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    loop {
        tokio::select! {
            _ = shutdown.recv() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let state = state.clone();
                    tokio::spawn(admin_conn(state, stream));
                }
                Err(e) => log::warn!("admin accept failed: {e}"),
            },
        }
    }
    let _ = fs::remove_file(&path);
}

async fn admin_conn(state: Arc<Mutex<HubState>>, stream: UnixStream) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    if reader.read_line(&mut line).await.is_err() {
        return;
    }
    let Ok(request) = serde_json::from_str::<Value>(&line) else {
        write_line(&mut write, &json!({ "ok": false, "error": "bad request" })).await;
        return;
    };
    if request["cmd"].as_str() == Some("pair-pin") {
        let started = {
            let mut st = lock(&state);
            st.start_pin().map(|(first, rx)| (first, rx, st.cfg.pin_ttl))
        };
        match started {
            Err(e) => write_line(&mut write, &json!({ "ok": false, "error": e })).await,
            Ok((first, rx, ttl)) => {
                write_line(&mut write, &first).await;
                let outcome = tokio::time::timeout(ttl + Duration::from_secs(5), rx).await;
                let value = match outcome {
                    Ok(Ok(PinOutcome::Paired { device, name, verification })) => {
                        json!({ "ok": true, "device": device, "name": name, "verification": verification })
                    }
                    Ok(Ok(PinOutcome::Failed(reason))) => json!({ "ok": false, "error": reason }),
                    Ok(Err(_)) => json!({ "ok": false, "error": "pairing was cancelled" }),
                    Err(_) => json!({ "ok": false, "error": "timed out" }),
                };
                write_line(&mut write, &value).await;
            }
        }
    } else {
        let value = {
            let mut st = lock(&state);
            st.admin_simple(&request)
        };
        write_line(&mut write, &value).await;
    }
}

async fn write_line(write: &mut tokio::net::unix::OwnedWriteHalf, value: &Value) {
    let mut text = value.to_string();
    text.push('\n');
    let _ = write.write_all(text.as_bytes()).await;
    let _ = write.flush().await;
}

pub(crate) fn lock(state: &Arc<Mutex<HubState>>) -> MutexGuard<'_, HubState> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The online clean-up, shared by the admin UI and [`Hub::gc_online`]: take the protected hashes
/// under the state lock (never holding it during the walk or the unlinks), then run the store's
/// grace-gated collector on a blocking thread.
pub(crate) async fn gc_shared(state: &Arc<Mutex<HubState>>, dir: &Path, grace: Duration) -> std::io::Result<files::GcReport> {
    let dir = dir.to_path_buf();
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || files::gc_online(&dir, || lock(&state).file_hashes(), grace)).await.map_err(std::io::Error::other)?
}

// ---- time helpers ---------------------------------------------------------------------------

/// Whether an address is one the hub may serve plain WebSocket on without exposing the protocol to
/// the network: loopback, RFC 1918, link-local, or a unique-local IPv6.
fn private_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        std::net::IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80,
    }
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn wall_ms(instant: Instant) -> u64 {
    unix_ms().saturating_sub(Instant::now().saturating_duration_since(instant).as_millis() as u64)
}

fn expiry_ms(instant: Instant) -> u64 {
    unix_ms() + instant.saturating_duration_since(Instant::now()).as_millis() as u64
}

fn store_lease(store: &Store) -> Option<Lease> {
    let persisted = store.persisted_lease.clone()?;
    let now = Instant::now();
    let now_ms = unix_ms();
    let expires_at = match persisted.expires_at {
        None => None,
        Some(ms) if ms > now_ms => Some(now + Duration::from_millis(ms - now_ms)),
        Some(_) => return None,
    };
    Some(Lease {
        holder: persisted.holder,
        epoch: persisted.epoch,
        travel: persisted.travel,
        expires_at,
        last_write_at: now,
        last_refresh_at: Some(now),
    })
}
