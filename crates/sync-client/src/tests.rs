//! Fake-hub tests: pinning, challenge, reconnect, lease keeper, records, files, PIN pairing.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use lightcraft_sync_proto::{
    CHUNK, ClientMsg, DeviceId, DeviceKind, ErrorCode, FilePolicy, FileRef, HubMsg, LeaseInfo, PairMethod, Position, Record, pair_url,
};
use spake2::{Ed25519Group, Identity, Password, Spake2};

use crate::{ClientConfig, Event, PairedCredentials, SyncClient};

type ServerWs = WebSocketStream<TlsStream<TcpStream>>;

const PIN_ID: &[u8] = b"lightcraft-sync/1";

// ---------------------------------------------------------------- the fake hub

struct HubShared {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    fp: [u8; 32],
    /// Device secret the hub expects in the Hello proof.
    secret: Vec<u8>,
    /// PIN the hub expects (None: QR pairing only).
    pin: Option<String>,
    token: Option<String>,
    head: Mutex<Position>,
    conns: AtomicU32,
    /// Close connection number (1-based) right after Welcome.
    close_on_conn: AtomicU32,
    /// Close the current connection at the next loop turn.
    close_now: AtomicBool,
    grant_lease: AtomicBool,
    ttl_ms: AtomicU64,
    /// Remaining ms of a lease this device already holds, sent in Welcome (0: no lease): what a
    /// restart sees when the hub still holds its lease from before the crash.
    welcome_left_ms: AtomicU64,
    renewals: AtomicU32,
    /// Answer renewals with `LeaseGranted` (the real hub always does; cleared to fake a stall).
    answer_renewals: AtomicBool,
    /// Records per connection number.
    records: Mutex<Vec<(u32, Position, Vec<Record>)>>,
    file: Mutex<Option<Vec<u8>>>,
    /// Connection (1-based) where only half the file is sent, then the socket closes.
    split_file_conn: AtomicU32,
    file_wants: AtomicU32,
    uploads: Mutex<Vec<(u32, u64, String, bool)>>,
    /// Verification code the hub computed while pairing.
    code: Mutex<Option<String>>,
    /// Bytes of the snapshot sent for `SnapshotWant` (0: `{}`).
    snapshot_len: std::sync::atomic::AtomicUsize,
    /// Send a snapshot right after Welcome, unasked (the hub's catch-up answer to an ahead device).
    snapshot_on_connect: AtomicBool,
    /// Ask for every announced file (from the bytes already held), not only the first.
    want_all: AtomicBool,
    /// Upload bookkeeping when `want_all` is set.
    up: Mutex<UpState>,
    /// Close connection 1 after this many upload chunks (0: never).
    drop_after_chunks: AtomicU32,
    /// Sleep this long per received chunk (a slow hub).
    chunk_delay_ms: AtomicU64,
    /// Withhold upload credit for this long after the first chunk (a hub whose disk is stalled).
    credit_hold_ms: AtomicU64,
    credit_hold_started: Mutex<Option<Instant>>,
    /// Paths the client announced gone.
    gone: Mutex<Vec<String>>,
    /// Leases the client gave back.
    released: AtomicU32,
    /// Chunks (and bytes) the client sent while the credit was withheld: what the window must keep
    /// small. The bytes are credited back once, when the stall ends.
    held_chunks: AtomicU32,
    held_bytes: AtomicU64,
    credit_released: AtomicBool,
    /// Files the hub serves by hash (download tests); empty: the single `file`.
    store: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    /// While set, FileWants are recorded but not answered.
    hold: AtomicBool,
    held: Mutex<Vec<String>>,
    wants_seen: AtomicU32,
}

#[derive(Default)]
struct UpState {
    received: std::collections::HashMap<String, Vec<u8>>,
    /// Files with bytes in flight (first chunk seen, last not yet).
    live: std::collections::HashSet<String>,
    max_live: usize,
    started: Vec<String>,
    finished: Vec<String>,
    chunks: u32,
}

impl HubShared {
    fn new() -> HubShared {
        let certified = rcgen::generate_simple_self_signed(vec!["lightcraft-hub".into()]).unwrap();
        let cert_der = certified.cert.der().to_vec();
        let fp: [u8; 32] = Sha256::digest(&cert_der).into();
        HubShared {
            key_der: certified.signing_key.serialize_der(),
            cert_der,
            fp,
            secret: vec![7u8; 32],
            pin: None,
            token: None,
            head: Mutex::new(Position::ZERO),
            conns: AtomicU32::new(0),
            close_on_conn: AtomicU32::new(0),
            close_now: AtomicBool::new(false),
            grant_lease: AtomicBool::new(false),
            ttl_ms: AtomicU64::new(30_000),
            welcome_left_ms: AtomicU64::new(0),
            renewals: AtomicU32::new(0),
            answer_renewals: AtomicBool::new(true),
            records: Mutex::new(Vec::new()),
            file: Mutex::new(None),
            split_file_conn: AtomicU32::new(0),
            snapshot_len: std::sync::atomic::AtomicUsize::new(0),
            snapshot_on_connect: AtomicBool::new(false),
            want_all: AtomicBool::new(false),
            up: Mutex::new(UpState::default()),
            drop_after_chunks: AtomicU32::new(0),
            chunk_delay_ms: AtomicU64::new(0),
            credit_hold_ms: AtomicU64::new(0),
            gone: Mutex::new(Vec::new()),
            released: AtomicU32::new(0),
            credit_hold_started: Mutex::new(None),
            held_chunks: AtomicU32::new(0),
            held_bytes: AtomicU64::new(0),
            credit_released: AtomicBool::new(false),
            store: Mutex::new(std::collections::HashMap::new()),
            hold: AtomicBool::new(false),
            held: Mutex::new(Vec::new()),
            wants_seen: AtomicU32::new(0),
            file_wants: AtomicU32::new(0),
            uploads: Mutex::new(Vec::new()),
            code: Mutex::new(None),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    for p in parts {
        mac.update(p);
    }
    mac.finalize().into_bytes().to_vec()
}

fn server_config(shared: &HubShared) -> Arc<rustls::ServerConfig> {
    let cert = CertificateDer::from(shared.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(shared.key_der.clone()));
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    Arc::new(cfg)
}

/// Bind a hub on an ephemeral port; the listener is ready before this returns.
async fn start_hub(shared: Arc<HubShared>) -> (u16, tokio::task::JoinHandle<()>) {
    let (port, listener, acceptor) = bind_hub(&shared);
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let handle = tokio::spawn(accept_loop(listener, acceptor, shared));
    (port, handle)
}

/// Same, for the blocking pairing calls, which need a runtime of their own.
fn start_hub_thread(shared: Arc<HubShared>) -> (u16, std::thread::JoinHandle<()>) {
    let (port, listener, acceptor) = bind_hub(&shared);
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            accept_loop(listener, acceptor, shared).await;
        });
    });
    (port, handle)
}

fn bind_hub(shared: &HubShared) -> (u16, std::net::TcpListener, TlsAcceptor) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    (port, listener, TlsAcceptor::from(server_config(shared)))
}

