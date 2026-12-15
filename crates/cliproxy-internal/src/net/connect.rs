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
use hyper_util::client::legacy::connect::proxy::{SocksV5, Tunnel};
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
    /// Bounds each TLS handshake (`requests.tls-handshake-timeout-seconds`).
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
    async fn dial(&self, dst: Uri) -> Result<Conn, BoxError> {
        let host = dst.host().ok_or("URL has no host")?.to_owned();
        let https = dst.scheme_str() == Some("https");
        let proxy = self.proxies.intercept(&dst);
        let stream: Box<dyn Io> = match &proxy {
            None => Box::new(self.tcp.clone().call(dst.clone()).await?.into_inner()),
            Some(intercept) => match intercept.uri().scheme_str() {
                Some("http" | "https") if !https => {
                    // Plain HTTP through an HTTP proxy: the proxy gets the request itself.
                    self.to_proxy(intercept.uri().clone())
                        .await
                        .map_err(proxy_error)?
                        .into_inner()
                }
                Some("http" | "https") => {
                    let mut tunnel = Tunnel::new(intercept.uri().clone(), self.proxy_stream());
                    if let Some(auth) = intercept.basic_auth() {
                        tunnel = tunnel.with_auth(auth.clone());
                    }
                    tunnel.call(dst.clone()).await.map_err(proxy_error)?.into_inner()
                }
                Some(scheme @ ("socks5" | "socks5h")) => {
                    let mut socks = SocksV5::new(intercept.uri().clone(), self.proxy_stream())
                        // socks5h resolves at the proxy (proxy.rs maps Go's socks5 to it).
                        .local_dns(scheme == "socks5");
                    if let Some((user, pass)) = intercept.raw_auth() {
                        socks = socks.with_auth(user.to_owned(), pass.to_owned());
                    }
                    socks.call(dst.clone()).await.map_err(proxy_error)?.into_inner()
                }
                _ => return Err(proxy_error("unsupported proxy scheme")),
            },
        };
        if !https {
            return Ok(Conn { io: stream, h2: false });
        }
        let tls = self.handshake(self.tls.clone(), &host, stream).await?;
        let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
        Ok(Conn { io: Box::new(tls), h2 })
    }

    async fn handshake(
        &self,
        config: Arc<rustls::ClientConfig>,
        host: &str,
        stream: Box<dyn Io>,
    ) -> Result<tokio_rustls::client::TlsStream<Box<dyn Io>>, BoxError> {
        handshake(config, host, stream, self.handshake_timeout).await
    }

    fn proxy_stream(&self) -> ProxyStream {
        ProxyStream {
            tcp: self.tcp.clone(),
            tls: self.proxy_tls.clone(),
            handshake_timeout: self.handshake_timeout,
        }
    }

    async fn to_proxy(&self, proxy: Uri) -> Result<TokioIo<Box<dyn Io>>, BoxError> {
        self.proxy_stream().call(proxy).await
    }
}

fn proxy_error(e: impl Into<BoxError>) -> BoxError {
    Box::new(ProxyConnect(e.into()))
}

/// The TLS handshake over `stream`, bounded by `timeout`.
pub(crate) async fn handshake(
    config: Arc<rustls::ClientConfig>,
    host: &str,
    stream: Box<dyn Io>,
    timeout: Option<Duration>,
) -> Result<tokio_rustls::client::TlsStream<Box<dyn Io>>, BoxError> {
    let name = super::tls::server_name(host).map_err(|e| Box::new(Tls(Box::new(e))) as BoxError)?;
    let connecting = tokio_rustls::TlsConnector::from(config).connect(name, stream);
    let result = match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, connecting).await {
            Ok(result) => result,
            Err(_) => return Err(Box::new(Tls(Box::new(TimedOut)))),
        },
        None => connecting.await,
    };
    result.map_err(|e| Box::new(Tls(Box::new(e))) as BoxError)
}

/// The connection to a proxy itself: TCP, then TLS for an `https://` proxy.
#[derive(Clone)]
struct ProxyStream {
    tcp: HttpConnector<Resolve>,
    tls: Arc<rustls::ClientConfig>,
    handshake_timeout: Option<Duration>,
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
            let tls = handshake(this.tls, host, tcp, this.handshake_timeout).await?;
            Ok(TokioIo::new(Box::new(tls) as Box<dyn Io>))
        })
    }
}
