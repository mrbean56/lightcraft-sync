//! The background session: connect, handshake, fan-in of hub messages, lease keeper, files.
//!
//! One dedicated thread runs a single-threaded tokio runtime. All public methods are synchronous
//! and hand work to it through an unbounded command channel; everything the app must know goes
//! into an event queue it drains with [`crate::SyncClient::poll_events`].

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;

use lightcraft_sync_proto::{
    CHUNK, ClientMsg, DeviceId, DeviceInfo, ErrorCode, FLOW_WINDOW, FileRef, HubMsg, LEASE_TTL_MS, LOST_MARGIN_MS, LeaseInfo, PROTOCOL, PROTOCOL_MIN,
    Position, RETRY_MS, Record,
};

use crate::net::{self, Pin, Reader, Writer};
use crate::{ClientConfig, Error, Event, PairedCredentials};

/// Reconnect backoff ceiling.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// WebSocket keepalive: send a Ping this often, and drop the connection when nothing arrives for
/// `KEEPALIVE`.
const PING_EVERY: Duration = Duration::from_secs(20);
const KEEPALIVE: Duration = Duration::from_secs(60);
/// Handshake and pairing frames must arrive within this.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Files uploaded together: a batch of this many starts, and the next batch starts only once
/// every file of this one is sent (or failed). Bounds open files and buffers to the batch.
pub const UPLOAD_BATCH: usize = 10;
/// File chunks waiting for the socket, across the batch. Control messages (lease renewals,
/// records, pings) have their own queue and always go first.
const DATA_QUEUE: usize = 4;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Work handed to the background thread.
pub(crate) enum Command {
    Push { epoch: u64, prev: Position, items: Vec<Record> },
    RequestLease { travel: bool },
    Release { at: Position },
    Force,
    Handover { to: DeviceId, accept: bool },
    WantSnapshot,
    CatchUp,
    PutSnapshot { epoch: u64, at: Position, snap: String },
    WantFile { hash: String, dest: PathBuf },
    FileHave(Vec<FileRef>),
    FileGone { epoch: u64, files: Vec<FileRef> },
    ServeFile { hash: String, path: PathBuf },
    Shutdown,
}

pub(crate) struct Inner {
    pub(crate) creds: PairedCredentials,
    pub(crate) cfg: ClientConfig,
    tx: UnboundedSender<Command>,
    events: Mutex<Vec<Event>>,
    /// Files this device can serve to the hub, by content hash.
    served: Mutex<HashMap<String, PathBuf>>,
    /// Epoch of the last grant, for `release_lease`, which the app calls without one.
    epoch: AtomicU64,
    /// The app asked for a snapshot (`want_snapshot`): an older one is then taken on purpose
    /// (a divergence repair), unlike the hub's unsolicited catch-up answer.
    expect_snapshot: std::sync::atomic::AtomicBool,
    pub(crate) uploads: UploadCounters,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Inner {
    pub(crate) fn emit(&self, event: Event) {
        lock(&self.events).push(event);
    }

    fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }
}

/// Upload progress, for the app and the tests (all counts since the client started).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadStats {
    /// Files being sent now (at most [`UPLOAD_BATCH`]).
    pub in_flight: usize,
    /// Files the hub asked for that wait for a later batch.
    pub queued: usize,
    /// Files sent completely.
    pub done: usize,
    pub peak_in_flight: usize,
    /// Encoded file chunks read from disk and not yet written to the socket.
    pub buffered_bytes: usize,
    pub peak_buffered_bytes: usize,
}

#[derive(Default)]
pub(crate) struct UploadCounters {
    in_flight: AtomicUsize,
    queued: AtomicUsize,
    done: AtomicUsize,
    peak_in_flight: AtomicUsize,
    buffered: AtomicUsize,
    peak_buffered: AtomicUsize,
}

impl UploadCounters {
    fn buffer(&self, bytes: usize) {
        let now = self.buffered.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.peak_buffered.fetch_max(now, Ordering::Relaxed);
    }

    fn unbuffer(&self, bytes: usize) {
        let _ = self.buffered.try_update(Ordering::Relaxed, Ordering::Relaxed, |b| Some(b.saturating_sub(bytes)));
    }

    fn set(&self, in_flight: usize, queued: usize) {
        self.in_flight.store(in_flight, Ordering::Relaxed);
        self.queued.store(queued, Ordering::Relaxed);
        self.peak_in_flight.fetch_max(in_flight, Ordering::Relaxed);
    }

    fn stats(&self) -> UploadStats {
        UploadStats {
            in_flight: self.in_flight.load(Ordering::Relaxed),
            queued: self.queued.load(Ordering::Relaxed),
            done: self.done.load(Ordering::Relaxed),
            peak_in_flight: self.peak_in_flight.load(Ordering::Relaxed),
            buffered_bytes: self.buffered.load(Ordering::Relaxed),
            peak_buffered_bytes: self.peak_buffered.load(Ordering::Relaxed),
        }
    }
}

/// The app's handle. Created by [`SyncClient::start`]; not `Clone` (one handle per app).
pub struct SyncClient {
    inner: Arc<Inner>,
}

