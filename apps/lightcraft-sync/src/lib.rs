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

pub use hub::{ADMIN_SOCKET, Config, Hub, PinOutcome, TlsMode};

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        eprintln!("{:>5} {}", record.level(), record.args());
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

/// Send the hub's own log lines to stderr, where systemd's journal picks them up.
pub fn init_logging() {
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);
}
