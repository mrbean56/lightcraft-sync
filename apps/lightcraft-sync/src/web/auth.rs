//! The single administrator account: argon2id password, optional RFC 6238 TOTP, in-memory
//! sessions, login rate limiting and the CSRF token set.
//!
//! Only the password hash and the TOTP secret are written (`admin.json`, 0600 in the data
//! directory); sessions and the pending-setup token live in memory, so a hub restart signs every
//! browser out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha1::Sha1;

pub(crate) const ACCOUNT_FILE: &str = "admin.json";
/// Shortest password accepted, in characters. Long enough to matter, short enough to type once.
pub(crate) const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 1024;
/// TOTP period and digit count, the authenticator-app defaults (SHA-1, 30 s, 6 digits).
pub(crate) const TOTP_PERIOD: u64 = 30;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Account {
    pub username: String,
    pub password_hash: String,
    /// Base32 (RFC 4648) TOTP secret; `None` while two-factor authentication is off.
    #[serde(default)]
    pub totp_secret: Option<String>,
    #[serde(default)]
    pub updated: u64,
}

impl Account {
    pub(crate) fn totp_enabled(&self) -> bool {
        self.totp_secret.as_deref().is_some_and(|s| !s.is_empty())
    }
}

pub(crate) fn load(dir: &Path) -> Option<Account> {
    let path = dir.join(ACCOUNT_FILE);
    let bytes = std::fs::read(&path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(account) => Some(account),
        Err(e) => {
            log::error!("{}: {e}", path.display());
            None
        }
    }
}

pub(crate) fn save(dir: &Path, account: &Account) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(account).map_err(std::io::Error::other)?;
    crate::storage::write_atomic(dir, ACCOUNT_FILE, &bytes)
}

pub(crate) fn valid_password(password: &str) -> Result<(), &'static str> {
    if password.chars().count() < MIN_PASSWORD {
        return Err("use at least 8 characters");
    }
    if password.len() > MAX_PASSWORD {
        return Err("that password is too long");
    }
    Ok(())
}

pub(crate) fn hash_password(password: &str) -> Result<String, String> {
    let salt = crate::pairing::random_bytes(16).map_err(|e| e.to_string())?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| e.to_string())?;
    Argon2::default().hash_password(password.as_bytes(), &salt).map(|hash| hash.to_string()).map_err(|e| e.to_string())
}

/// Constant-time enough: `verify_password` compares the derived key in constant time.
pub(crate) fn verify_password(account: &Account, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(&account.password_hash) else {
        log::error!("the stored administrator password hash cannot be parsed");
        return false;
    };
    Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok()
}

/// A fresh 160-bit TOTP secret, base32 as authenticator apps expect it.
pub(crate) fn totp_secret() -> Result<String, String> {
    Ok(base32_encode(&crate::pairing::random_bytes(20).map_err(|e| e.to_string())?))
}

/// `otpauth://` URI for the enrollment QR code.
pub(crate) fn totp_uri(account: &str, secret_b32: &str) -> String {
    format!("otpauth://totp/LightCraft%20Sync:{account}?secret={secret_b32}&issuer=LightCraft%20Sync&algorithm=SHA1&digits=6&period={TOTP_PERIOD}")
}

pub(crate) fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hotp(key: &[u8], counter: u64) -> Option<u32> {
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(key).ok()?;
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest.last()? & 0x0f);
    let bytes = digest.get(offset..offset + 4)?;
    let value = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & 0x7fff_ffff;
    Some(value % 1_000_000)
}

/// The current 6-digit code for a base32 secret, at `now_secs` (Unix seconds).
#[cfg(test)]
pub(crate) fn totp_code(secret_b32: &str, now_secs: u64) -> Option<String> {
    let key = base32_decode(secret_b32)?;
    hotp(&key, now_secs / TOTP_PERIOD).map(|code| format!("{code:06}"))
}

/// Accept the current step and its two neighbours (clock skew, a code typed at the boundary).
pub(crate) fn totp_verify(secret_b32: &str, code: &str, now_secs: u64) -> bool {
    let code = code.trim().replace(' ', "");
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(key) = base32_decode(secret_b32) else { return false };
    let step = now_secs / TOTP_PERIOD;
    [step.saturating_sub(1), step, step + 1].into_iter().any(|step| hotp(&key, step).is_some_and(|want| format!("{want:06}") == code))
}

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub(crate) fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let (mut buffer, mut bits) = (0u64, 0u32);
    for &byte in bytes {
        buffer = (buffer << 8) | u64::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((buffer >> bits) & 0x1f) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize]));
    }
    out
}

pub(crate) fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let (mut buffer, mut bits) = (0u64, 0u32);
    for byte in text.trim().bytes().map(|b| b.to_ascii_uppercase()).filter(|b| *b != b'=' && !b.is_ascii_whitespace()) {
        let value = u64::from(ALPHABET.iter().position(|a| *a == byte)? as u8);
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    // A well-formed base32 string never leaves 5 or more bits over: those would be a character
    // that encodes fewer than 8 new bits, which is how a truncated shortcut shows up.
    if bits >= 5 { None } else { Some(out) }
}

