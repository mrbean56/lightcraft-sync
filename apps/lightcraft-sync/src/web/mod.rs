//! The hub's HTTP admin interface: a separate listener (loopback by default) with a small
//! server-rendered UI for the dashboard, pairing, devices, lease, storage, logs and settings.
//!
//! Authentication is one administrator account (`admin.json`, argon2id) with in-memory sessions in
//! `HttpOnly` / `SameSite=Strict` cookies, a CSRF token on every POST, an optional TOTP second
//! factor and a per-address login rate limit. First run either takes `LCS_ADMIN_PASSWORD` (through
//! [`AdminConfig::initial_password`]) or prints a one-time setup token in the hub log.
//!
//! The UI writes nothing itself: device rename/revoke, lease release and pairing all go through the
//! same [`HubState`] methods the admin unix socket uses, so a revoke cuts the device off at the
//! protocol level exactly as `lightcraft-sync revoke` does.

mod auth;
mod html;

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Form, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::files;
use crate::hub::{HubState, PinOutcome, lock};

/// Admin listener configuration. `Config::default()` uses an ephemeral loopback port so several
/// hubs (tests, a library) can run at once; the `lightcraft-sync serve` command binds
/// `127.0.0.1:7990` unless told otherwise.
#[derive(Clone, Debug)]
pub struct AdminConfig {
    /// Where the UI listens. Set `off` on the command line to disable it.
    pub listen: SocketAddr,
    /// Add `Secure` to the cookies: required when the UI is reached through a TLS proxy or tunnel,
    /// wrong when it is opened at `http://127.0.0.1:7990` (the browser would stop sending them).
    pub secure_cookies: bool,
    pub session_ttl: Duration,
    /// A clean-up keeps blobs written less than this ago: an upload can be complete on disk a
    /// moment before its path reaches the index, and that file must never be collected.
    pub gc_grace: Duration,
    /// First-run password (from `LCS_ADMIN_PASSWORD`); used only when no account exists yet.
    pub initial_password: Option<String>,
}

impl Default for AdminConfig {
    fn default() -> AdminConfig {
        AdminConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 7990)),
            secure_cookies: false,
            session_ttl: Duration::from_secs(12 * 60 * 60),
            gc_grace: Duration::from_secs(600),
            initial_password: None,
        }
    }
}

const SESSION_COOKIE: &str = "lcsync_admin";
const CSRF_COOKIE: &str = "lcsync_csrf";
/// How long an unauthenticated login/setup form stays postable.
const CSRF_TTL: Duration = Duration::from_secs(600);
/// Login: five failures per address in five minutes locks it for a minute; thirty anywhere lock
/// every address for a minute (one admin, so a global budget is the right second gate).
const LOGIN_WINDOW: Duration = Duration::from_secs(300);
const LOGIN_LOCKOUT: Duration = Duration::from_secs(60);

type Shared = Arc<WebState>;

struct Pin {
    pin: String,
    expires_ms: u64,
    attempts: u64,
    /// `(success, message)` once the exchange resolved, timed out or was replaced.
    outcome: Option<(bool, String)>,
}

struct LastQr {
    url: String,
    expires_ms: u64,
}

pub(crate) struct WebState {
    pub(crate) hub: Arc<Mutex<HubState>>,
    dir: PathBuf,
    account: Mutex<Option<auth::Account>>,
    /// `Some` while first-run setup is still possible; printed once in the log.
    setup_token: Mutex<Option<String>>,
    sessions: Mutex<auth::Sessions>,
    limiter: Mutex<auth::LoginLimiter>,
    csrf: Mutex<auth::Csrf>,
    totp_pending: Mutex<Option<String>>,
    pin: Mutex<Option<Pin>>,
    last_qr: Mutex<Option<LastQr>>,
    usage: Mutex<Option<(Instant, (u64, u64))>>,
    gc_running: AtomicBool,
    secure_cookies: bool,
    session_ttl: Duration,
    gc_grace: Duration,
}

impl WebState {
    fn status(&self) -> Value {
        lock(&self.hub).admin_simple(&json!({ "cmd": "status" }))
    }

    fn admin(&self, request: Value) -> Value {
        lock(&self.hub).admin_simple(&request)
    }

    fn settings(&self) -> Value {
        lock(&self.hub).admin_settings()
    }

    fn account(&self) -> Option<auth::Account> {
        guard(&self.account).clone()
    }

    pub(crate) fn setup_token(&self) -> Option<String> {
        guard(&self.setup_token).clone()
    }
    fn update_account(&self, change: impl FnOnce(&mut auth::Account)) -> Result<(), String> {
        let mut slot = guard(&self.account);
        let Some(account) = slot.as_mut() else { return Err("no administrator account".into()) };
        change(account);
        account.updated = auth::unix_secs();
        auth::save(&self.dir, account).map_err(|e| format!("cannot save the account: {e}"))
    }

    fn cookie(&self, headers: &HeaderMap, name: &str) -> Option<String> {
        for value in headers.get_all(header::COOKIE) {
            let Ok(text) = value.to_str() else { continue };
            for pair in text.split(';') {
                let pair = pair.trim();
                if let Some((key, value)) = pair.split_once('=')
                    && key.trim() == name
                {
                    return Some(value.trim().to_string());
                }
            }
        }
        None
    }

    fn session(&self, headers: &HeaderMap) -> Option<auth::Session> {
        let token = self.cookie(headers, SESSION_COOKIE)?;
        guard(&self.sessions).get(&token, Instant::now())
    }

    fn session_token(&self, headers: &HeaderMap) -> Option<String> {
        self.cookie(headers, SESSION_COOKIE)
    }

    fn set_cookie(&self, name: &str, value: &str, max_age: u64) -> String {
        let mut cookie = format!("{name}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}");
        if self.secure_cookies {
            cookie.push_str("; Secure");
        }
        cookie
    }

