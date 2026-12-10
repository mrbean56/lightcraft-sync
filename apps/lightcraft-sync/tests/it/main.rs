//! Integration tests: an in-process hub and a minimal TLS WebSocket client that pins the hub
//! certificate by fingerprint, as the desktop and phone clients do.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use lightcraft_sync::{Config, Hub, PinOutcome, TlsMode};
use lightcraft_sync_proto::{
    ClientMsg, DeviceId, DeviceKind, ErrorCode, FilePolicy, FileRef, HubMsg, PAIR_IDENTITY, PROTOCOL, PROTOCOL_MIN, PairLink, PairMethod, PairSide,
    Position, Record, TrustMode, WS_PATH, device_proof, pair_mac, pin_verification_code,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixStream};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

#[path = "../support/mod.rs"]
mod support;

// ---- fixtures -------------------------------------------------------------------------------

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let path = std::env::temp_dir().join(format!("lcsync-it-{}-{}", std::process::id(), NEXT_DIR.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        TempDir(path)
    }

    /// On the repository's disk, not /tmp: an fsync there costs what it costs on the hub's ZFS
    /// dataset, which is the wait the copy test drowned in.
    fn on_disk() -> TempDir {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("target").join(format!(
            "it-disk-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("disk temp dir");
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Short timings so the suite runs in seconds.
fn fast() -> Config {
    Config {
        listen: "127.0.0.1:0".parse().expect("addr"),
        name: "test-hub".into(),
        ttl: Duration::from_millis(500),
        lock_delay: Duration::from_millis(300),
        idle: Duration::from_secs(60),
        qr_ttl: Duration::from_secs(60),
        pin_ttl: Duration::from_secs(5),
        ..Config::default()
    }
}

async fn start(dir: &TempDir) -> Hub {
    Hub::start(fast(), dir.path()).await.expect("hub starts")
}

/// A hub exposed the way a reverse proxy or tunnel wants it: plain WebSocket on a private address,
/// public hostname and certificate handled in front. The pairing link says so.
fn behind_proxy() -> Config {
    Config { tls: TlsMode::None, pair_trust: TrustMode::WebPki, ..fast() }
}

async fn start_behind_proxy(dir: &TempDir) -> Hub {
    Hub::start(behind_proxy(), dir.path()).await.expect("plain hub starts")
}

// ---- pinned-verifier TLS client --------------------------------------------------------------

#[derive(Debug)]
struct Pinned {
    fingerprint: Vec<u8>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = Sha256::digest(end_entity.as_ref());
        if got.as_slice() == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("certificate fingerprint mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

type Socket = WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

struct Client {
    ws: Socket,
    fingerprint_raw: [u8; 32],
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex")).collect()
}

fn raw_fingerprint(hex: &str) -> [u8; 32] {
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&hex_to_bytes(hex));
    raw
}

async fn connect(hub: &Hub) -> Client {
    let fingerprint = hub.fingerprint().to_string();
    let fingerprint_raw = raw_fingerprint(&fingerprint);
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { fingerprint: hex_to_bytes(&fingerprint) }))
        .with_no_client_auth();
    let tcp = TcpStream::connect(hub.addr()).await.expect("tcp connect");
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("lightcraft-sync").expect("server name"), tcp)
        .await
        .expect("tls connect");
    let url = format!("wss://lightcraft-sync:{}/sync", hub.addr().port());
    // the same limits the real client uses: one shared constant
    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(lightcraft_sync_proto::MAX_MESSAGE))
        .max_frame_size(Some(lightcraft_sync_proto::MAX_MESSAGE));
    let (ws, _) = tokio_tungstenite::client_async_with_config(url, tls, Some(limits)).await.expect("websocket upgrade");
    Client { ws, fingerprint_raw }
}

impl Client {
    /// Wrap a socket opened some other way (through the test proxy) with the identity the pairing
    /// exchange will check MACs against: the hub's certificate hash, which the hub also sends.
    fn wrap(ws: Socket, fingerprint_raw: [u8; 32]) -> Client {
        Client { ws, fingerprint_raw }
    }

    async fn send(&mut self, msg: ClientMsg) {
        self.ws.send(Message::Text(serde_json::to_string(&msg).expect("serialize").into())).await.expect("send");
    }

    async fn next(&mut self) -> HubMsg {
        loop {
            let message = timeout(Duration::from_secs(5), self.ws.next()).await.expect("hub message").expect("stream open").expect("ws frame");
            match message {
                Message::Text(text) => return serde_json::from_str(&text).expect("hub JSON"),
                Message::Close(_) => panic!("hub closed the connection"),
                _ => continue,
            }
        }
    }

    async fn recv_until<T>(&mut self, mut pick: impl FnMut(&HubMsg) -> Option<T>) -> T {
        loop {
            let message = self.next().await;
            if let Some(value) = pick(&message) {
                return value;
            }
        }
    }

    /// True when nothing arrives within `wait` (after the caller drained expected messages).
    async fn quiet(&mut self, wait: Duration) -> bool {
        timeout(wait, self.ws.next()).await.is_err()
    }

    async fn challenge(&mut self) -> Vec<u8> {
        let nonce = self
            .recv_until(|m| match m {
                HubMsg::Challenge { protocol, nonce } => {
                    // the hub advertises the oldest protocol it serves; this client speaks PROTOCOL
                    assert_eq!(*protocol, PROTOCOL_MIN);
                    Some(nonce.clone())
                }
                _ => None,
            })
            .await;
        STANDARD.decode(nonce).expect("nonce base64")
    }

    async fn hello(&mut self, device: &DeviceId, secret: &[u8], have: Position, policy: FilePolicy) {
        self.hello_version(device, secret, have, policy, PROTOCOL).await;
    }

    /// Hello with an explicit protocol version: what a version-1 client (an old phone build) sends.
    async fn hello_version(&mut self, device: &DeviceId, secret: &[u8], have: Position, policy: FilePolicy, protocol: u32) {
        let nonce = self.challenge().await;
        self.send(ClientMsg::Hello {
            protocol,
            device: device.clone(),
            proof: device_proof(secret, &nonce),
            have,
            app: "it".into(),
            files: policy,
            name: None,
            kind: None,
            caps: Vec::new(),
        })
        .await;
    }

    async fn welcome(&mut self) -> (Position, Option<lightcraft_sync_proto::LeaseInfo>) {
        self.recv_until(|m| match m {
            HubMsg::Welcome { head, lease, .. } => Some((*head, lease.clone())),
            _ => None,
        })
        .await
    }

    async fn file_list(&mut self) -> Vec<FileRef> {
        self.recv_until(|m| match m {
            HubMsg::FileList { files } => Some(files.clone()),
            _ => None,
        })
        .await
    }

    async fn pair_qr(&mut self, token: &str, name: &str, kind: DeviceKind) -> (DeviceId, Vec<u8>) {
        let _ = self.challenge().await;
        self.send(ClientMsg::Pair { pair: PairMethod::Qr { token: token.into() }, name: name.into(), kind }).await;
        match self.next().await {
            HubMsg::Paired { device, secret } => (device, STANDARD.decode(secret).expect("secret base64")),
            other => panic!("expected Paired, got {other:?}"),
        }
    }

    async fn pair_pin(&mut self, pin: &str, name: &str, kind: DeviceKind) -> Result<(DeviceId, Vec<u8>, String), String> {
        let _ = self.challenge().await;
        let (state, message) = Spake2::<Ed25519Group>::start_symmetric(&Password::new(pin.as_bytes()), &Identity::new(PAIR_IDENTITY.as_bytes()));
        self.send(ClientMsg::Pair { pair: PairMethod::Pin { spake: STANDARD.encode(&message) }, name: name.into(), kind }).await;
        let (hub_message, mac, id) = match self.next().await {
            HubMsg::PairPin { spake, mac, id } => (STANDARD.decode(spake).expect("spake base64"), mac, id),
            HubMsg::Error { message, .. } => return Err(message),
            other => panic!("expected PairPin, got {other:?}"),
        };
        // the hub's identity hash it sends: the same as the one we pinned when it terminates TLS
        // itself, and the only one we can check when a proxy does
        let identity = id.as_deref().map(raw_fingerprint).unwrap_or(self.fingerprint_raw);
        if let Some(id) = id.as_deref() {
            assert_eq!(raw_fingerprint(id), self.fingerprint_raw, "the hub names its own certificate");
        }
        let key = state.finish(&hub_message).expect("spake finish");
        if pair_mac(&key, PairSide::Hub, &identity) != mac {
            return Err("wrong PIN".into());
        }
        let verification = pin_verification_code(&identity, &message, &hub_message);
        self.send(ClientMsg::PairConfirm { mac: pair_mac(&key, PairSide::Client, &identity) }).await;
        match self.next().await {
            HubMsg::Paired { device, secret } => Ok((device, STANDARD.decode(secret).expect("secret base64"), verification)),
            HubMsg::Error { message, .. } => Err(message),
            other => panic!("expected Paired, got {other:?}"),
        }
    }

    async fn grant(&mut self) -> (u64, Option<u64>, bool) {
        self.recv_until(|m| match m {
            HubMsg::LeaseGranted { epoch, ttl_ms, travel } => Some((*epoch, *ttl_ms, *travel)),
            _ => None,
        })
        .await
    }

    async fn denied(&mut self) -> String {
        self.recv_until(|m| match m {
            HubMsg::LeaseDenied { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .await
    }

    async fn lost(&mut self) -> (u64, String) {
        self.recv_until(|m| match m {
            HubMsg::LeaseLost { epoch, reason } => Some((*epoch, reason.clone())),
            _ => None,
        })
        .await
    }

    async fn error(&mut self, code: ErrorCode) {
        self.recv_until(|m| match m {
            HubMsg::Error { code: got, .. } if *got == code => Some(()),
            _ => None,
        })
        .await
    }
}

fn admin(hub: &Hub, command: &str) -> Value {
    hub.admin(json!({ "cmd": command }))
}

fn pair_token(hub: &Hub) -> String {
    let answer = hub.admin(json!({ "cmd": "pair-qr", "host": "127.0.0.1" }));
    assert_eq!(answer["ok"], Value::Bool(true), "{answer}");
    answer["token"].as_str().expect("token").to_string()
}

async fn pair_device(hub: &Hub, name: &str, kind: DeviceKind) -> (Client, DeviceId, Vec<u8>) {
    let token = pair_token(hub);
    let mut client = connect(hub).await;
    let (device, secret) = client.pair_qr(&token, name, kind).await;
    client.welcome().await;
    client.file_list().await;
    (client, device, secret)
}

fn record(seq: u64) -> Record {
    Record { seq, line: format!("{{\"seq\":{seq},\"crc\":7,\"op\":{{\"kind\":\"test\",\"n\":{seq}}}}}") }
}

fn advance(from: Position, records: &[Record]) -> Position {
    records.iter().fold(from, |position, record| position.advance(record).expect("advance"))
}

// ---- pairing --------------------------------------------------------------------------------

#[tokio::test]
async fn qr_pairing_is_single_use_and_hello_checks_the_proof() {
    let dir = TempDir::new();
    let hub = start(&dir).await;
    let answer = hub.admin(json!({ "cmd": "pair-qr", "host": "127.0.0.1" }));
    assert_eq!(answer["ok"], Value::Bool(true));
    let url = answer["url"].as_str().expect("url");
    assert!(url.starts_with("lcsync://127.0.0.1:"), "{url}");
    assert!(url.contains(&format!("fp={}", hub.fingerprint())), "{url}");
    let token = answer["token"].as_str().expect("token").to_string();

    let mut client = connect(&hub).await;
    let (device, secret) = client.pair_qr(&token, "laptop", DeviceKind::Desktop).await;
    client.welcome().await;
    client.file_list().await;

    // A used QR token is refused.
    let mut replay = connect(&hub).await;
    let _ = replay.challenge().await;
    replay.send(ClientMsg::Pair { pair: PairMethod::Qr { token }, name: "x".into(), kind: DeviceKind::Desktop }).await;
    replay.error(ErrorCode::BadPairing).await;

    // The device authenticates on a fresh connection.
    let mut again = connect(&hub).await;
    again.hello(&device, &secret, Position::ZERO, FilePolicy::Full).await;
    let (head, _) = again.welcome().await;
    assert_eq!(head, Position::ZERO);
    again.file_list().await;

    // A wrong secret is refused.
    let mut impostor = connect(&hub).await;
    let nonce = impostor.challenge().await;
    impostor
        .send(ClientMsg::Hello {
            protocol: PROTOCOL,
            device: device.clone(),
            proof: STANDARD.encode([0u8; 32]),
            have: Position::ZERO,
            app: "it".into(),
            files: FilePolicy::Full,
            name: None,
            kind: None,
            caps: Vec::new(),
        })
        .await;
    assert_eq!(nonce.len(), 16);
    impostor.error(ErrorCode::BadProof).await;
    hub.stop().await;
}

#[tokio::test]
async fn a_public_url_is_advertised_in_pairing_qrs() {
    let dir = TempDir::new();
    let mut config = fast();
    config.public_url = Some(("sync.example.com".into(), 443));
    let hub = Hub::start(config, dir.path()).await.expect("hub starts");

    assert_eq!(admin(&hub, "status")["public_url"], json!("sync.example.com:443"));
    let answer = hub.admin(json!({ "cmd": "pair-qr" }));
    assert_eq!(answer["ok"], Value::Bool(true));
    let url = answer["url"].as_str().expect("url");
    assert!(url.starts_with("lcsync://sync.example.com:443/pair?t="), "{url}");
    assert!(url.contains(&format!("fp={}", hub.fingerprint())), "{url}");

    // An explicit host and port still win: the same hub can print a LAN QR.
    let answer = hub.admin(json!({ "cmd": "pair-qr", "host": "203.0.113.5", "port": 7991 }));
    assert!(answer["url"].as_str().expect("url").starts_with("lcsync://203.0.113.5:7991/pair?t="), "{answer}");
    hub.stop().await;
}

#[tokio::test]
async fn pin_pairing_matches_the_verification_code_and_refuses_wrong_pins() {
    let dir = TempDir::new();
    let hub = start(&dir).await;

    let (first, outcome) = hub.start_pin().expect("pin");
    let pin = first["pin"].as_str().expect("pin").to_string();
    let mut client = connect(&hub).await;
    let (device, _secret, verification) = client.pair_pin(&pin, "phone", DeviceKind::Phone).await.expect("right PIN pairs");
    client.welcome().await;
    client.file_list().await;
    match outcome.await.expect("outcome") {
        PinOutcome::Paired { device: paired, name, verification: code } => {
            assert_eq!(paired, device.0);
            assert_eq!(name, "phone");
            assert_eq!(code, verification, "both screens show the same 8 hex digits");
        }
        PinOutcome::Failed(reason) => panic!("pairing failed: {reason}"),
    }

    // Wrong PIN: the hub's MAC does not verify, and the right PIN still works afterwards.
    let (first, _outcome) = hub.start_pin().expect("pin");
    let pin = first["pin"].as_str().expect("pin").to_string();
    let wrong = if pin == "000000" { "111111" } else { "000000" };
    let mut bad = connect(&hub).await;
    assert!(bad.pair_pin(wrong, "impostor", DeviceKind::Phone).await.is_err());
    let mut good = connect(&hub).await;
    assert!(good.pair_pin(&pin, "phone", DeviceKind::Phone).await.is_ok(), "attempts remain");
    hub.stop().await;
}

#[tokio::test]
async fn pin_pairing_stops_after_five_attempts() {
    let dir = TempDir::new();
    let hub = start(&dir).await;
    let (first, outcome) = hub.start_pin().expect("pin");
    let pin = first["pin"].as_str().expect("pin").to_string();
    let wrong = if pin == "000000" { "111111" } else { "000000" };
    for attempt in 0..5 {
        let mut client = connect(&hub).await;
        assert!(client.pair_pin(wrong, "impostor", DeviceKind::Phone).await.is_err(), "attempt {attempt}");
    }
    let mut sixth = connect(&hub).await;
    assert!(sixth.pair_pin(&pin, "phone", DeviceKind::Phone).await.is_err(), "no attempts left, even with the right PIN");
    match outcome.await.expect("outcome") {
        PinOutcome::Failed(reason) => assert!(reason.contains("PIN") || reason.contains("attempt"), "{reason}"),
        PinOutcome::Paired { .. } => panic!("must not pair after five wrong attempts"),
    }
    hub.stop().await;
}

// ---- lease ----------------------------------------------------------------------------------

#[tokio::test]
async fn lease_grant_renew_expiry_and_lock_delay() {
    let dir = TempDir::new();
    let hub = start(&dir).await;
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, b_id, _) = pair_device(&hub, "phone", DeviceKind::Phone).await;

    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, ttl, travel) = a.grant().await;
    assert_eq!(epoch, 1);
    assert_eq!(ttl, Some(500));
    assert!(!travel);

    a.send(ClientMsg::LeaseRenew { epoch }).await;
    assert_eq!(a.grant().await.0, epoch, "renew keeps the epoch");

    // The holder is active: B's request asks it to hand over.
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert!(b.denied().await.contains("handover"));
    let (from, _name, auto) = a
        .recv_until(|m| match m {
            HubMsg::HandoverPrompt { from, from_name, auto } => Some((from.clone(), from_name.clone(), *auto)),
            _ => None,
        })
        .await;
    assert_eq!(from, b_id);
    assert!(!auto, "an active holder gets the user prompt");

    // Stop renewing: in the lock-delay window a request is refused.
    sleep(Duration::from_millis(600)).await;
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert!(b.denied().await.contains("lock delay"));

    // Past expiry + lock delay the hub drops the lease and tells the holder.
    let (lost_epoch, _) = a.lost().await;
    assert_eq!(lost_epoch, epoch);
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert_eq!(b.grant().await.0, epoch + 1);
    hub.stop().await;
}

#[tokio::test]
async fn idle_holder_is_asked_to_hand_over_without_user_input() {
    let dir = TempDir::new();
    let mut config = fast();
    config.idle = Duration::from_millis(200);
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, b_id, _) = pair_device(&hub, "phone", DeviceKind::Phone).await;

    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    sleep(Duration::from_millis(300)).await;

    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert!(b.denied().await.contains("asked to hand over"));
    let (from, auto) = a
        .recv_until(|m| match m {
            HubMsg::HandoverPrompt { from, auto, .. } => Some((from.clone(), *auto)),
            _ => None,
        })
        .await;
    assert_eq!(from, b_id);
    assert!(auto, "an idle holder is asked to accept automatically");
    assert!(b.quiet(Duration::from_millis(200)).await, "never grant over a connected holder without its answer");

    a.send(ClientMsg::HandoverAnswer { to: b_id, accept: true }).await;
    assert_eq!(b.grant().await.0, epoch + 1);
    assert_eq!(a.lost().await.0, epoch);
    hub.stop().await;
}

#[tokio::test]
async fn unanswered_auto_prompt_falls_back_to_expiry_and_force() {
    let dir = TempDir::new();
    let mut config = fast();
    config.idle = Duration::from_millis(100);
    config.handover_wait = Duration::from_millis(100);
    config.ttl = Duration::from_millis(400);
    config.lock_delay = Duration::from_millis(200);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, _b_id, _) = pair_device(&hub, "phone", DeviceKind::Phone).await;

    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    sleep(Duration::from_millis(150)).await;
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert!(b.denied().await.contains("asked to hand over"));
    let _ = a
        .recv_until(|m| match m {
            HubMsg::HandoverPrompt { auto: true, .. } => Some(()),
            _ => None,
        })
        .await;

    // No answer: the hub declares the holder unresponsive instead of granting.
    assert!(b.denied().await.contains("did not answer"), "fallback after the auto-prompt wait");
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert!(b.denied().await.contains("not answering"));
    assert!(a.quiet(Duration::from_millis(150)).await, "no second prompt for an unresponsive holder");

    // Until expiry + lock delay, force is still refused.
    b.send(ClientMsg::LeaseForce).await;
    let reason = b.denied().await;
    assert!(reason.contains("lock delay") || reason.contains("still holds"), "{reason}");

    // Past expiry + lock delay the lease is gone and force succeeds.
    sleep(Duration::from_millis(500)).await;
    b.send(ClientMsg::LeaseForce).await;
    assert_eq!(b.grant().await.0, epoch + 1);
    assert_eq!(a.lost().await.0, epoch);
    hub.stop().await;
}

