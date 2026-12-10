//! `lightcraft-sync` command line: run the hub, pair devices, inspect and revoke.
//!
//! ```text
//! lightcraft-sync serve --data DIR [--listen 0.0.0.0:7991] [--name NAME]
//! lightcraft-sync pair qr --data DIR [--host HOST]
//! lightcraft-sync pair pin --data DIR
//! lightcraft-sync devices --data DIR
//! lightcraft-sync revoke DEVICE --data DIR
//! lightcraft-sync status --data DIR
//! lightcraft-sync health --data DIR        (exit 0 when the hub answers on admin.sock)
//! lightcraft-sync gc --data DIR            (hub stopped: drop content no path references)
//! ```
//!
//! The directory and listen address may also come from `LCS_DATA` and `LCS_LISTEN`, and the hub name
//! from `LCS_NAME`; a flag wins over the environment. Docker and systemd use these.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use lightcraft_sync::qr;
use lightcraft_sync::{ADMIN_SOCKET, Config, Hub};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lightcraft-sync: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Drop content that no index path references (a moved or deleted file leaves its blob behind).
/// Refused while the hub runs: a removal and its GC must not race a client that still wants the
/// content, and a seed has blobs on disk whose path is not in the index yet.
async fn gc(args: &[String]) -> Result<(), String> {
    let flags = parse(args)?;
    let data = flags.data_dir()?;
    if Admin::connect(&data).await.is_ok() {
        return Err("the hub is running: stop it first (a client may still want that content)".into());
    }
    let store = lightcraft_sync::files::FileStore::open(&data).map_err(|e| format!("{}: {e}", data.display()))?;
    let index = store.files(lightcraft_sync_proto::FilePolicy::Full);
    let (files, bytes) = lightcraft_sync::files::gc(&data, &index).map_err(|e| format!("{}: {e}", data.display()))?;
    println!("{} path(s) in the index; removed {files} unreferenced file(s), {:.1} MB freed", index.len(), bytes as f64 / 1e6);
    Ok(())
}

async fn run(args: Vec<String>) -> Result<(), String> {
    lightcraft_sync::init_logging();
    let Some(command) = args.first() else {
        usage();
        return Err("missing command".into());
    };
    match command.as_str() {
        "serve" => serve(&args[1..]).await,
        "pair" => pair(&args[1..]).await,
        "devices" | "status" | "revoke" => admin_command(command, &args[1..]).await,
        "health" => health(&args[1..]).await,
        "gc" => gc(&args[1..]).await,
        "help" | "--help" | "-h" => {
            usage();
            Ok(())
        }
        "--version" | "-V" | "version" => {
            println!("lightcraft-sync {}+sync ({})", env!("CARGO_PKG_VERSION"), env!("LIGHTCRAFT_GIT_COMMIT"));
            Ok(())
        }
        other => {
            usage();
            Err(format!("unknown command {other}"))
        }
    }
}

fn usage() {
    eprintln!(
        "lightcraft-sync: LightCraft sync hub\n\n\
         USAGE:\n  \
         lightcraft-sync serve --data DIR [--listen 0.0.0.0:7991] [--name NAME]\n  \
         lightcraft-sync pair qr --data DIR [--host HOST]\n  \
         lightcraft-sync pair pin --data DIR\n  \
         lightcraft-sync devices --data DIR\n  \
         lightcraft-sync revoke DEVICE --data DIR\n  \
         lightcraft-sync status --data DIR\n  \
         lightcraft-sync health --data DIR\n  \
         lightcraft-sync gc --data DIR\n  \
         lightcraft-sync --version"
    );
}

#[derive(Default)]
struct Flags {
    data: Option<PathBuf>,
    listen: Option<SocketAddr>,
    name: Option<String>,
    host: Option<String>,
    positional: Vec<String>,
}

fn parse(args: &[String]) -> Result<Flags, String> {
    let mut flags = Flags::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data" => {
                i += 1;
                flags.data = Some(PathBuf::from(args.get(i).ok_or("--data needs a directory")?));
            }
            "--listen" => {
                i += 1;
                let value = args.get(i).ok_or("--listen needs an address")?;
                flags.listen = Some(value.parse().map_err(|e| format!("bad --listen {value:?}: {e}"))?);
            }
            "--name" => {
                i += 1;
                flags.name = Some(args.get(i).ok_or("--name needs a value")?.clone());
            }
            "--host" => {
                i += 1;
                flags.host = Some(args.get(i).ok_or("--host needs a host")?.clone());
            }
            other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
            other => flags.positional.push(other.to_string()),
        }
        i += 1;
    }
    Ok(flags)
}

impl Flags {
    /// `--data` else `LCS_DATA`: Docker and systemd pass the directory once in the environment.
    fn data_dir(&self) -> Result<PathBuf, String> {
        self.data
            .clone()
            .or_else(|| std::env::var_os("LCS_DATA").map(PathBuf::from))
            .ok_or_else(|| "a data directory is required: pass --data DIR or set LCS_DATA".to_string())
    }