async fn accept_loop(listener: tokio::net::TcpListener, acceptor: TlsAcceptor, shared: Arc<HubShared>) {
    loop {
        let Ok((tcp, _)) = listener.accept().await else { return };
        let shared = Arc::clone(&shared);
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let Ok(tls) = acceptor.accept(tcp).await else { return };
            let Ok(ws) = tokio_tungstenite::accept_async(tls).await else { return };
            let n = shared.conns.fetch_add(1, Ordering::SeqCst) + 1;
            handle_conn(n, ws, shared).await;
        });
    }
}

async fn handle_conn(n: u32, ws: ServerWs, shared: Arc<HubShared>) {
    let (mut sink, mut stream) = ws.split();
    let nonce = b"test-nonce";
    if send(&mut sink, HubMsg::Challenge { protocol: 1, nonce: B64.encode(nonce) }).await.is_err() {
        return;
    }
    let Some(first) = next_client(&mut stream).await else { return };
    match first {
        ClientMsg::Hello { device, proof, .. } => {
            let want = B64.encode(hmac(&shared.secret, &[nonce]));
            if proof != want {
                let _ = send(&mut sink, HubMsg::Error { code: ErrorCode::BadProof, message: "bad proof".into() }).await;
                return;
            }
            let head = *shared.head.lock().unwrap();
            let left = shared.welcome_left_ms.load(Ordering::SeqCst);
            let lease = (left > 0).then(|| LeaseInfo {
                holder: device,
                holder_name: "fake hub".into(),
                epoch: 1,
                travel: false,
                expires_at: Some(unix_ms() + left),
                last_write_at: Some(unix_ms()),
            });
            if send(&mut sink, HubMsg::Welcome { head, lease, devices: Vec::new(), flow: true }).await.is_err() {
                return;
            }
            if shared.snapshot_on_connect.load(Ordering::SeqCst) && send(&mut sink, HubMsg::Snapshot { at: head, snap: "{}".into() }).await.is_err() {
                return;
            }
            if shared.close_on_conn.load(Ordering::SeqCst) == n {
                let _ = sink.close().await;
                return;
            }
            sync_session(n, sink, stream, shared).await;
        }
        ClientMsg::Pair { pair, .. } => pair_session(n, sink, stream, shared, pair).await,
        _ => {}
    }
}

#[allow(clippy::cognitive_complexity)] // This test-only hub mirrors the real one message by message.
async fn sync_session(
    n: u32,
    mut sink: futures_util::stream::SplitSink<ServerWs, Message>,
    mut stream: futures_util::stream::SplitStream<ServerWs>,
    shared: Arc<HubShared>,
) {
    loop {
        if shared.close_now.swap(false, Ordering::SeqCst) {
            let _ = sink.close().await;
            return;
        }
        if !shared.hold.load(Ordering::SeqCst) && !flush_held(&mut sink, &shared).await {
            return;
        }
        if !release_credit(&mut sink, &shared).await {
            return;
        }
        // Tick so flags set by the test are noticed while the client is quiet.
        let msg = tokio::select! {
            msg = next_client(&mut stream) => msg,
            _ = tokio::time::sleep(Duration::from_millis(25)) => continue,
        };
        let Some(msg) = msg else { return };
        match msg {
            ClientMsg::Records { prev, items, .. } => {
                if !record_batch(&mut sink, &shared, n, prev, items).await {
                    return;
                }
            }
            ClientMsg::LeaseRequest { travel } => {
                if shared.grant_lease.load(Ordering::SeqCst)
                    && send(&mut sink, HubMsg::LeaseGranted { epoch: 1, travel, ttl_ms: Some(shared.ttl_ms.load(Ordering::SeqCst)) }).await.is_err()
                {
                    return;
                }
            }
            ClientMsg::LeaseRenew { epoch } => {
                shared.renewals.fetch_add(1, Ordering::SeqCst);
                // the real hub answers every renewal, which is what keeps the holder's deadline moving
                if shared.answer_renewals.load(Ordering::SeqCst)
                    && send(&mut sink, HubMsg::LeaseGranted { epoch, travel: false, ttl_ms: Some(shared.ttl_ms.load(Ordering::SeqCst)) })
                        .await
                        .is_err()
                {
                    return;
                }
            }
            ClientMsg::LeaseForce => {
                if send(&mut sink, HubMsg::LeaseGranted { epoch: 2, travel: false, ttl_ms: Some(30_000) }).await.is_err() {
                    return;
                }
            }
            ClientMsg::LeaseRelease { .. } => {
                shared.released.fetch_add(1, Ordering::SeqCst);
                if send(&mut sink, HubMsg::LeaseState { lease: None }).await.is_err() {
                    return;
                }
            }
            ClientMsg::Ping { t } => {
                if send(&mut sink, HubMsg::Pong { t }).await.is_err() {
                    return;
                }
            }
            ClientMsg::SnapshotWant => {
                let at = *shared.head.lock().unwrap();
                let len = shared.snapshot_len.load(Ordering::SeqCst);
                let snap = if len == 0 { "{}".to_string() } else { big_snapshot(len) };
                if send(&mut sink, HubMsg::Snapshot { at, snap }).await.is_err() {
                    return;
                }
            }
            ClientMsg::FileHave { files } => {
                if !file_have(&mut sink, &shared, &files).await {
                    return;
                }
            }
            ClientMsg::FileGone { files, .. } => {
                if !file_gone(&mut sink, &shared, files).await {
                    return;
                }
            }
            ClientMsg::FileWant { hash, .. } if !shared.store.lock().unwrap().is_empty() || shared.hold.load(Ordering::SeqCst) => {
                shared.wants_seen.fetch_add(1, Ordering::SeqCst);
                if shared.hold.load(Ordering::SeqCst) {
                    shared.held.lock().unwrap().push(hash);
                } else if !serve_stored(&mut sink, &shared, &hash).await {
                    return;
                }
            }
            ClientMsg::FileWant { hash, .. } => {
                shared.file_wants.fetch_add(1, Ordering::SeqCst);
                if !send_file(n, &mut sink, &shared, &hash).await {
                    return;
                }
            }
            ClientMsg::FileChunk { hash, offset, data, last } => {
                if receive_chunk(&mut sink, &shared, n, &hash, offset, &data, last).await {
                    return;
                }
            }
            ClientMsg::HandoverAnswer { .. } => {}
            // downlink flow control: this fake hub ignores it, its downloads are small
            ClientMsg::Credit { .. } => {}
            other => panic!("client sent {other:?}, which the fake hub does not handle"),
        }
    }
}

/// Take a pushed record batch as the hub: advance the head, keep it for the assertions, ack.
async fn record_batch(
    sink: &mut futures_util::stream::SplitSink<ServerWs, Message>,
    shared: &HubShared,
    n: u32,
    prev: Position,
    items: Vec<Record>,
) -> bool {
    let mut at = prev;
    for record in &items {
        at = at.advance(record).expect("test hub got a gapped batch");
    }
    *shared.head.lock().unwrap() = at;
    shared.records.lock().unwrap().push((n, prev, items));
    send(sink, HubMsg::Ack { at }).await.is_ok()
}