#[tokio::test]
async fn prompt_handover_needs_the_holder_to_accept() {
    let dir = TempDir::new();
    let mut config = fast();
    config.idle = Duration::from_secs(60);
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, b_id, _) = pair_device(&hub, "phone", DeviceKind::Phone).await;

    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert!(b.denied().await.contains("handover"));
    let auto = a
        .recv_until(|m| match m {
            HubMsg::HandoverPrompt { from, auto, .. } if *from == b_id => Some(*auto),
            _ => None,
        })
        .await;
    assert!(!auto, "an active holder gets the user prompt");

    a.send(ClientMsg::HandoverAnswer { to: b_id.clone(), accept: false }).await;
    assert!(b.denied().await.contains("refused"));

    // A asks this time; B (now the requester is A) waits, B's holder refuses? Ask again and accept.
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert!(b.denied().await.contains("handover"), "B already asked before the refusal, ask again");
    let _ = a
        .recv_until(|m| match m {
            HubMsg::HandoverPrompt { from, .. } if *from == b_id => Some(()),
            _ => None,
        })
        .await;
    a.send(ClientMsg::HandoverAnswer { to: b_id.clone(), accept: true }).await;
    assert_eq!(b.grant().await.0, epoch + 1);
    assert_eq!(a.lost().await.0, epoch);
    assert_eq!(admin(&hub, "status")["lease"]["holder"], json!(b_id.0));
    hub.stop().await;
}