impl SyncClient {
    /// Connect and keep the session alive. Returns immediately; watch the events.
    pub fn start(creds: PairedCredentials, cfg: ClientConfig) -> SyncClient {
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            creds,
            cfg,
            tx,
            events: Mutex::new(Vec::new()),
            served: Mutex::new(HashMap::new()),
            epoch: AtomicU64::new(0),
            expect_snapshot: std::sync::atomic::AtomicBool::new(false),
            uploads: UploadCounters::default(),
            join: Mutex::new(None),
        });
        let runner_inner = Arc::clone(&inner);
        let handle = std::thread::Builder::new().name("lightcraft-sync-client".into()).spawn(move || {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(Runner::new(runner_inner, rx).run()),
                Err(e) => log::error!("sync client: cannot start runtime: {e}"),
            }
        });
        match handle {
            Ok(h) => *lock(&inner.join) = Some(h),
            Err(e) => log::error!("sync client: cannot start thread: {e}"),
        }
        SyncClient { inner }
    }

    /// Queue records the app appended locally. The lease epoch must be the one it holds.
    pub fn push_records(&self, epoch: u64, prev: Position, items: Vec<Record>) {
        self.inner.send(Command::Push { epoch, prev, items });
    }

    pub fn request_lease(&self, travel: bool) {
        self.inner.send(Command::RequestLease { travel });
    }

    /// Release after everything up to `at` was acknowledged (graceful handover).
    pub fn release_lease(&self, at: Position) {
        self.inner.send(Command::Release { at });
    }

    /// Take the lease without the holder's answer (it is unreachable or holds a travel lease).
    pub fn force_lease(&self) {
        self.inner.send(Command::Force);
    }

    pub fn answer_handover(&self, to: DeviceId, accept: bool) {
        self.inner.send(Command::Handover { to, accept });
    }

    pub fn want_snapshot(&self) {
        self.inner.expect_snapshot.store(true, Ordering::SeqCst);
        self.inner.send(Command::WantSnapshot);
    }

    /// Ask for the records after the position the hub knows (a snapshot only if they no longer
    /// chain): what a device needs after losing the lease, not the whole catalog again.
    pub fn want_catch_up(&self) {
        self.inner.send(Command::CatchUp);
    }

    /// Seed or re-base the hub with this device's portable snapshot (it must hold the lease).
    pub fn put_snapshot(&self, epoch: u64, at: Position, snap: String) {
        self.inner.send(Command::PutSnapshot { epoch, at, snap });
    }

    /// Download a file to `dest` (via a temp file next to it, hash-checked).
    pub fn want_file(&self, hash: &str, dest: impl Into<PathBuf>) {
        self.inner.send(Command::WantFile { hash: hash.to_string(), dest: dest.into() });
    }

    pub fn file_have(&self, files: Vec<FileRef>) {
        self.inner.send(Command::FileHave(files));
    }

    /// Tell the hub these paths left the library (the lease holder only, under its epoch).
    pub fn file_gone(&self, epoch: u64, files: Vec<FileRef>) {
        self.inner.send(Command::FileGone { epoch, files });
    }

    /// Offer a local file to the hub under its content hash.
    pub fn serve_file(&self, hash: &str, path: impl Into<PathBuf>) {
        self.inner.send(Command::ServeFile { hash: hash.to_string(), path: path.into() });
    }

    /// Upload progress (files the hub pulls from this device).
    pub fn upload_stats(&self) -> UploadStats {
        self.inner.uploads.stats()
    }

    /// Everything that happened since the last call. Drains the queue.
    pub fn poll_events(&self) -> Vec<Event> {
        std::mem::take(&mut *lock(&self.inner.events))
    }

    /// Stop the background thread and wait for it, briefly: a connection attempt in flight ends
    /// at its own timeout, and the UI thread must not hang on it (the thread holds no engine state
    /// once it is told to stop).
    pub fn shutdown(&self) {
        let _ = self.inner.tx.send(Command::Shutdown);
        let handle = lock(&self.inner.join).take();
        if let Some(h) = handle {
            for _ in 0..40 {
                if h.is_finished() {
                    let _ = h.join();
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // still connecting: dropping the handle detaches it; it ends on its own
        }
    }
}

impl Drop for SyncClient {
    fn drop(&mut self) {
        let _ = self.inner.tx.send(Command::Shutdown);
    }
}

/// The holder's lease as this device tracks it.
struct Held {
    epoch: u64,
    travel: bool,
    ttl_ms: u64,
    expires: Instant,
    renew_at: Instant,
}

struct KeeperState {
    held: Option<Held>,
    out: Option<mpsc::Sender<Message>>,
}

/// Renews the lease while held and declares it lost before the hub could hand it to another
/// device — including while the hub is unreachable, so the app goes read-only in time.
pub(crate) struct LeaseKeeper {
    inner: Arc<Inner>,
    state: Mutex<KeeperState>,
}

impl LeaseKeeper {
    fn new(inner: Arc<Inner>) -> LeaseKeeper {
        LeaseKeeper { inner, state: Mutex::new(KeeperState { held: None, out: None }) }
    }

    fn connect(&self, out: Option<mpsc::Sender<Message>>) {
        log::debug!("sync: lease connection output {}", if out.is_some() { "armed" } else { "cleared" });
        lock(&self.state).out = out;
    }

    fn granted(&self, epoch: u64, travel: bool, ttl_ms: Option<u64>) {
        self.inner.epoch.store(epoch, Ordering::Relaxed);
        let ttl_ms = ttl_ms.unwrap_or(LEASE_TTL_MS);
        let now = Instant::now();
        let ttl = Duration::from_millis(ttl_ms);
        log::debug!("sync: lease epoch {epoch} granted for {ttl_ms} ms (travel {travel})");
        let expires = now + ttl;
        let mut st = lock(&self.state);
        st.held = Some(Held { epoch, travel, ttl_ms, expires, renew_at: next_renewal(now, ttl_ms, expires) });
    }

    /// A lease broadcast from the hub. Only the holder's own lease matters here.
    fn observed(&self, lease: Option<LeaseInfo>) {
        let Some(l) = lease else {
            lock(&self.state).held = None;
            return;
        };
        if l.holder != self.inner.creds.device {
            lock(&self.state).held = None;
            return;
        }
        let Some(expires_at) = l.expires_at else {
            // Travel lease: no renewal, no deadline.
            self.granted(l.epoch, true, None);
            return;
        };
        let now = Instant::now();
        let left = Duration::from_millis(expires_at.saturating_sub(now_ms()));
        log::debug!("sync: lease epoch {} observed with {} ms left", l.epoch, left.as_millis());
        let mut st = lock(&self.state);
        if st.held.as_ref().map(|h| h.epoch) != Some(l.epoch) {
            let expires = now + left;
            st.held =
                Some(Held { epoch: l.epoch, travel: l.travel, ttl_ms: LEASE_TTL_MS, expires, renew_at: next_renewal(now, LEASE_TTL_MS, expires) });
        }
    }

    fn lost(&self, epoch: u64) {
        let mut st = lock(&self.state);
        if st.held.as_ref().is_some_and(|h| h.epoch == epoch) {
            st.held = None;
        }
    }

    fn released(&self) {
        lock(&self.state).held = None;
    }

    /// One step of the renewal loop. `ttl/2` cadence, 1 s retry after a failed send, declare lost
    /// when less than `LOST_MARGIN` (capped at a quarter TTL) remains.
    ///
    /// The deadline moves only when the hub answers a renewal ([`LeaseKeeper::granted`]), never
    /// when the frame is merely queued: a hub that stopped reading the socket would otherwise let
    /// this device keep writing past its expiry, with no one left to hear the records.
    fn tick(&self, now: Instant) {
        enum Act {
            None,
            Lost(u64),
            Renew { epoch: u64, ttl_ms: u64, out: mpsc::Sender<Message> },
        }
        let act = {
            let mut st = lock(&self.state);
            let KeeperState { held, out } = &mut *st;
            let Some(h) = held.as_mut() else { return };
            if h.travel {
                return;
            }
            let margin = Duration::from_millis(LOST_MARGIN_MS.min(h.ttl_ms / 4));
            if now + margin >= h.expires {
                let epoch = h.epoch;
                log::info!("sync: lease epoch {epoch} lost locally: not renewed, {} ms left", h.expires.saturating_duration_since(now).as_millis());
                *held = None;
                Act::Lost(epoch)
            } else if now >= h.renew_at {
                match out.clone() {
                    Some(out) => Act::Renew { epoch: h.epoch, ttl_ms: h.ttl_ms, out },
                    None => {
                        h.renew_at = now + Duration::from_millis(RETRY_MS);
                        Act::None
                    }
                }
            } else {
                Act::None
            }
        };
        match act {
            Act::None => {}
            Act::Lost(epoch) => self.inner.emit(Event::LeaseLost { epoch, reason: "lease not renewed before it expired".into() }),
            Act::Renew { epoch, ttl_ms, out } => {
                let sent = net::encode_client(&ClientMsg::LeaseRenew { epoch }).is_ok_and(|m| out.try_send(m).is_ok());
                log::debug!("sync: lease epoch {epoch} renewal {}", if sent { "queued" } else { "could not be queued" });
                let mut st = lock(&self.state);
                if let Some(h) = st.held.as_mut().filter(|h| h.epoch == epoch) {
                    // Ask again half a TTL later when the renewal went out, a second later when
                    // the queue was full. `expires` does not move here: only the hub's answer
                    // (`granted`) proves it still holds the lease for us.
                    h.renew_at = now + Duration::from_millis(if sent { ttl_ms / 2 } else { RETRY_MS });
                }
            }
        }
    }
}

/// When the next renewal is due: half a TTL, but never later than half of what is left of a lease
/// this device did not just receive. A restart re-observes a lease granted up to a TTL ago; a fixed
/// `ttl/2` timer then fires after that lease has expired, the keeper goes read-only without ever
/// sending a renewal, and the hub expires the lease (the smoke's `kill -9` + restart: one
/// accidental expiry, a ~55 s stall, then the lease was asked back).
fn next_renewal(now: Instant, ttl_ms: u64, expires: Instant) -> Instant {
    let left = expires.saturating_duration_since(now);
    now + Duration::from_millis(ttl_ms / 2).min(left / 2)
}

async fn lease_loop(keeper: Arc<LeaseKeeper>) {
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        keeper.tick(Instant::now());
    }
}

