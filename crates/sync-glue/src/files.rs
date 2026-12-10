//! Which library files travel, and their content hashes.
//!
//! `catalog.snap`/`catalog.log` are the records; everything here is announced by content hash so a
//! peer only downloads what it lacks, and only what its policy keeps. Under the library folder
//! (`@LIB`) that is `Originals/**`, `Imports/**`, XMP sidecars and `presets.json`; under a named
//! root (`@SDCARD`, `@USERDATA`…) every file is a photo tree, so all of it travels.
//!
//! Runs on a worker thread: hashing a 48 GB library takes a while, and never a frame.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use lightcraft_catalog::Roots;
use lightcraft_sync_proto::FileRef;
use sha2::{Digest, Sha256};

/// What was announced before: portable path → (size, mtime seconds, sha256). In memory only: a run
/// that restarts announces everything again and the hub deduplicates by hash.
pub type Known = HashMap<String, (u64, u64, String)>;

/// Depth cap: a photo tree, not a whole file system.
const MAX_DEPTH: usize = 32;
/// Entry cap: enough for a phone card and a Pictures folder, bounded so a stray root cannot walk
/// a home directory for ever.
const MAX_FILES: usize = 200_000;

/// Where the hash cache lives, under the library's device-local `.sync` folder.
pub const HASH_CACHE: &str = ".sync/file-hashes.json";
/// The cache is written after this many new hashes (a crash keeps most of a long first pass).
const SAVE_EVERY: usize = 200;

/// SHA-256 of library files by portable path, valid while (size, mtime) match: a restart does not
/// hash a 50 GB library again. Device-local (`.sync` never travels).
#[derive(Default)]
pub struct HashCache {
    path: Option<PathBuf>,
    map: HashMap<String, (u64, u64, String)>,
    unsaved: usize,
}

impl HashCache {
    /// The cache of the library at `root` (empty when missing or unreadable).
    pub fn load(root: &Path) -> HashCache {
        let path = root.join(HASH_CACHE);
        let map = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        HashCache { path: Some(path), map, unsaved: 0 }
    }

    /// A cache that is never written (tests, or a library without a folder).
    pub fn in_memory() -> HashCache {
        HashCache::default()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Every path this device has ever hashed (it had the file then): the "own last-known set" a
    /// scan is compared with to find what the library no longer has.
    pub fn paths(&self) -> Vec<String> {
        self.map.keys().cloned().collect()
    }

    fn get(&self, portable: &str, size: u64, mtime: u64) -> Option<String> {
        self.map.get(portable).filter(|(s, m, _)| *s == size && *m == mtime).map(|(_, _, h)| h.clone())
    }

    /// Whether the cached hash of `portable` is `hash` (same size and mtime); `None` when the cache
    /// does not know the file. Never reads it: a restart must not re-read a seeded library.
    pub fn matches(&self, portable: &str, size: u64, mtime: u64, hash: &str) -> Option<bool> {
        self.map.get(portable).filter(|(s, m, _)| *s == size && *m == mtime).map(|(_, _, h)| h.eq_ignore_ascii_case(hash))
    }

    /// Record a file's hash (the scan does it as it walks; a copy of known content records the new
    /// path without reading it back).
    pub fn put(&mut self, portable: String, size: u64, mtime: u64, hash: String) {
        self.map.insert(portable, (size, mtime, hash));
        self.unsaved += 1;
        if self.unsaved >= SAVE_EVERY {
            self.save();
        }
    }

    /// Write the cache if it changed (atomically: temp file + rename).
    pub fn save(&mut self) {
        if self.unsaved == 0 {
            return;
        }
        let Some(path) = self.path.clone() else {
            self.unsaved = 0;
            return;
        };
        let Ok(bytes) = serde_json::to_vec(&self.map) else { return };
        let tmp = path.with_extension("json.tmp");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, &path)) {
            Ok(()) => self.unsaved = 0,
            Err(e) => log::warn!("sync: cannot save the hash cache {}: {e}", path.display()),
        }
    }
}

