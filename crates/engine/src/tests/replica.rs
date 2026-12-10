//! The sync client's engine side: seeding a replica from a snapshot, live records, read-only mode,
//! the durable outgoing queue, compaction delay and the presets file.

use serde_json::json;

use crate::Session;
use crate::replica::SyncOutgoing;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("lc-replica-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn open(dir: &std::path::Path, seed: bool) -> Session {
    let mut s = Session::new();
    s.open_library(dir, seed).unwrap();
    s
}

/// Drain the feed and put the records in portable form, as the sync client does before sending.
fn drain(s: &mut Session, dir: &std::path::Path, inbox: &crate::replica::SyncInbox) -> Vec<lightcraft_sync_proto::Record> {
    assert!(!inbox.overflowed(), "the feed must not overflow in these tests");
    let root = dir.to_string_lossy().into_owned();
    let mut out = Vec::new();
    while let Ok((seq, line)) = inbox.records.try_recv() {
        let ported = lightcraft_catalog::to_portable(&line, &root).unwrap();
        assert_eq!(ported.seq, seq);
        out.push(lightcraft_sync_proto::Record { seq, line: ported.line });
    }
    let _ = s;
    out
}

#[test]
fn a_replica_is_seeded_from_a_snapshot_then_follows_the_records() {
    let a_dir = temp_dir("a");
    let b_dir = temp_dir("b");
    let mut a = open(&a_dir, true);
    let inbox_a = a.sync_attach(64).unwrap();
    let (snap, at) = a.sync_snapshot().unwrap();
    assert_eq!(at.seq, a.sync_position().unwrap().seq);

    let mut b = open(&b_dir, true); // a demo library of its own, replaced by the snapshot
    let _inbox_b = b.sync_attach(64).unwrap();
    b.set_read_only(true);
    b.install_snapshot(&snap, at).unwrap();
    assert_eq!(b.catalog.len(), a.catalog.len());
    assert!(b.is_read_only(), "installing a snapshot keeps the replica read-only");

    // the lease holder edits; the record travels to the replica
    let id = a.selection.active.unwrap();
    a.execute("photo.rate", &json!({"rating": 5})).unwrap();
    let records = drain(&mut a, &a_dir, &inbox_a);
    assert_eq!(records.first().map(|r| r.seq), Some(at.seq + 1));
    let pos = b.apply_remote(&records).unwrap();
    assert_eq!(b.catalog.photo(id).unwrap().rating, 5);
    assert_eq!(pos, a.sync_position().unwrap(), "both devices chain the same portable records");
    assert_eq!(b.sync_state().unwrap().position, pos);

    // the replica's own log holds them: a restart has the change and the same position
    drop(b);
    let mut b = open(&b_dir, true);
    assert_eq!(b.catalog.photo(id).unwrap().rating, 5);
    b.sync_attach(64).unwrap();
    assert_eq!(b.sync_position().unwrap(), pos);
    let _ = std::fs::remove_dir_all(&a_dir);
    let _ = std::fs::remove_dir_all(&b_dir);
}

#[test]
fn a_replica_refuses_local_edits_but_takes_the_holders_records() {
    let a_dir = temp_dir("ro-a");
    let b_dir = temp_dir("ro-b");
    let mut a = open(&a_dir, true);
    let _inbox_a = a.sync_attach(64).unwrap();
    let (snap, at) = a.sync_snapshot().unwrap();
    let mut b = open(&b_dir, true);
    let _inbox_b = b.sync_attach(64).unwrap();
    b.set_read_only(true);
    b.install_snapshot(&snap, at).unwrap();

    let before = b.catalog.to_snapshot();
    let err = b.execute("photo.rate", &json!({"rating": 3})).unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    assert_eq!(b.catalog.to_snapshot(), before, "nothing changed");
    assert!(b.execute("edit.undo", &json!({})).is_err());
    // a Local/selection command that changes no catalog state keeps working
    let id = b.selection.active.unwrap();
    b.execute("library.select", &json!({"ids": [id.0]})).unwrap();

    // the lease is granted: edits go through again
    b.set_read_only(false);
    b.selection = crate::Selection::single(id);
    b.execute("photo.rate", &json!({"rating": 3})).unwrap();
    assert_eq!(b.catalog.photo(id).unwrap().rating, 3);
    let _ = std::fs::remove_dir_all(&a_dir);
    let _ = std::fs::remove_dir_all(&b_dir);
}

