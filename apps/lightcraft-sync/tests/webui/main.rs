//! The admin HTTP interface end to end: first-run setup, login and its rate limit, cookies, CSRF on
//! every POST, the pages, QR/PIN pairing and the online clean-up button.

#[path = "../support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lightcraft_sync::{AdminConfig, Config, Hub};
use serde_json::Value;
use support::{csrf, request};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let path = std::env::temp_dir().join(format!("lcsync-web-{}-{}", std::process::id(), NEXT_DIR.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(password: Option<&str>, secure_cookies: bool) -> Config {
    Config {
        listen: "127.0.0.1:0".parse().expect("sync address"),
        name: "test-hub".into(),
        ttl: Duration::from_secs(30),
        admin: Some(AdminConfig {
            listen: "127.0.0.1:0".parse().expect("admin address"),
            secure_cookies,
            initial_password: password.map(str::to_string),
            ..AdminConfig::default()
        }),
        ..Config::default()
    }
}

async fn start(dir: &TempDir, password: Option<&str>, secure_cookies: bool) -> Hub {
    Hub::start(config(password, secure_cookies), dir.path()).await.expect("hub starts")
}

/// The CSRF cookie and form token a fresh login page hands out.
async fn login_form(hub: &Hub) -> (String, String) {
    let addr = hub.admin_web_addr().expect("admin UI");
    let page = request(addr, "GET", "/login", None, None).await;
    assert_eq!(page.status, 200, "login page");
    (page.cookie("lcsync_csrf").expect("a csrf cookie"), csrf(&page.body))
}

const PASSWORD: &str = "correct horse battery";

#[tokio::test]
async fn first_run_setup_token_creates_the_account_and_signs_in() {
    let dir = TempDir::new();
    let hub = start(&dir, None, false).await;
    let addr = hub.admin_web_addr().expect("admin UI");
    let token = hub.setup_token().expect("a setup token is printed on first run");

    let root = request(addr, "GET", "/", None, None).await;
    assert_eq!(root.status, 303);
    assert_eq!(root.location(), Some("/login"));

    let page = request(addr, "GET", "/setup", None, None).await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("First run"), "the setup page renders");
    let csrf_cookie = page.cookie("lcsync_csrf").expect("a csrf cookie");
    let form_token = csrf(&page.body);

    // A wrong setup token is refused and a new form is offered.
    let wrong = request(
        addr,
        "POST",
        "/setup",
        Some(&format!("lcsync_csrf={csrf_cookie}")),
        Some(&[("csrf", form_token.as_str()), ("token", "not-the-token"), ("password", PASSWORD), ("confirm", PASSWORD)]),
    )
    .await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.contains("not right"), "{}", wrong.body);
    let csrf_cookie = wrong.cookie("lcsync_csrf").expect("a fresh csrf cookie");
    let form_token = csrf(&wrong.body);

    // A short password is refused before anything is written.
    let short = request(
        addr,
        "POST",
        "/setup",
        Some(&format!("lcsync_csrf={csrf_cookie}")),
        Some(&[("csrf", form_token.as_str()), ("token", token.as_str()), ("password", "short"), ("confirm", "short")]),
    )
    .await;
    assert!(short.body.contains("at least 8"), "{}", short.body);
    let csrf_cookie = short.cookie("lcsync_csrf").expect("a fresh csrf cookie");
    let form_token = csrf(&short.body);

    // Mismatched confirmations are refused too.
    let mismatch = request(
        addr,
        "POST",
        "/setup",
        Some(&format!("lcsync_csrf={csrf_cookie}")),
        Some(&[("csrf", form_token.as_str()), ("token", token.as_str()), ("password", PASSWORD), ("confirm", "something else")]),
    )
    .await;
    assert!(mismatch.body.contains("differ"), "{}", mismatch.body);
    let csrf_cookie = mismatch.cookie("lcsync_csrf").expect("a fresh csrf cookie");
    let form_token = csrf(&mismatch.body);

    let created = request(
        addr,
        "POST",
        "/setup",
        Some(&format!("lcsync_csrf={csrf_cookie}")),
        Some(&[("csrf", form_token.as_str()), ("token", token.as_str()), ("password", PASSWORD), ("confirm", PASSWORD)]),
    )
    .await;
    assert_eq!(created.status, 303, "{}", created.body);
    assert_eq!(created.location(), Some("/"));
    let header = created.set_cookie_header("lcsync_admin").expect("a session cookie");
    assert!(header.contains("HttpOnly"), "{header}");
    assert!(header.contains("SameSite=Strict"), "{header}");
    assert!(header.contains("Path=/"), "{header}");
    assert!(!header.contains("Secure"), "plain HTTP must not set Secure, or the browser drops the cookie: {header}");
    assert!(hub.setup_token().is_none(), "the token is spent");

    let session = created.cookie("lcsync_admin").expect("session value");
    let dashboard = request(addr, "GET", "/", Some(&format!("lcsync_admin={session}")), None).await;
    assert_eq!(dashboard.status, 200);
    assert!(dashboard.body.contains("Dashboard"), "the dashboard renders");

    // The account exists now: the setup page redirects, and signing out needs the CSRF token.
    let setup = request(addr, "GET", "/setup", Some(&format!("lcsync_admin={session}")), None).await;
    assert_eq!(setup.location(), Some("/login"));
    let devices = request(addr, "GET", "/devices", Some(&format!("lcsync_admin={session}")), None).await;
    let page_token = csrf(&devices.body);
    let bogus = request(addr, "POST", "/logout", Some(&format!("lcsync_admin={session}")), Some(&[("csrf", "not-the-session-token")])).await;
    assert_eq!(bogus.status, 403, "a wrong CSRF token is refused");
    let out = request(addr, "POST", "/logout", Some(&format!("lcsync_admin={session}")), Some(&[("csrf", page_token.as_str())])).await;
    assert_eq!(out.status, 303);
    assert_eq!(out.location(), Some("/login"));
    let cleared = out.set_cookie_header("lcsync_admin").expect("the cookie is cleared");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    let after = request(addr, "GET", "/", Some(&format!("lcsync_admin={session}")), None).await;
    assert_eq!(after.location(), Some("/login"), "the old session is gone");
    hub.stop().await;
}