// ---- sessions --------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct Session {
    pub csrf: String,
    pub expires: Instant,
}

pub(crate) struct Sessions {
    map: HashMap<String, Session>,
    ttl: Duration,
}

impl Sessions {
    pub(crate) fn new(ttl: Duration) -> Sessions {
        Sessions { map: HashMap::new(), ttl }
    }

    /// A new session, returned as the token that names it. Rotating on every login also rotates
    /// its CSRF token, so a page rendered before the login cannot post into the new session.
    pub(crate) fn create(&mut self, now: Instant) -> Result<String, String> {
        let token = random_token()?;
        let csrf = random_token()?;
        self.map.insert(token.clone(), Session { csrf, expires: now + self.ttl });
        Ok(token)
    }

    pub(crate) fn get(&mut self, token: &str, now: Instant) -> Option<Session> {
        self.prune(now);
        self.map.get(token).cloned()
    }

    pub(crate) fn remove(&mut self, token: &str) {
        self.map.remove(token);
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
    }

    fn prune(&mut self, now: Instant) {
        self.map.retain(|_, session| session.expires > now);
        // A browser that never comes back must not accumulate sessions for ever.
        if self.map.len() > 256 {
            let mut by_expiry: Vec<(String, Instant)> = self.map.iter().map(|(token, s)| (token.clone(), s.expires)).collect();
            by_expiry.sort_by_key(|(_, expires)| *expires);
            let drop_count = by_expiry.len() - 256;
            for (token, _) in by_expiry.into_iter().take(drop_count) {
                self.map.remove(&token);
            }
        }
    }
}

