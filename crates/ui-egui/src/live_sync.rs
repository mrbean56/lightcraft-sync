//! Live sync in the desktop app: the paired library's client thread, its record feed, and what the
//! person sees (the read-only banner, the handover prompt, the Sync panel's pairing and roots).
//!
//! The decisions live in `lightcraft_sync_glue::Glue` (tested without a UI or a socket); this
//! module performs the engine calls those decisions ask for, forwards the journal's feed while the
//! lease is held, and drains the client's events once a frame, next to `drain_control`.
//!
//! A library is paired when `<library>/.sync/credentials.json` exists: with no such file the
//! engine's sync hooks are never attached and nothing here runs.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};

use lightcraft_sync_client::{ClientConfig, Event, PairedCredentials, SyncClient, TrustMode, pair_pin_trust, pair_qr_as};
use lightcraft_sync_glue::credentials;
use lightcraft_sync_glue::files::{self, Known};
use lightcraft_sync_glue::{Action, AnnounceQueue, Glue, Local};
use lightcraft_sync_proto::WS_PATH;
use lightcraft_sync_proto::{DeviceKind, FilePolicy, FileRef, Position, Record};

use crate::state::Dialog;
use crate::{LightcraftApp, i18n};

/// Records moved from the feed to the socket in one frame: a big import must not stall a frame.
const FEED_PER_FRAME: usize = 256;
/// How often a holder looks for new or changed files to announce.
const SCAN_EVERY_MS: u64 = 10_000;
/// Files announced per `FileHave` while a scan runs.
const SCAN_BATCH: usize = 50;

type PairOutcome = Result<(PairedCredentials, Option<String>), String>;

enum Job {
    Hash {
        file: FileRef,
        path: PathBuf,
    },
    /// Give a second hub path the bytes this device already has under another one (a copy, checked
    /// against the hash): the hub lists two paths for one blob, and both must exist here.
    Copy {
        file: FileRef,
        from: PathBuf,
        to: PathBuf,
    },
    /// A scan is waiting on the scan channel: stop blocking in `recv` and take it. Without this a
    /// hub with no files (so no hash job ever) left a cold seed's only scan unread for ever.
    Wake,
}

/// A scan has its own queue: a restart must hash its library again, not wait behind the hash checks
/// the hub's whole file list asked for (1812 files, 33 GB on the copy test, before the first
/// announcement — and thrown away by the next restart).
struct ScanJob {
    root: PathBuf,
    roots: lightcraft_catalog::Roots,
}

enum Done {
    Hash {
        file: FileRef,
        path: PathBuf,
        matches: bool,
    },
    Copy {
        file: FileRef,
        to: PathBuf,
        ok: bool,
    },
    Scan(Vec<FileRef>),
    /// The walk ended: every path it saw, for the holder to compare with the hub's index.
    Scanned(files::Scanned),
}

/// The file work runs on its own thread: hashing a library never blocks a frame.
struct Worker {
    tx: Sender<Job>,
    scan: Sender<ScanJob>,
    rx: Receiver<Done>,
    cancel: Arc<AtomicBool>,
    /// A scan is running (a first pass over a big library takes minutes): no new one is queued.
    scanning: Arc<AtomicBool>,
}

impl Worker {
    fn start(root: PathBuf) -> Option<Worker> {
        let (tx, jobs) = std::sync::mpsc::channel::<Job>();
        let (scan, scans) = std::sync::mpsc::channel::<ScanJob>();
        let (done, rx) = std::sync::mpsc::channel::<Done>();
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&cancel);
        let scanning = Arc::new(AtomicBool::new(false));
        let busy = Arc::clone(&scanning);
        std::thread::Builder::new()
            .name("lightcraft-sync-files".into())
            .spawn(move || {
                let mut known = Known::new();
                let mut cache = files::HashCache::load(&root);
                loop {
                    // a scan goes first: at most one hash check waits for it
                    if let Ok(job) = scans.try_recv() {
                        let scanned = files::scan_batched(&job.root, &job.roots, &mut known, &mut cache, &stopped, SCAN_BATCH, &mut |batch| {
                            let _ = done.send(Done::Scan(batch));
                        });
                        let _ = done.send(Done::Scanned(scanned));
                        busy.store(false, Ordering::Relaxed);
                        continue;
                    }
                    let Ok(job) = jobs.recv() else { break };
                    match job {
                        Job::Copy { file, from, to } => {
                            let ok = files::copy_verified(&from, &to, &file.hash);
                            if ok && let Ok(meta) = std::fs::metadata(&to) {
                                // the copy is the content under its own path: the next scan hashes
                                // nothing, and a removal of it is still noticed
                                let mtime =
                                    meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                                cache.put(file.path.clone(), meta.len(), mtime, file.hash.clone());
                            }
                            let _ = done.send(Done::Copy { file, to, ok });
                        }
                        Job::Hash { file, path } => {
                            // the cache usually knows the answer already (a seeded library): only a file it
                            // has never seen is read again
                            let matches = match files::cached_match(&cache, &path, &file) {
                                Some(matches) => matches,
                                None => files::sha256_file(&path).is_some_and(|h| h.eq_ignore_ascii_case(&file.hash)),
                            };
                            let _ = done.send(Done::Hash { file, path, matches });
                        }
                        Job::Wake => {}
                    }
                }
            })
            .ok()
            .map(|_| Worker { tx, scan, rx, cancel, scanning })
    }

    fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Queue a scan and wake the thread: it may be blocked in `recv` on the (empty) hash channel.
    /// The scan goes first so the wake never overtakes it.
    fn request_scan(&self, job: ScanJob) -> bool {
        if self.scan.send(job).is_err() {
            return false;
        }
        self.tx.send(Job::Wake).is_ok()
    }
}

/// Everything the app needs for the open paired library.
pub struct LiveSync {
    glue: Glue,
    client: Option<SyncClient>,
    inbox: Option<lightcraft_engine::replica::SyncInbox>,
    worker: Option<Worker>,
    /// The library the client was started for.
    library: Option<PathBuf>,
    pub creds: Option<PairedCredentials>,
    pub device_name: String,
    pub pair_rx: Option<Receiver<PairOutcome>>,
    pub pair_busy: bool,
    /// The verification code PIN pairing showed (both screens must agree).
    pub pair_code: Option<String>,
    pub error: Option<String>,
    /// Roots text being edited in the Sync panel (`NAME=/path` lines).
    pub roots_text: String,
    /// Hashes whose download was asked for (not asked again until it lands).
    downloads: HashSet<String>,
    /// Hashes being checked against a local file.
    hashing: HashSet<String>,
    /// Files a scan hashed that the hub has not heard about yet (this device was read-only).
    announce: AnnounceQueue,
    /// The hub's file index, by path, as it last told us: the lease holder compares it with a scan
    /// to find the paths it removed (a move leaves the old path behind for ever otherwise, and the
    /// move is then re-downloaded to the old path as a duplicate).
    hub_files: std::collections::HashMap<String, FileRef>,
    /// Paths already announced gone on this connection: the hub answers with its own `FilesGone`,
    /// and repeating 177 paths every scan until then is waste.
    gone_sent: HashSet<String>,
    /// Removed local files, by content hash: a new path with the same content takes its bytes
    /// instead of downloading them again (a move inside the library costs no transfer).
    trashed: std::collections::HashMap<String, PathBuf>,
    /// Content this device already has, by hash: a hub path with the same bytes becomes a copy of
    /// the local file instead of a transfer (the hub indexes paths, not blobs).
    have: std::collections::HashMap<String, PathBuf>,
    /// Destinations waiting for content already on its way (another path of the same blob): they
    /// are copied from it once it lands instead of being asked for twice.
    waiting: std::collections::HashMap<String, Vec<(FileRef, PathBuf)>>,
    /// The lease epoch removals are announced under.
    epoch: u64,
    /// A complete scan has finished on this connection: before it, the holder does not download
    /// (its file list is held in `wants_after_scan`) so it cannot pull back a path its own tree no
    /// longer has — the 177 duplicates came back exactly that way on the real library.
    scanned_once: bool,
    /// Files the hub listed while the holder was waiting for its first scan.
    wants_after_scan: Vec<FileRef>,
    next_scan_ms: u64,
    scan_wanted: bool,
    /// An import or merge was running last frame: its files are announced when it ends.
    busy_was: bool,
    /// `Previews/` generation: photo id → the key its small JPEG is named under (device-local,
    /// `.sync/previews.json`), so an edit's new one replaces the old file instead of piling up.
    previews: std::collections::HashMap<u64, String>,
    /// Photos a record just pushed edited: their preview is made again, from the thumbnail cache.
    preview_dirty: std::collections::HashSet<u64>,
    /// Where the pass that fills in missing previews has got to, and when the next one starts.
    preview_cursor: usize,
    preview_next_ms: u64,
    /// The `.sync/conflicts/<ts>-epochN/` copy the last resync set aside, while it has not been
    /// re-applied: the banner names it and `sync.reapplyConflicts` replays its records.
    pub conflict: Option<PathBuf>,
}

