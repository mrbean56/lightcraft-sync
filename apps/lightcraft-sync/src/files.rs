//! Content-addressed file store: `files/ab/cd/<sha256>` plus an index of library paths.
//!
//! Uploads are resumable: bytes land in `files/tmp/<hash>` until the last chunk, then the SHA-256
//! is verified and the file is renamed into place. A chunk write can wait on a slow disk for tens
//! of milliseconds, so the hub runs each upload's writes on its own blocking thread through an
//! [`UploadFile`] — never under the state lock and never in a connection's read loop — just as
//! [`finalize`] (fsync + a full read for the hash) and [`serve`] (a whole file to a replica) run
//! off the lock.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::STANDARD};
use lightcraft_sync_proto::{ErrorCode, FilePolicy, FileRef, HubMsg};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;

use crate::storage::write_versioned;

pub const INDEX_FILE: &str = "index.json";
/// Every removed path, kept for ever so a device that was offline still learns the removal: a
/// tombstone is only ever a path and a hash (177 originals on the real seed), never content.
pub const GONE_FILE: &str = "gone.json";

pub struct FileStore {
    dir: PathBuf,
    index: Vec<FileRef>,
    /// Paths removed by the lease holder, oldest first. A path that comes back (a file restored to
    /// where it was) is dropped from here again.
    gone: Vec<FileRef>,
    /// Bumped on every index change; a save carries it so an older index can never replace a
    /// newer one a concurrent upload wrote (see [`write_index`]).
    version: u64,
    /// Hashes whose content is complete, for [`FileStore::has`] without a `stat` per announced
    /// file: a 50-file `FileHave` under the state lock used to cost 50 disk hits on the copy test.
    present: HashSet<String>,
    /// Path announcements for hashes whose content has not arrived yet.
    pending: HashMap<String, FileRef>,
}

impl FileStore {
    pub fn open(dir: &Path) -> io::Result<FileStore> {
        fs::create_dir_all(dir.join("files/tmp"))?;
        let path = dir.join(INDEX_FILE);
        let index: Vec<FileRef> = match fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let gone: Vec<FileRef> = match fs::read(dir.join(GONE_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", dir.join(GONE_FILE).display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(FileStore {
            dir: dir.to_path_buf(),
            present: index.iter().map(|f| f.hash.clone()).collect(),
            index,
            gone,
            version: 0,
            pending: HashMap::new(),
        })
    }

    /// The files a replica with this policy should have. A phone asks for originals on demand
    /// with `FileWant`; its automatic list is the previews only.
    pub fn files(&self, policy: FilePolicy) -> Vec<FileRef> {
        match policy {
            FilePolicy::Full => self.index.clone(),
            FilePolicy::Previews => self.index.iter().filter(|f| f.path.starts_with("Previews/")).cloned().collect(),
        }
    }

    pub fn add_pending(&mut self, reference: &FileRef) {
        self.pending.entry(reference.hash.clone()).or_insert_with(|| reference.clone());
    }

    /// Add or replace an index entry; returns whether the index changed. The caller saves it.
    /// A path that was removed and comes back is no longer a tombstone.
    pub fn add_ref(&mut self, reference: FileRef) -> bool {
        if reference.path.is_empty() {
            return false;
        }
        self.gone.retain(|g| {
            let keep = g.path != reference.path;
            if !keep {
                self.version += 1;
            }
            keep
        });
        self.present.insert(reference.hash.clone());
        match self.index.iter_mut().find(|f| f.path == reference.path) {
            Some(existing) => {
                if *existing == reference {
                    false
                } else {
                    *existing = reference;
                    self.version += 1;
                    true
                }
            }
            None => {
                self.index.push(reference);
                self.version += 1;
                true
            }
        }
    }

    /// Drop a path the lease holder no longer has, keeping its content (the blob stays until no
    /// path references it: see [`gc`]) and a tombstone so a device that was offline learns about
    /// it. Returns the removed entry, or `None` when the index did not have that path.
    pub fn remove_path(&mut self, path: &str) -> Option<FileRef> {
        let at = self.index.iter().position(|f| f.path == path)?;
        let removed = self.index.remove(at);
        self.version += 1;
        // `present` is about the content on disk, not the paths: a move's new path references the
        // same blob (`has` must stay true, or the holder would be asked to send it again), and the
        // `gc` subcommand, not this, is what deletes content nothing references any more.
        self.gone.push(removed.clone());
        Some(removed)
    }

