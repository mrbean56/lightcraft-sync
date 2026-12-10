//! Live sync on the phone: the paired library's client thread, the record feed, the lease and the
//! files — the desktop app's `ui-egui/src/live_sync.rs` without a UI.
//!
//! The decisions live in `lightcraft_sync_glue::Glue` (the same state machine the desktop drives,
//! tested there); this module performs the engine calls those decisions ask for, forwards the
//! journal's feed while the lease is held, and keeps a small status snapshot the Kotlin screen
//! polls. Everything network- or disk-shaped runs on its own thread: the Compose side only calls
//! the four entry points below, and none of them blocks on the socket.
//!
//! A library is paired when `<library>/.sync/credentials.json` exists: with no such file nothing
//! here runs. Backgrounding the app stops the thread and detaches the engine (the library keeps
//! its read-only state saved); foregrounding attaches again and reconnects.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_catalog::Roots;
use lightcraft_engine::Session;
use lightcraft_engine::replica::SyncInbox;
use lightcraft_sync_client::{ClientConfig, Event, PairedCredentials, SyncClient};
use lightcraft_sync_glue::files::{self, HashCache, Known};
use lightcraft_sync_glue::{Action, AnnounceQueue, Glue, Local, credentials};
use lightcraft_sync_proto::{CAP_INDEX, DeviceKind, ErrorCode, FilePolicy, FileRef, Position, Record, is_preview};

use crate::{MobileError, MobileSession};

/// How often the sync thread looks at the socket and the feed while the app is on screen or
/// moving files.
const TICK: Duration = Duration::from_millis(100);
/// In the background, with nothing moving: a heartbeat (its socket and lease keep themselves going).
const IDLE_TICK: Duration = Duration::from_millis(1000);
/// How long a picker this app opened keeps the edit lease: enough to choose a file in any picker,
/// and short enough that one left behind hands the lease back by itself.
const PICKER_HOLD: Duration = Duration::from_secs(120);
/// How long a running merge keeps the edit lease: its frames' merge can take a minute on a big
/// bracket, then the DNG imports and uploads (bounded, so a merge the app lost cannot pin it).
const MERGE_HOLD: Duration = Duration::from_secs(600);
/// Records moved from the feed to the socket in one tick: a big import must not stall the thread.
const FEED_PER_TICK: usize = 256;
/// How often a holder looks for new or changed files to announce.
const SCAN_EVERY: Duration = Duration::from_secs(10);
/// Files announced per `FileHave` while a scan runs: an import goes up ten at a time, so the
/// lease is given back between batches.
const SCAN_BATCH: usize = 10;
/// The record feed's bound; when full the client re-reads `catalog.log` instead.
const FEED_CAPACITY: usize = 4096;
/// A fetch-on-open that has not landed by then is reported failed (a hub that stopped answering).
const FETCH_TIMEOUT: Duration = Duration::from_secs(180);
/// The originals fetched on demand are kept up to the cache cap; this much of it is left free when
/// the cap is enforced (10 %), so a single new photo fits.
const CACHE_HEADROOM: u64 = 10;
/// Pinned originals download this many at a time: the previews and the photo on screen keep the
/// socket (and a big backlog does not swamp the hub).
const PIN_CONCURRENCY: usize = 2;
/// On a metered network the person is asked once about the pins waiting: at most one prompt this
/// often, so a batch that keeps growing does not turn into a stream of dialogs.
pub(crate) const PIN_ASK_EVERY: Duration = Duration::from_secs(180);
/// A backlog bigger than this is not pinned before the person hears about it (the switch says so
/// on the Sync page): 5 GiB of someone's data plan is not a decision this thread makes.
const PIN_BACKLOG_MAX: u64 = 5 << 30;
/// Where the fetched originals' access times are remembered (device-local).
const FETCH_CACHE: &str = ".sync/fetch-cache.json";
/// The Sync page's switches, and the device's name (device-local).
const SETTINGS: &str = ".sync/settings.json";
/// Default cap of the on-demand originals: about 400 raws.
const DEFAULT_CACHE_CAP: u64 = 10 << 30;

/// What the Sync page's switches say (saved in `.sync/settings.json`).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Settings {
    /// The name the other devices show (the phone's model until the person renames it).
    pub name: String,
    /// Uploads and downloads wait for a network that is not metered (Wi-Fi): on by default.
    pub wifi_only: bool,
    /// Sync keeps running while the app is in the background (a foreground service) .
    pub background: bool,
    /// Bytes of originals fetched on demand that are kept on the phone.
    pub cache_cap: u64,
    /// Keep picked and starred photos' originals on the phone (downloaded without opening them).
    #[serde(default)]
    pub pin_picked: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { name: String::new(), wifi_only: true, background: true, cache_cap: DEFAULT_CACHE_CAP, pin_picked: false }
    }
}