#[test]
fn gaps_and_out_of_order_records_are_refused() {
    let dir = temp_dir("gap");
    let mut s = open(&dir, true);
    let _inbox = s.sync_attach(8).unwrap();
    let at = s.sync_position().unwrap();
    let record = |seq: u64| lightcraft_sync_proto::Record {
        seq,
        line: lightcraft_catalog::journal::encode_record(seq, &lightcraft_catalog::Op::Batch { ops: vec![] }),
    };
    let err = s.apply_remote(&[record(at.seq + 2)]).unwrap_err();
    assert!(err.to_string().contains("does not follow"), "{err}");
    // the right seq applies (an empty batch is a legitimate catch-up record)
    s.apply_remote(&[record(at.seq + 1)]).unwrap();
    assert_eq!(s.sync_position().unwrap().seq, at.seq + 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_outgoing_queue_is_the_log_after_the_acknowledged_seq() {
    let dir = temp_dir("outbox");
    let mut s = open(&dir, true);
    let _inbox = s.sync_attach(64).unwrap();
    let start = s.sync_snapshot().unwrap().1;
    s.execute("photo.rate", &json!({"rating": 2})).unwrap();
    let out = s.sync_records_since(start.seq).unwrap();
    let SyncOutgoing::Records(records) = out else { panic!("the log still holds the record") };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].seq, start.seq + 1);
    let position = s.sync_position().unwrap();
    s.sync_set_acked(position).unwrap();
    assert_eq!(s.sync_records_since(position.seq).unwrap(), SyncOutgoing::Records(vec![]));
    // state.json remembers it for a restart
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(".sync/state.json")).unwrap()).unwrap();
    assert_eq!(saved["lastAcked"].as_u64(), Some(position.seq));
    drop(s);
    let mut s = open(&dir, true);
    s.sync_attach(64).unwrap();
    assert_eq!(s.sync_state().unwrap().last_acked, position.seq);
    assert_eq!(s.sync_position().unwrap(), position);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compaction_waits_while_the_hub_has_not_acknowledged_the_log() {
    let dir = temp_dir("compact");
    let mut s = open(&dir, true);
    let _inbox = s.sync_attach(64).unwrap();
    let start = s.sync_snapshot().unwrap().1;
    s.library.as_mut().unwrap().journal_mut().policy = lightcraft_catalog::SnapshotPolicy { max_records: 1, max_bytes: u64::MAX };
    s.execute("photo.rate", &json!({"rating": 2})).unwrap();
    assert!(!s.library.as_ref().unwrap().journal().snapshot_running(), "the unacknowledged record keeps the log");
    match s.sync_records_since(start.seq).unwrap() {
        SyncOutgoing::Records(records) => assert_eq!(records.len(), 1),
        SyncOutgoing::NeedsSnapshot => panic!("the log still holds the record"),
    }
    // closing keeps the log too
    s.close_library().unwrap();
    assert!(std::fs::metadata(dir.join("catalog.log")).unwrap().len() > 0, "the closing snapshot is skipped");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_replica_reopens_read_only_and_appends_nothing_at_open() {
    let a_dir = temp_dir("reopen-a");
    let b_dir = temp_dir("reopen-b");
    let mut a = open(&a_dir, true);
    let _inbox_a = a.sync_attach(64).unwrap();
    let (snap, at) = a.sync_snapshot().unwrap();
    let mut b = open(&b_dir, true);
    let _inbox_b = b.sync_attach(64).unwrap();
    b.set_read_only(true);
    b.install_snapshot(&snap, at).unwrap();
    let seq = b.library.as_ref().unwrap().journal().seq();
    b.close_library().unwrap(); // no record to keep: the closing snapshot is written
    drop(b);

    let mut b = open(&b_dir, true);
    assert!(b.is_read_only(), "the replica opened read-only");
    assert_eq!(b.library.as_ref().unwrap().journal().seq(), seq, "the open appended nothing");
    let id = b.selection.active.unwrap();
    assert!(b.execute("photo.rate", &json!({"rating": 1})).is_err());
    b.sync_attach(64).unwrap();
    assert_eq!(b.sync_position().unwrap(), at);
    assert_eq!(b.catalog.photo(id).unwrap().rating, a.catalog.photo(id).unwrap().rating);
    let _ = std::fs::remove_dir_all(&a_dir);
    let _ = std::fs::remove_dir_all(&b_dir);
}

#[test]
fn presets_travel_as_a_file() {
    let a_dir = temp_dir("presets-a");
    let b_dir = temp_dir("presets-b");
    let mut a = open(&a_dir, true);
    let _inbox_a = a.sync_attach(64).unwrap();
    let (snap, at) = a.sync_snapshot().unwrap();
    a.execute("preset.create", &json!({"name": "Replica Preset"})).unwrap();
    let bytes = a.presets_file().unwrap().expect("presets.json written by the command");
    assert!(String::from_utf8_lossy(&bytes).contains("Replica Preset"));

    let mut b = open(&b_dir, true);
    let _inbox_b = b.sync_attach(64).unwrap();
    b.set_read_only(true);
    b.install_snapshot(&snap, at).unwrap();
    assert!(!b.presets.iter().any(|p| p.name == "Replica Preset"));
    b.install_presets_file(&bytes).unwrap();
    assert!(b.presets.iter().any(|p| p.name == "Replica Preset"));
    assert_eq!(b.presets_file().unwrap().as_deref(), Some(&bytes[..]));
    let _ = std::fs::remove_dir_all(&a_dir);
    let _ = std::fs::remove_dir_all(&b_dir);
}

#[test]
fn named_roots_are_read_from_roots_json_and_rewrite_incoming_paths() {
    let b_dir = temp_dir("roots-b");
    let mut b = open(&b_dir, true);
    let _inbox = b.sync_attach(64).unwrap();
    b.sync_set_roots(&[("SDCARD".to_string(), "/tmp/lc-card".to_string())]).unwrap();
    assert!(b_dir.join(".sync").join("roots.json").exists());

    // a record the holder made from a path under its own SDCARD root (portable form)
    let op = lightcraft_catalog::Op::AddPhoto {
        photo: Box::new(lightcraft_catalog::Photo::new(
            lightcraft_catalog::PhotoId(900),
            lightcraft_catalog::Source::File { path: "@SDCARD/DCIM/a.jpg".into() },
            "a.jpg",
            "JPEG",
            10,
            10,
            "t",
        )),
    };
    let seq = b.sync_position().unwrap().seq + 1;
    let record = lightcraft_sync_proto::Record { seq, line: lightcraft_catalog::journal::encode_record(seq, &op) };
    b.apply_remote(&[record]).unwrap();
    let photo = b.catalog.photo(lightcraft_catalog::PhotoId(900)).unwrap();
    match &photo.source {
        lightcraft_catalog::Source::File { path } => assert_eq!(path, "/tmp/lc-card/DCIM/a.jpg"),
        lightcraft_catalog::Source::Demo { .. } => panic!("demo"),
    }

    // a root this device does not know stays unresolved: the edit applies, the file is offline
    let op = lightcraft_catalog::Op::AddPhoto {
        photo: Box::new(lightcraft_catalog::Photo::new(
            lightcraft_catalog::PhotoId(901),
            lightcraft_catalog::Source::File { path: "@USERDATA/x/b.jpg".into() },
            "b.jpg",
            "JPEG",
            10,
            10,
            "t",
        )),
    };
    let seq = b.sync_position().unwrap().seq + 1;
    let record = lightcraft_sync_proto::Record { seq, line: lightcraft_catalog::journal::encode_record(seq, &op) };
    b.apply_remote(&[record]).unwrap();
    let photo = b.catalog.photo(lightcraft_catalog::PhotoId(901)).unwrap();
    match &photo.source {
        lightcraft_catalog::Source::File { path } => assert_eq!(path, "@USERDATA/x/b.jpg"),
        lightcraft_catalog::Source::Demo { .. } => panic!("demo"),
    }

    // the table is device-local and read again when the library opens
    b.close_library().unwrap();
    drop(b);
    let mut again = open(&b_dir, false);
    again.sync_attach(64).unwrap();
    assert_eq!(again.sync_roots().local_path("@SDCARD/DCIM/a.jpg").as_deref(), Some("/tmp/lc-card/DCIM/a.jpg"));
    assert_eq!(again.sync_roots().local_path("@USERDATA/x/b.jpg"), None);
}

/// The changes a divergence set aside are re-applied as new records once the lease is held: the
/// rating a conflict copy holds comes back on top of the current catalog, and the feed pushes it.
#[test]
fn a_conflict_copy_is_re_applied_as_new_records() {
    let dir = temp_dir("conflict");
    let mut a = open(&dir, true);
    let inbox = a.sync_attach(64).unwrap();
    let id = a.selection.active.unwrap();
    a.execute("photo.rate", &json!({"rating": 5})).unwrap();
    let first = drain(&mut a, &dir, &inbox);
    assert_eq!(first.len(), 1);
    // the app flushes before copying: the log's writer thread may still hold the last records
    a.flush_log().unwrap();

    // the copy a `SaveConflictCopy` writes: the log, and the seq the hub had acknowledged
    let conflict = dir.join(".sync").join("conflicts").join("1-epoch0");
    std::fs::create_dir_all(&conflict).unwrap();
    std::fs::copy(dir.join("catalog.log"), conflict.join("catalog.log")).unwrap();
    assert!(std::fs::read_to_string(conflict.join("catalog.log")).unwrap().lines().count() >= 1, "the copy holds the record");
    std::fs::write(conflict.join("manifest.json"), br#"{"ackedSeq": 0, "positionSeq": 1, "hubHeadSeq": 0}"#).unwrap();

    // the catalog goes back to what the hub holds, then the copy is re-applied
    a.execute("photo.rate", &json!({"rating": 0})).unwrap();
    assert_eq!(a.catalog.photo(id).unwrap().rating, 0);
    assert_eq!(drain(&mut a, &dir, &inbox).len(), 1);
    let report = a.sync_reapply_conflict(&conflict).unwrap();
    assert_eq!(report, crate::replica::Reapplied { applied: 1, skipped: 0 });
    assert_eq!(a.catalog.photo(id).unwrap().rating, 5);
    let pushed = drain(&mut a, &dir, &inbox);
    assert_eq!(pushed.len(), 1, "re-applied records are this device's to push");
    assert_eq!(pushed[0].seq, a.sync_position().unwrap().seq);

    // and only while this device may write
    a.set_read_only(true);
    assert!(a.sync_reapply_conflict(&conflict).is_err(), "a replica re-applies nothing");
    a.set_read_only(false);
    // a compacted copy (no log) has no records to replay
    let compacted = dir.join(".sync").join("conflicts").join("2-epoch0");
    std::fs::create_dir_all(&compacted).unwrap();
    assert_eq!(a.sync_reapply_conflict(&compacted).unwrap(), crate::replica::Reapplied::default());
    let _ = std::fs::remove_dir_all(&dir);
}