    /// Every tombstone, for a device that connects after the removal.
    pub fn gone(&self) -> &[FileRef] {
        &self.gone
    }

    /// Tombstones for these contents: a new path that reuses a removed file's bytes (a move) is
    /// announced together with the removal, removal first, so a replica trashes its copy and then
    /// takes those bytes for the new path instead of downloading them again.
    pub fn gone_with_hashes<'a>(&'a self, hashes: impl IntoIterator<Item = &'a str>) -> Vec<FileRef> {
        let hashes: HashSet<&str> = hashes.into_iter().collect();
        self.gone.iter().filter(|f| hashes.contains(f.hash.as_str())).cloned().collect()
    }

    /// The index and tombstone JSON with the version they belong to, for the caller to write off
    /// the hub's state lock (see [`write_index`]): an fsync took ten seconds on the copy test's
    /// disk while ten uploads finished, and the lease went with it.
    pub fn save_json(&self) -> io::Result<(u64, Vec<u8>, Vec<u8>)> {
        let index = serde_json::to_vec(&self.index).map_err(io::Error::other)?;
        let gone = serde_json::to_vec(&self.gone).map_err(io::Error::other)?;
        Ok((self.version, index, gone))
    }

    /// Where the store lives (the hub's data directory).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The path announced for a hash whose content has just arrived, if this device named it.
    pub fn take_pending(&mut self, hash: &str) -> Option<FileRef> {
        self.pending.remove(hash)
    }

    pub fn has(&self, hash: &str) -> bool {
        valid_hash(hash) && self.present.contains(hash)
    }

    pub fn size_of(&self, hash: &str) -> Option<u64> {
        if !valid_hash(hash) {
            return None;
        }
        fs::metadata(content_path(&self.dir, hash)).ok().map(|m| m.len())
    }

    pub fn partial_len(&self, hash: &str) -> u64 {
        fs::metadata(tmp_path(&self.dir, hash)).map(|m| m.len()).unwrap_or(0)
    }
}

/// Write the tombstones from [`FileStore::save_json`], with the same versioned write as the index.
pub fn write_gone(dir: &Path, version: u64, bytes: &[u8]) -> io::Result<()> {
    write_versioned(dir, GONE_FILE, version, bytes)
}

/// Delete stored content no index path refers to, returning `(files, bytes)` freed. The hub's own
/// data directory only: run it with the hub stopped (the `gc` subcommand refuses otherwise), never
/// during a seed, when a blob may be complete on disk while its path is still only `pending`.
pub fn gc(dir: &Path, index: &[FileRef]) -> io::Result<(u64, u64)> {
    let used: HashSet<&str> = index.iter().map(|f| f.hash.as_str()).collect();
    let (mut files, mut bytes) = (0u64, 0u64);
    let root = dir.join("files");
    let Ok(outer) = fs::read_dir(&root) else { return Ok((0, 0)) };
    for a in outer.flatten() {
        if !a.path().is_dir() || a.file_name() == "tmp" {
            continue;
        }
        let Ok(inner) = fs::read_dir(a.path()) else { continue };
        for b in inner.flatten() {
            if !b.path().is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(b.path()) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if used.contains(name.as_str()) {
                    continue;
                }
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                    && fs::remove_file(entry.path()).is_ok()
                {
                    files += 1;
                    bytes += meta.len();
                }
            }
        }
    }
    Ok((files, bytes))
}

/// What an online clean-up did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub files: u64,
    pub bytes: u64,
    /// Unreferenced blobs too young to touch. A finished upload is moved into `files/ab/cd/` just
    /// before its path enters the index, so a blob written within the grace period may still be
    /// about to be referenced.
    pub kept_recent: u64,
}

