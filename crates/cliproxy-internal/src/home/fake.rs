//! A local fake Home for tests: a RESP2 server that records every command, answers
//! through a handler and can push pub/sub messages to subscribed connections, over plain
//! TCP or mTLS with a throwaway test CA ([`Pki`]).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncWriteExt, BufStream};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair, SanType};
use rustls::pki_types::CertificateDer;
use tokio_rustls::TlsAcceptor;

use crate::home::client::Client;
use crate::home::config::HomeConfig;
use crate::home::resp::{self, Value};

/// What the fake does with one command.
pub enum Reply {
    /// Raw RESP bytes.
    Bytes(Vec<u8>),
    /// Read the command, never answer (the connection stays open).
    Hang,
    /// Close the connection without answering.
    Close,
}

pub fn bulk(s: impl AsRef<[u8]>) -> Reply {
    let s = s.as_ref();
    let mut out = format!("${}\r\n", s.len()).into_bytes();
    out.extend_from_slice(s);
    out.extend_from_slice(b"\r\n");
    Reply::Bytes(out)
}

/// Marks `client`'s heartbeat healthy or not, as the subscriber's heartbeat would.
pub fn set_heartbeat(client: &Client, ok: bool) {
    client.set_heartbeat(ok);
}

pub fn raw(s: &str) -> Reply {
    Reply::Bytes(s.as_bytes().to_vec())
}

/// `["message", channel, payload]`.
pub fn message(channel: &str, payload: &[u8]) -> Vec<u8> {
    resp::encode(&[b"message".as_slice(), channel.as_bytes(), payload])
}

pub fn pong() -> Vec<u8> {
    resp::encode(&["pong", ""])
}

/// `["subscribe", "config", 1]`, Home's single ACK.
pub fn subscribe_ack() -> Reply {
    raw("*3\r\n$9\r\nsubscribe\r\n$6\r\nconfig\r\n:1\r\n")
}

type Handler = Arc<dyn Fn(&[String]) -> Reply + Send + Sync>;

pub struct FakeHome {
    pub addr: SocketAddr,
    log: Arc<Mutex<Vec<Vec<String>>>>,
    push: broadcast::Sender<Vec<u8>>,
    shutdown: CancellationToken,
}

impl Drop for FakeHome {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl FakeHome {
    pub async fn start(handler: impl Fn(&[String]) -> Reply + Send + Sync + 'static) -> Self {
        Self::start_with(None, handler).await
    }

    /// An mTLS fake: clients must present a certificate issued by `acceptor`'s CA.
    pub async fn start_tls(
        acceptor: TlsAcceptor,
        handler: impl Fn(&[String]) -> Reply + Send + Sync + 'static,
    ) -> Self {
        Self::start_with(Some(acceptor), handler).await
    }

    async fn start_with(
        tls: Option<TlsAcceptor>,
        handler: impl Fn(&[String]) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fake home");
        let addr = listener.local_addr().expect("fake home address");
        let log = Arc::new(Mutex::new(Vec::new()));
        let (push, _) = broadcast::channel(64);
        let shutdown = CancellationToken::new();
        let handler: Handler = Arc::new(handler);
        tokio::spawn({
            let (log, push, shutdown) = (log.clone(), push.clone(), shutdown.clone());
            async move {
                loop {
                    let accepted = tokio::select! {
                        _ = shutdown.cancelled() => return,
                        accepted = listener.accept() => accepted,
                    };
                    let Ok((socket, _)) = accepted else { return };
                    let (log, handler, push, shutdown) = (log.clone(), handler.clone(), push.clone(), shutdown.clone());
                    let tls = tls.clone();
                    tokio::spawn(async move {
                        let io: Box<dyn resp::Io> = match tls {
                            None => Box::new(socket),
                            Some(acceptor) => {
                                let Ok(stream) = acceptor.accept(socket).await else {
                                    return;
                                };
                                Box::new(stream)
                            }
                        };
                        tokio::select! {
                            _ = shutdown.cancelled() => {}
                            _ = serve(io, log, handler, push) => {}
                        }
                    });
                }
            }
        });
        Self {
            addr,
            log,
            push,
            shutdown,
        }
    }