    fn clear_cookie(&self, name: &str) -> String {
        self.set_cookie(name, "", 0)
    }

    /// A short-lived token for the login/setup form, remembered server-side.
    fn issue_csrf(&self) -> Result<String, String> {
        guard(&self.csrf).issue(Instant::now(), CSRF_TTL)
    }

    /// Validate the double-submitted token: the cookie it came with must be one we issued, and the
    /// form must repeat it. Spending it makes every form single-use.
    fn anon_csrf_ok(&self, headers: &HeaderMap, form_token: &str) -> bool {
        let Some(cookie) = self.cookie(headers, CSRF_COOKIE) else { return false };
        if !crate::pairing::ct_eq(cookie.as_bytes(), form_token.as_bytes()) {
            return false;
        }
        guard(&self.csrf).spend(&cookie, Instant::now())
    }

    async fn usage(&self) -> (u64, u64) {
        if let Some((at, value)) = *guard(&self.usage)
            && at.elapsed() < Duration::from_secs(30)
        {
            return value;
        }
        let dir = self.dir.clone();
        let value = tokio::task::spawn_blocking(move || files::usage(&dir)).await.unwrap_or((0, 0));
        *guard(&self.usage) = Some((Instant::now(), value));
        value
    }

    fn pin_json(&self) -> Value {
        let now = now_ms();
        let pin = guard(&self.pin);
        let Some(pin) = pin.as_ref() else {
            return json!({ "active": false, "pin": null, "until": "", "attempts": 0, "outcome": null, "ok": false });
        };
        let active = pin.outcome.is_none() && pin.expires_ms > now;
        json!({
            "active": active,
            "pin": if active { json!(pin.pin) } else { Value::Null },
            "until": html::until(now, pin.expires_ms),
            "attempts": if active { pin.attempts } else { 0 },
            "outcome": pin.outcome.as_ref().map(|(_, text)| text.clone()),
            "ok": pin.outcome.as_ref().is_some_and(|(ok, _)| *ok),
        })
    }
}

/// Start the admin server: bind, load (or create) the account, then serve until the hub shuts down.
/// Returns the shared state (so the hub can expose the pending setup token) and the bound address.
pub(crate) async fn start(
    hub: Arc<Mutex<HubState>>,
    dir: &Path,
    cfg: &AdminConfig,
    shutdown: tokio::sync::broadcast::Receiver<()>,
) -> io::Result<(Arc<WebState>, SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
    let addr = listener.local_addr()?;

    let account = match auth::load(dir) {
        Some(account) => Some(account),
        None => first_run_account(dir, cfg.initial_password.as_deref()),
    };
    let setup_token = if account.is_none() { auth::random_token().ok() } else { None };
    if let Some(token) = setup_token.as_deref() {
        log::warn!("no administrator account yet: open http://{addr}/setup and enter setup token {token}");
    }

    let state = Arc::new(WebState {
        hub,
        dir: dir.to_path_buf(),
        account: Mutex::new(account),
        setup_token: Mutex::new(setup_token),
        sessions: Mutex::new(auth::Sessions::new(cfg.session_ttl)),
        limiter: Mutex::new(auth::LoginLimiter::new(5, 30, LOGIN_WINDOW, LOGIN_LOCKOUT)),
        csrf: Mutex::new(auth::Csrf::new()),
        totp_pending: Mutex::new(None),
        pin: Mutex::new(None),
        last_qr: Mutex::new(None),
        usage: Mutex::new(None),
        gc_running: AtomicBool::new(false),
        secure_cookies: cfg.secure_cookies,
        session_ttl: cfg.session_ttl,
        gc_grace: cfg.gc_grace,
    });
    log::info!("admin web UI listening on http://{addr}/");

    let app = router(Arc::clone(&state));
    let mut shutdown = shutdown;
    let task = tokio::spawn(async move {
        let serving = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>());
        tokio::select! {
            _ = shutdown.recv() => {}
            result = serving => {
                if let Err(e) = result {
                    log::error!("admin web server stopped: {e}");
                }
            }
        }
    });
    Ok((state, addr, task))
}

/// Create the account from `LCS_ADMIN_PASSWORD` when there is none; a too-short or unhashable
/// password falls back to the printed setup token instead of locking the administrator out.
fn first_run_account(dir: &Path, password: Option<&str>) -> Option<auth::Account> {
    let password = password.filter(|p| !p.is_empty())?;
    if auth::valid_password(password).is_err() {
        log::warn!("LCS_ADMIN_PASSWORD was ignored: it is shorter than {} characters", auth::MIN_PASSWORD);
        return None;
    }
    let hash = match auth::hash_password(password) {
        Ok(hash) => hash,
        Err(e) => {
            log::error!("cannot hash LCS_ADMIN_PASSWORD: {e}");
            return None;
        }
    };
    let account = auth::Account { username: "admin".into(), password_hash: hash, totp_secret: None, updated: auth::unix_secs() };
    match auth::save(dir, &account) {
        Ok(()) => {
            log::info!("administrator account created from LCS_ADMIN_PASSWORD");
            Some(account)
        }
        Err(e) => {
            log::error!("cannot save {}: {e}", dir.join(auth::ACCOUNT_FILE).display());
            None
        }
    }
}

fn router(state: Shared) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/login", get(login_page).post(login_submit))
        .route("/setup", get(setup_page).post(setup_submit))
        .route("/logout", post(logout))
        .route("/pairing", get(pairing_page))
        .route("/pairing/qr", post(pairing_qr))
        .route("/pairing/pin", post(pairing_pin))
        .route("/pairing/pin/status", get(pairing_pin_status))
        .route("/devices", get(devices_page))
        .route("/devices/rename", post(devices_rename))
        .route("/devices/revoke", post(devices_revoke))
        .route("/lease", get(lease_page))
        .route("/lease/release", post(lease_release))
        .route("/storage", get(storage_page))
        .route("/storage/gc", post(storage_gc))
        .route("/logs", get(logs_page))
        .route("/settings", get(settings_page))
        .route("/account", get(account_page))
        .route("/account/password", post(account_password))
        .route("/account/totp/enroll", post(account_totp_enroll))
        .route("/account/totp/enable", post(account_totp_enable))
        .route("/account/totp/disable", post(account_totp_disable))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state)
}