/// A download in progress: content goes to `temp`, then a hash check renames it to `dest`.
struct Download {
    dest: PathBuf,
    temp: PathBuf,
    received: u64,
    /// Its `FileWant` went out on this connection (it is one of the active downloads).
    active: bool,
}

/// Files downloaded at once. The hub reads a wanted file whole into the connection's queue, so
/// asking for a 50 GB library in one go would make it buffer all of it; this bounds the hub to
/// the batch.
pub const DOWNLOAD_BATCH: usize = 10;

enum End {
    Shutdown,
    Closed(String),
}

struct Runner {
    inner: Arc<Inner>,
    rx: UnboundedReceiver<Command>,
    keeper: Arc<LeaseKeeper>,
    /// The position the hub knows this device has (sent in Hello; advanced by its records).
    have: Position,
    /// Last position the hub acknowledged for our own pushes.
    last_acked: Position,
    /// Position of the last push sent on the current connection, until acknowledged.
    sent: Option<Position>,
    /// Pushes that could not be sent yet; dropped in favour of `Resend` after a reconnect.
    pending: VecDeque<(u64, Position, Vec<Record>)>,
    /// Commands received while disconnected, replayed once the session is up.
    deferred: Vec<Command>,
    downloads: HashMap<String, Download>,
    /// Downloads waiting for a free slot, in request order.
    download_queue: VecDeque<String>,
    /// Active downloads that have had no answer yet, in the order asked: the hub answers each
    /// `FileWant` in order (its chunks, or an `UnknownFile` error, which names no hash).
    unanswered: VecDeque<String>,
    /// Files announced with `FileHave` and not yet sent completely: announced again after a
    /// reconnect, so the hub asks for them again from the bytes it already holds.
    announced: HashMap<String, FileRef>,
    /// Files the hub asked for, waiting for the next batch: (hash, offset).
    upload_queue: VecDeque<(String, u64)>,
    /// The batch being sent, by task id.
    batch: HashMap<tokio::task::Id, String>,
    /// Files started in the current batch (finished ones included): it takes no more once this
    /// reaches [`UPLOAD_BATCH`], until every one of them ended.
    batch_started: usize,
    /// Chunk queue of the current connection (bounded; see [`DATA_QUEUE`]).
    data: Option<mpsc::Sender<Message>>,
    /// Upload credit of the current connection: bytes of file chunks sent and not yet written by
    /// the hub (see [`lightcraft_sync_proto::FLOW_WINDOW`]). [`serve`] waits on it before reading
    /// the next chunk, so a renewal is never behind more than the window.
    flow: Option<Arc<Semaphore>>,
}

