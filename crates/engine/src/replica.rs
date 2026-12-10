//! The engine half of the sync client: applying another device's records to a live session,
//! read-only mode, the outgoing queue, and installing a snapshot (see `SYNC.md` and
//! `ENGINE-SYNC-API.md` beside the fork).
//!
//! Everything here is **off until the host attaches a client** ([`Session::sync_attach`]): with
//! sync off, the engine behaves exactly as before (the journal has no observer, writes are local,
//! nothing is read or written under `<library>/.sync/`).
//!
//! Threads: the sync client's thread does the socket/TLS/file work and owns the [`SyncInbox`]
//! receiver; **every call here runs on the UI thread**, with `&mut Session`, next to
//! `drain_control` (records the inbox delivered, lease changes, acks). The journal's observer
//! ([`Session::sync_attach`]) runs on the thread that appended — the UI thread — after a record is
//! durable, and only pushes into a bounded queue (`try_send`); a full queue sets the inbox's
//! overflow flag, and the client then asks for [`Session::sync_records_since`] again from its last
//! acknowledged `seq`: `catalog.log` is the durable outbox, nothing is lost.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;

use lightcraft_catalog::journal::decode_record;
use lightcraft_catalog::observer::record_queue;
use lightcraft_catalog::{Roots, from_portable_with, snapshot_from_portable_with, snapshot_to_portable_with, to_portable_with};
use lightcraft_sync_proto::{Position, ProtoError, Record};
use serde::{Deserialize, Serialize};

use crate::{EngineError, Result, Session};

/// What the device remembers between runs: where it is in the record stream and what the hub has
/// acknowledged. Kept in `<library>/.sync/state.json` (device-local, never synced).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SyncState {
    /// The position after the last record applied to this catalog (see [`Position`]).
    pub position: Position,
    /// Highest `seq` the hub is known to hold — everything after it is the outgoing queue, read
    /// from `catalog.log` by [`Session::sync_records_since`].
    pub last_acked: u64,
    /// The hub's full position at `last_acked` (its checksum), for a push's `prev` after a restart.
    #[serde(default)]
    pub acked: Position,
    /// This device's id, once paired.
    pub device_id: Option<String>,
    /// The hub, once paired (`host:port`).
    pub hub: Option<String>,
    /// This device is a read-only replica: remembered so the library opens read-only too, and
    /// nothing local (the open's bookkeeping) is appended before the client knows the lease.
    pub read_only: bool,
}

/// The client's end of the record feed: records the local ops appended, and whether the bounded
/// queue overflowed (then re-read the log instead of trusting the feed).
pub struct SyncInbox {
    pub records: Receiver<(u64, String)>,
    pub overflowed: Arc<AtomicBool>,
}

impl SyncInbox {
    /// Whether the feed dropped records since it was last checked: re-sync from the log.
    pub fn overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Acquire)
    }
}

/// What a conflict copy remembers of the device that wrote it: which records of its log the hub
/// had already acknowledged. [`Session::sync_reapply_conflict`] replays only the ones after it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ConflictManifest {
    pub acked_seq: u64,
    pub position_seq: u64,
    pub hub_head_seq: u64,
}

/// What [`Session::sync_reapply_conflict`] did with a conflict copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reapplied {
    pub applied: usize,
    /// Records the catalog refused (a photo that no longer exists, a bad line): left in the copy.
    pub skipped: usize,
}

/// What [`Session::sync_records_since`] has for a catch-up.
#[derive(Clone, Debug, PartialEq)]
pub enum SyncOutgoing {
    /// The records after the acknowledged `seq`, in order, in portable form.
    Records(Vec<Record>),
    /// The log no longer holds what the hub lacks (compacted past it, or the device is ahead):
    /// send a snapshot ([`Session::sync_snapshot`]) instead.
    NeedsSnapshot,
}

#[derive(Default)]
pub(crate) struct State {
    pub attached: bool,
    pub state: SyncState,
    /// This device's root table (`roots.json`): the library folder plus the named roots.
    pub roots: Roots,
}

