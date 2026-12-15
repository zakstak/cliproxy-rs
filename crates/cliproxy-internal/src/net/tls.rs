//! rustls on the ring provider, for every TLS connection this process makes or accepts.
//!
//! The process never installs a global default provider: each configuration names
//! [`provider`] explicitly, so no dependency can select aws-lc or another backend.
//! Trust comes from one of three stores: the bundled Mozilla roots ([`webpki_roots`],
//! the store every upstream HTTP client uses, as wreq did before), the operating
//! system's roots ([`system_roots`], for Home and PostgreSQL, where Go reads the system
//! pool), or an explicit [`CertStore`] (tests and custom CAs).

use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};

/// The ring crypto provider, shared by every configuration.
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
        .clone()
}

/// The bundled Mozilla root store (webpki-roots).
pub fn webpki_roots() -> Arc<RootCertStore> {
    static ROOTS: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(roots)
        })
        .clone()
}

/// The operating system's trusted roots, read once (Go `x509.SystemCertPool`). A
/// certificate the platform store holds but rustls cannot parse is skipped.
pub fn system_roots() -> Arc<RootCertStore> {
    static ROOTS: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            let found = rustls_native_certs::load_native_certs();
            let (added, _) = roots.add_parsable_certificates(found.certs);
            if added == 0 {
                tracing::debug!("no system root certificates found");
            }
            Arc::new(roots)
        })
        .clone()
}

/// A set of trust anchors that replaces the default store.
#[derive(Clone)]
pub struct CertStore(Arc<RootCertStore>);

impl CertStore {
    /// Every `CERTIFICATE` block of a PEM bundle. Fails when one cannot be decoded or
    /// used as a trust anchor, or when there is none.
    pub fn from_pem_stack(pem: impl AsRef<[u8]>) -> Result<Self, rustls::Error> {
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(pem.as_ref()) {
            let cert = cert.map_err(|e| rustls::Error::General(format!("invalid PEM certificate: {e}")))?;
            roots.add(cert)?;
        }
        if roots.is_empty() {
            return Err(rustls::Error::General("no PEM certificates".into()));
        }
        Ok(Self(Arc::new(roots)))
    }

    /// The trust anchors of one DER certificate.
    pub fn from_der(der: &[u8]) -> Result<Self, rustls::Error> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(der.to_vec()))?;
        Ok(Self(Arc::new(roots)))
    }

    pub(crate) fn roots(&self) -> Arc<RootCertStore> {
        self.0.clone()
    }
}

/// Every `CERTIFICATE` block of a PEM bundle, in order.
pub fn pem_certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

/// The first private key of a PEM file: PKCS#8, PKCS#1 RSA or SEC1 EC.
pub fn pem_private_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_slice(pem).map_err(|e| e.to_string())
}

/// A server's certificate chain and key: any key ring signs with (RSA, ECDSA P-256 and
/// P-384, Ed25519) or, through the pure-Rust `p521` crate, ECDSA P-521. The key must
/// match the leaf certificate.
pub fn certified_key(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<rustls::sign::CertifiedKey, rustls::Error> {
    let signer = match provider().key_provider.load_private_key(key.clone_key()) {
        Ok(signer) => signer,
        Err(ring_error) => match p521_key::load(&key) {
            Some(signer) => signer,
            None => return Err(ring_error),
        },
    };
    let certified = rustls::sign::CertifiedKey::new(chain, signer);
    match certified.keys_match() {
        Ok(()) | Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown)) => Ok(certified),
        Err(error) => Err(error),
    }
}

/// ECDSA P-521 server keys (`ecdsa_secp521r1_sha512`), which ring cannot sign with.
mod p521_key {
    use std::sync::Arc;

    use p521::ecdsa::signature::Signer as _;
    use p521::pkcs8::{DecodePrivateKey, EncodePublicKey};
    use rustls::pki_types::{PrivateKeyDer, SubjectPublicKeyInfoDer};
    use rustls::{SignatureAlgorithm, SignatureScheme};

    /// A P-521 key in PKCS#8 or SEC1 form; `None` for anything else.
    pub(super) fn load(key: &PrivateKeyDer<'_>) -> Option<Arc<dyn rustls::sign::SigningKey>> {
        let secret = match key {
            PrivateKeyDer::Pkcs8(der) => p521::SecretKey::from_pkcs8_der(der.secret_pkcs8_der()).ok()?,
            PrivateKeyDer::Sec1(der) => p521::SecretKey::from_sec1_der(der.secret_sec1_der()).ok()?,
            _ => return None,
        };
        let spki = secret.public_key().to_public_key_der().ok()?.into_vec();
        let signing = p521::ecdsa::SigningKey::from_bytes(&secret.to_bytes()).ok()?;
        Some(Arc::new(Key {
            signing: Arc::new(signing),
            spki,
        }))
    }