impl Runner {
    fn new(inner: Arc<Inner>, rx: UnboundedReceiver<Command>) -> Runner {
        let keeper = Arc::new(LeaseKeeper::new(Arc::clone(&inner)));
        Runner {
            have: inner.cfg.have,
            last_acked: inner.cfg.have,
            inner,
            rx,
            keeper,
            sent: None,
            pending: VecDeque::new(),
            deferred: Vec::new(),
            downloads: HashMap::new(),
            download_queue: VecDeque::new(),
            unanswered: VecDeque::new(),
            announced: HashMap::new(),
            upload_queue: VecDeque::new(),
            batch: HashMap::new(),
            batch_started: 0,
            data: None,
            flow: None,
        }
    }

    async fn run(mut self) {
        let keep = tokio::spawn(lease_loop(Arc::clone(&self.keeper)));
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.session().await {
                Ok(End::Shutdown) => break,
                Ok(End::Closed(reason)) => self.inner.emit(Event::Disconnected(reason)),
                Err(e) => self.inner.emit(Event::Disconnected(e.to_string())),
            }
            let deadline = Instant::now() + backoff;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                tokio::select! {
                    _ = tokio::time::sleep(left) => break,
                    cmd = self.rx.recv() => match cmd {
                        None | Some(Command::Shutdown) => {
                            keep.abort();
                            return;
                        }
                        Some(Command::Push { epoch, prev, items }) => self.pending.push_back((epoch, prev, items)),
                        Some(other) => self.deferred.push(other),
                    },
                }
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
        keep.abort();
    }

    async fn session(&mut self) -> Result<End, Error> {
        let Some(pin) = net::unhex32(&self.inner.creds.fingerprint) else {
            return Err(Error::Fingerprint("credentials hold no 32-byte fingerprint".into()));
        };
        let (ws, _fp) = net::connect(&self.inner.creds.host, self.inner.creds.port, Pin::Pinned(pin)).await?;
        let (sink, mut stream) = ws.split();
        let (out, out_rx) = mpsc::channel::<Message>(64);
        let (data, data_rx) = mpsc::channel::<Message>(DATA_QUEUE);
        let (dead_tx, mut dead_rx) = oneshot::channel::<Error>();
        let writer = tokio::spawn(writer(sink, out_rx, data_rx, Arc::clone(&self.inner), dead_tx));
        let mut uploads = JoinSet::new();
        self.keeper.connect(Some(out.clone()));
        self.data = Some(data);
        self.flow = Some(Arc::new(Semaphore::new(FLOW_WINDOW as usize)));

        let result = self.connected(&mut stream, &out, &mut uploads, &mut dead_rx).await;

        self.keeper.connect(None);
        uploads.shutdown().await;
        // the hub asks again (with its own offsets) once the files are announced again
        self.batch.clear();
        self.batch_started = 0;
        self.upload_queue.clear();
        self.inner.uploads.set(0, 0);
        self.data = None;
        self.flow = None;
        drop(out);
        let _ = writer.await;
        self.inner.uploads.unbuffer(usize::MAX);
        self.sent = None;
        result
    }