impl Session {
    /// Start feeding records to a sync client: load `<library>/.sync/state.json` (or work the
    /// position out of the log), install the journal observer and return the feed.
    ///
    /// `capacity` bounds the feed (in records); when it is full the observer sets
    /// [`SyncInbox::overflowed`] instead of blocking the UI thread.
    pub fn sync_attach(&mut self, capacity: usize) -> Result<SyncInbox> {
        if self.replica.attached {
            return Err(EngineError::Sync("sync is attached already".into()));
        }
        let dir = self.sync_dir()?;
        self.replica.state = match read_state(&dir) {
            Ok(Some(state)) => state,
            Ok(None) => SyncState::default(),
            Err(e) => {
                log::warn!("sync: {e}; working the position out of the log");
                SyncState::default()
            }
        };
        self.replica.roots = read_roots(&dir, &self.library.as_ref().map(|l| l.dir.to_string_lossy().into_owned()).unwrap_or_default());
        self.sync_position()?;
        self.catalog.set_read_only(self.replica.state.read_only);
        let (queue, records, overflowed) = record_queue(capacity);
        if let Some(lib) = self.library.as_mut() {
            lib.journal_mut().set_observer(Some(Box::new(queue)));
        }
        self.replica.attached = true;
        self.sync_save()?;
        Ok(SyncInbox { records, overflowed })
    }

    /// Stop feeding the client (the lease holder may write without a hub for a while): the
    /// observer is dropped, the read-only flag is cleared, and the state is saved.
    pub fn sync_detach(&mut self) -> Result<()> {
        if let Some(lib) = self.library.as_mut() {
            lib.journal_mut().set_observer(None);
        }
        self.replica.attached = false;
        self.set_read_only(false);
        if self.library.is_none() {
            return Ok(());
        }
        self.sync_save()
    }

    /// Whether [`Session::sync_attach`] ran (and no detach since).
    pub fn sync_attached(&self) -> bool {
        self.replica.attached
    }

    /// What this device remembers: position, acknowledged `seq`, device id and hub (once attached).
    pub fn sync_state(&self) -> Option<&SyncState> {
        self.replica.attached.then_some(&self.replica.state)
    }

    /// The roots portable paths are resolved against: `LIB` (the library folder) plus the named
    /// roots of `<library>/.sync/roots.json`.
    pub fn sync_roots(&self) -> &Roots {
        &self.replica.roots
    }

    /// Replace the named roots and save them to `<library>/.sync/roots.json` (device-local; not
    /// part of the catalog). The library folder stays `LIB`.
    pub fn sync_set_roots(&mut self, named: &[(String, String)]) -> Result<()> {
        let dir = self.sync_dir()?;
        let lib = self.library.as_ref().map(|l| l.dir.to_string_lossy().into_owned()).unwrap_or_default();
        let mut roots = Roots::new(lib);
        for (name, path) in named {
            roots = roots.with(name, path);
        }
        let map: std::collections::BTreeMap<&str, &str> = roots.named().iter().map(|(n, p)| (n.as_str(), p.as_str())).collect();
        let json = serde_json::to_vec_pretty(&map).map_err(|e| EngineError::Sync(e.to_string()))?;
        write_atomically(&dir.join("roots.json"), &json).map_err(|e| EngineError::Sync(format!("can't save the roots: {e}")))?;
        self.replica.roots = roots;
        Ok(())
    }

    /// The hub's position at `last_acked`, for a push's `prev` (its checksum is the hub's own).
    pub fn sync_acked(&self) -> Position {
        self.replica.state.acked
    }

    /// Record the device id and hub the client paired with, and save them.
    pub fn sync_identify(&mut self, device_id: &str, hub: &str) -> Result<()> {
        self.replica.state.device_id = Some(device_id.to_string());
        self.replica.state.hub = Some(hub.to_string());
        self.sync_save()
    }