impl Settings {
    fn load(library: &Path) -> Settings {
        std::fs::read(library.join(SETTINGS)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn save(&self, library: &Path) {
        if let Some(parent) = library.join(SETTINGS).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(self) {
            let _ = std::fs::write(library.join(SETTINGS), bytes);
        }
    }
}

/// One original being fetched because a photo was opened.
#[derive(Clone, Debug, Default)]
struct Fetch {
    state: FetchState,
    hash: String,
    received: u64,
    total: u64,
    since: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FetchState {
    /// Nothing asked yet: the hub's file list has not named this photo.
    #[default]
    Waiting,
    Downloading,
    Ready,
    Failed,
}

/// The picked / starred photos, whose originals this phone keeps: their own queue, outside the
/// throw-away cache (nothing evicts them while the photo stays picked or rated, and the cache's
/// size does not count them).
#[derive(Default)]
pub(crate) struct Pins {
    /// portable path → (photo id, bytes): on the phone and kept
    pub(crate) held: HashMap<String, (u64, u64)>,
    /// portable path → photo id: wanted, not downloaded yet
    pub(crate) waiting: HashMap<String, u64>,
    /// portable path → the size the catalog knows: the prompt's total, even before the hub's
    /// file index names the file
    pub(crate) sizes: HashMap<String, u64>,
    /// hash → portable path: downloads in flight
    pub(crate) busy: HashMap<String, String>,
    /// portable paths the person let download on a metered network
    pub(crate) allowed: HashSet<String>,
    /// portable paths already offered on metered: "Wait for Wi-Fi" keeps them here, so the same
    /// photos are not asked about twice
    pub(crate) asked: HashSet<String>,
}

/// What a pin is: the photo, its file here, and the hub's name for it.
pub(crate) struct PinTarget {
    pub(crate) id: u64,
    pub(crate) path: String,
    pub(crate) portable: String,
    pub(crate) size: u64,
}

/// The photos this phone must keep: picked, or rated 1 or more, never rejected or deleted.
pub(crate) fn pin_targets(s: &Session) -> Vec<PinTarget> {
    let roots = s.sync_roots();
    s.catalog
        .photos()
        .filter(|p| !p.deleted && p.flag != lightcraft_engine::catalog::Flag::Reject)
        .filter(|p| p.flag == lightcraft_engine::catalog::Flag::Pick || p.rating >= 1)
        .filter_map(|p| {
            let lightcraft_engine::catalog::Source::File { path } = &p.source else { return None };
            Some(PinTarget { id: p.id.0, path: path.clone(), portable: roots.portable_path(path)?, size: p.file_size })
        })
        .collect()
}

/// The pins to ask about on a metered network: those not offered before, once the cooldown has
/// passed (and never while a prompt is already up, which the caller checks).
pub(crate) fn pin_ask(waiting: &HashMap<String, u64>, asked: &HashSet<String>, due: Instant, now: Instant) -> Vec<String> {
    if now < due {
        return Vec::new();
    }
    waiting.keys().filter(|p| !asked.contains(*p)).cloned().collect()
}

/// Bring the pin set in line with `targets`: a photo that left the set goes back into the
/// evictable cache (its file stays until the cache needs the room), one that joined it is kept
/// and downloaded if it is not here.
pub(crate) fn apply_pins(pins: &mut Pins, targets: Vec<PinTarget>, fetched: &mut HashMap<String, (u64, u64)>) {
    let wanted: HashMap<&str, &PinTarget> = targets.iter().map(|t| (t.portable.as_str(), t)).collect();
    // unpinned: back to the ordinary cache, not deleted now
    let left: Vec<String> = pins.held.keys().filter(|p| !wanted.contains_key(p.as_str())).cloned().collect();
    for portable in left {
        if let Some((_, size)) = pins.held.remove(&portable) {
            touch_fetched(fetched, &portable, size);
            log::info!("sync: unpinned {portable}");
        }
    }
    // the queue is rebuilt every time: what left the set is no longer wanted
    pins.waiting.clear();
    pins.sizes.clear();
    pins.allowed.retain(|p| wanted.contains_key(p.as_str()));
    pins.asked.retain(|p| wanted.contains_key(p.as_str()));
    for target in targets {
        let busy = pins.busy.values().any(|p| *p == target.portable);
        if busy || pins.held.contains_key(&target.portable) {
            continue;
        }
        if Path::new(&target.path).is_file() {
            let size = std::fs::metadata(&target.path).map(|m| m.len()).unwrap_or(target.size);
            // it is pinned now: out of the cache's accounting, never evicted
            fetched.remove(&target.portable);
            pins.held.insert(target.portable, (target.id, size));
        } else {
            pins.waiting.insert(target.portable.clone(), target.id);
            pins.sizes.insert(target.portable, target.size);
        }
    }
}

/// What the Sync screen shows, one cheap read.
#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    connected: bool,
    /// When the connection was lost (the screen shows "offline as of" from it).
    offline_since: Option<Instant>,
    position: u64,
    pending: u64,
    holder: String,
    holder_is_us: bool,
    read_only: bool,
    error: Option<String>,
    /// Photos being fetched because they were opened, by photo id.
    fetch: HashMap<u64, Fetch>,
    /// Files (thumbnails it downloaded, previews it made) waiting for the hub to have them.
    to_upload: u32,
    /// Those files' portable paths, for the photos' badges.
    pending_files: HashSet<String>,
    /// Bytes of originals fetched on demand, on the phone now.
    cache_used: u64,
    /// Picked / starred photos whose original is kept on the phone, and the bytes they take.
    pinned: u32,
    pinned_bytes: u64,
    /// Pins waiting for the person's OK to download on a metered network (photos, bytes).
    pin_prompt: Option<(u32, u64)>,
    settings: Settings,
    /// The current network is unmetered (Wi-Fi): the "Wi-Fi only" switch gates file transfers.
    unmetered: bool,
    /// The app is on screen; in the background the lease is given back when nothing is waiting.
    foreground: bool,
    /// The editor is open: this device is editing, so it keeps the lease while it is on screen.
    editing: bool,
}

/// What the app asks the sync thread to do.
enum UiOp {
    RequestEdit,
    /// The person opened photo `id`: fetch its original if it is not on the phone.
    Fetch(u64),
    /// A switch changed (persisted by the caller).
    Settings(Settings),
    Foreground(bool),
    Editing(bool),
    /// A system picker this app opened is (not) on screen: keep the edit lease for the import after it.
    Picker(bool),
    /// A merge is (not) running: keep the edit lease for its DNG's import (and ask for it if the
    /// hub has none), the way the picker does.
    Merge(bool),
    /// The current network is (not) metered.
    Unmetered(bool),
    /// The person answered the metered prompt: `true` downloads the batch that was offered now.
    PinAnswer(bool),
    /// The network came back: reconnect now instead of at the end of the backoff.
    Reconnect,
}

/// One running sync session: the network client, its thread and the status it keeps.
pub(crate) struct Runtime {
    creds: PairedCredentials,
    stop: Arc<AtomicBool>,
    ops: Sender<UiOp>,
    snapshot: Arc<Mutex<Snapshot>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// A monotonic millisecond clock the glue's timers share (a process-wide origin).
fn mono_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

impl MobileSession {
    /// This library's pairing, if it has one.
    fn creds(&self) -> Option<PairedCredentials> {
        credentials::load(self.library.as_ref()?).ok().flatten()
    }

    /// Whether the open library is paired with a hub.
    pub(crate) fn paired_now(&self) -> bool {
        self.creds().is_some()
    }

    /// What the Sync screen shows now, without touching the session or the network.
    pub(crate) fn status_now(&self) -> crate::SyncStatus {
        let creds = self.creds();
        let running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        let snap = running.as_ref().map(|r| r.snapshot.lock().unwrap_or_else(PoisonError::into_inner).clone()).unwrap_or_default();
        crate::SyncStatus {
            paired: creds.is_some(),
            connected: snap.connected,
            offline_secs: snap.offline_since.map(|at| at.elapsed().as_secs()),
            position: snap.position,
            pending: snap.pending,
            holder: snap.holder,
            holder_is_us: snap.holder_is_us,
            read_only: snap.read_only || self.lock().is_read_only(),
            error: snap.error,
            hub: creds.as_ref().map_or_else(String::new, |c| {
                let path = if c.ws_path() == lightcraft_sync_proto::WS_PATH { String::new() } else { format!(" {}", c.ws_path()) };
                format!("{}:{}{path}", c.host, c.port)
            }),
            device: creds.as_ref().map_or_else(String::new, |c| c.device.0.clone()),
        }
    }

    /// Pair with the hub's 6-digit PIN (on a background thread: this talks over the network) and
    /// remember the credentials. Returns the verification code both screens must show.
    pub(crate) fn pair_now(&self, host: &str, port: u16, pin: &str, expected_fp: Option<&str>) -> Result<String, MobileError> {
        self.pair_trust_now(host, port, "", pin, lightcraft_sync_client::TrustMode::Pinned, expected_fp)
    }

    /// [`pair_now`](Self::pair_now) with an explicit trust mode: `WebPki` for a hub behind a
    /// reverse proxy or tunnel (the certificate is the hostname's, checked against the public
    /// roots), and the WebSocket path the proxy routes (empty for `/sync`).
    pub(crate) fn pair_trust_now(
        &self,
        host: &str,
        port: u16,
        path: &str,
        pin: &str,
        trust: lightcraft_sync_client::TrustMode,
        expected_fp: Option<&str>,
    ) -> Result<String, MobileError> {
        let dir = self.library.clone().ok_or_else(|| MobileError::Library("the demo library is not saved, so it can't be synced".into()))?;
        let path = if path.trim().is_empty() { lightcraft_sync_proto::WS_PATH } else { path.trim() };
        let (creds, code) = lightcraft_sync_client::pair_pin_trust(host, port, path, pin, trust, expected_fp, None, Some(DeviceKind::Phone))
            .map_err(|e| MobileError::Library(e.to_string()))?;
        credentials::save(&dir, &creds).map_err(MobileError::Library)?;
        Ok(code)
    }

    /// Pair from the hub's `lcsync://` link (typed or scanned on another screen): the link says
    /// where the hub is, which WebSocket path it serves and what to trust there.
    pub(crate) fn pair_link_now(&self, link: &str, name: &str) -> Result<(), MobileError> {
        let dir = self.library.clone().ok_or_else(|| MobileError::Library("the demo library is not saved, so it can't be synced".into()))?;
        let name = if name.trim().is_empty() { "Phone".to_string() } else { name.trim().to_string() };
        let creds =
            lightcraft_sync_client::pair_qr_as(link.trim(), Some(name), Some(DeviceKind::Phone)).map_err(|e| MobileError::Library(e.to_string()))?;
        credentials::save(&dir, &creds).map_err(MobileError::Library)
    }

    /// Attach the engine and start the sync thread (idempotent: already running is fine).
    pub(crate) fn start_now(&self, device_name: &str, files: &str) -> Result<(), MobileError> {
        let mut running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        if running.is_some() {
            return Ok(());
        }
        let Some(library) = self.library.clone() else {
            return Err(MobileError::Library("the demo library is not saved, so it can't be synced".into()));
        };
        let Some(creds) = self.creds() else {
            return Ok(());
        };
        let policy = if files.eq_ignore_ascii_case("full") { FilePolicy::Full } else { FilePolicy::Previews };
        let mut settings = Settings::load(&library);
        if settings.name.trim().is_empty() {
            settings.name = if device_name.trim().is_empty() { "LightCraft".into() } else { device_name.trim().to_string() };
            settings.save(&library);
        }
        let (inbox, position) = {
            let mut s = self.lock();
            let inbox = s.sync_attach(FEED_CAPACITY)?;
            // a replica until the hub's lease says otherwise: nothing local is written before that
            s.set_read_only(true);
            let hub = format!("{}:{}", creds.host, creds.port);
            if let Err(e) = s.sync_identify(&creds.device.0, &hub) {
                log::warn!("sync: cannot save the device identity: {e}");
            }
            let position = s.sync_position()?;
            let _ = s.sync_save();
            (inbox, position)
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (ops, ops_rx) = mpsc::channel();
        let snapshot = Arc::new(Mutex::new(Snapshot {
            connected: false,
            offline_since: Some(Instant::now()),
            position: position.seq,
            read_only: true,
            settings: settings.clone(),
            unmetered: true,
            foreground: true,
            ..Snapshot::default()
        }));
        let thread = spawn_thread(Threads {
            session: Arc::clone(&self.session),
            library: library.clone(),
            creds: creds.clone(),
            name: settings.name.clone(),
            policy,
            settings,
            inbox,
            position,
            stop: Arc::clone(&stop),
            ops: ops_rx,
            snapshot: Arc::clone(&snapshot),
        })?;
        *running = Some(Runtime { creds, stop, ops, snapshot, thread: Some(thread) });
        Ok(())
    }

    /// Stop the sync thread and detach the engine (the app went to the background, or unpaired).
    /// Kept as a pause for [`Self::start_now`]: the pairing and the catalog stay.
    pub(crate) fn stop_now(&self) {
        let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        runtime.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = runtime.thread {
            // the thread leaves within a tick (a scan sees the flag too)
            let _ = thread.join();
        }
        let mut s = self.lock();
        if s.sync_attached() {
            let _ = s.sync_detach();
        }
        s.set_read_only(false);
        let _ = s.sync_save();
        log::info!("sync: stopped (hub {}:{})", runtime.creds.host, runtime.creds.port);
    }

    /// The person tapped Request Edit: ask the hub for the lease.
    pub(crate) fn ask_edit_now(&self) {
        let running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runtime) = running.as_ref() {
            let _ = runtime.ops.send(UiOp::RequestEdit);
        }
    }

    /// The photos whose files this phone still has to upload (the tiles' badge).
    pub(crate) fn uploading_photos_now(&self) -> Vec<u64> {
        let running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(runtime) = running.as_ref() else { return Vec::new() };
        let pending = runtime.snapshot.lock().unwrap_or_else(PoisonError::into_inner).pending_files.clone();
        if pending.is_empty() {
            return Vec::new();
        }
        let s = self.lock();
        s.catalog
            .photos()
            .filter_map(|p| {
                let lightcraft_engine::catalog::Source::File { path } = &p.source else { return None };
                let portable = s.sync_roots().portable_path(path)?;
                pending.contains(&portable).then_some(p.id.0)
            })
            .collect()
    }

    /// The Sync page's switches, the upload backlog and the cache's size, read without the network.
    pub(crate) fn settings_now(&self) -> crate::SyncSettings {
        let Some(library) = self.library.clone() else {
            return crate::SyncSettings::default();
        };
        let running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        let snap = running.as_ref().map(|r| r.snapshot.lock().unwrap_or_else(PoisonError::into_inner).clone());
        let settings = snap.as_ref().map(|s| s.settings.clone()).unwrap_or_else(|| Settings::load(&library));
        crate::SyncSettings {
            name: settings.name,
            wifi_only: settings.wifi_only,
            background: settings.background,
            cache_cap: settings.cache_cap,
            cache_used: snap.as_ref().map_or(0, |s| s.cache_used),
            pin_picked: settings.pin_picked,
            pinned: snap.as_ref().map_or(0, |s| s.pinned),
            pinned_bytes: snap.as_ref().map_or(0, |s| s.pinned_bytes),
            pin_prompt: snap.as_ref().and_then(|s| s.pin_prompt).map(|(photos, bytes)| crate::PinPrompt { photos, bytes }),
            to_upload: snap.as_ref().map_or(0, |s| s.to_upload),
            unmetered: snap.as_ref().is_none_or(|s| s.unmetered),
            stored: running.as_ref().is_some(),
        }
    }

    /// Change a switch (or the device's name). Saved at once; the thread applies it on its next tick.
    pub(crate) fn set_settings_now(
        &self,
        name: Option<String>,
        wifi_only: Option<bool>,
        background: Option<bool>,
        cache_cap: Option<u64>,
        pin_picked: Option<bool>,
    ) -> Result<(), MobileError> {
        let Some(library) = self.library.clone() else {
            return Err(MobileError::Library("the demo library is not saved, so it can't be synced".into()));
        };
        let mut settings = Settings::load(&library);
        if settings.name.trim().is_empty() {
            settings.name = "LightCraft".into();
        }
        if let Some(name) = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
            settings.name = name;
        }
        if let Some(on) = wifi_only {
            settings.wifi_only = on;
        }
        if let Some(on) = background {
            settings.background = on;
        }
        if let Some(bytes) = cache_cap {
            settings.cache_cap = bytes.max(64 << 20);
        }
        if let Some(on) = pin_picked {
            settings.pin_picked = on;
        }
        settings.save(&library);
        if let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            runtime.snapshot.lock().unwrap_or_else(PoisonError::into_inner).settings = settings.clone();
            let _ = runtime.ops.send(UiOp::Settings(settings));
        }
        Ok(())
    }

    /// Whether photo `id`'s original is on the phone.
    pub(crate) fn photo_local_now(&self, id: u64) -> bool {
        photo_file(&self.lock(), id).is_some_and(|path| Path::new(&path).is_file())
    }

    /// The person answered the mobile-data question about the pins: download this batch now, or
    /// leave it queued for Wi-Fi.
    pub(crate) fn answer_pin_now(&self, download: bool) {
        let running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runtime) = running.as_ref() {
            let _ = runtime.ops.send(UiOp::PinAnswer(download));
        }
    }