#[tokio::test]
async fn force_take_displaces_the_holder_and_stale_records_are_refused() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, _b_id, _) = pair_device(&hub, "phone", DeviceKind::Phone).await;

    a.send(ClientMsg::LeaseRequest { travel: true }).await;
    let (epoch, ttl, travel) = a.grant().await;
    assert!(travel);
    assert_eq!(ttl, None, "a travel lease has no TTL");

    // A travel lease can be broken with LeaseForce.
    b.send(ClientMsg::LeaseForce).await;
    let (new_epoch, _, new_travel) = b.grant().await;
    assert_eq!(new_epoch, epoch + 1);
    assert!(!new_travel);
    assert_eq!(a.lost().await.0, epoch);

    let r1 = record(1);
    a.send(ClientMsg::Records { epoch, prev: Position::ZERO, items: vec![r1.clone()] }).await;
    a.error(ErrorCode::StaleEpoch).await;

    b.send(ClientMsg::Records { epoch: new_epoch, prev: Position::ZERO, items: vec![r1.clone()] }).await;
    let at = b
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;
    assert_eq!(at, advance(Position::ZERO, &[r1]));

    // prev is not the head: PositionMismatch, nothing appended.
    b.send(ClientMsg::Records { epoch: new_epoch, prev: Position::ZERO, items: vec![record(2)] }).await;
    b.error(ErrorCode::PositionMismatch).await;
    assert_eq!(admin(&hub, "status")["head"]["seq"], json!(1));
    hub.stop().await;
}

// ---- records --------------------------------------------------------------------------------

#[tokio::test]
async fn records_fan_out_and_replicas_catch_up_after_a_reconnect() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, b_id, b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    let (mut c, _c_id, _) = pair_device(&hub, "tablet", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;

    let r1 = record(1);
    let r2 = record(2);
    a.send(ClientMsg::Records { epoch, prev: Position::ZERO, items: vec![r1.clone(), r2.clone()] }).await;
    let at = a
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;
    assert_eq!(at, advance(Position::ZERO, &[r1.clone(), r2.clone()]));

    for replica in [&mut b, &mut c] {
        let (prev, items) = replica
            .recv_until(|m| match m {
                HubMsg::Records { prev, items } => Some((*prev, items.clone())),
                _ => None,
            })
            .await;
        assert_eq!(prev, Position::ZERO);
        assert_eq!(&items[..], &[r1.clone(), r2.clone()]);
    }

    // B disconnects, A appends r3, B reconnects with its position and gets only r3.
    let r3 = record(3);
    drop(b);
    a.send(ClientMsg::Records { epoch, prev: at, items: vec![r3.clone()] }).await;
    let head = a
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;

    let mut again = connect(&hub).await;
    again.hello(&b_id, &b_secret, at, FilePolicy::Previews).await;
    let (welcome_head, _) = again.welcome().await;
    assert_eq!(welcome_head, head);
    again.file_list().await;
    let (prev, items) = again
        .recv_until(|m| match m {
            HubMsg::Records { prev, items } => Some((*prev, items.clone())),
            _ => None,
        })
        .await;
    assert_eq!(prev, at);
    assert_eq!(items, vec![r3]);

    // Already at the head: no records follow.
    let mut current = connect(&hub).await;
    current.hello(&b_id, &b_secret, head, FilePolicy::Previews).await;
    current.welcome().await;
    current.file_list().await;
    assert!(current.quiet(Duration::from_millis(200)).await, "nothing to catch up");

    // Leave the lease cleanly: the epoch must be released, not linger.
    let epoch = admin(&hub, "status")["lease"]["epoch"].as_u64().expect("epoch");
    a.send(ClientMsg::LeaseRelease { epoch, at: head }).await;
    current.recv_until(|m| matches!(m, HubMsg::LeaseState { lease: None }).then_some(())).await;
    hub.stop().await;
}

#[tokio::test]
async fn an_empty_hub_takes_the_holders_snapshot_as_its_start() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (_b, b_id, b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    // A compacted library: nothing to resend, so the holder pushes its snapshot at its own
    // position, past the empty hub's head.
    let at = advance(Position::ZERO, &[record(1), record(2), record(3)]);
    let snap = "{\"version\":14,\"edits\":[]}".to_string();
    a.send(ClientMsg::SnapshotPut { epoch, at, snap: snap.clone() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;

    // The hub's head is the snapshot's position now: a device that joins gets it.
    let mut fresh = connect(&hub).await;
    fresh.hello(&b_id, &b_secret, Position::ZERO, FilePolicy::Previews).await;
    let (head, _) = fresh.welcome().await;
    assert_eq!(head, at);
    let (got_at, got_snap) = fresh
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, snap } => Some((*at, snap.clone())),
            _ => None,
        })
        .await;
    assert_eq!(got_at, at);
    assert_eq!(got_snap, snap);
    hub.stop().await;
}

#[tokio::test]
async fn a_snapshot_bigger_than_16_mib_goes_up_and_comes_back_down() {
    // The live test's 50 GB library had a 16.97 MB snapshot: over tungstenite's default 16 MiB
    // frame, so a replica could never catch up.
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (_b, b_id, b_secret) = pair_device(&hub, "replica", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let at = advance(Position::ZERO, &[record(1)]);
    let unit = "{\"path\":\"@LIB/Originals/2026/IMG_0001.NEF\",\"rating\":3},";
    let snap = unit.repeat((20 << 20) / unit.len() + 1);
    assert!(snap.len() > 20 << 20);
    a.send(ClientMsg::SnapshotPut { epoch, at, snap: snap.clone() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;

    let mut fresh = connect(&hub).await;
    fresh.hello(&b_id, &b_secret, Position::ZERO, FilePolicy::Full).await;
    let (head, _) = fresh.welcome().await;
    assert_eq!(head, at);
    let (got_at, got_len, same) = fresh
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, snap: got } => Some((*at, got.len(), *got == snap)),
            _ => None,
        })
        .await;
    assert_eq!(got_at, at);
    assert_eq!(got_len, snap.len());
    assert!(same);
    hub.stop().await;
}

#[tokio::test]
async fn snapshot_upload_replaces_the_log_and_serves_diverged_replicas() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, b_id, b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let records = vec![record(1), record(2)];
    a.send(ClientMsg::Records { epoch, prev: Position::ZERO, items: records.clone() }).await;
    let at = advance(Position::ZERO, &records);
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let _ = b.recv_until(|m| matches!(m, HubMsg::Records { .. }).then_some(())).await;

    let snap = "{\"version\":14,\"edits\":[]}".to_string();
    a.send(ClientMsg::SnapshotPut { epoch, at, snap: snap.clone() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let (snap_at, snap_text) = b
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, snap } => Some((*at, snap.clone())),
            _ => None,
        })
        .await;
    assert_eq!(snap_at, at);
    assert_eq!(snap_text, snap);

    // A device that is behind the snapshot gets the snapshot, not records.
    let mut fresh = connect(&hub).await;
    let (device, secret) = {
        let token = pair_token(&hub);
        let (device, secret) = fresh.pair_qr(&token, "new", DeviceKind::Desktop).await;
        (device, secret)
    };
    let _ = fresh.welcome().await;
    fresh.file_list().await;
    let (got_at, got_snap) = fresh
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, snap } => Some((*at, snap.clone())),
            _ => None,
        })
        .await;
    assert_eq!(got_at, at);
    assert_eq!(got_snap, snap);

    // Same seq, different checksum: the replica diverged, snapshot again.
    let mut diverged = connect(&hub).await;
    diverged.hello(&b_id, &b_secret, Position { seq: at.seq, checksum: at.checksum ^ 1 }, FilePolicy::Previews).await;
    diverged.welcome().await;
    diverged.file_list().await;
    let (diverged_at, _) = diverged
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, .. } => Some((*at, ())),
            _ => None,
        })
        .await;
    assert_eq!(diverged_at, at);

    // A replica ahead of the hub is repaired the same way.
    let mut ahead = connect(&hub).await;
    ahead.hello(&device, &secret, Position { seq: at.seq + 5, checksum: 3 }, FilePolicy::Full).await;
    ahead.welcome().await;
    ahead.file_list().await;
    let _ = ahead.recv_until(|m| matches!(m, HubMsg::Snapshot { .. }).then_some(())).await;
    hub.stop().await;
}

/// The 2026-12-08 incident: a library whose catalog was written outside sync (the official app
/// ran on it, or an offline edit was never pushed) is at 1658 while the hub is at 1656. The old
/// client installed the hub's snapshot and set 1658 aside, so the change never reached the hub.
/// Now the device asks for the lease and pushes its records from the hub's head, and the other
/// replica gets them.
#[tokio::test]
async fn a_library_ahead_of_the_hub_pushes_its_records_to_the_hub_and_the_replica() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, a_id, a_secret) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, _b_id, _b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    // the hub holds a snapshot at 2 and records 3-4 (the seeded state)
    let at2 = advance(Position::ZERO, &[record(1), record(2)]);
    a.send(ClientMsg::SnapshotPut { epoch, at: at2, snap: "{\"version\":14}".into() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let (r3, r4) = (record(3), record(4));
    a.send(ClientMsg::Records { epoch, prev: at2, items: vec![r3.clone(), r4.clone()] }).await;
    let head4 = a
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;
    assert_eq!(head4.seq, 4);
    let _ = b.recv_until(|m| matches!(m, HubMsg::Records { .. }).then_some(())).await;

    // the app without sync appends two records (an import and a saved version): position 6
    let (r5, r6) = (record(5), record(6));
    let ahead = advance(head4, &[r5.clone(), r6.clone()]);
    a.send(ClientMsg::LeaseRelease { epoch, at: head4 }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::LeaseState { lease: None }).then_some(())).await;
    drop(a);

    let mut a2 = connect(&hub).await;
    a2.hello(&a_id, &a_secret, ahead, FilePolicy::Full).await;
    let (welcome_head, _) = a2.welcome().await;
    assert_eq!(welcome_head, head4, "the hub is still behind the library");
    a2.file_list().await;
    // the hub sends its own snapshot (an older catalog); the fixed client ignores it
    let (snapshot_at, _) = a2
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, .. } => Some((*at, ())),
            _ => None,
        })
        .await;
    assert!(snapshot_at.seq < ahead.seq, "the hub's snapshot is the older one");

    // as the lease holder it pushes exactly what the hub lacks, from the hub's head
    a2.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch2, _, _) = a2.grant().await;
    a2.send(ClientMsg::Records { epoch: epoch2, prev: head4, items: vec![r5.clone(), r6.clone()] }).await;
    let acked = a2
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;
    assert_eq!(acked.seq, ahead.seq, "the hub now holds the library's changes");
    let (prev, items) = b
        .recv_until(|m| match m {
            HubMsg::Records { prev, items } => Some((*prev, items.clone())),
            _ => None,
        })
        .await;
    assert_eq!(prev, head4);
    assert_eq!(items, vec![r5, r6], "the replica gets the records, not a snapshot");
    let status = admin(&hub, "status");
    assert_eq!(status["head"]["seq"].as_u64(), Some(6));
    hub.stop().await;
}