    /// The hub holds every record up to `at`: the outgoing queue is now what comes after it.
    /// A replica calls this as it applies the hub's records too, so its log may be compacted.
    pub fn sync_set_acked(&mut self, at: Position) -> Result<()> {
        let position = self.sync_position()?;
        if at.seq > position.seq {
            return Err(EngineError::Sync(format!("the hub acknowledged {}, past this device's position {}", at.seq, position.seq)));
        }
        // an equal-seq ack still updates the checksum: after a seed the hub's head is ours, and a
        // rebased hub reports the same seq with its own
        if at.seq >= self.replica.state.last_acked {
            self.replica.state.last_acked = at.seq;
            self.replica.state.acked = at;
        }
        self.sync_save()
    }

    /// Refuse local edits (a replica whose device does not hold the edit lease) or allow them
    /// again (the lease was granted). Records from the lease holder always apply.
    ///
    /// Remembered in `.sync/state.json` (written when sync is attached, or when the file is
    /// already there), so a replica reopens read-only and appends nothing at open; a host that
    /// turns sync off clears the flag the same way.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.catalog.set_read_only(read_only);
        self.replica.state.read_only = read_only;
        let remembered = self.replica.attached || self.sync_dir().is_ok_and(|d| d.join("state.json").exists());
        if remembered && let Err(e) = self.sync_save() {
            log::warn!("sync: {e}");
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.catalog.is_read_only()
    }

    /// This device's position, brought up to the journal's last record.
    ///
    /// The checksum chains the **portable** forms of the records (see [`to_portable`]), so every
    /// device computes the same value whatever its library root and whatever ops are per-device.
    /// When the log was compacted past the position (and no snapshot settled the base), the chain
    /// restarts at the snapshot with `checksum = 0`: the hub's next snapshot message, or the next
    /// one this device sends, re-bases every device on the same value.
    pub fn sync_position(&mut self) -> Result<Position> {
        let lib = self.library.as_mut().ok_or_else(|| EngineError::Sync("no library is open".into()))?;
        let roots = &self.replica.roots;
        let mut pos = self.replica.state.position;
        let snapshot = lib.journal().snapshot_seq();
        let head = lib.journal().seq();
        if pos.seq > head || pos.seq < snapshot {
            log::info!("sync: position {} is outside the log (snapshot {snapshot}, head {head}); re-basing it", pos.seq);
            pos = Position { seq: snapshot, checksum: 0 };
        }
        for (seq, line) in lib.journal_mut().log_lines().map_err(|e| EngineError::Sync(e.to_string()))? {
            if seq <= pos.seq {
                continue;
            }
            let ported = to_portable_with(&line, roots).map_err(|e| EngineError::Sync(e.to_string()))?;
            pos = advance(pos, &Record { seq, line: ported.line })?;
        }
        self.replica.state.position = pos;
        Ok(pos)
    }

    /// The outgoing queue: every record after `last_acked`, portable and in order. Reading
    /// `catalog.log` is the queue — records are durable there before any command returns.
    pub fn sync_records_since(&mut self, last_acked: u64) -> Result<SyncOutgoing> {
        let position = self.sync_position()?;
        if last_acked > position.seq {
            return Ok(SyncOutgoing::NeedsSnapshot);
        }
        let lib = self.library.as_mut().ok_or_else(|| EngineError::Sync("no library is open".into()))?;
        let roots = &self.replica.roots;
        if lib.journal().snapshot_seq() > last_acked {
            return Ok(SyncOutgoing::NeedsSnapshot);
        }
        let mut items = Vec::new();
        let mut next = last_acked + 1;
        for (seq, line) in lib.journal_mut().log_lines().map_err(|e| EngineError::Sync(e.to_string()))? {
            if seq < next {
                continue;
            }
            if seq != next {
                // a hole can't be resent as a stream: the hub needs a snapshot
                return Ok(SyncOutgoing::NeedsSnapshot);
            }
            let ported = to_portable_with(&line, roots).map_err(|e| EngineError::Sync(e.to_string()))?;
            items.push(Record { seq, line: ported.line });
            next = seq + 1;
        }
        Ok(SyncOutgoing::Records(items))
    }