    /// The person opened photo `id`: remember it (a fetched original is read most recently), and
    /// fetch its original when it is not on the phone. A no-op while the library is not paired.
    pub(crate) fn fetch_now(&self, id: u64) {
        let running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runtime) = running.as_ref() {
            let _ = runtime.ops.send(UiOp::Fetch(id));
        }
    }

    /// What the viewer shows about a photo's original: on the phone, being fetched, or not here.
    pub(crate) fn fetch_state_now(&self, id: u64) -> crate::PhotoFetch {
        let running = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        let snap = running.as_ref().map(|r| r.snapshot.lock().unwrap_or_else(PoisonError::into_inner).clone());
        let local = self.photo_local_now(id);
        let fetch = snap.as_ref().and_then(|s| s.fetch.get(&id).cloned()).unwrap_or_default();
        let (state, received, total) = match fetch.state {
            FetchState::Ready if local => ("local", fetch.received, fetch.total),
            FetchState::Ready => ("local", fetch.received, fetch.total),
            FetchState::Downloading => ("downloading", fetch.received, fetch.total),
            FetchState::Failed => ("failed", fetch.received, fetch.total),
            FetchState::Waiting if local => ("local", 0, 0),
            FetchState::Waiting => ("waiting", 0, fetch.total),
        };
        let (state, received, total) = if local { ("local", 0, 0) } else { (state, received, total) };
        crate::PhotoFetch { state: state.to_string(), received, total, connected: snap.as_ref().is_some_and(|s| s.connected) }
    }

    /// The app came to the front or went to the background (the lease waits for neither).
    pub(crate) fn set_foreground_now(&self, foreground: bool) {
        if let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            runtime.snapshot.lock().unwrap_or_else(PoisonError::into_inner).foreground = foreground;
            let _ = runtime.ops.send(UiOp::Foreground(foreground));
        }
    }

    /// The editor opened or closed: while it is open this device keeps the lease (it is editing).
    pub(crate) fn set_editing_now(&self, editing: bool) {
        if let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            runtime.snapshot.lock().unwrap_or_else(PoisonError::into_inner).editing = editing;
            let _ = runtime.ops.send(UiOp::Editing(editing));
        }
    }

    /// A system picker this app opened opened or closed: while it is on screen the lease is kept for
    /// the import after it, though the app is in the background.
    pub(crate) fn set_picker_now(&self, open: bool) {
        if let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = runtime.ops.send(UiOp::Picker(open));
        }
    }

    /// A merge started or ended: while it runs the lease is kept (and asked for) for its DNG's
    /// import, so the result joins the catalog and syncs like any other import.
    pub(crate) fn set_merge_now(&self, on: bool) {
        if let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = runtime.ops.send(UiOp::Merge(on));
        }
    }

    /// Connectivity came back: drop the backoff and connect now.
    pub(crate) fn nudge_now(&self) {
        if let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = runtime.ops.send(UiOp::Reconnect);
        }
    }

    /// The network callback's answer: whether the current network is unmetered (Wi-Fi).
    pub(crate) fn set_unmetered_now(&self, unmetered: bool) {
        if let Some(runtime) = self.sync.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            runtime.snapshot.lock().unwrap_or_else(PoisonError::into_inner).unmetered = unmetered;
            let _ = runtime.ops.send(UiOp::Unmetered(unmetered));
        }
    }

    /// Forget the pairing; the library stays as it is (the hub keeps its copy).
    pub(crate) fn forget_now(&self) -> Result<(), MobileError> {
        self.sync_stop();
        if let Some(lib) = &self.library {
            credentials::remove(lib).map_err(MobileError::Library)?;
        }
        Ok(())
    }
}

/// Everything the thread needs for one run (moved into it).
struct Threads {
    session: Arc<Mutex<Session>>,
    library: PathBuf,
    creds: PairedCredentials,
    name: String,
    policy: FilePolicy,
    settings: Settings,
    inbox: SyncInbox,
    position: Position,
    stop: Arc<AtomicBool>,
    ops: mpsc::Receiver<UiOp>,
    snapshot: Arc<Mutex<Snapshot>>,
}

fn spawn_thread(t: Threads) -> Result<std::thread::JoinHandle<()>, MobileError> {
    std::thread::Builder::new()
        .name("lightcraft-sync".into())
        .spawn(move || run(t))
        .map_err(|e| MobileError::Library(format!("cannot start the sync thread: {e}")))
}

/// Whether sync may give the edit lease back now: in the background with nobody editing, and not
/// while a picker this app opened is on screen (the import that follows it must be able to write)
/// nor while a merge runs (its DNG's import must too).
fn may_release(foreground: bool, editing: bool, holds: [Option<Instant>; 2], now: Instant) -> bool {
    !foreground && !editing && !holds.into_iter().any(|until| until.is_some_and(|u| now < u))
}