/// A library whose log was compacted past the hub's head has no records to resend: the holder
/// seeds its snapshot instead. The hub keeps its pairing, file index and tombstones.
#[tokio::test]
async fn a_compacted_library_ahead_of_the_hub_seeds_its_snapshot_and_files_stay() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, a_id, a_secret) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, _b_id, _b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let at2 = advance(Position::ZERO, &[record(1), record(2)]);
    a.send(ClientMsg::SnapshotPut { epoch, at: at2, snap: "{\"version\":14,\"photos\":[]}".into() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let _ = b.recv_until(|m| matches!(m, HubMsg::Snapshot { .. }).then_some(())).await;
    let file = upload(&mut a, "@LIB/Originals/2026/a.NEF", b"a nef").await;
    assert!(index_paths(&dir, |p| p.contains(&file.path)).await.contains(&file.path));
    a.send(ClientMsg::LeaseRelease { epoch, at: at2 }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::LeaseState { lease: None }).then_some(())).await;
    drop(a);

    // the library was compacted at 6 (two out-of-band records, its log gone): position 6
    let ahead = advance(at2, &[record(3), record(4), record(5), record(6)]);
    let mut a2 = connect(&hub).await;
    a2.hello(&a_id, &a_secret, ahead, FilePolicy::Full).await;
    a2.welcome().await;
    a2.file_list().await;
    let _ = a2.recv_until(|m| matches!(m, HubMsg::Snapshot { .. }).then_some(())).await;
    a2.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch2, _, _) = a2.grant().await;
    let snap = "{\"version\":14,\"photos\":[{\"id\":3353}]}".to_string();
    a2.send(ClientMsg::SnapshotPut { epoch: epoch2, at: ahead, snap: snap.clone() }).await;
    let acked = a2
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;
    assert_eq!(acked, ahead);
    // the replica is rebased on the new snapshot, and the file index was not touched
    let (snap_at, snap_text) = b
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, snap } => Some((*at, snap.clone())),
            _ => None,
        })
        .await;
    assert_eq!((snap_at, snap_text.as_str()), (ahead, snap.as_str()));
    assert!(index_paths(&dir, |p| p.contains(&file.path)).await.contains(&file.path), "pairing/index/files kept");
    assert_eq!(admin(&hub, "status")["head"]["seq"].as_u64(), Some(6));
    hub.stop().await;
}

/// While another device holds the lease, an ahead library keeps its records, stays read-only and
/// waits: the request is refused, nothing is sent, and the push goes out once the lease is free.
#[tokio::test]
async fn an_ahead_library_waits_for_the_lease_and_keeps_its_records() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, a_id, a_secret) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, _b_id, _b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let r1 = record(1);
    a.send(ClientMsg::Records { epoch, prev: Position::ZERO, items: vec![r1.clone()] }).await;
    let head1 = a
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;
    a.send(ClientMsg::LeaseRelease { epoch, at: head1 }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::LeaseState { lease: None }).then_some(())).await;
    drop(a);
    // B takes the lease and keeps it
    b.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (b_epoch, _, _) = b.grant().await;

    // A comes back ahead by one record of its own: refused while B edits, nothing sent
    let r2 = record(2);
    let ahead = advance(head1, std::slice::from_ref(&r2));
    let mut a2 = connect(&hub).await;
    a2.hello(&a_id, &a_secret, ahead, FilePolicy::Full).await;
    a2.welcome().await;
    a2.file_list().await;
    // the hub asks B; B refuses, so A hears why and keeps its record
    let _ = a2.recv_until(|m| matches!(m, HubMsg::Error { .. }).then_some(())).await;
    a2.send(ClientMsg::LeaseRequest { travel: false }).await;
    let _ = b.recv_until(|m| matches!(m, HubMsg::HandoverPrompt { .. }).then_some(())).await;
    b.send(ClientMsg::HandoverAnswer { to: a_id.clone(), accept: false }).await;
    let reason = a2.denied().await;
    assert!(!reason.is_empty());
    assert_eq!(admin(&hub, "status")["head"]["seq"].as_u64(), Some(1), "the hub never took them");

    // B gives the lease back: now the request is granted and the records go up
    b.send(ClientMsg::LeaseRelease { epoch: b_epoch, at: head1 }).await;
    let _ = b.recv_until(|m| matches!(m, HubMsg::LeaseState { lease: None }).then_some(())).await;
    a2.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch2, _, _) = a2.grant().await;
    a2.send(ClientMsg::Records { epoch: epoch2, prev: head1, items: vec![r2] }).await;
    let acked = a2
        .recv_until(|m| match m {
            HubMsg::Ack { at } => Some(*at),
            _ => None,
        })
        .await;
    assert_eq!(acked, ahead);
    // B, a replica again, gets them
    let (prev, items) = b
        .recv_until(|m| match m {
            HubMsg::Records { prev, items } => Some((*prev, items.clone())),
            _ => None,
        })
        .await;
    assert_eq!(prev.seq, 1);
    assert_eq!(items.len(), 1);
    hub.stop().await;
}

/// True divergence: the hub holds a different chain at the device's seq. It never accepts records
/// that do not follow its head; the device's only way back is a snapshot at its position (the client
/// saves the local records aside first, then takes the lease and seeds it).
#[tokio::test]
async fn a_diverged_chain_is_refused_as_records_and_replaced_only_by_a_snapshot() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, a_id, a_secret) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (mut b, _b_id, _b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let at2 = advance(Position::ZERO, &[record(1), record(2)]);
    a.send(ClientMsg::SnapshotPut { epoch, at: at2, snap: "{\"version\":14}".into() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let _ = b.recv_until(|m| matches!(m, HubMsg::Snapshot { .. }).then_some(())).await;
    a.send(ClientMsg::LeaseRelease { epoch, at: at2 }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::LeaseState { lease: None }).then_some(())).await;
    drop(a);

    // the device's chain at the same seq is another one
    let diverged = Position { seq: at2.seq, checksum: at2.checksum ^ 1 };
    let mut a2 = connect(&hub).await;
    a2.hello(&a_id, &a_secret, diverged, FilePolicy::Full).await;
    a2.welcome().await;
    a2.file_list().await;
    let (snap_at, _) = a2
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, .. } => Some((*at, ())),
            _ => None,
        })
        .await;
    assert_eq!(snap_at.seq, at2.seq, "the hub repairs a diverged replica with its snapshot");
    // a record batch with a prev that is not the head is refused
    a2.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch2, _, _) = a2.grant().await;
    a2.send(ClientMsg::Records { epoch: epoch2, prev: diverged, items: vec![record(3)] }).await;
    a2.error(ErrorCode::PositionMismatch).await;
    // the holder's snapshot at its own position is the way back, and the replica gets it
    let snap = "{\"version\":14,\"photos\":[{\"id\":1}]}".to_string();
    a2.send(ClientMsg::SnapshotPut { epoch: epoch2, at: diverged, snap: snap.clone() }).await;
    let _ = a2.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let (got_at, got_snap) = b
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, snap } => Some((*at, snap.clone())),
            _ => None,
        })
        .await;
    assert_eq!((got_at, got_snap.as_str()), (diverged, snap.as_str()));
    hub.stop().await;
}

// ---- files ----------------------------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn file_upload_resumes_and_replicas_download_with_an_offset() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, a_id, a_secret) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let _ = a.grant().await;

    let content: Vec<u8> = (0..5000u32).map(|n| (n % 251) as u8).collect();
    let hash = sha256_hex(&content);
    let reference = FileRef { path: "Originals/a.nef".into(), hash: hash.clone(), size: content.len() as u64 };

    a.send(ClientMsg::FileHave { files: vec![reference.clone()] }).await;
    let (want_hash, offset) = a
        .recv_until(|m| match m {
            HubMsg::FileWant { hash, offset } => Some((hash.clone(), *offset)),
            _ => None,
        })
        .await;
    assert_eq!(want_hash, hash);
    assert_eq!(offset, 0);

    // Send the first 2000 bytes, then drop the connection mid-upload.
    a.send(ClientMsg::FileChunk { hash: hash.clone(), offset: 0, data: STANDARD.encode(&content[..2000]), last: false }).await;
    sleep(Duration::from_millis(50)).await;
    drop(a);

    let mut resume = connect(&hub).await;
    resume.hello(&a_id, &a_secret, Position::ZERO, FilePolicy::Full).await;
    resume.welcome().await;
    resume.file_list().await;
    resume.send(ClientMsg::FileHave { files: vec![reference.clone()] }).await;
    let offset = resume
        .recv_until(|m| match m {
            HubMsg::FileWant { offset, .. } => Some(*offset),
            _ => None,
        })
        .await;
    assert_eq!(offset, 2000, "the hub keeps the partial file");
    resume.send(ClientMsg::FileChunk { hash: hash.clone(), offset: 2000, data: STANDARD.encode(&content[2000..]), last: true }).await;
    sleep(Duration::from_millis(100)).await;

    // A replica sees the file and downloads it; an offset resumes.
    let (mut b, _b_id, _) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    // Phone policy lists previews only, but the hub still serves an original on demand.
    b.send(ClientMsg::FileWant { hash: hash.clone(), offset: 0 }).await;
    let mut downloaded = Vec::new();
    loop {
        let (offset, raw, last) = b
            .recv_until(|m| match m {
                HubMsg::FileChunk { offset, data, last, .. } => Some((*offset, data.clone(), *last)),
                _ => None,
            })
            .await;
        // flow control: these bytes are written, the hub may send that much more
        b.send(ClientMsg::Credit { bytes: raw.len() as u64 }).await;
        let data = STANDARD.decode(&raw).expect("chunk base64");
        assert_eq!(offset, downloaded.len() as u64);
        downloaded.extend_from_slice(&data);
        if last {
            break;
        }
    }
    assert_eq!(downloaded, content);

    b.send(ClientMsg::FileWant { hash: hash.clone(), offset: 4000 }).await;
    let (offset, tail, last) = b
        .recv_until(|m| match m {
            HubMsg::FileChunk { offset, data, last, .. } => Some((*offset, STANDARD.decode(data).expect("chunk base64"), *last)),
            _ => None,
        })
        .await;
    assert_eq!(offset, 4000);
    assert!(last);
    assert_eq!(tail, &content[4000..]);

    // Full-policy replicas get the file in their list.
    let token = pair_token(&hub);
    let mut c = connect(&hub).await;
    let _ = c.pair_qr(&token, "desktop2", DeviceKind::Desktop).await;
    c.welcome().await;
    let files = c.file_list().await;
    assert!(files.iter().any(|f| f.hash == hash && f.path == "Originals/a.nef"), "{files:?}");
    hub.stop().await;
}

