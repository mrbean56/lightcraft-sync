//! `lightcraft-sync`: the LightCraft sync hub.
//!
//! One instance runs beside the library (CT 111): it holds the lease, the record log, the latest
//! snapshot and a content-addressed file store, and speaks the protocol in `lightcraft-sync-proto`
//! over TLS + WebSocket, or over plain WebSocket behind a TLS-terminating proxy or tunnel. Pairing
//! is a QR token or a 6-digit SPAKE2 PIN; clients then authenticate every connection with an HMAC
//! challenge. Admin commands (`pair`, `devices`, `revoke`, `status`)
//! go through a 0600 unix socket in the data directory.
//!
//! The hub never parses ops: record lines and snapshots are stored opaquely.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod files;
mod hub;
mod pairing;
pub mod qr;
mod storage;
mod tls;
mod web;

pub use hub::{ADMIN_SOCKET, Config, Hub, PinOutcome, TlsMode};
pub use web::AdminConfig;

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How many log lines the admin UI's logs page can show (the journal has everything).
const RECENT_CAPACITY: usize = 500;

/// `(unix milliseconds, level, message)`, oldest first.
static RECENT: Mutex<VecDeque<(u64, &'static str, String)>> = Mutex::new(VecDeque::new());

/// The last `limit` hub log lines, oldest first, for the admin UI. A copy: the caller never holds
/// the log lock while rendering.
pub fn recent_logs(limit: usize) -> Vec<(u64, &'static str, String)> {
    let recent = match RECENT.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let skip = recent.len().saturating_sub(limit);
    recent.iter().skip(skip).cloned().collect()
}

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        eprintln!("{:>5} {}", record.level(), record.args());
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        if let Ok(mut recent) = RECENT.lock() {
            if recent.len() == RECENT_CAPACITY {
                recent.pop_front();
            }
            recent.push_back((at, record.level().as_str(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

/// Send the hub's own log lines to stderr, where systemd's journal picks them up.
pub fn init_logging() {
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);
}