// ---- forms -----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct SetupForm {
    #[serde(default)]
    token: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct CsrfForm {
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct PairHostForm {
    #[serde(default)]
    host: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct RenameForm {
    #[serde(default)]
    device: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct DeviceForm {
    #[serde(default)]
    device: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct PasswordForm {
    #[serde(default)]
    current: String,
    #[serde(default)]
    new: String,
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct CodeForm {
    #[serde(default)]
    code: String,
    #[serde(default)]
    csrf: String,
}

#[derive(Deserialize)]
struct DisableTotpForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    csrf: String,
}

// ---- responses -------------------------------------------------------------------------------

fn text_response(status: StatusCode, content_type: &str, body: String, cookies: Vec<String>, location: Option<&str>) -> Response {
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff"));
    headers.insert(HeaderName::from_static("x-frame-options"), HeaderValue::from_static("DENY"));
    headers.insert(HeaderName::from_static("referrer-policy"), HeaderValue::from_static("no-referrer"));
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    if let Some(location) = location
        && let Ok(value) = HeaderValue::from_str(location)
    {
        headers.insert(header::LOCATION, value);
    }
    for cookie in cookies {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            headers.append(header::SET_COOKIE, value);
        }
    }
    response
}

fn html_response(body: String, cookies: Vec<String>) -> Response {
    text_response(StatusCode::OK, "text/html; charset=utf-8", body, cookies, None)
}

fn redirect(location: &str) -> Response {
    text_response(StatusCode::SEE_OTHER, "text/plain; charset=utf-8", String::new(), Vec::new(), Some(location))
}

fn redirect_with_cookie(location: &str, cookie: String) -> Response {
    text_response(StatusCode::SEE_OTHER, "text/plain; charset=utf-8", String::new(), vec![cookie], Some(location))
}

fn json_response(value: &Value) -> Response {
    text_response(StatusCode::OK, "application/json; charset=utf-8", value.to_string(), Vec::new(), None)
}

fn refused(status: StatusCode) -> Response {
    text_response(status, "text/plain; charset=utf-8", format!("{status}: request refused\n"), Vec::new(), None)
}

// ---- access helpers --------------------------------------------------------------------------

fn require(app: &WebState, headers: &HeaderMap) -> Option<auth::Session> {
    app.session(headers)
}

fn csrf_ok(session: &auth::Session, form: &str) -> bool {
    crate::pairing::ct_eq(session.csrf.as_bytes(), form.as_bytes())
}

/// Every POST is same-origin: a browser that sends `Origin` must name our own host. The CSRF token
/// is the primary gate; this refuses the cross-site form that somehow copied the layout.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|value| value.to_str().ok()) else { return true };
    let Some(host) = headers.get(header::HOST).and_then(|value| value.to_str().ok()) else { return false };
    origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")).is_some_and(|rest| rest == host)
}

/// The hub address to put in the pairing URI: the host the administrator opened the page with.
fn request_host(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let name = match host.strip_prefix('[') {
        Some(rest) => format!("[{}]", rest.split(']').next()?),
        None => host.split(':').next()?.to_string(),
    };
    Some(name)
}

fn valid_pair_host(host: &str) -> bool {
    !host.is_empty() && host.len() <= 253 && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn guard<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn hub_name(app: &WebState) -> String {
    app.status()["name"].as_str().unwrap_or("hub").to_string()
}

fn ok(value: &Value) -> bool {
    value["ok"] == Value::Bool(true)
}

fn error_text(value: &Value) -> String {
    value["error"].as_str().unwrap_or("the hub refused the request").to_string()
}

// ---- login, setup, logout --------------------------------------------------------------------

async fn index(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    let status = app.status();
    let (blob_files, blob_bytes) = app.usage().await;
    let devices = status["devices"].as_array().cloned().unwrap_or_default();
    let online = devices.iter().filter(|device| device["online"] == Value::Bool(true)).count();
    let lease = &status["lease"];
    let head = &status["head"];
    let lease_value = if lease.is_null() { "free".to_string() } else { lease["holder_name"].as_str().unwrap_or("unknown").to_string() };
    let lease_hint = if lease.is_null() {
        "no device may write to the library".to_string()
    } else if lease["travel"] == Value::Bool(true) {
        format!("epoch {}, travel lease with no expiry", lease["epoch"].as_u64().unwrap_or(0))
    } else {
        format!("epoch {}, {}", lease["epoch"].as_u64().unwrap_or(0), html::until(now_ms(), lease["expires_at"].as_u64().unwrap_or(0)))
    };
    let cards = html::cards(&[
        (
            "Head",
            format!("#{} · {:016x}", head["seq"].as_u64().unwrap_or(0), head["checksum"].as_u64().unwrap_or(0)),
            "record position every device follows".into(),
        ),
        (
            "Storage used",
            html::size(blob_bytes),
            format!("{blob_files} blob(s) on disk · {} path(s) in the index", status["files"].as_u64().unwrap_or(0)),
        ),
        ("Devices online", format!("{online} of {}", devices.len()), "paired devices with a live connection".into()),
        ("Lease", lease_value, lease_hint),
    ]);
    let body = format!(
        "{cards}<section class=\"block\"><h2>Hub</h2>{}<h2>Pair a device</h2><p>Open <a href=\"/pairing\">Pairing</a> \
         to show a QR code or start a PIN, or add a device with a code here: {}.</p></section>",
        html::kv(&[
            ("Name", status["name"].as_str().unwrap_or("").to_string()),
            ("Sync listener", status["listen"].as_str().unwrap_or("").to_string()),
            ("Certificate", status["fingerprint"].as_str().unwrap_or("").to_string()),
            ("Snapshot", if status["snapshot"] == Value::Bool(true) { "yes".into() } else { "none".into() }),
            ("Records retained", status["records"].as_u64().unwrap_or(0).to_string()),
        ]),
        html::mono(&format!("lightcraft-sync pair pin --data {}", app.dir.display())),
    );
    html_response(html::page(&hub_name(&app), "Dashboard", "/", Some(&session.csrf), &body), Vec::new())
}

async fn login_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    if app.account().is_none() {
        return redirect("/setup");
    }
    if app.session(&headers).is_some() {
        return redirect("/");
    }
    render_login(&app, None)
}

fn render_login(app: &WebState, error: Option<&str>) -> Response {
    let Ok(csrf) = app.issue_csrf() else { return refused(StatusCode::INTERNAL_SERVER_ERROR) };
    let account = app.account();
    let totp = account.as_ref().is_some_and(auth::Account::totp_enabled);
    let cookie = app.set_cookie(CSRF_COOKIE, &csrf, CSRF_TTL.as_secs());
    let notice = error.map(|message| html::notice(message, "error")).unwrap_or_default();
    let code_field = if totp {
        "<label class=\"field\"><span>Authenticator code</span><input type=\"text\" name=\"code\" inputmode=\"numeric\" autocomplete=\"one-time-code\" maxlength=\"6\" required></label>"
    } else {
        ""
    };
    let body = format!(
        "{notice}<section class=\"block\"><form method=\"post\" action=\"/login\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <label class=\"field\"><span>Password</span><input type=\"password\" name=\"password\" autocomplete=\"current-password\" required autofocus></label>\
         {code_field}<div class=\"actions\"><button type=\"submit\" class=\"primary\">Sign in</button></div>\
         </form></section>",
        csrf = html::esc(&csrf),
    );
    html_response(html::page(&hub_name(app), "Sign in", "/login", None, &body), vec![cookie])
}

async fn login_submit(
    State(app): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if app.account().is_none() {
        return redirect("/setup");
    }
    let now = Instant::now();
    if guard(&app.limiter).blocked(now, addr.ip()) {
        log::warn!("admin login from {} refused: too many recent failures", addr.ip());
        return render_login(&app, Some("too many attempts — wait a minute and try again"));
    }
    if !app.anon_csrf_ok(&headers, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let Some(account) = app.account() else { return redirect("/setup") };
    let password_ok = auth::verify_password(&account, &form.password);
    let code_ok =
        !account.totp_enabled() || account.totp_secret.as_deref().is_some_and(|secret| auth::totp_verify(secret, &form.code, auth::unix_secs()));
    if !password_ok || !code_ok {
        guard(&app.limiter).failure(now, addr.ip());
        log::warn!("admin login from {} failed", addr.ip());
        return render_login(&app, Some("wrong password or authenticator code"));
    }
    guard(&app.limiter).success(addr.ip());
    let token = match guard(&app.sessions).create(now) {
        Ok(token) => token,
        Err(e) => {
            log::error!("cannot create an admin session: {e}");
            return refused(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    log::info!("administrator signed in from {}", addr.ip());
    let cookie = app.set_cookie(SESSION_COOKIE, &token, app.session_ttl.as_secs());
    redirect_with_cookie("/", cookie)
}

async fn setup_page(State(app): State<Shared>, _headers: HeaderMap) -> Response {
    if app.account().is_some() {
        return redirect("/login");
    }
    render_setup(&app, None)
}

fn render_setup(app: &WebState, error: Option<&str>) -> Response {
    if app.account().is_some() {
        return redirect("/login");
    }
    let Some(token) = app.setup_token() else { return refused(StatusCode::FORBIDDEN) };
    let Ok(csrf) = app.issue_csrf() else { return refused(StatusCode::INTERNAL_SERVER_ERROR) };
    let cookie = app.set_cookie(CSRF_COOKIE, &csrf, CSRF_TTL.as_secs());
    let notice = error.map(|message| html::notice(message, "error")).unwrap_or_default();
    let body = format!(
        "{notice}<section class=\"block\"><p>No administrator account exists yet. Paste the one-time setup token the hub \
         printed in its log, and choose the password for the single administrator account.</p>\
         <form method=\"post\" action=\"/setup\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <label class=\"field\"><span>Setup token</span><input type=\"text\" name=\"token\" autocomplete=\"off\" value=\"{hint}\" required></label>\
         <label class=\"field\"><span>Password (at least {min} characters)</span><input type=\"password\" name=\"password\" autocomplete=\"new-password\" required></label>\
         <label class=\"field\"><span>Password again</span><input type=\"password\" name=\"confirm\" autocomplete=\"new-password\" required></label>\
         <div class=\"actions\"><button type=\"submit\" class=\"primary\">Create the account</button></div></form></section>",
        csrf = html::esc(&csrf),
        min = auth::MIN_PASSWORD,
        hint = html::esc(&token),
    );
    html_response(html::page(&hub_name(app), "First run", "/setup", None, &body), vec![cookie])
}

async fn setup_submit(
    State(app): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if app.account().is_some() {
        return redirect("/login");
    }
    let now = Instant::now();
    if guard(&app.limiter).blocked(now, addr.ip()) {
        return render_setup(&app, Some("too many attempts — wait a minute and try again"));
    }
    if !app.anon_csrf_ok(&headers, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let token_ok = app.setup_token().is_some_and(|token| crate::pairing::ct_eq(token.as_bytes(), form.token.trim().as_bytes()));
    if !token_ok {
        guard(&app.limiter).failure(now, addr.ip());
        return render_setup(&app, Some("that setup token is not right"));
    }
    if let Err(e) = auth::valid_password(&form.password) {
        return render_setup(&app, Some(e));
    }
    if form.password != form.confirm {
        return render_setup(&app, Some("the two passwords differ"));
    }
    let hash = match auth::hash_password(&form.password) {
        Ok(hash) => hash,
        Err(e) => {
            log::error!("cannot hash the administrator password: {e}");
            return refused(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let account = auth::Account { username: "admin".into(), password_hash: hash, totp_secret: None, updated: auth::unix_secs() };
    if let Err(e) = auth::save(&app.dir, &account) {
        log::error!("cannot save the administrator account: {e}");
        return refused(StatusCode::INTERNAL_SERVER_ERROR);
    }
    *guard(&app.account) = Some(account);
    *guard(&app.setup_token) = None;
    log::info!("administrator account created from the first-run setup token");
    let token = match guard(&app.sessions).create(now) {
        Ok(token) => token,
        Err(e) => {
            log::error!("cannot create an admin session: {e}");
            return redirect("/login");
        }
    };
    let cookie = app.set_cookie(SESSION_COOKIE, &token, app.session_ttl.as_secs());
    redirect_with_cookie("/", cookie)
}

async fn logout(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<CsrfForm>) -> Response {
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if let Some(session) = app.session(&headers)
        && !csrf_ok(&session, &form.csrf)
    {
        return refused(StatusCode::FORBIDDEN);
    }
    if let Some(token) = app.session_token(&headers) {
        guard(&app.sessions).remove(&token);
    }
    redirect_with_cookie("/login", app.clear_cookie(SESSION_COOKIE))
}

// ---- pairing ---------------------------------------------------------------------------------

async fn pairing_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    render_pairing(&app, &session, &headers, None)
}

fn render_pairing(app: &WebState, session: &auth::Session, headers: &HeaderMap, error: Option<&str>) -> Response {
    let host = request_host(headers).unwrap_or_else(|| "127.0.0.1".into());
    let notice = error.map(|message| html::notice(message, "error")).unwrap_or_default();
    let qr = {
        let last = guard(&app.last_qr);
        last.as_ref().filter(|qr| qr.expires_ms > now_ms()).map(|qr| {
            let svg = crate::qr::svg(&qr.url).unwrap_or_default();
            format!(
                "<div class=\"qr\">{svg}</div><p class=\"small\">{url}</p><p class=\"small\">Valid {until}. Scan it with the device: no PIN needed.</p>",
                url = html::esc(&qr.url),
                until = html::until(now_ms(), qr.expires_ms),
            )
        })
    };
    let qr_block = match qr {
        Some(block) => block,
        None => "<p class=\"empty\">No QR code yet. The address defaults to the one you opened this page with.</p>".to_string(),
    };
    let body = format!(
        "{notice}<section class=\"block\"><h2>QR code</h2>\
         <p>Creates a one-time pairing token, valid ten minutes, for the address below.</p>\
         <form method=\"post\" action=\"/pairing/qr\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <div class=\"actions\"><label class=\"field\" style=\"flex:1 1 14rem;margin:0\"><span>Hub address for devices</span>\
         <input type=\"text\" name=\"host\" value=\"{host}\" required></label>\
         <button type=\"submit\" class=\"primary\">Create QR code</button></div></form>{qr_block}</section>\
         <section class=\"block\"><h2>6-digit PIN</h2>\
         <p>Starts a PIN pairing over SPAKE2 so the PIN cannot be guessed offline. The device asks for it.</p>\
         <form method=\"post\" action=\"/pairing/pin\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <div class=\"actions\"><button type=\"submit\" class=\"primary\">Create PIN</button></div></form>\
         <div id=\"pin-live\" data-status=\"/pairing/pin/status\"><p class=\"muted\">No PIN is active.</p></div></section>",
        csrf = html::esc(&session.csrf),
        host = html::esc(&host),
    );
    html_response(html::page(&hub_name(app), "Pairing", "/pairing", Some(&session.csrf), &body), Vec::new())
}

async fn pairing_qr(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<PairHostForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let host = match form.host.trim() {
        "" => request_host(&headers).unwrap_or_else(|| "127.0.0.1".into()),
        host if valid_pair_host(host) => host.to_string(),
        _ => return render_pairing(&app, &session, &headers, Some("that is not a host name or address")),
    };
    let answer = app.admin(json!({ "cmd": "pair-qr", "host": host }));
    if !ok(&answer) {
        return render_pairing(&app, &session, &headers, Some(&error_text(&answer)));
    }
    let Some(url) = answer["url"].as_str() else { return render_pairing(&app, &session, &headers, Some("the hub returned no pairing URL")) };
    let expires = answer["expires_in"].as_u64().unwrap_or(600);
    *guard(&app.last_qr) = Some(LastQr { url: url.to_string(), expires_ms: now_ms() + expires * 1000 });
    redirect("/pairing")
}

async fn pairing_pin(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<CsrfForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let started = lock(&app.hub).start_pin();
    let (first, outcome) = match started {
        Ok(started) => started,
        Err(e) => return render_pairing(&app, &session, &headers, Some(&e)),
    };
    let Some(pin) = first["pin"].as_str().map(str::to_string) else {
        return render_pairing(&app, &session, &headers, Some("the hub returned no PIN"));
    };
    let expires = first["expires_in"].as_u64().unwrap_or(120);
    let attempts = first["attempts"].as_u64().unwrap_or(0);
    *guard(&app.pin) = Some(Pin { pin, expires_ms: now_ms() + expires * 1000, attempts, outcome: None });
    let state = Arc::clone(&app);
    tokio::spawn(async move {
        let outcome = match outcome.await {
            Ok(PinOutcome::Paired { device, name, verification }) => {
                (true, format!("Paired {name} ({device}). Verification code {verification} — the device shows the same 8 hex digits."))
            }
            Ok(PinOutcome::Failed(reason)) => (false, reason),
            Err(_) => (false, "the pairing request was replaced".into()),
        };
        log::info!("admin PIN pairing: {}", outcome.1);
        if let Some(pin) = guard(&state.pin).as_mut() {
            pin.outcome = Some(outcome);
        }
    });
    redirect("/pairing")
}

async fn pairing_pin_status(State(app): State<Shared>, headers: HeaderMap) -> Response {
    if app.session(&headers).is_none() {
        return text_response(StatusCode::UNAUTHORIZED, "application/json; charset=utf-8", "{\"error\":\"signed out\"}".into(), Vec::new(), None);
    }
    json_response(&app.pin_json())
}

// ---- devices ---------------------------------------------------------------------------------

async fn devices_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    render_devices(&app, &session, None)
}

fn render_devices(app: &WebState, session: &auth::Session, notice: Option<(bool, String)>) -> Response {
    let status = app.status();
    let now = now_ms();
    let mut rows = Vec::new();
    for device in status["devices"].as_array().into_iter().flatten() {
        let id = device["device"].as_str().unwrap_or("");
        let online = device["online"] == Value::Bool(true);
        let rename = html::post_class(
            "/devices/rename",
            &session.csrf,
            "inline",
            &format!(
                "<input type=\"hidden\" name=\"device\" value=\"{}\"><input type=\"text\" name=\"name\" value=\"{}\" maxlength=\"64\" aria-label=\"Device name\">\
                 <button type=\"submit\" class=\"small\">Rename</button>",
                html::esc(id),
                html::esc(device["name"].as_str().unwrap_or("")),
            ),
        );
        let revoke = html::post_class(
            "/devices/revoke",
            &session.csrf,
            "inline",
            &format!(
                "<input type=\"hidden\" name=\"device\" value=\"{}\"><button type=\"submit\" class=\"danger small\" \
                 data-confirm=\"Revoke this device? It is disconnected now and cannot reconnect until paired again.\">Revoke</button>",
                html::esc(id),
            ),
        );
        rows.push(vec![
            format!("{}<br>{}", html::esc(device["name"].as_str().unwrap_or("")), html::mono(id)),
            html::esc(device["kind"].as_str().unwrap_or("")),
            html::badge(if online { "online" } else { "offline" }, if online { "on" } else { "off" }),
            device["at"]["seq"].as_u64().unwrap_or(0).to_string(),
            html::ago(now, device["last_seen"].as_u64().unwrap_or(0)),
            format!("{rename} {revoke}"),
        ]);
    }
    let banner = notice.map(|(good, message)| html::notice(&message, if good { "ok" } else { "error" })).unwrap_or_default();
    let body = format!(
        "{banner}<section class=\"block\"><p>Renaming changes only the label. Revoking forgets the device secret and closes every \
         connection it has open: it must be paired again to reach the library.</p>{}</section>",
        html::table(&["Device", "Kind", "State", "At", "Last seen", ""], &rows, "No devices are paired yet."),
    );
    html_response(html::page(&hub_name(app), "Devices", "/devices", Some(&session.csrf), &body), Vec::new())
}

async fn devices_rename(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<RenameForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let answer = app.admin(json!({ "cmd": "rename", "device": form.device.trim(), "name": form.name.trim() }));
    let notice = if ok(&answer) { (true, "Device renamed.".to_string()) } else { (false, error_text(&answer)) };
    render_devices(&app, &session, Some(notice))
}

async fn devices_revoke(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<DeviceForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let answer = app.admin(json!({ "cmd": "revoke", "device": form.device.trim() }));
    let notice = if ok(&answer) {
        log::info!("device {} revoked from the admin UI", form.device.trim());
        (true, "Device revoked: its connections are closed and its secret is gone.".to_string())
    } else {
        (false, error_text(&answer))
    };
    render_devices(&app, &session, Some(notice))
}

// ---- lease -----------------------------------------------------------------------------------

async fn lease_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    render_lease(&app, &session, None)
}

fn render_lease(app: &WebState, session: &auth::Session, notice: Option<(bool, String)>) -> Response {
    let status = app.status();
    let lease = &status["lease"];
    let now = now_ms();
    let banner = notice.map(|(good, message)| html::notice(&message, if good { "ok" } else { "error" })).unwrap_or_default();
    let (details, action) = if lease.is_null() {
        ("<p class=\"empty\">No device holds the lease: the library is read-only everywhere.</p>".to_string(), String::new())
    } else {
        let expiry = if lease["travel"] == Value::Bool(true) {
            "travel lease, no expiry".to_string()
        } else {
            format!(
                "{} ({})",
                html::until(now, lease["expires_at"].as_u64().unwrap_or(0)),
                html::ago(now, lease["last_write_at"].as_u64().unwrap_or(0))
            )
        };
        let details = html::kv(&[
            ("Holder", lease["holder_name"].as_str().unwrap_or("").to_string()),
            ("Device", lease["holder"].as_str().unwrap_or("").to_string()),
            ("Epoch", lease["epoch"].as_u64().unwrap_or(0).to_string()),
            ("Expiry", expiry),
        ]);
        let action = html::post(
            "/lease/release",
            &session.csrf,
            "<button type=\"submit\" class=\"danger\" data-confirm=\"Force-release the lease? The holder is told it lost it and stops writing.\">Force-release the lease</button>",
        );
        (details, action)
    };
    let body = format!(
        "{banner}<section class=\"block\"><p>The lease is the single-writer token. Releasing it here is the same as the holder \
         giving it back: the holder is told it lost the lease, every other device sees it become free, and the next request \
         gets a fresh epoch.</p>{details}<div class=\"actions\">{action}</div></section>",
    );
    html_response(html::page(&hub_name(app), "Lease", "/lease", Some(&session.csrf), &body), Vec::new())
}

async fn lease_release(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<CsrfForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let answer = app.admin(json!({ "cmd": "lease-release" }));
    let notice =
        if ok(&answer) { (true, format!("Lease epoch {} released.", answer["epoch"].as_u64().unwrap_or(0))) } else { (false, error_text(&answer)) };
    render_lease(&app, &session, Some(notice))
}

// ---- storage ---------------------------------------------------------------------------------

async fn storage_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    render_storage(&app, &session, None).await
}

async fn render_storage(app: &WebState, session: &auth::Session, notice: Option<(bool, String)>) -> Response {
    let status = app.status();
    let (files, bytes) = app.usage().await;
    let banner = notice.map(|(good, message)| html::notice(&message, if good { "ok" } else { "error" })).unwrap_or_default();
    let grace = app.gc_grace.as_secs();
    let body = format!(
        "{banner}<section class=\"block\">{}<p class=\"small\">A clean-up removes content no index path references any more: \
         a deleted or moved file's old bits. Content that a path still references is never removed, and a blob written in the \
         last {grace} s is kept even when unreferenced, because a finished upload reaches the index a moment after its bytes land.</p>\
         <form method=\"post\" action=\"/storage/gc\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <div class=\"actions\"><button type=\"submit\" class=\"danger\" data-confirm=\"Remove every blob no path references?\">Run clean-up</button></div></form></section>",
        html::kv(&[
            ("Blobs on disk", files.to_string()),
            ("Bytes on disk", html::size(bytes)),
            ("Paths in the index", status["files"].as_u64().unwrap_or(0).to_string()),
            ("Grace period", format!("{grace} s")),
        ]),
        csrf = html::esc(&session.csrf),
    );
    html_response(html::page(&hub_name(app), "Storage", "/storage", Some(&session.csrf), &body), Vec::new())
}

async fn storage_gc(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<CsrfForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    if app.gc_running.swap(true, Ordering::SeqCst) {
        return render_storage(&app, &session, Some((false, "a clean-up is already running".into()))).await;
    }
    let result = crate::hub::gc_shared(&app.hub, &app.dir, app.gc_grace).await;
    app.gc_running.store(false, Ordering::SeqCst);
    *guard(&app.usage) = None;
    let grace = app.gc_grace;
    let notice = match result {
        Ok(report) => {
            log::info!("online clean-up: removed {} file(s), {} freed, kept {} recent", report.files, html::size(report.bytes), report.kept_recent);
            (
                true,
                format!(
                    "Removed {} unreferenced file(s), {} freed. Kept {} file(s) written in the last {} s.",
                    report.files,
                    html::size(report.bytes),
                    report.kept_recent,
                    grace.as_secs()
                ),
            )
        }
        Err(e) => (false, format!("clean-up failed: {e}")),
    };
    render_storage(&app, &session, Some(notice)).await
}

// ---- logs and settings -----------------------------------------------------------------------

async fn logs_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    let lines = crate::recent_logs(200);
    let mut text = String::new();
    for (at, level, message) in lines.iter().rev() {
        text.push_str(&format!("{} {:<5} {}\n", html::clock_utc(*at), level, message));
    }
    if text.is_empty() {
        text.push_str("no log lines yet\n");
    }
    let body = format!(
        "<section class=\"block\"><p class=\"small\">The last {} lines, newest first, in UTC (the hub's journal has the rest).</p>\
         <pre class=\"logs\">{}</pre></section>",
        lines.len(),
        html::esc(&text),
    );
    html_response(html::page(&hub_name(&app), "Logs", "/logs", Some(&session.csrf), &body), Vec::new())
}

async fn settings_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    let settings = app.settings();
    let text = |key: &str| settings[key].as_str().unwrap_or("").to_string();
    let number = |key: &str| settings[key].as_u64().unwrap_or(0).to_string();
    let on_off = |key: &str| if settings[key] == Value::Bool(true) { "on".to_string() } else { "off".to_string() };
    let rows = [
        ("Hub name", text("name")),
        ("Sync listener", text("listen")),
        ("Admin listener", text("admin_listen")),
        ("Certificate fingerprint", text("fingerprint")),
        ("Protocol", number("protocol")),
        ("Lease TTL", format!("{} s", settings["lease_ttl_ms"].as_u64().unwrap_or(0) / 1000)),
        ("Lease lock delay", format!("{} ms", settings["lock_delay_ms"].as_u64().unwrap_or(0))),
        ("Idle threshold", format!("{} ms", settings["idle_ms"].as_u64().unwrap_or(0))),
        ("QR token TTL", format!("{} s", number("qr_ttl_s"))),
        ("PIN TTL", format!("{} s", number("pin_ttl_s"))),
        ("PIN attempts", number("pin_attempts")),
        ("Admin session TTL", format!("{} h", settings["session_ttl_s"].as_u64().unwrap_or(0) / 3600)),
        ("Secure cookies", on_off("secure_cookies")),
        ("Clean-up grace", format!("{} s", number("gc_grace_s"))),
        ("Data directory", app.dir.display().to_string()),
        ("Binary version", text("version")),
    ];
    let body = format!(
        "<section class=\"block\"><p class=\"small\">Effective configuration for this process; the environment, flags and \
         defaults are resolved at startup, so change them and restart the hub.</p>{}</section>",
        html::kv(&rows),
    );
    html_response(html::page(&hub_name(&app), "Settings", "/settings", Some(&session.csrf), &body), Vec::new())
}

// ---- account ---------------------------------------------------------------------------------

async fn account_page(State(app): State<Shared>, headers: HeaderMap) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    render_account(&app, &session, None)
}

fn render_account(app: &WebState, session: &auth::Session, notice: Option<(bool, String)>) -> Response {
    let Some(account) = app.account() else { return redirect("/login") };
    let banner = notice.map(|(good, message)| html::notice(&message, if good { "ok" } else { "error" })).unwrap_or_default();
    let pending = guard(&app.totp_pending).clone();
    let totp_block = if account.totp_enabled() {
        format!(
            "<p>{} Two-factor authentication is on.</p>{}",
            html::badge("enabled", "on"),
            html::post(
                "/account/totp/disable",
                &session.csrf,
                "<label class=\"field\"><span>Password</span><input type=\"password\" name=\"password\" autocomplete=\"current-password\" required></label>\
                 <div class=\"actions\"><button type=\"submit\" class=\"danger\" data-confirm=\"Turn off two-factor authentication?\">Turn off</button></div>",
            ),
        )
    } else if let Some(secret) = pending {
        let uri = auth::totp_uri("admin", &secret);
        let svg = crate::qr::svg(&uri).unwrap_or_default();
        format!(
            "<p>Scan this with an authenticator app, then type the current code to finish.</p><div class=\"qr\">{svg}</div>\
             <p class=\"small\">Secret: {}</p>{}",
            html::mono(&secret),
            html::post(
                "/account/totp/enable",
                &session.csrf,
                "<label class=\"field\"><span>Authenticator code</span><input type=\"text\" name=\"code\" inputmode=\"numeric\" autocomplete=\"one-time-code\" maxlength=\"6\" required></label>\
                 <div class=\"actions\"><button type=\"submit\" class=\"primary\">Turn on</button></div>",
            ),
        )
    } else {
        format!(
            "<p>{} Two-factor authentication is off.</p>{}",
            html::badge("disabled", "off"),
            html::post("/account/totp/enroll", &session.csrf, "<div class=\"actions\"><button type=\"submit\">Set up two-factor</button></div>"),
        )
    };
    let body = format!(
        "{banner}<section class=\"block\"><h2>Password</h2>\
         <form method=\"post\" action=\"/account/password\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <label class=\"field\"><span>Current password</span><input type=\"password\" name=\"current\" autocomplete=\"current-password\" required></label>\
         <label class=\"field\"><span>New password (at least {min} characters)</span><input type=\"password\" name=\"new\" autocomplete=\"new-password\" required></label>\
         <label class=\"field\"><span>New password again</span><input type=\"password\" name=\"confirm\" autocomplete=\"new-password\" required></label>\
         <div class=\"actions\"><button type=\"submit\" class=\"primary\">Change password</button></div></form></section>\
         <section class=\"block\"><h2>Two-factor authentication</h2>{totp_block}</section>",
        csrf = html::esc(&session.csrf),
        min = auth::MIN_PASSWORD,
    );
    html_response(html::page(&hub_name(app), "Account", "/account", Some(&session.csrf), &body), Vec::new())
}

async fn account_password(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<PasswordForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let Some(account) = app.account() else { return redirect("/login") };
    if !auth::verify_password(&account, &form.current) {
        return render_account(&app, &session, Some((false, "the current password is wrong".into())));
    }
    if let Err(e) = auth::valid_password(&form.new) {
        return render_account(&app, &session, Some((false, e.into())));
    }
    if form.new != form.confirm {
        return render_account(&app, &session, Some((false, "the two passwords differ".into())));
    }
    let hash = match auth::hash_password(&form.new) {
        Ok(hash) => hash,
        Err(e) => return render_account(&app, &session, Some((false, e))),
    };
    if let Err(e) = app.update_account(|account| account.password_hash = hash) {
        return render_account(&app, &session, Some((false, e)));
    }
    guard(&app.sessions).clear();
    log::info!("administrator password changed; every session was signed out");
    redirect_with_cookie("/login", app.clear_cookie(SESSION_COOKIE))
}

async fn account_totp_enroll(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<CsrfForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    match auth::totp_secret() {
        Ok(secret) => {
            *guard(&app.totp_pending) = Some(secret);
            render_account(&app, &session, None)
        }
        Err(e) => render_account(&app, &session, Some((false, e))),
    }
}

async fn account_totp_enable(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<CodeForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let Some(secret) = guard(&app.totp_pending).clone() else {
        return render_account(&app, &session, Some((false, "start the two-factor setup again".into())));
    };
    if !auth::totp_verify(&secret, &form.code, auth::unix_secs()) {
        return render_account(&app, &session, Some((false, "that authenticator code is not right".into())));
    }
    if let Err(e) = app.update_account(|account| account.totp_secret = Some(secret)) {
        return render_account(&app, &session, Some((false, e)));
    }
    *guard(&app.totp_pending) = None;
    log::info!("administrator two-factor authentication enabled");
    render_account(&app, &session, Some((true, "Two-factor authentication is on.".into())))
}

async fn account_totp_disable(State(app): State<Shared>, headers: HeaderMap, Form(form): Form<DisableTotpForm>) -> Response {
    let Some(session) = require(&app, &headers) else { return redirect("/login") };
    if !same_origin(&headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    if !csrf_ok(&session, &form.csrf) {
        return refused(StatusCode::FORBIDDEN);
    }
    let Some(account) = app.account() else { return redirect("/login") };
    if !auth::verify_password(&account, &form.password) {
        return render_account(&app, &session, Some((false, "the password is wrong".into())));
    }
    if let Err(e) = app.update_account(|account| account.totp_secret = None) {
        return render_account(&app, &session, Some((false, e)));
    }
    log::info!("administrator two-factor authentication disabled");
    render_account(&app, &session, Some((true, "Two-factor authentication is off.".into())))
}

// ---- tests -----------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_the_ones_a_device_can_reach() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("192.0.2.7:7990"));
        assert_eq!(request_host(&headers).as_deref(), Some("192.0.2.7"));
        headers.insert(header::HOST, HeaderValue::from_static("[2001:db8::7]:7990"));
        assert_eq!(request_host(&headers).as_deref(), Some("[2001:db8::7]"));
        assert!(valid_pair_host("hub.example.com"));
        assert!(valid_pair_host("2001:db8::7"));
        assert!(!valid_pair_host("hub.example.com/path"));
        assert!(!valid_pair_host(""));
    }

    #[test]
    fn same_origin_compares_the_full_host() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7990"));
        assert!(same_origin(&headers), "no Origin is fine (curl, same-origin form)");
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:7990"));
        assert!(same_origin(&headers));
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert!(!same_origin(&headers));
    }
}