impl Default for LiveSync {
    fn default() -> Self {
        Self::new()
    }
}

/// `YYYY-MM-DD` (UTC) for a unix second: the trash folder of a day, without a date crate here.
fn day_folder(secs: u64) -> String {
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

/// Where a photo's small JPEG for the other devices lives: `Previews/<2 hex>/<32 hex>.lcthumb`,
/// the shard and name shape of the device-local thumbnail cache (a phone copies it in as it is).
fn preview_path(lib: &Path, hex: &str) -> PathBuf {
    lib.join("Previews").join(&hex[..2]).join(format!("{hex}.lcthumb"))
}

/// The photo id → preview key map, from the library's device-local `.sync/previews.json`.
fn previews_load(dir: &Path) -> std::collections::HashMap<u64, String> {
    std::fs::read(dir.join(".sync/previews.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

impl LiveSync {
    pub fn new() -> LiveSync {
        LiveSync {
            glue: Glue::new(),
            client: None,
            inbox: None,
            worker: None,
            library: None,
            creds: None,
            device_name: hostname(),
            pair_rx: None,
            pair_busy: false,
            pair_code: None,
            error: None,
            roots_text: String::new(),
            downloads: HashSet::new(),
            hashing: HashSet::new(),
            announce: AnnounceQueue::default(),
            hub_files: std::collections::HashMap::new(),
            gone_sent: HashSet::new(),
            trashed: std::collections::HashMap::new(),
            have: std::collections::HashMap::new(),
            waiting: std::collections::HashMap::new(),
            epoch: 0,
            scanned_once: false,
            wants_after_scan: Vec::new(),
            next_scan_ms: 0,
            scan_wanted: false,
            busy_was: false,
            previews: std::collections::HashMap::new(),
            preview_dirty: std::collections::HashSet::new(),
            preview_cursor: 0,
            preview_next_ms: 0,
            conflict: None,
        }
    }

    pub fn status(&self) -> &lightcraft_sync_glue::Status {
        self.glue.status()
    }

    pub fn local(&self) -> Local {
        self.glue.local()
    }

    /// The open library is paired (the client runs).
    pub fn running(&self) -> bool {
        self.client.is_some()
    }

    pub fn paired(&self) -> bool {
        self.creds.is_some()
    }

    /// What the engine says now, without re-reading the log: the position comes from the feed and
    /// the apply/install paths (syncing the position every frame would read `catalog.log` per
    /// frame), the acknowledgement from the state file's in-memory copy.
    fn refresh_local(&mut self, app: &mut LightcraftApp) {
        let mut local = self.glue.local();
        local.read_only = app.session.is_read_only();
        local.has_library = self.library.is_some();
        local.acked = app.session.sync_acked();
        self.glue.set_local(local);
    }

    /// Stop the session, giving the lease back first: a quit that kept it makes the next device
    /// wait for the whole TTL (`app.quit` closed the socket and the hub saw the lease expire 27 s
    /// later; the phone stayed read-only in between).
    pub(crate) fn stop(&mut self, app: &mut LightcraftApp) {
        if let Some(client) = self.client.as_ref()
            && self.glue.status().holder_is_us
        {
            client.release_lease(app.session.sync_position().unwrap_or_default());
        }
        if let Some(client) = self.client.take() {
            client.shutdown();
        }
        self.inbox = None;
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
        }
        if app.session.sync_attached() {
            let _ = app.session.sync_detach();
        }
        self.creds = None;
        self.library = None;
        self.glue = Glue::new();
        self.glue.set_device(lightcraft_sync_proto::DeviceId(String::new()));
        self.downloads.clear();
        self.hashing.clear();
        self.announce = AnnounceQueue::default();
        self.hub_files.clear();
        self.gone_sent.clear();
        self.trashed.clear();
        self.have.clear();
        self.waiting.clear();
        self.scanned_once = false;
        self.wants_after_scan.clear();
        self.conflict = None;
    }

    /// Start (or keep) the client for the open library. Returns a toast to show.
    fn start(&mut self, app: &mut LightcraftApp, dir: &Path) -> Option<String> {
        let creds = match credentials::load(dir) {
            Ok(Some(c)) => c,
            Ok(None) => return None,
            Err(e) => {
                self.error = Some(e);
                return None;
            }
        };
        let inbox = match app.session.sync_attach(4096) {
            Ok(inbox) => inbox,
            Err(e) => {
                self.error = Some(e.to_string());
                return None;
            }
        };
        let position = app.session.sync_position().unwrap_or_default();
        let acked = app.session.sync_acked();
        self.glue.set_device(creds.device.clone());
        self.glue.set_local(Local { position, acked, read_only: app.session.is_read_only(), has_library: true });
        let hub = format!("{}:{}", creds.host, creds.port);
        let _ = app.session.sync_identify(&creds.device.0, &hub);
        self.creds = Some(creds.clone());
        let cfg =
            ClientConfig { name: self.device_name.clone(), kind: DeviceKind::Desktop, files: FilePolicy::Full, caps: Vec::new(), have: position };
        self.client = Some(SyncClient::start(creds, cfg));
        self.inbox = Some(inbox);
        self.worker = Worker::start(dir.to_path_buf());
        if self.worker.is_none() {
            log::warn!("sync: cannot start the file worker: this library will never be scanned");
        }
        self.next_scan_ms = 0;
        self.previews = previews_load(dir);
        self.preview_dirty.clear();
        self.preview_cursor = 0;
        self.preview_next_ms = 0;
        self.conflict = newest_conflict(dir);
        self.error = None;
        None
    }

    fn poll_pair(&mut self, app: &mut LightcraftApp) -> Option<String> {
        let outcome = self.pair_rx.as_ref()?.try_recv().ok()?;
        self.pair_rx = None;
        self.pair_busy = false;
        match outcome {
            Ok((creds, code)) => {
                let Some(dir) = self.library.clone() else {
                    self.error = Some(i18n::tr("Open the library before pairing it").to_string());
                    return None;
                };
                if let Err(e) = credentials::save(&dir, &creds) {
                    self.error = Some(e);
                    return None;
                }
                self.pair_code = code;
                // start at once: the dialog shows the status of the live session
                self.stop(app);
                self.library = Some(dir.clone());
                self.start(app, &dir);
                Some(i18n::tr("Paired with the hub").to_string())
            }
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }

    /// Once a frame, next to `drain_control`: forward the feed, drain the client's events, do the
    /// file work, and show a toast for what the person must know.
    pub fn tick(app: &mut LightcraftApp, ctx: &egui::Context) {
        let mut ls = std::mem::take(&mut app.live_sync);
        let mut toasts = Vec::new();
        if let Some(t) = ls.poll_pair(app) {
            toasts.push(t);
        }
        // (a library switch, a close, or an unpaired library: stop and start over)
        let current = app.session.library.as_ref().filter(|l| l.on_disk).map(|l| l.dir.clone());
        if current != ls.library {
            ls.stop(app);
            ls.library = current.clone();
            if let Some(dir) = current
                && let Some(t) = ls.start(app, &dir)
            {
                toasts.push(t);
            }
        }
        ls.refresh_local(app);
        let now = crate::monotonic_ms() as u64;
        toasts.extend(ls.answer_timers(app, now));
        ls.push_feed(app);
        toasts.extend(ls.drive(app, now));
        ls.file_work(app);
        toasts.extend(ls.scan_holder(app, now));
        ls.previews_tick(app, now);
        // hashed files (or records) with no lease to send them under: ask for it, never by hand
        if (!ls.announce.is_empty() || ls.glue.local().pending() > 0) && ls.glue.status().connected {
            ls.glue.wants_lease(now);
        }
        let busy = app.import.is_some() || app.merge.busy();
        if ls.busy_was && !busy {
            // an import or merge just ended: its files are announced now, not in ten seconds
            ls.scan_wanted = true;
            ls.next_scan_ms = 0;
        }
        ls.busy_was = busy;
        let running = ls.running();
        app.live_sync = ls;
        for text in toasts {
            app.toast_for(ctx, text, 4.0);
        }
        if running {
            // pending counts and "as of" times change without a click
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    /// Move the journal's records to the hub while this device holds the lease.
    fn push_feed(&mut self, app: &mut LightcraftApp) {
        let (Some(inbox), Some(_client)) = (self.inbox.as_ref(), self.client.as_ref()) else { return };
        if inbox.overflowed() {
            inbox.overflowed.store(false, Ordering::Relaxed);
            // the feed dropped records: the log is the queue, re-read it
            let from = self.glue.local().acked;
            self.push_records_since(app, from);
            return;
        }
        let roots = app.session.sync_roots().clone();
        let mut position = self.glue.local().position;
        let prev = position;
        let mut items: Vec<Record> = Vec::new();
        let mut dropped = 0usize;
        while items.len() < FEED_PER_FRAME {
            let Ok((seq, line)) = inbox.records.try_recv() else { break };
            let ported = match lightcraft_catalog::to_portable_with(&line, &roots) {
                Ok(p) => p,
                Err(e) => {
                    self.error = Some(e.to_string());
                    dropped += 1;
                    continue;
                }
            };
            let record = Record { seq, line: ported.line };
            match position.advance(&record) {
                Ok(next) => position = next,
                Err(e) => {
                    log::warn!("sync: feed record {seq} does not chain: {e}");
                    dropped += 1;
                    continue;
                }
            }
            items.push(record);
        }
        if items.is_empty() && dropped == 0 {
            return;
        }
        // an edited photo's small JPEG is made again from the cache the edit filled
        for record in &items {
            self.mark_edited(&record.line);
        }
        let mut local = self.glue.local();
        local.position = position;
        self.glue.set_local(local);
        let status = self.glue.status();
        if !status.holder_is_us {
            // not ours to send: the hub gets these from the holder (this device goes read-only
            // once it learns the lease; the records stay in the log and are the conflict copy)
            return;
        }
        if let (Some(epoch), Some(client)) = (status.epoch, self.client.as_ref())
            && !items.is_empty()
        {
            client.push_records(epoch, prev, items);
        }
    }

    /// `sync_records_since` → push, or a snapshot when the log no longer holds them.
    fn push_records_since(&mut self, app: &mut LightcraftApp, from: Position) {
        let Some(client) = self.client.as_ref() else { return };
        let Some(epoch) = self.glue.status().epoch.filter(|_| self.glue.status().holder_is_us) else { return };
        match app.session.sync_records_since(from.seq) {
            Ok(lightcraft_engine::replica::SyncOutgoing::Records(items)) => {
                if !items.is_empty() {
                    client.push_records(epoch, from, items);
                }
            }
            Ok(lightcraft_engine::replica::SyncOutgoing::NeedsSnapshot) => self.seed_snapshot(app, epoch),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Upload a portable snapshot (the hub is empty, or no longer holds the records we lacked).
    fn seed_snapshot(&mut self, app: &mut LightcraftApp, epoch: u64) {
        match app.session.sync_snapshot() {
            Ok((snap, at)) => {
                if let Some(client) = self.client.as_ref() {
                    // TODO(sync-hub): SnapshotPut exists now; the hub replaces its snapshot and
                    // re-bases every device from its next broadcast.
                    client.put_snapshot(epoch, at, snap);
                }
                let mut local = self.glue.local();
                local.position = at;
                local.acked = at;
                self.glue.set_local(local);
            }
            Err(e) => {
                self.error = Some(e.to_string());
                log::warn!("sync: cannot seed the hub with a snapshot: {e}");
            }
        }
    }

    fn answer_timers(&mut self, app: &mut LightcraftApp, now_ms: u64) -> Vec<String> {
        let actions = self.glue.tick(now_ms);
        self.run(app, actions)
    }

    /// Drain the client's events and perform what the glue decides.
    fn drive(&mut self, app: &mut LightcraftApp, now_ms: u64) -> Vec<String> {
        let Some(client) = self.client.as_ref() else { return Vec::new() };
        let events = client.poll_events();
        if events.is_empty() {
            return Vec::new();
        }
        let mut actions: Vec<Action> = Vec::new();
        let mut toasts = Vec::new();
        for event in events {
            match event {
                Event::Connected => {}
                Event::Disconnected(why) => {
                    actions.extend(self.glue.disconnected(why));
                }
                Event::Welcome { head, lease, devices } => {
                    actions.extend(self.glue.connected(now_ms, head, lease, devices));
                }
                Event::Records { prev, items } => actions.extend(self.glue.records(prev, items)),
                Event::Snapshot { at, snap } => actions.extend(self.glue.snapshot(at, snap)),
                Event::Acked(at) => {
                    if let Err(e) = app.session.sync_set_acked(at) {
                        self.error = Some(e.to_string());
                    }
                    actions.extend(self.glue.acked(at));
                }
                Event::LeaseGranted { epoch, travel, .. } => {
                    self.scan_wanted = true;
                    self.epoch = epoch;
                    // the holder's tree is authoritative for paths: until it has scanned once,
                    // downloads wait, so a path it moved away is announced gone first
                    self.scanned_once = false;
                    actions.extend(self.glue.lease_granted(epoch, travel));
                }
                Event::LeaseDenied { holder, reason } => {
                    let holder_name = holder.as_ref().map(|l| l.holder_name.clone()).unwrap_or_default();
                    actions.extend(self.glue.lease_denied(holder, reason.clone()));
                    if !holder_name.is_empty() {
                        toasts.push(i18n::tr_format!("{name} is editing; asked to hand over", name = holder_name));
                    }
                }
                Event::LeaseState(lease) => {
                    if let Some(l) = lease.as_ref() {
                        self.epoch = l.epoch;
                    }
                    actions.extend(self.glue.lease_state(lease, now_ms));
                }
                Event::LeaseLost { epoch, reason } => {
                    actions.extend(self.glue.lease_lost(epoch, reason, now_ms));
                }
                Event::HandoverPrompt { from, from_name, auto } => {
                    if auto {
                        toasts.push(i18n::tr_format!("Handing editing over to {name}", name = from_name.clone()));
                    }
                    actions.extend(self.glue.handover_prompt(from, from_name, auto, now_ms));
                }
                Event::Resend { from } => actions.extend(self.glue.resend(from)),
                Event::FileList(files) => {
                    // the hub's index: a path back in it is no longer gone (a file restored where
                    // it was, or a move that was undone)
                    for file in &files {
                        self.gone_sent.remove(&file.path);
                        self.hub_files.insert(file.path.clone(), file.clone());
                    }
                    self.wanted_files(app, files);
                }
                Event::FilesGone(files) => {
                    for file in &files {
                        self.hub_files.remove(&file.path);
                        self.gone_sent.remove(&file.path);
                        self.trash(app, file);
                    }
                }
                Event::FileDone { hash, path } => self.file_done(app, &hash, &path),
                Event::FileProgress { .. } => {}
                Event::Error { message, .. } => {
                    log::warn!("sync: {message}");
                    self.error = Some(message);
                }
            }
        }
        toasts.extend(self.run(app, actions));
        toasts
    }

    /// Perform the glue's actions on the engine and the client.
    fn run(&mut self, app: &mut LightcraftApp, actions: Vec<Action>) -> Vec<String> {
        let mut toasts = Vec::new();
        for action in actions {
            match action {
                Action::ApplyRecords(items) => match app.session.apply_remote(&items) {
                    Ok(position) => {
                        let mut local = self.glue.local();
                        local.position = position;
                        local.acked = app.session.sync_acked();
                        self.glue.set_local(local);
                        self.glue.applied(position);
                    }
                    Err(e) => {
                        log::warn!("sync: {e}; asking for a snapshot");
                        self.error = Some(e.to_string());
                        if let Some(client) = self.client.as_ref() {
                            client.want_snapshot();
                        }
                    }
                },
                Action::InstallSnapshot { at, snap } => match app.session.install_snapshot(&snap, at) {
                    Ok(position) => {
                        let mut local = Local { position, acked: position, read_only: app.session.is_read_only(), has_library: true };
                        local.acked = app.session.sync_acked();
                        self.glue.set_local(local);
                    }
                    Err(e) => {
                        self.error = Some(e.to_string());
                        log::warn!("sync: cannot install the hub's snapshot: {e}");
                    }
                },
                Action::SetReadOnly(read_only) => {
                    app.session.set_read_only(read_only);
                    let mut local = self.glue.local();
                    local.read_only = read_only;
                    self.glue.set_local(local);
                }
                Action::WantSnapshot => {
                    if let Some(client) = self.client.as_ref() {
                        client.want_snapshot();
                    }
                }
                Action::CatchUp => {
                    if let Some(client) = self.client.as_ref() {
                        client.want_catch_up();
                    }
                }
                Action::SaveConflictCopy { epoch } => {
                    if let Some(dir) = self.library.clone() {
                        // the log's writer thread may still hold the last records the copy needs
                        let _ = app.session.flush_log();
                        let local = self.glue.local();
                        let head = self.glue.status().hub_head;
                        match save_conflict_copy(&dir, epoch, local.acked.seq, local.position.seq, head.seq) {
                            Ok(path) => self.conflict = Some(path),
                            Err(e) => self.error = Some(e),
                        }
                    }
                }
                Action::ResendFrom { from } => self.push_records_since(app, from),
                Action::SeedSnapshot => {
                    if let Some(epoch) = self.glue.status().epoch {
                        self.seed_snapshot(app, epoch);
                    }
                }
                Action::RequestLease { travel } => {
                    if let Some(client) = self.client.as_ref() {
                        client.request_lease(travel);
                    }
                    toasts.push(if travel {
                        i18n::tr("Taking the library offline").to_string()
                    } else {
                        i18n::tr("Asked for the edit lease").to_string()
                    });
                }
                Action::ReleaseLease { at } => {
                    if let Some(client) = self.client.as_ref() {
                        client.release_lease(at);
                    }
                }
                Action::AnswerHandover { to, accept } => {
                    if let Some(client) = self.client.as_ref() {
                        client.answer_handover(to, accept);
                    }
                    if accept {
                        toasts.push(i18n::tr("Handed editing over").to_string());
                    }
                }
                Action::ForceLease => {
                    if let Some(client) = self.client.as_ref() {
                        client.force_lease();
                    }
                }
            }
        }
        toasts
    }

    /// A file list from the hub: download what this device lacks (root known, hash different).
    fn wanted_files(&mut self, app: &mut LightcraftApp, files: Vec<FileRef>) {
        if !self.scanned_once || self.glue.waiting_for_lease() {
            // One complete scan first, and no fetch while this device's own lease request is in
            // flight: a path this device no longer has must be announced gone before anything is
            // downloaded back to it (the hub's index is not the tree, and the 177 duplicates came
            // back exactly this way on the real library). A fresh replica's tree is empty, so its
            // first scan is immediate.
            self.wants_after_scan.extend(files);
            return;
        }
        let roots = app.session.sync_roots().clone();
        for file in files {
            if self.gone_sent.contains(&file.path) {
                continue;
            }
            let Some(dest) = files::local_file(&roots, &file.path) else {
                // a root this device does not have: the files stay on the hub
                continue;
            };
            match std::fs::metadata(&dest) {
                Ok(meta) if meta.is_file() && meta.len() == file.size => {
                    // same size: the hash decides (on the worker thread)
                    self.hashing.insert(file.hash.clone());
                    if let Some(worker) = self.worker.as_ref() {
                        let _ = worker.tx.send(Job::Hash { file, path: dest });
                    }
                }
                _ => {
                    // a move inside the library: the removed path's bytes are already here, so the
                    // new path takes them instead of a transfer
                    if let Some(prev) = self.trashed.remove(&file.hash)
                        && prev.is_file()
                        && std::fs::create_dir_all(dest.parent().unwrap_or(&dest)).is_ok()
                        && std::fs::rename(&prev, &dest).is_ok()
                    {
                        self.have.insert(file.hash.clone(), dest);
                        continue;
                    }
                    // the same bytes at another path on this device: a copy, never a transfer
                    if let Some(src) = self.have.get(&file.hash).cloned().filter(|p| p != &dest && p.is_file()) {
                        self.copy(&file, &src, &dest);
                        continue;
                    }
                    // already on its way (another path of the same blob, or a hash check): copied
                    // from it when it lands, not asked for twice
                    if self.downloads.contains(&file.hash) || self.hashing.contains(&file.hash) {
                        self.waiting.entry(file.hash.clone()).or_default().push((file, dest));
                        continue;
                    }
                    self.download(app, &file.hash, &dest)
                }
            }
        }
    }

    /// Give `dest` the bytes of `file` that are already at `src`, on the worker thread (a library's
    /// file can be 40 MB; a frame must not wait for the copy).
    fn copy(&mut self, file: &FileRef, src: &Path, dest: &Path) {
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.tx.send(Job::Copy { file: file.clone(), from: src.to_path_buf(), to: dest.to_path_buf() });
        }
    }

    /// Content landed at `path` (a download finished, or a hash check confirmed it): remember it,
    /// and give the other paths that wanted those bytes their copy.
    fn content_landed(&mut self, hash: &str, path: &Path) {
        self.have.insert(hash.to_string(), path.to_path_buf());
        for (file, dest) in self.waiting.remove(hash).unwrap_or_default() {
            if dest != path {
                self.copy(&file, path, &dest);
            }
        }
    }

    fn download(&mut self, app: &mut LightcraftApp, hash: &str, dest: &Path) {
        if let Some(client) = self.client.as_ref() {
            client.want_file(hash, dest);
            self.downloads.insert(hash.to_string());
            let _ = app;
        }
    }

    /// A finished scan: paths this device had (its own hash cache) and the tree no longer does
    /// were moved, renamed or deleted. Only the lease holder may say so, and only from a complete
    /// walk of a root that is present — and only when that root still holds most of what the hub
    /// has for it: an unplugged disk or a replica that has not caught up must never empty the
    /// hub's index. A device that is not the holder asks for the lease: a library that lost files
    /// while no app ran has nothing else to announce, and its removals would never be reported.
    fn announce_removals(&mut self, app: &mut LightcraftApp, scanned: files::Scanned) {
        self.scanned_once = true;
        if scanned.complete && !self.hub_files.is_empty() {
            let roots = app.session.sync_roots().clone();
            // hub paths and seen ones, per root
            let mut counts: std::collections::HashMap<&str, (usize, usize)> = std::collections::HashMap::new();
            for path in self.hub_files.keys() {
                let Some(prefix) = path.split('/').next() else { continue };
                let entry = counts.entry(prefix).or_default();
                entry.0 += 1;
                if scanned.seen.contains(path) {
                    entry.1 += 1;
                }
            }
            let mut gone = Vec::new();
            for path in &scanned.gone {
                if self.gone_sent.contains(path) {
                    continue;
                }
                // only a path the hub still has: one it never had is not a removal
                let Some(file) = self.hub_files.get(path) else { continue };
                let Some(prefix) = path.split('/').next() else { continue };
                let Some(root) = roots.local_path(prefix) else { continue };
                if !Path::new(&root).is_dir() {
                    // the root is not mounted here: nothing under it is known to be deleted
                    continue;
                }
                match counts.get(prefix) {
                    Some((total, hit)) if *hit > 0 && hit * 2 >= *total => {}
                    _ => {
                        if !self.gone_sent.contains(prefix) {
                            let (total, hit) = counts.get(prefix).copied().unwrap_or((0, 0));
                            log::warn!("sync: {prefix} has {hit}/{total} of the hub's files; not treating the rest as removed");
                            self.gone_sent.insert(prefix.to_string());
                        }
                        continue;
                    }
                }
                gone.push(file.clone());
            }
            if !gone.is_empty() {
                if self.glue.status().holder_is_us {
                    if let Some(client) = self.client.as_ref() {
                        for file in &gone {
                            self.gone_sent.insert(file.path.clone());
                            log::info!("sync: {} left this library; telling the hub", file.path);
                        }
                        client.file_gone(self.epoch, gone);
                    }
                } else {
                    self.glue.wants_lease(crate::monotonic_ms() as u64);
                }
            }
        }
        // the holder's held-back file list: the removed paths just went into `gone_sent`
        self.serve_held_wants(app);
    }

    /// Fetch the file list that was held back while this device could not tell new files from
    /// removed ones (no complete scan yet, or a lease request in flight).
    fn serve_held_wants(&mut self, app: &mut LightcraftApp) {
        if self.scanned_once && !self.glue.waiting_for_lease() && !self.wants_after_scan.is_empty() {
            let files = std::mem::take(&mut self.wants_after_scan);
            self.wanted_files(app, files);
        }
    }

    /// Keep a removed path's local copy under the library's `.sync/trash/<date>/` (the scanner
    /// skips `.sync`, so it never travels): a removal is never a delete, and its bytes can be put
    /// back at a new path when the same content moves somewhere else.
    fn trash(&mut self, app: &mut LightcraftApp, file: &FileRef) {
        self.downloads.remove(&file.hash);
        self.hashing.remove(&file.hash);
        self.waiting.remove(&file.hash);
        let roots = app.session.sync_roots().clone();
        let (Some(dest), Some(lib)) = (files::local_file(&roots, &file.path), self.library.clone()) else { return };
        if !dest.is_file() {
            return;
        }
        let rel = file.path.trim_start_matches('@');
        let date = day_folder(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()));
        let target = lib.join(".sync/trash").join(date).join(rel);
        if let Some(parent) = target.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        if std::fs::rename(&dest, &target).is_ok() {
            log::info!("sync: {} moved to {}", file.path, target.display());
            self.have.insert(file.hash.clone(), target.clone());
            self.trashed.insert(file.hash.clone(), target);
        }
    }

    fn file_done(&mut self, app: &mut LightcraftApp, hash: &str, path: &Path) {
        self.downloads.remove(hash);
        self.content_landed(hash, path);
        if path.file_name().is_some_and(|n| n == "presets.json")
            && let Ok(bytes) = std::fs::read(path)
            && let Err(e) = app.session.install_presets_file(&bytes)
        {
            self.error = Some(e.to_string());
        }
    }

    fn file_work(&mut self, app: &mut LightcraftApp) {
        let mut finished = Vec::new();
        if let Some(worker) = self.worker.as_ref() {
            while let Ok(done) = worker.rx.try_recv() {
                finished.push(done);
            }
        }
        let mut toasts = Vec::new();
        for done in finished {
            match done {
                Done::Hash { file, path, matches } => {
                    self.hashing.remove(&file.hash);
                    if matches {
                        self.content_landed(&file.hash, &path);
                    } else {
                        self.download(app, &file.hash, &path);
                    }
                }
                Done::Copy { file, to, ok } => {
                    if ok {
                        self.have.insert(file.hash.clone(), to);
                    } else {
                        // the source moved or was unreadable: the hub still has the bytes
                        self.download(app, &file.hash, &to);
                    }
                }
                // scanned while read-only: kept, and announced when the lease is back
                Done::Scan(files) => {
                    // what the tree holds, by content: a hub path with the same bytes is a copy
                    let roots = app.session.sync_roots().clone();
                    for file in &files {
                        if let Some(path) = files::local_file(&roots, &file.path) {
                            self.have.insert(file.hash.clone(), path);
                        }
                    }
                    self.announce.add(files);
                }
                Done::Scanned(scanned) => self.announce_removals(app, scanned),
            }
        }
        if let (Some(client), true) = (self.client.as_ref(), self.glue.status().holder_is_us) {
            let files = self.announce.ready(true);
            if !files.is_empty() {
                let roots = app.session.sync_roots().clone();
                for file in &files {
                    if let Some(path) = files::local_file(&roots, &file.path) {
                        client.serve_file(&file.hash, path);
                    }
                }
                client.file_have(files.clone());
                toasts.push(i18n::tr_format!("Shared {n} file(s) with the other devices", n = files.len()));
            }
        }
        // a denied or withdrawn lease request must not leave the hub's list waiting for ever
        self.serve_held_wants(app);
        for t in toasts {
            log::info!("sync: {t}");
        }
    }

    /// While holding the lease, look for new or changed files to announce.
    fn scan_holder(&mut self, app: &mut LightcraftApp, now_ms: u64) -> Vec<String> {
        let Some(root) = self.library.clone() else { return Vec::new() };
        // the first scan runs before any download, holder or not (see `wanted_files`); after it,
        // only the holder scans (a replica announces nothing)
        if self.scanned_once && !self.glue.status().holder_is_us {
            return Vec::new();
        }
        if !self.scan_wanted && now_ms < self.next_scan_ms {
            return Vec::new();
        }
        if let Some(worker) = self.worker.as_ref()
            && worker.scanning.compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed).is_ok()
        {
            // (a scan already running keeps `scan_wanted`: the lease may have been granted after it
            // started, and its walk was read-only)
            self.scan_wanted = false;
            self.next_scan_ms = now_ms + SCAN_EVERY_MS;
            if !worker.request_scan(ScanJob { root, roots: app.session.sync_roots().clone() }) {
                // the thread is gone: release the flag so a later tick retries, and say so
                worker.scanning.store(false, Ordering::Relaxed);
                log::warn!("sync: the file worker stopped; the library cannot be scanned");
            }
        }
        Vec::new()
    }

    /// Write photo `id`'s small JPEG under `Previews/` (the other devices' grid shows it while the
    /// original has not been fetched). `render` lets it render the thumbnail when the cache lacks
    /// it. Returns whether a file was written.
    fn make_preview(&mut self, app: &mut LightcraftApp, id: u64, render: bool) -> bool {
        let Some(lib) = self.library.clone() else { return false };
        let Some((key, jpeg)) = app.session.sync_preview(lightcraft_engine::catalog::PhotoId(id), render) else { return false };
        let hex = key.to_string();
        let path = preview_path(&lib, &hex);
        let Some(parent) = path.parent() else { return false };
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
        let tmp = path.with_extension("lcthumb.tmp");
        if std::fs::write(&tmp, &jpeg).and_then(|()| std::fs::rename(&tmp, &path)).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        if let Some(old) = self.previews.insert(id, hex.clone())
            && old != hex
        {
            // the edit made a new key: the old file goes, and the next scan tells the hub
            let _ = std::fs::remove_file(preview_path(&lib, &old));
        }
        true
    }

    fn save_previews(&mut self) {
        let Some(lib) = self.library.clone() else { return };
        let path = lib.join(".sync/previews.json");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&self.previews) {
            let _ = std::fs::write(&path, bytes);
        }
    }

    /// Photo ids a pushed record edited (its op's `id`): their preview is made again this tick.
    fn mark_edited(&mut self, line: &str) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
            && let Some(id) = v.get("op").and_then(|op| op.get("id")).and_then(serde_json::Value::as_u64)
        {
            self.preview_dirty.insert(id);
        }
    }

    /// Make the previews: the edited photos first, then a slow pass over the library that fills in
    /// the ones the thumbnail cache already has (the bulk pass that renders the rest is
    /// `sync.previews {render: true}`). The holder only: a replica's writes are not its to make.
    fn previews_tick(&mut self, app: &mut LightcraftApp, now_ms: u64) {
        if !self.glue.status().holder_is_us {
            return;
        }
        let mut written = 0;
        let ids: Vec<u64> = self.preview_dirty.iter().copied().take(4).collect();
        for id in ids {
            self.preview_dirty.remove(&id);
            if self.make_preview(app, id, false) {
                written += 1;
            }
        }
        if now_ms >= self.preview_next_ms {
            self.preview_next_ms = now_ms + 10_000;
            let Some(lib) = self.library.clone() else { return };
            let mut looked = 0;
            while looked < 24 {
                let Some(id) = app.session.catalog.photos().nth(self.preview_cursor).map(|p| p.id) else {
                    self.preview_cursor = 0;
                    break;
                };
                self.preview_cursor += 1;
                looked += 1;
                // already published (whatever named it): keep it. A name only changes on an edit,
                // through `preview_dirty` above, which replaces the old file.
                if let Some(hex) = self.previews.get(&id.0)
                    && preview_path(&lib, hex).is_file()
                {
                    continue;
                }
                let Some(key) = app.session.sync_preview_key(id) else { continue };
                let hex = key.to_string();
                if preview_path(&lib, &hex).is_file() {
                    self.previews.insert(id.0, hex);
                    continue;
                }
                if self.make_preview(app, id.0, false) {
                    written += 1;
                }
            }
        }
        if written > 0 {
            self.save_previews();
            log::info!("sync: made {written} preview(s) for the other devices");
        }
    }

    /// `sync.previews`: make every photo's small JPEG, rendering the thumbnails the cache lacks.
    /// The one-off pass over a library (a headless app on the holder); `limit` 0 is all of them,
    /// `from` skips the photos with a lower id (a batch continues where the last ended: a control
    /// request is abandoned after 60 s). Returns the id of the last photo looked at.
    pub fn generate_previews(&mut self, app: &mut LightcraftApp, from: u64, limit: usize, render: bool) -> (usize, usize, usize, u64) {
        let Some(lib) = self.library.clone() else { return (0, 0, 0, from) };
        let total = app.session.catalog.photos().count();
        let (mut written, mut failed) = (0usize, 0usize);
        let (mut last, mut started) = (from, false);
        for i in 0..total {
            if limit != 0 && written + failed >= limit {
                break;
            }
            let Some(id) = app.session.catalog.photos().nth(i).map(|p| p.id) else { break };
            if id.0 < from {
                continue;
            }
            started = true;
            last = id.0;
            // already published, whatever named it: the existing file is reused, never re-rendered
            if let Some(hex) = self.previews.get(&id.0)
                && preview_path(&lib, hex).is_file()
            {
                continue;
            }
            let Some(key) = app.session.sync_preview_key(id) else {
                failed += 1;
                continue;
            };
            let hex = key.to_string();
            if preview_path(&lib, &hex).is_file() {
                self.previews.insert(id.0, hex);
                continue;
            }
            if self.make_preview(app, id.0, render) {
                written += 1;
            } else {
                failed += 1;
            }
        }
        // a batch that ended because the ids ran out must not be mistaken for one cut short
        let last = if started { last } else { u64::MAX };
        self.save_previews();
        (written, failed, total, last)
    }

    /// The person asked to edit from the banner or the panel.
    pub fn request_edit(&mut self, app: &mut LightcraftApp) {
        let actions = self.glue.request_edit(crate::monotonic_ms() as u64);
        let toasts = self.run(app, actions);
        for t in toasts {
            log::info!("sync: {t}");
        }
    }

    /// An edit was attempted while read-only: ask for the lease when the holder looks idle.
    pub fn edit_attempt(&mut self, app: &mut LightcraftApp) {
        let actions = self.glue.edit_attempt(crate::monotonic_ms() as u64, crate::now_ms() as u64);
        if !actions.is_empty() {
            let _ = self.run(app, actions);
        }
    }

    /// `sync.reapplyConflicts`: replay the records a resync set aside as new records. Only the
    /// lease holder may write, so a read-only replica is told to ask for the lease first.
    pub fn reapply_conflicts(&mut self, app: &mut LightcraftApp) -> Result<String, String> {
        let Some(dir) = self.conflict.clone() else { return Ok(String::new()) };
        if !self.glue.status().holder_is_us {
            return Err(i18n::tr("Ask for the edit lease before re-applying changes").to_string());
        }
        let report = app.session.sync_reapply_conflict(&dir).map_err(|e| e.to_string())?;
        if report.applied > 0 {
            // remember it: the banner must not come back for the same copy after a restart
            let _ = std::fs::write(dir.join("reapplied.json"), b"{\"reapplied\": true}");
            self.conflict = None;
        }
        Ok(i18n::tr_format!("Re-applied {applied} change(s), {skipped} skipped", applied = report.applied, skipped = report.skipped))
    }

    pub fn answer_handover(&mut self, app: &mut LightcraftApp, accept: bool) {
        let actions = self.glue.answer_handover(accept, crate::monotonic_ms() as u64);
        self.run(app, actions);
    }

    pub fn force_take(&mut self, app: &mut LightcraftApp) {
        let actions = self.glue.force_take();
        self.run(app, actions);
    }

    pub fn take_offline(&mut self, app: &mut LightcraftApp) {
        let actions = self.glue.take_offline();
        self.run(app, actions);
    }

    pub fn check_in(&mut self, app: &mut LightcraftApp) {
        let actions = self.glue.check_in(crate::monotonic_ms() as u64);
        self.run(app, actions);
    }

    /// Forget the pairing: the library becomes an ordinary local one again.
    pub fn unpair(&mut self, app: &mut LightcraftApp) {
        if let Some(dir) = self.library.clone()
            && let Err(e) = credentials::remove(&dir)
        {
            self.error = Some(e);
            return;
        }
        self.stop(app);
        app.session.set_read_only(false);
        self.pair_code = None;
    }

    /// Start PIN or QR pairing on a worker thread (the network exchange blocks).
    pub fn pair(&mut self, url: Option<String>, host: String, port: u16, pin: String, trust: TrustMode, path: String) {
        if self.pair_busy || self.library.is_none() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let name = self.device_name.clone();
        self.pair_rx = Some(rx);
        self.pair_busy = true;
        self.error = None;
        self.pair_code = None;
        let spawned = std::thread::Builder::new().name("lightcraft-sync-pair".into()).spawn(move || {
            let outcome: PairOutcome = if let Some(url) = url {
                pair_qr_as(&url, Some(name), Some(DeviceKind::Desktop)).map(|c| (c, None)).map_err(|e| e.to_string())
            } else {
                let path = if path.trim().is_empty() { WS_PATH } else { path.trim() };
                pair_pin_trust(&host, port, path, &pin, trust, None, Some(name), Some(DeviceKind::Desktop))
                    .map(|(c, code)| (c, Some(code)))
                    .map_err(|e| e.to_string())
            };
            let _ = tx.send(outcome);
        });
        if spawned.is_err() {
            self.pair_busy = false;
            self.pair_rx = None;
            self.error = Some(i18n::tr("Could not start the pairing").to_string());
        }
    }
}

/// Copy the catalog files aside before a resync replaces them.
fn save_conflict_copy(dir: &Path, epoch: u64, acked_seq: u64, position_seq: u64, hub_head_seq: u64) -> Result<PathBuf, String> {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let target = dir.join(".sync").join("conflicts").join(format!("{secs}-epoch{epoch}"));
    std::fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    for name in ["catalog.snap", "catalog.log", "presets.json"] {
        let from = dir.join(name);
        if from.is_file() {
            std::fs::copy(&from, target.join(name)).map_err(|e| format!("{}: {e}", from.display()))?;
        }
    }
    // what a re-apply needs: the records after `ackedSeq` were never on the hub
    let manifest = lightcraft_engine::replica::ConflictManifest { acked_seq, position_seq, hub_head_seq };
    let json = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    std::fs::write(target.join("manifest.json"), json).map_err(|e| format!("{}: {e}", target.display()))?;
    Ok(target)
}

/// The newest conflict copy a previous run set aside, if any: names sort by timestamp.
fn newest_conflict(dir: &Path) -> Option<PathBuf> {
    let conflicts = dir.join(".sync").join("conflicts");
    let mut newest: Option<PathBuf> = None;
    for entry in std::fs::read_dir(conflicts).ok()? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.join("manifest.json").is_file() && !path.join("reapplied.json").is_file() && newest.as_ref().is_none_or(|n| n < &path) {
            newest = Some(path);
        }
    }
    newest
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "LightCraft desktop".into())
}

/// The read-only banner: who is editing, how stale this copy is, and the way to ask for the lease.
pub fn banner(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    if !app.session.is_read_only() || !app.live_sync.paired() {
        return;
    }
    let t = crate::theme::Tokens::get(ui.ctx());
    let status = app.live_sync.status().clone();
    let holder = status.holder_name();
    // the glue stamps `last_seen_ms` with the monotonic clock it is driven with
    let now = crate::monotonic_ms() as u64;
    let text = if !holder.is_empty() && !status.holder_is_us {
        i18n::tr_format!("Read-only — {name} is editing", name = holder)
    } else if !status.connected {
        match status.last_seen_ms {
            Some(at) => {
                let mins = now.saturating_sub(at) / 60_000;
                i18n::tr_format!("Read-only — offline, as of {mins} min ago", mins = mins)
            }
            None => i18n::tr("Read-only — waiting for the hub").to_string(),
        }
    } else {
        i18n::tr("Read-only — no device holds the edit lease").to_string()
    };
    let mut request = false;
    egui::Panel::top("sync-read-only-banner")
        .exact_size(30.0)
        .frame(egui::Frame::NONE.fill(t.caution).inner_margin(egui::Margin::symmetric(12, 0)))
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                let r = ui.label(egui::RichText::new(text).font(t.semibold(12.5)).color(t.canvas));
                crate::widgets::register(ui, "indicator:syncReadOnly", r.rect);
                let b = ui
                    .add(egui::Button::new(egui::RichText::new(i18n::tr("Request Edit")).color(t.canvas)).fill(egui::Color32::from_black_alpha(40)));
                crate::widgets::register_response("button:syncRequestEdit", b.rect, &b);
                request = b.clicked();
            });
        });
    if request {
        app.with_live_sync(|ls, app| ls.request_edit(app));
    }
}