    struct Key {
        signing: Arc<p521::ecdsa::SigningKey>,
        spki: Vec<u8>,
    }

    impl std::fmt::Debug for Key {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("P-521 signing key")
        }
    }

    impl rustls::sign::SigningKey for Key {
        fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
            offered
                .contains(&SignatureScheme::ECDSA_NISTP521_SHA512)
                .then(|| Box::new(Sign(self.signing.clone())) as Box<dyn rustls::sign::Signer>)
        }

        fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
            Some(SubjectPublicKeyInfoDer::from(self.spki.as_slice()))
        }

        fn algorithm(&self) -> SignatureAlgorithm {
            SignatureAlgorithm::ECDSA
        }
    }

    struct Sign(Arc<p521::ecdsa::SigningKey>);

    impl std::fmt::Debug for Sign {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("P-521 signer")
        }
    }

    impl rustls::sign::Signer for Sign {
        /// SHA-512 over `message`, then ECDSA (RFC 6979 nonces), DER-encoded.
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
            let signature: p521::ecdsa::Signature = self.0.sign(message);
            Ok(signature.to_der().as_bytes().to_vec())
        }

        fn scheme(&self) -> SignatureScheme {
            SignatureScheme::ECDSA_NISTP521_SHA512
        }
    }
}

/// A client configuration on [`provider`] with TLS 1.2 and 1.3 and the given roots and
/// ALPN protocols, without client authentication.
pub fn client_config(roots: Arc<RootCertStore>, alpn: &[&[u8]]) -> ClientConfig {
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("ring supports TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config
}

/// The SNI and verification name for `host`: an IP address literal (brackets
/// removed) or a DNS name.
pub fn server_name(host: &str) -> Result<ServerName<'static>, rustls::Error> {
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    ServerName::try_from(host.to_owned()).map_err(|_| rustls::Error::General(format!("invalid server name {host:?}")))
}

/// Go `InsecureSkipVerify`: any certificate is accepted, while the handshake signatures
/// are still checked against the certificate the peer sent.
#[derive(Debug)]
pub struct AcceptAnyCertificate(Arc<CryptoProvider>);

impl AcceptAnyCertificate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(provider()))
    }
}

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Chain verification against `roots` without the name check (libpq `verify-ca`).
#[derive(Debug)]
pub struct VerifyChainOnly(Arc<rustls::client::WebPkiServerVerifier>);

impl VerifyChainOnly {
    pub fn new(roots: Arc<RootCertStore>) -> Result<Arc<Self>, rustls::Error> {
        let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(roots, provider())
            .build()
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        Ok(Arc::new(Self(inner)))
    }
}

