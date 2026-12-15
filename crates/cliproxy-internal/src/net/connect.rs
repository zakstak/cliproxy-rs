//! Dialing one connection: DNS (with test overrides), TCP, the proxy (an HTTP or HTTPS
//! proxy's `CONNECT` tunnel or forwarding, or SOCKS5), and TLS with the client's ALPN
//! list. The result says whether ALPN chose HTTP/2; whether requests go to a forwarding
//! proxy in absolute form follows from the client's proxies ([`Proxies::forward_auth`]).

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use http::{HeaderValue, Uri};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use hyper_util::client::legacy::connect::proxy::{SocksV4, SocksV5, Tunnel};
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tower::Service;

use super::error::{BoxError, Dns, ProxyConnect, TimedOut, Tls};

/// A byte stream the HTTP connection runs over.
pub trait Io: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static> Io for T {}

/// One dialed connection.
pub struct Conn {
    pub(crate) io: Box<dyn Io>,
    /// ALPN chose `h2`.
    pub(crate) h2: bool,
}

/// The dial step as a service, so layers can wrap it (connection timing, request gates).
pub type BoxConnector = tower::util::BoxCloneSyncService<Uri, Conn, BoxError>;

/// Where a client sends its requests.
#[derive(Clone, Default)]
pub(crate) enum Proxies {
    /// Straight to the origin.
    #[default]
    Direct,
    /// Through the proxies the matcher picks.
    Matcher(Arc<Matcher>),
}

impl Proxies {
    fn intercept(&self, dst: &Uri) -> Option<Intercept> {
        match self {
            Proxies::Direct => None,
            Proxies::Matcher(m) => m.intercept(dst),
        }
    }

    /// `Proxy-Authorization` for a plain-HTTP request forwarded through an HTTP proxy.
    pub(crate) fn forward_auth(&self, dst: &Uri) -> Option<Option<HeaderValue>> {
        let intercept = self.intercept(dst)?;
        (dst.scheme_str() == Some("http") && matches!(intercept.uri().scheme_str(), Some("http" | "https")))
            .then(|| intercept.basic_auth().cloned())
    }
}

/// DNS with test overrides: a pinned host resolves to its address, with the port taken
/// from the URL.
#[derive(Clone)]
pub(crate) struct Resolve {
    overrides: Arc<Vec<(String, SocketAddr)>>,
    gai: GaiResolver,
}

impl Resolve {
    pub(crate) fn new(overrides: Vec<(String, SocketAddr)>) -> Self {
        Self {
            overrides: Arc::new(overrides),
            gai: GaiResolver::new(),
        }
    }
}

impl Service<Name> for Resolve {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        if let Some((_, addr)) = self
            .overrides
            .iter()
            .find(|(host, _)| host.eq_ignore_ascii_case(name.as_str()))
        {
            let addr = *addr;
            return Box::pin(async move { Ok(vec![addr].into_iter()) });
        }
        let mut gai = self.gai.clone();
        Box::pin(async move {
            let found = gai
                .call(name)
                .await
                .map_err(|e| Box::new(Dns(Box::new(e))) as BoxError)?;
            Ok(found.collect::<Vec<_>>().into_iter())
        })
    }
}

/// The TCP dialer every client shares the settings of (wreq's defaults: no delay,
/// 15-second keep-alive probes, a 30-second TCP user timeout, happy eyeballs at 300 ms).
pub(crate) fn tcp(resolve: Resolve) -> HttpConnector<Resolve> {
    let mut tcp = HttpConnector::new_with_resolver(resolve);
    tcp.enforce_http(false);
    tcp.set_nodelay(true);
    tcp.set_keepalive(Some(Duration::from_secs(15)));
    tcp.set_keepalive_interval(Some(Duration::from_secs(15)));
    tcp.set_keepalive_retries(Some(3));
    tcp.set_tcp_user_timeout(Some(Duration::from_secs(30)));
    tcp.set_happy_eyeballs_timeout(Some(Duration::from_millis(300)));
    tcp
}

/// Everything one dial needs.
pub(crate) struct Dialer {
    pub(crate) tcp: HttpConnector<Resolve>,
    pub(crate) proxies: Proxies,
    /// TLS to the origin (its ALPN list decides HTTP/2).
    pub(crate) tls: Arc<rustls::ClientConfig>,
    /// TLS to an `https://` proxy: the same trust, no ALPN.
    pub(crate) proxy_tls: Arc<rustls::ClientConfig>,
    /// Bounds the whole setup of each connection (`requests.tls-handshake-timeout-seconds`).
    pub(crate) handshake_timeout: Option<Duration>,
}