/// The banner of changes a resync set aside (`SaveConflictCopy`): names the copy, and offers to
/// re-apply its records once this device holds the lease. Never silent: this is the only trace of
/// edits the hub did not have.
pub fn conflict_banner(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let Some(path) = app.live_sync.conflict.clone() else { return };
    let t = crate::theme::Tokens::get(ui.ctx());
    let holder = app.live_sync.status().holder_is_us;
    let mut reapply = false;
    egui::Panel::top("sync-conflict-banner")
        .exact_size(30.0)
        .frame(egui::Frame::NONE.fill(t.caution).inner_margin(egui::Margin::symmetric(12, 0)))
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                let text = i18n::tr_format!("Changes made outside sync were set aside: {path}", path = path.display().to_string());
                let r = ui.label(egui::RichText::new(text).font(t.semibold(12.5)).color(t.canvas));
                crate::widgets::register(ui, "indicator:syncConflict", r.rect);
                let b =
                    ui.add(egui::Button::new(egui::RichText::new(i18n::tr("Re-apply")).color(t.canvas)).fill(egui::Color32::from_black_alpha(40)));
                crate::widgets::register_response("button:syncReapplyConflicts", b.rect, &b);
                if !holder {
                    b.clone().on_hover_text(i18n::tr("Ask for the edit lease first"));
                }
                reapply = b.clicked();
            });
        });
    if reapply {
        let message = app.with_live_sync(|ls, app| ls.reapply_conflicts(app));
        match message {
            Ok(text) if !text.is_empty() => app.toast_for(ui.ctx(), text, 4.0),
            Ok(_) => {}
            Err(e) => app.toast_for(ui.ctx(), e, 4.0),
        }
    }
}