/// The sync thread: one loop over client events, settings and engine calls. Its branches are the
/// protocol states, kept together so the state machine reads in one place.
#[allow(clippy::cognitive_complexity)]
fn run(t: Threads) {
    let Threads { session, library, creds, name, policy, settings: initial_settings, inbox, position, stop, ops, snapshot } = t;
    let mut settings = initial_settings;
    let mut foreground = true;
    let mut editing = false;
    // a picker this app opened, and how long the lease is kept for it (bounded: a picker left behind
    // cannot pin the lease on the other devices)
    let mut picker_until: Option<Instant> = None;
    let mut merge_until: Option<Instant> = None;
    let mut unmetered = true;
    let mut client = SyncClient::start(creds.clone(), client_config(&settings.name, policy, &name, position));
    let mut glue = Glue::new();
    glue.set_device(creds.device.clone());
    glue.set_local(Local { position, acked: position, read_only: true, has_library: true });
    let roots = Roots::new(library.to_string_lossy());
    let mut cache = HashCache::load(&library);
    let mut known = Known::new();
    let mut announce = AnnounceQueue::default();
    let mut downloads: HashSet<String> = HashSet::new();
    let mut hashing: HashSet<String> = HashSet::new();
    // Removals (protocol 3): the hub's index by path, the paths already announced gone, and the
    // bytes of removed local files, which a move to a new path takes instead of downloading them.
    let mut hub_files: HashMap<String, FileRef> = HashMap::new();
    let mut gone_sent: HashSet<String> = HashSet::new();
    let mut trashed: HashMap<String, PathBuf> = HashMap::new();
    // A complete scan has run on this connection: before it nothing is downloaded, so a path this
    // device no longer has is announced gone first (the hub's index is not this device's tree).
    let mut scanned_once = false;
    let mut wants_after_scan: Vec<FileRef> = Vec::new();
    let mut next_scan = Instant::now();
    let mut scan_wanted = true;
    let mut error: Option<String> = None;
    let mut connected = false;
    let mut offline_since = Some(Instant::now());
    // Files this phone has and the hub has not been told about yet: the Sync page's count, and
    // what the lease is taken for.
    let mut upload_pending: HashSet<String> = HashSet::new();
    // The originals fetched because a photo was opened: their state, and the cache that keeps
    // the least recently opened ones within the cap.
    let mut fetch: HashMap<u64, Fetch> = HashMap::new();
    let mut open_photo: Option<u64> = None;
    let mut fetched: HashMap<String, (u64, u64)> = read_json(&library, FETCH_CACHE);
    let mut next_evict = Instant::now() + Duration::from_secs(30);
    // Picked / starred originals: downloaded on their own (Wi-Fi) or after the person's OK on
    // mobile data, and never evicted while they stay picked or rated.
    let mut pins = Pins::default();
    let mut pins_at: Option<u64> = None;
    let mut pin_started = false;
    let mut next_pin_ask = Instant::now();
    let mut pin_prompt: Option<(u32, u64)> = None;
    // the batch the person is being asked about right now (mobile data)
    let mut pin_batch: Vec<String> = Vec::new();
    let mut pin_hold: Option<String> = None;
    let mut next_release = Instant::now();
    let mut restart_client = false;
    let previews_only = policy == FilePolicy::Previews;
    for (portable, _) in fetched.clone() {
        if files::local_file(&roots, &portable).is_none_or(|p| !p.is_file()) {
            fetched.remove(&portable);
        }
    }
    // a restart keeps the grid it already downloaded (the hub is not asked for them again)
    adopt_all_previews(&library);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now = mono_ms();
        let mut actions: Vec<Action> = glue.tick(now);
        let mut fetch_wanted: Option<u64> = None;
        loop {
            match ops.try_recv() {
                Ok(UiOp::RequestEdit) => actions.extend(glue.request_edit(now)),
                Ok(UiOp::Fetch(id)) => fetch_wanted = Some(id),
                Ok(UiOp::Settings(s)) => {
                    restart_client |= s.name != settings.name;
                    settings = s;
                }
                Ok(UiOp::Foreground(on)) => foreground = on,
                Ok(UiOp::Editing(on)) => editing = on,
                Ok(UiOp::Picker(open)) => picker_until = open.then(|| Instant::now() + PICKER_HOLD),
                Ok(UiOp::Merge(on)) => merge_until = on.then(|| Instant::now() + MERGE_HOLD),
                Ok(UiOp::Unmetered(on)) => unmetered = on,
                Ok(UiOp::PinAnswer(download)) => {
                    pin_prompt = None;
                    if download {
                        // the batch the person was shown goes now
                        for portable in pin_batch.drain(..) {
                            pins.asked.insert(portable.clone());
                            pins.allowed.insert(portable);
                        }
                        log::info!("sync: {} pinned photo(s) allowed on mobile data", pins.allowed.len());
                    } else {
                        // "Wait for Wi-Fi": they stay queued (asked, so not offered again)
                        pin_batch.clear();
                    }
                }
                Ok(UiOp::Reconnect) => restart_client |= !connected,
                Err(_) => break,
            }
        }
        // files or records the hub lacks while this device holds no lease (a restart, or an idle
        // release that beat an upload): ask for it back while nobody holds it, with a backoff
        if !glue.status().holder_is_us && (!upload_pending.is_empty() || glue.local().pending() > 0) {
            glue.wants_lease(now);
        }
        if restart_client {
            // the hub learns a device's name in its Hello: a rename reconnects under the new one
            restart_client = false;
            client.shutdown();
            client = SyncClient::start(creds.clone(), client_config(&settings.name, policy, &name, glue.local().position));
            connected = false;
            downloads.clear();
        }
        let gated = settings.wifi_only && !unmetered;
        let fetch_busy = fetch.values().any(|f| matches!(f.state, FetchState::Waiting | FetchState::Downloading));
        if let Some(id) = fetch_wanted {
            open_photo = Some(id);
            // remembering it is all a local photo needs (it is the most recently opened)
            let (path, portable) = {
                let s = session.lock().unwrap_or_else(PoisonError::into_inner);
                match photo_file(&s, id) {
                    Some(path) => {
                        let portable = s.sync_roots().portable_path(&path);
                        (path, portable)
                    }
                    None => (String::new(), None),
                }
            };
            match portable {
                Some(portable) if Path::new(&path).is_file() => {
                    if !pins.held.contains_key(&portable) {
                        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        touch_fetched(&mut fetched, &portable, size);
                    }
                }
                _ => start_fetch(id, &session, &hub_files, &client, &mut fetch, &mut downloads),
            }
        }
        // files a hash check or a scan has to look at (done without the session lock)
        let mut check: Vec<(FileRef, PathBuf)> = Vec::new();
        let mut scan = None;
        // photos whose fetch was waiting for the hub's file list, started once the lock is gone
        let waiting_fetch: Vec<(u64, String, String)>;
        {
            let mut s = session.lock().unwrap_or_else(PoisonError::into_inner);
            push_feed(&mut s, &inbox, &mut glue, &client, &mut error);
            for event in client.poll_events() {
                match event {
                    Event::Connected => {}
                    Event::Disconnected(why) => {
                        connected = false;
                        offline_since = Some(Instant::now());
                        downloads.clear();
                        // nothing requested survives a lost connection: ask again when it is back
                        for f in fetch.values_mut() {
                            if f.state == FetchState::Downloading {
                                f.state = FetchState::Waiting;
                            }
                        }
                        actions.extend(glue.disconnected(why));
                    }
                    Event::Welcome { head, lease, devices } => {
                        connected = true;
                        offline_since = None;
                        error = None;
                        actions.extend(glue.connected(now, head, lease, devices));
                    }
                    Event::Records { prev, items } => actions.extend(glue.records(prev, items)),
                    Event::Snapshot { at, snap } => actions.extend(glue.snapshot(at, snap)),
                    Event::Acked(at) => {
                        if let Err(e) = s.sync_set_acked(at) {
                            error = Some(e.to_string());
                        }
                        actions.extend(glue.acked(at));
                    }
                    Event::LeaseGranted { epoch, travel, .. } => {
                        scan_wanted = true;
                        // the holder's tree decides which paths exist: scan before downloading,
                        // so a path it moved away is announced gone first
                        scanned_once = false;
                        next_scan = Instant::now();
                        actions.extend(glue.lease_granted(epoch, travel));
                    }
                    Event::LeaseDenied { holder, reason } => actions.extend(glue.lease_denied(holder, reason)),
                    Event::LeaseState(lease) => actions.extend(glue.lease_state(lease, now)),
                    Event::LeaseLost { epoch, reason } => actions.extend(glue.lease_lost(epoch, reason, now)),
                    // no hand-over dialog on the phone yet: a manual ask is refused, the hub
                    // falls back to its own decision after 10 s
                    Event::HandoverPrompt { from, from_name, auto } => {
                        actions.extend(glue.handover_prompt(from, from_name, auto, now));
                    }
                    Event::Resend { from } => actions.extend(glue.resend(from)),
                    Event::FileList(files) => {
                        // the hub's index: a path back in it is no longer gone, and no longer
                        // waiting to go up
                        for file in &files {
                            gone_sent.remove(&file.path);
                            upload_pending.remove(&file.path);
                            hub_files.insert(file.path.clone(), file.clone());
                        }
                        if scanned_once {
                            want_files(
                                files,
                                &roots,
                                &mut downloads,
                                &mut hashing,
                                &gone_sent,
                                &mut trashed,
                                &client,
                                &mut check,
                                gated || fetch_busy,
                                previews_only,
                            );
                        } else {
                            // held back until the first complete scan: a path this tree no longer
                            // has must be announced gone before anything is downloaded back to it
                            wants_after_scan.extend(files);
                        }
                    }
                    Event::FilesGone(files) => {
                        for file in &files {
                            hub_files.remove(&file.path);
                            gone_sent.remove(&file.path);
                            if is_preview(&file.path)
                                && let Some(path) = thumbs_copy(&library, &file.path)
                            {
                                let _ = std::fs::remove_file(path);
                            }
                            trash(&library, s.sync_roots(), file, &mut downloads, &mut hashing, &mut trashed);
                        }
                    }
                    Event::FileDone { hash, path } => {
                        downloads.remove(&hash);
                        // a pinned original: kept, and out of the cache's accounting
                        if let Some(portable) = pins.busy.remove(&hash) {
                            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                            let id = pins.waiting.get(&portable).copied().unwrap_or(0);
                            pins.waiting.remove(&portable);
                            fetched.remove(&portable);
                            pins.held.insert(portable.clone(), (id, size));
                            log::info!("sync: pinned {portable} ({size} bytes)");
                        }
                        // a downloaded small JPEG goes into the thumbnail cache under the same
                        // shard and name: the grid asks for exactly this key
                        if let Some(portable) = s.sync_roots().portable_path(&path.to_string_lossy()) {
                            if is_preview(&portable) {
                                adopt_preview(&library, &portable);
                            }
                            if let Some((id, _)) = fetch.iter().find(|(_, f)| f.hash == hash) {
                                let id = *id;
                                if let Some(f) = fetch.get_mut(&id) {
                                    f.state = FetchState::Ready;
                                    f.received = f.total;
                                }
                                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                                touch_fetched(&mut fetched, &portable, size);
                            }
                        }
                        if path.file_name().is_some_and(|n| n == "presets.json")
                            && let Ok(bytes) = std::fs::read(&path)
                            && let Err(e) = s.install_presets_file(&bytes)
                        {
                            error = Some(e.to_string());
                        }
                    }
                    Event::FileProgress { hash, received } => {
                        if let Some(f) = fetch.values_mut().find(|f| f.hash == hash) {
                            f.received = received;
                        }
                    }
                    Event::Error { code, message } => {
                        log::warn!("sync: {message}");
                        // a record sent from behind the hub's head: the client catches up and
                        // resends it, so it is not something the person can act on
                        if code != Some(ErrorCode::PositionMismatch) {
                            error = Some(message);
                        }
                    }
                }
            }
            // (an action may make the glue ask for another, such as the answer to a handover)
            let mut more = actions;
            while !more.is_empty() {
                more = run_actions(&mut s, &client, &mut glue, more, &library, &mut error);
            }
            refresh_local(&mut s, &mut glue);
            // a photo opened before the hub's file list named it: ask now that it does. Resolved
            // here, started after the lock is dropped: taking the session again while holding it
            // deadlocked this thread, and every viewer call waiting on the session with it.
            waiting_fetch = fetch
                .iter()
                .filter(|(_, f)| f.state == FetchState::Waiting)
                .filter_map(|(id, _)| {
                    let path = photo_file(&s, *id)?;
                    let portable = s.sync_roots().portable_path(&path)?;
                    Some((*id, path, portable))
                })
                .collect();
            // pinned originals follow the catalog: any device's flag or rating lands here as a
            // record (a position move), and this phone's own edits move it too
            if settings.pin_picked {
                let at = glue.local().position.seq;
                if pins_at != Some(at) {
                    pins_at = Some(at);
                    let targets = pin_targets(&s);
                    let backlog: u64 = targets.iter().filter(|t| !Path::new(&t.path).is_file()).map(|t| t.size).sum();
                    if !pin_started && backlog > PIN_BACKLOG_MAX {
                        // never pull gigabytes on someone's behalf: the switch stays on, nothing moves
                        pin_hold = Some(format!(
                            "{} picked or starred photos ({} GB) to keep: over the {} GB this phone pins on its own. Nothing was downloaded.",
                            targets.len(),
                            backlog / (1 << 30),
                            PIN_BACKLOG_MAX >> 30
                        ));
                        log::warn!("sync: {}", pin_hold.as_deref().unwrap_or_default());
                    } else {
                        pin_started = true;
                        pin_hold = None;
                        apply_pins(&mut pins, targets, &mut fetched);
                    }
                }
            } else if pins_at.take().is_some() || !pins.held.is_empty() || !pins.waiting.is_empty() {
                // the switch went off: everything pinned goes back to the ordinary cache
                pin_started = false;
                pin_prompt = None;
                pin_batch.clear();
                apply_pins(&mut pins, Vec::new(), &mut fetched);
            }
            // the first scan runs on every device (a replica sees its own tree before it
            // downloads); after it, only the holder scans
            if (scan_wanted || Instant::now() >= next_scan) && (!scanned_once || glue.status().holder_is_us) {
                scan_wanted = false;
                next_scan = Instant::now() + SCAN_EVERY;
                scan = Some(s.sync_roots().clone());
            }
        }
        // the lock is gone: start the fetches that were waiting for the hub's file list
        for (id, path, portable) in waiting_fetch {
            start_fetch_at(id, &path, &portable, &hub_files, &client, &mut fetch, &mut downloads);
        }
        // the pins: two at a time, and on a metered network only the photos the person let through
        if settings.pin_picked && !pins.waiting.is_empty() {
            for (portable, id) in pins.waiting.clone() {
                if pins.busy.len() >= PIN_CONCURRENCY {
                    break;
                }
                if !unmetered && !pins.allowed.contains(&portable) {
                    continue;
                }
                let Some(file) = hub_files.get(&portable).cloned() else { continue };
                if downloads.contains(&file.hash) {
                    continue;
                }
                let Some(dest) = files::local_file(&roots, &portable) else { continue };
                if let Some(parent) = dest.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                client.want_file(&file.hash, &dest);
                downloads.insert(file.hash.clone());
                pins.busy.insert(file.hash, portable.clone());
                pins.waiting.remove(&portable);
                log::info!("sync: pinning {} for photo {id}", file.path);
            }
        }
        // mobile data: one prompt for the batch that waits, at most every few minutes
        if settings.pin_picked && !unmetered && pin_prompt.is_none() {
            pin_batch = pin_ask(&pins.waiting, &pins.asked, next_pin_ask, Instant::now());
            if !pin_batch.is_empty() {
                let bytes = pin_batch.iter().map(|p| hub_files.get(p).map(|f| f.size).or_else(|| pins.sizes.get(p).copied()).unwrap_or(0)).sum();
                pin_prompt = Some((pin_batch.len() as u32, bytes));
                next_pin_ask = Instant::now() + PIN_ASK_EVERY;
                for portable in &pin_batch {
                    pins.asked.insert(portable.clone());
                }
                log::info!("sync: asking about {} pinned photo(s), {bytes} bytes, on mobile data", pin_batch.len());
            }
        }
        // a fetch that has not landed in three minutes is reported failed, and can be asked again
        for f in fetch.values_mut() {
            if f.state == FetchState::Downloading && f.since.is_some_and(|at| at.elapsed() > FETCH_TIMEOUT) {
                f.state = FetchState::Failed;
                downloads.remove(&f.hash);
            }
        }
        // the scan, its removals, the file list it held back, then the hash checks: none of it
        // holds the session lock (a big file would stall a render)
        if let Some(roots) = scan
            && !stop.load(Ordering::Relaxed)
        {
            let scanned = files::scan_batched(&library, &roots, &mut known, &mut cache, &stop, SCAN_BATCH, &mut |batch| {
                for file in &batch {
                    if !hub_files.contains_key(&file.path) {
                        upload_pending.insert(file.path.clone());
                    }
                }
                announce.add(batch);
            });
            scanned_once = true;
            if scanned.complete
                && !hub_files.is_empty()
                && glue.status().holder_is_us
                && let Some(epoch) = glue.status().epoch
            {
                // only the previews: this phone's tree is never the whole library (it keeps the
                // small JPEGs and the originals it fetched), so it must not report the rest gone
                let gone = removed(&scanned, &hub_files, &mut gone_sent, previews_only);
                if !gone.is_empty() {
                    log::info!("sync: {} preview(s) left this library; telling the hub", gone.len());
                    client.file_gone(epoch, gone);
                }
            }
            if !wants_after_scan.is_empty() {
                let files = std::mem::take(&mut wants_after_scan);
                want_files(
                    files,
                    &roots,
                    &mut downloads,
                    &mut hashing,
                    &gone_sent,
                    &mut trashed,
                    &client,
                    &mut check,
                    gated || fetch_busy,
                    previews_only,
                );
            }
        }
        for (file, path) in check {
            let matches = match files::cached_match(&cache, &path, &file) {
                Some(matches) => matches,
                None => files::sha256_file(&path).is_some_and(|h| h.eq_ignore_ascii_case(&file.hash)),
            };
            hashing.remove(&file.hash);
            if !matches && !gated && !fetch_busy {
                client.want_file(&file.hash, path);
                downloads.insert(file.hash);
            }
        }
        // the files this phone has and the hub lacks go up (Wi-Fi only, unless it is turned off)
        if !gated {
            let files = announce.ready(glue.status().holder_is_us);
            if !files.is_empty() {
                for file in &files {
                    if let Some(path) = files::local_file(&roots, &file.path) {
                        client.serve_file(&file.hash, path);
                    }
                }
                client.file_have(files.clone());
                log::info!("sync: shared {} file(s) with the other devices", files.len());
            }
        }
        // work to send with no lease to send it under: ask for it, never by hand
        let records_waiting = glue.local().pending() > 0;
        let merging = merge_until.is_some_and(|until| Instant::now() < until);
        if (records_waiting || merging || (!announce.is_empty() && !gated)) && glue.status().connected {
            glue.wants_lease(now);
        }
        // in the background with nothing to push and nobody editing: give the lease back, so the
        // other devices can edit (on screen it stays, as before, until the person leaves; a picker
        // this app opened keeps it too, for the import that follows)
        if may_release(foreground, editing, [picker_until, merge_until], Instant::now())
            && glue.status().holder_is_us
            && !fetch_busy
            && upload_pending.is_empty()
            && Instant::now() >= next_release
        {
            next_release = Instant::now() + Duration::from_secs(10);
            let stats = client.upload_stats();
            if stats.in_flight == 0 && stats.queued == 0 {
                let actions = glue.check_in(now);
                if !actions.is_empty() {
                    let mut s = session.lock().unwrap_or_else(PoisonError::into_inner);
                    run_actions(&mut s, &client, &mut glue, actions, &library, &mut error);
                }
            }
        }
        // the cache of fetched originals: the least recently opened go first, never the one on
        // screen and never while this phone has edits the hub has not acknowledged
        if Instant::now() >= next_evict {
            next_evict = Instant::now() + Duration::from_secs(30);
            if !fetch_busy && glue.local().pending() == 0 {
                let open_path = open_photo.and_then(|id| {
                    let s = session.lock().unwrap_or_else(PoisonError::into_inner);
                    let path = photo_file(&s, id)?;
                    s.sync_roots().portable_path(&path)
                });
                evict(&mut fetched, &roots, &library, settings.cache_cap, open_path.as_deref(), &upload_pending, &pins.held);
            }
            // keep the cache's bookkeeping on disk: Android kills the app without stopping the
            // thread, and a lost map counts nothing and evicts nothing
            write_json(&library, FETCH_CACHE, &fetched);
        }
        {
            let local = glue.local();
            let status = glue.status();
            let cache_used = fetched.values().map(|(size, _)| *size).sum();
            let mut snap = snapshot.lock().unwrap_or_else(PoisonError::into_inner);
            snap.connected = connected && status.connected;
            snap.offline_since = if snap.connected { None } else { offline_since };
            snap.position = local.position.seq;
            snap.pending = local.pending();
            snap.holder = status.holder_name();
            snap.holder_is_us = status.holder_is_us;
            snap.read_only = local.read_only;
            snap.error = error.clone().or_else(|| pin_hold.clone()).or_else(|| status.last_error.clone());
            snap.fetch = fetch.clone();
            snap.to_upload = upload_pending.len() as u32;
            snap.pending_files = upload_pending.clone();
            snap.cache_used = cache_used;
            snap.pinned = pins.held.len() as u32;
            snap.pinned_bytes = pins.held.values().map(|(_, size)| *size).sum();
            snap.pin_prompt = pin_prompt;
            snap.settings = settings.clone();
            snap.unmetered = unmetered;
            snap.foreground = foreground;
            snap.editing = editing;
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let transferring = !downloads.is_empty() || fetch_busy || !announce.is_empty() || !upload_pending.is_empty();
        std::thread::sleep(if foreground || transferring { TICK } else { IDLE_TICK });
    }
    cache.save();
    write_json(&library, FETCH_CACHE, &fetched);
    client.shutdown();
    log::info!("sync: thread stopped");
}