/// A phone (previews policy) uploading an original must hear that the hub stored it: that one-file
/// list is what clears its upload badge, instead of waiting for the next reconnect.
#[tokio::test]
async fn the_uploader_hears_about_its_own_original_under_the_previews_policy() {
    let dir = TempDir::new();
    let hub = Hub::start(fast(), dir.path()).await.expect("hub");
    let (mut phone, _, _) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    phone.send(ClientMsg::LeaseRequest { travel: false }).await;
    let _ = phone.grant().await;

    let content: Vec<u8> = (0..3000u32).map(|n| (n % 253) as u8).collect();
    let hash = sha256_hex(&content);
    let reference = FileRef { path: "@LIB/Originals/2026/a.jpg".into(), hash: hash.clone(), size: content.len() as u64 };
    phone.send(ClientMsg::FileHave { files: vec![reference.clone()] }).await;
    phone.recv_until(|m| matches!(m, HubMsg::FileWant { .. }).then_some(())).await;
    phone.send(ClientMsg::FileChunk { hash: hash.clone(), offset: 0, data: STANDARD.encode(&content), last: true }).await;
    let listed = phone
        .recv_until(|m| match m {
            HubMsg::FileList { files } if files.iter().any(|f| f.hash == hash && f.path == reference.path) => Some(files.len()),
            _ => None,
        })
        .await;
    // its own upload only: the previews policy keeps the rest out of its list
    assert_eq!(listed, 1);
    hub.stop().await;
}

// ---- flow control ---------------------------------------------------------------------------
/// Downloads are held to the replica's credit, like uploads: a replica that stops writing cannot
/// make the hub queue a whole 200 MB file in one connection, with a lease broadcast stuck behind
/// it. Two chunks (2.8 MB base64) fit the 4 MiB window, so the hub sends exactly those.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_stops_at_the_window_and_resumes_on_credit() {
    let dir = TempDir::new();
    let hub = Hub::start(fast(), dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;

    let content: Vec<u8> = (0..(3 * lightcraft_sync_proto::CHUNK + 1234)).map(|n| (n % 241) as u8).collect();
    let hash = sha256_hex(&content);
    a.send(ClientMsg::FileHave { files: vec![FileRef { path: "@LIB/Originals/big.nef".into(), hash: hash.clone(), size: content.len() as u64 }] })
        .await;
    a.recv_until(|m| matches!(m, HubMsg::FileWant { .. }).then_some(())).await;
    for (i, part) in content.chunks(lightcraft_sync_proto::CHUNK).enumerate() {
        let offset = (i * lightcraft_sync_proto::CHUNK) as u64;
        let last = offset as usize + part.len() == content.len();
        a.send(ClientMsg::FileChunk { hash: hash.clone(), offset, data: STANDARD.encode(part), last }).await;
    }
    assert!(wait_admin(&hub, "files", 1).await, "the upload never landed");

    // a paired device, then its session connection (the real client reconnects with a Hello)
    let token = pair_token(&hub);
    let mut paired = connect(&hub).await;
    let (id, secret) = paired.pair_qr(&token, "replica", DeviceKind::Desktop).await;
    drop(paired);
    let mut b = connect(&hub).await;
    b.hello(&id, &secret, Position::ZERO, FilePolicy::Full).await;
    b.welcome().await;
    b.file_list().await;
    b.send(ClientMsg::FileWant { hash: hash.clone(), offset: 0 }).await;
    // a chunk is 1.4 MB base64 and the window is 4 MiB: two fit, then the hub waits for the client
    // to say it wrote them
    let (mut sent, mut chunks) = (0usize, 0u64);
    loop {
        let len = match b.next().await {
            HubMsg::FileChunk { data, .. } => data.len(),
            other => panic!("expected chunks up to the window, got {other:?}"),
        };
        chunks += 1;
        sent += len;
        if sent as u64 + len as u64 > lightcraft_sync_proto::FLOW_WINDOW {
            // the next chunk would not fit: this is where the hub starts waiting for credit
            break;
        }
    }
    assert!(b.quiet(Duration::from_millis(300)).await, "the hub sent past the window: {sent} bytes");
    // control messages still cut through a download that is waiting for credit
    let sent_at = std::time::Instant::now();
    b.send(ClientMsg::Ping { t: 9 }).await;
    b.recv_until(|m| matches!(m, HubMsg::Pong { .. }).then_some(())).await;
    assert!(sent_at.elapsed() < Duration::from_millis(200), "a ping waited {:?} behind the download", sent_at.elapsed());
    // credit resumes it (credit is counted as base64 length, an offset as file bytes)
    b.send(ClientMsg::Credit { bytes: sent as u64 }).await;
    match b.next().await {
        HubMsg::FileChunk { offset, .. } => assert_eq!(offset, chunks * lightcraft_sync_proto::CHUNK as u64),
        other => panic!("expected the next chunk after credit, got {other:?}"),
    }
    assert_eq!(admin(&hub, "status")["lease"]["epoch"], json!(epoch));
    drop(b);
    hub.stop().await;
}

/// A version-1 client (an old phone build) is still served, exactly as before: no `flow` in its
/// Welcome, no credit messages, chunks accepted at will. Both sides of a version bump must be
/// clear, and a hub must not break the device it has paired with.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_1_client_is_served_without_flow_control() {
    let dir = TempDir::new();
    let hub = Hub::start(fast(), dir.path()).await.expect("hub");
    let (paired_old, id, secret) = pair_device(&hub, "old-phone", DeviceKind::Phone).await;
    drop(paired_old);
    // a new connection, as the old client's session does after pairing
    let mut old = connect(&hub).await;
    old.hello_version(&id, &secret, Position::ZERO, FilePolicy::Full, 1).await;
    let (_, lease) = old.welcome().await;
    assert!(lease.is_none());
    old.file_list().await;

    // a chunk is accepted and never answered with credit
    let content = b"a version-1 client sends what it likes";
    let hash = sha256_hex(content);
    old.send(ClientMsg::FileHave { files: vec![FileRef { path: "@LIB/Originals/old.nef".into(), hash: hash.clone(), size: content.len() as u64 }] })
        .await;
    old.recv_until(|m| matches!(m, HubMsg::FileWant { .. }).then_some(())).await;
    old.send(ClientMsg::FileChunk { hash: hash.clone(), offset: 0, data: STANDARD.encode(content), last: true }).await;
    // nothing it does not understand may reach a version-1 client: no credit, no new message at all
    let deadline = std::time::Instant::now() + Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), old.ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let msg: HubMsg = serde_json::from_str(&text).expect("hub JSON");
                assert!(!matches!(msg, HubMsg::Credit { .. }), "a version-1 client was sent a credit message");
            }
            Ok(Some(Ok(_))) => {}
            _ => {}
        }
    }
    assert!(wait_admin(&hub, "files", 1).await, "the version-1 upload never landed");
    hub.stop().await;
}

// ---- lease under load, and catch-up past the snapshot base -----------------------------------
/// The 50 GB copy test lost the lease twice while ten 20 MB files were finishing: the hub fsynced
/// and hashed each one under its single state lock, and the holder's renewals waited there. The
/// same lock used to be held for a whole file read out to a replica. A 64 MB file makes both waits
/// long enough to see from the outside while staying affordable on a shared CI runner.
#[tokio::test(flavor = "multi_thread")]
async fn a_big_file_does_not_delay_lease_renewals() {
    let dir = TempDir::on_disk();
    let mut config = fast();
    config.ttl = Duration::from_secs(2);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;

    // upload: the renewal sent right after the last chunk used to wait for the whole fsync + SHA-256
    let size = 64usize << 20;
    let chunk = lightcraft_sync_proto::CHUNK;
    let content: Vec<u8> = (0..size).map(|n| ((n * 7) % 251) as u8).collect();
    let hash = sha256_hex(&content);
    a.send(ClientMsg::FileHave { files: vec![FileRef { path: "@LIB/Imports/big.psd".into(), hash: hash.clone(), size: size as u64 }] }).await;
    a.recv_until(|m| matches!(m, HubMsg::FileWant { .. }).then_some(())).await;
    let mut rtts = Vec::new();
    for offset in (0..size).step_by(chunk) {
        let end = (offset + chunk).min(size);
        let last = end == size;
        a.send(ClientMsg::FileChunk { hash: hash.clone(), offset: offset as u64, data: STANDARD.encode(&content[offset..end]), last }).await;
        if last {
            let sent = std::time::Instant::now();
            a.send(ClientMsg::LeaseRenew { epoch }).await;
            a.recv_until(|m| matches!(m, HubMsg::LeaseGranted { .. }).then_some(())).await;
            rtts.push(sent.elapsed());
        }
    }
    drop(content);
    assert!(wait_admin(&hub, "files", 1).await, "the upload never landed");

    // download: each replica asking for it used to freeze the hub for the whole file
    for _ in 0..3 {
        let token = pair_token(&hub);
        let mut b = connect(&hub).await;
        let _ = b.pair_qr(&token, "replica", DeviceKind::Desktop).await;
        b.welcome().await;
        b.file_list().await;
        b.send(ClientMsg::FileWant { hash: hash.clone(), offset: 0 }).await;
        let sent = std::time::Instant::now();
        a.send(ClientMsg::LeaseRenew { epoch }).await;
        a.recv_until(|m| matches!(m, HubMsg::LeaseGranted { .. }).then_some(())).await;
        rtts.push(sent.elapsed());
        drop(b); // the transfer stops; only the renewal latency is under test
    }
    let worst = rtts.iter().max().copied().unwrap_or_default();
    assert!(worst < Duration::from_millis(100), "a renewal waited {worst:?} behind big file work: {rtts:?}");
    assert_eq!(admin(&hub, "status")["lease"]["epoch"], json!(epoch), "the lease was lost during the transfer");
    hub.stop().await;
}

/// Round 3: `Recv-Q` reached 33 MB and 31 of 310 admin probes timed out at 5 s, because every
/// chunk write ran under the one state lock. With a disk that takes 150 ms per chunk, the lock, the
/// admin socket and a second device must all stay fast, or the lease of a busy holder is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saturated_upload_never_holds_the_state_lock() {
    // on the repository's disk, not /tmp: the index save that used to run under the lock fsyncs
    let dir = TempDir::on_disk();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    config.disk_pause = Duration::from_millis(150);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let (mut b, _b_id, _) = pair_device(&hub, "replica", DeviceKind::Desktop).await;

    let chunk = lightcraft_sync_proto::CHUNK;
    let size = 12 * chunk;
    let content: Vec<u8> = (0..size).map(|n| ((n * 11) % 251) as u8).collect();
    let hash = sha256_hex(&content);
    a.send(ClientMsg::FileHave { files: vec![FileRef { path: "@LIB/Originals/busy.nef".into(), hash: hash.clone(), size: size as u64 }] }).await;
    a.recv_until(|m| matches!(m, HubMsg::FileWant { .. }).then_some(())).await;

    let (mut admin_worst, mut ping_worst, mut renew_worst) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    for (i, offset) in (0..size).step_by(chunk).enumerate() {
        let end = offset + chunk;
        let last = end == size;
        a.send(ClientMsg::FileChunk { hash: hash.clone(), offset: offset as u64, data: STANDARD.encode(&content[offset..end]), last }).await;
        if i < 3 {
            // the first chunks only fill the writer's queue
            continue;
        }
        let sent = std::time::Instant::now();
        let status = hub.admin(json!({ "cmd": "status" }));
        admin_worst = admin_worst.max(sent.elapsed());
        assert_eq!(status["lease"]["epoch"], json!(epoch), "the lease was lost under chunk traffic");

        let sent = std::time::Instant::now();
        b.send(ClientMsg::Ping { t: 1 }).await;
        b.recv_until(|m| matches!(m, HubMsg::Pong { .. }).then_some(())).await;
        ping_worst = ping_worst.max(sent.elapsed());

        let sent = std::time::Instant::now();
        a.send(ClientMsg::LeaseRenew { epoch }).await;
        a.recv_until(|m| matches!(m, HubMsg::LeaseGranted { .. }).then_some(())).await;
        renew_worst = renew_worst.max(sent.elapsed());
    }
    assert!(admin_worst < Duration::from_millis(100), "the admin socket waited {admin_worst:?} behind chunk writes");
    assert!(ping_worst < Duration::from_millis(100), "another device's ping waited {ping_worst:?}");
    // the holder's own renewal waits for at most the last queued chunk
    assert!(renew_worst < Duration::from_secs(1), "the holder's renewal waited {renew_worst:?}");
    assert!(wait_admin(&hub, "files", 1).await, "the upload never landed");
    hub.stop().await;
}

