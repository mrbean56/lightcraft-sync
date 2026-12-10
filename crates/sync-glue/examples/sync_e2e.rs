//! End-to-end check of the sync transport against a real hub, without the GUI.
//!
//! * `seed URL LIBRARY [SNAPSHOT_BYTES] [CREDS] [HOLD_SECS] [FLAP_AT]`: pair (or reuse `CREDS`),
//!   run the real `Glue` state machine (lease, snapshot seeding, catch-up), the real file scan
//!   (hash cache, batches), the real `AnnounceQueue` and the client's upload batches. `HOLD_SECS`
//!   keeps it connected afterwards, so lease renewals are observed. `FLAP_AT` releases the lease
//!   once that many files have been announced and asks for it back 3 s later: the scan keeps
//!   hashing while this device is read-only, and every one of those files must still be announced
//!   (and uploaded) when it is writable again.
//! * `replica URL LIBRARY [EXPECT_SEQ]`: a fresh replica: catch up from the hub (snapshot + every
//!   file), and never exit before it applied record `EXPECT_SEQ` (default: ignore records).
//! * `push URL DEVICE_NAME RECORD_LINE...`: take the lease on an empty view and push records, for
//!   edit propagation to a running replica.
//!
//! `URL` is the `lcsync://` pairing URL from `lightcraft-sync pair qr`. One line per second with
//! the process's resident memory and open files. Never point it at a real library.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use lightcraft_catalog::Roots;
use lightcraft_sync_client::{ClientConfig, Event, PairedCredentials, SyncClient, pair_qr_as};
use lightcraft_sync_glue::files::{self, HashCache, Known};
use lightcraft_sync_glue::{Action, AnnounceQueue, Glue, Local};
use lightcraft_sync_proto::{DeviceKind, FilePolicy, FileRef, Position, Record};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("seed") if args.len() >= 3 => seed(&args[1], Path::new(&args[2]), &args[3..]),
        Some("replica") if args.len() >= 3 => replica(&args[1], Path::new(&args[2]), args.get(3).and_then(|s| s.parse().ok())),
        Some("push") if args.len() >= 4 => push(&args[1], &args[2], &args[3..]),
        Some("count") if args.len() == 2 => count(Path::new(&args[1])),
        _ => Err("usage: sync_e2e seed URL LIBRARY [SNAPSHOT_BYTES] [CREDS] [HOLD_SECS]\n       \
                  sync_e2e replica URL LIBRARY [EXPECT_SEQ]\n       sync_e2e push URL DEVICE_NAME RECORD_LINE..."
            .into()),
    };
    if let Err(e) = result {
        eprintln!("sync_e2e: {e}");
        std::process::exit(1);
    }
}

/// (resident MB, peak resident MB, open files) of this process.
fn usage() -> (u64, u64, usize) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kb = |key: &str| {
        status.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
    };
    let fds = std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0);
    (kb("VmRSS:") / 1024, kb("VmHWM:") / 1024, fds)
}

#[derive(Default)]
struct Peaks {
    rss: u64,
    fds: usize,
    in_flight: usize,
    buffered_kb: usize,
}

fn report(start: Instant, peaks: &mut Peaks, what: &str) {
    let (rss, _, fds) = usage();
    peaks.rss = peaks.rss.max(rss);
    peaks.fds = peaks.fds.max(fds);
    println!("t={:>6.1}s rss={rss:>5} MB fds={fds:>3} {what}", start.elapsed().as_secs_f64());
}