    /// A whole portable snapshot of this device's library, at its current position, for seeding a
    /// fresh device (or answering a hub that no longer holds the records). Compacts `catalog.log`:
    /// only call it when everything up to the position is acknowledged.
    pub fn sync_snapshot(&mut self) -> Result<(String, Position)> {
        let position = self.sync_position()?;
        let lib = self.library.as_mut().ok_or_else(|| EngineError::Sync("no library is open".into()))?;
        let roots = &self.replica.roots;
        if lib.journal().seq() != position.seq {
            return Err(EngineError::Sync(format!("the journal is at {} but the position is {}", lib.journal().seq(), position.seq)));
        }
        lib.journal_mut().snapshot(&self.catalog).map_err(|e| EngineError::Sync(format!("can't write the snapshot: {e}")))?;
        let bytes = lib.journal_mut().read_snapshot().map_err(|e| EngineError::Sync(e.to_string()))?;
        let text = String::from_utf8(bytes).map_err(|_| EngineError::Sync("catalog.snap is not UTF-8".into()))?;
        let ported = snapshot_to_portable_with(&text, roots).map_err(|e| EngineError::Sync(e.to_string()))?;
        if ported.seq != position.seq {
            return Err(EngineError::Sync(format!("the snapshot holds op {} but the position is {}", ported.seq, position.seq)));
        }
        // the snapshot is the hub's content from here on: its head is this position
        self.replica.state.last_acked = self.replica.state.last_acked.max(position.seq);
        self.replica.state.acked = position;
        self.sync_save()?;
        Ok((ported.json, position))
    }