    async fn connected(
        &mut self,
        stream: &mut Reader,
        out: &mpsc::Sender<Message>,
        uploads: &mut JoinSet<bool>,
        dead_rx: &mut oneshot::Receiver<Error>,
    ) -> Result<End, Error> {
        let welcome = self.handshake(stream, out).await?;
        self.inner.emit(Event::Connected);
        if !welcome.flow {
            // Without it the upload window below would wait for credit that never comes.
            return Err(Error::Protocol("the hub does not support file flow control (protocol 2)".into()));
        }
        self.keeper.observed(welcome.lease.clone());
        self.inner.emit(Event::Welcome { head: welcome.head, lease: welcome.lease, devices: welcome.devices });

        // Pushes issued while we were away: the app re-reads them from catalog.log.
        let mut dropped_push = false;
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                Command::Shutdown => return Ok(End::Shutdown),
                Command::Push { .. } => dropped_push = true,
                other => self.deferred.push(other),
            }
        }
        if dropped_push || !self.pending.is_empty() || self.sent.is_some() {
            self.pending.clear();
            self.sent = None;
            self.inner.emit(Event::Resend { from: self.last_acked });
        }
        // downloads resume from what is on disk, active ones first
        self.unanswered.clear();
        let mut active: Vec<String> = self.downloads.iter().filter(|(_, d)| d.active).map(|(h, _)| h.clone()).collect();
        active.sort();
        for hash in active.into_iter().rev() {
            if let Some(dl) = self.downloads.get_mut(&hash) {
                dl.active = false;
            }
            self.download_queue.retain(|h| *h != hash);
            self.download_queue.push_front(hash);
        }
        self.fill_downloads(out);
        if !self.announced.is_empty() {
            // files not sent completely before the drop: the hub answers with what it lacks
            let files: Vec<FileRef> = self.announced.values().cloned().collect();
            self.send(out, &ClientMsg::FileHave { files });
        }
        for cmd in std::mem::take(&mut self.deferred) {
            self.handle(cmd, Some(out));
        }

        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut next_ping = Instant::now() + PING_EVERY;
        let mut last_rx = Instant::now();

        loop {
            tokio::select! {
                biased;
                res = &mut *dead_rx => {
                    return match res {
                        Ok(e) => Err(e),
                        Err(_) => Ok(End::Closed("connection writer stopped".into())),
                    };
                }
                frame = stream.next() => {
                    let Some(frame) = frame else { return Ok(End::Closed("hub closed the connection".into())) };
                    let frame = frame.map_err(|e| Error::Ws(e.to_string()))?;
                    last_rx = Instant::now();
                    match frame {
                        Message::Text(text) => {
                            let msg = net::decode_hub(text.as_str())?;
                            self.on_hub(msg, out, uploads).await?;
                        }
                        Message::Ping(payload) => { let _ = out.try_send(Message::Pong(payload)); }
                        Message::Close(_) => return Ok(End::Closed("hub closed the connection".into())),
                        _ => {}
                    }
                }
                done = uploads.join_next_with_id(), if !uploads.is_empty() => {
                    if let Some(done) = done {
                        self.upload_finished(done, uploads);
                    }
                }
                cmd = self.rx.recv() => match cmd {
                    None => return Ok(End::Shutdown),
                    Some(Command::Shutdown) => return Ok(End::Shutdown),
                    Some(cmd) => self.handle(cmd, Some(out)),
                },
                _ = tick.tick() => {
                    let now = Instant::now();
                    if now >= next_ping {
                        self.send(out, &ClientMsg::Ping { t: now_ms() });
                        next_ping = now + PING_EVERY;
                    }
                    if now.duration_since(last_rx) > KEEPALIVE {
                        return Err(Error::Keepalive);
                    }
                }
            }
        }
    }

    async fn handshake(&mut self, stream: &mut Reader, out: &mpsc::Sender<Message>) -> Result<Welcome, Error> {
        let secret = net::b64_decode(&self.inner.creds.secret)?;
        let mut hello_sent = false;
        loop {
            let Some(message) = net::read(stream, HANDSHAKE_TIMEOUT).await? else {
                return Err(Error::Ws("hub closed the connection during the handshake".into()));
            };
            let Message::Text(text) = message else {
                if let Message::Ping(p) = message {
                    let _ = out.try_send(Message::Pong(p));
                }
                continue;
            };
            match net::decode_hub(text.as_str())? {
                HubMsg::Challenge { protocol, nonce } => {
                    if !(PROTOCOL_MIN..=PROTOCOL).contains(&protocol) {
                        return Err(Error::Protocol(format!(
                            "hub speaks protocol {protocol}, this client {PROTOCOL_MIN}..={PROTOCOL} (rebuild the hub or the app)"
                        )));
                    }
                    if hello_sent {
                        continue;
                    }
                    let nonce = net::b64_decode(&nonce)?;
                    let hello = net::encode_client(&ClientMsg::Hello {
                        protocol: PROTOCOL,
                        device: self.inner.creds.device.clone(),
                        proof: net::hmac_b64(&secret, &[&nonce]),
                        have: self.have,
                        app: format!("lightcraft-sync-client/{}", env!("CARGO_PKG_VERSION")),
                        files: self.inner.cfg.files,
                        name: Some(self.inner.cfg.name.clone()),
                        kind: Some(self.inner.cfg.kind),
                        caps: self.inner.cfg.caps.clone(),
                    })?;
                    out.send(hello).await.map_err(|e| Error::Ws(e.to_string()))?;
                    hello_sent = true;
                }
                HubMsg::Welcome { head, lease, devices, flow } => {
                    if !hello_sent {
                        return Err(Error::Protocol("hub sent Welcome before Challenge".into()));
                    }
                    return Ok(Welcome { head, lease, devices, flow });
                }
                HubMsg::Error { code, message } => return Err(Error::Hub(code, message)),
                _ => {}
            }
        }
    }

    fn send(&self, out: &mpsc::Sender<Message>, msg: &ClientMsg) {
        match net::encode_client(msg) {
            Ok(m) => {
                let _ = out.try_send(m);
            }
            Err(e) => self.inner.emit(Event::Error { code: None, message: e.to_string() }),
        }
    }

    fn handle(&mut self, cmd: Command, out: Option<&mpsc::Sender<Message>>) {
        match cmd {
            Command::Push { epoch, prev, items } => {
                let target = chain(prev, &items);
                let sent = out.is_some_and(|out| {
                    net::encode_client(&ClientMsg::Records { epoch, prev, items: items.clone() }).is_ok_and(|m| out.try_send(m).is_ok())
                });
                if sent {
                    self.sent = target;
                } else {
                    self.pending.push_back((epoch, prev, items));
                }
            }
            Command::RequestLease { travel } => {
                if let Some(out) = out {
                    self.send(out, &ClientMsg::LeaseRequest { travel });
                } else {
                    self.deferred.push(Command::RequestLease { travel });
                }
            }
            Command::Release { at } => {
                if let Some(out) = out {
                    let epoch = self.inner.epoch.load(Ordering::Relaxed);
                    self.send(out, &ClientMsg::LeaseRelease { epoch, at });
                    self.keeper.released();
                } else {
                    self.deferred.push(Command::Release { at });
                }
            }
            Command::Force => {
                if let Some(out) = out {
                    self.send(out, &ClientMsg::LeaseForce);
                } else {
                    self.deferred.push(Command::Force);
                }
            }
            Command::Handover { to, accept } => {
                if let Some(out) = out {
                    self.send(out, &ClientMsg::HandoverAnswer { to, accept });
                } else {
                    self.deferred.push(Command::Handover { to, accept });
                }
            }
            Command::WantSnapshot => {
                if let Some(out) = out {
                    self.send(out, &ClientMsg::SnapshotWant);
                } else {
                    self.deferred.push(Command::WantSnapshot);
                }
            }
            Command::CatchUp => {
                if let Some(out) = out {
                    self.send(out, &ClientMsg::CatchUp);
                } else {
                    self.deferred.push(Command::CatchUp);
                }
            }
            Command::PutSnapshot { epoch, at, snap } => {
                if let Some(out) = out {
                    self.send(out, &ClientMsg::SnapshotPut { epoch, at, snap });
                } else {
                    self.deferred.push(Command::PutSnapshot { epoch, at, snap });
                }
            }
            Command::FileHave(files) => {
                for file in &files {
                    self.announced.insert(file.hash.clone(), file.clone());
                }
                if let Some(out) = out {
                    self.send(out, &ClientMsg::FileHave { files });
                } else {
                    self.deferred.push(Command::FileHave(files));
                }
            }
            Command::WantFile { hash, dest } => {
                let temp = temp_path(&dest);
                // a request for the file again resumes from what a previous attempt wrote
                let (offset, active) = self.downloads.get(&hash).map_or((0, false), |dl| (dl.received, dl.active));
                self.downloads.insert(hash.clone(), Download { dest, temp, received: offset, active });
                if !active && !self.download_queue.contains(&hash) {
                    self.download_queue.push_back(hash);
                }
                if let Some(out) = out {
                    self.fill_downloads(out);
                }
                // Offline: queued downloads are asked for once the session is up.
            }
            Command::FileGone { epoch, files } => {
                if let Some(out) = out {
                    self.send(out, &ClientMsg::FileGone { epoch, files });
                } else {
                    self.deferred.push(Command::FileGone { epoch, files });
                }
            }
            Command::ServeFile { hash, path } => {
                lock(&self.inner.served).insert(hash, path);
            }
            Command::Shutdown => {}
        }
    }

    /// Ask for queued downloads while fewer than [`DOWNLOAD_BATCH`] are active.
    fn fill_downloads(&mut self, out: &mpsc::Sender<Message>) {
        let mut active = self.downloads.values().filter(|d| d.active).count();
        while active < DOWNLOAD_BATCH {
            let Some(hash) = self.download_queue.pop_front() else { break };
            let Some(dl) = self.downloads.get_mut(&hash) else { continue };
            dl.active = true;
            let offset = dl.received;
            active += 1;
            self.unanswered.push_back(hash.clone());
            self.send(out, &ClientMsg::FileWant { hash, offset });
        }
    }

    /// The hub asked for a file: queue it; it goes with the next batch.
    fn want_upload(&mut self, hash: String, offset: u64, uploads: &mut JoinSet<bool>) {
        if self.batch.values().any(|h| *h == hash) {
            return;
        }
        match self.upload_queue.iter_mut().find(|(h, _)| *h == hash) {
            Some(entry) => entry.1 = offset,
            None => self.upload_queue.push_back((hash, offset)),
        }
        // the hub's wants arrive one message at a time: they fill the open batch
        self.start_batch(uploads);
        self.inner.uploads.set(self.batch.len(), self.upload_queue.len());
    }

    /// Fill the current batch up to [`UPLOAD_BATCH`] files.
    fn start_batch(&mut self, uploads: &mut JoinSet<bool>) {
        let Some(data) = self.data.clone() else { return };
        let Some(flow) = self.flow.clone() else { return };
        let before = self.batch_started;
        while self.batch_started < UPLOAD_BATCH {
            let Some((hash, offset)) = self.upload_queue.pop_front() else { break };
            let path = lock(&self.inner.served).get(&hash).cloned();
            let Some(path) = path else {
                log::warn!("hub wants file {hash}, which this device did not announce");
                continue;
            };
            let handle = uploads.spawn(serve(hash.clone(), path, offset, data.clone(), flow.clone(), Arc::clone(&self.inner)));
            self.batch.insert(handle.id(), hash);
            self.batch_started += 1;
        }
        if self.batch_started > before && self.batch_started == UPLOAD_BATCH {
            log::info!("sync: uploading {} file(s), {} waiting", self.batch.len(), self.upload_queue.len());
        }
        self.inner.uploads.set(self.batch.len(), self.upload_queue.len());
    }

    /// One file of the batch ended; the next batch starts when all of them did.
    fn upload_finished(&mut self, done: Result<(tokio::task::Id, bool), tokio::task::JoinError>, uploads: &mut JoinSet<bool>) {
        let (id, sent) = match done {
            Ok((id, sent)) => (id, sent),
            Err(e) => (e.id(), false),
        };
        if let Some(_hash) = self.batch.remove(&id)
            && sent
        {
            // `announced` drops it only when the hub says it has it (HubMsg::FileList): a last
            // chunk queued just as the connection dies never arrived, and the re-announce after a
            // reconnect is what gets the tail there.
            self.inner.uploads.done.fetch_add(1, Ordering::Relaxed);
        }
        if self.batch.is_empty() {
            self.batch_started = 0;
            if self.upload_queue.is_empty() {
                if self.announced.is_empty() {
                    // nothing left to send: give the batch's buffers back now, not at the next one
                    self.announced.shrink_to_fit();
                    self.upload_queue.shrink_to_fit();
                }
            } else {
                self.start_batch(uploads);
            }
        }
        self.inner.uploads.set(self.batch.len(), self.upload_queue.len());
    }

    async fn on_hub(&mut self, msg: HubMsg, out: &mpsc::Sender<Message>, uploads: &mut JoinSet<bool>) -> Result<(), Error> {
        match msg {
            HubMsg::Ack { at } => {
                if at.seq >= self.last_acked.seq {
                    self.last_acked = at;
                }
                if at.seq > self.have.seq {
                    // the hub holds our records now: a catch-up from here sends nothing back
                    self.have = at;
                }
                if self.sent.is_some_and(|s| at.seq >= s.seq) {
                    self.sent = None;
                }
                self.inner.emit(Event::Acked(at));
            }
            HubMsg::Records { prev, items } => {
                if prev.seq < self.have.seq {
                    // A batch from behind this device: the hub has not caught up to the records
                    // this one holds (written outside sync). They are on their way up; taking
                    // this batch would duplicate what we already applied.
                    log::info!("ignore {} record(s) from {}: this device is at {}", items.len(), prev.seq, self.have.seq);
                    return Ok(());
                }
                if prev != self.have {
                    self.inner.emit(Event::Error {
                        code: Some(ErrorCode::PositionMismatch),
                        message: format!("hub sent records after {}:{}, we are at {}:{}", prev.seq, prev.checksum, self.have.seq, self.have.checksum),
                    });
                    self.send(out, &ClientMsg::SnapshotWant);
                    return Ok(());
                }
                let mut at = self.have;
                for record in &items {
                    match at.advance(record) {
                        Ok(next) => at = next,
                        Err(e) => {
                            self.inner.emit(Event::Error { code: Some(ErrorCode::PositionMismatch), message: e.to_string() });
                            self.send(out, &ClientMsg::SnapshotWant);
                            return Ok(());
                        }
                    }
                }
                self.have = at;
                self.inner.emit(Event::Records { prev, items });
            }
            HubMsg::Snapshot { at, snap } => {
                let expected = self.inner.expect_snapshot.swap(false, Ordering::SeqCst);
                if at.seq < self.have.seq && !expected {
                    // An older snapshot must never replace a newer catalog. The hub sends one on
                    // connect whenever it thinks this device diverged (its head is behind ours);
                    // taking it here would also move `have` back and loop on stale records. One the
                    // app asked for (`want_snapshot`, a divergence repair) is taken on purpose.
                    log::info!("the hub's snapshot at {} is behind this device at {}; not taking it", at.seq, self.have.seq);
                    return Ok(());
                }
                self.have = at;
                self.inner.emit(Event::Snapshot { at, snap });
            }
            HubMsg::LeaseGranted { epoch, travel, ttl_ms } => {
                self.keeper.granted(epoch, travel, ttl_ms);
                self.inner.emit(Event::LeaseGranted { epoch, travel, ttl_ms });
            }
            HubMsg::LeaseDenied { holder, reason } => {
                self.inner.emit(Event::LeaseDenied { holder, reason });
            }
            HubMsg::LeaseState { lease } => {
                self.keeper.observed(lease.clone());
                self.inner.emit(Event::LeaseState(lease));
            }
            HubMsg::LeaseLost { epoch, reason } => {
                self.keeper.lost(epoch);
                self.inner.emit(Event::LeaseLost { epoch, reason });
            }
            HubMsg::HandoverPrompt { from, from_name, auto } => {
                self.inner.emit(Event::HandoverPrompt { from, from_name, auto });
            }
            HubMsg::FileList { files } => {
                // The hub has these files: they no longer need announcing. This is also the only
                // proof that a last chunk queued just before a drop arrived.
                for file in &files {
                    self.announced.remove(&file.hash);
                }
                self.inner.emit(Event::FileList(files));
            }
            HubMsg::FilesGone { files } => {
                // a removal cancels a download of that path (the bytes may already be on the way)
                for f in &files {
                    self.downloads.remove(&f.hash);
                    self.download_queue.retain(|h| *h != f.hash);
                    self.unanswered.retain(|h| *h != f.hash);
                    self.announced.remove(&f.hash);
                }
                self.inner.emit(Event::FilesGone(files));
            }
            HubMsg::FileWant { hash, offset } => {
                if lock(&self.inner.served).contains_key(&hash) {
                    self.want_upload(hash, offset, uploads);
                } else {
                    log::warn!("hub wants file {hash}, which this device did not announce");
                }
            }
            HubMsg::FileChunk { hash, offset, data, last } => {
                self.unanswered.retain(|h| *h != hash);
                let credit = data.len() as u64;
                let result = self.on_chunk(&hash, offset, &data, last).await;
                // downlink flow control: the hub sent that much and waits for this before more, when
                // the connection is flow-controlled (protocol 2). Awaited: a dropped credit stalls
                // every later download on this connection.
                if let Ok(msg) = net::encode_client(&ClientMsg::Credit { bytes: credit }) {
                    let _ = out.send(msg).await;
                }
                if last {
                    // done or failed its hash check: the slot is free either way
                    if let Some(dl) = self.downloads.get_mut(&hash) {
                        dl.active = false;
                    }
                    self.fill_downloads(out);
                }
                result?;
            }
            HubMsg::Credit { bytes } => {
                // every credit answers bytes this connection spent, so the total stays at the window
                if let Some(flow) = self.flow.as_ref() {
                    flow.add_permits(bytes as usize);
                }
            }
            HubMsg::Error { code, message } => {
                if code == ErrorCode::UnknownFile
                    && let Some(hash) = self.unanswered.pop_front()
                {
                    // the oldest unanswered FileWant: the hub has no such file
                    self.downloads.remove(&hash);
                    self.inner.emit(Event::Error { code: Some(code), message: format!("the hub does not have file {hash}") });
                    self.fill_downloads(out);
                    return Ok(());
                }
                self.inner.emit(Event::Error { code: Some(code), message: message.clone() });
                if matches!(code, ErrorCode::BadProof | ErrorCode::BadPairing) {
                    return Err(Error::Hub(code, message));
                }
            }
            HubMsg::Challenge { .. } | HubMsg::PairPin { .. } | HubMsg::Paired { .. } | HubMsg::Welcome { .. } | HubMsg::Pong { .. } => {}
        }
        Ok(())
    }

    async fn on_chunk(&mut self, hash: &str, offset: u64, data: &str, last: bool) -> Result<(), Error> {
        let Some(dl) = self.downloads.get_mut(hash) else {
            return Ok(());
        };
        let bytes = net::b64_decode(data)?;
        if !bytes.is_empty() {
            if let Some(parent) = dl.temp.parent() {
                std::fs::create_dir_all(parent).map_err(Error::Io)?;
            }
            use std::io::{Seek, SeekFrom, Write};
            let mut file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&dl.temp).map_err(Error::Io)?;
            file.seek(SeekFrom::Start(offset)).map_err(Error::Io)?;
            file.write_all(&bytes).map_err(Error::Io)?;
            dl.received = dl.received.max(offset + bytes.len() as u64);
            let received = dl.received;
            self.inner.emit(Event::FileProgress { hash: hash.to_string(), received });
        }
        if !last {
            return Ok(());
        }
        // Bytes after the last chunk can be stale from an earlier, longer attempt.
        let Some(dl) = self.downloads.remove(hash) else { return Ok(()) };
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&dl.temp) {
            let _ = file.set_len(dl.received);
        }
        let temp = dl.temp.clone();
        let actual = tokio::task::spawn_blocking(move || crate::sha256_file(&temp))
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?
            .map_err(Error::Io)?;
        if actual.eq_ignore_ascii_case(hash) {
            if let Some(parent) = dl.dest.parent() {
                std::fs::create_dir_all(parent).map_err(Error::Io)?;
            }
            std::fs::rename(&dl.temp, &dl.dest).map_err(Error::Io)?;
            self.inner.emit(Event::FileDone { hash: hash.to_string(), path: dl.dest });
        } else {
            let _ = std::fs::remove_file(&dl.temp);
            self.inner.emit(Event::Error { code: None, message: format!("download of {hash} failed its hash check") });
        }
        Ok(())
    }
}