pub(crate) fn random_token() -> Result<String, String> {
    use base64::Engine;
    let bytes = crate::pairing::random_bytes(32).map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

// ---- CSRF tokens for the two unauthenticated forms -------------------------------------------

/// Login and first-run setup have no session yet, so their form gets a short-lived token that the
/// server remembers; a cross-site page cannot read it and so cannot post the form.
pub(crate) struct Csrf {
    tokens: HashMap<String, Instant>,
}

impl Csrf {
    pub(crate) fn new() -> Csrf {
        Csrf { tokens: HashMap::new() }
    }

    fn prune(&mut self, now: Instant) {
        self.tokens.retain(|_, expires| *expires > now);
        if self.tokens.len() > 512 {
            let mut by_expiry: Vec<(String, Instant)> = self.tokens.iter().map(|(token, at)| (token.clone(), *at)).collect();
            by_expiry.sort_by_key(|(_, at)| *at);
            let drop_count = by_expiry.len() - 512;
            for (token, _) in by_expiry.into_iter().take(drop_count) {
                self.tokens.remove(&token);
            }
        }
    }

    pub(crate) fn issue(&mut self, now: Instant, ttl: Duration) -> Result<String, String> {
        self.prune(now);
        let token = random_token()?;
        self.tokens.insert(token.clone(), now + ttl);
        Ok(token)
    }

    pub(crate) fn spend(&mut self, token: &str, now: Instant) -> bool {
        self.prune(now);
        self.tokens.remove(token).is_some_and(|expires| expires > now)
    }
}

// ---- login rate limiting ---------------------------------------------------------------------

struct Window {
    count: u32,
    since: Instant,
    blocked_until: Option<Instant>,
}

impl Window {
    fn new(now: Instant) -> Window {
        Window { count: 0, since: now, blocked_until: None }
    }

    /// Expire the block, then the counting window; true while this window refuses an attempt.
    fn blocked(&mut self, now: Instant, span: Duration, max: u32) -> bool {
        if let Some(until) = self.blocked_until {
            if now < until {
                return true;
            }
            // The lockout is spent: its failures go with it, so the next attempt gets a fair try.
            self.blocked_until = None;
            self.count = 0;
            self.since = now;
        }
        if now.saturating_duration_since(self.since) >= span {
            self.count = 0;
            self.since = now;
        }
        self.count >= max
    }

    fn fail(&mut self, now: Instant, span: Duration, max: u32, lockout: Duration) {
        if self.blocked(now, span, max) {
            return;
        }
        self.count += 1;
        if self.count >= max {
            self.blocked_until = Some(now + lockout);
        }
    }
}

/// Fixed-window failure counting per client address plus one global budget, so a single source
/// cannot hammer the password and a botnet cannot either. Only a successful login clears it.
pub(crate) struct LoginLimiter {
    per_ip: HashMap<IpAddr, Window>,
    global: Window,
    max_per_ip: u32,
    max_global: u32,
    span: Duration,
    lockout: Duration,
}

impl LoginLimiter {
    pub(crate) fn new(max_per_ip: u32, max_global: u32, span: Duration, lockout: Duration) -> LoginLimiter {
        LoginLimiter { per_ip: HashMap::new(), global: Window::new(Instant::now()), max_per_ip, max_global, span, lockout }
    }

    pub(crate) fn blocked(&mut self, now: Instant, ip: IpAddr) -> bool {
        let global = self.global.blocked(now, self.span, self.max_global);
        let per_ip = self.per_ip.get_mut(&ip).is_some_and(|window| window.blocked(now, self.span, self.max_per_ip));
        global || per_ip
    }

    pub(crate) fn failure(&mut self, now: Instant, ip: IpAddr) {
        self.global.fail(now, self.span, self.max_global, self.lockout);
        self.per_ip.entry(ip).or_insert_with(|| Window::new(now)).fail(now, self.span, self.max_per_ip, self.lockout);
        if self.per_ip.len() > 1024 {
            self.per_ip.retain(|_, window| window.blocked_until.is_some_and(|until| until > now));
        }
    }

    pub(crate) fn success(&mut self, ip: IpAddr) {
        self.per_ip.remove(&ip);
        // One success does not hand an attacker a clean global budget: half the failures stay.
        self.global.count /= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_round_trips_and_matches_rfc4648() {
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32_decode("MZXW6YTBOI").as_deref(), Some(&b"foobar"[..]));
        assert_eq!(base32_decode("mzxw6ytboi=====").as_deref(), Some(&b"foobar"[..]));
        for len in 1..40usize {
            let bytes: Vec<u8> = (0..len).map(|n| (n * 37 % 256) as u8).collect();
            assert_eq!(base32_decode(&base32_encode(&bytes)).as_deref(), Some(&bytes[..]), "length {len}");
        }
        assert!(base32_decode("MZXW6YTB!").is_none());
    }

    /// The RFC 6238 appendix B secret, at the RFC's step times, truncated to 6 digits.
    #[test]
    fn totp_matches_rfc6238_vectors() {
        let secret = base32_encode(b"12345678901234567890");
        for (time, want) in [(59u64, "287082"), (1111111109, "081804"), (1111111111, "050471"), (1234567890, "005924"), (2000000000, "279037")] {
            assert_eq!(totp_code(&secret, time).as_deref(), Some(want), "at {time}");
            assert!(totp_verify(&secret, want, time), "verify at {time}");
        }
        assert!(!totp_verify(&secret, "000000", 59));
        assert!(!totp_verify(&secret, "28708", 59), "five digits are refused");
        assert!(!totp_verify(&secret, "abcdef", 59));
    }

    #[test]
    fn password_hash_verifies_and_rejects() {
        let hash = hash_password("correct horse battery").expect("hash");
        assert!(hash.starts_with("$argon2id$"), "{hash}");
        let account = Account { username: "admin".into(), password_hash: hash, totp_secret: None, updated: 0 };
        assert!(verify_password(&account, "correct horse battery"));
        assert!(!verify_password(&account, "correct horse batteru"));
        assert!(valid_password("12345678").is_ok());
        assert!(valid_password("1234567").is_err());
        assert!(valid_password(&"x".repeat(MAX_PASSWORD + 1)).is_err());
    }

    #[test]
    fn sessions_expire_and_are_removed_on_logout() {
        let now = Instant::now();
        let mut sessions = Sessions::new(Duration::from_secs(60));
        let token = sessions.create(now).expect("session");
        let csrf = sessions.get(&token, now).map(|s| s.csrf.clone()).expect("the session exists");
        assert!(!csrf.is_empty());
        assert!(sessions.get(&token, now + Duration::from_secs(61)).is_none());
        let other = sessions.create(now).expect("session");
        sessions.remove(&other);
        assert!(sessions.get(&other, now).is_none());
    }

    #[test]
    fn a_csrf_token_can_be_spent_only_once() {
        let now = Instant::now();
        let mut csrf = Csrf::new();
        let token = csrf.issue(now, Duration::from_secs(600)).expect("csrf");
        assert!(!csrf.spend("not-issued", now));
        assert!(csrf.spend(&token, now));
        assert!(!csrf.spend(&token, now), "a replayed form token is refused");
    }

    #[test]
    fn the_login_limiter_blocks_after_repeated_failures_and_recovers() {
        let now = Instant::now();
        let ip: IpAddr = "203.0.113.9".parse().expect("ip");
        let mut limiter = LoginLimiter::new(3, 100, Duration::from_secs(60), Duration::from_secs(30));
        assert!(!limiter.blocked(now, ip));
        for _ in 0..3 {
            limiter.failure(now, ip);
        }
        assert!(limiter.blocked(now, ip));
        assert!(limiter.blocked(now + Duration::from_secs(29), ip));
        assert!(!limiter.blocked(now + Duration::from_secs(31), ip), "the lockout ends");
        limiter.success(ip);
        assert!(!limiter.blocked(now + Duration::from_secs(31), ip));
        // the global budget applies to other addresses too
        let other: IpAddr = "203.0.113.10".parse().expect("ip");
        for _ in 0..100 {
            limiter.failure(now, other);
        }
        assert!(limiter.blocked(now, "203.0.113.11".parse().expect("ip")));
    }
}
