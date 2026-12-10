//! The UI-free half of the desktop sync wiring: a state machine that turns the sync client's
//! events into the engine calls the app must make, and back.
//!
//! Every decision that is easy to get wrong (catch-up, a hub that lost its tail, a lease lost to
//! another device, a handover that must flush first, a resend after a reconnect) lives here, with
//! its tests. The app performs the returned [`Action`]s on the open `Session` and the concrete
//! `SyncClient`; nothing here touches a socket, a file or a library.
//!
//! Ordering rules that the tests pin:
//! * a lost lease saves a **conflict copy before** anything asks for a snapshot (the snapshot
//!   replaces the log, the unsent records in it are the copy's reason to exist);
//! * a handover answers `accept` only once the hub has acknowledged our head; a still-pending
//!   queue is flushed first, and the answer goes out after `HANDOVER_ANSWER_MS` regardless (the
//!   hub gives up at 10 s);
//! * the first holder seeds an empty hub with its snapshot instead of pushing records an empty
//!   hub has no `prev` for.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod credentials;
pub mod files;

use lightcraft_sync_proto::{DeviceId, DeviceInfo, FileRef, IDLE_MS, LeaseInfo, Position, Record};

/// The engine's sync state, as the glue needs it. `acked` carries the hub's checksum at
/// `last_acked.seq`, which a push's `prev` must have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Local {
    pub position: Position,
    pub acked: Position,
    pub read_only: bool,
    pub has_library: bool,
}

impl Local {
    /// Records this device holds that the hub has not acknowledged.
    pub fn pending(&self) -> u64 {
        self.position.seq.saturating_sub(self.acked.seq)
    }
}

/// What the app must do, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Apply the holder's records to the open catalog (`Session::apply_remote`).
    ApplyRecords(Vec<Record>),
    /// Replace the catalog with the hub's snapshot (`Session::install_snapshot`).
    InstallSnapshot {
        at: Position,
        snap: String,
    },
    /// Refuse local edits (or allow them again).
    SetReadOnly(bool),
    /// Ask the hub for a whole snapshot.
    WantSnapshot,
    /// Ask the hub for the records we lack (a snapshot only if they do not chain onto us).
    CatchUp,
    /// Save the local `catalog.snap`/`catalog.log` under `.sync/conflicts/` before a resync.
    /// Its records after the acknowledged `seq` can be re-applied once the lease is held
    /// (`sync.reapplyConflicts`).
    SaveConflictCopy {
        epoch: u64,
    },
    /// Push the records after `from` (`Session::sync_records_since(from.seq)`).
    ResendFrom {
        from: Position,
    },
    /// Upload a portable snapshot: the hub has none (fresh hub) and we hold the lease.
    SeedSnapshot,
    RequestLease {
        travel: bool,
    },
    ReleaseLease {
        at: Position,
    },
    AnswerHandover {
        to: DeviceId,
        accept: bool,
    },
    ForceLease,
}

/// What the Sync panel shows.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub connected: bool,
    /// When this device last connected to the hub, on the caller's clock (the `now_ms` it passes:
    /// the desktop passes monotonic milliseconds, so the panel subtracts from the same clock).
    pub last_seen_ms: Option<u64>,
    /// The hub's lease, if any.
    pub lease: Option<LeaseInfo>,
    pub holder_is_us: bool,
    pub travel: bool,
    /// Our fencing epoch while we hold the lease.
    pub epoch: Option<u64>,
    pub devices: Vec<DeviceInfo>,
    /// A handover this device must ask the person about.
    pub handover: Option<(DeviceId, String)>,
    pub last_error: Option<String>,
    pub hub_head: Position,
    /// A Welcome was seen: `hub_head` is the hub's answer, not a default.
    pub hub_head_known: bool,
}

impl Status {
    pub fn pending(&self, local: &Local) -> u64 {
        local.pending()
    }

    /// The holder has not written for `IDLE_MS`: a request is granted without waking it.
    pub fn holder_idle(&self, now_ms: u64) -> bool {
        self.lease.as_ref().is_some_and(|l| match l.last_write_at {
            Some(at) => now_ms.saturating_sub(at) >= IDLE_MS,
            None => true,
        })
    }

    /// The holder is not connected (a force take is the way in).
    pub fn holder_offline(&self) -> bool {
        let Some(lease) = &self.lease else { return false };
        match self.devices.iter().find(|d| d.device == lease.holder) {
            Some(d) => !d.online,
            None => true,
        }
    }

    pub fn holder_name(&self) -> String {
        self.lease.as_ref().map(|l| l.holder_name.clone()).unwrap_or_default()
    }
}

/// How long the app waits for the hub to acknowledge the head before answering a handover.
pub const HANDOVER_ANSWER_MS: u64 = 8_000;
/// A lease request from an edit attempt is not repeated more often than this.
const ASK_EVERY_MS: u64 = 15_000;
/// A lost lease is asked for again by itself (this device was writing: a seed, an import), doubling
/// the wait up to the cap. Only while nobody holds it, so a live holder is never fought.
const REACQUIRE_MS: u64 = 2_000;
const REACQUIRE_MAX_MS: u64 = 30_000;

/// Files a scan hashed, waiting for a writable moment. The hub only accepts announcements from the
/// lease holder, and a scan often outlives the lease: a 50 GB seed went read-only with 1600 files
/// hashed but never announced, and the app had marked all of them known, so they were lost until a
/// restart. They wait here instead, and go out in full once the lease is back.
#[derive(Default)]
pub struct AnnounceQueue {
    queued: Vec<FileRef>,
}

impl AnnounceQueue {
    /// Everything to announce now. Empty while this device may not write; nothing is dropped.
    pub fn ready(&mut self, holder: bool) -> Vec<FileRef> {
        if holder { std::mem::take(&mut self.queued) } else { Vec::new() }
    }

    pub fn add(&mut self, files: Vec<FileRef>) {
        self.queued.extend(files);
    }