// ---- removals -------------------------------------------------------------------------------

/// The hub's file index as it is on disk, once `want` holds (the save runs on a blocking thread).
async fn index_paths(dir: &TempDir, mut want: impl FnMut(&[String]) -> bool) -> Vec<String> {
    for _ in 0..200 {
        let paths: Vec<String> = std::fs::read(dir.path().join("index.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<FileRef>>(&bytes).ok())
            .map(|files| files.into_iter().map(|f| f.path).collect())
            .unwrap_or_default();
        if want(&paths) {
            return paths;
        }
        sleep(Duration::from_millis(25)).await;
    }
    panic!("the file index never reached the expected state");
}

/// Upload one file as the holder of `epoch` and return its reference.
async fn upload(a: &mut Client, path: &str, content: &[u8]) -> FileRef {
    let hash = sha256_hex(content);
    let file = FileRef { path: path.into(), hash: hash.clone(), size: content.len() as u64 };
    a.send(ClientMsg::FileHave { files: vec![file.clone()] }).await;
    a.recv_until(|m| matches!(m, HubMsg::FileWant { .. }).then_some(())).await;
    for (i, part) in content.chunks(lightcraft_sync_proto::CHUNK).enumerate() {
        let offset = (i * lightcraft_sync_proto::CHUNK) as u64;
        let last = offset as usize + part.len() == content.len();
        a.send(ClientMsg::FileChunk { hash: hash.clone(), offset, data: STANDARD.encode(part), last }).await;
    }
    file
}

/// The bug this fixes: 177 originals were moved from `Imports/` to `Originals/2026/` on the real
/// library, the hub kept the old paths, and the library device re-downloaded all of them back into
/// `Imports/` as 3.5 GB of duplicates. A move is now a removal at the old path plus an
/// announcement at the new one, and the replica is told which path left.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_drops_the_old_path_and_tells_every_replica() {
    let dir = TempDir::new();
    let hub = Hub::start(fast(), dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    // a real client pairs on one connection and then sends Hello on a fresh one: that is what
    // tells the hub its protocol, and removals and flow control need protocol 3
    let token = pair_token(&hub);
    let mut paired = connect(&hub).await;
    let (b_id, b_secret) = paired.pair_qr(&token, "replica", DeviceKind::Desktop).await;
    drop(paired);
    let mut b = connect(&hub).await;
    b.hello(&b_id, &b_secret, Position::ZERO, FilePolicy::Full).await;
    b.welcome().await;
    b.file_list().await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;

    let content: Vec<u8> = (0..12_345u32).map(|n| (n % 251) as u8).collect();
    let old = upload(&mut a, "@LIB/Imports/2026/IMG_1.NEF", &content).await;
    assert_eq!(index_paths(&dir, |p| p.contains(&old.path)).await, [old.path.as_str()]);
    assert_eq!(b.file_list().await, vec![old.clone()], "the replica is told about the new file");

    // the move: the old path is gone from the holder's tree, the same content is at the new one
    a.send(ClientMsg::FileGone { epoch, files: vec![old.clone()] }).await;
    let gone = b
        .recv_until(|m| match m {
            HubMsg::FilesGone { files } => Some(files.clone()),
            _ => None,
        })
        .await;
    assert_eq!(gone, vec![old.clone()], "the replica is told the old path is gone");
    let new = FileRef { path: "@LIB/Originals/2026/2026-11-19/IMG_1.NEF".into(), ..old.clone() };
    a.send(ClientMsg::FileHave { files: vec![new.clone()] }).await;
    assert_eq!(b.file_list().await, vec![new.clone()], "the new path, not the old one");
    assert_eq!(index_paths(&dir, |p| p.len() == 1 && p[0] == new.path).await, [new.path.as_str()], "one path for the content, not two");
    let gone: Vec<FileRef> = serde_json::from_slice(&std::fs::read(dir.path().join("gone.json")).expect("gone.json")).expect("gone JSON");
    assert_eq!(gone, vec![old.clone()], "the removal is kept for a device that was offline");
    hub.stop().await;
}

/// Only the holder removes: a replica is read-only by construction, and a stale holder must not
/// prune what the current one added.
#[tokio::test(flavor = "multi_thread")]
async fn a_replica_cannot_remove_paths() {
    let dir = TempDir::new();
    let hub = Hub::start(fast(), dir.path()).await.expect("hub");
    let (mut a, _, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    let (mut b, _, _) = pair_device(&hub, "replica", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let content = vec![7u8; 4_096];
    let file = upload(&mut a, "@LIB/Originals/2026/IMG_2.NEF", &content).await;
    b.file_list().await;

    b.send(ClientMsg::FileGone { epoch, files: vec![file.clone()] }).await;
    b.error(ErrorCode::NotHolder).await;
    assert_eq!(index_paths(&dir, |p| p.contains(&file.path)).await, [file.path.as_str()], "the path stays");
    hub.stop().await;
}

/// A protocol-2 client is served as before but never sent a removal it cannot decode. The phone's
/// vendored crates are protocol 1; both keep working, and the log names what they miss.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_2_client_is_served_without_removals() {
    let dir = TempDir::new();
    let hub = Hub::start(fast(), dir.path()).await.expect("hub");
    let (mut a, _, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    let token = pair_token(&hub);
    let mut paired = connect(&hub).await;
    let (id, secret) = paired.pair_qr(&token, "old-replica", DeviceKind::Desktop).await;
    drop(paired);
    let mut b = connect(&hub).await;
    b.hello_version(&id, &secret, Position::ZERO, FilePolicy::Full, 2).await;
    b.welcome().await;
    b.file_list().await;

    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let file = upload(&mut a, "@LIB/Originals/2026/IMG_3.NEF", &[3u8; 1_000]).await;
    b.file_list().await;
    a.send(ClientMsg::FileGone { epoch, files: vec![file.clone()] }).await;
    assert!(b.quiet(Duration::from_millis(400)).await, "a protocol-2 client must not be sent FilesGone");
    assert!(index_paths(&dir, |p| !p.contains(&file.path)).await.is_empty(), "the removal itself still happened");
    hub.stop().await;
}

/// Poll the admin status until `key` reaches `want`.
async fn wait_admin(hub: &Hub, key: &str, want: u64) -> bool {
    for _ in 0..200 {
        if admin(hub, "status")[key].as_u64() == Some(want) {
            return true;
        }
        sleep(Duration::from_millis(25)).await;
    }
    false
}

/// A replica that joins while the hub is ahead of its snapshot base must get both halves: the
/// snapshot at its base, then the records from base+1 to the head (it does not reconnect by itself).
#[tokio::test]
async fn a_replica_joining_above_the_snapshot_base_still_gets_the_records() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    let (replica_id, replica_secret) = partition_new_device(&hub).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;

    // the library was compacted at seq 2, then three edits landed
    let (one, two) = (record(1), record(2));
    let base = advance(Position::ZERO, &[one.clone(), two.clone()]);
    a.send(ClientMsg::SnapshotPut { epoch, at: base, snap: "{\"version\":14}".into() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let edits = vec![record(3), record(4), record(5)];
    let head = advance(base, &edits);
    a.send(ClientMsg::Records { epoch, prev: base, items: edits.clone() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { at } if *at == head).then_some(())).await;

    // a fresh replica joins at nothing: the snapshot at 2, then the records 3..5
    let mut replica = connect(&hub).await;
    replica.hello(&replica_id, &replica_secret, Position::ZERO, FilePolicy::Full).await;
    let (welcome_head, _) = replica.welcome().await;
    assert_eq!(welcome_head, head);
    replica.file_list().await;
    let at = replica
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, .. } => Some(*at),
            _ => None,
        })
        .await;
    assert_eq!(at, base);
    let (prev, items) = replica
        .recv_until(|m| match m {
            HubMsg::Records { prev, items } => Some((*prev, items.clone())),
            _ => None,
        })
        .await;
    assert_eq!(prev, base, "the records must start where the snapshot stopped");
    assert_eq!(items, edits);
    assert_eq!(advance(prev, &items), head);
    assert!(replica.quiet(Duration::from_millis(200)).await, "nothing more is missing");
    // the panel's device list shows where a connected replica stands, not the 0 of its first Hello
    let devices = admin(&hub, "devices")["devices"].clone();
    let shown = devices.as_array().and_then(|list| list.iter().find(|d| d["device"] == json!(replica_id))).expect("the replica is listed");
    assert_eq!(shown["at"]["seq"], json!(head.seq));
    hub.stop().await;
}

/// A device that lost the lease is not behind: it wants the records after its own position, not the
/// whole catalog. The copy test fetched a 14.79 MB snapshot five times mid-seed, three of them on a
/// read-only flip where nothing was missing at all.
#[tokio::test]
async fn catch_up_sends_records_and_only_a_snapshot_when_that_cannot_work() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let base = advance(Position::ZERO, &[record(1)]);
    a.send(ClientMsg::SnapshotPut { epoch, at: base, snap: "[{\"seq\":1}]".into() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let edits = vec![record(2), record(3)];
    a.send(ClientMsg::Records { epoch, prev: base, items: edits.clone() }).await;
    let head = advance(base, &edits);
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;

    // behind by the two records it lacks: they arrive as records, not as a snapshot
    let (behind_id, behind_secret) = partition_new_device(&hub).await;
    let mut b = connect(&hub).await;
    b.hello(&behind_id, &behind_secret, base, FilePolicy::Full).await;
    let _ = b.welcome().await;
    b.file_list().await;
    let (prev, items) = b
        .recv_until(|m| match m {
            HubMsg::Records { prev, items } => Some((*prev, items.clone())),
            _ => None,
        })
        .await;
    assert_eq!(prev, base);
    assert_eq!(items, edits);
    assert_eq!(advance(prev, &items), head);
    hub.stop().await;

    // a device that is already at the head asks to catch up (a lost lease): nothing comes back,
    // and in particular not the 14.79 MB snapshot the copy test pulled on every read-only flip
    let dir = TempDir::new();
    let hub = Hub::start(Config { ttl: Duration::from_secs(30), ..fast() }, dir.path()).await.expect("hub");
    let (mut a, _a, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let base = advance(Position::ZERO, &[record(1)]);
    a.send(ClientMsg::SnapshotPut { epoch, at: base, snap: "[{\"seq\":1}]".into() }).await;
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    let (at_head, head_secret) = partition_new_device(&hub).await;
    let mut b = connect(&hub).await;
    b.hello(&at_head, &head_secret, base, FilePolicy::Full).await;
    let _ = b.welcome().await;
    b.file_list().await;
    b.send(ClientMsg::CatchUp).await;
    assert!(b.quiet(Duration::from_millis(200)).await, "a catch-up at the head must stay silent");
    // a real snapshot request still gets one
    b.send(ClientMsg::SnapshotWant).await;
    let (at, snap) = b
        .recv_until(|m| match m {
            HubMsg::Snapshot { at, snap } => Some((*at, snap.clone())),
            _ => None,
        })
        .await;
    assert_eq!(at, base);
    assert_eq!(snap, "[{\"seq\":1}]");
    hub.stop().await;
}

/// A paired device that has never connected (its own connection is closed right after pairing).
async fn partition_new_device(hub: &Hub) -> (DeviceId, Vec<u8>) {
    let token = pair_token(hub);
    let mut client = connect(hub).await;
    let (device, secret) = client.pair_qr(&token, "replica", DeviceKind::Desktop).await;
    drop(client);
    (device, secret)
}

// ---- persistence and admin ------------------------------------------------------------------

#[tokio::test]
async fn hub_restart_keeps_the_identity_devices_lease_and_records() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config.clone(), dir.path()).await.expect("hub");
    let fingerprint = hub.fingerprint().to_string();
    let (mut a, device, secret) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;
    let records = vec![record(1), record(2)];
    a.send(ClientMsg::Records { epoch, prev: Position::ZERO, items: records.clone() }).await;
    let head = advance(Position::ZERO, &records);
    let _ = a.recv_until(|m| matches!(m, HubMsg::Ack { .. }).then_some(())).await;
    drop(a);
    sleep(Duration::from_millis(100)).await;

    hub.stop().await;
    let hub = Hub::start(config, dir.path()).await.expect("hub restarts");
    assert_eq!(hub.fingerprint(), fingerprint, "same certificate");

    let status = admin(&hub, "status");
    assert_eq!(status["head"]["seq"], json!(head.seq));
    assert_eq!(status["epoch"], json!(epoch));
    assert_eq!(status["lease"]["holder"], json!(device.0), "the lease survives a quick restart");

    let mut again = connect(&hub).await;
    again.hello(&device, &secret, Position::ZERO, FilePolicy::Full).await;
    let (welcome_head, _) = again.welcome().await;
    assert_eq!(welcome_head, head);
    again.file_list().await;
    let (prev, items) = again
        .recv_until(|m| match m {
            HubMsg::Records { prev, items } => Some((*prev, items.clone())),
            _ => None,
        })
        .await;
    assert_eq!(prev, Position::ZERO);
    assert_eq!(items, records);

    // The next grant continues the epoch sequence.
    again.send(ClientMsg::LeaseRenew { epoch }).await;
    let _ = again.grant().await;
    hub.stop().await;
}

#[tokio::test]
async fn admin_socket_answers_and_revoke_drops_the_device() {
    let dir = TempDir::new();
    let hub = start(&dir).await;
    let (mut a, device, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let socket = dir.path().join("admin.sock");

    // The admin listener is bound just after start: retry briefly.
    let mut stream = None;
    for _ in 0..50 {
        match UnixStream::connect(&socket).await {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(_) => sleep(Duration::from_millis(20)).await,
        }
    }
    let stream = stream.expect("admin socket");
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    write.write_all(b"{\"cmd\":\"status\"}\n").await.expect("write");
    let mut line = String::new();
    read.read_line(&mut line).await.expect("read");
    let status: Value = serde_json::from_str(&line).expect("json");
    assert_eq!(status["ok"], Value::Bool(true));
    assert_eq!(status["head"]["seq"], json!(0));

    let answer = hub.admin(json!({ "cmd": "revoke", "device": device.0 }));
    assert_eq!(answer["ok"], Value::Bool(true));
    // The revoked device's connection gets a final error, then the hub drops it.
    a.error(ErrorCode::BadProof).await;
    let mut gone = connect(&hub).await;
    let nonce = gone.challenge().await;
    gone.send(ClientMsg::Hello {
        protocol: PROTOCOL,
        device: device.clone(),
        proof: device_proof(&[0u8; 32], &nonce),
        have: Position::ZERO,
        app: "it".into(),
        files: FilePolicy::Full,
        name: None,
        kind: None,
        caps: Vec::new(),
    })
    .await;
    gone.error(ErrorCode::BadProof).await;
    let devices = admin(&hub, "devices");
    assert!(devices["devices"].as_array().expect("array").is_empty());
    hub.stop().await;
}

// ---- admin web UI ----------------------------------------------------------------------------

/// The web UI's rename, revoke and lease release are the same hub operations as the CLI's, at the
/// protocol level: a revoked device is told so and its secret is gone, and a force-released holder
/// is told it lost the lease.
#[tokio::test]
async fn admin_web_rename_revoke_and_force_release_reach_the_protocol() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    config.admin = Some(lightcraft_sync::AdminConfig {
        listen: "127.0.0.1:0".parse().expect("admin address"),
        initial_password: Some("test-password".into()),
        ..lightcraft_sync::AdminConfig::default()
    });
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "laptop", DeviceKind::Desktop).await;
    let (b, b_id, b_secret) = pair_device(&hub, "phone", DeviceKind::Phone).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let (epoch, _, _) = a.grant().await;

    let addr = hub.admin_web_addr().expect("admin UI");
    let session = support::login(&hub, "test-password").await;
    let cookie = format!("lcsync_admin={session}");

    let devices = support::request(addr, "GET", "/devices", Some(&cookie), None).await;
    assert_eq!(devices.status, 200);
    assert!(devices.body.contains("phone"), "the paired device is listed");
    let token = support::csrf(&devices.body);
    let renamed = support::request(
        addr,
        "POST",
        "/devices/rename",
        Some(&cookie),
        Some(&[("csrf", token.as_str()), ("device", b_id.0.as_str()), ("name", "Phone in the kitchen")]),
    )
    .await;
    assert_eq!(renamed.status, 200);
    assert!(renamed.body.contains("Device renamed"), "{}", renamed.body);
    let status = admin(&hub, "status");
    let named = status["devices"].as_array().expect("devices").iter().any(|d| d["name"] == json!("Phone in the kitchen"));
    assert!(named, "the new name is persisted");

    let token = support::csrf(&renamed.body);
    let revoked =
        support::request(addr, "POST", "/devices/revoke", Some(&cookie), Some(&[("csrf", token.as_str()), ("device", b_id.0.as_str())])).await;
    assert_eq!(revoked.status, 200);
    assert!(revoked.body.contains("Device revoked"), "{}", revoked.body);
    // the revoked device's live connection gets a final error, then the hub drops it
    let mut b = b;
    b.error(ErrorCode::BadProof).await;
    drop(b);
    // and its old secret can never authenticate again: the record is gone
    let mut again = connect(&hub).await;
    again.hello(&b_id, &b_secret, Position::ZERO, FilePolicy::Previews).await;
    again.error(ErrorCode::BadProof).await;

    // the lease is still A's; the web UI force-releases it
    let lease = support::request(addr, "GET", "/lease", Some(&cookie), None).await;
    assert!(lease.body.contains("laptop"));
    let token = support::csrf(&lease.body);
    let released = support::request(addr, "POST", "/lease/release", Some(&cookie), Some(&[("csrf", token.as_str())])).await;
    assert!(released.body.contains("released"), "{}", released.body);
    let (lost_epoch, reason) = a.lost().await;
    assert_eq!(lost_epoch, epoch);
    assert!(reason.contains("administrator"), "{reason}");
    assert_eq!(admin(&hub, "status")["lease"], Value::Null);
    hub.stop().await;
}

/// Online clean-up against a live store: the uploaded original survives (it is referenced) and can
/// still be served, a backdated orphan is collected, and a fresh orphan is kept for the grace
/// period that covers an upload finishing just before its path reaches the index.
#[tokio::test]
async fn online_gc_keeps_referenced_files_and_serves_them_afterwards() {
    let dir = TempDir::new();
    let mut config = fast();
    config.ttl = Duration::from_secs(30);
    let hub = Hub::start(config, dir.path()).await.expect("hub");
    let (mut a, _a_id, _) = pair_device(&hub, "holder", DeviceKind::Desktop).await;
    a.send(ClientMsg::LeaseRequest { travel: false }).await;
    let _ = a.grant().await;
    let file = upload(&mut a, "@LIB/Originals/2026/keep.nef", b"referenced content").await;
    assert!(wait_admin(&hub, "files", 1).await, "the index lists the upload");

    let blob = |hash: &str| dir.path().join("files").join(&hash[..2]).join(&hash[2..4]).join(hash);
    let stale = "ab".repeat(32);
    std::fs::create_dir_all(blob(&stale).parent().expect("dir")).expect("stale dir");
    std::fs::write(blob(&stale), vec![0u8; 4096]).expect("stale blob");
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
    std::fs::OpenOptions::new().write(true).open(blob(&stale)).expect("stale").set_modified(long_ago).expect("backdate");
    let fresh = "cd".repeat(32);
    std::fs::create_dir_all(blob(&fresh).parent().expect("dir")).expect("fresh dir");
    std::fs::write(blob(&fresh), vec![1u8; 2048]).expect("fresh blob");

    let report = hub.gc_online(Duration::from_secs(3600)).await.expect("online clean-up");
    assert_eq!(report.files, 1, "the stale orphan is collected");
    assert_eq!(report.bytes, 4096);
    assert_eq!(report.kept_recent, 1, "the fresh orphan is kept");
    assert!(!blob(&stale).exists());
    assert!(blob(&fresh).exists());
    assert!(blob(&file.hash).exists(), "referenced content must never be collected");
    assert_eq!(admin(&hub, "status")["files"], json!(1));

    // the referenced file is still served
    let (mut replica, _id, _) = pair_device(&hub, "replica", DeviceKind::Desktop).await;
    replica.send(ClientMsg::FileWant { hash: file.hash.clone(), offset: 0 }).await;
    let (offset, data, last) = replica
        .recv_until(|m| match m {
            HubMsg::FileChunk { offset, data, last, .. } => Some((*offset, data.clone(), *last)),
            _ => None,
        })
        .await;
    assert_eq!((offset, last), (0, true));
    assert_eq!(STANDARD.decode(data).expect("chunk base64"), b"referenced content");
    hub.stop().await;
}

// ---- a plain hub behind a TLS-terminating proxy ---------------------------------------------

/// A test certificate authority and a leaf it issued for `localhost`: what a reverse proxy or a
/// tunnel presents in front of the hub. In production the certificate comes from the tunnel or a
/// public CA; the client checks it the same way, against the WebPKI roots.
fn test_ca() -> (String, Vec<u8>, Vec<u8>) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};
    let mut ca_params = CertificateParams::new(Vec::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    ca_params.distinguished_name.push(DnType::CommonName, "lcsync test CA");
    let ca_key = KeyPair::generate().expect("CA key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("CA cert");
    let issuer = Issuer::new(ca_params, ca_key);
    let leaf_key = KeyPair::generate().expect("leaf key");
    let leaf = CertificateParams::new(vec!["localhost".to_string()]).expect("leaf params").signed_by(&leaf_key, &issuer).expect("leaf");
    (ca_cert.pem(), leaf.der().to_vec(), leaf_key.serialize_der())
}

/// Accept TLS with the proxy's certificate and pipe the plaintext to the hub: what a proxy or tunnel
/// does to a `--tls none` hub.
async fn start_tls_proxy(upstream: std::net::SocketAddr, cert_der: Vec<u8>, key_der: Vec<u8>) -> std::net::SocketAddr {
    let cert = CertificateDer::from(cert_der);
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(key_der));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("proxy server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("proxy bind");
    let addr = listener.local_addr().expect("proxy addr");
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { return };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                let Ok(mut plain) = TcpStream::connect(upstream).await else { return };
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut plain).await;
            });
        }
    });
    addr
}

