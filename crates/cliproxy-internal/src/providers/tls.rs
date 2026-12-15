//! Claude transports (helps/utls_client.go, auth/claude/utls_transport.go).
//!
//! First-party Anthropic inference uses a client with HTTP/1.1-only ALPN and its own
//! 32-entry TLS session cache; OAuth acquisition uses one with no ALPN extension (HTTP/1.1
//! follows). Both speak this proxy's own rustls TLS: Go dials these origins with a
//! uTLS ClientHello shaped like Node/OpenSSL, and cliproxy-rs no longer imitates any
//! client's ClientHello (docs/DIFFERENCES-FROM-GO.md). Clients are cached per effective
//! proxy and handshake bound in a bounded 64-entry LRU, and each owns its session cache,
//! so resumption never crosses proxy boundaries. Every other origin uses Go's standard
//! transport from [`crate::providers::proxy`].

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::Config;

use crate::providers::proxy::{Hooks, Proxy};

pub(crate) const TRANSPORT_CACHE: usize = crate::providers::proxy::CACHE_CAPACITY;
const SESSION_CACHE: usize = 32;

pub(crate) struct Clients {
    pub native: crate::net::Client,
    pub oauth: crate::net::Client,
}

/// Process-wide transport cache. Construct once per executor set.
pub struct Transport {
    hooks: Hooks,
    /// By effective proxy and TLS handshake bound.
    cache: Mutex<Vec<(ClientsKey, Arc<Clients>)>>,
}

type ClientsKey = (Proxy, Option<Duration>);

/// `requests.tls-handshake-timeout-seconds` (Go `SDKConfig.TLSHandshakeTimeout`, v8.0.35
/// 345cc9d5 and b3dc6c3f): the bound on TLS establishment through the Claude Code and
/// chatgpt.com transports. 0 or less turns it off; Go saturates values past its duration range.
/// Read from each request's config snapshot, so a reload applies to the next dial.
pub(crate) fn handshake_timeout(cfg: &Config) -> Option<Duration> {
    let seconds = cfg
        .document
        .get("requests")?
        .get("tls-handshake-timeout-seconds")?
        .as_i64()?;
    u64::try_from(seconds).ok().filter(|s| *s > 0).map(|s| match s {
        // Past time.Duration's range Go saturates at math.MaxInt64 nanoseconds.
        s if s > i64::MAX as u64 / 1_000_000_000 => Duration::from_nanos(i64::MAX as u64),
        s => Duration::from_secs(s),
    })
}

/// Bounds connection setup with `handshake`: each TLS handshake, as Go's
/// `TLSHandshakeTimeout` does (with the origin and with an `https://` proxy), and, through
/// a proxy, the proxy's whole setup (its TCP connect, TLS and the `CONNECT` or SOCKS
/// exchange), as wreq's connect timeout did. A direct connection's DNS lookup and TCP
/// connect stay unbounded, as in Go, and a request whose connection is up is never
/// limited by it.
pub(crate) fn bound_handshake(
    builder: crate::net::ClientBuilder,
    handshake: Option<Duration>,
) -> crate::net::ClientBuilder {
    builder.tls_handshake_timeout(handshake)
}

impl Transport {
    pub fn new(hooks: Hooks) -> Self {
        Self {
            hooks,
            cache: Mutex::default(),
        }
    }

    /// Clients for `proxy`, most recently used first; evicts the least recently used.
    /// `handshake` bounds the native client's TLS establishment ([`handshake_timeout`]);
    /// the OAuth profile is not Go's shared uTLS client and ignores it.
    pub(crate) fn clients(&self, proxy: &Proxy, handshake: Option<Duration>) -> crate::net::Result<Arc<Clients>> {
        let mut cache = self.cache.lock().expect("transport cache");
        if let Some(i) = cache.iter().position(|((p, h), _)| p == proxy && *h == handshake) {
            let entry = cache.remove(i);
            let clients = entry.1.clone();
            cache.insert(0, entry);
            return Ok(clients);
        }
        let clients = Arc::new(Clients {
            native: self.build(Profile::Native, proxy, handshake)?,
            oauth: self.build(Profile::OAuth, proxy, None)?,
        });
        cache.insert(0, ((proxy.clone(), handshake), clients.clone()));
        cache.truncate(TRANSPORT_CACHE);
        Ok(clients)
    }