impl ServerCertVerifier for VerifyChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // The chain is checked before the name, so a name mismatch proves a valid chain.
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
        {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName | rustls::CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Local TLS peers for tests: a throwaway CA per call, a leaf for the given names, and
/// servers that choose an ALPN protocol from a fixed preference list. Nothing here
/// leaves loopback.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use std::sync::Arc;

    use rustls::ServerConfig;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncRead, AsyncWrite};

    /// A CA and a leaf it signed for some names (DNS names or IP literals).
    pub struct Issued {
        /// The CA certificate, PEM.
        pub ca_pem: Vec<u8>,
        pub ca_der: CertificateDer<'static>,
        /// The leaf certificate, then the CA.
        pub chain: Vec<CertificateDer<'static>>,
        /// The leaf's PKCS#8 private key.
        pub key: PrivatePkcs8KeyDer<'static>,
        /// The leaf certificate and key, PEM.
        pub cert_pem: String,
        pub key_pem: String,
    }

    impl Issued {
        pub fn key(&self) -> PrivateKeyDer<'static> {
            PrivateKeyDer::Pkcs8(self.key.clone_key())
        }
    }

    /// A throwaway CA (ECDSA P-256) and a leaf for `hosts`, with rcgen's default
    /// validity period.
    pub fn issue(hosts: &[String]) -> Issued {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
        let ca_key = KeyPair::generate().expect("CA key");
        let mut ca = CertificateParams::new(Vec::<String>::new()).expect("CA params");
        ca.distinguished_name.push(DnType::CommonName, "cliproxy-rs test CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca.self_signed(&ca_key).expect("CA certificate");
        let issuer = rcgen::Issuer::new(ca, ca_key);
        let leaf_key = KeyPair::generate().expect("leaf key");
        let mut leaf = CertificateParams::new(hosts.to_vec()).expect("leaf params");
        leaf.distinguished_name
            .push(DnType::CommonName, hosts.first().cloned().unwrap_or_default());
        let leaf_cert = leaf.signed_by(&leaf_key, &issuer).expect("leaf certificate");
        Issued {
            ca_pem: ca_cert.pem().into_bytes(),
            ca_der: ca_cert.der().clone(),
            chain: vec![leaf_cert.der().clone(), ca_cert.der().clone()],
            key: PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
            cert_pem: leaf_cert.pem(),
            key_pem: leaf_key.serialize_pem(),
        }
    }

    /// A self-signed certificate (ECDSA P-256) for `names`: (certificate PEM, PKCS#8 key
    /// PEM).
    pub fn self_signed(names: &[&str]) -> (String, String) {
        let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        let issued = rcgen::generate_simple_self_signed(names).expect("self-signed certificate");
        (issued.cert.pem(), issued.signing_key.serialize_pem())
    }

    /// A TLS client that accepts any server certificate and offers `alpn`.
    pub fn insecure_connector(alpn: &[&[u8]]) -> tokio_rustls::TlsConnector {
        let mut config = rustls::ClientConfig::builder_with_provider(super::provider())
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .dangerous()
            .with_custom_certificate_verifier(super::AcceptAnyCertificate::new())
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        tokio_rustls::TlsConnector::from(Arc::new(config))
    }

    /// A server configuration for `issued`'s leaf with exactly these ALPN protocols.
    pub fn server_config(issued: &Issued, alpn: &[&[u8]]) -> Arc<ServerConfig> {
        let mut config = ServerConfig::builder_with_provider(super::provider())
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(issued.chain.clone(), issued.key())
            .expect("test certificate");
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        Arc::new(config)
    }

    /// ALPN names from their wire form (length-prefixed names).
    pub fn alpn_names(wire: &[u8]) -> Vec<Vec<u8>> {
        let (mut names, mut rest) = (Vec::new(), wire);
        while let Some((&len, tail)) = rest.split_first() {
            let (name, tail) = tail.split_at(usize::from(len).min(tail.len()));
            names.push(name.to_vec());
            rest = tail;
        }
        names
    }

    /// A server configuration for one chosen ALPN protocol (`None`: no ALPN).
    type ChosenConfig = (Option<Vec<u8>>, Arc<ServerConfig>);

    /// A TLS server for some names that picks the first of its ALPN protocols (in its
    /// preference order) the client offers, and completes without ALPN when the client
    /// offers none of them or no ALPN at all.
    #[derive(Clone)]
    pub struct Server {
        issued: Arc<Issued>,
        alpn: Arc<Vec<Vec<u8>>>,
        /// One configuration per chosen protocol, so session resumption works across
        /// connections.
        configs: Arc<std::sync::Mutex<Vec<ChosenConfig>>>,
    }

    /// An accepted connection and the ALPN protocols its client offered (`None`: no
    /// ALPN extension).
    pub struct Accepted<IO> {
        pub stream: tokio_rustls::server::TlsStream<IO>,
        pub offered: Option<Vec<Vec<u8>>>,
    }

    impl<IO> Accepted<IO> {
        /// The protocol ALPN chose.
        pub fn alpn(&self) -> Option<&[u8]> {
            self.stream.get_ref().1.alpn_protocol()
        }
    }

    impl Server {
        pub fn new(hosts: &[String], alpn: &[&[u8]]) -> Self {
            Self {
                issued: Arc::new(issue(hosts)),
                alpn: Arc::new(alpn.iter().map(|p| p.to_vec()).collect()),
                configs: Arc::default(),
            }
        }

        /// [`Self::new`] with the ALPN list in wire form.
        pub fn wire(hosts: &[String], alpn: &[u8]) -> Self {
            let names = alpn_names(alpn);
            let names: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
            Self::new(hosts, &names)
        }

        pub fn issued(&self) -> &Issued {
            &self.issued
        }

        pub fn ca_pem(&self) -> Vec<u8> {
            self.issued.ca_pem.clone()
        }

        /// The server side of one TLS handshake.
        pub async fn accept<IO>(&self, io: IO) -> std::io::Result<Accepted<IO>>
        where
            IO: AsyncRead + AsyncWrite + Unpin,
        {
            let start = tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), io).await?;
            let offered: Option<Vec<Vec<u8>>> = start
                .client_hello()
                .alpn()
                .map(|offer| offer.map(<[u8]>::to_vec).collect());
            let chosen = self
                .alpn
                .iter()
                .find(|p| offered.as_ref().is_some_and(|o| o.contains(p)))
                .cloned();
            let config = {
                let mut configs = self.configs.lock().unwrap();
                match configs.iter().find(|(p, _)| *p == chosen) {
                    Some((_, config)) => config.clone(),
                    None => {
                        let protocols: Vec<&[u8]> = chosen.iter().map(Vec::as_slice).collect();
                        let config = server_config(&self.issued, &protocols);
                        configs.push((chosen, config.clone()));
                        config
                    }
                }
            };
            let stream = start.into_stream(config).await?;
            Ok(Accepted { stream, offered })
        }
    }
}