    fn listen_addr(&self) -> Result<SocketAddr, String> {
        if let Some(listen) = self.listen {
            return Ok(listen);
        }
        match std::env::var("LCS_LISTEN") {
            Ok(value) if !value.is_empty() => value.parse().map_err(|e| format!("bad LCS_LISTEN {value:?}: {e}")),
            _ => Ok(Config::default().listen),
        }
    }

    fn hub_name(&self) -> String {
        self.name.clone().or_else(|| std::env::var("LCS_NAME").ok().filter(|name| !name.is_empty())).unwrap_or_else(|| Config::default().name)
    }
}

async fn serve(args: &[String]) -> Result<(), String> {
    let flags = parse(args)?;
    let data = flags.data_dir()?;
    let config = Config { listen: flags.listen_addr()?, name: flags.hub_name(), ..Config::default() };
    let hub = Hub::start(config, &data).await.map_err(|e| format!("cannot start the hub: {e}"))?;
    let status = hub.admin(json!({ "cmd": "status" }));
    println!("hub {:?} listening on {}", status["name"].as_str().unwrap_or(""), hub.addr());
    println!("certificate fingerprint: {}", hub.fingerprint());
    println!("data: {}", hub.data_dir().display());
    println!("pair a device: lightcraft-sync pair qr --data {}", data.display());
    println!("Ctrl-C stops the hub.");
    shutdown_signal().await?;
    println!("shutting down…");
    hub.stop().await;
    Ok(())
}

/// SIGINT (a terminal) or SIGTERM (docker stop, systemctl stop) ends the hub cleanly.
async fn shutdown_signal() -> Result<(), String> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(|e| e.to_string())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.map_err(|e| e.to_string()),
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.map_err(|e| e.to_string())
}

/// Exit 0 when a running hub answers on the admin socket: Docker's HEALTHCHECK, or a manual
/// readiness check for a process that has stopped accepting work.
async fn health(args: &[String]) -> Result<(), String> {
    let flags = parse(args)?;
    let data = flags.data_dir()?;
    let mut admin = Admin::connect(&data).await?;
    admin.send(&json!({ "cmd": "status" })).await?;
    let answer = admin.receive().await?;
    if answer["ok"] != Value::Bool(true) {
        return Err(answer["error"].as_str().unwrap_or("the hub did not answer status").to_string());
    }
    println!("ok");
    Ok(())
}

async fn pair(args: &[String]) -> Result<(), String> {
    let Some(kind) = args.first() else { return Err("pair needs qr or pin".into()) };
    let flags = parse(&args[1..])?;
    let data = flags.data_dir()?;
    match kind.as_str() {
        "qr" => pair_qr(&data, flags.host).await,
        "pin" => pair_pin(&data).await,
        other => Err(format!("pair takes qr or pin, not {other}")),
    }
}

async fn pair_qr(data: &Path, host: Option<String>) -> Result<(), String> {
    let host = host.unwrap_or_else(local_ip);
    let mut admin = Admin::connect(data).await?;
    admin.send(&json!({ "cmd": "pair-qr", "host": host })).await?;
    let answer = admin.receive().await?;
    if answer["ok"] != Value::Bool(true) {
        return Err(answer["error"].as_str().unwrap_or("pairing failed").to_string());
    }
    let url = answer["url"].as_str().ok_or("the hub returned no URL")?.to_string();
    let expires = answer["expires_in"].as_u64().unwrap_or(0);
    println!("{url}");
    println!();
    print!("{}", qr::terminal(&url).map_err(|e| e.to_string())?);
    let png = data.join("pair-qr.png");
    let svg = data.join("pair-qr.svg");
    std::fs::write(&png, qr::png(&url).map_err(|e| e.to_string())?).map_err(|e| format!("cannot write {}: {e}", png.display()))?;
    std::fs::write(&svg, qr::svg(&url).map_err(|e| e.to_string())?).map_err(|e| format!("cannot write {}: {e}", svg.display()))?;
    println!("\nQR image: {} and {}", png.display(), svg.display());
    println!("One-time token, valid {} min. Scan it with the device; no PIN needed.", expires / 60);
    Ok(())
}

async fn pair_pin(data: &Path) -> Result<(), String> {
    let mut admin = Admin::connect(data).await?;
    admin.send(&json!({ "cmd": "pair-pin" })).await?;
    let first = admin.receive().await?;
    if first["ok"] != Value::Bool(true) {
        return Err(first["error"].as_str().unwrap_or("cannot start PIN pairing").to_string());
    }
    let pin = first["pin"].as_str().ok_or("the hub returned no PIN")?;
    println!("PIN: {pin}");
    println!(
        "Enter it on the device. Valid {} min, {} attempts.",
        first["expires_in"].as_u64().unwrap_or(0) / 60,
        first["attempts"].as_u64().unwrap_or(0)
    );
    let outcome = admin.receive().await?;
    if outcome["ok"] != Value::Bool(true) {
        return Err(outcome["error"].as_str().unwrap_or("pairing failed").to_string());
    }
    println!("Paired {:?} ({})", outcome["name"].as_str().unwrap_or(""), outcome["device"].as_str().unwrap_or(""));
    println!("Verification code: {} — the device shows the same 8 hex digits.", outcome["verification"].as_str().unwrap_or(""));
    Ok(())
}

