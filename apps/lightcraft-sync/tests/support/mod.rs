//! Shared helpers for the hub's test binaries: a tiny HTTP/1.1 client for the admin UI, with one
//! request per connection. Every call sends `Connection: close`, so reading to EOF is the body.

#![allow(dead_code)] // each test binary uses a subset

use std::net::SocketAddr;

use lightcraft_sync::Hub;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    /// The value of a `Set-Cookie` this response set for `name`.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.set_cookie_header(name)
            .and_then(|header| header.split(';').next())
            .and_then(|pair| pair.split_once('='))
            .map(|(_, value)| value.to_string())
    }

    /// The whole `Set-Cookie` header, to assert its flags.
    pub fn set_cookie_header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header == "set-cookie")
            .map(|(_, value)| value.as_str())
            .find(|value| value.split(';').next().is_some_and(|pair| pair.split_once('=').is_some_and(|(key, _)| key.trim() == name)))
    }

    pub fn location(&self) -> Option<&str> {
        self.headers.iter().find(|(header, _)| header == "location").map(|(_, value)| value.as_str())
    }
}

pub async fn request(addr: SocketAddr, method: &str, path: &str, cookie: Option<&str>, form: Option<&[(&str, &str)]>) -> Response {
    let mut stream = TcpStream::connect(addr).await.expect("connect to the admin UI");
    let body = form.map(encode_form).unwrap_or_default();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: */*\r\n");
    if form.is_some() {
        head.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    if let Some(cookie) = cookie {
        head.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.expect("write the request head");
    stream.write_all(body.as_bytes()).await.expect("write the request body");
    stream.flush().await.expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read the response");
    parse(&String::from_utf8_lossy(&raw))
}

fn parse(text: &str) -> Response {
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text, ""));
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|line| line.split_whitespace().nth(1)).and_then(|code| code.parse().ok()).unwrap_or(0);
    let headers =
        lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string())).collect();
    Response { status, headers, body: body.to_string() }
}

pub fn encode_form(fields: &[(&str, &str)]) -> String {
    fields.iter().map(|(name, value)| format!("{}={}", urlencode(name), urlencode(value))).collect::<Vec<_>>().join("&")
}

fn urlencode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(byte)),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The CSRF token a form page carries.
pub fn csrf(page: &str) -> String {
    const MARK: &str = "name=\"csrf\" value=\"";
    let start = page.find(MARK).expect("the page has a csrf field") + MARK.len();
    page[start..].split('"').next().expect("the csrf value is quoted").to_string()
}

/// Sign in with the administrator password and return the `lcsync_admin=<token>` cookie pair.
pub async fn login(hub: &Hub, password: &str) -> String {
    let addr = hub.admin_web_addr().expect("the admin UI is running");
    let page = request(addr, "GET", "/login", None, None).await;
    assert_eq!(page.status, 200, "login page");
    let csrf_cookie = page.cookie("lcsync_csrf").expect("a csrf cookie");
    let token = csrf(&page.body);
    let response =
        request(addr, "POST", "/login", Some(&format!("lcsync_csrf={csrf_cookie}")), Some(&[("csrf", token.as_str()), ("password", password)])).await;
    assert_eq!(response.status, 303, "login redirects: {}", response.body);
    response.cookie("lcsync_admin").expect("a session cookie")
}

/// `lcsync_admin=<token>&lcsync_csrf=…` is not needed for authenticated posts, which use the
/// session's own CSRF token from the page; this is the session cookie alone.
pub fn session(cookie: &str) -> String {
    format!("lcsync_admin={cookie}")
}