#[tokio::test]
async fn login_rejects_bad_credentials_and_locks_out_after_five_failures() {
    let dir = TempDir::new();
    let hub = start(&dir, Some(PASSWORD), false).await;
    let addr = hub.admin_web_addr().expect("admin UI");

    for attempt in 0..5 {
        let (cookie, token) = login_form(&hub).await;
        let response = request(
            addr,
            "POST",
            "/login",
            Some(&format!("lcsync_csrf={cookie}")),
            Some(&[("csrf", token.as_str()), ("password", "wrong password")]),
        )
        .await;
        assert_eq!(response.status, 200, "attempt {attempt}");
        assert!(response.body.contains("wrong password or authenticator code"), "attempt {attempt}");
        assert!(response.cookie("lcsync_admin").is_none());
    }
    // The sixth try is refused before the password is even checked.
    let (cookie, token) = login_form(&hub).await;
    let locked =
        request(addr, "POST", "/login", Some(&format!("lcsync_csrf={cookie}")), Some(&[("csrf", token.as_str()), ("password", PASSWORD)])).await;
    assert_eq!(locked.status, 200);
    assert!(locked.body.contains("too many attempts"), "{}", locked.body);
    assert!(locked.cookie("lcsync_admin").is_none(), "a lockout never signs anyone in");
    hub.stop().await;

    // A different hub is not affected, and the right password signs in.
    let dir = TempDir::new();
    let hub = start(&dir, Some(PASSWORD), false).await;
    let addr = hub.admin_web_addr().expect("admin UI");
    let session = support::login(&hub, PASSWORD).await;
    let dashboard = request(addr, "GET", "/", Some(&format!("lcsync_admin={session}")), None).await;
    assert_eq!(dashboard.status, 200);
    hub.stop().await;
}

#[tokio::test]
async fn secure_cookies_are_marked_secure_when_configured() {
    let dir = TempDir::new();
    let hub = start(&dir, Some(PASSWORD), true).await;
    let addr = hub.admin_web_addr().expect("admin UI");
    let (cookie, token) = login_form(&hub).await;
    let response =
        request(addr, "POST", "/login", Some(&format!("lcsync_csrf={cookie}")), Some(&[("csrf", token.as_str()), ("password", PASSWORD)])).await;
    assert_eq!(response.status, 303);
    let header = response.set_cookie_header("lcsync_admin").expect("a session cookie");
    assert!(header.contains("Secure") && header.contains("HttpOnly") && header.contains("SameSite=Strict"), "{header}");
    hub.stop().await;
}

#[tokio::test]
async fn every_post_needs_a_session_and_the_session_csrf_token() {
    let dir = TempDir::new();
    let hub = start(&dir, Some(PASSWORD), false).await;
    let addr = hub.admin_web_addr().expect("admin UI");
    let session = support::login(&hub, PASSWORD).await;
    let cookie = format!("lcsync_admin={session}");

    let anonymous = request(addr, "POST", "/devices/revoke", None, Some(&[("csrf", "x"), ("device", "d1")])).await;
    assert_eq!(anonymous.status, 303, "no session: back to the login page");
    assert_eq!(anonymous.location(), Some("/login"));

    let no_token = request(addr, "POST", "/devices/revoke", Some(&cookie), Some(&[("device", "d1")])).await;
    assert_eq!(no_token.status, 403);
    let wrong_token = request(addr, "POST", "/devices/revoke", Some(&cookie), Some(&[("csrf", "not-it"), ("device", "d1")])).await;
    assert_eq!(wrong_token.status, 403);

    // The right token runs the action (an unknown device is reported on the page).
    let devices = request(addr, "GET", "/devices", Some(&cookie), None).await;
    let token = csrf(&devices.body);
    let revoke = request(addr, "POST", "/devices/revoke", Some(&cookie), Some(&[("csrf", token.as_str()), ("device", "d-unknown")])).await;
    assert_eq!(revoke.status, 200);
    assert!(revoke.body.contains("unknown device"), "{}", revoke.body);
    hub.stop().await;
}

