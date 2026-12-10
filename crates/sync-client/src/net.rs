//! Transport: a WebSocket over TLS, with the hub authenticated one of two ways.
//!
//! * **Pinned** (the default, [`crate::TrustMode::Pinned`]): the only accepted certificate is the
//!   one whose SHA-256 (of the DER) the QR code or the PIN exchange gave us. No PKI is involved.
//! * **WebPKI** ([`crate::TrustMode::WebPki`]): the server certificate must chain to the public
//!   roots for the hostname, because a reverse proxy or tunnel terminates TLS in front of the hub.
//!   The device is still authenticated by its pairing: an attacker able to obtain a certificate for
//!   the name cannot use the library without a paired device key.
//!
//! PIN pairing connects with [`Pin::Any`] because the hub is authenticated by the SPAKE2 MAC
//! instead, and the fingerprint is read from the connection.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, Mac};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, ring};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use lightcraft_sync_proto::{ClientMsg, HubMsg, MAX_MESSAGE, WS_PATH};

use crate::Error;

/// The TLS WebSocket, and the two halves the session splits it into.
pub(crate) type Ws = WebSocketStream<TlsStream<TcpStream>>;
pub(crate) type Reader = futures_util::stream::SplitStream<Ws>;
pub(crate) type Writer = futures_util::stream::SplitSink<Ws, Message>;

/// What TLS may accept.
#[derive(Clone, Debug)]
pub(crate) enum Pin {
    /// The certificate whose DER hashes to this value, and nothing else.
    Pinned([u8; 32]),
    /// Any certificate (PIN pairing: the SPAKE2 MAC proves the hub instead).
    Any,
    /// A WebPKI certificate for the hostname, checked against the public roots.
    WebPki,
}

#[derive(Debug)]
struct PinnedVerifier {
    pin: Pin,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        match &self.pin {
            Pin::Any => Ok(ServerCertVerified::assertion()),
            Pin::Pinned(want) => {
                if Sha256::digest(end_entity.as_ref()).as_slice() == want {
                    Ok(ServerCertVerified::assertion())
                } else {
                    Err(TlsError::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
                }
            }
            // a WebPKI pin is checked by the root-store verifier, never by this one
            Pin::WebPki => Err(TlsError::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure)),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn client_config(pin: Pin, extra_roots: Option<&[u8]>) -> Result<Arc<rustls::ClientConfig>, Error> {
    let provider = ring::default_provider();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider.clone()))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| Error::Tls(e.to_string()))?;
    let cfg = match pin {
        Pin::WebPki => builder.with_root_certificates(public_roots(extra_roots)?).with_no_client_auth(),
        pin => {
            let verifier = PinnedVerifier { pin, algs: provider.signature_verification_algorithms };
            builder.dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth()
        }
    };
    Ok(Arc::new(cfg))
}

/// The WebPKI roots: the public set, plus (tests only, and a private CA chosen by the caller) the
/// PEM certificates in `extra`.
fn public_roots(extra: Option<&[u8]>) -> Result<rustls::RootCertStore, Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots.roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = extra {
        for cert in rustls_pemfile::certs(&mut &pem[..]) {
            let cert = cert.map_err(|e| Error::Tls(format!("extra CA: {e}")))?;
            roots.add(cert).map_err(|e| Error::Tls(format!("extra CA: {e}")))?;
        }
    }
    Ok(roots)
}

fn server_name(host: &str) -> Result<ServerName<'static>, Error> {
    ServerName::try_from(host.to_string()).map_err(|e| Error::Tls(format!("host {host}: {e}")))
}

/// Connect, check the certificate, and upgrade to a WebSocket at `path`. Returns the socket and the
/// certificate fingerprint actually presented (equal to the pin when pinned).
pub(crate) async fn connect(host: &str, port: u16, path: &str, pin: Pin) -> Result<(WebSocketStream<TlsStream<TcpStream>>, [u8; 32]), Error> {
    connect_with_roots(host, port, path, pin, None).await
}