async fn admin_command(command: &str, args: &[String]) -> Result<(), String> {
    let flags = parse(args)?;
    let data = flags.data_dir()?;
    let mut admin = Admin::connect(&data).await?;
    match command {
        "devices" => {
            admin.send(&json!({ "cmd": "devices" })).await?;
            let answer = admin.receive().await?;
            print_devices(&answer);
            Ok(())
        }
        "status" => {
            admin.send(&json!({ "cmd": "status" })).await?;
            let answer = admin.receive().await?;
            print_status(&answer);
            Ok(())
        }
        "revoke" => {
            let device = flags.positional.first().ok_or("revoke needs a device id")?;
            admin.send(&json!({ "cmd": "revoke", "device": device })).await?;
            let answer = admin.receive().await?;
            if answer["ok"] == Value::Bool(true) {
                println!("revoked {device}");
                Ok(())
            } else {
                Err(answer["error"].as_str().unwrap_or("revoke failed").to_string())
            }
        }
        other => Err(format!("unknown command {other}")),
    }
}

fn print_status(status: &Value) {
    println!("hub:        {}", status["name"].as_str().unwrap_or(""));
    println!("listen:     {}", status["listen"].as_str().unwrap_or(""));
    println!("fingerprint:{}", status["fingerprint"].as_str().unwrap_or(""));
    let head = &status["head"];
    println!("head:       seq {} checksum {:016x}", head["seq"].as_u64().unwrap_or(0), head["checksum"].as_u64().unwrap_or(0));
    println!(
        "snapshot:   {} (base seq {}), {} records retained, {} files",
        if status["snapshot"] == Value::Bool(true) { "yes" } else { "no" },
        status["base"]["seq"].as_u64().unwrap_or(0),
        status["records"].as_u64().unwrap_or(0),
        status["files"].as_u64().unwrap_or(0),
    );
    print_lease(&status["lease"]);
    print_devices(status);
}

fn print_lease(lease: &Value) {
    if lease.is_null() {
        println!("lease:      none");
        return;
    }
    println!(
        "lease:      {} ({}) epoch {}, {}",
        lease["holder_name"].as_str().unwrap_or(""),
        lease["holder"].as_str().unwrap_or(""),
        lease["epoch"].as_u64().unwrap_or(0),
        if lease["travel"] == Value::Bool(true) {
            "travel, no expiry".to_string()
        } else {
            format!("expires at unix ms {}", lease["expires_at"].as_u64().unwrap_or(0))
        },
    );
}

fn print_devices(answer: &Value) {
    let Some(devices) = answer["devices"].as_array() else { return };
    if devices.is_empty() {
        println!("no paired devices");
        return;
    }
    println!("\n{:<18} {:<22} {:<8} {:<7} {:>6}", "DEVICE", "NAME", "KIND", "ONLINE", "AT");
    for device in devices {
        println!(
            "{:<18} {:<22} {:<8} {:<7} {:>6}",
            device["device"].as_str().unwrap_or(""),
            device["name"].as_str().unwrap_or(""),
            device["kind"].as_str().unwrap_or(""),
            if device["online"] == Value::Bool(true) { "yes" } else { "no" },
            device["at"]["seq"].as_u64().unwrap_or(0),
        );
    }
}

/// Local address used for the QR when `--host` is not given: a connected UDP socket reveals the
/// outgoing interface without sending a packet.
fn local_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("8.8.8.8:53")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

struct Admin {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Admin {
    async fn connect(data: &Path) -> Result<Admin, String> {
        let path = data.join(ADMIN_SOCKET);
        // The listener is bound just after `serve` starts, so a pairing command run right away
        // gets a few hundred milliseconds of grace.
        let mut last = None;
        for _ in 0..40 {
            match UnixStream::connect(&path).await {
                Ok(stream) => {
                    let (reader, writer) = stream.into_split();
                    return Ok(Admin { reader: BufReader::new(reader), writer });
                }
                Err(e) => {
                    last = Some(e);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
        Err(format!("cannot reach the hub at {}: {}", path.display(), last.map(|e| e.to_string()).unwrap_or_default()))
    }

    async fn send(&mut self, value: &Value) -> Result<(), String> {
        let mut line = value.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.map_err(|e| e.to_string())?;
        self.writer.flush().await.map_err(|e| e.to_string())
    }

    async fn receive(&mut self) -> Result<Value, String> {
        let mut line = String::new();
        self.reader.read_line(&mut line).await.map_err(|e| e.to_string())?;
        serde_json::from_str(&line).map_err(|e| format!("bad answer from the hub: {e}"))
    }
}