/// What one scan saw, beyond the files to announce: every portable path in the tree, so the lease
/// holder can compare it with the hub's index and tell the hub which paths it no longer has (a
/// file moved from `Imports/` to `Originals/` used to stay in the hub's index for ever, and the
/// library device re-downloaded it to the old path as a duplicate).
#[derive(Debug, Default)]
pub struct Scanned {
    pub seen: HashSet<String>,
    /// Paths this device hashed before (in the cache) and that the walk no longer found: the files
    /// it had and the library does not any more (moved, renamed or deleted). Only the device's own
    /// last-known set, never the hub's index: a replica that has not caught up has an empty cache
    /// and can never report a removal.
    pub gone: Vec<String>,
    /// False when the walk was cancelled or hit a cap: a partial list must never look like
    /// deletions, so nothing is announced gone from an incomplete scan.
    pub complete: bool,
}

/// Announce the files that are new or changed since `known`, and update `known`.
///
/// `cancel` stops the walk (the library was closed or the client went away).
pub fn scan(root: &Path, roots: &Roots, known: &mut Known, cancel: &AtomicBool) -> (Vec<FileRef>, Scanned) {
    let mut out = Vec::new();
    let mut cache = HashCache::in_memory();
    let scanned = scan_batched(root, roots, known, &mut cache, cancel, usize::MAX, &mut |batch| out.extend(batch));
    (out, scanned)
}

/// [`scan`], handing the files to `emit` in batches of `batch` as they are hashed (uploads start
/// with the first batch, not after the whole library), and taking unchanged files' hashes from
/// `cache`. The cache is saved at the end.
pub fn scan_batched(
    root: &Path,
    roots: &Roots,
    known: &mut Known,
    cache: &mut HashCache,
    cancel: &AtomicBool,
    batch: usize,
    emit: &mut dyn FnMut(Vec<FileRef>),
) -> Scanned {
    let before = cache.paths();
    let mut walk =
        Walk { roots, known, cache, cancel, batch: batch.max(1), emit, pending: Vec::new(), found: 0, seen: HashSet::new(), truncated: false };
    walk.dir(root, 0);
    for (_, path) in roots.named() {
        let path = Path::new(path);
        // the library folder itself, or inside it: the first walk already covers it
        if path == root || path.starts_with(root) {
            continue;
        }
        walk.dir(path, 0);
    }
    if !walk.pending.is_empty() {
        let rest = std::mem::take(&mut walk.pending);
        (walk.emit)(rest);
    }
    let complete = !walk.truncated && !cancel.load(Ordering::Relaxed);
    let seen = std::mem::take(&mut walk.seen);
    let gone = if complete { before.into_iter().filter(|p| !seen.contains(p)).collect() } else { Vec::new() };
    cache.save();
    Scanned { seen, gone, complete }
}

struct Walk<'a> {
    roots: &'a Roots,
    known: &'a mut Known,
    cache: &'a mut HashCache,
    cancel: &'a AtomicBool,
    batch: usize,
    emit: &'a mut dyn FnMut(Vec<FileRef>),
    pending: Vec<FileRef>,
    found: usize,
    seen: HashSet<String>,
    truncated: bool,
}

