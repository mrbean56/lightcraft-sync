//! The device-local pairing credentials: `<library>/.sync/credentials.json`, mode 0600.
//!
//! Never synced and never part of the catalog: losing it unpairs the device (the hub then has to
//! pair it again). The file also records how the hub's TLS is trusted (`trust`: `pinned` or
//! `webpki`) and the WebSocket `path` when it is not `/sync`; both are optional, and a file written
//! before they existed reads as a pinned hub on `/sync`, which is what it was.

use std::io::Write;
use std::path::{Path, PathBuf};

use lightcraft_sync_client::PairedCredentials;

/// `<library>/.sync/credentials.json`.
pub fn path(library_dir: &Path) -> PathBuf {
    library_dir.join(".sync").join("credentials.json")
}

/// The credentials this library was paired with, if any.
pub fn load(library_dir: &Path) -> Result<Option<PairedCredentials>, String> {
    let path = path(library_dir);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Write the credentials, readable by this user only (0600).
pub fn save(library_dir: &Path, creds: &PairedCredentials) -> Result<(), String> {
    let path = path(library_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(creds).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    file.write_all(&json).map_err(|e| format!("{}: {e}", tmp.display()))?;
    file.sync_all().map_err(|e| format!("{}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // an existing file keeps its mode through the rename: make sure it is 0600 too
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    drop(file);
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Forget the pairing (the state and conflicts stay).
pub fn remove(library_dir: &Path) -> Result<(), String> {
    let path = path(library_dir);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}