struct Welcome {
    head: Position,
    lease: Option<LeaseInfo>,
    devices: Vec<DeviceInfo>,
    /// The hub flow-controls file chunks on this connection (protocol 2).
    flow: bool,
}

/// The position after `items`, if they chain onto `prev`.
fn chain(prev: Position, items: &[Record]) -> Option<Position> {
    let mut at = prev;
    for record in items {
        at = at.advance(record).ok()?;
    }
    Some(at)
}

fn temp_path(dest: &std::path::Path) -> PathBuf {
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    dest.with_file_name(format!("{name}.lcsync-part"))
}

/// Write control messages first, file chunks when no control message waits: a lease renewal
/// never queues behind a batch of uploads.
async fn writer(
    mut sink: Writer,
    mut rx: mpsc::Receiver<Message>,
    mut data: mpsc::Receiver<Message>,
    inner: Arc<Inner>,
    dead: oneshot::Sender<Error>,
) {
    loop {
        let (msg, chunk) = tokio::select! {
            biased;
            msg = rx.recv() => match msg {
                Some(msg) => (msg, 0),
                None => break,
            },
            Some(msg) = data.recv() => {
                let len = msg.len();
                (msg, len)
            }
        };
        let result = sink.send(msg).await;
        inner.uploads.unbuffer(chunk);
        if let Err(e) = result {
            let _ = dead.send(Error::Ws(e.to_string()));
            return;
        }
    }
    let _ = sink.close().await;
}