/// A client that trusts the test CA and nothing else, as a WebPKI client trusts the public roots.
async fn connect_webpki(proxy: std::net::SocketAddr, ca_pem: &str, path: &str) -> Socket {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut ca_pem.as_bytes()) {
        roots.add(cert.expect("CA certificate")).expect("trust anchor");
    }
    let config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let tcp = TcpStream::connect(proxy).await.expect("tcp to the proxy");
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").expect("server name"), tcp)
        .await
        .expect("tls to the proxy");
    let url = format!("wss://localhost:{}{path}", proxy.port());
    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(lightcraft_sync_proto::MAX_MESSAGE))
        .max_frame_size(Some(lightcraft_sync_proto::MAX_MESSAGE));
    let (ws, _) = tokio_tungstenite::client_async_with_config(url, tls, Some(limits)).await.expect("websocket through the proxy");
    ws
}

/// A plain `ws://` client: the transport the proxy speaks to the hub.
async fn connect_plain(addr: std::net::SocketAddr, path: &str) -> Result<WebSocketStream<TcpStream>, tokio_tungstenite::tungstenite::Error> {
    let tcp = TcpStream::connect(addr).await?;
    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(lightcraft_sync_proto::MAX_MESSAGE))
        .max_frame_size(Some(lightcraft_sync_proto::MAX_MESSAGE));
    let (ws, _) = tokio_tungstenite::client_async_with_config(format!("ws://{addr}{path}"), tcp, Some(limits)).await?;
    Ok(ws)
}