fn creds(url: &str, name: &str, path: Option<&Path>) -> Result<PairedCredentials, String> {
    if let Some(path) = path
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(creds) = serde_json::from_slice::<PairedCredentials>(&bytes)
    {
        return Ok(creds);
    }
    let creds = pair_qr_as(url, Some(name.into()), Some(DeviceKind::Desktop)).map_err(|e| e.to_string())?;
    if let Some(path) = path {
        std::fs::write(path, serde_json::to_vec(&creds).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    }
    Ok(creds)
}

fn snapshot_of(bytes: usize) -> String {
    let unit = r#"{"path":"@LIB/Originals/2026/IMG_0001.NEF","rating":3,"flag":"pick","note":"e2e"},"#;
    let mut s = String::with_capacity(bytes + unit.len());
    s.push('[');
    while s.len() + unit.len() < bytes {
        s.push_str(unit);
    }
    s.push_str("{}]");
    s
}

/// The seed side: `Glue` decides (as in the app), the scan and the client do the work.
fn seed(url: &str, lib: &Path, extra: &[String]) -> Result<(), String> {
    let start = Instant::now();
    let snap_bytes: usize = extra.first().and_then(|s| s.parse().ok()).unwrap_or(20 << 20);
    let creds_path = extra.get(1).map(PathBuf::from);
    let hold = Duration::from_secs(extra.get(2).and_then(|s| s.parse().ok()).unwrap_or(0));
    let flap_at: usize = extra.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
    let creds = creds(url, "seed-A", creds_path.as_deref())?;
    // The library's own state as the app reports it after a compaction: a snapshot at seq 1.
    let at = Position::ZERO.advance(&Record { seq: 1, line: "{\"seq\":1}".into() }).map_err(|e| e.to_string())?;
    // the app connects with its library's position: a hub already at it sends no snapshot
    let client = SyncClient::start(
        creds.clone(),
        ClientConfig { name: "seed-A".into(), kind: DeviceKind::Desktop, files: FilePolicy::Full, caps: Vec::new(), have: at },
    );
    let mut peaks = Peaks::default();
    let now = || start.elapsed().as_millis() as u64;
    let mut glue = Glue::new();
    glue.set_device(creds.device.clone());
    glue.set_local(Local { position: at, acked: at, read_only: true, has_library: true });

    // the scan runs on its own thread, as in the app, and hands batches over as it hashes
    let (tx, rx) = std::sync::mpsc::channel::<Vec<FileRef>>();
    let scan_lib = lib.to_path_buf();
    let scan_started = Instant::now();
    let scanner = std::thread::spawn(move || {
        let roots = Roots::new(scan_lib.to_string_lossy());
        let mut cache = HashCache::load(&scan_lib);
        let cached = cache.len();
        let cancel = AtomicBool::new(false);
        let mut total = 0;
        files::scan_batched(&scan_lib, &roots, &mut Known::new(), &mut cache, &cancel, 50, &mut |batch| {
            total += batch.len();
            let _ = tx.send(batch);
        });
        (cached, scan_started.elapsed(), total)
    });

    let roots = Roots::new(lib.to_string_lossy());
    let mut announced = 0usize;
    // exactly what the app does: hashed files wait here until this device may write
    let mut announce = AnnounceQueue::default();
    let mut held_back = 0usize;
    let mut grants = 0u32;
    let mut grant_times: Vec<Instant> = Vec::new();
    let mut flap_state = 0u8;
    let mut flap_released_at: Option<Instant> = None;
    let mut flap_recovered_at: Option<Instant> = None;
    let mut first_batch: Option<Duration> = None;
    let mut seeds = 0u32;
    let mut resends = 0u32;
    let mut snapshots_seen = 0u32;
    let mut scan_result = None;
    let mut scanner = Some(scanner);
    let mut next_report = Instant::now();
    let mut finished_at: Option<Instant> = None;
    let mut done = false;
    let mut asked_lease = false;
    let deadline = Instant::now() + Duration::from_secs(3600);

    let apply = |actions: Vec<Action>, glue: &mut Glue, client: &SyncClient, seeds: &mut u32, resends: &mut u32| {
        for action in actions {
            match action {
                Action::SetReadOnly(v) => {
                    let mut local = glue.local();
                    local.read_only = v;
                    glue.set_local(local);
                }
                Action::RequestLease { travel } => client.request_lease(travel),
                Action::SeedSnapshot => {
                    let Some(epoch) = glue.status().epoch else { continue };
                    *seeds += 1;
                    let snap = snapshot_of(snap_bytes);
                    println!("t={:>6.1}s SEED: putting {} bytes at seq {}", start.elapsed().as_secs_f64(), snap.len(), at.seq);
                    client.put_snapshot(epoch, at, snap);
                    let mut local = glue.local();
                    local.position = at;
                    local.acked = at;
                    glue.set_local(local);
                }
                Action::ResendFrom { from } => {
                    *resends += 1;
                    println!("t={:>6.1}s RESEND from seq {}", start.elapsed().as_secs_f64(), from.seq);
                }
                Action::WantSnapshot => client.want_snapshot(),
                Action::CatchUp => client.want_catch_up(),
                Action::ApplyRecords(items) => println!("records to apply: {}", items.len()),
                Action::InstallSnapshot { at, snap } => println!("snapshot to install: {} bytes at seq {}", snap.len(), at.seq),
                other => println!("action {other:?}"),
            }
        }
    };

    loop {
        let events = client.poll_events();
        if !events.is_empty() {
            println!("events: {:?}", events.iter().map(event_name).collect::<Vec<_>>());
            let mut actions = Vec::new();
            for event in events {
                match event {
                    Event::Welcome { head, lease, devices } => actions.extend(glue.connected(now(), head, lease, devices)),
                    Event::Acked(at) => actions.extend(glue.acked(at)),
                    Event::LeaseGranted { epoch, travel, .. } => {
                        grants += 1;
                        grant_times.push(Instant::now());
                        actions.extend(glue.lease_granted(epoch, travel));
                    }
                    Event::LeaseDenied { holder, reason } => actions.extend(glue.lease_denied(holder, reason)),
                    Event::LeaseState(lease) => actions.extend(glue.lease_state(lease, now())),
                    Event::LeaseLost { epoch, reason } => actions.extend(glue.lease_lost(epoch, reason, now())),
                    Event::Disconnected(why) => {
                        println!("disconnected: {why}");
                        actions.extend(glue.disconnected(why));
                    }
                    Event::Snapshot { at, snap } => {
                        snapshots_seen += 1;
                        println!("t={:>6.1}s snapshot received: {} bytes at seq {}", start.elapsed().as_secs_f64(), snap.len(), at.seq);
                        actions.extend(glue.snapshot(at, snap));
                    }
                    Event::Records { items, .. } => println!("t={:>6.1}s records from the hub: {}", start.elapsed().as_secs_f64(), items.len()),
                    Event::Error { message, .. } => println!("error: {message}"),
                    _ => {}
                }
            }
            apply(actions, &mut glue, &client, &mut seeds, &mut resends);
        }
        actions_tick(&mut glue, &client, now(), &mut seeds, &mut resends);

        // the scan runs whatever the lease says; its files wait in the queue while we are read-only
        let holder = glue.status().holder_is_us;
        let mut read_only_batches = 0usize;
        while let Ok(batch) = rx.try_recv() {
            first_batch.get_or_insert_with(|| start.elapsed());
            if !holder {
                read_only_batches += batch.len();
            }
            announce.add(batch);
        }
        if !asked_lease && glue.status().connected && !glue.status().holder_is_us {
            asked_lease = true;
            println!("t={:>6.1}s asking for the lease", start.elapsed().as_secs_f64());
            client.request_lease(false);
        }
        // as the app does: work to send and no lease means ask for it, by ourselves
        if !announce.is_empty() && glue.status().connected {
            glue.wants_lease(now());
        }
        let batch = announce.ready(holder);
        held_back += read_only_batches;
        if !batch.is_empty() {
            for file in &batch {
                if let Some(path) = files::local_file(&roots, &file.path) {
                    client.serve_file(&file.hash, path);
                }
            }
            announced += batch.len();
            client.file_have(batch);
        }
        // a deliberate read-only window mid-scan: release the lease and keep hashing; the glue
        // must ask for it back on its own (no `sync.requestEdit` from an operator)
        if flap_at > 0 && flap_state == 0 && announced >= flap_at && glue.status().holder_is_us {
            flap_state = 1;
            flap_released_at = Some(Instant::now());
            println!("t={:>6.1}s FLAP: releasing the lease after {announced} files", start.elapsed().as_secs_f64());
            client.release_lease(glue.local().position);
        }
        if flap_state == 1 && !glue.status().holder_is_us {
            // read-only is only real once the hub's answer or the keeper's deadline says so
            flap_state = 2;
        }
        if flap_state == 2 && glue.status().holder_is_us {
            flap_state = 3;
            flap_recovered_at = Some(Instant::now());
            println!("t={:>6.1}s FLAP: the lease came back by itself", start.elapsed().as_secs_f64());
        }
        if scan_result.is_none() && scanner.as_ref().is_some_and(|s| s.is_finished()) {
            scan_result = scanner.take().and_then(|s| s.join().ok());
        }
        let stats = client.upload_stats();
        peaks.in_flight = peaks.in_flight.max(stats.in_flight);
        peaks.buffered_kb = peaks.buffered_kb.max(stats.peak_buffered_bytes / 1024);
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(1);
            report(
                start,
                &mut peaks,
                &format!(
                    "announced={announced} uploads: in_flight={} queued={} done={} buffered={} KB",
                    stats.in_flight,
                    stats.queued,
                    stats.done,
                    stats.buffered_bytes / 1024
                ),
            );
        }
        let idle =
            scan_result.as_ref().is_some_and(|(_, _, total)| announced >= *total) && announce.is_empty() && stats.in_flight == 0 && stats.queued == 0;
        if !done && announced > 0 && idle {
            // the hub asks within a moment of each announcement; give stragglers a few seconds
            finished_at.get_or_insert_with(Instant::now);
            if finished_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
                done = true;
                println!("t={:>6.1}s uploads done; holding for {:.0}s to watch renewals", start.elapsed().as_secs_f64(), hold.as_secs_f64());
                next_report = Instant::now();
            }
        } else if !idle {
            finished_at = None;
        }
        if done && finished_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4) + hold) {
            break;
        }
        if Instant::now() > deadline {
            return Err("timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let stats = client.upload_stats();
    let (cached, scan_time, total) = scan_result.unwrap_or_default();
    let gap = grant_times.windows(2).map(|w| w[1] - w[0]).max().unwrap_or_default();
    println!(
        "LEASE: {grants} grant(s)/renewal answer(s), longest renewal gap {:.2}s; {held_back} file(s) were hashed while read-only and announced after it",
        gap.as_secs_f64()
    );
    if let (Some(at), Some(recovered)) = (flap_released_at, flap_recovered_at) {
        println!("FLAP: read-only for {:.1}s and back without a manual request", recovered.duration_since(at).as_secs_f64());
    }
    if announced < total {
        return Err(format!("only {announced} of {total} files were announced"));
    }
    let (rss, hwm, fds) = usage();
    println!(
        "SEED DONE in {:.1}s: announced {announced} files, uploaded {} (peak {} in flight, peak {} KB buffered); \
         scan {:.1}s with {cached} cached hashes, first announcement at {:.1}s; lease grants/renewals seen {grants}, snapshots put {seeds}, resends {resends}, snapshots received {snapshots_seen}; \
         rss now {rss} MB, peak {hwm} MB (sampled {} MB), open files now {fds}, peak sampled {}",
        start.elapsed().as_secs_f64(),
        stats.done,
        stats.peak_in_flight,
        stats.peak_buffered_bytes / 1024,
        scan_time.as_secs_f64(),
        first_batch.unwrap_or_default().as_secs_f64(),
        peaks.rss,
        peaks.fds,
    );
    // hand the lease back, as the app does when its library closes: the next device should not
    // wait out the TTL plus the lock delay for a lease nobody holds any more
    if glue.status().holder_is_us {
        client.release_lease(glue.local().position);
        std::thread::sleep(Duration::from_millis(500));
    }
    client.shutdown();
    Ok(())
}

/// What the scan finds in a library, without a hub.
fn count(lib: &Path) -> Result<(), String> {
    let roots = Roots::new(lib.to_string_lossy());
    let mut cache = HashCache::load(lib);
    let mut all = Vec::new();
    files::scan_batched(lib, &roots, &mut Known::new(), &mut cache, &AtomicBool::new(false), 50, &mut |b| all.extend(b));
    let mut by_kind = std::collections::BTreeMap::new();
    for f in &all {
        let ext = f.path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        *by_kind.entry(ext).or_insert(0) += 1;
    }
    println!("{} files ({} cached): {:?}", all.len(), cache.len(), by_kind);
    Ok(())
}

fn event_name(e: &Event) -> &'static str {
    match e {
        Event::Connected => "Connected",
        Event::Disconnected(_) => "Disconnected",
        Event::Welcome { .. } => "Welcome",
        Event::Records { .. } => "Records",
        Event::Snapshot { .. } => "Snapshot",
        Event::Acked(_) => "Acked",
        Event::LeaseGranted { .. } => "LeaseGranted",
        Event::LeaseDenied { .. } => "LeaseDenied",
        Event::LeaseState(_) => "LeaseState",
        Event::LeaseLost { .. } => "LeaseLost",
        Event::HandoverPrompt { .. } => "HandoverPrompt",
        Event::FileList(_) => "FileList",
        Event::FilesGone(_) => "FilesGone",
        Event::FileDone { .. } => "FileDone",
        Event::FileProgress { .. } => "FileProgress",
        Event::Resend { .. } => "Resend",
        Event::Error { .. } => "Error",
    }
}