    fn build(
        &self,
        profile: Profile,
        proxy: &Proxy,
        handshake: Option<Duration>,
    ) -> crate::net::Result<crate::net::Client> {
        let builder = bound_handshake(crate::net::Client::builder(), handshake);
        let builder = match profile {
            // Inference requests are timed for the usage record.
            Profile::Native => crate::providers::proxy::watch_connections(builder)
                .http1_only()
                .alpn(&[b"http/1.1"])
                .tls_session_cache(SESSION_CACHE),
            // No ALPN extension on the compact OAuth hello; HTTP/1.1 follows.
            Profile::OAuth => builder.http1_only().alpn(&[]),
        };
        // uTLS dialers never inherit environment proxies; an unusable proxy is logged
        // by Go and dialled as if none were configured.
        proxy.apply(self.hooks.apply(builder), false).build()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Native,
    OAuth,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[derive(Debug)]
    struct Hello {
        ciphers: Vec<u16>,
        extensions: Vec<(u16, Vec<u8>)>,
    }

    async fn capture(oauth: bool) -> Hello {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let capture = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut header = [0; 5];
            socket.read_exact(&mut header).await.unwrap();
            assert_eq!(header[0], 22, "TLS handshake record");
            let mut record = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
            socket.read_exact(&mut record).await.unwrap();
            record
        });
        // The production builder, with only a dial override added.
        let transport = Transport::new(Hooks {
            trust: None,
            resolve: vec![("claude-capture.test".into(), address)],
        });
        let clients = transport.clients(&Proxy::Inherit, None).unwrap();
        let client = if oauth { &clients.oauth } else { &clients.native };
        // The local listener closes after the ClientHello, so TLS must fail before HTTP.
        assert!(
            client
                .get(format!("https://claude-capture.test:{}", address.port()))
                .send()
                .await
                .is_err()
        );
        let record = capture.await.unwrap();
        assert_eq!(record[0], 1);
        let mut cursor = 4 + 2 + 32;
        let session_len = record[cursor] as usize;
        cursor += 1 + session_len;
        let cipher_len = u16::from_be_bytes([record[cursor], record[cursor + 1]]) as usize;
        cursor += 2;
        let ciphers = record[cursor..cursor + cipher_len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .collect();
        cursor += cipher_len;
        let compression_len = record[cursor] as usize;
        cursor += 1 + compression_len;
        let extension_len = u16::from_be_bytes([record[cursor], record[cursor + 1]]) as usize;
        cursor += 2;
        let end = cursor + extension_len;
        let mut extensions = Vec::new();
        while cursor < end {
            let id = u16::from_be_bytes([record[cursor], record[cursor + 1]]);
            let len = u16::from_be_bytes([record[cursor + 2], record[cursor + 3]]) as usize;
            cursor += 4;
            extensions.push((id, record[cursor..cursor + len].to_vec()));
            cursor += len;
        }
        Hello { ciphers, extensions }
    }

    /// TLS 1.2/1.3 support, SNI and the selected HTTP protocol are required.
    /// Cipher order, extension order, padding and session-ID length are fingerprints,
    /// not a protocol contract.
    #[tokio::test]
    async fn clienthellos_offer_supported_tls_versions_and_correct_server_identity() {
        for oauth in [false, true] {
            let hello = capture(oauth).await;
            let extension = |id| {
                hello
                    .extensions
                    .iter()
                    .find(|(key, _)| *key == id)
                    .map(|(_, b)| b.as_slice())
            };
            assert!(!hello.ciphers.is_empty(), "a usable cipher suite is offered");
            assert!(
                hello.ciphers.iter().any(|id| (0x1301..=0x1303).contains(id)),
                "TLS 1.3 cipher support"
            );
            let versions = extension(43).expect("supported_versions");
            let versions: Vec<u16> = versions[1..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|v| u16::from_be_bytes(*v))
                .collect();
            assert!(
                versions.contains(&0x0303) && versions.contains(&0x0304),
                "TLS 1.2 and TLS 1.3"
            );
            assert!(
                versions.iter().all(|v| *v >= 0x0303),
                "obsolete TLS versions are not offered"
            );
            let sni = extension(0).expect("SNI");
            assert_eq!(&sni[5..], b"claude-capture.test");
            if oauth {
                assert!(extension(16).is_none(), "OAuth uses HTTP/1.1 without ALPN");
            } else {
                assert_eq!(extension(16), Some(b"\x00\x09\x08http/1.1".as_slice()));
            }
        }
    }