    /// Apply records received from the lease holder (portable form, in `seq` order) to the live
    /// session: no undo entry, no redo, and they are appended to `catalog.log` as they are applied
    /// so this replica's log and snapshot stay the same stream as every device's (same `seq`s).
    ///
    /// Refuses a gap, a record out of order, or a position that no longer matches the log
    /// ([`Position::advance`]): the client then installs a snapshot. A record the catalog refuses
    /// leaves the log ahead of the catalog (the next load skips it as a failed record): resync
    /// with a snapshot then too.
    pub fn apply_remote(&mut self, records: &[Record]) -> Result<Position> {
        let mut position = self.sync_position()?;
        if records.is_empty() {
            return Ok(position);
        }
        let lib = self.library.as_mut().ok_or_else(|| EngineError::Sync("no library is open".into()))?;
        let roots = &self.replica.roots;
        // decode and check everything first: a bad batch changes nothing
        let mut ops = Vec::with_capacity(records.len());
        for record in records {
            if record.seq != position.seq + 1 {
                return Err(EngineError::Sync(format!("record {} does not follow {}: install a snapshot to catch up", record.seq, position.seq)));
            }
            let line = from_portable_with(&record.line, roots).map_err(|e| EngineError::Sync(e.to_string()))?;
            let (seq, op) = decode_record(&line).ok_or_else(|| EngineError::Sync("a portable record does not decode".into()))?;
            if seq != record.seq {
                return Err(EngineError::Sync(format!("record {} holds op {seq}", record.seq)));
            }
            position = advance(position, record)?;
            ops.push(op);
        }
        if lib.journal().seq() + ops.len() as u64 != position.seq {
            return Err(EngineError::Sync(format!(
                "the journal is at {} but the records end at {}: re-attach or install a snapshot",
                lib.journal().seq(),
                position.seq
            )));
        }
        // the log first (durable), then the catalog: a record the catalog then refuses is skipped
        // as a failed record on the next load instead of being lost from the stream
        lib.journal_mut().append_quiet(&ops).map_err(|e| EngineError::Sync(format!("can't append the records: {e}")))?;
        let mut invalidated = Vec::new();
        let mut replaced = Vec::new();
        for (record, op) in records.iter().zip(ops) {
            crate::note_invalidations(&op, &mut invalidated, &mut replaced);
            match self.catalog.apply_replicated(op) {
                Ok(_) | Err(lightcraft_catalog::CatalogError::PartlyApplied { .. }) => {}
                Err(e) => return Err(EngineError::Sync(format!("record {} was not applied: {e}; install a snapshot", record.seq))),
            }
        }
        for id in invalidated {
            self.media.forget(id);
        }
        #[cfg(not(target_arch = "wasm32"))]
        for id in replaced {
            self.faces.content_replaced(id);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = replaced;
        if self.interaction.as_ref().is_some_and(|i| self.catalog.photo(i.photo).is_none()) {
            self.interaction = None;
        }
        self.selection.ids.retain(|id| self.catalog.photo(*id).is_some());
        self.selection.active = self.selection.active.filter(|id| self.catalog.photo(*id).is_some());
        self.refresh_view();
        self.replica.state.position = position;
        // the hub sent them, so it holds them
        self.replica.state.last_acked = self.replica.state.last_acked.max(position.seq);
        self.replica.state.acked = position;
        self.sync_save()?;
        Ok(position)
    }

    /// Re-apply the changes a conflict copy set aside: every record of its `catalog.log` after the
    /// acknowledged `seq` of its `manifest.json`, as **new** local records on top of the current
    /// catalog. The device must hold the edit lease; a record the catalog refuses is skipped and
    /// counted, and the copy on disk is never changed (nothing is deleted).
    ///
    /// A copy whose log was compacted away (no `catalog.log`, only `catalog.snap`) has nothing to
    /// replay here: it is a whole catalog, not a set of records.
    pub fn sync_reapply_conflict(&mut self, dir: &std::path::Path) -> Result<Reapplied> {
        if !self.replica.attached {
            return Err(EngineError::Sync("sync is not attached".into()));
        }
        if self.catalog.is_read_only() {
            return Err(EngineError::Sync("the edit lease must be held to re-apply changes".into()));
        }
        let manifest: Option<ConflictManifest> = std::fs::read(dir.join("manifest.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let start = manifest.map(|m| m.acked_seq).unwrap_or(0);
        let text = std::fs::read_to_string(dir.join("catalog.log")).unwrap_or_default();
        let mut report = Reapplied::default();
        let mut ops = Vec::new();
        for line in text.lines() {
            let Some((seq, op)) = decode_record(line) else {
                report.skipped += 1;
                continue;
            };
            if seq <= start {
                // the hub held this record already; re-applying it would repeat its effect
                continue;
            }
            match self.catalog.apply(op.clone()) {
                Ok(_) | Err(lightcraft_catalog::CatalogError::PartlyApplied { .. }) => {
                    ops.push(op);
                    report.applied += 1;
                }
                Err(_) => report.skipped += 1,
            }
        }
        if !ops.is_empty() {
            let lib = self.library.as_mut().ok_or_else(|| EngineError::Sync("no library is open".into()))?;
            // observe: these are this device's records now, the sync feed pushes them
            lib.journal_mut().append(&ops).map_err(|e| EngineError::Sync(format!("can't append the re-applied records: {e}")))?;
            self.refresh_view();
            self.replica.state.position = self.sync_position()?;
        }
        self.sync_save()?;
        Ok(report)
    }

    /// Replace this replica's catalog with the hub's snapshot (portable), at `at`: a fresh device's
    /// seed, or the way back when the records no longer line up.
    ///
    /// The catalog files are replaced and the log emptied (every record here was either in the
    /// snapshot or is superseded by it); undo/redo, the interaction and pending records are
    /// dropped, caches are cleared, the library generation is bumped (frontends treat it as another
    /// library), and the position becomes `at`.
    pub fn install_snapshot(&mut self, portable_snap: &str, at: Position) -> Result<Position> {
        let lib = self.library.as_mut().ok_or_else(|| EngineError::Sync("no library is open".into()))?;
        let roots = &self.replica.roots;
        let (seq, bytes, mut catalog) = snapshot_from_portable_with(portable_snap, roots).map_err(|e| EngineError::Sync(e.to_string()))?;
        if seq != at.seq {
            return Err(EngineError::Sync(format!("the snapshot holds op {seq} but was given as {}", at.seq)));
        }
        lib.journal_mut().install_snapshot(bytes.as_bytes(), seq).map_err(|e| EngineError::Sync(format!("can't install the snapshot: {e}")))?;
        for warning in catalog.repair() {
            log::warn!("sync snapshot: {warning}");
        }
        catalog.set_read_only(self.catalog.is_read_only());
        catalog.revision = crate::library::next_load_revision();
        self.catalog = catalog;
        self.media.clear_sources();
        #[cfg(not(target_arch = "wasm32"))]
        self.faces.library_changed();
        self.activity.library_changed();
        self.undo.clear();
        self.redo.clear();
        self.interaction = None;
        self.pending_log.clear();
        self.selection.ids.retain(|id| self.catalog.photo(*id).is_some());
        self.selection.active = self.selection.active.filter(|id| self.catalog.photo(*id).is_some());
        self.refresh_view();
        self.library_generation = crate::LIBRARY_GEN.fetch_add(1, Ordering::Relaxed);
        self.replica.state.position = at;
        self.replica.state.last_acked = self.replica.state.last_acked.max(at.seq);
        self.replica.state.acked = at;
        self.sync_save()?;
        Ok(at)
    }

    /// Save what this device remembers (`<library>/.sync/state.json`), atomically.
    pub fn sync_save(&mut self) -> Result<()> {
        let dir = self.sync_dir()?;
        let json = serde_json::to_vec_pretty(&self.replica.state).map_err(|e| EngineError::Sync(e.to_string()))?;
        write_atomically(&dir.join("state.json"), &json).map_err(|e| EngineError::Sync(format!("can't save sync state: {e}")))
    }

    /// Whether the log must be kept whole for the sync client: records the hub has not
    /// acknowledged are the outgoing queue, and a snapshot (which empties the log) would lose
    /// them. Compaction is then delayed; the client acks as it sends.
    pub(crate) fn sync_keeps_log(&self) -> bool {
        self.replica.attached && self.library.as_ref().is_some_and(|l| l.journal().seq() > self.replica.state.last_acked)
    }

    /// `<library>/.sync` (`Err` without an on-disk library: the browser has no such file).
    fn sync_dir(&self) -> Result<PathBuf> {
        let lib = self.library.as_ref().ok_or_else(|| EngineError::Sync("no library is open".into()))?;
        if !lib.on_disk {
            return Err(EngineError::Sync("sync needs a library on disk".into()));
        }
        Ok(lib.dir.join(".sync"))
    }
}

fn advance(position: Position, record: &Record) -> Result<Position> {
    position.advance(record).map_err(|e: ProtoError| EngineError::Sync(e.to_string()))
}

/// Whether the library at `library_dir` was left read-only by the last run (`.sync/state.json`):
/// the open applies it before anything at open could append a bookkeeping record.
pub(crate) fn saved_read_only(library_dir: &std::path::Path) -> bool {
    read_state(&library_dir.join(".sync")).ok().flatten().is_some_and(|s| s.read_only)
}

/// This device's root table: `LIB` (the library folder) plus `<library>/.sync/roots.json`
/// (`{"USERDATA": "/home/me/userdata", …}`, device-local, never synced).
fn read_roots(dir: &std::path::Path, library_dir: &str) -> Roots {
    let mut roots = Roots::new(library_dir);
    let Ok(bytes) = std::fs::read(dir.join("roots.json")) else { return roots };
    match serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&bytes) {
        Ok(map) => {
            for (name, path) in map {
                roots = roots.with(&name, &path);
            }
        }
        Err(e) => log::warn!("sync: roots.json: {e}; only the library root is used"),
    }
    roots
}

fn read_state(dir: &std::path::Path) -> std::io::Result<Option<SyncState>> {
    match std::fs::read(dir.join("state.json")) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(state) => Ok(Some(state)),
            Err(e) => Err(std::io::Error::other(format!("state.json: {e}"))),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Replace `path` atomically: a crash leaves the old file or the new one, never a mix.
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}
