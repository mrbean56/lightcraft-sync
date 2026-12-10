//! Crash-safe hub state in the data directory: devices, lease epoch, record log, snapshot, files.
//!
//! Every file is replaced by writing a temp file in the same directory, fsyncing it, renaming it
//! over the old one and fsyncing the directory. The record log is append-only and fsynced per
//! batch; a batch is acknowledged only after that fsync.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use lightcraft_sync_proto::{DeviceId, DeviceKind, Position, Record};
use serde::{Deserialize, Serialize};

use crate::files::FileStore;

pub const DEVICES_FILE: &str = "devices.json";
pub const STATE_FILE: &str = "state.json";
pub const SNAPSHOT_FILE: &str = "catalog.snap";
pub const SNAPSHOT_META: &str = "snapshot.meta";
pub const RECORDS_FILE: &str = "records.log";

/// One paired device. `secret` is the per-device HMAC key (base64); the file is 0600.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceRec {
    pub device: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    pub secret: String,
    pub last_seen: u64,
    pub at: Position,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedLease {
    pub holder: DeviceId,
    pub epoch: u64,
    pub travel: bool,
    /// Unix ms; `None` for a travel lease.
    pub expires_at: Option<u64>,
    pub last_write_at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PersistedState {
    pub epoch: u64,
    #[serde(default)]
    pub lease: Option<PersistedLease>,
}

pub struct Store {
    dir: PathBuf,
    records_file: File,
    /// Position after the newest record (`base` when the log is empty).
    pub head: Position,
    /// Position of the snapshot, or [`Position::ZERO`].
    pub base: Position,
    /// Records after `base`, in order; `positions[i]` is the position after `records[i]`.
    pub records: Vec<Record>,
    pub positions: Vec<Position>,
    /// The portable `catalog.snap` content, if any.
    pub snapshot: Option<String>,
    pub devices: BTreeMap<DeviceId, DeviceRec>,
    /// Last granted epoch; survives a restart so a stale holder can never look current.
    pub epoch: u64,
    /// Lease as persisted at the last grant/release, for restoring after a restart.
    pub persisted_lease: Option<PersistedLease>,
    pub files: FileStore,
}

impl Store {
    pub fn open(dir: &Path) -> io::Result<Store> {
        fs::create_dir_all(dir)?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));

        let (snapshot, base) = load_snapshot(dir)?;
        let (records, positions, head) = load_records(dir, base)?;

        let devices = load_json::<Vec<DeviceRec>>(dir, DEVICES_FILE)?.unwrap_or_default();
        let devices = devices.into_iter().map(|d| (d.device.clone(), d)).collect();
        let state = load_json::<PersistedState>(dir, STATE_FILE)?.unwrap_or_default();
        let files = FileStore::open(dir)?;

        let records_file = OpenOptions::new().create(true).append(true).mode(0o600).open(dir.join(RECORDS_FILE))?;

        Ok(Store {
            dir: dir.to_path_buf(),
            records_file,
            head,
            base,
            records,
            positions,
            snapshot,
            devices,
            epoch: state.epoch,
            persisted_lease: state.lease,
            files,
        })
    }

    /// Append records whose sequence follows [`Store::head`] (the caller validates that first).
    /// Returns the new head after a `fsync`.
    pub fn append(&mut self, items: &[Record]) -> io::Result<Position> {
        let mut head = self.head;
        let mut positions = Vec::with_capacity(items.len());
        let mut buf = Vec::new();
        for record in items {
            head = head.advance(record).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            positions.push(head);
            serde_json::to_writer(&mut buf, record).map_err(io::Error::other)?;
            buf.push(b'\n');
        }
        self.records_file.write_all(&buf)?;
        self.records_file.sync_data()?;
        self.head = head;
        self.records.extend_from_slice(items);
        self.positions.extend(positions);
        Ok(head)
    }

    /// Replace the snapshot. `at` must be the head; the retained log becomes empty.
    pub fn put_snapshot(&mut self, at: Position, snap: String) -> io::Result<()> {
        write_atomic(&self.dir, SNAPSHOT_META, &serde_json::to_vec(&at).map_err(io::Error::other)?)?;
        write_atomic(&self.dir, SNAPSHOT_FILE, snap.as_bytes())?;
        // Truncate only after the snapshot is durable. A crash in between leaves older records in
        // the log; `open` skips records at or below the snapshot position.
        self.records_file.set_len(0)?;
        self.records_file.sync_all()?;
        self.records.clear();
        self.positions.clear();
        self.base = at;
        self.head = at;
        self.snapshot = Some(snap);
        Ok(())
    }

    pub fn save_devices(&self) -> io::Result<()> {
        let list: Vec<&DeviceRec> = self.devices.values().collect();
        write_atomic(&self.dir, DEVICES_FILE, &serde_json::to_vec(&list).map_err(io::Error::other)?)
    }

    pub fn save_state(&self, lease: Option<&PersistedLease>) -> io::Result<()> {
        let state = PersistedState { epoch: self.epoch, lease: lease.cloned() };
        write_atomic(&self.dir, STATE_FILE, &serde_json::to_vec(&state).map_err(io::Error::other)?)
    }
}