    /// Go's Anthropic transport is an `http.Transport` cached per proxy, so a keep-alive
    /// connection carries the next request; the native client reuses its connection too.
    #[tokio::test]
    async fn native_client_reuses_its_connection() {
        let host = "claude-reuse.test";
        let (ca, addr, accepted) = crate::providers::test_tls::counting_upstream(host, b"\x08http/1.1").await;
        let transport = Transport::new(Hooks {
            trust: Some(crate::net::tls::CertStore::from_pem_stack(ca).unwrap()),
            resolve: vec![(host.into(), addr)],
        });
        let url = format!("https://{host}:{}/v1/messages", addr.port());
        for _ in 0..3 {
            let clients = transport.clients(&Proxy::Inherit, None).unwrap();
            let response = clients.native.post(&url).body("{}").send().await.unwrap();
            assert_eq!(response.bytes().await.unwrap(), "ok");
        }
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1, "connections");
    }

    /// Each proxy's native client resumes its own TLS sessions: a second connection
    /// through the same client resumes, while the first connection of another proxy's
    /// client is a full handshake, so no session crosses proxy clients.
    #[tokio::test]
    async fn tls_sessions_resume_only_within_one_proxy_client() {
        use tokio::io::AsyncWriteExt;
        let host = "claude-resume.test";
        let server = crate::net::tls::testing::Server::new(&[host.to_owned()], &[b"http/1.1"]);
        let ca = server.ca_pem();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let kinds = Arc::new(Mutex::new(Vec::new()));
        let seen = kinds.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let Ok(tls) = server.accept(tcp).await else {
                    continue;
                };
                seen.lock().unwrap().push(tls.stream.get_ref().1.handshake_kind());
                let mut io = tokio::io::BufReader::new(tls.stream);
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(io.read_u8().await.unwrap());
                }
                let mut body = [0u8; 2];
                io.read_exact(&mut body).await.unwrap();
                let mut stream = io.into_inner();
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await
                    .unwrap();
                let _ = stream.shutdown().await;
            }
        });
        let transport = Transport::new(Hooks {
            trust: Some(crate::net::tls::CertStore::from_pem_stack(ca).unwrap()),
            resolve: vec![(host.into(), addr)],
        });
        let url = format!("https://{host}:{}/v1/messages", addr.port());
        for proxy in [Proxy::Inherit, Proxy::Inherit, Proxy::Direct] {
            let clients = transport.clients(&proxy, None).unwrap();
            let response = clients.native.post(&url).body("{}").send().await.unwrap();
            assert_eq!(response.bytes().await.unwrap(), "ok");
        }
        use rustls::HandshakeKind::{Full, Resumed};
        assert_eq!(*kinds.lock().unwrap(), [Some(Full), Some(Resumed), Some(Full)]);
    }

    /// A peer that accepts the connection and reads the ClientHello but never answers
    /// (Go #6615): `requests.tls-handshake-timeout-seconds` fails the native dial; without
    /// it the request waits.
    #[tokio::test]
    async fn silent_handshake_fails_only_with_the_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut hello = [0; 5];
                let _ = socket.read_exact(&mut hello).await;
                held.push(socket);
            }
        });
        let transport = Transport::new(Hooks {
            trust: None,
            resolve: vec![("claude-silent.test".into(), address)],
        });
        let url = format!("https://claude-silent.test:{}/v1/messages", address.port());
        let send = |handshake| {
            let client = transport.clients(&Proxy::Inherit, handshake).unwrap().native.clone();
            let url = url.clone();
            async move { client.post(url).body("{}").send().await }
        };
        let started = std::time::Instant::now();
        let bounded = tokio::time::timeout(Duration::from_secs(10), send(Some(Duration::from_secs(1))))
            .await
            .expect("bounded handshake returns");
        assert!(bounded.is_err());
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), send(None)).await.is_err(),
            "unbounded handshake keeps waiting"
        );
    }

    #[test]
    fn handshake_timeout_reads_the_root_key_and_its_legacy_spelling() {
        let read = |yaml: &str| handshake_timeout(&crate::config::Config::parse(yaml).unwrap());
        assert_eq!(
            read("requests:\n  tls-handshake-timeout-seconds: 7\n"),
            Some(Duration::from_secs(7))
        );
        assert_eq!(read("tls-handshake-timeout-seconds: 3\n"), Some(Duration::from_secs(3)));
        assert_eq!(read("requests:\n  tls-handshake-timeout-seconds: 0\n"), None);
        assert_eq!(read("requests:\n  tls-handshake-timeout-seconds: -5\n"), None);
        assert_eq!(read("{}\n"), None);
        // The canonical key wins over the flat spelling, even at 0.
        let both =
            |v: u32| format!("tls-handshake-timeout-seconds: 7\nrequests:\n  tls-handshake-timeout-seconds: {v}\n");
        assert_eq!(read(&both(12)), Some(Duration::from_secs(12)));
        assert_eq!(read(&both(0)), None);
        // The unreleased upstream.claude spelling is not an entry point.
        assert_eq!(
            read("upstream:\n  claude:\n    tls-handshake-timeout-seconds: 99\n"),
            None
        );
        // Go saturates at the largest time.Duration (math.MaxInt64 nanoseconds).
        assert_eq!(
            read("requests:\n  tls-handshake-timeout-seconds: 9223372036854775807\n"),
            Some(Duration::from_nanos(i64::MAX as u64))
        );
        assert_eq!(
            read("requests:\n  tls-handshake-timeout-seconds: 9223372037\n"),
            Some(Duration::from_nanos(i64::MAX as u64))
        );
        assert_eq!(
            read("requests:\n  tls-handshake-timeout-seconds: 9223372036\n"),
            Some(Duration::from_secs(9_223_372_036))
        );
    }

    #[test]
    fn transport_lru_bound() {
        let t = Transport::new(Hooks::default());
        let first = t.clients(&Proxy::Url("http://p0:1".into()), None).unwrap();
        for i in 1..=TRANSPORT_CACHE {
            t.clients(&Proxy::Url(format!("http://p{i}:1")), None).unwrap();
        }
        assert_eq!(t.cache.lock().unwrap().len(), TRANSPORT_CACHE);
        // p0 was least recently used and is rebuilt (a distinct client set).
        let again = t.clients(&Proxy::Url("http://p0:1".into()), None).unwrap();
        assert!(!Arc::ptr_eq(&first, &again));
        let cached = t.clients(&Proxy::Url("http://p0:1".into()), None).unwrap();
        assert!(Arc::ptr_eq(&again, &cached));
    }
}