async fn send_plain(ws: &mut WebSocketStream<TcpStream>, msg: ClientMsg) {
    ws.send(Message::Text(serde_json::to_string(&msg).expect("serialize").into())).await.expect("send");
}

async fn next_plain(ws: &mut WebSocketStream<TcpStream>) -> HubMsg {
    loop {
        let message = timeout(Duration::from_secs(5), ws.next()).await.expect("hub message").expect("stream open").expect("ws frame");
        match message {
            Message::Text(text) => return serde_json::from_str(&text).expect("hub JSON"),
            Message::Close(_) => panic!("hub closed the connection"),
            _ => continue,
        }
    }
}

/// A hub with no TLS, reached through a proxy that terminates it: QR and PIN pairing work, the
/// library is served, and every message still needs the paired device key.
#[tokio::test]
async fn a_plain_hub_behind_a_tls_proxy_pairs_and_serves_the_library() {
    let dir = TempDir::new();
    let hub = start_behind_proxy(&dir).await;
    let (ca_pem, leaf, key) = test_ca();
    let proxy = start_tls_proxy(hub.addr(), leaf, key).await;

    // The pairing link points at the proxy's hostname and port, and pins nothing: the certificate
    // belongs to the proxy and is checked against the public roots.
    let answer = hub.admin(json!({ "cmd": "pair-qr", "host": "localhost", "port": proxy.port() }));
    assert_eq!(answer["ok"], Value::Bool(true), "{answer}");
    let url = answer["url"].as_str().expect("url");
    let link = PairLink::parse(url).expect("pairing link");
    assert_eq!(link.trust, TrustMode::WebPki);
    assert_eq!(link.fingerprint, None);
    assert_eq!((link.host.as_str(), link.port, link.path.as_str()), ("localhost", proxy.port(), WS_PATH));

    // QR pairing through the proxy: the one-time token is the secret, TLS is the proxy's.
    let mut client = Client::wrap(connect_webpki(proxy, &ca_pem, WS_PATH).await, raw_fingerprint(hub.fingerprint()));
    let (_device, _secret) = client.pair_qr(&link.token, "laptop", DeviceKind::Desktop).await;
    client.welcome().await;
    client.file_list().await;
    client.send(ClientMsg::LeaseRequest { travel: false }).await;
    assert_eq!(client.grant().await.0, 1, "the proxy'd hub grants the lease");

    // PIN pairing too, with the verification code agreeing on both screens: the client checks the
    // hub's MAC against the identity the hub sends (it cannot see the hub's certificate).
    let (first, outcome) = hub.start_pin().expect("pin");
    let pin = first["pin"].as_str().expect("pin").to_string();
    let mut phone = Client::wrap(connect_webpki(proxy, &ca_pem, WS_PATH).await, raw_fingerprint(hub.fingerprint()));
    let (device, _secret, verification) = phone.pair_pin(&pin, "phone", DeviceKind::Phone).await.expect("PIN through the proxy");
    phone.welcome().await;
    match outcome.await.expect("outcome") {
        PinOutcome::Paired { device: paired, verification: code, .. } => {
            assert_eq!(paired, device.0);
            assert_eq!(code, verification, "both screens show the same 8 hex digits");
        }
        PinOutcome::Failed(reason) => panic!("pairing failed: {reason}"),
    }
    hub.stop().await;
}

/// The whole point of the plain mode: the transport proves nothing, so the hub must refuse every
/// library command until a connection proves it holds a paired device's key.
#[tokio::test]
async fn a_plain_hub_serves_nothing_without_a_paired_device_key() {
    let dir = TempDir::new();
    let hub = start_behind_proxy(&dir).await;
    let mut ws = connect_plain(hub.addr(), WS_PATH).await.expect("plain websocket");
    match next_plain(&mut ws).await {
        HubMsg::Challenge { .. } => {}
        other => panic!("expected a challenge, got {other:?}"),
    }
    send_plain(&mut ws, ClientMsg::SnapshotWant).await;
    match next_plain(&mut ws).await {
        HubMsg::Error { code, .. } => assert_eq!(code, ErrorCode::BadProof),
        other => panic!("expected BadProof, got {other:?}"),
    }
    send_plain(&mut ws, ClientMsg::LeaseRequest { travel: false }).await;
    match next_plain(&mut ws).await {
        HubMsg::Error { code, .. } => assert_eq!(code, ErrorCode::BadProof),
        other => panic!("expected BadProof, got {other:?}"),
    }
    // A made-up device id is not in the store: the proof cannot be checked against anything.
    send_plain(
        &mut ws,
        ClientMsg::Hello {
            protocol: PROTOCOL,
            device: DeviceId("dnotpaired".into()),
            proof: device_proof(&[1u8; 32], b"nonce"),
            have: Position::ZERO,
            app: "it".into(),
            files: FilePolicy::Full,
            name: None,
            kind: None,
            caps: Vec::new(),
        },
    )
    .await;
    match next_plain(&mut ws).await {
        HubMsg::Error { code, .. } => assert_eq!(code, ErrorCode::BadProof),
        other => panic!("expected BadProof, got {other:?}"),
    }

    // Pair a device over the plain socket, then show that knowing its id is not enough: the secret
    // is what opens the library, and a wrong one is refused like an unknown device.
    let token = pair_token(&hub);
    let mut paired = connect_plain(hub.addr(), WS_PATH).await.expect("plain websocket");
    let _ = next_plain(&mut paired).await;
    send_plain(&mut paired, ClientMsg::Pair { pair: PairMethod::Qr { token }, name: "laptop".into(), kind: DeviceKind::Desktop }).await;
    let device = match next_plain(&mut paired).await {
        HubMsg::Paired { device, .. } => device,
        other => panic!("expected Paired, got {other:?}"),
    };
    let mut impostor = connect_plain(hub.addr(), WS_PATH).await.expect("plain websocket");
    let nonce = match next_plain(&mut impostor).await {
        HubMsg::Challenge { nonce, .. } => STANDARD.decode(nonce).expect("nonce base64"),
        other => panic!("expected a challenge, got {other:?}"),
    };
    send_plain(
        &mut impostor,
        ClientMsg::Hello {
            protocol: PROTOCOL,
            device: device.clone(),
            proof: device_proof(&[0u8; 32], &nonce),
            have: Position::ZERO,
            app: "it".into(),
            files: FilePolicy::Full,
            name: None,
            kind: None,
            caps: Vec::new(),
        },
    )
    .await;
    match next_plain(&mut impostor).await {
        HubMsg::Error { code, .. } => assert_eq!(code, ErrorCode::BadProof),
        other => panic!("expected BadProof, got {other:?}"),
    }
    hub.stop().await;
}

/// The proxy routes one path to the hub; a handshake for another one is refused, and the pairing
/// link carries the path so devices ask for the right one.
#[tokio::test]
async fn the_hub_serves_only_its_configured_websocket_path() {
    let dir = TempDir::new();
    let config = Config { tls: TlsMode::None, ws_path: "/hub/sync".into(), pair_trust: TrustMode::WebPki, ..fast() };
    let hub = Hub::start(config, dir.path()).await.expect("plain hub starts");

    let wrong = connect_plain(hub.addr(), WS_PATH).await;
    assert!(wrong.is_err(), "the default path is not served");

    let mut ws = connect_plain(hub.addr(), "/hub/sync").await.expect("the configured path upgrades");
    match next_plain(&mut ws).await {
        HubMsg::Challenge { .. } => {}
        other => panic!("expected a challenge, got {other:?}"),
    }

    let answer = hub.admin(json!({ "cmd": "pair-qr", "host": "hub.example.com", "port": 443 }));
    let link = PairLink::parse(answer["url"].as_str().expect("url")).expect("link");
    assert_eq!((link.port, link.path.as_str()), (443, "/hub/sync"));
    hub.stop().await;
}
