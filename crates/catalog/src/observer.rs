//! Watching the records a [`crate::Journal`] appends: the feed for the sync client's outgoing queue.
//!
//! The observer is called on the thread that appended (the UI thread), after the record is
//! durable, once per record, in `seq` order. It must never block: [`RecordQueue`] is a bounded
//! queue whose [`RecordQueue::record`] fails at once when full, and sets an overflow flag instead
//! of dropping a record silently — the client then re-reads the log from its last acknowledged
//! `seq` ([`crate::Journal::log_lines`]) and nothing is lost.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};

/// Told of every record appended locally (`seq`, the exact log line without its newline).
pub trait RecordObserver: Send {
    /// Called once per record, in order, after the append succeeded. Must not block.
    fn record(&self, seq: u64, line: &str);
}

/// A bounded, non-blocking observer: hands records to a background thread.
pub struct RecordQueue {
    tx: SyncSender<(u64, String)>,
    overflowed: Arc<AtomicBool>,
}

impl RecordObserver for RecordQueue {
    fn record(&self, seq: u64, line: &str) {
        match self.tx.try_send((seq, line.to_string())) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => self.overflowed.store(true, Ordering::Release),
        }
    }
}

/// A record queue of `capacity` records, its receiving end, and the overflow flag.
pub fn record_queue(capacity: usize) -> (RecordQueue, Receiver<(u64, String)>, Arc<AtomicBool>) {
    let (tx, rx) = std::sync::mpsc::sync_channel(capacity.max(1));
    let overflowed = Arc::new(AtomicBool::new(false));
    (RecordQueue { tx, overflowed: overflowed.clone() }, rx, overflowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{Journal, LOG};
    use crate::{FsStore, Op};

    #[test]
    fn appended_records_are_observed_and_quiet_ones_are_not() {
        let dir = std::env::temp_dir().join(format!("lc-observer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut j, mut c, _) = Journal::open(Box::new(FsStore::open(&dir).unwrap())).unwrap();
        let (q, rx, overflowed) = record_queue(8);
        j.set_observer(Some(Box::new(q)));
        let ops =
            vec![Op::SetLabelName { label: crate::ColorLabel::Red, name: Some("Warm".into()) }, Op::SetBrowsed { folder: "/f".into(), at: None }];
        let mut applied = Vec::new();
        for op in &ops {
            c.apply(op.clone()).unwrap();
            applied.push(op.clone());
        }
        j.append(&applied).unwrap();
        for (i, op) in ops.iter().enumerate() {
            let (seq, line) = rx.try_recv().unwrap();
            assert_eq!(seq, i as u64 + 1);
            assert_eq!(line, crate::journal::encode_record(seq, op));
        }
        // an empty batch is still a record (the replica catch-up path appends them)
        j.append_quiet(&[Op::Batch { ops: Vec::new() }]).unwrap();
        assert!(rx.try_recv().is_err(), "quiet appends are not observed");
        assert!(!overflowed.load(std::sync::atomic::Ordering::Acquire));
        drop(j);
        // the log holds both appends
        let log = std::fs::read_to_string(dir.join(LOG)).unwrap();
        assert_eq!(log.lines().count(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_queue_sets_the_overflow_flag_instead_of_blocking() {
        let dir = std::env::temp_dir().join(format!("lc-observer-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut j, mut c, _) = Journal::open(Box::new(FsStore::open(&dir).unwrap())).unwrap();
        let (q, _rx, overflowed) = record_queue(1);
        j.set_observer(Some(Box::new(q)));
        let op = Op::SetLabelName { label: crate::ColorLabel::Red, name: Some("Warm".into()) };
        c.apply(op.clone()).unwrap();
        j.append(&[op.clone(), op.clone(), op]).unwrap();
        assert!(overflowed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(j.seq(), 3, "every record is still in the log");
        let _ = &c;
        drop(j);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