#[tokio::test]
async fn pages_pairing_pin_and_clean_up_work_behind_a_session() {
    lightcraft_sync::init_logging();
    let dir = TempDir::new();
    let hub = start(&dir, Some(PASSWORD), false).await;
    let addr = hub.admin_web_addr().expect("admin UI");
    let session = support::login(&hub, PASSWORD).await;
    let cookie = format!("lcsync_admin={session}");

    for path in ["/devices", "/lease", "/storage", "/logs", "/settings", "/account", "/pairing"] {
        let page = request(addr, "GET", path, Some(&cookie), None).await;
        assert_eq!(page.status, 200, "{path}");
        assert!(page.body.contains("<h1>"), "{path} renders the layout");
    }
    let devices = request(addr, "GET", "/devices", Some(&cookie), None).await;
    assert!(devices.body.contains("No devices are paired yet"), "{}", devices.body);
    let settings = request(addr, "GET", "/settings", Some(&cookie), None).await;
    assert!(settings.body.contains("Admin listener") && settings.body.contains("Data directory"));
    let logs = request(addr, "GET", "/logs", Some(&cookie), None).await;
    assert!(logs.body.contains("admin web UI listening"), "the hub's own log lines are shown: {}", logs.body);

    // A QR code for the pairing URI the apps accept.
    let pairing = request(addr, "GET", "/pairing", Some(&cookie), None).await;
    let token = csrf(&pairing.body);
    let created = request(addr, "POST", "/pairing/qr", Some(&cookie), Some(&[("csrf", token.as_str()), ("host", "hub.example.com")])).await;
    assert_eq!(created.status, 303);
    let shown = request(addr, "GET", "/pairing", Some(&cookie), None).await;
    assert!(shown.body.contains("lcsync://hub.example.com:"), "{}", shown.body);
    assert!(shown.body.contains(&format!("fp={}", hub.fingerprint())), "the QR carries the pinned certificate");
    assert!(shown.body.contains("<svg"), "the QR renders inline");

    // A PIN pairing is started and polled as JSON.
    let token = csrf(&shown.body);
    let started = request(addr, "POST", "/pairing/pin", Some(&cookie), Some(&[("csrf", token.as_str())])).await;
    assert_eq!(started.status, 303);
    let status = request(addr, "GET", "/pairing/pin/status", Some(&cookie), None).await;
    assert_eq!(status.status, 200);
    let value: Value = serde_json::from_str(&status.body).expect("status JSON");
    assert_eq!(value["active"], Value::Bool(true), "{value}");
    let pin = value["pin"].as_str().expect("a pin");
    assert_eq!(pin.len(), 6);
    assert!(pin.bytes().all(|b| b.is_ascii_digit()));

    // The clean-up button runs against an empty store and reports nothing to remove.
    let storage = request(addr, "GET", "/storage", Some(&cookie), None).await;
    let token = csrf(&storage.body);
    let cleaned = request(addr, "POST", "/storage/gc", Some(&cookie), Some(&[("csrf", token.as_str())])).await;
    assert_eq!(cleaned.status, 200);
    assert!(cleaned.body.contains("Removed 0 unreferenced file(s)"), "{}", cleaned.body);

    // No lease: releasing it says so rather than failing.
    let token = csrf(&cleaned.body);
    let released = request(addr, "POST", "/lease/release", Some(&cookie), Some(&[("csrf", token.as_str())])).await;
    assert!(released.body.contains("no device holds the lease"), "{}", released.body);

    // Two-factor enrollment shows a scannable secret; a malformed code is refused.
    let account = request(addr, "GET", "/account", Some(&cookie), None).await;
    let token = csrf(&account.body);
    let enroll = request(addr, "POST", "/account/totp/enroll", Some(&cookie), Some(&[("csrf", token.as_str())])).await;
    assert!(enroll.body.contains("Secret:") && enroll.body.contains("<svg"), "{}", enroll.body);
    let token = csrf(&enroll.body);
    let bad = request(addr, "POST", "/account/totp/enable", Some(&cookie), Some(&[("csrf", token.as_str()), ("code", "12345")])).await;
    assert!(bad.body.contains("not right"), "{}", bad.body);
    hub.stop().await;
}

#[tokio::test]
async fn the_ui_is_closed_without_a_session() {
    let dir = TempDir::new();
    let hub = start(&dir, Some(PASSWORD), false).await;
    let addr = hub.admin_web_addr().expect("admin UI");
    for path in ["/", "/devices", "/pairing", "/lease", "/storage", "/logs", "/settings", "/account"] {
        let page = request(addr, "GET", path, None, None).await;
        assert_eq!(page.status, 303, "{path}");
        assert_eq!(page.location(), Some("/login"), "{path}");
    }
    let status = request(addr, "GET", "/pairing/pin/status", None, None).await;
    assert_eq!(status.status, 401);
    hub.stop().await;
}