    pub fn len(&self) -> usize {
        self.queued.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queued.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Flush {
    Handover { to: DeviceId },
    Release,
}

/// The state machine. One per open paired library.
pub struct Glue {
    local: Local,
    status: Status,
    device: DeviceId,
    /// A handover (or travel check-in) waiting for the ack of our head.
    flush: Option<(Flush, u64)>,
    asked_at: Option<u64>,
    /// A lease we lost and want back: when to ask (caller's clock) and the current wait.
    reacquire: Option<(u64, u64)>,
    /// A snapshot this device asked for to repair a divergence: an older one is then installed
    /// on purpose, not refused like the hub's unsolicited catch-up answer to an ahead library.
    replace_wanted: bool,
}

impl Default for Glue {
    fn default() -> Self {
        Self::new()
    }
}

impl Glue {
    pub fn new() -> Glue {
        Glue {
            local: Local::default(),
            status: Status::default(),
            device: DeviceId(String::new()),
            flush: None,
            asked_at: None,
            reacquire: None,
            replace_wanted: false,
        }
    }

    /// Our device id, from the pairing credentials: `lease_state` tells our own lease by it.
    pub fn set_device(&mut self, device: DeviceId) {
        self.device = device;
    }

    pub fn local(&self) -> Local {
        self.local
    }

    /// Take the engine's state (after attach, an apply or a snapshot install).
    pub fn set_local(&mut self, local: Local) {
        self.local = local;
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// The handover accepted from the panel.
    pub fn answer_handover(&mut self, accept: bool, now_ms: u64) -> Vec<Action> {
        let Some((to, _)) = self.status.handover.take() else { return Vec::new() };
        if !accept {
            self.flush = None;
            return vec![Action::AnswerHandover { to, accept: false }];
        }
        self.start_flush(Flush::Handover { to }, now_ms)
    }

    /// The hub's Welcome: catch up, or notice the hub lost its tail.
    pub fn connected(&mut self, now_ms: u64, head: Position, lease: Option<LeaseInfo>, devices: Vec<DeviceInfo>) -> Vec<Action> {
        self.status.connected = true;
        self.status.last_seen_ms = Some(now_ms);
        self.status.devices = devices;
        self.status.hub_head = head;
        self.status.hub_head_known = true;
        self.status.last_error = None;
        let mut actions = self.lease_state(lease, now_ms);
        if self.local.has_library {
            if head.seq > self.local.position.seq {
                // the hub holds records we lack: it sends them after our `have`
            } else if head.seq == self.local.position.seq {
                if head.checksum != self.local.position.checksum {
                    // same seq, another chain: neither side is newer. A snapshot is the only way
                    // back; whatever was never acknowledged goes aside just before it lands
                    // (`snapshot`), never silently.
                    self.replace_wanted = true;
                    actions.push(Action::WantSnapshot);
                }
            } else if head.seq == self.local.acked.seq && head.checksum != self.local.acked.checksum {
                // Our extra records were written on another chain than the hub's at the same
                // seq (a hub restored from elsewhere): pushing them would graft two chains.
                // True divergence: take the hub's snapshot, and set the local records aside just
                // before it lands (`snapshot`) — never silently.
                self.replace_wanted = true;
                actions.push(Action::WantSnapshot);
            } else if self.status.holder_is_us {
                // the hub lost its tail (a fresh hub, or a restored one): seed it from ours, or
                // push the records it lacks
                if head == Position::ZERO {
                    actions.push(Action::SeedSnapshot);
                    self.status.hub_head = self.local.position;
                } else {
                    actions.push(Action::ResendFrom { from: head });
                }
            } else {
                // Our catalog is ahead of the hub (written outside sync: the official app, or an
                // offline edit whose push never happened). Its snapshot must never replace ours:
                // ask for the lease and push; while another device holds it, stay read-only and
                // keep the local changes. `snapshot` refuses an older snapshot on top of this.
                actions.push(Action::RequestLease { travel: false });
                self.wants_lease(now_ms);
                self.replace_wanted = false;
            }
            if self.status.holder_is_us && self.local.pending() > 0 && head.seq >= self.local.position.seq {
                // a holder with unsent records (an ack lost to a reconnect): push them from the
                // hub's own position; a reboot that lost the hub's tail is above
                actions.push(Action::ResendFrom { from: self.local.acked });
            }
        }
        actions
    }

    pub fn disconnected(&mut self, why: String) -> Vec<Action> {
        self.status.connected = false;
        self.status.last_error = (!why.is_empty()).then_some(why);
        // the lease keeper emits LeaseLost itself when the deadline passes
        Vec::new()
    }

    /// Records arrived from the hub.
    pub fn records(&mut self, prev: Position, items: Vec<Record>) -> Vec<Action> {
        if !self.local.has_library {
            return Vec::new();
        }
        if prev != self.local.position {
            return vec![Action::WantSnapshot];
        }
        if items.is_empty() {
            return Vec::new();
        }
        let mut at = prev;
        for record in &items {
            match at.advance(record) {
                Ok(next) => at = next,
                Err(_) => return vec![Action::WantSnapshot],
            }
        }
        self.local.position = at;
        if at.seq >= self.status.hub_head.seq {
            self.status.hub_head = at;
        }
        vec![Action::ApplyRecords(items)]
    }

    /// The engine applied a batch: its position is now this.
    pub fn applied(&mut self, position: Position) -> Vec<Action> {
        self.local.position = position;
        self.answer_flush_if_done()
    }

    /// The hub acknowledged everything up to `at`.
    pub fn acked(&mut self, at: Position) -> Vec<Action> {
        if at.seq >= self.local.acked.seq {
            self.local.acked = at;
        }
        if at.seq >= self.status.hub_head.seq {
            self.status.hub_head = at;
        }
        self.answer_flush_if_done()
    }

    /// The hub granted (or renewed) our lease.
    ///
    /// The hub answers every renewal with the same `LeaseGranted`; a renewal of the epoch we
    /// already hold changes nothing (the live test re-seeded a 15 MB snapshot, and compacted the
    /// local catalog, every 15 s). A full snapshot goes up only when the hub has none at all;
    /// otherwise only the records it lacks.
    pub fn lease_granted(&mut self, epoch: u64, travel: bool) -> Vec<Action> {
        if self.status.holder_is_us && self.status.epoch == Some(epoch) && self.status.travel == travel {
            return Vec::new();
        }
        self.reacquire = None;
        self.status.holder_is_us = true;
        self.status.epoch = Some(epoch);
        self.status.travel = travel;
        self.local.read_only = false;
        let mut actions = vec![Action::SetReadOnly(false)];
        if self.status.hub_head_known && self.status.hub_head == Position::ZERO && self.local.position != Position::ZERO {
            actions.push(Action::SeedSnapshot);
            // the seed's ack moves the head; until then nothing asks for a second one
            self.status.hub_head = self.local.position;
        } else if self.status.hub_head_known && self.status.hub_head.seq < self.local.position.seq {
            // (the hub's head is known whenever connected() ran; the check keeps a ZERO default
            // from being read as an empty hub)
            // Ahead of the hub: push the records it lacks, from its own head. When the log no
            // longer holds them (a compaction past that point) the app sends a snapshot instead,
            // which the hub takes because our position is newer than its head.
            actions.push(Action::ResendFrom { from: self.status.hub_head });
        } else if self.local.pending() > 0 {
            actions.push(Action::ResendFrom { from: self.local.acked });
        }
        actions
    }

    pub fn lease_denied(&mut self, holder: Option<LeaseInfo>, reason: String) -> Vec<Action> {
        if let Some(holder) = holder
            && holder.holder != self.device
        {
            // a denial that still names our own expired lease (the hub's lock delay) is not a live
            // holder: `reacquire_lease` must keep asking, or the library stays read-only for good
            self.status.lease = Some(holder);
        }
        self.status.last_error = Some(reason);
        Vec::new()
    }

    /// The hub's lease broadcast.
    pub fn lease_state(&mut self, lease: Option<LeaseInfo>, _now_ms: u64) -> Vec<Action> {
        let mine = lease.as_ref().is_some_and(|l| l.holder == self.device);
        if mine {
            self.status.epoch = lease.as_ref().map(|l| l.epoch);
        }
        self.status.lease = lease;
        if mine {
            self.status.holder_is_us = true;
            self.reacquire = None;
            self.local.read_only = false;
            vec![Action::SetReadOnly(false)]
        } else {
            self.status.holder_is_us = false;
            self.status.epoch = None;
            self.status.travel = false;
            if self.local.has_library && !self.local.read_only {
                self.local.read_only = true;
                vec![Action::SetReadOnly(true)]
            } else {
                Vec::new()
            }
        }
    }

    /// Another device took the lease (expired, force-taken, handed over): keep the records, save
    /// them aside, resync. Ask for the lease back by ourselves: a seed or an import must not stay
    /// read-only until someone clicks.
    pub fn lease_lost(&mut self, epoch: u64, _reason: String, now_ms: u64) -> Vec<Action> {
        if self.status.epoch != Some(epoch) {
            return Vec::new();
        }
        self.status.holder_is_us = false;
        self.status.epoch = None;
        self.status.travel = false;
        self.flush = None;
        self.local.read_only = true;
        if self.status.lease.as_ref().is_some_and(|l| l.holder == self.device) {
            // our own lease is gone: the panel must not still show it as held
            self.status.lease = None;
        }
        self.reacquire = Some((now_ms + REACQUIRE_MS, REACQUIRE_MS));
        let mut actions = Vec::new();
        if self.local.has_library && self.local.pending() > 0 {
            actions.push(Action::SaveConflictCopy { epoch });
        }
        actions.push(Action::SetReadOnly(true));
        if self.local.pending() > 0 {
            // our unsent records are in the log the snapshot replaces
            actions.push(Action::WantSnapshot);
        } else {
            // nothing of ours to lose: the hub's records from our position are enough (a snapshot
            // here cost 14.79 MB on each of three read-only flips in the copy test)
            actions.push(Action::CatchUp);
        }
        actions
    }

    /// The hub (or the holder) asks for the lease. `auto`: no user question; flush and accept.
    pub fn handover_prompt(&mut self, from: DeviceId, from_name: String, auto: bool, now_ms: u64) -> Vec<Action> {
        if auto {
            self.status.handover = None;
            return self.start_flush(Flush::Handover { to: from }, now_ms);
        }
        self.status.handover = Some((from, from_name));
        Vec::new()
    }

    /// The app reconnected and was told to resend what the hub lacks.
    /// The hub asks for the records after `from` (it lost its tail, or restored an older copy):
    /// push them when this device holds the lease. `from` is the hub's own position, so this also
    /// resends records this device believes acknowledged.
    pub fn resend(&mut self, from: Position) -> Vec<Action> {
        if !self.status.holder_is_us || !self.local.has_library || from.seq >= self.local.position.seq {
            return Vec::new();
        }
        vec![Action::ResendFrom { from }]
    }

    pub fn snapshot(&mut self, at: Position, snap: String) -> Vec<Action> {
        if self.local.has_library && at.seq < self.local.position.seq {
            // An older snapshot must never replace a newer catalog (the 2026-12-08 incident:
            // installing the hub's 1656 put a 1658 library back). The hub sends one anyway after
            // Welcome; as holder, seed it instead; otherwise ask for the lease and push — unless
            // this device asked for it to repair a divergence (the local records are copied aside).
            if self.status.holder_is_us {
                return vec![Action::SeedSnapshot];
            }
            if !self.replace_wanted {
                self.wants_lease(0);
                return vec![Action::RequestLease { travel: false }];
            }
        }
        self.replace_wanted = false;
        let mut actions = Vec::new();
        if self.local.has_library && !self.status.holder_is_us && self.local.pending() > 0 && at != self.local.position {
            // True divergence: the hub holds records this device lacks and the device holds its
            // own beyond them. The snapshot is the way back, but the local records are this
            // device's only copy: save them aside (the app shows where, and re-applies them).
            actions.push(Action::SaveConflictCopy { epoch: 0 });
        }
        self.status.hub_head = at;
        self.local.position = at;
        self.local.acked = at;
        actions.push(Action::InstallSnapshot { at, snap });
        actions
    }

    /// The person asked to edit (the panel's button): ask for the lease.
    pub fn request_edit(&mut self, now_ms: u64) -> Vec<Action> {
        if self.status.holder_is_us || !self.status.connected || !self.local.has_library {
            return Vec::new();
        }
        if self.asked_at.is_some_and(|at| now_ms.saturating_sub(at) < ASK_EVERY_MS) {
            return Vec::new();
        }
        self.asked_at = Some(now_ms);
        vec![Action::RequestLease { travel: false }]
    }

    /// This device has work it must send (files hashed for the seed, records it appended while it
    /// could not write): ask for the lease when nobody holds it, and keep asking with a backoff
    /// until this device holds it.
    pub fn wants_lease(&mut self, now_ms: u64) {
        if self.status.holder_is_us || self.reacquire.is_some() {
            return;
        }
        self.reacquire = Some((now_ms + REACQUIRE_MS, REACQUIRE_MS));
    }

    /// This device asked for the lease and nobody holds it: the grant may come at any moment, so
    /// files the hub has and this device lacks must wait — a path this device deleted would come
    /// back the moment it is fetched, and the scan that follows would then find it present and
    /// never tell the hub it is gone (the 6 test photos on the real library came back exactly
    /// that way). A live holder ends the wait: it is not this device's tree that decides.
    pub fn waiting_for_lease(&self) -> bool {
        self.reacquire.is_some() && !self.status.holder_is_us && self.status.lease.is_none()
    }

    /// An edit was attempted while read-only: ask for the lease when nobody holds it, or when the
    /// holder looks idle. `now_ms` is the caller's timer clock (the request throttle), `wall_ms`
    /// unix milliseconds (the hub stamps the holder's last write with its wall clock).
    pub fn edit_attempt(&mut self, now_ms: u64, wall_ms: u64) -> Vec<Action> {
        let free = self.status.lease.is_none();
        if self.local.read_only && (free || self.status.holder_idle(wall_ms)) { self.request_edit(now_ms) } else { Vec::new() }
    }

    pub fn force_take(&mut self) -> Vec<Action> {
        self.status.last_error = None;
        vec![Action::ForceLease]
    }

    pub fn take_offline(&mut self) -> Vec<Action> {
        if self.status.holder_is_us {
            return Vec::new();
        }
        vec![Action::RequestLease { travel: true }]
    }

    /// "Check in": give the travel lease back once everything is acknowledged.
    pub fn check_in(&mut self, now_ms: u64) -> Vec<Action> {
        if !self.status.holder_is_us {
            return Vec::new();
        }
        if self.local.pending() == 0 {
            self.local.read_only = true;
            return vec![Action::ReleaseLease { at: self.local.position }, Action::SetReadOnly(true)];
        }
        self.start_flush(Flush::Release, now_ms)
    }

    /// Per-frame timers: a handover the hub stops waiting for is answered anyway, and a lease we
    /// lost is asked for again once nobody holds it.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Action> {
        let mut actions = self.reacquire_lease(now_ms);
        let Some((flush, deadline)) = self.flush.clone() else { return actions };
        if now_ms < deadline {
            return actions;
        }
        self.flush = None;
        actions.extend(self.finish_flush(flush));
        actions
    }

    /// Ask again for a lost lease while it is free, backing off so a hub that keeps refusing (its
    /// lock delay, a pending handover) is not asked every frame. A live holder stops it: this never
    /// fights another device for the lease.
    fn reacquire_lease(&mut self, now_ms: u64) -> Vec<Action> {
        let Some((due, wait)) = self.reacquire else { return Vec::new() };
        if self.status.holder_is_us {
            self.reacquire = None;
            return Vec::new();
        }
        if !self.status.connected || !self.local.has_library || self.status.lease.is_some() || now_ms < due {
            return Vec::new();
        }
        let wait = (wait * 2).min(REACQUIRE_MAX_MS);
        self.reacquire = Some((now_ms + wait, wait));
        vec![Action::RequestLease { travel: false }]
    }

    /// Keep the lease bookkeeping for a handover we answered: wait for the ack of our head.
    fn start_flush(&mut self, flush: Flush, now_ms: u64) -> Vec<Action> {
        if self.local.pending() == 0 {
            return self.finish_flush(flush);
        }
        self.flush = Some((flush, now_ms + HANDOVER_ANSWER_MS));
        vec![Action::ResendFrom { from: self.local.acked }]
    }

    fn answer_flush_if_done(&mut self) -> Vec<Action> {
        let Some((flush, _)) = self.flush.clone() else { return Vec::new() };
        if self.local.pending() > 0 {
            return Vec::new();
        }
        self.flush = None;
        self.finish_flush(flush)
    }

    fn finish_flush(&mut self, flush: Flush) -> Vec<Action> {
        match flush {
            Flush::Handover { to } => {
                self.status.holder_is_us = false;
                self.status.epoch = None;
                self.local.read_only = true;
                vec![Action::AnswerHandover { to, accept: true }, Action::SetReadOnly(true)]
            }
            Flush::Release => {
                self.local.read_only = true;
                vec![Action::ReleaseLease { at: self.local.position }, Action::SetReadOnly(true)]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_sync_proto::{LEASE_TTL_MS, Record};

    fn record(seq: u64) -> Record {
        Record { seq, line: format!("{{\"seq\":{seq}}}") }
    }

    fn chain(from: Position, seqs: std::ops::RangeInclusive<u64>) -> (Position, Vec<Record>) {
        let mut at = from;
        let mut items = Vec::new();
        for seq in seqs {
            let r = record(seq);
            at = at.advance(&r).unwrap();
            items.push(r);
        }
        (at, items)
    }

    fn holder(glue: &mut Glue, epoch: u64, position: Position, acked: Position) {
        glue.set_device(DeviceId("me".into()));
        glue.set_local(Local { position, acked, read_only: false, has_library: true });
        let lease =
            LeaseInfo { holder: DeviceId("me".into()), holder_name: "Desk".into(), epoch, travel: false, expires_at: None, last_write_at: None };
        let head = Position { seq: position.seq, checksum: position.checksum };
        let _ = glue.connected(1_000, head, Some(lease), Vec::new());
        glue.lease_granted(epoch, false);
    }

    #[test]
    fn catch_up_asks_for_a_snapshot_only_when_the_chains_disagree() {
        let (at, items) = chain(Position::ZERO, 1..=3);
        let mut g = Glue::new();
        g.set_local(Local { position: at, acked: at, read_only: true, has_library: true });
        // the hub is ahead: it sends the records after our have, nothing to ask
        let ahead = Position { seq: 9, checksum: 77 };
        assert!(g.connected(1_000, ahead, None, Vec::new()).is_empty());
        // the same seq with another checksum: only a snapshot settles it
        let other = Position { seq: 3, checksum: at.checksum.wrapping_add(1) };
        assert!(g.connected(1_000, other, None, Vec::new()).contains(&Action::WantSnapshot));
        // the same position: silent
        assert!(g.connected(1_000, at, None, Vec::new()).is_empty());
        let _ = items;
    }

    #[test]
    fn a_holder_ahead_of_the_hub_resends_or_seeds_it() {
        let (at, _) = chain(Position::ZERO, 1..=4);
        let mut g = Glue::new();
        holder(&mut g, 7, at, at);
        // a fresh hub: seed it from our snapshot
        let ours =
            LeaseInfo { holder: DeviceId("me".into()), holder_name: "Desk".into(), epoch: 7, travel: false, expires_at: None, last_write_at: None };
        let seeded = g.connected(1_000, Position::ZERO, Some(ours.clone()), Vec::new());
        assert!(seeded.contains(&Action::SeedSnapshot), "{seeded:?}");
        // a hub that lost its tail but knows some: push the records it lacks
        let lost = Position { seq: 2, checksum: 5 };
        let actions = g.connected(1_000, lost, Some(LeaseInfo { epoch: 7, ..ours.clone() }), Vec::new());
        assert!(actions.contains(&Action::ResendFrom { from: lost }), "the records the hub lost go again: {actions:?}");
        assert!(!actions.contains(&Action::SeedSnapshot), "a hub that knows a head is not seeded");
        // a library ahead of the hub is authoritative for what it holds: it asks for the lease
        // and never takes an older snapshot (the hub sends one; `snapshot` refuses it)
        let mut r = Glue::new();
        r.set_local(Local { position: at, acked: Position::ZERO, read_only: true, has_library: true });
        assert_eq!(
            r.connected(1_000, Position { seq: 0, checksum: 0 }, None, Vec::new()),
            vec![Action::RequestLease { travel: false }],
            "an empty hub is seeded from the library, not the other way round"
        );
        let mut r = Glue::new();
        r.set_local(Local { position: at, acked: Position::ZERO, read_only: true, has_library: true });
        assert_eq!(
            r.connected(1_000, Position { seq: 2, checksum: 5 }, None, Vec::new()),
            vec![Action::RequestLease { travel: false }],
            "a hub behind us does not get to replace our catalog with its snapshot"
        );
        // the same seq with another chain is not "ahead": that one still needs a snapshot
        let mut r = Glue::new();
        r.set_local(Local { position: at, acked: at, read_only: true, has_library: true });
        assert_eq!(r.connected(1_000, Position { seq: at.seq, checksum: 77 }, None, Vec::new()), vec![Action::WantSnapshot]);
    }

    #[test]
    fn a_catalog_ahead_of_the_hub_pushes_from_the_hubs_head_and_refuses_its_snapshot() {
        // The 2026-12-08 incident: the official app wrote two records (an import and a version)
        // to a library at 1656 while sync was off; reopened, its position was 1658 and the hub
        // 1656. It used to install the hub's snapshot at 1656 and set 1658 aside.
        let (base, _) = chain(Position::ZERO, 1..=3);
        let (mine, _) = chain(base, 4..=5);
        let mut g = Glue::new();
        g.set_device(DeviceId("me".into()));
        g.set_local(Local { position: mine, acked: base, read_only: true, has_library: true });
        let actions = g.connected(1_000, base, None, Vec::new());
        assert_eq!(actions, vec![Action::RequestLease { travel: false }]);
        // the hub's snapshot arrives before the grant: refused, the request stands
        assert_eq!(g.snapshot(base, "{}".into()), vec![Action::RequestLease { travel: false }]);
        assert_eq!(g.local().position, mine, "the local position never moves down");
        // the grant pushes exactly what the hub lacks, from the hub's own head
        assert_eq!(g.lease_granted(7, false), vec![Action::SetReadOnly(false), Action::ResendFrom { from: base }]);
        // once it is holder, an older snapshot means the records do not chain: seed instead
        assert_eq!(g.snapshot(base, "{}".into()), vec![Action::SeedSnapshot]);
        assert_eq!(g.local().position, mine);
    }

    #[test]
    fn a_catalog_ahead_waits_read_only_while_another_device_holds_the_lease() {
        let (base, _) = chain(Position::ZERO, 1..=3);
        let (mine, _) = chain(base, 4..=5);
        let other = LeaseInfo {
            holder: DeviceId("laptop".into()),
            holder_name: "Laptop".into(),
            epoch: 9,
            travel: false,
            expires_at: None,
            last_write_at: None,
        };
        let mut g = Glue::new();
        g.set_device(DeviceId("me".into()));
        g.set_local(Local { position: mine, acked: base, read_only: false, has_library: true });
        let actions = g.connected(1_000, base, Some(other.clone()), Vec::new());
        assert!(actions.contains(&Action::SetReadOnly(true)), "{actions:?}");
        assert!(actions.contains(&Action::RequestLease { travel: false }), "{actions:?}");
        // refused: the records stay local, the device stays read-only, nothing is finished with
        let _ = g.lease_denied(Some(other.clone()), "the holder is editing".into());
        assert_eq!(g.local().position, mine);
        assert!(g.tick(1_000 + REACQUIRE_MS * 20).is_empty(), "never fight a live holder");
        // the holder left: the retry goes out by itself, and the grant pushes our records
        let _ = g.lease_state(None, 2_000);
        assert!(g.tick(1_000 + REACQUIRE_MS - 1).is_empty(), "the first retry waits its backoff");
        assert_eq!(g.tick(1_000 + REACQUIRE_MS), vec![Action::RequestLease { travel: false }]);
        assert_eq!(g.lease_granted(10, false), vec![Action::SetReadOnly(false), Action::ResendFrom { from: base }]);
    }

    #[test]
    fn true_divergence_sets_the_local_records_aside_before_the_hub_replaces_them() {
        // Same seq, another chain: the hub's snapshot is the way back, but our unacknowledged
        // records are copied aside just before it lands.
        let (base, _) = chain(Position::ZERO, 1..=3);
        let (mine, _) = chain(base, 4..=4);
        let mut g = Glue::new();
        g.set_local(Local { position: mine, acked: base, read_only: true, has_library: true });
        let other = Position { seq: mine.seq, checksum: mine.checksum ^ 1 };
        assert_eq!(g.connected(1_000, other, None, Vec::new()), vec![Action::WantSnapshot]);
        assert_eq!(
            g.snapshot(other, "{}".into()),
            vec![Action::SaveConflictCopy { epoch: 0 }, Action::InstallSnapshot { at: other, snap: "{}".into() }]
        );
        // Our extra records were written on another chain than the hub's at the seq we last
        // acknowledged: pushing would graft two chains, so the hub's snapshot wins (after a copy).
        let (mine2, _) = chain(base, 4..=5);
        let hub_head = Position { seq: base.seq, checksum: base.checksum ^ 9 };
        let mut g = Glue::new();
        g.set_local(Local { position: mine2, acked: base, read_only: true, has_library: true });
        assert_eq!(g.connected(1_000, hub_head, None, Vec::new()), vec![Action::WantSnapshot]);
        assert_eq!(
            g.snapshot(hub_head, "{}".into()),
            vec![Action::SaveConflictCopy { epoch: 0 }, Action::InstallSnapshot { at: hub_head, snap: "{}".into() }],
            "an older snapshot is installed only because we asked for it"
        );
        // The hub is ahead but its snapshot would erase our unacked records (a divergence the hub
        // detects only when the chains do not line up): copied aside before it is installed.
        let (ahead, _) = chain(mine, 5..=6);
        let mut g = Glue::new();
        g.set_local(Local { position: mine, acked: base, read_only: true, has_library: true });
        assert!(g.connected(1_000, ahead, None, Vec::new()).is_empty(), "the hub's records come first");
        assert_eq!(
            g.snapshot(ahead, "{}".into()),
            vec![Action::SaveConflictCopy { epoch: 0 }, Action::InstallSnapshot { at: ahead, snap: "{}".into() }],
            "the copy is written before the catalog is replaced"
        );
        // nothing unsent: no copy, the snapshot is the ordinary catch-up
        let mut clean = Glue::new();
        clean.set_local(Local { position: base, acked: base, read_only: true, has_library: true });
        assert_eq!(clean.snapshot(ahead, "{}".into()), vec![Action::InstallSnapshot { at: ahead, snap: "{}".into() }]);
    }

    #[test]
    fn a_fresh_hub_is_seeded_once_and_renewals_never_reseed() {
        let (at, _) = chain(Position::ZERO, 1..=5);
        let mut g = Glue::new();
        g.set_device(DeviceId("me".into()));
        g.set_local(Local { position: at, acked: Position::ZERO, read_only: true, has_library: true });
        // a fresh hub, no lease: ask for it
        assert_eq!(g.connected(1_000, Position::ZERO, None, Vec::new()), vec![Action::RequestLease { travel: false }]);
        // the grant seeds the empty hub, once
        assert_eq!(g.lease_granted(3, false), vec![Action::SetReadOnly(false), Action::SeedSnapshot]);
        // renewals before the seed's ack: nothing
        for _ in 0..10 {
            assert!(g.lease_granted(3, false).is_empty(), "a renewal must not re-seed");
        }
        // the hub acks the seed, then more renewals: still nothing
        assert!(g.acked(at).is_empty());
        assert_eq!(g.status().hub_head, at);
        assert!(g.lease_granted(3, false).is_empty());
        // new local edits go up as records, never as a snapshot
        let (head, _) = chain(at, 6..=7);
        g.set_local(Local { position: head, acked: at, read_only: false, has_library: true });
        let renewed = g.lease_granted(3, false);
        assert!(renewed.is_empty(), "the feed pushes new records; a renewal does nothing: {renewed:?}");
        // a later new grant (another epoch) after a handover: records only, no snapshot
        let next = g.lease_granted(4, false);
        assert!(!next.contains(&Action::SeedSnapshot), "{next:?}");
        assert!(next.contains(&Action::ResendFrom { from: at }), "{next:?}");
    }

    #[test]
    fn a_hub_that_already_has_a_snapshot_is_never_seeded_on_a_grant() {
        let (at, _) = chain(Position::ZERO, 1..=3);
        let mut g = Glue::new();
        g.set_device(DeviceId("me".into()));
        g.set_local(Local { position: at, acked: at, read_only: true, has_library: true });
        assert!(g.connected(1_000, at, None, Vec::new()).is_empty());
        assert_eq!(g.lease_granted(9, false), vec![Action::SetReadOnly(false)]);
        assert!(g.lease_granted(9, false).is_empty());
    }

    #[test]
    fn a_granted_lease_allows_writing_and_a_foreign_one_refuses_it() {
        let (at, _) = chain(Position::ZERO, 1..=2);
        let mut g = Glue::new();
        g.set_device(DeviceId("me".into()));
        g.set_local(Local { position: at, acked: at, read_only: true, has_library: true });
        assert_eq!(g.lease_granted(5, false), vec![Action::SetReadOnly(false)]);
        assert!(!g.local().read_only);
        let other = LeaseInfo {
            holder: DeviceId("other".into()),
            holder_name: "Laptop".into(),
            epoch: 6,
            travel: false,
            expires_at: None,
            last_write_at: None,
        };
        assert_eq!(g.lease_state(Some(other), 1_000), vec![Action::SetReadOnly(true)]);
        assert!(g.status().lease.as_ref().is_some_and(|l| l.holder_name == "Laptop"));
    }

    #[test]
    fn losing_the_lease_saves_the_conflict_copy_before_asking_for_a_snapshot() {
        let (acked, _) = chain(Position::ZERO, 1..=2);
        let (head, _) = chain(acked, 3..=4);
        let mut g = Glue::new();
        holder(&mut g, 9, head, acked);
        assert_eq!(g.local().pending(), 2);
        assert_eq!(
            g.lease_lost(9, "another device took over".into(), 1_000),
            vec![Action::SaveConflictCopy { epoch: 9 }, Action::SetReadOnly(true), Action::WantSnapshot],
            "the copy comes first: the snapshot replaces the log it copies"
        );
        assert!(!g.status().holder_is_us);
        // a stale epoch (an old grant) changes nothing
        let mut g2 = Glue::new();
        holder(&mut g2, 9, head, acked);
        assert!(g2.lease_lost(8, "old".into(), 1_000).is_empty());
        // with nothing unsent the hub's records are enough, and no snapshot is fetched
        let mut g3 = Glue::new();
        holder(&mut g3, 3, head, head);
        assert_eq!(g3.lease_lost(3, "taken".into(), 1_000), vec![Action::SetReadOnly(true), Action::CatchUp]);
    }

    #[test]
    fn a_lost_lease_is_asked_for_again_by_itself_once_it_is_free() {
        let (at, _) = chain(Position::ZERO, 1..=2);
        let mut g = Glue::new();
        holder(&mut g, 4, at, at);
        let _ = g.lease_lost(4, "expired".into(), 1_000);
        // a short grace, then the request goes out
        assert!(g.tick(1_000 + REACQUIRE_MS - 1).is_empty());
        assert_eq!(g.tick(1_000 + REACQUIRE_MS), vec![Action::RequestLease { travel: false }]);
        // refused while a live holder has it: silence until the lease is free again
        let denied = LeaseInfo {
            holder: DeviceId("other".into()),
            holder_name: "Laptop".into(),
            epoch: 5,
            travel: false,
            expires_at: None,
            last_write_at: None,
        };
        let _ = g.lease_denied(Some(denied), "the holder is not answering".into());
        assert!(g.tick(1_000 + REACQUIRE_MS * 4).is_empty(), "never fight a live holder");
        // the holder left: the backoff asks again, further out each time (2 s, then 4 s, then 8 s)
        let _ = g.lease_state(None, 1_000 + REACQUIRE_MS * 4);
        let due = 1_000 + REACQUIRE_MS + REACQUIRE_MS * 2;
        assert!(g.tick(due - 1).is_empty(), "the wait doubled after the first ask");
        assert_eq!(g.tick(due), vec![Action::RequestLease { travel: false }]);
        assert!(g.tick(due + REACQUIRE_MS).is_empty());
        assert_eq!(g.tick(due + REACQUIRE_MS * 4), vec![Action::RequestLease { travel: false }]);
        // a grant ends it
        let _ = g.lease_granted(6, false);
        assert!(g.tick(1_000 + REACQUIRE_MS * 40).is_empty());
    }

    #[test]
    fn a_lock_delay_denial_naming_our_expired_lease_does_not_stop_the_retries() {
        // the hub refuses a request during its lock delay and names the lease it just expired —
        // ours. Treating that as a live holder left the library read-only until a hand request.
        let (at, _) = chain(Position::ZERO, 1..=1);
        let mut g = Glue::new();
        holder(&mut g, 4, at, at);
        let ours = g.status().lease.clone().expect("the lease we hold");
        let _ = g.lease_lost(4, "expired".into(), 1_000);
        assert_eq!(g.tick(3_000), vec![Action::RequestLease { travel: false }]);
        let _ = g.lease_denied(Some(ours), "lock delay after the holder expired".into());
        assert_eq!(g.tick(6_999), Vec::<Action>::new(), "the wait doubled");
        assert_eq!(g.tick(7_000), vec![Action::RequestLease { travel: false }], "and it asks again");
    }

    #[test]
    fn a_device_with_files_to_send_asks_for_a_free_lease() {
        // A restart that finds the lease free (an expiry before it came back) must not sit
        // read-only with a library to announce.
        let mut g = Glue::new();
        g.set_local(Local { position: Position::ZERO, acked: Position::ZERO, read_only: true, has_library: true });
        g.status.connected = true;
        assert!(g.tick(1_000).is_empty(), "nothing to send: no request");
        assert!(!g.waiting_for_lease(), "no request, no wait");
        g.wants_lease(1_000);
        assert!(g.waiting_for_lease(), "a pending request on a free lease holds downloads back");
        assert!(g.tick(1_000 + REACQUIRE_MS - 1).is_empty());
        assert_eq!(g.tick(1_000 + REACQUIRE_MS), vec![Action::RequestLease { travel: false }]);
        // somebody else took it in the meantime: silence, not a fight
        let other = LeaseInfo {
            holder: DeviceId("other".into()),
            holder_name: "Laptop".into(),
            epoch: 8,
            travel: false,
            expires_at: None,
            last_write_at: None,
        };
        let _ = g.lease_state(Some(other), 5_000);
        assert!(!g.waiting_for_lease(), "a live holder decides what the tree is: downloads go on");
        assert!(g.tick(1_000 + REACQUIRE_MS * 20).is_empty());
    }

    #[test]
    fn a_handover_flushes_the_queue_and_answers_after_the_ack() {
        let (acked, _) = chain(Position::ZERO, 1..=2);
        let (head, _) = chain(acked, 3..=3);
        let mut g = Glue::new();
        holder(&mut g, 4, head, acked);
        let from = DeviceId("phone".into());
        assert_eq!(g.handover_prompt(from.clone(), "Phone".into(), true, 10_000), vec![Action::ResendFrom { from: acked }]);
        // still unacknowledged: nothing is answered yet
        assert!(g.acked(acked).is_empty());
        // the hub has our head: accept now, go read-only
        assert_eq!(g.acked(head), vec![Action::AnswerHandover { to: from.clone(), accept: true }, Action::SetReadOnly(true)]);
        assert!(g.status().epoch.is_none());
    }

    #[test]
    fn an_idle_holder_flushes_without_asking_and_answers_even_without_an_ack() {
        let (at, _) = chain(Position::ZERO, 1..=2);
        let mut g = Glue::new();
        holder(&mut g, 4, at, at);
        let from = DeviceId("phone".into());
        // nothing unsent: the answer goes out at once, no dialog
        assert_eq!(
            g.handover_prompt(from.clone(), "Phone".into(), true, 1_000),
            vec![Action::AnswerHandover { to: from.clone(), accept: true }, Action::SetReadOnly(true)]
        );
        // with an unacknowledged record, the ack waits; after the deadline the answer goes anyway
        let (head, _) = chain(at, 3..=3);
        let mut g = Glue::new();
        holder(&mut g, 5, head, at);
        assert_eq!(g.handover_prompt(from.clone(), "Phone".into(), true, 1_000), vec![Action::ResendFrom { from: at }]);
        assert!(g.tick(1_000 + HANDOVER_ANSWER_MS - 1).is_empty());
        assert_eq!(g.tick(1_000 + HANDOVER_ANSWER_MS), vec![Action::AnswerHandover { to: from, accept: true }, Action::SetReadOnly(true)]);
    }

    #[test]
    fn an_active_holder_is_asked_and_can_refuse() {
        let (at, _) = chain(Position::ZERO, 1..=2);
        let mut g = Glue::new();
        holder(&mut g, 4, at, at);
        let from = DeviceId("phone".into());
        assert!(g.handover_prompt(from.clone(), "Phone".into(), false, 1_000).is_empty());
        assert_eq!(g.status().handover, Some((from.clone(), "Phone".into())));
        assert_eq!(g.answer_handover(false, 2_000), vec![Action::AnswerHandover { to: from, accept: false }]);
        assert!(g.status().handover.is_none());
    }

    #[test]
    fn a_resend_only_moves_records_we_own() {
        let (acked, _) = chain(Position::ZERO, 1..=2);
        let (head, _) = chain(acked, 3..=5);
        let mut g = Glue::new();
        g.set_local(Local { position: head, acked, read_only: true, has_library: true });
        assert!(g.resend(Position::ZERO).is_empty(), "a replica has nothing of the hub's to resend");
        holder(&mut g, 2, head, acked);
        assert_eq!(g.resend(acked), vec![Action::ResendFrom { from: acked }]);
        // the hub lost more than this device never sent: push from where the hub stands
        assert_eq!(g.resend(Position::ZERO), vec![Action::ResendFrom { from: Position::ZERO }]);
        let mut done = Glue::new();
        holder(&mut done, 2, head, head);
        assert!(done.resend(head).is_empty(), "nothing after the hub's own head");
    }

    #[test]
    fn records_out_of_order_ask_for_a_snapshot_and_good_ones_are_applied() {
        let (at, _) = chain(Position::ZERO, 1..=2);
        let mut g = Glue::new();
        g.set_local(Local { position: at, acked: at, read_only: true, has_library: true });
        let (_, items) = chain(at, 3..=4);
        assert_eq!(g.records(at, items.clone()), vec![Action::ApplyRecords(items.clone())]);
        let (after, _) = chain(at, 3..=4);
        assert_eq!(g.local().position, after);
        // the same records again: the position moved, so the hub must resync us
        assert_eq!(g.records(at, items), vec![Action::WantSnapshot]);
    }

    #[test]
    fn edit_attempts_ask_for_the_lease_when_the_holder_is_idle() {
        let mut g = Glue::new();
        g.set_local(Local { position: Position::ZERO, acked: Position::ZERO, read_only: true, has_library: true });
        g.status.connected = true;
        g.status.lease = Some(LeaseInfo {
            holder: DeviceId("desk".into()),
            holder_name: "Desk".into(),
            epoch: 1,
            travel: false,
            expires_at: None,
            last_write_at: Some(1_000),
        });
        // the holder wrote a second ago: an edit attempt does not pester it
        assert!(g.edit_attempt(2_000, 2_000).is_empty());
        // idle: ask, and do not ask again within the throttle window
        assert_eq!(g.edit_attempt(1_000 + IDLE_MS, 1_000 + IDLE_MS), vec![Action::RequestLease { travel: false }]);
        assert!(g.edit_attempt(1_000 + IDLE_MS + 1_000, 1_000 + IDLE_MS + 1_000).is_empty());
        assert_eq!(g.request_edit(1_000 + IDLE_MS + ASK_EVERY_MS), vec![Action::RequestLease { travel: false }]);
        let _ = LEASE_TTL_MS;
    }

    #[test]
    fn an_edit_attempt_asks_for_a_free_lease() {
        let mut g = Glue::new();
        g.set_local(Local { position: Position::ZERO, acked: Position::ZERO, read_only: true, has_library: true });
        g.status.connected = true;
        // nobody holds the lease: the first edit asks for it (monotonic and wall clocks differ)
        assert_eq!(g.edit_attempt(5_000, 1_765_000_000_000), vec![Action::RequestLease { travel: false }]);
        assert!(g.edit_attempt(6_000, 1_765_000_001_000).is_empty(), "throttled");
        // offline: nothing to ask
        let mut off = Glue::new();
        off.set_local(Local { position: Position::ZERO, acked: Position::ZERO, read_only: true, has_library: true });
        assert!(off.edit_attempt(5_000, 1_765_000_000_000).is_empty());
    }

    #[test]
    fn a_snapshot_installs_and_moves_the_position() {
        let (at, _) = chain(Position::ZERO, 1..=7);
        let mut g = Glue::new();
        g.set_local(Local { position: Position::ZERO, acked: Position::ZERO, read_only: true, has_library: true });
        let actions = g.snapshot(at, "{}".into());
        assert_eq!(actions, vec![Action::InstallSnapshot { at, snap: "{}".into() }]);
        assert_eq!(g.local().position, at);
        assert_eq!(g.local().pending(), 0);
    }

    #[test]
    fn a_travel_lease_checks_in_after_the_ack() {
        let (acked, _) = chain(Position::ZERO, 1..=3);
        let (head, _) = chain(acked, 4..=4);
        let mut g = Glue::new();
        g.set_local(Local { position: head, acked, read_only: false, has_library: true });
        g.lease_granted(11, true);
        assert_eq!(g.check_in(5_000), vec![Action::ResendFrom { from: acked }]);
        assert_eq!(g.acked(head), vec![Action::ReleaseLease { at: head }, Action::SetReadOnly(true)]);
    }

    #[test]
    fn files_hashed_while_read_only_are_announced_once_the_lease_is_back() {
        let mut queue = AnnounceQueue::default();
        let files: Vec<FileRef> =
            (0..1600).map(|i| FileRef { path: format!("@LIB/Originals/{i:05}.NEF"), hash: format!("{i:064x}"), size: 7 }).collect();
        // the scan starts while the lease is held: the first batch goes out
        queue.add(files[..50].to_vec());
        assert_eq!(queue.ready(true).len(), 50);
        // the lease is lost mid-scan: the rest is kept, not marked shared
        queue.add(files[50..800].to_vec());
        assert!(queue.ready(false).is_empty(), "nothing may be announced while read-only");
        queue.add(files[800..].to_vec());
        assert!(queue.ready(false).is_empty());
        assert_eq!(queue.len(), 1550);
        // the lease comes back: every held file, in scan order, once
        let sent = queue.ready(true);
        assert_eq!(sent.len(), 1550);
        assert_eq!(sent.first(), files.get(50));
        assert_eq!(sent.last(), files.last());
        assert!(queue.is_empty());
        assert!(queue.ready(true).is_empty(), "a file is announced once");
    }
}