impl Dialer {
    pub(crate) fn service(self) -> BoxConnector {
        BoxConnector::new(DialService(Arc::new(self)))
    }
}

#[derive(Clone)]
struct DialService(Arc<Dialer>);

impl Service<Uri> for DialService {
    type Response = Conn;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Conn, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let dialer = self.0.clone();
        Box::pin(async move { dialer.dial(dst).await })
    }
}

impl Dialer {
    /// One connection. With a bound ([`Self::handshake_timeout`]) the whole setup
    /// shares one deadline, as wreq's connect timeout did: DNS and TCP, the proxy's
    /// setup (TCP, TLS, the `CONNECT` or SOCKS exchange) and the TLS handshake. A missed
    /// deadline is reported for the step it stopped (connect, proxy or TLS).
    async fn dial(&self, dst: Uri) -> Result<Conn, BoxError> {
        let deadline = self.handshake_timeout.map(|bound| tokio::time::Instant::now() + bound);
        let host = dst.host().ok_or("URL has no host")?.to_owned();
        let https = dst.scheme_str() == Some("https");
        let stream: Box<dyn Io> = match self.proxies.intercept(&dst) {
            None => {
                let tcp = by(deadline, self.tcp.clone().call(dst.clone()), |_| {
                    Box::new(TimedOut) as BoxError
                })
                .await?;
                Box::new(tcp.into_inner())
            }
            Some(intercept) => {
                by(deadline, self.through_proxy(&intercept, &dst, https), |_| {
                    proxy_error(TimedOut)
                })
                .await?
            }
        };
        if !https {
            return Ok(Conn { io: stream, h2: false });
        }
        let tls = by(deadline, self.handshake(self.tls.clone(), &host, stream), |_| {
            Box::new(Tls(Box::new(TimedOut))) as BoxError
        })
        .await?;
        let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
        Ok(Conn { io: Box::new(tls), h2 })
    }

    /// A stream to `dst` through the proxy `intercept` names.
    async fn through_proxy(&self, intercept: &Intercept, dst: &Uri, https: bool) -> Result<Box<dyn Io>, BoxError> {
        let proxy = with_default_port(intercept.uri(), 1080).map_err(proxy_error)?;
        // hyper-util's SOCKS handshakes take 443 for a portless destination: name the
        // scheme's port (80 for http and ws, 443 for https).
        let target = with_default_port(dst, 0).map_err(proxy_error)?;
        let scheme = proxy.scheme_str().unwrap_or_default().to_owned();
        Ok(match scheme.as_str() {
            // Plain HTTP through an HTTP proxy: the proxy gets the request itself.
            "http" | "https" if !https => self.to_proxy(proxy).await.map_err(proxy_error)?.into_inner(),
            "http" | "https" => {
                let mut tunnel = Tunnel::new(proxy, FlushingProxyStream(self.proxy_stream()));
                if let Some(auth) = intercept.basic_auth() {
                    tunnel = tunnel.with_auth(auth.clone());
                }
                tunnel.call(target).await.map_err(proxy_error)?.into_inner().0
            }
            "socks5" | "socks5h" => {
                let mut socks = SocksV5::new(proxy, self.proxy_stream())
                    // socks5h resolves at the proxy (proxy.rs maps Go's socks5 to it).
                    .local_dns(scheme == "socks5");
                if let Some((user, pass)) = intercept.raw_auth() {
                    socks = socks.with_auth(user.to_owned(), pass.to_owned());
                }
                socks.call(target).await.map_err(proxy_error)?.into_inner()
            }
            // SOCKS4 has no password; socks4a resolves at the proxy.
            "socks4" | "socks4a" => SocksV4::new(proxy, self.proxy_stream())
                .local_dns(scheme == "socks4")
                .call(target)
                .await
                .map_err(proxy_error)?
                .into_inner(),
            _ => return Err(proxy_error("unsupported proxy scheme")),
        })
    }

    async fn handshake(
        &self,
        config: Arc<rustls::ClientConfig>,
        host: &str,
        stream: Box<dyn Io>,
    ) -> Result<tokio_rustls::client::TlsStream<Box<dyn Io>>, BoxError> {
        handshake(config, host, stream).await
    }