/// The client's configuration: the phone asks for the whole file index (it wants one original
/// when a photo is opened) while its policy keeps the download list to the small previews.
fn client_config(name: &str, policy: FilePolicy, fallback: &str, have: Position) -> ClientConfig {
    let name = if name.trim().is_empty() { fallback.to_string() } else { name.trim().to_string() };
    let caps = if policy == FilePolicy::Previews { vec![CAP_INDEX.to_string()] } else { Vec::new() };
    ClientConfig { name, kind: DeviceKind::Phone, files: policy, caps, have }
}

/// The photo's file on this phone, from the catalog.
fn photo_file(s: &Session, id: u64) -> Option<String> {
    match &s.catalog.photo(lightcraft_engine::catalog::PhotoId(id))?.source {
        lightcraft_engine::catalog::Source::File { path } => Some(path.clone()),
        lightcraft_engine::catalog::Source::Demo { .. } => None,
    }
}

/// Ask the hub for photo `id`'s original, once the hub's index names it. Its download jumps the
/// previews waiting behind it (they are not asked for while a fetch is in flight).
fn start_fetch(
    id: u64,
    session: &Arc<Mutex<Session>>,
    hub_files: &HashMap<String, FileRef>,
    client: &SyncClient,
    fetch: &mut HashMap<u64, Fetch>,
    downloads: &mut HashSet<String>,
) {
    let (path, portable) = {
        let s = session.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(path) = photo_file(&s, id) else { return };
        let Some(portable) = s.sync_roots().portable_path(&path) else { return };
        (path, portable)
    };
    start_fetch_at(id, &path, &portable, hub_files, client, fetch, downloads);
}

