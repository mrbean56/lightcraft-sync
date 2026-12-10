//! Pairing secrets and SPAKE2 (symmetric, identity [`PAIR_IDENTITY`]) for the 6-digit PIN path.

use std::io;

use lightcraft_sync_proto::PAIR_IDENTITY;
use spake2::{Ed25519Group, Identity, Password, Spake2};

pub type SpakeState = Spake2<Ed25519Group>;

pub fn random_bytes(len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).map_err(|e| io::Error::other(format!("no randomness: {e}")))?;
    Ok(buf)
}

/// One-time QR token: 128 random bits, URL-safe base64 without padding.
pub fn token() -> io::Result<String> {
    use base64::Engine;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes(16)?))
}

/// 6-digit PIN, leading zeros kept.
pub fn pin() -> io::Result<String> {
    let bytes = random_bytes(4)?;
    let n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
    Ok(format!("{n:06}"))
}

pub fn device_id() -> io::Result<String> {
    let bytes = random_bytes(8)?;
    Ok(format!("d{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

pub fn secret() -> io::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    key.copy_from_slice(&random_bytes(32)?);
    Ok(key)
}

pub fn spake_start(pin: &str) -> (SpakeState, Vec<u8>) {
    Spake2::<Ed25519Group>::start_symmetric(&Password::new(pin.as_bytes()), &Identity::new(PAIR_IDENTITY.as_bytes()))
}

pub fn spake_finish(state: SpakeState, peer_message: &[u8]) -> Option<Vec<u8>> {
    state.finish(peer_message).ok()
}

/// Compare to a MAC without leaking where it differs.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