    /// Every command received so far, lossily decoded.
    pub fn commands(&self) -> Vec<Vec<String>> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn count(&self, name: &str) -> usize {
        self.commands()
            .iter()
            .filter(|c| c.first().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .count()
    }

    /// Sends raw RESP bytes to every subscribed connection.
    pub fn push(&self, bytes: Vec<u8>) {
        let _ = self.push.send(bytes);
    }

    pub fn config(&self) -> HomeConfig {
        HomeConfig {
            enabled: true,
            node_id: "node-1".into(),
            host: "127.0.0.1".into(),
            port: self.addr.port(),
            disable_cluster_discovery: true,
            ..HomeConfig::default()
        }
    }

    /// A client for this fake with short operation timeouts.
    pub fn client(&self) -> Client {
        Client::with_options(
            self.config(),
            Duration::from_millis(300),
            "11111111-2222-3333-4444-555555555555".into(),
        )
    }
}

async fn serve(
    socket: Box<dyn resp::Io>,
    log: Arc<Mutex<Vec<Vec<String>>>>,
    handler: Handler,
    push: broadcast::Sender<Vec<u8>>,
) {
    let mut io = BufStream::new(socket);
    let mut pushed: Option<broadcast::Receiver<Vec<u8>>> = None;
    loop {
        let command = match &mut pushed {
            None => resp::read(&mut io).await,
            Some(rx) => tokio::select! {
                command = resp::read(&mut io) => command,
                bytes = rx.recv() => {
                    let Ok(bytes) = bytes else { return };
                    if io.write_all(&bytes).await.is_err() || io.flush().await.is_err() {
                        return;
                    }
                    continue;
                }
            },
        };
        let Ok(Value::Array(items)) = command else { return };
        let args: Vec<String> = items
            .iter()
            .map(|v| match v {
                Value::Bulk(b) => String::from_utf8_lossy(b).into_owned(),
                other => format!("{other:?}"),
            })
            .collect();
        log.lock().unwrap_or_else(PoisonError::into_inner).push(args.clone());
        let subscribe = args.first().is_some_and(|c| c.eq_ignore_ascii_case("subscribe"));
        match handler(&args) {
            Reply::Bytes(bytes) => {
                if io.write_all(&bytes).await.is_err() || io.flush().await.is_err() {
                    return;
                }
                if subscribe && !bytes.starts_with(b"-") {
                    pushed = Some(push.subscribe());
                }
            }
            Reply::Hang => std::future::pending::<()>().await,
            Reply::Close => return,
        }
    }
}

enum San<'a> {
    None,
    Ip(&'a str),
    Dns(&'a str),
}

/// A certificate as PEM.
fn pem(der: &CertificateDer<'_>) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in encoded.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("base64"));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

/// A throwaway CA with a `127.0.0.1` server certificate. Keys are ECDSA P-256; the
/// client key Home enrolls stays RSA.
pub struct Pki {
    ca: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
    server: CertificateDer<'static>,
    server_key: KeyPair,
}

fn name(cn: &str) -> DistinguishedName {
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, cn);
    name
}

impl Pki {
    pub fn new(ca_name: &str) -> Self {
        let ca_key = KeyPair::generate().expect("CA key");
        let mut params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
        params.distinguished_name = name(ca_name);
        params.serial_number = Some(1.into());
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = params.self_signed(&ca_key).expect("CA certificate").der().clone();
        let issuer = Issuer::new(params, ca_key);
        let server_key = KeyPair::generate().expect("server key");
        let server = Self::issue(&issuer, name("home"), &server_key, 2, San::Ip("127.0.0.1"));
        Self {
            ca,
            issuer,
            server,
            server_key,
        }
    }

    fn issue(
        issuer: &Issuer<'static, KeyPair>,
        subject: DistinguishedName,
        public: &impl rcgen::PublicKeyData,
        serial: u64,
        san: San,
    ) -> CertificateDer<'static> {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name = subject;
        params.serial_number = Some(serial.into());
        params.subject_alt_names = match san {
            San::None => Vec::new(),
            San::Ip(ip) => vec![SanType::IpAddress(ip.parse().unwrap())],
            San::Dns(dns) => vec![SanType::DnsName(dns.try_into().unwrap())],
        };
        params.signed_by(public, issuer).unwrap().der().clone()
    }

    pub fn ca_pem(&self) -> String {
        pem(&self.ca)
    }

    /// Signs a client CSR after checking its self-signature; returns the CN and PEM.
    pub fn sign_csr(&self, csr_pem: &[u8]) -> Result<(String, String), String> {
        let text = std::str::from_utf8(csr_pem).map_err(|e| e.to_string())?;
        let csr = rcgen::CertificateSigningRequestParams::from_pem(text).map_err(|e| e.to_string())?;
        let cn = match csr.params.distinguished_name.get(&DnType::CommonName) {
            Some(rcgen::DnValue::Utf8String(text)) => text.clone(),
            Some(rcgen::DnValue::PrintableString(text)) => text.as_str().to_owned(),
            _ => String::new(),
        };
        let cert = Self::issue(
            &self.issuer,
            csr.params.distinguished_name.clone(),
            &csr.public_key,
            3,
            San::None,
        );
        Ok((cn, pem(&cert)))
    }

    /// A server that requires client certificates issued by this CA.
    pub fn acceptor(&self) -> TlsAcceptor {
        self.acceptor_with(self.server.clone())
    }

    /// The same server under a certificate named `cn`, with an optional DNS SAN.
    pub fn named_acceptor(&self, cn: &str, dns_san: Option<&str>) -> TlsAcceptor {
        let san = dns_san.map_or(San::None, San::Dns);
        let cert = Self::issue(&self.issuer, name(cn), &self.server_key, 4, san);
        self.acceptor_with(cert)
    }

    fn acceptor_with(&self, cert: CertificateDer<'static>) -> TlsAcceptor {
        let provider = crate::net::tls::provider();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.ca.clone()).expect("CA");
        let clients = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .expect("client verifier");
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(self.server_key.serialize_der().into());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_client_cert_verifier(clients)
            .with_single_cert(vec![cert], key)
            .expect("server certificate");
        TlsAcceptor::from(Arc::new(config))
    }
}
