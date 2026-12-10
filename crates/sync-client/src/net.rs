//! Transport: a TLS connection pinned to the hub certificate, with a WebSocket on top.
//!
//! There is no PKI here: the only accepted certificate is the one whose SHA-256 (of the DER) the
//! QR code or the PIN exchange gave us. PIN pairing connects with [`Pin::Any`] because the hub is
//! authenticated by the SPAKE2 MAC instead, and the fingerprint is read from the connection.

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

fn client_config(pin: Pin) -> Result<Arc<rustls::ClientConfig>, Error> {
    let provider = ring::default_provider();
    let verifier = PinnedVerifier { pin, algs: provider.signature_verification_algorithms };
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| Error::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

fn server_name(host: &str) -> Result<ServerName<'static>, Error> {
    ServerName::try_from(host.to_string()).map_err(|e| Error::Tls(format!("host {host}: {e}")))
}

/// Connect, check the pin, and upgrade to a WebSocket. Returns the socket and the certificate
/// fingerprint actually presented (equal to the pin when pinned).
pub(crate) async fn connect(host: &str, port: u16, pin: Pin) -> Result<(WebSocketStream<TlsStream<TcpStream>>, [u8; 32]), Error> {
    // an unreachable hub (DNS done, no answer) must not hold the client thread for minutes
    match tokio::time::timeout(std::time::Duration::from_secs(10), connect_within(host, port, pin)).await {
        Ok(result) => result,
        Err(_) => Err(Error::Timeout),
    }
}

async fn connect_within(host: &str, port: u16, pin: Pin) -> Result<(WebSocketStream<TlsStream<TcpStream>>, [u8; 32]), Error> {
    let addr = tokio::net::lookup_host((host, port))
        .await
        .map_err(Error::Io)?
        .next()
        .ok_or_else(|| Error::Unreachable(format!("{host}:{port} resolves to nothing")))?;
    let tcp = TcpStream::connect(addr).await.map_err(Error::Io)?;
    let _ = tcp.set_nodelay(true);
    let tls = TlsConnector::from(client_config(pin)?).connect(server_name(host)?, tcp).await.map_err(|e| Error::Tls(e.to_string()))?;
    let fp = peer_fingerprint(&tls)?;
    let url = format!("wss://{host}:{port}{WS_PATH}");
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