/// The hub's answer to an announcement: every missing file (upload tests) or the first one.
/// Record a removal and echo it to the client, as the real hub does to every protocol-3 device.
async fn file_gone(sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, shared: &HubShared, files: Vec<FileRef>) -> bool {
    shared.gone.lock().unwrap().extend(files.iter().map(|f| f.path.clone()));
    send(sink, HubMsg::FilesGone { files }).await.is_ok()
}

async fn file_have(sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, shared: &HubShared, files: &[FileRef]) -> bool {
    if shared.want_all.load(Ordering::SeqCst) {
        return want_all(sink, shared, files).await;
    }
    if let Some(first) = files.first() {
        return send(sink, HubMsg::FileWant { hash: first.hash.clone(), offset: 0 }).await.is_ok();
    }
    true
}

/// Answer a `FileHave` for every file not finished yet, from the bytes already held.
async fn want_all(sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, shared: &HubShared, files: &[FileRef]) -> bool {
    let wants: Vec<(String, u64)> = {
        let up = shared.up.lock().unwrap();
        files
            .iter()
            .filter(|f| !up.finished.contains(&f.hash))
            .map(|f| (f.hash.clone(), up.received.get(&f.hash).map_or(0, |b| b.len() as u64)))
            .collect()
    };
    for (hash, offset) in wants {
        if send(sink, HubMsg::FileWant { hash, offset }).await.is_err() {
            return false;
        }
    }
    true
}

/// Hand the client the chunks that finished uploading while the hub was holding them.
async fn flush_held(sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, shared: &HubShared) -> bool {
    let held = std::mem::take(&mut *shared.held.lock().unwrap());
    for hash in held {
        if !serve_stored(sink, shared, &hash).await {
            return false;
        }
    }
    true
}

/// A stalled hub (the `credit_hold_ms` test flag) gives the withheld credit back once, when the
/// stall ends. Without it the window would stay spent for ever and no test could finish.
async fn release_credit(sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, shared: &HubShared) -> bool {
    let hold = shared.credit_hold_ms.load(Ordering::SeqCst);
    if hold == 0 {
        return true;
    }
    let Some(started) = *shared.credit_hold_started.lock().unwrap() else { return true };
    if started.elapsed() < Duration::from_millis(hold) || shared.credit_released.swap(true, Ordering::SeqCst) {
        return true;
    }
    let back = shared.held_bytes.load(Ordering::SeqCst);
    back == 0 || send(sink, HubMsg::Credit { bytes: back }).await.is_ok()
}

