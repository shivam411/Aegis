//! Talking to another Aegis server as its hub: plain HTTP (for private
//! networks) or HTTPS, checked either against a pinned certificate
//! fingerprint (self-signed servers) or the public web roots.

use axum::body::Body;
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum FleetError {
    /// The address in the registry isn't usable.
    BadUrl(String),
    /// Could not connect, or the TLS check failed.
    Unreachable(String),
    /// Connected but no answer in time.
    Timeout,
}

impl std::fmt::Display for FleetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadUrl(m) => write!(f, "{m}"),
            Self::Unreachable(m) => write!(f, "Can't reach the server: {m}"),
            Self::Timeout => write!(f, "The server didn't answer in time"),
        }
    }
}

/// A parsed server address.
#[derive(Debug, Clone)]
pub struct Node {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    /// A path prefix when Aegis sits behind a proxy path (no trailing slash).
    pub prefix: String,
    pub pin: Option<String>,
}

impl Node {
    pub fn parse(url: &str, pin: Option<&str>) -> Result<Self, FleetError> {
        let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(FleetError::BadUrl(
                "The address must start with http:// or https://".into(),
            ));
        };
        let (authority, prefix) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].trim_end_matches('/').to_string()),
            None => (rest, String::new()),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(FleetError::BadUrl("The address has no host".into()));
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || p.chars().all(|c| c.is_ascii_digit()) => {
                let port = p
                    .parse::<u16>()
                    .map_err(|_| FleetError::BadUrl("The port is not a number".into()))?;
                (h.trim_matches(|c| c == '[' || c == ']').to_string(), port)
            }
            _ => (
                authority.trim_matches(|c| c == '[' || c == ']').to_string(),
                if tls { 443 } else { 80 },
            ),
        };
        if tls && pin.is_none() && host.parse::<std::net::IpAddr>().is_ok() {
            return Err(FleetError::BadUrl(
                "An https address with an IP needs the certificate fingerprint (pin)".into(),
            ));
        }
        Ok(Self {
            host,
            port,
            tls,
            prefix,
            pin: pin.map(|p| p.replace(':', "").to_ascii_lowercase()),
        })
    }
}

/// Accepts exactly the certificate with this SHA-256 fingerprint.
#[derive(Debug)]
struct PinVerifier {
    pin: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fingerprint = hex(&Sha256::digest(end_entity.as_ref()));
        if fingerprint == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "certificate fingerprint {fingerprint} does not match the pin"
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn tls_config(pin: Option<&str>) -> Result<rustls::ClientConfig, FleetError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| FleetError::Unreachable(e.to_string()))?;
    Ok(match pin {
        Some(pin) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier {
                pin: pin.to_string(),
                provider,
            }))
            .with_no_client_auth(),
        None => {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    })
}

/// Sends one request to the server (the path in `req` is relative to its
/// `/api/v1`-rooted address; the prefix is added) and returns its response,
/// with the body still streaming.
pub async fn send(node: &Node, mut req: Request<Body>) -> Result<Response<Incoming>, FleetError> {
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    *req.uri_mut() = format!("{}{}", node.prefix, path_and_query)
        .parse()
        .map_err(|_| FleetError::BadUrl("Not a valid request path".into()))?;
    let authority = if node.port == if node.tls { 443 } else { 80 } {
        node.host.clone()
    } else {
        format!("{}:{}", node.host, node.port)
    };
    req.headers_mut().insert(
        hyper::header::HOST,
        authority
            .parse()
            .map_err(|_| FleetError::BadUrl("Not a valid host".into()))?,
    );

    let tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((node.host.as_str(), node.port)),
    )
    .await
    .map_err(|_| FleetError::Timeout)?
    .map_err(|e| FleetError::Unreachable(e.to_string()))?;
    let _ = tcp.set_nodelay(true);

    let response = if node.tls {
        let config = Arc::new(tls_config(node.pin.as_deref())?);
        let name = ServerName::try_from(node.host.clone())
            .map_err(|_| FleetError::BadUrl("Not a valid host name".into()))?;
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .map_err(|e| FleetError::Unreachable(e.to_string()))?;
        exchange(TokioIo::new(tls), req).await?
    } else {
        exchange(TokioIo::new(tcp), req).await?
    };
    Ok(response)
}

async fn exchange<T>(io: TokioIo<T>, req: Request<Body>) -> Result<Response<Incoming>, FleetError>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| FleetError::Unreachable(e.to_string()))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    tokio::time::timeout(HEADER_TIMEOUT, sender.send_request(req))
        .await
        .map_err(|_| FleetError::Timeout)?
        .map_err(|e| FleetError::Unreachable(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses() {
        let n = Node::parse("http://10.0.0.5:8080", None).unwrap();
        assert_eq!((n.host.as_str(), n.port, n.tls), ("10.0.0.5", 8080, false));
        let n = Node::parse("https://vps2.example.com/aegis/", None).unwrap();
        assert_eq!(
            (n.host.as_str(), n.port, n.tls),
            ("vps2.example.com", 443, true)
        );
        assert_eq!(n.prefix, "/aegis");
        assert!(Node::parse("https://10.0.0.5", None).is_err());
        let n = Node::parse("https://10.0.0.5:8443", Some("AB:CD")).unwrap();
        assert_eq!(n.pin.as_deref(), Some("abcd"));
        assert!(Node::parse("ftp://x", None).is_err());
        assert!(Node::parse("http://", None).is_err());
    }
}
