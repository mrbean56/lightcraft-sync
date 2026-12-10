//! Cold-start file sync without a window: the desktop app's own `live_sync` loop (worker, scan
//! priority, announce queue, client) against a real hub, so a cold seed is exercised end to end.
//!
//! ```text
//! cargo run --release -p lightcraft-ui-egui --example sync_cold_start -- \
//!     --library DIR --url lcsync://127.0.0.1:7991/pair?t=…&fp=… --seconds 60
//! ```
//!
//! Pairs the library on the first run (`.sync/credentials.json`), then ticks `LiveSync` every
//! 20 ms until `--seconds` have passed, logging the app's sync lines to stderr. The hub side is
//! checked with `lightcraft-sync status`. Used by `scratch/round6/cold-start-e2e.sh`.

use std::time::{Duration, Instant};

use lightcraft_engine::Session;
use lightcraft_sync_proto::DeviceKind;
use lightcraft_ui_egui::{LightcraftApp, Services};

fn main() {
    let mut library = None;
    let mut url = None;
    let mut seconds = 60.0f64;
    let mut name = "sync-cold-start".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--library" => library = args.next(),
            "--url" => url = args.next(),
            "--seconds" => seconds = args.next().and_then(|v| v.parse().ok()).unwrap_or(60.0),
            "--name" => name = args.next().unwrap_or(name),
            other => {
                eprintln!("sync_cold_start: unknown option `{other}`");
                std::process::exit(2);
            }
        }
    }
    let Some(library) = library.map(std::path::PathBuf::from) else {
        eprintln!("sync_cold_start: --library DIR is required");
        std::process::exit(2);
    };

    install_logger();
    std::fs::create_dir_all(&library).expect("library folder");

    if let Some(url) = url
        && lightcraft_sync_glue::credentials::load(&library).expect("read credentials").is_none()
    {
        let creds = lightcraft_sync_client::pair_qr_as(&url, Some(name.clone()), Some(DeviceKind::Desktop))
            .unwrap_or_else(|e| panic!("pairing with {url}: {e}"));
        lightcraft_sync_glue::credentials::save(&library, &creds).expect("save credentials");
        log::info!("paired as {} with {}:{}", creds.device.0, creds.host, creds.port);
    }

    let mut session = Session::new().with_fs().with_system_clock();
    session.open_library(&library, false).unwrap_or_else(|e| panic!("open {}: {e}", library.display()));
    // A real library always has catalogue records and seeds them on a fresh hub, which is how it
    // comes to hold the edit lease and scan. An empty one has nothing to seed, so make one record
    // the way a user action would.
    if session.sync_position().map(|p| p.seq).unwrap_or(0) == 0 {
        session.execute("album.create", &serde_json::json!({ "name": "Sync e2e" })).unwrap_or_else(|e| panic!("album.create: {e}"));
    }
    let mut app = LightcraftApp::new(session, Services::default());
    // the e2e box may have no usable adapter: the sync path needs none
    app.ui.settings.gpu = false;
    let ctx = egui::Context::default();

    log::info!("ticking the live sync loop for {seconds} s");
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    while Instant::now() < deadline {
        lightcraft_ui_egui::live_sync::LiveSync::tick(&mut app, &ctx);
        std::thread::sleep(Duration::from_millis(20));
    }
    log::info!("done: {}", summary(&app));
}

fn summary(app: &LightcraftApp) -> String {
    let status = app.live_sync.status();
    let local = app.live_sync.local();
    format!(
        "connected={} holder={} position={} pending={} running={}",
        status.connected,
        status.holder_is_us,
        local.position.seq,
        local.pending(),
        app.live_sync.running()
    )
}

/// The app's own sync lines (`Shared N file(s)…`) with milliseconds since start, so the harness can
/// time the first announcement.
fn install_logger() {
    struct Line;
    impl log::Log for Line {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.target().starts_with("lightcraft")
        }
        fn log(&self, record: &log::Record) {
            static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            let start = START.get_or_init(Instant::now);
            eprintln!("{:>7.1} ms {} {}", start.elapsed().as_secs_f64() * 1000.0, record.level(), record.args());
        }
        fn flush(&self) {}
    }
    let _ = log::set_boxed_logger(Box::new(Line));
    log::set_max_level(log::LevelFilter::Info);
}