/// [`connect`] with extra PEM roots next to the public ones: the tests' certificate authority,
/// standing in for the public WebPKI a reverse proxy or tunnel presents in production.
pub(crate) async fn connect_with_roots(
    host: &str,
    port: u16,
    path: &str,
    pin: Pin,
    extra_roots: Option<&[u8]>,
) -> Result<(WebSocketStream<TlsStream<TcpStream>>, [u8; 32]), Error> {
    // an unreachable hub (DNS done, no answer) must not hold the client thread for minutes
    match tokio::time::timeout(std::time::Duration::from_secs(10), connect_within(host, port, path, pin, extra_roots)).await {
        Ok(result) => result,
        Err(_) => Err(Error::Timeout),
    }
}

async fn connect_within(
    host: &str,
    port: u16,
    path: &str,
    pin: Pin,
    extra_roots: Option<&[u8]>,
) -> Result<(WebSocketStream<TlsStream<TcpStream>>, [u8; 32]), Error> {
    let addr = tokio::net::lookup_host((host, port))
        .await
        .map_err(Error::Io)?
        .next()
        .ok_or_else(|| Error::Unreachable(format!("{host}:{port} resolves to nothing")))?;
    let tcp = TcpStream::connect(addr).await.map_err(Error::Io)?;
    let _ = tcp.set_nodelay(true);
    let tls = TlsConnector::from(client_config(pin, extra_roots)?)
        .connect(server_name(host)?, tcp)
        .await
        .map_err(|e| Error::Tls(e.to_string()))?;
    let fp = peer_fingerprint(&tls)?;
    let path = if path.is_empty() { WS_PATH } else { path };
    let url = format!("wss://{host}:{port}{path}");
    let (ws, _response) = tokio_tungstenite::client_async_with_config(url, tls, Some(ws_config())).await.map_err(|e| Error::Ws(e.to_string()))?;
    Ok((ws, fp))
}

/// The WebSocket limits: the same [`MAX_MESSAGE`] the hub accepts, for a message and a frame
/// (tungstenite's own default caps a frame at 16 MiB, below a big library's snapshot).
pub(crate) fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE))
}

fn peer_fingerprint(tls: &TlsStream<TcpStream>) -> Result<[u8; 32], Error> {
    let (_, conn) = tls.get_ref();
    let cert = conn.peer_certificates().and_then(|c| c.first()).ok_or_else(|| Error::Tls("hub presented no certificate".into()))?;
    Ok(Sha256::digest(cert.as_ref()).into())
}

/// JSON text frame for a message. Serialization of these types cannot fail, but it is still
/// reported rather than panicked on.
pub(crate) fn encode_client(msg: &ClientMsg) -> Result<Message, Error> {
    let s = serde_json::to_string(msg).map_err(|e| Error::Protocol(e.to_string()))?;
    Ok(Message::text(s))
}

pub(crate) fn decode_hub(text: &str) -> Result<HubMsg, Error> {
    serde_json::from_str(text).map_err(|e| Error::Protocol(format!("bad hub message: {e}")))
}

/// Next frame, or `Ok(None)` when the hub closed; a TLS/WebSocket failure is an error.
pub(crate) async fn read(stream: &mut Reader, timeout: std::time::Duration) -> Result<Option<Message>, Error> {
    use futures_util::StreamExt;
    match tokio::time::timeout(timeout, stream.next()).await {
        Err(_) => Err(Error::Timeout),
        Ok(None) => Ok(None),
        Ok(Some(Err(e))) => Err(Error::Ws(e.to_string())),
        Ok(Some(Ok(m))) => Ok(Some(m)),
    }
}

/// base64 HMAC-SHA256 over the concatenation of `parts`.
pub(crate) fn hmac_b64(key: &[u8], parts: &[&[u8]]) -> String {
    // HMAC accepts a key of any length, so this cannot fail; an empty MAC simply fails verification.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else { return String::new() };
    for p in parts {
        mac.update(p);
    }
    B64.encode(mac.finalize().into_bytes())
}

/// Constant-time comparison of two base64 MACs.
pub(crate) fn mac_matches(key: &[u8], parts: &[&[u8]], got_b64: &str) -> bool {
    let Ok(got) = B64.decode(got_b64) else { return false };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else { return false };
    for p in parts {
        mac.update(p);
    }
    mac.verify_slice(&got).is_ok()
}

pub(crate) fn b64_decode(s: &str) -> Result<Vec<u8>, Error> {
    B64.decode(s).map_err(|e| Error::Protocol(format!("bad base64: {e}")))
}

pub(crate) fn b64_encode(b: &[u8]) -> String {
    B64.encode(b)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}
