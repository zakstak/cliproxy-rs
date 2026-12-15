//! Dialing Home: TCP, then optional mTLS (Go `newHomeTLSConfig`). TLS 1.2 minimum, the
//! system roots plus the pinned Home CA, the client certificate from bootstrap.

use std::time::Duration;

use std::sync::Arc;

use tokio::net::TcpStream;

use crate::home::config::HomeTlsConfig;
use crate::home::error::{Error, Result};
use crate::home::resp::Conn;

struct Tls {
    connector: tokio_rustls::TlsConnector,
    server_name: String,
}

/// Everything needed to open a connection to one Home address.
pub(crate) struct Dialer {
    pub host: String,
    pub port: u16,
    pub timeout: Duration,
    tls: Option<Tls>,
}

impl Dialer {
    pub(crate) fn new(
        cfg: &HomeTlsConfig,
        host: &str,
        port: u16,
        server_name: &str,
        timeout: Duration,
    ) -> Result<Self> {
        Ok(Self {
            host: host.to_owned(),
            port,
            timeout,
            tls: connector(cfg)?.map(|connector| Tls {
                connector,
                server_name: match cfg.server_name.trim() {
                    "" => server_name.trim().to_owned(),
                    explicit => explicit.to_owned(),
                },
            }),
        })
    }

    /// The name a TLS dial verifies, `None` without TLS.
    #[cfg(test)]
    pub(crate) fn server_name(&self) -> Option<&str> {
        self.tls.as_ref().map(|t| t.server_name.as_str())
    }

    /// Plain TCP, for certificate enrollment before the client has a certificate.
    pub(crate) fn plain(host: &str, port: u16, timeout: Duration) -> Self {
        Self {
            host: host.to_owned(),
            port,
            timeout,
            tls: None,
        }
    }

    /// Connects, including the TLS handshake, within the dial timeout.
    pub(crate) async fn dial(&self) -> Result<Conn> {
        tokio::time::timeout(self.timeout, self.connect())
            .await
            .unwrap_or(Err(Error::Timeout))
    }

    async fn connect(&self) -> Result<Conn> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port))
            .await
            .map_err(|e| Error::Transport(format!("dial tcp {}: {e}", join_host_port(&self.host, self.port))))?;
        let _ = tcp.set_nodelay(true);
        let Some(tls) = &self.tls else {
            return Ok(Conn::new(Box::new(tcp)));
        };
        // Go matches names against SANs only, as webpki does: never the subject CN, and
        // no partial wildcards.
        let name =
            crate::net::tls::server_name(&tls.server_name).map_err(|e| Error::Transport(format!("home tls: {e}")))?;
        let stream = tls
            .connector
            .connect(name, tcp)
            .await
            .map_err(|e| Error::Transport(format!("home tls handshake: {e}")))?;
        Ok(Conn::new(Box::new(stream)))
    }
}

/// Go `net.JoinHostPort`.
pub(crate) fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Go `newHomeTLSConfig`; `None` when TLS is off. TLS 1.2 or later, the system roots
/// plus `ca-cert`, and the client certificate when one is set.
fn connector(cfg: &HomeTlsConfig) -> Result<Option<tokio_rustls::TlsConnector>> {
    if !cfg.enable {
        return Ok(None);
    }
    let tls_error = |e: rustls::Error| Error::Other(format!("home tls: {e}"));
    // Go's SystemCertPool, then the configured CA.
    let mut roots = (*crate::net::tls::system_roots()).clone();
    if let Some(ca) = &cfg.ca_cert {
        let pem = std::fs::read(ca).map_err(|e| Error::Other(format!("home tls: read ca-cert: {e}")))?;
        let certs = crate::net::tls::pem_certificates(&pem).unwrap_or_default();
        if certs.is_empty() {
            return Err(Error::Other("home tls: ca-cert contains no PEM certificates".into()));
        }
        for cert in certs {
            roots.add(cert).map_err(tls_error)?;
        }
    }
    let builder = rustls::ClientConfig::builder_with_provider(crate::net::tls::provider())
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?;
    let builder = if cfg.insecure_skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(crate::net::tls::AcceptAnyCertificate::new())
    } else {
        builder.with_root_certificates(roots)
    };
    let config = match (&cfg.client_cert, &cfg.client_key) {
        (None, None) => builder.with_no_client_auth(),
        (Some(cert), Some(key)) => {
            let load = |e: &dyn std::fmt::Display| Error::Other(format!("home tls: load client certificate: {e}"));
            let chain = std::fs::read(cert)
                .map_err(|e| load(&e))
                .and_then(|pem| crate::net::tls::pem_certificates(&pem).map_err(|e| load(&e)))?;
            if chain.is_empty() {
                return Err(load(&"no certificate"));
            }
            let key = std::fs::read(key)
                .map_err(|e| load(&e))
                .and_then(|pem| crate::net::tls::pem_private_key(&pem).map_err(|e| load(&e)))?;
            // Any key the listener takes, P-521 included (net::tls::certified_key).
            let resolver = crate::net::tls::client_cert_resolver(chain, key).map_err(|e| load(&e))?;
            builder.with_client_cert_resolver(resolver)
        }
        _ => {
            return Err(Error::Other(
                "home tls: client certificate and key must be set together".into(),
            ));
        }
    };
    Ok(Some(tokio_rustls::TlsConnector::from(Arc::new(config))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Home client certificate with an ECDSA P-521 key (which ring cannot sign with)
    /// authenticates the mTLS handshake: the server requires it and checks its signature.
    #[tokio::test]
    async fn a_p521_client_key_authenticates_over_mtls() {
        let dir = std::env::temp_dir().join(format!("cpa-home-p521-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, _, sec1, _) = crate::net::tls::testing::p521_certificate();
        let (cert_path, key_path) = (dir.join("client.crt"), dir.join("client.key"));
        std::fs::write(&cert_path, &cert).unwrap();
        std::fs::write(&key_path, sec1).unwrap();
        let (addr, mut presented) = crate::net::tls::testing::p521_mtls_server().await;
        let cfg = HomeTlsConfig {
            enable: true,
            insecure_skip_verify: true,
            client_cert: Some(cert_path),
            client_key: Some(key_path),
            ..HomeTlsConfig::default()
        };
        let dialer = Dialer::new(&cfg, "127.0.0.1", addr.port(), "127.0.0.1", Duration::from_secs(10)).unwrap();
        let _conn = dialer.dial().await.unwrap();
        let chain = presented.recv().await.unwrap();
        assert_eq!(chain, crate::net::tls::pem_certificates(cert.as_bytes()).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