impl Walk<'_> {
    fn push(&mut self, file: FileRef) {
        self.found += 1;
        self.pending.push(file);
        if self.pending.len() >= self.batch {
            let batch = std::mem::take(&mut self.pending);
            (self.emit)(batch);
        }
    }

    fn dir(&mut self, dir: &Path, depth: usize) {
        let (roots, cancel) = (self.roots, self.cancel);
        if depth > MAX_DEPTH || self.found >= MAX_FILES || cancel.load(Ordering::Relaxed) {
            self.truncated = true;
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            if self.found >= MAX_FILES || cancel.load(Ordering::Relaxed) {
                self.truncated = true;
                return;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if meta.is_dir() {
                if skipped_dir(&name) {
                    continue;
                }
                self.dir(&path, depth + 1);
                continue;
            }
            if !meta.is_file() || name.ends_with(".lcsync-part") {
                continue;
            }
            let Some(portable) = roots.portable_path(&path.to_string_lossy()) else { continue };
            // under the library only its sources travel; a named root is a photo tree as a whole
            if portable.starts_with("@LIB") && !wanted(dir, &name) {
                continue;
            }
            let size = meta.len();
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            self.seen.insert(portable.clone());
            if let Some((s, m, _)) = self.known.get(&portable)
                && *s == size
                && *m == mtime
            {
                // unchanged since the last announcement: the hub already has it
                continue;
            }
            let hash = match self.cache.get(&portable, size, mtime) {
                Some(hash) => hash,
                None => {
                    let Some(hash) = hash_file(&path) else { continue };
                    self.cache.put(portable.clone(), size, mtime, hash.clone());
                    hash
                }
            };
            if self.known.get(&portable).is_some_and(|(_, _, h)| h == &hash) {
                self.known.insert(portable, (size, mtime, hash));
                continue;
            }
            self.known.insert(portable.clone(), (size, mtime, hash.clone()));
            self.push(FileRef { path: portable, hash, size });
        }
    }
}

/// Device-local or derived folders that never travel.
fn skipped_dir(name: &str) -> bool {
    matches!(name, ".sync" | "thumbs" | "Smart Previews" | "Profiles" | ".git") || name.starts_with('.')
}

/// Whether a file in `dir` is part of the synced library.
fn wanted(dir: &Path, name: &str) -> bool {
    if name.ends_with(".lcsync-part") {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".xmp") || name == "presets.json" {
        return true;
    }
    // under Originals/ or Imports/ (any depth): photos, PSDs, sidecars; and the small JPEGs the
    // other devices show in their grid while a photo's original has not been fetched. astro/ is a
    // photo tree imported in place (a night's frames, darks, flats, stacks and TIFF/JPEG results).
    dir.components().any(|c| matches!(c, std::path::Component::Normal(n) if n == "Originals" || n == "Imports" || n == "Previews" || n == "astro"))
}

fn hash_file(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let d = hasher.finalize();
    Some(d.iter().map(|b| format!("{b:02x}")).collect())
}

/// The file a portable path names here, when this device knows its root (`None`: offline).
pub fn local_file(roots: &Roots, portable: &str) -> Option<std::path::PathBuf> {
    roots.local_path(portable).map(std::path::PathBuf::from)
}

/// SHA-256 of a file, as lowercase hex (the file policy's check before a download is skipped).
pub fn sha256_file(path: &Path) -> Option<String> {
    hash_file(path)
}

/// Give `dest` the bytes this device already has at `from` (two hub paths, one blob): a copy,
/// checked against `hash` before it takes the path, so the replica holds every path of the hub's
/// index without a transfer. `false` leaves nothing behind.
///
/// shortcut: a plain copy, FICLONE would make it free on btrfs/xfs; copies only happen for a
/// second path of content the device already has, so the cost is one file per such path.
pub fn copy_verified(from: &Path, dest: &Path, hash: &str) -> bool {
    let Some(parent) = dest.parent() else { return false };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp = dest.with_extension("lcsync-part");
    if std::fs::copy(from, &tmp).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    let ok = hash_file(&tmp).is_some_and(|h| h.eq_ignore_ascii_case(hash));
    if ok && std::fs::rename(&tmp, dest).is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(&tmp);
        false
    }
}