/// Store an uploaded chunk; returns true when the hub must drop the connection (test flag).
async fn receive_chunk(
    sink: &mut futures_util::stream::SplitSink<ServerWs, Message>,
    shared: &HubShared,
    n: u32,
    hash: &str,
    offset: u64,
    data: &str,
    last: bool,
) -> bool {
    if !shared.want_all.load(Ordering::SeqCst) {
        shared.uploads.lock().unwrap().push((n, offset, data.to_string(), last));
        return false;
    }
    let delay = shared.chunk_delay_ms.load(Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let drop_now = {
        let mut up = shared.up.lock().unwrap();
        let up = &mut *up;
        let bytes = B64.decode(data).unwrap();
        let buf = up.received.entry(hash.to_string()).or_default();
        assert!(offset as usize <= buf.len(), "chunk at {offset} past the {} bytes held", buf.len());
        buf.truncate(offset as usize);
        buf.extend_from_slice(&bytes);
        if last {
            up.live.remove(hash);
            up.finished.push(hash.to_string());
        } else if up.live.insert(hash.to_string()) {
            if !up.started.iter().any(|h| h == hash) {
                up.started.push(hash.to_string());
            }
            up.max_live = up.max_live.max(up.live.len());
        }
        up.chunks += 1;
        let after = shared.drop_after_chunks.load(Ordering::SeqCst);
        n == 1 && after > 0 && up.chunks >= after
    };
    // flow control: these bytes are written, so the client may send as many again. The real hub
    // sends this after `write_at`, which is what keeps a renewal out of the chunk queue.
    let hold = shared.credit_hold_ms.load(Ordering::SeqCst);
    let holding = hold > 0 && {
        let mut started = shared.credit_hold_started.lock().unwrap();
        started.get_or_insert_with(Instant::now).elapsed() < Duration::from_millis(hold)
    };
    if holding {
        // a stalled disk: the hub is reading, but none of it is written yet
        shared.held_chunks.fetch_add(1, Ordering::SeqCst);
        shared.held_bytes.fetch_add(data.len() as u64, Ordering::SeqCst);
    } else if send(sink, HubMsg::Credit { bytes: data.len() as u64 }).await.is_err() {
        return true;
    }
    if drop_now {
        shared.up.lock().unwrap().live.clear();
        let _ = sink.close().await;
    }
    drop_now
}

async fn send_file(n: u32, sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, shared: &HubShared, hash: &str) -> bool {
    let data = shared.file.lock().unwrap().clone();
    let Some(data) = data else { return true };
    let chunks = data.chunks(CHUNK).count().max(1);
    let split = shared.split_file_conn.load(Ordering::SeqCst) == n;
    let count = if split { chunks / 2 } else { chunks };
    for i in 0..count {
        let start = i * CHUNK;
        let end = (start + CHUNK).min(data.len());
        let msg = HubMsg::FileChunk { hash: hash.to_string(), offset: start as u64, data: B64.encode(&data[start..end]), last: false };
        if send(sink, msg).await.is_err() {
            return false;
        }
    }
    if split {
        let _ = sink.close().await;
        return false;
    }
    send(sink, HubMsg::FileChunk { hash: hash.to_string(), offset: data.len() as u64, data: String::new(), last: true }).await.is_ok()
}

/// Answer a FileWant from `store`: the whole file, or UnknownFile.
async fn serve_stored(sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, shared: &HubShared, hash: &str) -> bool {
    let data = shared.store.lock().unwrap().get(hash).cloned();
    let Some(data) = data else {
        return send(sink, HubMsg::Error { code: ErrorCode::UnknownFile, message: "the hub does not have that file".into() }).await.is_ok();
    };
    for (i, chunk) in data.chunks(CHUNK).enumerate() {
        let msg = HubMsg::FileChunk { hash: hash.to_string(), offset: (i * CHUNK) as u64, data: B64.encode(chunk), last: false };
        if send(sink, msg).await.is_err() {
            return false;
        }
    }
    send(sink, HubMsg::FileChunk { hash: hash.to_string(), offset: data.len() as u64, data: String::new(), last: true }).await.is_ok()
}

async fn pair_session(
    _n: u32,
    mut sink: futures_util::stream::SplitSink<ServerWs, Message>,
    mut stream: futures_util::stream::SplitStream<ServerWs>,
    shared: Arc<HubShared>,
    pair: lightcraft_sync_proto::PairMethod,
) {
    match pair {
        PairMethod::Qr { token } => {
            if shared.token.as_deref() != Some(token.as_str()) {
                let _ = send(&mut sink, HubMsg::Error { code: ErrorCode::BadPairing, message: "bad token".into() }).await;
                return;
            }
            let _ = send(&mut sink, HubMsg::Paired { device: DeviceId("phone".into()), secret: B64.encode([9u8; 32]) }).await;
        }
        PairMethod::Pin { spake } => {
            let msg1 = B64.decode(spake).unwrap();
            let pin = shared.pin.clone().unwrap_or_default();
            let (state, msg2) = Spake2::<Ed25519Group>::start_symmetric(&Password::new(pin.as_bytes()), &Identity::new(PIN_ID));
            let key = state.finish(&msg1).unwrap();
            *shared.code.lock().unwrap() = Some(lightcraft_sync_proto::pin_verification_code(&shared.fp, &msg1, &msg2));
            if send(
                &mut sink,
                HubMsg::PairPin { spake: B64.encode(&msg2), mac: B64.encode(hmac(&key, &[b"confirm-hub", &shared.fp])), id: Some(hex(&shared.fp)) },
            )
            .await
            .is_err()
            {
                return;
            }
            let Some(ClientMsg::PairConfirm { mac }) = next_client(&mut stream).await else {
                return;
            };
            if mac != B64.encode(hmac(&key, &[b"confirm-client", &shared.fp])) {
                let _ = send(&mut sink, HubMsg::Error { code: ErrorCode::BadPairing, message: "bad confirm".into() }).await;
                return;
            }
            let _ = send(&mut sink, HubMsg::Paired { device: DeviceId("phone".into()), secret: B64.encode([9u8; 32]) }).await;
        }
    }
}

async fn next_client(stream: &mut futures_util::stream::SplitStream<ServerWs>) -> Option<ClientMsg> {
    loop {
        match stream.next().await? {
            Ok(Message::Text(text)) => return serde_json::from_str(text.as_str()).ok(),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

async fn send(sink: &mut futures_util::stream::SplitSink<ServerWs, Message>, msg: HubMsg) -> Result<(), ()> {
    let text = serde_json::to_string(&msg).map_err(|_| ())?;
    sink.send(Message::text(text)).await.map_err(|_| ())
}

// ---------------------------------------------------------------- client helpers

fn creds(port: u16, shared: &HubShared) -> PairedCredentials {
    PairedCredentials {
        host: "127.0.0.1".into(),
        port,
        path: String::new(),
        trust: lightcraft_sync_proto::TrustMode::Pinned,
        fingerprint: hex(&shared.fp),
        device: DeviceId("laptop".into()),
        secret: B64.encode(&shared.secret),
    }
}

fn config() -> ClientConfig {
    ClientConfig { name: "laptop".into(), kind: DeviceKind::Desktop, files: FilePolicy::Full, caps: Vec::new(), have: Position::ZERO }
}

/// Poll events until `done` holds; returns everything seen (including the deciding batch).
fn wait_events(client: &SyncClient, timeout: Duration, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
    let start = Instant::now();
    let mut seen = Vec::new();
    while start.elapsed() < timeout {
        seen.extend(client.poll_events());
        if done(&seen) {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out; events so far: {seen:#?}");
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// A JSON-ish snapshot of exactly `len` bytes, with the escapes a real one has.
fn big_snapshot(len: usize) -> String {
    let unit = r#"{"path":"@LIB/Originals/2026/IMG_0001.NEF","rating":3},"#;
    let mut s = String::with_capacity(len);
    while s.len() + unit.len() <= len {
        s.push_str(unit);
    }
    while s.len() < len {
        s.push(' ');
    }
    s
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn record(seq: u64) -> Record {
    Record { seq, line: format!("{{\"seq\":{seq}}}") }
}

fn has_connected(events: &[Event]) -> bool {
    events.iter().any(|e| matches!(e, Event::Connected))
}

// ---------------------------------------------------------------- tests

#[test]
fn pinning_rejects_a_foreign_certificate_and_accepts_the_right_one() {
    let mut hub_state = HubShared::new();
    hub_state.token = Some("tok".into());
    let shared = Arc::new(hub_state);
    let (port, _hub) = start_hub_thread(Arc::clone(&shared));

    // A QR URL pinning a different certificate: TLS must refuse before any protocol frame.
    let wrong = pair_url("127.0.0.1", port, "tok", &hex(&[0u8; 32]));
    let err = super::pair_qr(&wrong).expect_err("a foreign certificate must be refused");
    let text = err.to_string();
    assert!(text.contains("certificate") || text.contains("TLS"), "unexpected error: {text}");

    // The right fingerprint pairs.
    let url = pair_url("127.0.0.1", port, "tok", &hex(&shared.fp));
    let paired = super::pair_qr(&url).expect("pinned certificate pairs");
    assert_eq!(paired.fingerprint, hex(&shared.fp));
    assert_eq!(paired.device, DeviceId("phone".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn challenge_proof_is_accepted_or_rejected() {
    let shared = Arc::new(HubShared::new());
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let good = SyncClient::start(creds(port, &shared), config());
    let events = wait_events(&good, Duration::from_secs(5), |e| has_connected(e) && e.iter().any(|x| matches!(x, Event::Welcome { .. })));
    assert!(has_connected(&events));
    good.shutdown();

    // Same hub, wrong secret: the hub rejects the proof.
    let mut bad_creds = creds(port, &shared);
    bad_creds.secret = B64.encode([1u8; 32]);
    let bad = SyncClient::start(bad_creds, config());
    let events = wait_events(&bad, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::Disconnected(_))));
    assert!(!has_connected(&events), "a bad proof must never reach Welcome");
    bad.shutdown();
    hub.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnects_after_the_hub_drops_the_connection() {
    let shared = Arc::new(HubShared::new());
    shared.close_on_conn.store(1, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let client = SyncClient::start(creds(port, &shared), config());
    let _ = wait_events(&client, Duration::from_secs(10), |e| {
        e.iter().filter(|x| matches!(x, Event::Connected)).count() >= 1 && e.iter().any(|x| matches!(x, Event::Disconnected(_)))
    });
    let dropped = Instant::now();
    let events = wait_events(&client, Duration::from_secs(10), |e| e.iter().any(|x| matches!(x, Event::Connected)));
    let backoff = dropped.elapsed();
    assert!(backoff >= Duration::from_millis(800), "reconnected after {backoff:?}, faster than the 1 s floor");
    assert!(events.iter().any(|e| matches!(e, Event::Welcome { .. })));
    assert_eq!(shared.conns.load(Ordering::SeqCst), 2);
    client.shutdown();
    hub.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_keeper_renews_at_half_the_ttl() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    shared.ttl_ms.store(600, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseGranted { epoch: 1, .. })));
    assert!(wait_until(Duration::from_secs(3), || { shared.renewals.load(Ordering::SeqCst) >= 2 }), "the client did not renew the lease");
    let events = client.poll_events();
    assert!(!events.iter().any(|e| matches!(e, Event::LeaseLost { .. })), "the lease must survive while the hub answers: {events:#?}");
    client.shutdown();
    hub.abort();
}

/// A restart reconnects to a lease this device got up to a TTL earlier. The keeper used to arm its
/// next renewal a full `TTL/2` away, so with less than that left it went read-only before ever
/// renewing and the hub expired the lease (the smoke's `kill -9` + restart: one accidental expiry,
/// a ~55 s stall, then the glue asked the lease back). It must renew before that expiry.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_with_little_lease_left_renews_before_it_expires() {
    let shared = Arc::new(HubShared::new());
    shared.welcome_left_ms.store(6_000, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let client = SyncClient::start(creds(port, &shared), config());
    let events = wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::Welcome { lease: Some(_), .. })));
    assert!(events.iter().any(|e| matches!(e, Event::Welcome { lease: Some(_), .. })), "no lease in Welcome: {events:#?}");
    // 6 s left, a 30 s TTL: the renewal is due in 3 s and must go out before the margin.
    assert!(
        wait_until(Duration::from_secs(5), || shared.renewals.load(Ordering::SeqCst) >= 1),
        "the observed lease expired before the first renewal"
    );
    let events = client.poll_events();
    assert!(!events.iter().any(|e| matches!(e, Event::LeaseLost { .. })), "the lease went lost: {events:#?}");
    client.shutdown();
    hub.abort();
}

/// The live copy test: the hub stopped reading the socket for 15 s, the client had queued its
/// renewals and believed it still held the lease, and kept writing to a lease the hub had given up.
#[tokio::test(flavor = "multi_thread")]
async fn a_hub_that_stops_answering_renewals_is_not_believed() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    shared.ttl_ms.store(1_000, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseGranted { .. })));
    // Renewals still go out, but nothing comes back: the queue alone must not move the deadline.
    shared.answer_renewals.store(false, Ordering::SeqCst);
    let stopped = Instant::now();
    let events = wait_events(&client, Duration::from_secs(3), |e| e.iter().any(|x| matches!(x, Event::LeaseLost { .. })));
    assert!(events.iter().any(|e| matches!(e, Event::LeaseLost { .. })));
    // One TTL after the grant, minus the margin (a quarter TTL for this short lease): read-only
    // before the hub could hand the lease to anyone else.
    assert!(stopped.elapsed() <= Duration::from_millis(1_000), "went read-only after {:?}", stopped.elapsed());
    assert!(shared.renewals.load(Ordering::SeqCst) >= 1, "the renewal went out and was simply not believed");
    client.shutdown();
    hub.abort();
}

/// Renewals are control frames: ten uploads saturating the socket must not delay them.
#[tokio::test(flavor = "multi_thread")]
async fn renewals_keep_flowing_while_ten_uploads_saturate_the_socket() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    shared.want_all.store(true, Ordering::SeqCst);
    shared.chunk_delay_ms.store(12, Ordering::SeqCst);
    shared.ttl_ms.store(700, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    // 40 files of three chunks: about two seconds of a busy socket
    let (dir, files) = upload_fixture("lease-uploads", 40, CHUNK * 3 - 1);

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseGranted { .. })));
    for (f, path, _) in &files {
        client.serve_file(&f.hash, path);
    }
    client.file_have(files.iter().map(|(f, _, _)| f.clone()).collect());

    assert!(wait_until(Duration::from_secs(60), || shared.up.lock().unwrap().finished.len() == files.len()), "{:?}", client.upload_stats());
    let renewals = shared.renewals.load(Ordering::SeqCst);
    assert!(renewals >= 2, "only {renewals} renewals during {} uploads", files.len());
    let events = client.poll_events();
    assert!(!events.iter().any(|e| matches!(e, Event::LeaseLost { .. })), "the lease died during the uploads: {events:#?}");
    client.shutdown();
    hub.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A removal goes up as `FileGone` and comes back as `FilesGone` (a hub fans it out to every
/// protocol-3 device, the sender included), which is what makes the app trash its local copy and
/// stop wanting a path the hub no longer has.
#[tokio::test(flavor = "multi_thread")]
async fn a_removal_reaches_the_hub_and_comes_back_as_an_event() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseGranted { .. })));
    let gone = FileRef { path: "@LIB/Imports/2026/IMG_1.NEF".into(), hash: "ab".repeat(32), size: 12 };
    client.file_gone(1, vec![gone.clone()]);
    assert!(wait_until(Duration::from_secs(5), || shared.gone.lock().unwrap().contains(&gone.path)), "the hub never got FileGone");
    let events = wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::FilesGone(_))));
    assert!(events.iter().any(|e| matches!(e, Event::FilesGone(files) if files == &vec![gone.clone()])), "no FilesGone event: {events:#?}");
    client.shutdown();
    hub.abort();
}