/// The fetch itself, once photo `id`'s path is known. Takes no lock, so its caller may hold the
/// session: locking it twice on one thread deadlocks, and the viewer's calls wait on that lock.
fn start_fetch_at(
    id: u64,
    path: &str,
    portable: &str,
    hub_files: &HashMap<String, FileRef>,
    client: &SyncClient,
    fetch: &mut HashMap<u64, Fetch>,
    downloads: &mut HashSet<String>,
) {
    if Path::new(path).is_file() {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        fetch.insert(id, Fetch { state: FetchState::Ready, received: size, total: size, ..Fetch::default() });
        return;
    }
    let Some(file) = hub_files.get(portable) else {
        // the hub has not listed it yet (a fresh connection): ask again when it does
        fetch.entry(id).or_default();
        return;
    };
    if let Some(existing) = fetch.get(&id)
        && existing.state == FetchState::Downloading
    {
        return;
    }
    if let Some(parent) = Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    client.want_file(&file.hash, path);
    downloads.insert(file.hash.clone());
    fetch.insert(id, Fetch { state: FetchState::Downloading, hash: file.hash.clone(), received: 0, total: file.size, since: Some(Instant::now()) });
    log::info!("sync: fetching {} for photo {id}", file.path);
}

/// Remember that a fetched original was used now (the cache evicts the least recently opened).
fn touch_fetched(fetched: &mut HashMap<String, (u64, u64)>, portable: &str, size: u64) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    fetched.insert(portable.to_string(), (size, now));
}

/// The local thumbnail cache file a preview's portable path maps to: `@LIB/Previews/ab/<32 hex>`
/// → `<library>/thumbs/ab/<32 hex>.lcthumb`, the name and shard the engine's cache looks under.
fn thumbs_copy(library: &Path, portable: &str) -> Option<PathBuf> {
    let rest = portable.strip_prefix("@LIB/Previews/")?;
    Some(library.join("thumbs").join(rest))
}

/// Put a downloaded preview where the engine's thumbnail cache finds it (a hard link: the bytes
/// are stored once; a copy when the file system refuses).
fn adopt_preview(library: &Path, portable: &str) -> bool {
    let Some(dst) = thumbs_copy(library, portable) else { return false };
    let Some(rel) = portable.strip_prefix("@LIB/") else { return false };
    link_into(&library.join(rel), &dst)
}

fn link_into(src: &Path, dst: &Path) -> bool {
    let Some(parent) = dst.parent() else { return false };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    if dst.is_file() && std::fs::metadata(dst).map(|m| m.len()).ok() == std::fs::metadata(src).map(|m| m.len()).ok() {
        return true;
    }
    let _ = std::fs::remove_file(dst);
    std::fs::hard_link(src, dst).is_ok() || std::fs::copy(src, dst).is_ok()
}

/// Every preview already on the phone, into the thumbnail cache (cheap at 2000 files; a restart
/// must not ask the hub for them again).
fn adopt_all_previews(library: &Path) {
    let Ok(shards) = std::fs::read_dir(library.join("Previews")) else { return };
    for shard in shards.flatten() {
        let Ok(files) = std::fs::read_dir(shard.path()) else { continue };
        for file in files.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            if name.ends_with(".lcthumb") {
                let portable = format!("@LIB/Previews/{}/{}", shard.file_name().to_string_lossy(), name);
                adopt_preview(library, &portable);
            }
        }
    }
}