/// The handover prompt: another device wants the lease while this one is editing.
pub fn handover_prompt(app: &mut LightcraftApp, ctx: &egui::Context) {
    let Some((_, name)) = app.live_sync.status().handover.clone() else { return };
    let mut answer = None;
    egui::Window::new(i18n::tr("Hand Over Editing?"))
        .id(egui::Id::unique("sync-handover"))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(i18n::tr_format!("{name} wants to edit this library. Hand it over?", name = name));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button(i18n::tr("Hand Over")).clicked() {
                    answer = Some(true);
                }
                if ui.button(i18n::tr("Keep Editing")).clicked() {
                    answer = Some(false);
                }
            });
        });
    if let Some(accept) = answer {
        app.with_live_sync(|ls, app| ls.answer_handover(app, accept));
    }
}

/// The Sync panel's body (a dialog): pairing, the live status, the roots, travel and unpairing.
pub fn dialog_body(app: &mut LightcraftApp, ui: &mut egui::Ui, dlg: &mut Dialog) {
    let Dialog::Sync { url, host, pin, port, mode, trust, path, force_confirm, unpair_confirm } = dlg else { return };
    let t = crate::theme::Tokens::get(ui.ctx());
    ui.set_min_width(480.0);
    let paired = app.live_sync.paired();
    if !paired {
        ui.label(i18n::tr("This library is not paired with a hub yet."));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if crate::widgets::text_button(ui, "syncPairModeQr", i18n::tr("QR code / link"), *mode == "qr").clicked() {
                *mode = "qr".into();
            }
            if crate::widgets::text_button(ui, "syncPairModePin", i18n::tr("Host and PIN"), *mode != "qr").clicked() {
                *mode = "pin".into();
            }
        });
        if *mode == "pin" {
            ui.label(i18n::tr("The hub shows a 6-digit PIN:"));
            ui.horizontal(|ui| {
                crate::text_field::TextField::singleline("field:syncHost", host).hint("hub.example.lan").width(180.0).show(ui);
                let mut p = port.to_string();
                let r = crate::text_field::TextField::singleline("field:syncPort", &mut p).width(70.0).show(ui);
                if let Ok(v) = p.parse::<u16>() {
                    *port = v;
                }
                let _ = r;
            });
            crate::text_field::TextField::singleline("field:syncPin", pin).hint(i18n::tr("6-digit PIN")).width(140.0).show(ui);
            ui.add_space(4.0);
            ui.label(i18n::tr("How the hub's TLS is trusted:"));
            ui.horizontal(|ui| {
                if crate::widgets::text_button(ui, "syncTrustPinned", i18n::tr("Its own certificate"), *trust != "webpki").clicked() {
                    *trust = "pinned".into();
                }
                if crate::widgets::text_button(ui, "syncTrustWebpki", i18n::tr("Public certificate (proxy or tunnel)"), *trust == "webpki").clicked()
                {
                    *trust = "webpki".into();
                }
            });
            if *trust == "webpki" {
                crate::text_field::TextField::singleline("field:syncPath", path).hint(i18n::tr("WebSocket path (/sync)")).width(180.0).show(ui);
            }
            if ui.add_enabled(!app.live_sync.pair_busy, egui::Button::new(i18n::tr("Pair with PIN"))).clicked() {
                let (h, p, n) = (host.clone(), *port, pin.clone());
                let t = if *trust == "webpki" { TrustMode::WebPki } else { TrustMode::Pinned };
                app.live_sync.pair(None, h, p, n, t, path.clone());
            }
        } else {
            ui.label(i18n::tr("Paste the hub's pairing link (lcsync://…) or scan its QR code on the phone:"));
            crate::text_field::TextField::singleline("field:syncUrl", url).hint("lcsync://host:port/pair?t=…&fp=…").width(440.0).show(ui);
            if ui.add_enabled(!app.live_sync.pair_busy, egui::Button::new(i18n::tr("Pair"))).clicked() {
                let u = url.trim().to_string();
                app.live_sync.pair(Some(u), String::new(), 0, String::new(), TrustMode::Pinned, String::new());
            }
        }
        pair_feedback(app, ui, &t);
        return;
    }

    let status = app.live_sync.status().clone();
    let local = app.live_sync.local();
    let creds = app.live_sync.creds.clone();
    let row = |ui: &mut egui::Ui, what: &str, value: String| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(i18n::tr(what)).color(t.text_dim).strong());
            ui.label(value);
        });
    };
    if let Some(creds) = &creds {
        let path = if creds.ws_path() == "/sync" { String::new() } else { format!(" {}", creds.ws_path()) };
        row(ui, "Hub", format!("{}:{}{path}", creds.host, creds.port));
        row(
            ui,
            "Trust",
            match creds.trust {
                TrustMode::Pinned => i18n::tr("this hub's own certificate, pinned"),
                TrustMode::WebPki => i18n::tr("the hostname's public certificate"),
            }
            .to_string(),
        );
        row(ui, "Device", app.live_sync.device_name.clone());
    }
    let holder = status.holder_name();
    row(
        ui,
        "Editing",
        if status.holder_is_us {
            i18n::tr("this device").to_string()
        } else if holder.is_empty() {
            i18n::tr("nobody (no lease)").to_string()
        } else {
            format!("{holder}{}", if status.lease.as_ref().is_some_and(|l| l.travel) { format!(" ({})", i18n::tr("away")) } else { String::new() })
        },
    );
    // the glue stamps `last_seen_ms` with the monotonic clock it is driven with
    let now = crate::monotonic_ms() as u64;
    row(
        ui,
        "Connection",
        if status.connected {
            i18n::tr("online").to_string()
        } else {
            match status.last_seen_ms {
                Some(at) => i18n::tr_format!("offline, as of {mins} min ago", mins = now.saturating_sub(at) / 60_000),
                None => i18n::tr("offline").to_string(),
            }
        },
    );
    row(ui, "Applied", format!("{} {}", local.position.seq, i18n::tr("changes")));
    row(ui, "Pending", format!("{} {}", local.pending(), i18n::tr("changes not yet on the hub")));
    if app.session.is_read_only() {
        ui.label(egui::RichText::new(i18n::tr("This device is read-only: another one holds the edit lease.")).color(t.caution));
    }
    if let Some(e) = &app.live_sync.error {
        ui.label(egui::RichText::new(e).color(t.caution));
    }
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        if !status.holder_is_us && ui.add_enabled(status.connected, egui::Button::new(i18n::tr("Request Edit"))).clicked() {
            app.with_live_sync(|ls, app| ls.request_edit(app));
        }
        if status.holder_is_us && !status.travel && ui.button(i18n::tr("Take Library Offline (travel)")).clicked() {
            app.with_live_sync(|ls, app| ls.take_offline(app));
        }
        if status.holder_is_us && status.travel && ui.button(i18n::tr("Check In")).clicked() {
            app.with_live_sync(|ls, app| ls.check_in(app));
        }
        if !status.holder_is_us && status.holder_offline() && status.lease.is_some() {
            if *force_confirm {
                if ui.button(i18n::tr("Yes, take over")).clicked() {
                    app.with_live_sync(|ls, app| ls.force_take(app));
                    *force_confirm = false;
                }
                if ui.button(i18n::tr("Cancel")).clicked() {
                    *force_confirm = false;
                }
            } else if ui.button(i18n::tr("Take Over Editing…")).clicked() {
                *force_confirm = true;
            }
        }
    });
    if *force_confirm {
        ui.label(i18n::tr("The holder is offline. Its unsent changes will be kept there as a conflict copy."));
    }

    ui.separator();
    ui.label(egui::RichText::new(i18n::tr("Photo folders outside the library")).strong());
    ui.label(
        egui::RichText::new(i18n::tr(
            "One NAME=/absolute/path per line, for photos this library keeps outside its folder (an SD card, another Pictures tree). Other devices resolve the same names against their own paths.",
        ))
        .color(t.text_dim),
    );
    if app.live_sync.roots_text.is_empty() {
        app.live_sync.roots_text = app.session.sync_roots().named().iter().map(|(n, p)| format!("{n}={p}")).collect::<Vec<_>>().join("\n");
    }
    crate::text_field::TextField::multiline("field:syncRoots", &mut app.live_sync.roots_text).width(460.0).show(ui);
    let mut suggestions: Vec<(String, String)> = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        for (name, rel) in [("USERDATA", "userdata"), ("SDCARD", "SDCard")] {
            let path = std::path::Path::new(&home).join(rel);
            if path.is_dir() && !app.session.sync_roots().named().iter().any(|(n, _)| n == name) {
                suggestions.push((name.to_string(), path.to_string_lossy().into_owned()));
            }
        }
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button(i18n::tr("Save Folders")).clicked() {
            match parse_roots(&app.live_sync.roots_text) {
                Ok(named) => {
                    if let Err(e) = app.session.sync_set_roots(&named) {
                        app.live_sync.error = Some(e.to_string());
                    }
                }
                Err(e) => app.live_sync.error = Some(e),
            }
        }
        for (name, path) in suggestions {
            if ui.button(i18n::tr_format!("Add {name}", name = name.clone())).clicked() {
                app.live_sync.roots_text.push_str(&format!("\n{name}={path}"));
            }
        }
    });

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if !*unpair_confirm {
            if ui.button(i18n::tr("Unpair This Device…")).clicked() {
                *unpair_confirm = true;
            }
        } else {
            ui.label(i18n::tr("Stop syncing this library? The hub keeps its copy."));
            if ui.button(i18n::tr("Unpair")).clicked() {
                app.with_live_sync(|ls, app| ls.unpair(app));
                *unpair_confirm = false;
            }
            if ui.button(i18n::tr("Cancel")).clicked() {
                *unpair_confirm = false;
            }
        }
    });
}

