//! The phone's sync layer against a real hub, on this host: the same `MobileSession` calls the
//! JNI exports make (pair by PIN, start, catch up, take the lease, edit, stop), without Android.
//!
//! `sync_phone_e2e LIB HOST PORT PIN BASE_SEQ [FILES] [previews]`
//!
//! * opens an empty library at `LIB` (the hub's snapshot replaces it),
//! * pairs with the hub's PIN, prints the verification code the hub must show,
//! * connects as a replica, catches up to `BASE_SEQ` (the snapshot),
//! * waits for the hub's live record (the seeder rates a photo after the snapshot),
//! * waits for the seeder's removal (protocol 3: one file deleted, one moved on the hub): the
//!   deleted path must not be back, the moved one must be here, exactly one of the two must sit in
//!   `.sync/trash/<date>/` — the moved copy was renamed into place, not downloaded again,
//! * waits for the lease to be free, asks for it (Request Edit), rates a photo, waits until the hub
//!   has acknowledged it,
//! * asserts FILES files were downloaded and one is gone (the deletion), and leaves the library to
//!   the hub (stops syncing).
//!
//! With `previews` it starts as a previews device instead: it must download only the small JPEGs
//! (linked where the engine's thumbnail cache finds them), no original, and fetch one original when
//! that photo is opened, showing its progress first.
//!
//! Exit code 0 is PASS. Never point it at a real library.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lightcraft_android::{MobileSession, SyncStatus};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 5 {
        eprintln!("usage: sync_phone_e2e LIB HOST PORT PIN BASE_SEQ [FILES]");
        std::process::exit(2);
    }
    let lib = PathBuf::from(&args[0]);
    let host = args[1].clone();
    let port: u16 = args[2].parse().unwrap_or(7991);
    let pin = args[3].clone();
    let base: u64 = args[4].parse().unwrap_or(0);
    let expect_files: usize = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(0);
    let previews = args.get(6).is_some_and(|m| m == "previews");
    if let Err(e) = run(&lib, &host, port, &pin, base, expect_files, previews) {
        eprintln!("sync_phone_e2e: {e}");
        std::process::exit(1);
    }
}