/// Delete the least recently opened fetched originals until the cache is under `cap` (with 10 %
/// room), never the one on screen, never one waiting to go up, never a preview, and never a pinned
/// (picked or starred) original.
fn evict(
    fetched: &mut HashMap<String, (u64, u64)>,
    roots: &Roots,
    library: &Path,
    cap: u64,
    open: Option<&str>,
    upload_pending: &HashSet<String>,
    pinned: &HashMap<String, (u64, u64)>,
) {
    let mut entries: Vec<(String, u64, u64)> = fetched.iter().map(|(p, (size, at))| (p.clone(), *size, *at)).collect();
    entries.sort_by_key(|(_, _, at)| *at);
    let mut total: u64 = entries.iter().map(|(_, size, _)| *size).sum();
    let target = cap - cap / CACHE_HEADROOM;
    for (portable, size, _) in entries {
        if total <= target {
            break;
        }
        if open.is_some_and(|p| p == portable) || upload_pending.contains(&portable) || is_preview(&portable) || pinned.contains_key(&portable) {
            continue;
        }
        let Some(path) = files::local_file(roots, &portable) else {
            fetched.remove(&portable);
            total = total.saturating_sub(size);
            continue;
        };
        if std::fs::remove_file(&path).is_ok() {
            log::info!("sync: cache evicts {}", path.display());
            fetched.remove(&portable);
            total = total.saturating_sub(size);
        } else {
            fetched.remove(&portable);
        }
    }
    let _ = library;
}