/// Clean up while the hub runs. `used` returns the hashes the index references *now*; it is called
/// twice (before and after the directory walk) so a path added during the walk is never collected.
/// Blobs younger than `min_age` are kept, which covers the last moment between the second snapshot
/// and the unlink: a just-finalized upload cannot be collected. Partial uploads in `files/tmp` are
/// never touched. Never removes a blob the index references at either read.
pub fn gc_online(dir: &Path, mut used: impl FnMut() -> Vec<String>, min_age: Duration) -> io::Result<GcReport> {
    let protected: HashSet<String> = used().into_iter().collect();
    let mut candidates: Vec<(PathBuf, String, u64, SystemTime)> = Vec::new();
    walk_blobs(dir, |path, name, meta| {
        if !protected.contains(name) {
            candidates.push((path.to_path_buf(), name.to_string(), meta.len(), meta.modified().unwrap_or(UNIX_EPOCH)));
        }
    })?;
    let protected: HashSet<String> = used().into_iter().collect();
    let now = SystemTime::now();
    let mut report = GcReport::default();
    for (path, name, bytes, modified) in candidates {
        if protected.contains(&name) {
            continue;
        }
        let recent = match now.duration_since(modified) {
            Ok(age) => age < min_age,
            // a timestamp in the future is treated as recent, never as collectable
            Err(_) => true,
        };
        if recent {
            report.kept_recent += 1;
        } else if fs::remove_file(&path).is_ok() {
            report.files += 1;
            report.bytes += bytes;
        }
    }
    Ok(report)
}

/// `(blobs, bytes)` under `files/`, ignoring partial uploads in `files/tmp`.
pub fn usage(dir: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0u64, 0u64);
    let _ = walk_blobs(dir, |_, _, meta| {
        files += 1;
        bytes += meta.len();
    });
    (files, bytes)
}

fn walk_blobs(dir: &Path, mut visit: impl FnMut(&Path, &str, &fs::Metadata)) -> io::Result<()> {
    let root = dir.join("files");
    let outer = match fs::read_dir(&root) {
        Ok(outer) => outer,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for a in outer.flatten() {
        if !a.path().is_dir() || a.file_name() == "tmp" {
            continue;
        }
        let Ok(inner) = fs::read_dir(a.path()) else { continue };
        for b in inner.flatten() {
            if !b.path().is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(b.path()) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                {
                    visit(&entry.path(), &name, &meta);
                }
            }
        }
    }
    Ok(())
}

/// One upload's temp file, opened once and written at the offsets its chunks name. The hub hands
/// these to a blocking thread per upload: the write may wait for a saturated disk, which must never
/// happen while the state lock is held (see the module docs).
pub struct UploadFile {
    file: File,
    len: u64,
    /// [`crate::hub::Config::disk_pause`]: a test's stand-in for the copy test's HDD, zero otherwise.
    pause: std::time::Duration,
}

impl UploadFile {
    /// The temp file of `hash`, kept if a previous attempt left bytes for a resume.
    pub fn open(dir: &Path, hash: &str, pause: std::time::Duration) -> io::Result<UploadFile> {
        if !valid_hash(hash) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad sha256"));
        }
        let tmp = tmp_path(dir, hash);
        if let Some(parent) = tmp.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).read(true).write(true).truncate(false).mode(0o600).open(&tmp)?;
        let len = file.metadata()?.len();
        Ok(UploadFile { file, len, pause })
    }

    /// Write one upload chunk at `offset`; a chunk before the bytes already held truncates them.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if !self.pause.is_zero() {
            std::thread::sleep(self.pause);
        }
        if offset > self.len {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("chunk at {offset} but only {} bytes held", self.len)));
        }
        if offset < self.len {
            self.file.set_len(offset)?;
        }
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(data)?;
        self.len = offset + data.len() as u64;
        Ok(())
    }
}

/// Write the JSON from [`FileStore::index_json`] (a full file plus an fsync: off the state lock).
/// Concurrent uploads save at once; the version keeps the newest index, and each save has its own
/// temp file, so no writer can fail on another's rename or install an older index over it.
pub fn write_index(dir: &Path, version: u64, bytes: &[u8]) -> io::Result<()> {
    write_versioned(dir, INDEX_FILE, version, bytes)
}