    fn proxy_stream(&self) -> ProxyStream {
        ProxyStream {
            tcp: self.tcp.clone(),
            tls: self.proxy_tls.clone(),
        }
    }

    async fn to_proxy(&self, proxy: Uri) -> Result<TokioIo<Box<dyn Io>>, BoxError> {
        self.proxy_stream().call(proxy).await
    }
}

/// `uri` with its scheme's port when it names none: 80 for http and ws, 443 for https
/// and wss, `socks` for a SOCKS proxy.
fn with_default_port(uri: &Uri, socks: u16) -> Result<Uri, BoxError> {
    if uri.port_u16().is_some() {
        return Ok(uri.clone());
    }
    let port = match uri.scheme_str() {
        Some("http" | "ws") => 80,
        Some("https" | "wss") => 443,
        Some("socks4" | "socks4a" | "socks5" | "socks5h") if socks != 0 => socks,
        _ => return Err("URL has no port and no default one".into()),
    };
    let host = uri.host().ok_or("URL has no host")?;
    let mut parts = uri.clone().into_parts();
    parts.authority = Some(format!("{host}:{port}").parse()?);
    if parts.path_and_query.is_none() {
        parts.path_and_query = Some(http::uri::PathAndQuery::from_static("/"));
    }
    Ok(Uri::from_parts(parts)?)
}

fn proxy_error(e: impl Into<BoxError>) -> BoxError {
    Box::new(ProxyConnect(e.into()))
}

/// `step`, failing with `late()` once `deadline` passes.
async fn by<T, E: Into<BoxError>>(
    deadline: Option<tokio::time::Instant>,
    step: impl Future<Output = Result<T, E>>,
    late: impl FnOnce(tokio::time::error::Elapsed) -> BoxError,
) -> Result<T, BoxError> {
    match deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline, step).await {
            Ok(result) => result.map_err(Into::into),
            Err(elapsed) => Err(late(elapsed)),
        },
        None => step.await.map_err(Into::into),
    }
}

/// The TLS handshake over `stream`.
pub(crate) async fn handshake(
    config: Arc<rustls::ClientConfig>,
    host: &str,
    stream: Box<dyn Io>,
) -> Result<tokio_rustls::client::TlsStream<Box<dyn Io>>, BoxError> {
    let name = super::tls::server_name(host).map_err(|e| Box::new(Tls(Box::new(e))) as BoxError)?;
    tokio_rustls::TlsConnector::from(config)
        .connect(name, stream)
        .await
        .map_err(|e| Box::new(Tls(Box::new(e))) as BoxError)
}

/// A stream whose reads first flush everything written to it.
///
/// hyper-util's `Tunnel` writes the `CONNECT` request and then reads the answer without
/// flushing. Over TLS to an `https://` proxy, tokio-rustls may still hold the request's
/// ciphertext when the socket pushed back, and a read never sends it, so the tunnel would
/// wait forever. The tunnel's stream flushes before each read; the wrapper is removed
/// once the tunnel is up, so later traffic is unaffected. No byte is copied: a read
/// waits for the flush, then reads from the stream itself.
pub(crate) struct FlushFirst<T>(pub(crate) T);

impl<T: AsyncRead + AsyncWrite + Unpin> AsyncRead for FlushFirst<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        std::task::ready!(Pin::new(&mut self.0).poll_flush(cx))?;
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for FlushFirst<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// [`ProxyStream`] for a `CONNECT` tunnel: its stream flushes before reading.
#[derive(Clone)]
struct FlushingProxyStream(ProxyStream);

impl Service<Uri> for FlushingProxyStream {
    type Response = TokioIo<FlushFirst<Box<dyn Io>>>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, proxy: Uri) -> Self::Future {
        let connecting = self.0.call(proxy);
        Box::pin(async move { Ok(TokioIo::new(FlushFirst(connecting.await?.into_inner()))) })
    }
}

/// The connection to a proxy itself: TCP, then TLS for an `https://` proxy.
#[derive(Clone)]
struct ProxyStream {
    tcp: HttpConnector<Resolve>,
    tls: Arc<rustls::ClientConfig>,
}