/// The real 52 GB seed lost the lease five times: the hub's HDD drained about a megabyte a second
/// while the client kept filling the socket, so ~33 MB of chunks sat in front of each renewal and
/// the 30 s TTL ran out. The upload window is what bounds that queue: the client may have at most
/// [`lightcraft_sync_proto::FLOW_WINDOW`] bytes of chunks in flight, so a renewal waits behind at
/// most two chunks — seconds at worst, not tens of seconds.
///
/// The queue itself is measured here (loopback socket buffers are far too small to reproduce the
/// hub's 33 MB, so the latency is asserted on the e2e harnesses instead): the fake hub stalls its
/// credit for two seconds while it keeps reading, and counts the chunks the client sends anyway.
/// The old client has no window and pushes its whole batch into that stall.
#[tokio::test(flavor = "multi_thread")]
async fn the_upload_window_bounds_what_a_stalled_hub_has_to_read() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    shared.want_all.store(true, Ordering::SeqCst);
    // the disk stalls for 2 s after the first chunk, then catches up
    shared.credit_hold_ms.store(2_000, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let (dir, files) = upload_fixture("stalled-hub", 8, CHUNK * 4 - 1);

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseGranted { .. })));
    for (f, path, _) in &files {
        client.serve_file(&f.hash, path);
    }
    client.file_have(files.iter().map(|(f, _, _)| f.clone()).collect());

    assert!(wait_until(Duration::from_secs(10), || shared.held_chunks.load(Ordering::SeqCst) > 0), "the stall never started");
    // while the hub stalls, the client must stop after the window (4 MiB = three chunks): anything
    // more is what queued 33 MB ahead of a renewal on the real seed
    let done = wait_until(Duration::from_secs(60), || shared.up.lock().unwrap().finished.len() == files.len());
    let held = shared.held_chunks.load(Ordering::SeqCst);
    assert!(done, "uploads did not finish after the stall: {:?}", client.upload_stats());
    assert!(held <= 3, "{held} chunks were sent into a stalled hub: the window (4 MiB = 3 chunks) is not bounding the queue");
    let events = client.poll_events();
    assert!(!events.iter().any(|e| matches!(e, Event::LeaseLost { .. })), "the lease died: {events:#?}");
    client.shutdown();
    hub.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_is_declared_lost_locally_when_the_hub_vanishes() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    shared.ttl_ms.store(1_500, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseGranted { .. })));
    // The hub disappears: no more renewals can reach it.
    hub.abort();
    shared.close_now.store(true, Ordering::SeqCst);
    let events = wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseLost { .. })));
    assert!(events.iter().any(|e| matches!(e, Event::LeaseLost { .. })));
    client.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn records_are_acked_and_unacked_ones_ask_to_be_resent() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::LeaseGranted { .. })));
    let batch = vec![record(1), record(2)];
    client.push_records(1, Position::ZERO, batch.clone());
    let events = wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::Acked(at) if at.seq == 2)));
    let acked = events
        .iter()
        .find_map(|e| match e {
            Event::Acked(at) if at.seq == 2 => Some(*at),
            _ => None,
        })
        .unwrap();
    assert_eq!(shared.head.lock().unwrap().seq, 2);

    // The hub drops; a push attempted now cannot be sent.
    shared.close_now.store(true, Ordering::SeqCst);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::Disconnected(_))));
    client.push_records(1, acked, vec![record(3)]);
    std::thread::sleep(Duration::from_millis(200));

    // On reconnect the client asks for the records to be resupplied instead of replaying them.
    let events = wait_events(&client, Duration::from_secs(10), |e| {
        e.iter().any(|x| matches!(x, Event::Connected)) && e.iter().any(|x| matches!(x, Event::Resend { .. }))
    });
    let resend = events
        .iter()
        .find_map(|e| match e {
            Event::Resend { from } => Some(*from),
            _ => None,
        })
        .unwrap();
    assert_eq!(resend, acked);
    let seen = shared.records.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "record 3 must not be replayed blindly: {seen:#?}");
    assert_eq!(seen[0].0, 1, "the only batch the hub saw came from connection 1");
    client.shutdown();
    hub.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn file_download_resumes_after_a_dropped_connection_and_checks_the_hash() {
    let shared = Arc::new(HubShared::new());
    let content: Vec<u8> = (0..(CHUNK * 2 + 1234)).map(|i| (i % 251) as u8).collect();
    let hash = hex(&Sha256::digest(&content));
    *shared.file.lock().unwrap() = Some(content.clone());
    shared.split_file_conn.store(1, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let dir = std::env::temp_dir().join(format!("lcsync-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dest = dir.join("Originals/photo.nef");

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.want_file(&hash, &dest);
    let events = wait_events(&client, Duration::from_secs(15), |e| e.iter().any(|x| matches!(x, Event::FileDone { .. })));
    assert!(events.iter().any(|x| matches!(
        x,
        Event::FileDone { hash: h, path } if h == &hash && path == &dest
    )));
    assert_eq!(std::fs::read(&dest).unwrap(), content, "the file must survive the resume");
    assert!(!dest.with_file_name(format!("{}.lcsync-part", dest.file_name().unwrap().to_string_lossy())).exists());
    assert!(shared.file_wants.load(Ordering::SeqCst) >= 2, "the download must have been asked for again after the drop");
    client.shutdown();
    hub.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn served_files_are_pulled_by_the_hub() {
    let shared = Arc::new(HubShared::new());
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let dir = std::env::temp_dir().join(format!("lcsync-test-serve-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("import.psd");
    let content: Vec<u8> = (0..(CHUNK + 77)).map(|i| (i % 199) as u8).collect();
    std::fs::write(&path, &content).unwrap();
    let hash = hex(&Sha256::digest(&content));

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.serve_file(&hash, &path);
    client.file_have(vec![FileRef { path: "Imports/import.psd".into(), hash: hash.clone(), size: content.len() as u64 }]);

    assert!(wait_until(Duration::from_secs(10), || { shared.uploads.lock().unwrap().iter().any(|u| u.3) }), "the hub never got the final chunk");
    let chunks = shared.uploads.lock().unwrap().clone();
    let mut rebuilt = Vec::new();
    for (_, offset, data, last) in &chunks {
        if *last {
            break;
        }
        assert_eq!(*offset, rebuilt.len() as u64, "chunks must arrive in order");
        rebuilt.extend(B64.decode(data).unwrap());
    }
    assert_eq!(hex(&Sha256::digest(&rebuilt)), hash);
    client.shutdown();
    hub.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_bigger_than_16_mib_reaches_the_client() {
    // A 50 GB library's snapshot was 16.97 MB, over tungstenite's default 16 MiB frame limit.
    let shared = Arc::new(HubShared::new());
    let len = 20 << 20;
    shared.snapshot_len.store(len, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.want_snapshot();
    let events = wait_events(&client, Duration::from_secs(30), |e| e.iter().any(|x| matches!(x, Event::Snapshot { .. } | Event::Disconnected(_))));
    let got = events.iter().find_map(|e| match e {
        Event::Snapshot { snap, .. } => Some(snap.len()),
        _ => None,
    });
    assert_eq!(
        got,
        Some(len),
        "the snapshot must arrive whole: {:?}",
        events.iter().filter(|e| !matches!(e, Event::Snapshot { .. })).collect::<Vec<_>>()
    );
    client.shutdown();
    hub.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_behind_the_device_is_not_taken() {
    // A library ahead of the hub (records written outside sync) gets the hub's snapshot on
    // connect; taking it is the 2026-12-08 data loss. It must be ignored, and the device's
    // position kept, so its own records can go up.
    let shared = Arc::new(HubShared::new());
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let have = Position { seq: 6, checksum: 42 };
    shared.snapshot_on_connect.store(true, Ordering::SeqCst);
    let client = SyncClient::start(creds(port, &shared), ClientConfig { have, ..config() });
    wait_events(&client, Duration::from_secs(5), has_connected);
    std::thread::sleep(Duration::from_millis(400));
    let events = client.poll_events();
    assert!(!events.iter().any(|e| matches!(e, Event::Snapshot { .. })), "an unasked older snapshot must not be taken: {events:?}");
    // one the app asks for on purpose (a divergence repair) is taken
    client.want_snapshot();
    let events = wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|x| matches!(x, Event::Snapshot { .. })));
    assert!(events.iter().any(|e| matches!(e, Event::Snapshot { .. })), "{events:?}");
    // the position survives: a push from it is what the app sends, and the hub acks the head
    let r = record(7);
    client.push_records(1, have, vec![r.clone()]);
    let head = have.advance(&r).expect("advance");
    assert!(wait_until(Duration::from_secs(5), || *shared.head.lock().unwrap() == head), "the device's records still go up from its own position");
    client.shutdown();
    hub.abort();
}

/// `count` files of `size` bytes each, distinct content; returns (refs, contents).
fn upload_fixture(tag: &str, count: usize, size: usize) -> (std::path::PathBuf, Vec<(FileRef, std::path::PathBuf, Vec<u8>)>) {
    let dir = std::env::temp_dir().join(format!("lcsync-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut files = Vec::new();
    for i in 0..count {
        let content: Vec<u8> = (0..size).map(|b| ((b * 7 + i * 13) % 251) as u8).collect();
        let path = dir.join(format!("IMG_{i:04}.NEF"));
        std::fs::write(&path, &content).unwrap();
        let hash = hex(&Sha256::digest(&content));
        files.push((FileRef { path: format!("@LIB/Originals/IMG_{i:04}.NEF"), hash, size: size as u64 }, path, content));
    }
    (dir, files)
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_go_in_batches_of_ten_with_bounded_buffers() {
    let shared = Arc::new(HubShared::new());
    shared.want_all.store(true, Ordering::SeqCst);
    shared.chunk_delay_ms.store(2, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    // 35 files of 2.5 chunks: four batches (10, 10, 10, 5)
    let (dir, files) = upload_fixture("batches", 35, CHUNK * 2 + CHUNK / 2);

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    for (f, path, _) in &files {
        client.serve_file(&f.hash, path);
    }
    client.file_have(files.iter().map(|(f, _, _)| f.clone()).collect());

    let mut peak_in_flight = 0;
    let all_done = wait_until(Duration::from_secs(60), || {
        let stats = client.upload_stats();
        peak_in_flight = peak_in_flight.max(stats.in_flight);
        assert!(stats.in_flight <= crate::UPLOAD_BATCH, "{stats:?}");
        shared.up.lock().unwrap().finished.len() == files.len()
    });
    assert!(all_done, "uploads did not finish: {:?}", client.upload_stats());
    let up = shared.up.lock().unwrap();
    assert!(up.max_live <= crate::UPLOAD_BATCH, "{} files had bytes in flight at once", up.max_live);
    assert_eq!(up.max_live, crate::UPLOAD_BATCH, "a full batch runs at once");
    // batch k+1 starts only after every file of batch k finished
    let started_sets: Vec<std::collections::HashSet<&String>> = up.started.chunks(crate::UPLOAD_BATCH).map(|c| c.iter().collect()).collect();
    let finished_sets: Vec<std::collections::HashSet<&String>> = up.finished.chunks(crate::UPLOAD_BATCH).map(|c| c.iter().collect()).collect();
    assert_eq!(started_sets, finished_sets, "every batch finishes before the next one starts");
    for (f, _, content) in &files {
        assert_eq!(up.received.get(&f.hash), Some(content), "{} arrived intact", f.path);
    }
    drop(up);
    let stats = client.upload_stats();
    assert_eq!(stats.done, files.len());
    assert_eq!(stats.in_flight + stats.queued, 0);
    // what waited for the socket stays within the batch: one encoded chunk per file plus the
    // chunk queue, never the whole batch's files
    let encoded_chunk = CHUNK / 3 * 4 + 256;
    let bound = (crate::UPLOAD_BATCH + 4 + 1) * encoded_chunk;
    assert!(stats.peak_buffered_bytes <= bound, "{} bytes buffered (bound {bound})", stats.peak_buffered_bytes);
    assert!(stats.peak_buffered_bytes > 0);
    client.shutdown();
    hub.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_upload_resumes_from_the_hubs_offset() {
    let shared = Arc::new(HubShared::new());
    shared.want_all.store(true, Ordering::SeqCst);
    // drop connection 1 in the middle of the first batch
    shared.drop_after_chunks.store(13, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let (dir, files) = upload_fixture("resume", 12, CHUNK * 3 + 99);

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    for (f, path, _) in &files {
        client.serve_file(&f.hash, path);
    }
    client.file_have(files.iter().map(|(f, _, _)| f.clone()).collect());
    let partial_before = wait_until(Duration::from_secs(10), || shared.conns.load(Ordering::SeqCst) >= 2);
    assert!(partial_before, "the client did not reconnect");
    let all_done = wait_until(Duration::from_secs(30), || shared.up.lock().unwrap().finished.len() >= files.len());
    assert!(all_done, "uploads did not finish after the reconnect: {:?}", client.upload_stats());
    let up = shared.up.lock().unwrap();
    for (f, _, content) in &files {
        assert_eq!(up.received.get(&f.hash), Some(content), "{} arrived intact", f.path);
    }
    // resumed, not restarted: far fewer chunks than sending everything twice
    let per_file = 4u32 + 1;
    assert!(up.chunks < 13 + per_file * files.len() as u32, "{} chunks: the upload restarted from zero", up.chunks);
    drop(up);
    client.shutdown();
    hub.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_are_asked_for_ten_at_a_time_and_a_missing_file_frees_its_slot() {
    let shared = Arc::new(HubShared::new());
    let mut hashes = Vec::new();
    {
        let mut store = shared.store.lock().unwrap();
        for i in 0..25usize {
            let content: Vec<u8> = (0..(CHUNK + 500 + i)).map(|b| ((b + i * 31) % 253) as u8).collect();
            let hash = hex(&Sha256::digest(&content));
            store.insert(hash.clone(), content);
            hashes.push(hash);
        }
    }
    // one file the hub does not have, asked for first
    let missing = hex(&Sha256::digest(b"not on the hub"));
    shared.hold.store(true, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let dir = std::env::temp_dir().join(format!("lcsync-test-dl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.want_file(&missing, dir.join("missing.nef"));
    for (i, hash) in hashes.iter().enumerate() {
        client.want_file(hash, dir.join(format!("{i:02}.nef")));
    }
    // the hub holds every answer: only one batch was asked for
    assert!(wait_until(Duration::from_secs(5), || shared.wants_seen.load(Ordering::SeqCst) >= crate::DOWNLOAD_BATCH as u32));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(shared.wants_seen.load(Ordering::SeqCst), crate::DOWNLOAD_BATCH as u32, "more than a batch was asked for");
    shared.hold.store(false, Ordering::SeqCst);
    let events = wait_events(&client, Duration::from_secs(30), |e| e.iter().filter(|x| matches!(x, Event::FileDone { .. })).count() == hashes.len());
    assert!(events.iter().any(|e| matches!(e, Event::Error { message, .. } if message.contains(&missing))), "the missing file is reported");
    assert_eq!(shared.wants_seen.load(Ordering::SeqCst), hashes.len() as u32 + 1, "every file asked for once");
    for (i, hash) in hashes.iter().enumerate() {
        let want = shared.store.lock().unwrap().get(hash).cloned().unwrap();
        assert_eq!(std::fs::read(dir.join(format!("{i:02}.nef"))).unwrap(), want);
    }
    client.shutdown();
    hub.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pin_pairing_agrees_on_the_key_and_the_verification_code() {
    // SPAKE2 itself: both sides derive the same key, a wrong PIN does not, and the code matches a
    // directly computed sha256 (the hub's own implementation is the test hub above).
    let pin = Password::new(b"123456");
    let identity = Identity::new(PIN_ID);
    let (a, msg_a) = Spake2::<Ed25519Group>::start_symmetric(&pin, &identity);
    let (b, msg_b) = Spake2::<Ed25519Group>::start_symmetric(&pin, &identity);
    let key_a = a.finish(&msg_b).unwrap();
    let key_b = b.finish(&msg_a).unwrap();
    assert_eq!(key_a, key_b);

    let (c, msg_c) = Spake2::<Ed25519Group>::start_symmetric(&Password::new(b"000000"), &identity);
    let (d, msg_d) = Spake2::<Ed25519Group>::start_symmetric(&pin, &identity);
    let _ = c.finish(&msg_d).unwrap();
    let key_wrong = d.finish(&msg_c).unwrap();
    assert_ne!(key_a, key_wrong, "a wrong PIN must not derive the same key");

    let fp = [3u8; 32];
    let code = lightcraft_sync_proto::pin_verification_code(&fp, &msg_a, &msg_b);
    let mut hasher = Sha256::new();
    hasher.update(fp);
    hasher.update(&msg_a);
    hasher.update(&msg_b);
    let expected: String = hasher.finalize()[..4].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(code, expected);
    assert_eq!(code.len(), 8);

    // End to end against the fake hub: credentials, and the same code on both sides.
    let mut hub_state = HubShared::new();
    hub_state.pin = Some("123456".into());
    let shared = Arc::new(hub_state);
    let (port, _hub) = start_hub_thread(Arc::clone(&shared));
    let (paired, code) = super::pair_pin("127.0.0.1", port, "123456", None).expect("PIN pairing");
    assert_eq!(paired.fingerprint, hex(&shared.fp));
    assert_eq!(Some(code), *shared.code.lock().unwrap());

    // A wrong PIN fails before any credential is issued.
    let err = super::pair_pin("127.0.0.1", port, "000000", None).unwrap_err();
    assert!(matches!(err, super::Error::PinFailed(_)), "unexpected error: {err}");
}

#[test]
fn qr_pairing_stores_the_scanned_fingerprint() {
    let mut hub_state = HubShared::new();
    hub_state.token = Some("one-time".into());
    let shared = Arc::new(hub_state);
    let (port, _hub) = start_hub_thread(Arc::clone(&shared));
    let url = lightcraft_sync_proto::pair_url("127.0.0.1", port, "one-time", &hex(&shared.fp));
    let paired = super::pair_qr(&url).unwrap();
    assert_eq!(paired.fingerprint, hex(&shared.fp));
    assert_eq!(paired.device, DeviceId("phone".into()));
    assert_eq!(paired.port, port);
}

#[test]
fn pair_url_parsing_rejects_what_it_cannot_use() {
    assert!(super::parse_pair_url("https://example").is_err());
    assert!(super::parse_pair_url("lcsync://host/pair?t=x&fp=00").is_err());
    let ok = super::parse_pair_url(&lightcraft_sync_proto::pair_url("203.0.113.11", 7991, "abc", &hex(&[1u8; 32]))).unwrap();
    assert_eq!((ok.host.as_str(), ok.port, ok.token.as_str()), ("203.0.113.11", 7991, "abc"));
    let v6 = super::parse_pair_url(&format!("lcsync://[::1]:7991/pair?t=x&fp={}", hex(&[1u8; 32]))).unwrap();
    assert_eq!((v6.host.as_str(), v6.port), ("::1", 7991));
    // A link from a hub behind a proxy: no fingerprint, a public certificate for the hostname.
    let proxied = super::parse_pair_url("lcsync://hub.example.com/pair?t=abc&trust=webpki&p=%2Fhub%2Fsync").unwrap();
    assert_eq!((proxied.host.as_str(), proxied.port, proxied.path.as_str()), ("hub.example.com", 443, "/hub/sync"));
    assert_eq!(proxied.trust, lightcraft_sync_proto::TrustMode::WebPki);
}

/// A test certificate authority and a leaf it issued for `127.0.0.1`: what a TLS-terminating proxy
/// presents in front of a plain hub.
fn ca_and_leaf() -> (String, Vec<u8>, Vec<u8>) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    ca_params.distinguished_name.push(DnType::CommonName, "lcsync test CA");
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap().signed_by(&leaf_key, &issuer).unwrap();
    (ca_cert.pem(), leaf.der().to_vec(), leaf_key.serialize_der())
}

/// WebPKI mode trusts the public roots and the hostname, not a pinned leaf: a hub's own self-signed
/// certificate is refused, and no session starts.
#[tokio::test(flavor = "multi_thread")]
async fn webpki_trust_refuses_the_hubs_self_signed_certificate() {
    let shared = Arc::new(HubShared::new());
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let mut proxied = creds(port, &shared);
    proxied.trust = lightcraft_sync_proto::TrustMode::WebPki;
    proxied.fingerprint = String::new();
    let client = SyncClient::start(proxied, config());
    let events = wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|e| matches!(e, Event::Disconnected(_))));
    assert!(!has_connected(&events), "a self-signed certificate must not satisfy the public roots");
    assert!(
        events.iter().any(|e| matches!(e, Event::Disconnected(reason) if reason.contains("TLS"))),
        "the disconnect names the TLS failure: {events:#?}"
    );
    client.shutdown();
    hub.abort();
}

/// The WebPKI verifier itself: a certificate issued by a known authority is accepted for the name
/// it was issued to, and refused for another name or when that authority is not trusted.
#[tokio::test(flavor = "multi_thread")]
async fn webpki_trust_checks_the_authority_and_the_hostname() {
    let (ca_pem, leaf_der, leaf_key) = ca_and_leaf();
    let mut hub_state = HubShared::new();
    hub_state.cert_der = leaf_der.clone();
    hub_state.key_der = leaf_key;
    hub_state.fp = Sha256::digest(&leaf_der).into();
    let shared = Arc::new(hub_state);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;

    let ok = super::net::connect_with_roots("127.0.0.1", port, "/sync", super::net::Pin::WebPki, Some(ca_pem.as_bytes())).await;
    assert!(ok.is_ok(), "a leaf from a trusted authority connects: {:?}", ok.err());
    // not in the public roots, and the wrong name for this leaf
    let unknown = super::net::connect_with_roots("127.0.0.1", port, "/sync", super::net::Pin::WebPki, None).await;
    assert!(unknown.is_err(), "an unknown authority is refused");
    let wrong_name = super::net::connect_with_roots("127.0.0.2", port, "/sync", super::net::Pin::WebPki, Some(ca_pem.as_bytes())).await;
    assert!(wrong_name.is_err(), "a certificate for another address is refused");
    hub.abort();
}

/// Only a WebPKI credential skips the pin; a pinned one with no fingerprint is an error, never a
/// silent "trust anything".
#[test]
fn credentials_choose_the_trust_mode_explicitly() {
    let mut c = PairedCredentials {
        host: "127.0.0.1".into(),
        port: 1,
        path: String::new(),
        trust: lightcraft_sync_proto::TrustMode::Pinned,
        fingerprint: String::new(),
        device: DeviceId("d".into()),
        secret: String::new(),
    };
    assert!(c.pin().is_err());
    c.trust = lightcraft_sync_proto::TrustMode::WebPki;
    assert!(matches!(c.pin(), Ok(super::net::Pin::WebPki)));
    assert_eq!(c.ws_path(), "/sync");
    c.path = "/hub/sync".into();
    assert_eq!(c.ws_path(), "/hub/sync");
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_stops_the_background_thread() {
    let shared = Arc::new(HubShared::new());
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), has_connected);
    client.shutdown();
    hub.abort();
}

/// A quit gives the lease back before the socket closes: the hub otherwise sees only an expiry,
/// and every other device stays read-only for the rest of the TTL (27 s on the real library).
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_sends_the_lease_back_first() {
    let shared = Arc::new(HubShared::new());
    shared.grant_lease.store(true, Ordering::SeqCst);
    let (port, hub) = start_hub(Arc::clone(&shared)).await;
    let client = SyncClient::start(creds(port, &shared), config());
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|e| matches!(e, Event::Connected)));
    client.request_lease(false);
    wait_events(&client, Duration::from_secs(5), |e| e.iter().any(|e| matches!(e, Event::LeaseGranted { .. })));
    client.release_lease(Position::ZERO);
    client.shutdown();
    let start = Instant::now();
    while shared.released.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(shared.released.load(Ordering::SeqCst), 1, "the release went out before the connection closed");
    hub.abort();
}