/// Flush a finished upload, verify its SHA-256 and move it into place; returns its size. Slow (an
/// fsync and a full read of the file): never run it while holding the hub's state lock, which lease
/// renewals need. Idempotent: content already in place counts as done.
pub fn finalize(dir: &Path, hash: &str) -> io::Result<u64> {
    if !valid_hash(hash) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad sha256"));
    }
    let dest = content_path(dir, hash);
    if let Ok(meta) = fs::metadata(&dest) {
        return Ok(meta.len());
    }
    let tmp = tmp_path(dir, hash);
    File::open(&tmp)?.sync_all()?;
    if sha256_file(&tmp)? != hash {
        let _ = fs::remove_file(&tmp);
        return Err(io::Error::new(io::ErrorKind::InvalidData, "sha256 mismatch"));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&tmp, &dest)?;
    Ok(fs::metadata(&dest)?.len())
}

/// Send one stored file from `offset` to a peer, chunk by chunk. Runs on a blocking thread: a
/// 200 MB file would hold the hub's state lock (and its message loop) for the whole transfer.
///
/// `credit` is the connection's download window: with flow control, one chunk is queued at a time,
/// and the next is read only once the client has written the last one. That bounds the hub's memory
/// for a download and keeps a lease broadcast from queueing behind a whole file.
pub(crate) fn serve(dir: &Path, hash: &str, offset: u64, chunk: usize, tx: &UnboundedSender<HubMsg>, credit: Option<&crate::hub::Credit>) {
    let mut cursor = offset;
    loop {
        match read_chunk(dir, hash, cursor, chunk) {
            Ok(Some((bytes, last))) => {
                let len = bytes.len() as u64;
                let data = STANDARD.encode(&bytes);
                if let Some(credit) = credit
                    && !credit.take(data.len())
                {
                    // the connection closed while waiting for the client to write
                    return;
                }
                let msg = HubMsg::FileChunk { hash: hash.to_string(), offset: cursor, data, last };
                if tx.send(msg).is_err() {
                    return;
                }
                if last {
                    return;
                }
                cursor += len;
            }
            Ok(None) => {
                let _ = tx.send(HubMsg::Error { code: ErrorCode::UnknownFile, message: "the hub does not have that file".into() });
                return;
            }
            Err(e) => {
                let _ = tx.send(HubMsg::Error { code: ErrorCode::Internal, message: format!("cannot read the file: {e}") });
                return;
            }
        }
    }
}

/// Read up to `max` bytes at `offset`; `last` is true when this reaches the end.
pub fn read_chunk(dir: &Path, hash: &str, offset: u64, max: usize) -> io::Result<Option<(Vec<u8>, bool)>> {
    if !valid_hash(hash) {
        return Ok(None);
    }
    let path = content_path(dir, hash);
    let size = match fs::metadata(&path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if offset > size {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "offset past the end of the file"));
    }
    let want = (size - offset).min(max as u64) as usize;
    let mut buf = vec![0; want];
    if want > 0 {
        let mut file = File::open(&path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf)?;
    }
    Ok(Some((buf, offset + want as u64 >= size)))
}

fn content_path(dir: &Path, hash: &str) -> PathBuf {
    dir.join("files").join(&hash[..2]).join(&hash[2..4]).join(hash)
}

fn tmp_path(dir: &Path, hash: &str) -> PathBuf {
    dir.join("files/tmp").join(hash)
}