impl Service<Uri> for ProxyStream {
    type Response = TokioIo<Box<dyn Io>>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, proxy: Uri) -> Self::Future {
        let this = self.clone();
        Box::pin(async move {
            let tcp: Box<dyn Io> = Box::new(this.tcp.clone().call(proxy.clone()).await?.into_inner());
            if proxy.scheme_str() != Some("https") {
                return Ok(TokioIo::new(tcp));
            }
            let host = proxy.host().ok_or("proxy URL has no host")?;
            let tls = handshake(this.tls, host, tcp).await?;
            Ok(TokioIo::new(Box::new(tls) as Box<dyn Io>))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Portless proxies take their scheme's port (SOCKS: 1080), portless targets theirs.
    #[test]
    fn default_ports() {
        let port = |uri: &str, socks| with_default_port(&uri.parse().unwrap(), socks).unwrap().to_string();
        assert_eq!(port("socks5h://p", 1080), "socks5h://p:1080/");
        assert_eq!(port("socks4a://p/", 1080), "socks4a://p:1080/");
        assert_eq!(port("http://p/", 1080), "http://p:80/");
        assert_eq!(port("https://h/x?y", 0), "https://h:443/x?y");
        assert_eq!(port("http://h/x", 0), "http://h:80/x");
        assert_eq!(port("http://h:8080/x", 0), "http://h:8080/x");
        assert!(with_default_port(&"ftp://h/".parse().unwrap(), 1080).is_err());
    }

    /// A stream whose next write, once armed, reports `Pending` (as a socket that
    /// pushes back), so tokio-rustls keeps that record's ciphertext buffered.
    struct PushBackOnce {
        inner: tokio::net::TcpStream,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl AsyncRead for PushBackOnce {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for PushBackOnce {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// A TLS stream to a local `https://` proxy whose `CONNECT` record will be held back
    /// by the TLS writer, and a task that answers the `CONNECT` once it arrives.
    async fn pushed_back_proxy() -> tokio_rustls::client::TlsStream<PushBackOnce> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = crate::net::tls::testing::Server::new(&["127.0.0.1".to_owned()], &[]);
        let roots = crate::net::tls::CertStore::from_pem_stack(server.ca_pem())
            .unwrap()
            .roots();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = server.accept(tcp).await.unwrap().stream;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(tls.read_u8().await.unwrap());
            }
            assert!(head.starts_with(b"CONNECT target.invalid:443 HTTP/1.1\r\n"));
            tls.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let mut rest = Vec::new();
            let _ = tls.read_to_end(&mut rest).await;
        });
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stream = PushBackOnce {
            inner: tokio::net::TcpStream::connect(addr).await.unwrap(),
            armed: armed.clone(),
        };
        let config = Arc::new(crate::net::tls::client_config(roots, &[]));
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect(crate::net::tls::server_name("127.0.0.1").unwrap(), stream)
            .await
            .unwrap();
        // The socket pushes back the next write: the CONNECT stays in the TLS writer.
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        tls
    }

    /// A `CONNECT` the TLS writer still holds reaches an `https://` proxy: the tunnel's
    /// stream flushes before it reads the answer. Without the flush the tunnel waits.
    #[tokio::test]
    async fn the_connect_request_is_flushed_before_its_answer_is_read() {
        let target: Uri = "https://target.invalid:443/".parse().unwrap();
        let proxy: Uri = "https://127.0.0.1/".parse().unwrap();

        let stream = std::sync::Mutex::new(Some(pushed_back_proxy().await));
        let connector = tower::service_fn(move |_: Uri| {
            let tls = stream.lock().unwrap().take().unwrap();
            async move { Ok::<_, BoxError>(TokioIo::new(FlushFirst(tls))) }
        });
        let tunnel = Tunnel::new(proxy.clone(), connector).call(target.clone());
        tokio::time::timeout(std::time::Duration::from_secs(10), tunnel)
            .await
            .expect("the tunnel opens")
            .unwrap();

        let stream = std::sync::Mutex::new(Some(pushed_back_proxy().await));
        let unflushed = tower::service_fn(move |_: Uri| {
            let tls = stream.lock().unwrap().take().unwrap();
            async move { Ok::<_, BoxError>(TokioIo::new(tls)) }
        });
        let stalled = Tunnel::new(proxy, unflushed).call(target);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), stalled)
                .await
                .is_err(),
            "without the flush the CONNECT never leaves the TLS writer"
        );
    }
}