/// Whether the local file at `path` is the content `reference` names, from the hash cache when it
/// knows the file. `None` means the content must be read and hashed.
///
/// The copy test re-read 33 GB of a seeded library after every restart: the hub's file list was
/// checked with a fresh SHA-256 per file, and the scan behind it never got to announce anything.
pub fn cached_match(cache: &HashCache, path: &Path, reference: &FileRef) -> Option<bool> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() != reference.size {
        return Some(false);
    }
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    cache.matches(&reference.path, reference.size, mtime, &reference.hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lc-sync-files-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_library_sources_and_named_roots_travel() {
        let lib = temp("lib");
        let card = temp("card");
        std::fs::create_dir_all(lib.join("Originals/2026")).unwrap();
        std::fs::create_dir_all(lib.join("thumbs")).unwrap();
        std::fs::create_dir_all(lib.join("Previews/ab")).unwrap();
        std::fs::write(lib.join("Originals/2026/a.jpg"), b"a").unwrap();
        std::fs::write(lib.join("Originals/2026/a.xmp"), b"x").unwrap();
        std::fs::write(lib.join("thumbs/x.lcthumb"), b"t").unwrap();
        // the small JPEGs the other devices download travel; the device-local cache does not
        std::fs::write(lib.join("Previews/ab/abc.lcthumb"), b"p").unwrap();
        std::fs::write(lib.join("presets.json"), b"{}").unwrap();
        // an astronomy tree imported in place travels whole (frames and stack results)
        std::fs::create_dir_all(lib.join("astro/2026-12-05/lights")).unwrap();
        std::fs::create_dir_all(lib.join("astro/2026-12-05/stacks")).unwrap();
        std::fs::write(lib.join("astro/2026-12-05/lights/MRB_1.NEF"), b"n").unwrap();
        std::fs::write(lib.join("astro/2026-12-05/stacks/autostack_annotated.jpg"), b"j").unwrap();
        std::fs::create_dir_all(card.join("DCIM")).unwrap();
        std::fs::write(card.join("DCIM/b.nef"), b"b").unwrap();
        let roots = Roots::new(lib.to_string_lossy()).with("SDCARD", &card.to_string_lossy());
        let cancel = AtomicBool::new(false);
        let mut known = Known::new();
        let mut got: Vec<String> = scan(&lib, &roots, &mut known, &cancel).0.into_iter().map(|f| f.path).collect();
        got.sort();
        assert_eq!(
            got,
            [
                "@LIB/Originals/2026/a.jpg",
                "@LIB/Originals/2026/a.xmp",
                "@LIB/Previews/ab/abc.lcthumb",
                "@LIB/astro/2026-12-05/lights/MRB_1.NEF",
                "@LIB/astro/2026-12-05/stacks/autostack_annotated.jpg",
                "@LIB/presets.json",
                "@SDCARD/DCIM/b.nef"
            ]
        );
        // a second pass has nothing new
        assert!(scan(&lib, &roots, &mut known, &cancel).0.is_empty());
        // a changed file is announced again
        std::fs::write(card.join("DCIM/b.nef"), b"bb").unwrap();
        let again = scan(&lib, &roots, &mut known, &cancel).0;
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].path, "@SDCARD/DCIM/b.nef");
        assert_eq!(again[0].size, 2);
        // a named root inside the library is not walked a second time
        let nested = Roots::new(lib.to_string_lossy()).with("ORIG", &lib.join("Originals").to_string_lossy());
        let mut known = Known::new();
        let mut got: Vec<String> = scan(&lib, &nested, &mut known, &cancel).0.into_iter().map(|f| f.path).collect();
        got.sort();
        assert_eq!(
            got,
            [
                "@LIB/Previews/ab/abc.lcthumb",
                "@LIB/astro/2026-12-05/lights/MRB_1.NEF",
                "@LIB/astro/2026-12-05/stacks/autostack_annotated.jpg",
                "@LIB/presets.json",
                "@ORIG/2026/a.jpg",
                "@ORIG/2026/a.xmp"
            ]
        );
        let _ = std::fs::remove_dir_all(&lib);
        let _ = std::fs::remove_dir_all(&card);
    }

    #[test]
    fn a_removed_file_is_missing_from_the_next_scan_and_a_cancelled_one_is_not_complete() {
        // The lease holder compares `seen` with the hub's index and `gone` with its own cache: a
        // path it had and the tree no longer does is a removal (177 originals moved out of
        // `Imports/` on the real seed stayed in the index and came back as duplicates). A
        // cancelled walk must never be read that way.
        let lib = temp("gone");
        std::fs::create_dir_all(lib.join("Originals/2026")).unwrap();
        std::fs::write(lib.join("Originals/2026/a.jpg"), b"a").unwrap();
        std::fs::write(lib.join("Originals/2026/b.jpg"), b"b").unwrap();
        let roots = Roots::new(lib.to_string_lossy());
        let cancel = AtomicBool::new(false);
        let mut cache = HashCache::load(&lib);
        let mut out = Vec::new();
        let first = scan_batched(&lib, &roots, &mut Known::new(), &mut cache, &cancel, 10, &mut |b| out.extend(b));
        assert!(first.complete);
        assert_eq!(first.seen.len(), 2);
        assert!(first.gone.is_empty(), "a first scan has nothing to compare with");

        // a move inside the library: same content, another path
        std::fs::rename(lib.join("Originals/2026/b.jpg"), lib.join("Originals/2026/c.jpg")).unwrap();
        let mut known = Known::new();
        let mut out = Vec::new();
        let moved = scan_batched(&lib, &roots, &mut known, &mut cache, &cancel, 10, &mut |b| out.extend(b));
        assert!(moved.complete);
        assert!(!moved.seen.contains("@LIB/Originals/2026/b.jpg"), "the old path is gone from the tree");
        assert!(moved.seen.contains("@LIB/Originals/2026/c.jpg"));
        assert_eq!(moved.gone, ["@LIB/Originals/2026/b.jpg"], "the path this device had and no longer does");
        assert!(!moved.gone.iter().any(|p| p.ends_with("c.jpg")), "a new path is not a removal");
        assert_eq!(out.iter().filter(|f| f.path.ends_with("c.jpg")).count(), 1, "the new path is announced");

        // cancelled mid-walk: whatever it saw, it is not the whole tree
        cancel.store(true, Ordering::Relaxed);
        let mut out = Vec::new();
        let cancelled = scan_batched(&lib, &roots, &mut Known::new(), &mut cache, &cancel, 10, &mut |b| out.extend(b));
        assert!(!cancelled.complete);
        assert!(cancelled.gone.is_empty(), "an incomplete walk reports nothing as removed");
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn a_restart_announces_every_file_again_without_reading_the_library() {
        // A seed killed mid-way leaves its hash cache behind. The restart's `known` set is empty
        // (it only ever lived in memory), so the whole library must be announced again for the hub
        // to learn which files it is still missing — and every one of them must come from the
        // cache, not from a second read of 50 GB (round 3's restart read 16.8 GB and announced
        // nothing before the next restart threw it away).
        let lib = temp("restart");
        std::fs::create_dir_all(lib.join("Originals")).unwrap();
        let per_file = 4096;
        for i in 0..25 {
            std::fs::write(lib.join(format!("Originals/{i:02}.jpg")), vec![i as u8; per_file]).unwrap();
        }
        let roots = Roots::new(lib.to_string_lossy());
        let cancel = AtomicBool::new(false);
        let mut cache = HashCache::load(&lib);
        let mut before = Vec::new();
        scan_batched(&lib, &roots, &mut Known::new(), &mut cache, &cancel, 10, &mut |b| before.extend(b));
        assert_eq!(before.len(), 25);

        // the restart: content replaced under the same size and mtime, so only the cache can know
        let mtimes: Vec<_> = (0..25)
            .map(|i| {
                let path = lib.join(format!("Originals/{i:02}.jpg"));
                let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
                std::fs::write(&path, vec![0xFF; per_file]).unwrap();
                std::fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
                mtime
            })
            .collect();
        let mut cache = HashCache::load(&lib);
        let mut known = Known::new();
        let mut again = Vec::new();
        scan_batched(&lib, &roots, &mut known, &mut cache, &cancel, 10, &mut |b| again.extend(b));
        assert_eq!(again.len(), 25, "a restart announces the library again");
        assert_eq!(again, before, "from the cache: the hashes are the ones the killed run found");
        // and the hub's file list is checked against the same cache, without a read
        for file in &again {
            let path = lib.join(file.path.trim_start_matches("@LIB/"));
            assert_eq!(cached_match(&cache, &path, file), Some(true), "{} is expected to match", file.path);
        }
        let changed = FileRef { size: per_file as u64, ..again[0].clone() };
        std::fs::File::options()
            .write(true)
            .open(lib.join("Originals/00.jpg"))
            .unwrap()
            .set_modified(mtimes[0] + std::time::Duration::from_secs(9))
            .unwrap();
        assert_eq!(cached_match(&cache, &lib.join("Originals/00.jpg"), &changed), None, "a changed mtime is read again");
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn a_restart_takes_hashes_from_the_cache_and_batches_come_early() {
        let lib = temp("cache");
        std::fs::create_dir_all(lib.join("Originals")).unwrap();
        for i in 0..25 {
            std::fs::write(lib.join(format!("Originals/{i:02}.jpg")), format!("photo {i}")).unwrap();
        }
        let roots = Roots::new(lib.to_string_lossy());
        let cancel = AtomicBool::new(false);
        let mut cache = HashCache::load(&lib);
        assert!(cache.is_empty());
        let mut batches = Vec::new();
        scan_batched(&lib, &roots, &mut Known::new(), &mut cache, &cancel, 10, &mut |b| batches.push(b.len()));
        assert_eq!(batches, [10, 10, 5], "files are handed over as they are hashed");
        assert!(lib.join(HASH_CACHE).is_file());

        // same size and mtime, other content: a restart trusts the cache instead of hashing again
        let photo = lib.join("Originals/03.jpg");
        let mtime = std::fs::metadata(&photo).unwrap().modified().unwrap();
        std::fs::write(&photo, "photo X").unwrap();
        std::fs::File::options().write(true).open(&photo).unwrap().set_modified(mtime).unwrap();
        let mut cache = HashCache::load(&lib);
        assert_eq!(cache.len(), 25);
        let mut known = Known::new();
        let mut first = Vec::new();
        scan_batched(&lib, &roots, &mut known, &mut cache, &cancel, 100, &mut |b| first.extend(b));
        let cached = first.iter().find(|f| f.path.ends_with("03.jpg")).unwrap();
        assert_ne!(Some(cached.hash.clone()), hash_file(&photo), "the hash came from the cache, not the disk");
        // a changed mtime is hashed again
        std::fs::File::options().write(true).open(&photo).unwrap().set_modified(mtime + std::time::Duration::from_secs(5)).unwrap();
        let again = scan(&lib, &roots, &mut known, &cancel).0;
        assert_eq!(again.len(), 1);
        assert_eq!(Some(again[0].hash.clone()), hash_file(&photo));
        let _ = std::fs::remove_dir_all(&lib);
    }

    /// Two hub paths, one blob: a replica that has the bytes under one path must end up with the
    /// other as a copy, not a download (the astro move's 6 duplicates never arrived otherwise).
    #[test]
    fn a_second_path_with_the_same_bytes_is_a_copy() {
        let lib = temp("same-bytes");
        std::fs::create_dir_all(lib.join("Originals/2026")).unwrap();
        std::fs::create_dir_all(lib.join("astro/night")).unwrap();
        let first = lib.join("Originals/2026/a.nef");
        let second = lib.join("astro/night/a.nef");
        std::fs::write(&first, b"one blob, two paths").unwrap();
        let hash = sha256_file(&first).unwrap();

        assert!(copy_verified(&first, &second, &hash));
        assert!(second.is_file(), "the new path holds the bytes");
        assert_eq!(std::fs::read(&second).unwrap(), std::fs::read(&first).unwrap());
        assert!(first.is_file(), "the source is untouched");
        // the temp name never looks like a library file
        assert!(std::fs::read_dir(lib.join("astro/night")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".lcsync-part")));

        // content that is not the one named is refused, and leaves nothing behind
        let third = lib.join("astro/night/b.nef");
        assert!(!copy_verified(&first, &third, &"0".repeat(64)));
        assert!(!third.exists());
        let _ = std::fs::remove_dir_all(&lib);
    }
}