pub fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target").join(format!("files-it-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn blob(dir: &Path, hash: &str, bytes: usize) {
        let path = content_path(dir, hash);
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(&path, vec![0u8; bytes]).expect("blob");
    }

    /// A move removes a path but keeps its content (the new path references the same blob): only a
    /// path that left and content that nothing references any more is collected.
    #[test]
    fn a_removal_keeps_the_content_and_gc_drops_what_nothing_references() {
        let dir = temp("gc");
        let kept = "11".repeat(32);
        let dropped = "22".repeat(32);
        blob(&dir, &kept, 900);
        blob(&dir, &dropped, 450);
        let mut store = FileStore::open(&dir).expect("store");
        store.add_ref(FileRef { path: "@LIB/Imports/a.NEF".into(), hash: kept.clone(), size: 900 });
        store.add_ref(FileRef { path: "@LIB/Imports/b.NEF".into(), hash: dropped.clone(), size: 450 });
        assert!(store.has(&kept));

        // a move: the path goes, the content stays for the new path
        assert!(store.remove_path("@LIB/Imports/a.NEF").is_some());
        assert!(store.has(&kept), "a move must not ask the holder for bytes it already has");
        assert!(store.add_ref(FileRef { path: "@LIB/Originals/a.NEF".into(), hash: kept.clone(), size: 900 }));

        // b is deleted for good: nothing references it after the removal
        assert!(store.remove_path("@LIB/Imports/b.NEF").is_some());
        let index = store.files(FilePolicy::Full);
        let (files, bytes) = gc(&dir, &index).expect("gc");
        assert_eq!((files, bytes), (1, 450), "only the unreferenced blob is collected");
        assert!(content_path(&dir, &kept).is_file());
        assert!(!content_path(&dir, &dropped).is_file());
        // a path that comes back is no longer a tombstone
        assert!(store.add_ref(FileRef { path: "@LIB/Imports/a.NEF".into(), hash: kept.clone(), size: 900 }));
        assert!(!store.gone().iter().any(|f| f.path == "@LIB/Imports/a.NEF"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Online clean-up: referenced content survives, a fresh unreferenced blob survives (it may be
    /// an upload whose path is a moment from the index), an old unreferenced one goes.
    #[test]
    fn online_gc_keeps_referenced_content_and_young_blobs() {
        let dir = temp("gc-online");
        let kept = "33".repeat(32);
        let dropped = "44".repeat(32);
        let fresh = "55".repeat(32);
        blob(&dir, &kept, 700);
        blob(&dir, &dropped, 350);
        blob(&dir, &fresh, 210);
        let long_ago = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
        for hash in [&kept, &dropped] {
            let file = File::options().write(true).open(content_path(&dir, hash)).expect("blob");
            file.set_modified(long_ago).expect("backdate");
        }
        let protected = vec![kept.clone()];
        let report = gc_online(&dir, || protected.clone(), Duration::from_secs(3600)).expect("gc");
        assert_eq!(report.files, 1, "only the old unreferenced blob is collected");
        assert_eq!(report.bytes, 350);
        assert_eq!(report.kept_recent, 1, "the fresh blob is kept");
        assert!(content_path(&dir, &kept).is_file(), "referenced content must never be collected");
        assert!(!content_path(&dir, &dropped).is_file());
        assert!(content_path(&dir, &fresh).is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The second reference read protects a path added while the directory was being walked.
    #[test]
    fn online_gc_rechecks_the_index_after_walking() {
        let dir = temp("gc-recheck");
        let hash = "66".repeat(32);
        blob(&dir, &hash, 512);
        let long_ago = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
        File::options().write(true).open(content_path(&dir, &hash)).expect("blob").set_modified(long_ago).expect("backdate");
        let mut reads = 0;
        let report = gc_online(
            &dir,
            || {
                reads += 1;
                if reads == 1 { Vec::new() } else { vec![hash.clone()] }
            },
            Duration::ZERO,
        )
        .expect("gc");
        assert_eq!(report.files, 0, "a path added during the walk protects its blob");
        assert!(content_path(&dir, &hash).is_file());
        // and with no reference at all, the same blob is collected
        let report = gc_online(&dir, Vec::new, Duration::ZERO).expect("gc");
        assert_eq!(report.files, 1);
        assert!(!content_path(&dir, &hash).is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Partial uploads live in `files/tmp`: a clean-up must leave them for the resume.
    #[test]
    fn online_gc_never_touches_partial_uploads() {
        let dir = temp("gc-partial");
        let hash = "77".repeat(32);
        fs::create_dir_all(dir.join("files/tmp")).expect("tmp");
        fs::write(dir.join("files/tmp").join(&hash), b"half an upload").expect("partial");
        let report = gc_online(&dir, Vec::new, Duration::ZERO).expect("gc");
        assert_eq!(report, GcReport::default());
        assert!(dir.join("files/tmp").join(&hash).is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