fn read_json<T: serde::de::DeserializeOwned + Default>(library: &Path, name: &str) -> T {
    std::fs::read(library.join(name)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write_json<T: serde::Serialize>(library: &Path, name: &str, value: &T) {
    let path = library.join(name);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(value) {
        let _ = std::fs::write(&path, bytes);
    }
}

/// Move the journal's records to the hub while this device holds the lease.
fn push_feed(s: &mut Session, inbox: &SyncInbox, glue: &mut Glue, client: &SyncClient, error: &mut Option<String>) {
    if inbox.overflowed() {
        inbox.overflowed.store(false, Ordering::Relaxed);
        // the feed dropped records: the log is the queue, re-read it
        let from = glue.local().acked;
        push_records_since(s, glue, client, from, error);
        return;
    }
    let mut position = glue.local().position;
    let prev = position;
    let mut items: Vec<Record> = Vec::new();
    while items.len() < FEED_PER_TICK {
        let Ok((seq, line)) = inbox.records.try_recv() else { break };
        let ported = match lightcraft_catalog::to_portable_with(&line, s.sync_roots()) {
            Ok(p) => p,
            Err(e) => {
                *error = Some(e.to_string());
                continue;
            }
        };
        let record = Record { seq, line: ported.line };
        match position.advance(&record) {
            Ok(next) => position = next,
            Err(e) => {
                log::warn!("sync: feed record {seq} does not chain: {e}");
                continue;
            }
        }
        items.push(record);
    }
    if items.is_empty() {
        return;
    }
    let mut local = glue.local();
    local.position = position;
    glue.set_local(local);
    if glue.status().holder_is_us
        && let Some(epoch) = glue.status().epoch
    {
        client.push_records(epoch, prev, items);
    }
}

/// `sync_records_since` → push, or a snapshot when the log no longer holds them.
fn push_records_since(s: &mut Session, glue: &mut Glue, client: &SyncClient, from: Position, error: &mut Option<String>) {
    let Some(epoch) = glue.status().epoch.filter(|_| glue.status().holder_is_us) else { return };
    match s.sync_records_since(from.seq) {
        Ok(lightcraft_engine::replica::SyncOutgoing::Records(items)) => {
            if !items.is_empty() {
                client.push_records(epoch, from, items);
            }
        }
        Ok(lightcraft_engine::replica::SyncOutgoing::NeedsSnapshot) => seed_snapshot(s, glue, client, epoch, error),
        Err(e) => *error = Some(e.to_string()),
    }
}

/// Upload a portable snapshot (the hub is empty, or no longer holds the records we lacked).
fn seed_snapshot(s: &mut Session, glue: &mut Glue, client: &SyncClient, epoch: u64, error: &mut Option<String>) {
    match s.sync_snapshot() {
        Ok((snap, at)) => {
            client.put_snapshot(epoch, at, snap);
            let mut local = glue.local();
            local.position = at;
            local.acked = at;
            glue.set_local(local);
        }
        Err(e) => {
            *error = Some(e.to_string());
            log::warn!("sync: cannot seed the hub with a snapshot: {e}");
        }
    }
}

/// Perform the glue's actions on the engine and the client.
fn run_actions(
    s: &mut Session,
    client: &SyncClient,
    glue: &mut Glue,
    actions: Vec<Action>,
    library: &Path,
    error: &mut Option<String>,
) -> Vec<Action> {
    // (actions performed here may make the glue ask for another: keep the follow-ups)
    let mut follow = Vec::new();
    for action in actions {
        match action {
            Action::ApplyRecords(items) => match s.apply_remote(&items) {
                Ok(position) => {
                    let mut local = glue.local();
                    local.position = position;
                    local.acked = s.sync_acked();
                    glue.set_local(local);
                    follow.extend(glue.applied(position));
                }
                Err(e) => {
                    log::warn!("sync: {e}; asking for a snapshot");
                    *error = Some(e.to_string());
                    client.want_snapshot();
                }
            },
            Action::InstallSnapshot { at, snap } => match s.install_snapshot(&snap, at) {
                Ok(position) => {
                    let mut local = glue.local();
                    local.position = position;
                    local.acked = s.sync_acked();
                    local.read_only = s.is_read_only();
                    glue.set_local(local);
                }
                Err(e) => {
                    *error = Some(e.to_string());
                    log::warn!("sync: cannot install the hub's snapshot: {e}");
                }
            },
            Action::SetReadOnly(read_only) => {
                s.set_read_only(read_only);
                let mut local = glue.local();
                local.read_only = read_only;
                glue.set_local(local);
            }
            Action::WantSnapshot => client.want_snapshot(),
            Action::CatchUp => client.want_catch_up(),
            Action::SaveConflictCopy { epoch } => {
                if let Err(e) = save_conflict_copy(library, epoch) {
                    *error = Some(e);
                }
            }
            Action::ResendFrom { from } => push_records_since(s, glue, client, from, error),
            Action::SeedSnapshot => {
                if let Some(epoch) = glue.status().epoch {
                    seed_snapshot(s, glue, client, epoch, error);
                }
            }
            Action::RequestLease { travel } => client.request_lease(travel),
            Action::ReleaseLease { at } => client.release_lease(at),
            Action::AnswerHandover { to, accept } => client.answer_handover(to, accept),
            Action::ForceLease => client.force_lease(),
        }
    }
    follow
}

/// Take the engine's state into the glue (position comes from the feed and the apply paths).
fn refresh_local(s: &mut Session, glue: &mut Glue) {
    let mut local = glue.local();
    local.read_only = s.is_read_only();
    local.acked = s.sync_acked();
    local.has_library = true;
    glue.set_local(local);
}

/// Copy the catalog files aside before a resync replaces them.
fn save_conflict_copy(dir: &Path, epoch: u64) -> Result<PathBuf, String> {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let target = dir.join(".sync").join("conflicts").join(format!("{secs}-epoch{epoch}"));
    std::fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    for name in ["catalog.snap", "catalog.log", "presets.json"] {
        let from = dir.join(name);
        if from.is_file() {
            std::fs::copy(&from, target.join(name)).map_err(|e| format!("{}: {e}", from.display()))?;
        }
    }
    log::warn!("sync: unsent changes saved in {}", target.display());
    Ok(target)
}

/// Ask the hub for the files this device lacks — never for a path a removal said is gone, and a
/// new path whose bytes are in the trash takes them instead of a transfer (a move).
#[allow(clippy::too_many_arguments)]
fn want_files(
    files: Vec<FileRef>,
    roots: &Roots,
    downloads: &mut HashSet<String>,
    hashing: &mut HashSet<String>,
    gone_sent: &HashSet<String>,
    trashed: &mut HashMap<String, PathBuf>,
    client: &SyncClient,
    check: &mut Vec<(FileRef, PathBuf)>,
    blocked: bool,
    previews_only: bool,
) {
    for file in files {
        // a phone keeps the small JPEGs: an original is asked for when its photo is opened
        if previews_only && !is_preview(&file.path) {
            continue;
        }
        if downloads.contains(&file.hash) || hashing.contains(&file.hash) || gone_sent.contains(&file.path) {
            continue;
        }
        let Some(dest) = files::local_file(roots, &file.path) else { continue };
        match std::fs::metadata(&dest) {
            Ok(meta) if meta.is_file() && meta.len() == file.size => {
                hashing.insert(file.hash.clone());
                check.push((file, dest));
            }
            _ => {
                if let Some(prev) = trashed.remove(&file.hash)
                    && prev.is_file()
                    && std::fs::create_dir_all(dest.parent().unwrap_or(&dest)).is_ok()
                    && std::fs::rename(&prev, &dest).is_ok()
                {
                    continue;
                }
                if !blocked {
                    client.want_file(&file.hash, dest);
                    downloads.insert(file.hash);
                }
            }
        }
    }
}

/// Paths this device had (its own hash cache) and its tree no longer does, that the hub still has.
/// Only from a complete walk of a root that still holds most of what the hub has for it: an
/// unreadable or half-copied tree must never empty the hub's index.
fn removed(scanned: &files::Scanned, hub_files: &HashMap<String, FileRef>, gone_sent: &mut HashSet<String>, previews_only: bool) -> Vec<FileRef> {
    let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
    for path in hub_files.keys() {
        // a phone holds previews, not the originals: only they say whether its tree is intact
        if previews_only && !is_preview(path) {
            continue;
        }
        let Some(prefix) = path.split('/').next() else { continue };
        let entry = counts.entry(prefix).or_default();
        entry.0 += 1;
        entry.1 += usize::from(scanned.seen.contains(path));
    }
    let mut gone = Vec::new();
    for path in &scanned.gone {
        if gone_sent.contains(path) {
            continue;
        }
        // this phone never held the whole library: only its own small JPEGs can be gone from it
        if previews_only && !is_preview(path) {
            continue;
        }
        let Some(file) = hub_files.get(path) else { continue };
        let Some(prefix) = path.split('/').next() else { continue };
        match counts.get(prefix) {
            Some((total, hit)) if *hit > 0 && hit * 2 >= *total => {}
            _ => {
                if !gone_sent.contains(prefix) {
                    let (total, hit) = counts.get(prefix).copied().unwrap_or((0, 0));
                    log::warn!("sync: {prefix} has {hit}/{total} of the hub's files; not treating the rest as removed");
                    gone_sent.insert(prefix.to_string());
                }
                continue;
            }
        }
        gone_sent.insert(path.clone());
        gone.push(file.clone());
    }
    gone
}

/// Keep a removed path's copy under `<library>/.sync/trash/<date>/` (the scan skips `.sync`, so
/// trash never travels) and remember its bytes: when the same content appears at a new path, it is
/// renamed into place instead of downloaded again.
fn trash(
    library: &Path,
    roots: &Roots,
    file: &FileRef,
    downloads: &mut HashSet<String>,
    hashing: &mut HashSet<String>,
    trashed: &mut HashMap<String, PathBuf>,
) {
    downloads.remove(&file.hash);
    hashing.remove(&file.hash);
    let Some(dest) = files::local_file(roots, &file.path) else { return };
    if !dest.is_file() {
        return;
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let target = library.join(".sync/trash").join(day_folder(secs)).join(file.path.trim_start_matches('@'));
    if let Some(parent) = target.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    if std::fs::rename(&dest, &target).is_ok() {
        log::info!("sync: {} moved to {}", file.path, target.display());
        trashed.insert(file.hash.clone(), target);
    }
}

/// `YYYY-MM-DD` (UTC) for a unix second: the trash folder of a day.
pub(crate) fn day_folder(secs: u64) -> String {
    let z = secs / 86_400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-sync-phone-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A picker this app opened holds the lease in the background, for a while: an import on the way
    /// back must write, but one left behind hands the lease over again.
    #[test]
    fn a_picker_holds_the_lease_in_the_background_but_not_forever() {
        let now = Instant::now();
        let none = [None, None];
        assert!(!may_release(false, false, [Some(now + PICKER_HOLD), None], now), "the picker is on screen");
        assert!(!may_release(false, false, [None, Some(now + MERGE_HOLD)], now), "a merge runs");
        assert!(!may_release(true, false, none, now), "on screen it stays");
        assert!(!may_release(false, true, none, now), "the editor holds it");
        assert!(may_release(false, false, none, now), "in the background, nothing open");
        assert!(may_release(false, false, [Some(now), None], now), "a picker past its hold");
        assert!(may_release(false, false, [None, Some(now)], now), "a merge past its hold");
        assert!(may_release(false, false, [None, Some(now + MERGE_HOLD)], now + MERGE_HOLD + Duration::from_secs(1)), "expired");
    }

    #[test]
    fn a_preview_is_named_where_the_engine_thumbnail_cache_finds_it() {
        let lib = temp("preview");
        let hex = "ab0123456789abcdef0123456789abcd";
        let portable = format!("@LIB/Previews/ab/{hex}.lcthumb");
        let src = lib.join(format!("Previews/ab/{hex}.lcthumb"));
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"jpeg").unwrap();
        assert!(adopt_preview(&lib, &portable));
        let thumbs = lib.join(format!("thumbs/ab/{hex}.lcthumb"));
        assert_eq!(std::fs::read(&thumbs).unwrap(), b"jpeg");
        // twice is fine (the restart pass runs over everything)
        assert!(adopt_preview(&lib, &portable));
        // an original is not a preview
        assert!(!adopt_preview(&lib, "@LIB/Originals/2026/a.NEF"));
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn the_fetch_cache_evicts_the_least_recently_opened_and_never_the_photo_on_screen() {
        let lib = temp("evict");
        let roots = Roots::new(lib.to_string_lossy());
        let mut cache = HashMap::new();
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            let path = lib.join(format!("Originals/{name}.NEF"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; 100]).unwrap();
            cache.insert(format!("@LIB/Originals/{name}.NEF"), (100u64, i as u64));
        }
        // the cap is 250 bytes: 300 must go down to 200 (10 % of headroom), the oldest first
        evict(&mut cache, &roots, &lib, 250, None, &HashSet::new(), &HashMap::new());
        assert!(!lib.join("Originals/a.NEF").exists(), "the oldest went");
        assert!(lib.join("Originals/b.NEF").exists());
        assert!(lib.join("Originals/c.NEF").exists());
        assert_eq!(cache.len(), 2);
        // the one on screen is never evicted, however old
        let mut cache = HashMap::new();
        cache.insert("@LIB/Originals/a.NEF".into(), (100u64, 0));
        cache.insert("@LIB/Originals/b.NEF".into(), (100, 1));
        std::fs::write(lib.join("Originals/b.NEF"), vec![0u8; 100]).unwrap();
        evict(&mut cache, &roots, &lib, 150, Some("@LIB/Originals/b.NEF"), &HashSet::new(), &HashMap::new());
        assert!(lib.join("Originals/b.NEF").exists(), "the open photo stays");
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn the_viewers_fetch_calls_never_wait_on_the_sync_thread() {
        // A previews phone whose photo is not here, with the hub refusing connections: the fetch
        // waits for the hub's file list. That is the state in which the worker once took the
        // session lock twice on one thread — deadlocked, every viewer call waiting with it.
        let lib = temp("fetch-offline");
        let s = MobileSession::open(lib.to_string_lossy().to_string(), true).unwrap();
        let demo = s.photos().first().expect("the demo library has photos").id;
        let jpeg = s.export(demo, r#"{"format": "jpeg", "longEdge": 48}"#.into()).unwrap();
        let file = lib.join("incoming.jpg");
        std::fs::write(&file, &jpeg.bytes).unwrap();
        let photo = s.import(vec![file.to_string_lossy().to_string()], true, false).unwrap().imported[0];
        // the catalog names it, the phone does not have it (a fetched original, evicted)
        let path = match &s.lock().catalog.photo(lightcraft_catalog::PhotoId(photo)).unwrap().source {
            lightcraft_catalog::Source::File { path } => PathBuf::from(path),
            other => panic!("{other:?}"),
        };
        std::fs::remove_file(&path).unwrap();
        let creds = PairedCredentials {
            host: "127.0.0.1".into(),
            port: 1, // nothing listens there: connection refused, as a hub that is away
            path: String::new(),
            trust: lightcraft_sync_client::TrustMode::Pinned,
            fingerprint: "00".repeat(32),
            device: lightcraft_sync_proto::DeviceId("test-phone".into()),
            secret: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        };
        credentials::save(&lib, &creds).unwrap();
        s.sync_start("test-phone".into(), "previews".into()).unwrap();
        s.sync_fetch_photo(photo);
        // the worker reaches the waiting state on its own (it retries every tick)
        std::thread::sleep(Duration::from_millis(800));
        // on another thread, so a call that blocks fails the test instead of hanging it
        let (tx, rx) = std::sync::mpsc::channel();
        let viewer = s.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            for _ in 0..20 {
                let _ = viewer.sync_photo_local(photo);
                viewer.sync_fetch_photo(photo);
                let _ = viewer.sync_photo_fetch(photo);
            }
            let _ = tx.send(started.elapsed());
        });
        let took = rx.recv_timeout(Duration::from_secs(5)).expect("a viewer call blocked on the sync thread");
        assert!(took < Duration::from_millis(100), "the viewer's calls took {took:?}");
        s.sync_stop();
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn the_phone_only_announces_its_own_previews_gone() {
        // this phone's tree is never the whole library: a fetched original it evicted, or one the
        // holder deleted, must not be reported as removed by it
        let mut seen = HashSet::new();
        for n in ["01", "02", "03"] {
            seen.insert(format!("@LIB/Previews/ab/{n}.lcthumb"));
        }
        let scanned = files::Scanned { seen, gone: vec!["@LIB/Originals/2026/a.NEF".into(), "@LIB/Previews/ab/00.lcthumb".into()], complete: true };
        let mut hub = HashMap::new();
        for path in [
            "@LIB/Originals/2026/a.NEF",
            "@LIB/Previews/ab/00.lcthumb",
            "@LIB/Previews/ab/01.lcthumb",
            "@LIB/Previews/ab/02.lcthumb",
            "@LIB/Previews/ab/03.lcthumb",
        ] {
            hub.insert(path.to_string(), FileRef { path: path.into(), hash: "ab".repeat(32), size: 4 });
        }
        let mut sent = HashSet::new();
        let gone = removed(&scanned, &hub, &mut sent, true);
        assert_eq!(gone.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["@LIB/Previews/ab/00.lcthumb"]);
        // a desktop (no restriction) reports both
        let mut sent = HashSet::new();
        assert_eq!(removed(&scanned, &hub, &mut sent, false).len(), 2);
    }
}
