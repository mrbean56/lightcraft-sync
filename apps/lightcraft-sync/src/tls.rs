//! The hub's self-signed TLS identity: generated on first start, persisted, pinned by fingerprint.

use std::fs;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

pub const CERT_FILE: &str = "hub-cert.pem";
pub const KEY_FILE: &str = "hub-key.pem";
/// Certificate name the client hands to rustls; the fingerprint is what actually authenticates.
pub const SERVER_NAME: &str = "lightcraft-sync";

pub struct Identity {
    pub cert_pem: String,
    pub key_pem: String,
    /// SHA-256 of the certificate DER, the bytes the TLS pin and the pairing MACs use.
    pub fingerprint_raw: [u8; 32],
    /// [`Identity::fingerprint_raw`] as lowercase hex (QR payload and display).
    pub fingerprint: String,
}

pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn ensure_identity(dir: &Path) -> io::Result<Identity> {
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    let (cert_pem, key_pem) = if cert_path.is_file() && key_path.is_file() {
        (fs::read_to_string(&cert_path)?, fs::read_to_string(&key_path)?)
    } else {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec![SERVER_NAME.to_string(), "localhost".to_string()]).map_err(io::Error::other)?;
        let cert_pem = cert.pem();
        let key_pem = signing_key.serialize_pem();
        write_private(&cert_path, &cert_pem)?;
        write_private(&key_path, &key_pem)?;
        (cert_pem, key_pem)
    };
    let der = first_certificate(&cert_pem)?;
    let fingerprint_raw: [u8; 32] = Sha256::digest(&der).into();
    let fingerprint = fingerprint_raw.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Identity { cert_pem, key_pem, fingerprint_raw, fingerprint })
}

pub fn server_config(identity: &Identity) -> io::Result<Arc<ServerConfig>> {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut identity.cert_pem.as_bytes()).collect::<Result<_, _>>()?;
    if certs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "hub certificate file holds no certificate"));
    }
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut identity.key_pem.as_bytes())?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "hub key file holds no private key"))?;
    let config = ServerConfig::builder().with_no_client_auth().with_single_cert(certs, key).map_err(io::Error::other)?;
    Ok(Arc::new(config))
}

fn first_certificate(pem: &str) -> io::Result<Vec<u8>> {
    let der = rustls_pemfile::certs(&mut pem.as_bytes()).next().transpose()?;
    der.map(|d| d.as_ref().to_vec()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "hub certificate file holds no certificate"))
}

fn write_private(path: &Path, contents: &str) -> io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()
}