fn pair_feedback(app: &LightcraftApp, ui: &mut egui::Ui, t: &crate::theme::Tokens) {
    if app.live_sync.pair_busy {
        ui.horizontal(|ui| {
            crate::progress::spinner(ui, 14.0);
            ui.label(i18n::tr("Pairing…"));
        });
    }
    if let Some(code) = &app.live_sync.pair_code {
        ui.label(i18n::tr_format!("Verification code: {code} — the hub shows the same one.", code = code));
    }
    if let Some(e) = &app.live_sync.error {
        ui.label(egui::RichText::new(e).color(t.caution));
    }
}

/// `NAME=/path` lines → the root table.
fn parse_roots(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut named = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((name, path)) = line.split_once('=') else {
            return Err(i18n::tr_format!("line {n}: give NAME=/path", n = n + 1));
        };
        let (name, path) = (name.trim(), path.trim());
        if name.is_empty() || path.is_empty() || !std::path::Path::new(path).is_absolute() {
            return Err(i18n::tr_format!("line {n}: the name and an absolute path are both needed", n = n + 1));
        }
        if name.eq_ignore_ascii_case("LIB") {
            return Err(i18n::tr("LIB is the library folder itself").to_string());
        }
        named.push((name.to_string(), path.to_string()));
    }
    Ok(named)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_catalog::Roots;
    use std::time::Duration;

    /// A scan on an idle worker must be taken at once. This is the cold seed: an empty hub sends no
    /// `Job::Hash`, so the old loop sat in `jobs.recv()` and never read the only scan.
    #[test]
    fn a_scan_reaches_an_idle_worker() {
        let lib = library("idle");
        let worker = Worker::start(lib.clone()).expect("worker thread");
        assert!(worker.request_scan(scan_job(&lib)));
        assert_eq!(scanned(&worker, Duration::from_millis(100)), ["@LIB/Originals/a.jpg"]);
    }

    /// A scan queued behind hash checks is still processed (the wake is read after the checks).
    #[test]
    fn a_scan_behind_a_hash_check_is_processed() {
        let lib = library("behind");
        let worker = Worker::start(lib.clone()).expect("worker thread");
        let missing = FileRef { path: "@LIB/Originals/b.jpg".into(), hash: "0".repeat(64), size: 1 };
        worker.tx.send(Job::Hash { file: missing, path: lib.join("Originals/b.jpg") }).unwrap();
        assert!(worker.request_scan(scan_job(&lib)));
        let (mut hashes, mut files) = (0, Vec::new());
        while hashes == 0 || files.is_empty() {
            match worker.rx.recv_timeout(Duration::from_secs(5)).expect("both answered") {
                Done::Hash { .. } => hashes += 1,
                Done::Scan(batch) => files.extend(batch.into_iter().map(|f| f.path)),
                Done::Scanned(_) => {}
                Done::Copy { .. } => panic!("no copy was asked for"),
            }
        }
        assert_eq!(hashes, 1);
        assert_eq!(files, ["@LIB/Originals/a.jpg"]);
    }

    fn library(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lc-live-sync-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Originals")).unwrap();
        std::fs::write(dir.join("Originals/a.jpg"), b"a").unwrap();
        dir
    }

    fn scan_job(lib: &Path) -> ScanJob {
        ScanJob { root: lib.to_path_buf(), roots: Roots::new(lib.to_string_lossy()) }
    }

    /// A removal is kept under `.sync/trash/<date>/`: the day folder must be a real date.
    #[test]
    fn the_trash_folder_is_a_utc_day() {
        assert_eq!(day_folder(0), "1970-01-01");
        assert_eq!(day_folder(951_868_800), "2000-03-01");
        assert_eq!(day_folder(1_796_688_000), "2026-12-08");
        assert_eq!(day_folder(1_796_688_000 + 86_400), "2026-12-09");
    }

    /// The next scan result, or a failure when it does not arrive within `wait`.
    fn scanned(worker: &Worker, wait: Duration) -> Vec<String> {
        match worker.rx.recv_timeout(wait).expect("the scan ran") {
            Done::Scan(batch) => batch.into_iter().map(|f| f.path).collect(),
            Done::Scanned(_) => panic!("the scan ended before a batch arrived"),
            Done::Hash { .. } => panic!("no hash check was asked for"),
            Done::Copy { .. } => panic!("no copy was asked for"),
        }
    }

    /// A copy job gives a second path the bytes of the first, and records the new path in the hash
    /// cache so the next scan neither re-reads it nor forgets it when it goes.
    #[test]
    fn a_copy_job_materialises_a_second_path() {
        let lib = library("copy");
        let from = lib.join("Originals/a.jpg");
        let to = lib.join("Originals/b.jpg");
        let hash = files::sha256_file(&from).unwrap();
        let worker = Worker::start(lib.clone()).expect("worker thread");
        let file = FileRef { path: "@LIB/Originals/b.jpg".into(), hash, size: 1 };
        worker.tx.send(Job::Copy { file, from, to: to.clone() }).unwrap();
        match worker.rx.recv_timeout(Duration::from_secs(5)).expect("the copy ran") {
            Done::Copy { ok, to: dest, .. } => {
                assert!(ok, "the bytes were copied");
                assert_eq!(dest, to);
            }
            _ => panic!("expected a copy"),
        }
        assert_eq!(std::fs::read(&to).unwrap(), b"a");
    }
}