fn run(lib: &Path, host: &str, port: u16, pin: &str, base: u64, expect_files: usize, previews: bool) -> Result<(), String> {
    let start = Instant::now();
    let at = |start: Instant| start.elapsed().as_secs_f64();
    std::fs::create_dir_all(lib).map_err(|e| e.to_string())?;
    let session: Arc<MobileSession> = MobileSession::open(lib.to_string_lossy().into_owned(), false).map_err(|e| e.to_string())?;
    println!("t={:6.1}s library opened ({} photo(s))", at(start), session.photos().len());

    let code = session.sync_pair_pin(host.into(), port, pin.into(), None).map_err(|e| e.to_string())?;
    println!("t={:6.1}s paired by PIN; verification code {code}", at(start));
    session.sync_start("phone-e2e".into(), if previews { "previews".into() } else { "full".into() }).map_err(|e| e.to_string())?;
    println!("t={:6.1}s sync started", at(start));
    if previews {
        return previews_flow(&session, lib, start, base);
    }

    let deadline = Instant::now() + Duration::from_secs(180);
    let mut stage = 0u8;
    let mut asked = false;
    let mut live_seq = 0u64;
    let mut edited = false;
    let mut before: HashSet<PathBuf> = HashSet::new();
    let tree = lib.join("Originals");
    let trash = lib.join(".sync/trash");
    loop {
        if Instant::now() > deadline {
            return Err(format!("timed out at stage {stage}: {:?}", status(&session)));
        }
        let st = status(&session);
        match stage {
            0 => {
                if st.connected && st.position >= base {
                    before = photos_on_disk(&tree);
                    println!(
                        "t={:6.1}s CAUGHT UP at seq {} ({} photo(s), {} file(s), {} pending)",
                        at(start),
                        st.position,
                        session.photos().len(),
                        before.len(),
                        st.pending
                    );
                    stage = 1;
                }
            }
            1 => {
                if st.position > base {
                    live_seq = st.position;
                    println!("t={:6.1}s LIVE: the hub's record {live_seq} arrived while connected", at(start));
                    stage = 2;
                }
            }
            2 => {
                // the seeder deleted one file and moved another: the deletion is trashed, the move
                // is a rename out of the trash (a download would leave both in there)
                let now = photos_on_disk(&tree);
                let mut missing: Vec<&PathBuf> = before.difference(&now).collect();
                let fresh: Vec<&PathBuf> = now.difference(&before).collect();
                missing.sort();
                if missing.len() == 2 && fresh.len() == 1 {
                    let in_trash = missing.iter().filter(|name| trashed(&trash, name)).count();
                    if in_trash == 1 {
                        println!(
                            "t={:6.1}s REMOVALS APPLIED: {:?} gone, {:?} arrived; one kept in trash, the move reused its bytes",
                            at(start),
                            missing.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                            fresh.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                        );
                        stage = 3;
                    }
                }
            }
            3 => {
                // the seeder releases the lease once its removals are announced: then it is free
                if st.connected && !st.holder_is_us && st.holder.is_empty() {
                    if !asked {
                        session.sync_request_edit();
                        asked = true;
                        println!("t={:6.1}s REQUEST EDIT (lease free)", at(start));
                    }
                } else if asked && st.connected && !st.holder_is_us && !st.holder.is_empty() {
                    // someone else got it first: ask again (the glue throttles to 15 s)
                    session.sync_request_edit();
                }
                if st.holder_is_us && !st.read_only {
                    println!("t={:6.1}s LEASE held (position {})", at(start), st.position);
                    stage = 4;
                }
            }
            4 => {
                if !edited {
                    let photos = session.photos();
                    let Some(photo) = photos.first() else { return Err("no photo in the hub's snapshot".into()) };
                    let id = photo.id;
                    // the editor opens (selects) a photo and then edits it, as the app's UI does
                    session
                        .execute("library.select".into(), format!("{{\"ids\": [{id}], \"active\": {id}}}"))
                        .map_err(|e| format!("select photo {id}: {e}"))?;
                    session.execute("photo.rate".into(), "{\"rating\": 2}".into()).map_err(|e| format!("edit on photo {id}: {e}"))?;
                    edited = true;
                    println!("t={:6.1}s EDITED photo {id} (rate 2)", at(start));
                }
                if st.pending == 0 && st.position > live_seq {
                    println!("t={:6.1}s PUSHED: the hub acknowledged seq {}", at(start), st.position);
                    stage = 5;
                }
            }
            _ => break,
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let here = photos_on_disk(&tree);
    println!("t={:6.1}s files left: {} of {} (one deleted on the hub)", at(start), here.len(), expect_files);
    if expect_files > 0 && here.len() + 1 != expect_files {
        session.sync_stop();
        return Err(format!("{} files here, {} expected after the deletion", here.len(), expect_files));
    }
    session.sync_stop();
    println!("t={:6.1}s PASS: paired, caught up at {base}, live record, removals applied, lease, edit pushed and acknowledged", at(start));
    Ok(())
}

/// A previews device: small JPEGs only, then one original fetched because its photo was opened.
fn previews_flow(session: &MobileSession, lib: &Path, start: Instant, base: u64) -> Result<(), String> {
    let at = |start: Instant| start.elapsed().as_secs_f64();
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        let st = status(session);
        if st.connected && st.position >= base {
            println!("t={:6.1}s CAUGHT UP at seq {} ({} photo(s), {} pending)", at(start), st.position, session.photos().len(), st.pending);
            break;
        }
        if Instant::now() > deadline {
            return Err(format!("never caught up: {:?}", status(session)));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // the small JPEGs are downloaded and hard-linked into <library>/thumbs, where the engine's
    // thumbnail cache looks: the grid must show them without any original
    let mut thumbs = 0;
    while Instant::now() < deadline {
        thumbs = lcthumbs(lib);
        if thumbs > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if thumbs == 0 {
        return Err("no preview was downloaded".into());
    }
    println!("t={:6.1}s PREVIEWS: {thumbs} thumb(s) in the cache", at(start));
    let originals = photos_on_disk(&lib.join("Originals"));
    if !originals.is_empty() {
        return Err(format!("a previews device downloaded {} original(s)", originals.len()));
    }
    // opening a photo fetches its original, showing progress before it lands
    let photos = session.photos();
    let Some(photo) = photos.first() else { return Err("no photo in the hub's snapshot".into()) };
    let id = photo.id;
    if session.sync_photo_local(id) {
        return Err(format!("photo {id}'s original is already here"));
    }
    session.sync_fetch_photo(id);
    let mut last = String::new();
    let mut landed = false;
    while Instant::now() < deadline {
        let f = session.sync_photo_fetch(id);
        let line = format!("{} {}/{}", f.state, f.received, f.total);
        if line != last {
            println!("t={:6.1}s FETCH {line}", at(start));
            last = line;
        }
        if f.state == "local" {
            landed = true;
            break;
        }
        if f.state == "failed" {
            return Err("the fetch failed".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !landed || !session.sync_photo_local(id) {
        return Err("the original never landed".into());
    }
    let here = photos_on_disk(&lib.join("Originals")).len();
    println!("t={:6.1}s FETCHED: photo {id}'s original landed ({here} original(s) here now)", at(start));
    session.sync_stop();
    println!("t={:6.1}s PASS: previews synced, no original before the open, the opened one fetched", at(start));
    Ok(())
}

/// The `.lcthumb` files under `<library>/thumbs` (the engine's disk cache).
fn lcthumbs(lib: &Path) -> usize {
    let mut n = 0;
    let mut stack = vec![lib.join("thumbs")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() && entry.path().extension().is_some_and(|e| e == "lcthumb") {
                n += 1;
            }
        }
    }
    n
}

fn status(session: &MobileSession) -> SyncStatus {
    session.sync_status()
}

/// The photos of a library tree, by their path under it (no sidecars, no `.sync`).
fn photos_on_disk(base: &Path) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    let mut stack = vec![base.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file()
                && entry.path().extension().is_some_and(|e| e == "png")
                && let Ok(rel) = entry.path().strip_prefix(base)
            {
                out.insert(PathBuf::from(rel));
            }
        }
    }
    out
}

/// A removed name kept under `.sync/trash/<date>/`: the bytes of a deletion.
fn trashed(trash: &Path, name: &Path) -> bool {
    let mut stack = vec![trash.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() && entry.path().ends_with(name) {
                return true;
            }
        }
    }
    false
}