fn actions_tick(glue: &mut Glue, client: &SyncClient, now: u64, seeds: &mut u32, resends: &mut u32) {
    for action in glue.tick(now) {
        match action {
            Action::RequestLease { travel } => client.request_lease(travel),
            Action::ReleaseLease { at } => client.release_lease(at),
            Action::AnswerHandover { to, accept } => client.answer_handover(to, accept),
            Action::SeedSnapshot => *seeds += 1,
            Action::ResendFrom { from } => {
                *resends += 1;
                println!("RESEND from seq {}", from.seq);
            }
            _ => {}
        }
    }
}

fn replica(url: &str, lib: &Path, expect_seq: Option<u64>) -> Result<(), String> {
    let start = Instant::now();
    std::fs::create_dir_all(lib).map_err(|e| e.to_string())?;
    let creds = pair_qr_as(url, Some("replica-B".into()), Some(DeviceKind::Desktop)).map_err(|e| e.to_string())?;
    let client = SyncClient::start(
        creds,
        ClientConfig { name: "replica-B".into(), kind: DeviceKind::Desktop, files: FilePolicy::Full, caps: Vec::new(), have: Position::ZERO },
    );
    let roots = Roots::new(lib.to_string_lossy());
    let mut peaks = Peaks::default();
    let mut snapshot: Option<(usize, f64)> = None;
    let mut position = Position::ZERO;
    let mut wanted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut done = 0usize;
    let mut bytes_done = 0u64;
    let mut sizes = std::collections::HashMap::new();
    let mut records = 0usize;
    let mut next_report = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(3600);
    loop {
        for event in client.poll_events() {
            match event {
                Event::Snapshot { at, snap } => {
                    position = at;
                    println!("t={:>6.1}s snapshot at seq {}: {} bytes", start.elapsed().as_secs_f64(), at.seq, snap.len());
                    snapshot = Some((snap.len(), start.elapsed().as_secs_f64()));
                }
                Event::Records { prev, items } => {
                    position = prev;
                    for record in &items {
                        position = position.advance(record).map_err(|e| e.to_string())?;
                    }
                    records += items.len();
                    println!("t={:>6.1}s applied {} record(s); at seq {}", start.elapsed().as_secs_f64(), items.len(), position.seq);
                }
                Event::FileList(files) => {
                    for file in files {
                        if wanted.insert(file.hash.clone())
                            && let Some(dest) = files::local_file(&roots, &file.path)
                        {
                            sizes.insert(file.hash.clone(), file.size);
                            client.want_file(&file.hash, dest);
                        }
                    }
                }
                Event::FileDone { hash, .. } => {
                    done += 1;
                    bytes_done += sizes.get(&hash).copied().unwrap_or(0);
                }
                Event::Error { message, .. } => println!("error: {message}"),
                Event::Disconnected(why) => println!("disconnected: {why}"),
                _ => {}
            }
        }
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(1);
            report(start, &mut peaks, &format!("files {done}/{} ({} MB) at seq {}", wanted.len(), bytes_done >> 20, position.seq));
        }
        let files_done = snapshot.is_some() && !wanted.is_empty() && done == wanted.len();
        if files_done && expect_seq.is_none_or(|seq| position.seq >= seq) {
            break;
        }
        if Instant::now() > deadline {
            return Err(format!("timed out: files {done}/{} at seq {}", wanted.len(), position.seq));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (rss, hwm, fds) = usage();
    let (snap_len, snap_at) = snapshot.unwrap_or_default();
    println!(
        "REPLICA DONE in {:.1}s: snapshot {snap_len} bytes at {snap_at:.1}s, {done} files ({} MB), {records} record(s), at seq {}; \
         rss now {rss} MB, peak {hwm} MB, open files now {fds}, peak sampled {}",
        start.elapsed().as_secs_f64(),
        bytes_done >> 20,
        position.seq,
        peaks.fds
    );
    client.shutdown();
    Ok(())
}

/// Take the lease on an empty view and push records (edit propagation).
fn push(url: &str, name: &str, lines: &[String]) -> Result<(), String> {
    let creds = pair_qr_as(url, Some(name.into()), Some(DeviceKind::Desktop)).map_err(|e| e.to_string())?;
    let client = SyncClient::start(
        creds,
        ClientConfig { name: name.into(), kind: DeviceKind::Desktop, files: FilePolicy::Full, caps: Vec::new(), have: Position::ZERO },
    );
    let mut head: Option<Position> = None;
    let mut pushed = false;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        for event in client.poll_events() {
            match event {
                Event::Welcome { head: h, .. } if head.is_none() => {
                    head = Some(h);
                    println!("welcome: head seq {}; asking for the lease", h.seq);
                    client.request_lease(false);
                }
                Event::LeaseGranted { epoch: e, .. } if !pushed => {
                    let Some(h) = head else { continue };
                    let mut at = h;
                    let mut items = Vec::new();
                    for (i, line) in lines.iter().enumerate() {
                        let record = Record { seq: h.seq + 1 + i as u64, line: line.clone() };
                        at = at.advance(&record).map_err(|e| e.to_string())?;
                        items.push(record);
                    }
                    println!("pushing {} record(s) from seq {}", items.len(), h.seq + 1);
                    client.push_records(e, h, items);
                    pushed = true;
                }
                Event::Acked(at) => {
                    println!("pushed records acknowledged at seq {}", at.seq);
                    client.release_lease(at);
                    std::thread::sleep(Duration::from_millis(300));
                    client.shutdown();
                    return Ok(());
                }
                Event::Error { message, .. } => println!("error: {message}"),
                Event::Disconnected(why) => println!("disconnected: {why}"),
                _ => {}
            }
        }
        if Instant::now() > deadline {
            return Err("timed out waiting for the ack".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