fn load_snapshot(dir: &Path) -> io::Result<(Option<String>, Position)> {
    let Some(at) = load_json::<Position>(dir, SNAPSHOT_META)? else {
        return Ok((None, Position::ZERO));
    };
    let path = dir.join(SNAPSHOT_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            log::warn!("{} is missing; starting without a snapshot", path.display());
            return Ok((None, Position::ZERO));
        }
        Err(e) => return Err(e),
    };
    let snap = String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "catalog.snap is not UTF-8"))?;
    Ok((Some(snap), at))
}

fn load_records(dir: &Path, base: Position) -> io::Result<(Vec<Record>, Vec<Position>, Position)> {
    let path = dir.join(RECORDS_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new(), base)),
        Err(e) => return Err(e),
    };
    let mut records = Vec::new();
    let mut positions = Vec::new();
    let mut head = base;
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: Record =
            serde_json::from_str(line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}:{}: {e}", path.display(), i + 1)))?;
        if record.seq <= base.seq {
            // Compaction was interrupted after the snapshot and before the log was truncated.
            continue;
        }
        head = head.advance(&record).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}:{}: {e}", path.display(), i + 1)))?;
        records.push(record);
        positions.push(head);
    }
    Ok((records, positions, head))
}

fn load_json<T: for<'de> Deserialize<'de>>(dir: &Path, name: &str) -> io::Result<Option<T>> {
    let path = dir.join(name);
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let path = dir.join(name);
    let tmp = temp_path(dir, name);
    {
        let mut file = OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// A temp file no other writer can be using: two concurrent saves of the same name used to share
/// `.<name>.tmp`, so the first rename took the path and every other writer failed with ENOENT.
fn temp_path(dir: &Path, name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// [`write_atomic`] for a file saved concurrently from several threads: each save writes its own
/// temp file, then the rename only happens when `version` is newer than the last one installed
/// for this directory and name, so an older state can never replace a newer one.
pub fn write_versioned(dir: &Path, name: &str, version: u64, bytes: &[u8]) -> io::Result<()> {
    static INSTALLED: OnceLock<Mutex<HashMap<(PathBuf, String), u64>>> = OnceLock::new();
    let path = dir.join(name);
    let tmp = temp_path(dir, name);
    {
        let mut file = OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    let installed = INSTALLED.get_or_init(|| Mutex::new(HashMap::new()));
    let mut installed = installed.lock().unwrap_or_else(|e| e.into_inner());
    let last = installed.entry((dir.to_path_buf(), name.to_string())).or_insert(0);
    if version <= *last {
        let _ = fs::remove_file(&tmp);
        return Ok(());
    }
    fs::rename(&tmp, &path)?;
    *last = version;
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::INDEX_FILE;
    use std::sync::Barrier;

    /// On the repository's disk, not /tmp: these tests fsync, like the hub does.
    fn temp_dir(tag: &str) -> PathBuf {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("target").join(format!("storage-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp dir");
        path
    }

    /// Two index saves finishing together used to share `.<name>.tmp`: the first rename took it and
    /// every other writer failed with ENOENT ("cannot save the file index" in the hub log).
    #[test]
    fn concurrent_atomic_writes_all_succeed() {
        let dir = temp_dir("atomic-race");
        let payloads: Vec<Vec<u8>> = (0..16u8).map(|n| vec![n; 64 * 1024]).collect();
        let barrier = Barrier::new(payloads.len());
        let results: Vec<io::Result<()>> = std::thread::scope(|scope| {
            let handles: Vec<_> = payloads
                .iter()
                .map(|bytes| {
                    let dir = &dir;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        write_atomic(dir, INDEX_FILE, bytes)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("writer thread")).collect()
        });
        for result in &results {
            assert!(result.is_ok(), "a concurrent save failed: {result:?}");
        }
        let written = fs::read(dir.join(INDEX_FILE)).expect("the index was written");
        assert!(payloads.contains(&written), "the index is not any writer's whole payload");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A save queued behind a newer one must be dropped, not renamed over it.
    #[test]
    fn a_versioned_write_never_replaces_a_newer_one() {
        let dir = temp_dir("versioned");
        write_versioned(&dir, INDEX_FILE, 2, b"newer").expect("newer save");
        write_versioned(&dir, INDEX_FILE, 1, b"older").expect("stale save");
        assert_eq!(fs::read(dir.join(INDEX_FILE)).expect("the index"), b"newer");
        write_versioned(&dir, INDEX_FILE, 3, b"newest").expect("newest save");
        assert_eq!(fs::read(dir.join(INDEX_FILE)).expect("the index"), b"newest");
        let _ = fs::remove_dir_all(&dir);
    }
}