/// Send one file from disk in [`CHUNK`]-sized pieces, ending with an empty `last` chunk. Before each
/// chunk the task takes its size from the connection's upload credit, which the hub returns once it
/// has written those bytes: a slow disk can never leave more than [`FLOW_WINDOW`] bytes of chunks in
/// front of a lease renewal on the same connection. One buffer and one encoded chunk per file.
async fn serve(hash: String, path: PathBuf, from: u64, out: mpsc::Sender<Message>, flow: Arc<Semaphore>, inner: Arc<Inner>) -> bool {
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            log::warn!("sync: cannot serve {}: {e}", path.display());
            return false;
        }
    };
    let mut buf = vec![0u8; CHUNK];
    let mut offset = from;
    if from > 0 {
        use tokio::io::AsyncSeekExt;
        if let Err(e) = file.seek(std::io::SeekFrom::Start(from)).await {
            log::warn!("sync: cannot resume {} at {from}: {e}", path.display());
            return false;
        }
    }
    loop {
        let n = match file.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                log::warn!("sync: cannot read {}: {e}", path.display());
                return false;
            }
        };
        let data = net::b64_encode(&buf[..n]);
        let Ok(permit) = flow.clone().acquire_many_owned(data.len() as u32).await else { return false };
        // the permit is the credit: the hub gives it back with HubMsg::Credit after writing the bytes
        permit.forget();
        let msg = ClientMsg::FileChunk { hash: hash.clone(), offset, data, last: false };
        let Ok(m) = net::encode_client(&msg) else { return false };
        let len = m.len();
        inner.uploads.buffer(len);
        if out.send(m).await.is_err() {
            inner.uploads.unbuffer(len);
            return false;
        }
        offset += n as u64;
    }
    let msg = ClientMsg::FileChunk { hash, offset, data: String::new(), last: true };
    match net::encode_client(&msg) {
        Ok(m) => out.send(m).await.is_ok(),
        Err(_) => false,
    }
}
