//! The HTTP and WebSocket client behind every upstream exchange, management call and
//! test peer: hyper's HTTP/1.1 and HTTP/2 connections over rustls on the ring provider
//! ([`tls`]), with this crate's own dialing ([`connect`]) and connection pool.
//!
//! What the client does on the wire, and nothing more:
//!
//! - TLS 1.2 and 1.3 from rustls, with the client's ALPN list (`h2` and `http/1.1` by
//!   default, `http/1.1` only for [`ClientBuilder::http1_only`], or an explicit list)
//!   and a TLS session cache owned by the client, so resumption never crosses clients
//!   (each proxy gets its own client). The ClientHello is rustls's own; no browser or
//!   client fingerprint is imitated.
//! - Proxies only as configured: one proxy for every request ([`ClientBuilder::proxy`])
//!   or per-scheme proxies with exclusions ([`ClientBuilder::env_proxies`]). HTTP and
//!   HTTPS proxies tunnel `https://` targets with `CONNECT` and receive plain `http://`
//!   requests in absolute form; SOCKS4, 4a, 5 and 5h proxies tunnel both. A client
//!   reads the environment's proxy variables only when asked
//!   ([`ClientBuilder::system_proxy`]); Go's environment rules are built by
//!   [`crate::providers::proxy`].
//! - Request headers go out in the order they were added, after `Host`, unless
//!   [`RequestBuilder::header_order`] names an order, which may place `Host` and
//!   `Content-Length` too. On HTTP/1.1 every name `header_order` lists goes out exactly
//!   as spelled there, mixed case included (Claude Code's `anthropic-beta` next to
//!   `X-Stainless-OS`): hyper writes title case, and the connection's writer puts the
//!   request's spellings in place ([`case`]). Other names are title case (`Content-Type`,
//!   `X-Api-Key`), Go's canonical form. HTTP/2 names are lowercase, as the protocol
//!   requires. No header is added that the caller did not set, except `Host`,
//!   `Content-Length`/`Transfer-Encoding`, a forward proxy's `Proxy-Authorization`, and
//!   the client's default headers.
//! - Redirects are never followed, responses are never decompressed, and a request's
//!   timeout is one deadline for the response headers and the whole body.

mod body;
mod case;
pub mod connect;
mod error;
mod pool;
pub mod tls;
pub mod ws;

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use http::header::{CONTENT_LENGTH, HOST, PROXY_AUTHORIZATION};
use http::{HeaderMap, HeaderName, HeaderValue, Uri};
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tower::ServiceExt;

pub use body::Body;
pub use connect::{BoxConnector, Conn};
pub use error::{Error, Result};
pub use http::{Method, StatusCode, Version, header};

use connect::{Dialer, Proxies};
use error::BoxError;
use pool::{Pool, Sender};

/// A request in flight ([`RequestBuilder::send`]).
pub type Pending = Pin<Box<dyn std::future::Future<Output = Result<Response>> + Send>>;

/// The stream left after a successful HTTP/1.1 upgrade.
pub type Upgraded = TokioIo<hyper::upgrade::Upgraded>;

type Layer = Arc<dyn Fn(BoxConnector) -> BoxConnector + Send + Sync>;

/// An HTTP client; cheap to clone, and clones share connections.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    pool: Pool,
    connector: BoxConnector,
    /// The same dial with ALPN `http/1.1` only, for upgrades.
    upgrade_connector: BoxConnector,
    proxies: Proxies,
    h2_prior_knowledge: bool,
    timeout: Option<Duration>,
    default_headers: HeaderMap,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("net::Client")
    }
}

impl Client {
    /// A client with the defaults: no proxy, the bundled roots, ALPN `h2` and
    /// `http/1.1`, idle connections kept for 90 seconds.
    pub fn new() -> Self {
        Self::builder().build().expect("default HTTP client")
    }

    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    pub fn get(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn post(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::POST, url)
    }

    pub fn put(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::PUT, url)
    }

    pub fn patch(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::PATCH, url)
    }

    pub fn delete(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::DELETE, url)
    }

    pub fn head(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::HEAD, url)
    }

    pub fn request(&self, method: Method, url: impl IntoUrl) -> RequestBuilder {
        let request = url.into_url().map(|(uri, basic)| {
            let mut headers = HeaderMap::new();
            if let Some(basic) = basic {
                headers.insert(http::header::AUTHORIZATION, basic);
            }
            Request {
                method,
                uri,
                headers,
                body: Body::empty(),
                timeout: None,
                order: None,
                names: None,
                upgrade: false,
            }
        });
        RequestBuilder {
            client: self.clone(),
            request,
        }
    }

    /// A WebSocket handshake to a `ws://`, `wss://`, `http://` or `https://` URL.
    pub fn websocket(&self, url: impl IntoUrl) -> ws::WebSocketRequestBuilder {
        ws::WebSocketRequestBuilder::new(self.get(url))
    }

    async fn execute(&self, request: Request) -> Result<Response> {
        let url = request.uri.to_string();
        let deadline = request
            .timeout
            .or(self.inner.timeout)
            .map(|t| tokio::time::Instant::now() + t);
        let exchange = self.exchange(request);
        let response = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, exchange)
                .await
                .unwrap_or_else(|_| Err(Error::timeout())),
            None => exchange.await,
        }
        .map_err(|e| e.with_url(&url))?;
        let (parts, body) = response.into_parts();
        Ok(Response {
            status: parts.status,
            version: parts.version,
            headers: parts.headers,
            extensions: parts.extensions,
            url: Some(url),
            body,
            deadline,
        })
    }

    async fn exchange(&self, mut request: Request) -> Result<http::Response<Body>> {
        for (name, value) in &self.inner.default_headers {
            if !request.headers.contains_key(name) {
                request.headers.append(name.clone(), value.clone());
            }
        }
        let key = pool::key(&request.uri);
        let forward = self.inner.proxies.forward_auth(&request.uri);
        let mut body = Some(std::mem::take(&mut request.body));
        // One more attempt, on a new connection, when the protocol shows the request
        // was not processed: a pooled connection the upstream had closed sent it back
        // unwritten, or an HTTP/2 stream was refused (`REFUSED_STREAM`, or beyond a
        // graceful `GOAWAY`; resent only when the body is held in memory).
        let mut retried = false;
        let mut fresh = false;
        loop {
            let pooled = if request.upgrade || fresh {
                None
            } else {
                self.inner.pool.checkout(&key)
            };
            let reused = pooled.is_some();
            let sender = match pooled {
                Some(sender) => sender,
                None => Box::pin(self.connect(&request, &key)).await?,
            };
            let body_now = body.take().unwrap_or_default();
            let (unsent, refused, error) = match sender {
                Sender::H1(mut sender, spellings) => {
                    if std::future::poll_fn(|cx| sender.poll_ready(cx)).await.is_err() {
                        (Some(body_now), None, None)
                    } else {
                        let prepared = prepare_h1(&request, body_now, forward.as_ref())?;
                        // hyper writes this request's head next on this connection
                        // (case.rs): queue its spellings first. A request that comes back
                        // unwritten leaves the connection unused afterwards.
                        spellings.push(request.names.clone());
                        match sender.try_send_request(prepared).await {
                            // An upgraded connection never returns to the pool.
                            // An upgraded connection, or one a CONNECT turned into a
                            // tunnel, never returns to the pool.
                            Ok(response) if request.upgrade || request.method == Method::CONNECT => {
                                return Ok(response.map(Body::wrap));
                            }
                            Ok(response) => return Ok(self.inner.pool.release_h1(key, sender, spellings, response)),
                            Err(mut error) => (
                                error.take_message().map(http::Request::into_body),
                                None,
                                Some(error.into_error()),
                            ),
                        }
                    }
                }
                Sender::H2(mut sender) => {
                    if std::future::poll_fn(|cx| sender.poll_ready(cx)).await.is_err() {
                        self.inner.pool.discard_h2(&key);
                        (Some(body_now), None, None)
                    } else {
                        let resend = body_now.try_clone();
                        let prepared = prepare_h2(&request, body_now)?;
                        match sender.try_send_request(prepared).await {
                            Ok(response) => return Ok(response.map(Body::wrap)),
                            Err(mut error) => {
                                self.inner.pool.discard_h2(&key);
                                let unsent = error.take_message().map(http::Request::into_body);
                                let error = error.into_error();
                                let refused = refused_stream(&error).then_some(resend).flatten();
                                (unsent, refused, Some(error))
                            }
                        }
                    }
                }
            };
            match (unsent, refused) {
                (Some(unsent), _) if reused && !retried => body = Some(unsent),
                (_, Some(resend)) if !retried => body = Some(resend),
                _ => {
                    return Err(match error {
                        Some(error) => Error::request(error),
                        None => Error::request("connection closed before the request was sent"),
                    });
                }
            }
            retried = true;
            fresh = true;
        }
    }

    async fn connect(&self, request: &Request, key: &pool::Key) -> Result<Sender> {
        let connector = if request.upgrade {
            self.inner.upgrade_connector.clone()
        } else {
            self.inner.connector.clone()
        };
        let conn = connector.oneshot(request.uri.clone()).await.map_err(Error::connect)?;
        let h2_builder = || {
            let mut builder = http2::Builder::new(TokioExecutor::new());
            builder.timer(TokioTimer::new());
            builder
        };
        let h2 = !request.upgrade && (conn.h2 || self.inner.h2_prior_knowledge);
        let io = TokioIo::new(conn.io);
        if h2 {
            let (sender, connection) = Box::pin(h2_builder().handshake(io)).await.map_err(Error::connect)?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            self.inner.pool.share_h2(key.clone(), &sender);
            Ok(Sender::H2(sender))
        } else {
            // hyper writes names in title case; the writer puts each request's own
            // spellings in their place (case.rs).
            let spellings = case::Spellings::default();
            let io = TokioIo::new(case::CaseWriter::new(io.into_inner(), spellings.clone()));
            let (sender, connection) = Box::pin(http1::Builder::new().title_case_headers(true).handshake(io))
                .await
                .map_err(Error::connect)?;
            tokio::spawn(async move {
                let _ = connection.with_upgrades().await;
            });
            Ok(Sender::H1(sender, spellings))
        }
    }
}

/// An HTTP/2 stream the upstream did not process: reset with `REFUSED_STREAM`, or
/// beyond the last stream of a graceful `GOAWAY` (reqwest's retry rule).
fn refused_stream(error: &hyper::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(current) = cause {
        if let Some(h2) = current.downcast_ref::<h2::Error>() {
            return h2.is_remote()
                && ((h2.is_go_away() && h2.reason() == Some(h2::Reason::NO_ERROR))
                    || (h2.is_reset() && h2.reason() == Some(h2::Reason::REFUSED_STREAM)));
        }
        cause = current.source();
    }
    false
}

/// A request before it is sent.
pub(crate) struct Request {
    method: Method,
    /// Absolute, `http` or `https`.
    uri: Uri,
    headers: HeaderMap,
    body: Body,
    timeout: Option<Duration>,
    order: Option<Vec<HeaderName>>,
    /// The HTTP/1.1 spellings of the names in `order`, as the caller wrote them.
    names: Option<Arc<case::Names>>,
    /// An HTTP/1.1 upgrade (WebSocket): a dedicated connection that never returns to
    /// the pool.
    upgrade: bool,
}

/// `Host` as hyper would write it: the host and any non-default port.
fn host_header(uri: &Uri) -> Result<HeaderValue> {
    let host = uri.host().ok_or_else(|| Error::builder("URL has no host"))?;
    let default = if uri.scheme_str() == Some("https") { 443 } else { 80 };
    let value = match uri.port_u16() {
        Some(port) if port != default => format!("{host}:{port}"),
        _ => host.to_owned(),
    };
    HeaderValue::from_str(&value).map_err(Error::builder)
}

fn prepare_h1(request: &Request, body: Body, forward: Option<&Option<HeaderValue>>) -> Result<http::Request<Body>> {
    let mut headers = request.headers.clone();
    let host = match headers.remove(HOST) {
        Some(host) => host,
        None => host_header(&request.uri)?,
    };
    if let Some(Some(auth)) = forward
        && !headers.contains_key(PROXY_AUTHORIZATION)
    {
        headers.append(PROXY_AUTHORIZATION, auth.clone());
    }
    let length = body.exact_len().filter(|len| *len > 0);
    let headers = ordered(headers, request.order.as_deref(), host, length);
    let target = if request.method == Method::CONNECT {
        // Authority form, `host:port` (RFC 9112 section 3.2.3), as hyper-util sent it;
        // a URL without a port names its scheme's.
        let host = request
            .uri
            .host()
            .ok_or_else(|| Error::builder("CONNECT URL has no host"))?;
        let default = if request.uri.scheme_str() == Some("https") {
            443
        } else {
            80
        };
        let port = request.uri.port_u16().unwrap_or(default);
        let mut parts = http::uri::Parts::default();
        parts.authority = Some(format!("{host}:{port}").parse().map_err(Error::builder)?);
        Uri::from_parts(parts).map_err(Error::builder)?
    } else if forward.is_some() {
        request.uri.clone()
    } else {
        let path = request
            .uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str);
        Uri::try_from(path).map_err(Error::builder)?
    };
    let mut prepared = http::Request::new(body);
    *prepared.method_mut() = request.method.clone();
    *prepared.uri_mut() = target;
    *prepared.version_mut() = Version::HTTP_11;
    *prepared.headers_mut() = headers;
    Ok(prepared)
}

fn prepare_h2(request: &Request, body: Body) -> Result<http::Request<Body>> {
    let mut headers = request.headers.clone();
    let mut uri = request.uri.clone();
    // HTTP/2 carries the host in `:authority`, which a custom Host replaces (Go's
    // `req.Host`).
    if let Some(host) = headers.remove(HOST)
        && let Ok(authority) = http::uri::Authority::try_from(host.as_bytes())
    {
        let mut parts = uri.into_parts();
        parts.authority = Some(authority);
        uri = Uri::from_parts(parts).map_err(Error::builder)?;
    }
    let mut prepared = http::Request::new(body);
    *prepared.method_mut() = request.method.clone();
    *prepared.uri_mut() = uri;
    *prepared.version_mut() = Version::HTTP_2;
    *prepared.headers_mut() = headers;
    Ok(prepared)
}

/// `headers` in wire order: the names of `order` first (where `Host` and, for a body of
/// known length, `Content-Length` take their listed places), then every other header in
/// the order it was added. `Host` leads when `order` does not place it.
fn ordered(mut headers: HeaderMap, order: Option<&[HeaderName]>, host: HeaderValue, length: Option<u64>) -> HeaderMap {
    let mut out = HeaderMap::with_capacity(headers.len() + 2);
    let order = order.unwrap_or_default();
    if !order.contains(&HOST) {
        out.insert(HOST, host.clone());
    }
    for name in order {
        if *name == HOST {
            if !out.contains_key(HOST) {
                out.insert(HOST, host.clone());
            }
            continue;
        }
        if *name == CONTENT_LENGTH && !headers.contains_key(CONTENT_LENGTH) {
            if let Some(length) = length {
                out.insert(CONTENT_LENGTH, HeaderValue::from(length));
            }
            continue;
        }
        if let http::header::Entry::Occupied(entry) = headers.entry(name) {
            let (name, values) = entry.remove_entry_mult();
            for value in values {
                out.append(&name, value);
            }
        }
    }
    let mut last = None;
    for (name, value) in headers {
        if let Some(name) = name {
            last = Some(name);
        }
        if let Some(name) = &last {
            out.append(name, value);
        }
    }
    out
}

/// Builds a [`Client`].
pub struct ClientBuilder {
    roots: Option<tls::CertStore>,
    verify: bool,
    resolve: Vec<(String, SocketAddr)>,
    proxy: ProxySetting,
    http1_only: bool,
    http2_only: bool,
    alpn: Option<Vec<Vec<u8>>>,
    session_cache: usize,
    pool_max_idle_per_host: usize,
    pool_idle_timeout: Option<Duration>,
    handshake_timeout: Option<Duration>,
    timeout: Option<Duration>,
    layers: Vec<Layer>,
    default_headers: HeaderMap,
}

#[derive(Clone, Default)]
enum ProxySetting {
    #[default]
    None,
    /// curl's environment variables, read when the client is built.
    System,
    All(String),
    Env {
        http: Option<String>,
        https: Option<String>,
        no_proxy: String,
    },
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self {
            roots: None,
            verify: true,
            resolve: Vec::new(),
            proxy: ProxySetting::None,
            http1_only: false,
            http2_only: false,
            alpn: None,
            session_cache: 8,
            pool_max_idle_per_host: usize::MAX,
            pool_idle_timeout: Some(Duration::from_secs(90)),
            handshake_timeout: None,
            timeout: None,
            layers: Vec::new(),
            default_headers: HeaderMap::new(),
        }
    }
}

impl ClientBuilder {
    /// Trust exactly these roots instead of the bundled store.
    pub fn tls_cert_store(mut self, store: tls::CertStore) -> Self {
        self.roots = Some(store);
        self
    }

    /// `false` accepts any server certificate (local test peers only).
    pub fn tls_cert_verification(mut self, verify: bool) -> Self {
        self.verify = verify;
        self
    }

    /// Dial `addr` for `host`; the URL, `Host` and SNI keep the name, and the port comes
    /// from the URL.
    pub fn resolve(mut self, host: impl Into<String>, addr: SocketAddr) -> Self {
        self.resolve.push((host.into(), addr));
        self
    }

    /// Send every request straight to its origin (the default).
    pub fn no_proxy(mut self) -> Self {
        self.proxy = ProxySetting::None;
        self
    }

    /// Send every request through `url` (`http`, `https`, `socks5` or `socks5h`).
    pub fn proxy(mut self, url: impl Into<String>) -> Self {
        self.proxy = ProxySetting::All(url.into());
        self
    }

    /// The proxies curl's environment variables name (`HTTP_PROXY`, `HTTPS_PROXY`,
    /// `ALL_PROXY`, `NO_PROXY`, upper or lower case), as wreq and reqwest read them by
    /// default: http, https, socks4, socks4a, socks5 and socks5h, a portless one on its
    /// scheme's port (SOCKS: 1080). A variable with another scheme or no host is
    /// ignored, as wreq 6.0.0-rc.31's reader (`proxy/matcher.rs` `parse_env_uri`)
    /// ignored it. Go's own environment rules are [`crate::providers::proxy`]'s.
    pub fn system_proxy(mut self) -> Self {
        self.proxy = ProxySetting::System;
        self
    }

    /// Send `http://` requests through `http` and `https://` requests through `https`,
    /// except to hosts `no_proxy` lists (a comma-separated list of domains, which also
    /// match their subdomains, and IP addresses or networks).
    pub fn env_proxies(mut self, http: Option<String>, https: Option<String>, no_proxy: impl Into<String>) -> Self {
        self.proxy = ProxySetting::Env {
            http,
            https,
            no_proxy: no_proxy.into(),
        };
        self
    }

    /// Speak HTTP/1.1 only: ALPN offers `http/1.1`.
    pub fn http1_only(mut self) -> Self {
        self.http1_only = true;
        self
    }

    /// Speak HTTP/2 only: ALPN offers `h2`, and plain `http://` uses HTTP/2 with prior
    /// knowledge.
    pub fn http2_only(mut self) -> Self {
        self.http2_only = true;
        self
    }

    /// The exact ALPN list (empty: no ALPN extension). HTTP/2 is used only when the
    /// server picks `h2`.
    pub fn alpn(mut self, protocols: &[&[u8]]) -> Self {
        self.alpn = Some(protocols.iter().map(|p| p.to_vec()).collect());
        self
    }

    /// TLS sessions kept for resumption (default 8, as wreq kept), in a cache only this
    /// client uses.
    pub fn tls_session_cache(mut self, sessions: usize) -> Self {
        self.session_cache = sessions;
        self
    }

    /// Idle connections kept per origin; 0 closes each connection after its response.
    pub fn pool_max_idle_per_host(mut self, max: usize) -> Self {
        self.pool_max_idle_per_host = max;
        self
    }

    /// How long an idle connection is kept (`None`: until the upstream closes it).
    pub fn pool_idle_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.pool_idle_timeout = timeout.into();
        self
    }

    /// Bounds the whole setup of each new connection with one deadline, as wreq's
    /// connect timeout did: DNS, the TCP connect, a proxy's setup (TCP, TLS, `CONNECT`
    /// or SOCKS) and the TLS handshake. Requests on an established connection are never
    /// bounded by it.
    pub fn tls_handshake_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.handshake_timeout = timeout.into();
        self
    }

    /// One deadline per request, for its response headers and its whole body.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Headers each request carries unless it sets the same name.
    pub fn default_headers(mut self, headers: HeaderMap) -> Self {
        self.default_headers = headers;
        self
    }

    /// Wraps the dial step: `layer` sees each new connection's dial, in the task that
    /// sends the request.
    pub fn connector_layer<L>(mut self, layer: L) -> Self
    where
        L: tower::Layer<BoxConnector> + Send + Sync + 'static,
        L::Service: tower::Service<Uri, Response = Conn, Error = BoxError> + Clone + Send + Sync + 'static,
        <L::Service as tower::Service<Uri>>::Future: Send + 'static,
    {
        self.layers
            .push(Arc::new(move |inner| BoxConnector::new(layer.layer(inner))));
        self
    }

    pub fn build(self) -> Result<Client> {
        let roots = self
            .roots
            .as_ref()
            .map_or_else(tls::webpki_roots, tls::CertStore::roots);
        let alpn: Vec<Vec<u8>> = match (&self.alpn, self.http1_only, self.http2_only) {
            (Some(alpn), _, _) => alpn.clone(),
            (None, true, _) => vec![b"http/1.1".to_vec()],
            (None, false, true) => vec![b"h2".to_vec()],
            (None, false, false) => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        };
        let sessions: Arc<dyn rustls::client::ClientSessionStore> =
            Arc::new(rustls::client::ClientSessionMemoryCache::new(self.session_cache));
        let config = |alpn: &[Vec<u8>]| {
            let alpn: Vec<&[u8]> = alpn.iter().map(Vec::as_slice).collect();
            let mut config = tls::client_config(roots.clone(), &alpn);
            if !self.verify {
                config
                    .dangerous()
                    .set_certificate_verifier(tls::AcceptAnyCertificate::new());
            }
            config.resumption = rustls::client::Resumption::store(sessions.clone());
            Arc::new(config)
        };
        let proxies = self.proxies()?;
        let tcp = connect::tcp(connect::Resolve::new(self.resolve));
        let proxy_tls = config(&[]);
        let dialer = |tls| Dialer {
            tcp: tcp.clone(),
            proxies: proxies.clone(),
            tls,
            proxy_tls: proxy_tls.clone(),
            handshake_timeout: self.handshake_timeout,
        };
        let layered = |mut connector: BoxConnector| {
            for layer in &self.layers {
                connector = layer(connector);
            }
            connector
        };
        let connector = layered(dialer(config(&alpn)).service());
        let upgrade_connector = layered(dialer(config(&[b"http/1.1".to_vec()])).service());
        Ok(Client {
            inner: Arc::new(Inner {
                pool: Pool::new(self.pool_max_idle_per_host, self.pool_idle_timeout),
                connector,
                upgrade_connector,
                proxies,
                h2_prior_knowledge: self.http2_only,
                timeout: self.timeout,
                default_headers: self.default_headers,
            }),
        })
    }

    fn proxies(&self) -> Result<Proxies> {
        use hyper_util::client::proxy::matcher::Matcher;
        let matcher = match &self.proxy {
            ProxySetting::None => return Ok(Proxies::Direct),
            ProxySetting::System => Matcher::from_env(),
            ProxySetting::All(url) => Matcher::builder().all(usable_proxy(url)?).build(),
            ProxySetting::Env { http, https, no_proxy } => {
                let mut builder = Matcher::builder().no(no_proxy.clone());
                if let Some(http) = http {
                    builder = builder.http(usable_proxy(http)?);
                }
                if let Some(https) = https {
                    builder = builder.https(usable_proxy(https)?);
                }
                builder.build()
            }
        };
        Ok(Proxies::Matcher(Arc::new(matcher)))
    }
}

/// A proxy URL with its scheme's port when it names none (SOCKS: 1080).
fn with_default_port(raw: &str) -> Result<String> {
    let mut url = url::Url::parse(raw).map_err(|_| Error::builder("invalid proxy URL"))?;
    if url.port().is_none() {
        let port = match url.scheme() {
            "http" => 80,
            "https" => 443,
            "socks4" | "socks4a" | "socks5" | "socks5h" => 1080,
            _ => return Err(Error::builder("unsupported proxy scheme")),
        };
        let _ = url.set_port(Some(port));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// A proxy URL the client can use, with its default port; anything the proxy matcher
/// would drop (an unknown scheme, an unparseable authority) fails the build instead of
/// turning into a direct connection.
fn usable_proxy(raw: &str) -> Result<String> {
    use hyper_util::client::proxy::matcher::Matcher;
    let url = with_default_port(raw)?;
    let probe = Uri::from_static("http://proxy-probe.invalid/");
    if Matcher::builder().all(url.clone()).build().intercept(&probe).is_none() {
        return Err(Error::builder("unusable proxy URL"));
    }
    Ok(url)
}

/// A URL the client accepts.
pub trait IntoUrl {
    /// The absolute URI, and Basic credentials from the URL's user info.
    fn into_url(self) -> Result<(Uri, Option<HeaderValue>)>;
}

impl IntoUrl for Uri {
    fn into_url(self) -> Result<(Uri, Option<HeaderValue>)> {
        match (self.scheme_str(), self.host()) {
            (Some("http" | "https" | "ws" | "wss"), Some(_)) => Ok((self, None)),
            _ => Err(Error::builder(format!("unsupported URL {self}"))),
        }
    }
}

impl IntoUrl for &Uri {
    fn into_url(self) -> Result<(Uri, Option<HeaderValue>)> {
        self.clone().into_url()
    }
}

impl IntoUrl for url::Url {
    fn into_url(mut self) -> Result<(Uri, Option<HeaderValue>)> {
        let basic = (!self.username().is_empty() || self.password().is_some()).then(|| {
            use base64::Engine as _;
            let user = percent_decode(self.username());
            let password = self.password().map(percent_decode).unwrap_or_default();
            let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            let mut value = HeaderValue::from_str(&format!("Basic {encoded}")).expect("base64 header");
            value.set_sensitive(true);
            value
        });
        let _ = self.set_username("");
        let _ = self.set_password(None);
        let uri = Uri::try_from(self.as_str()).map_err(Error::builder)?;
        Ok((uri.into_url()?.0, basic))
    }
}

impl IntoUrl for &url::Url {
    fn into_url(self) -> Result<(Uri, Option<HeaderValue>)> {
        self.clone().into_url()
    }
}

impl IntoUrl for &str {
    fn into_url(self) -> Result<(Uri, Option<HeaderValue>)> {
        url::Url::parse(self)
            .map_err(|e| Error::builder(format!("invalid URL: {e}")))?
            .into_url()
    }
}

impl IntoUrl for String {
    fn into_url(self) -> Result<(Uri, Option<HeaderValue>)> {
        self.as_str().into_url()
    }
}

impl IntoUrl for &String {
    fn into_url(self) -> Result<(Uri, Option<HeaderValue>)> {
        self.as_str().into_url()
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// Builds one request.
pub struct RequestBuilder {
    client: Client,
    request: Result<Request>,
}

impl RequestBuilder {
    fn map(mut self, f: impl FnOnce(&mut Request) -> Result<()>) -> Self {
        if let Ok(request) = &mut self.request
            && let Err(error) = f(request)
        {
            self.request = Err(error);
        }
        self
    }

    /// Appends a header value.
    pub fn header<K, V>(self, name: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        let name = HeaderName::try_from(name).map_err(|e| Error::builder(e.into()));
        let value = HeaderValue::try_from(value).map_err(|e| Error::builder(e.into()));
        self.map(|request| {
            request.headers.append(name?, value?);
            Ok(())
        })
    }

    /// Adds `headers`, replacing any value already set under the same names.
    pub fn headers(self, headers: HeaderMap) -> Self {
        self.map(|request| {
            let mut last = None;
            for (name, value) in headers {
                if let Some(name) = name {
                    request.headers.remove(&name);
                    last = Some(name);
                }
                if let Some(name) = &last {
                    request.headers.append(name, value);
                }
            }
            Ok(())
        })
    }

    pub fn bearer_auth(self, token: impl std::fmt::Display) -> Self {
        let value = HeaderValue::try_from(format!("Bearer {token}")).map(|mut v| {
            v.set_sensitive(true);
            v
        });
        self.map(|request| {
            request
                .headers
                .insert(http::header::AUTHORIZATION, value.map_err(Error::builder)?);
            Ok(())
        })
    }

    pub fn basic_auth(self, user: impl std::fmt::Display, password: Option<impl std::fmt::Display>) -> Self {
        use base64::Engine as _;
        let plain = match password {
            Some(password) => format!("{user}:{password}"),
            None => format!("{user}:"),
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(plain);
        self.header(http::header::AUTHORIZATION, format!("Basic {encoded}"))
    }

    pub fn body(self, body: impl Into<Body>) -> Self {
        let body = body.into();
        self.map(|request| {
            request.body = body;
            Ok(())
        })
    }

    /// A JSON body, with `Content-Type: application/json` unless one is set.
    pub fn json<T: serde::Serialize + ?Sized>(self, value: &T) -> Self {
        let encoded = serde_json::to_vec(value).map_err(Error::builder);
        self.map(|request| {
            request.body = Body::from(encoded?);
            if !request.headers.contains_key(http::header::CONTENT_TYPE) {
                request
                    .headers
                    .insert(http::header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            }
            Ok(())
        })
    }

    /// Appends `pairs` to the URL's query, form-encoded.
    pub fn query<K: AsRef<str>, V: AsRef<str>>(self, pairs: &[(K, V)]) -> Self {
        let encoded: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
            .collect();
        self.map(|request| {
            let mut url = url::Url::parse(&request.uri.to_string()).map_err(Error::builder)?;
            url.query_pairs_mut().extend_pairs(encoded);
            request.uri = Uri::try_from(url.as_str()).map_err(Error::builder)?;
            Ok(())
        })
    }

    /// This request's deadline, replacing the client's.
    pub fn timeout(self, timeout: Duration) -> Self {
        self.map(|request| {
            request.timeout = Some(timeout);
            Ok(())
        })
    }

    /// The HTTP/1.1 wire order and spelling of these header names: listed names go
    /// first in this order ([`ordered`]) and are written exactly as given here, mixed
    /// case included (case.rs). A name listed twice in two spellings gives its first
    /// value the first spelling and later ones the second. HTTP/2 names stay lowercase.
    pub fn header_order<S: AsRef<str>>(self, names: &[S]) -> Self {
        let order: Vec<HeaderName> = names
            .iter()
            .filter_map(|n| HeaderName::from_bytes(n.as_ref().as_bytes()).ok())
            .collect();
        let spellings = case::Names::new(names);
        self.map(|request| {
            request.order = Some(order);
            request.names = spellings;
            Ok(())
        })
    }

    pub(crate) fn upgrade(self) -> Self {
        self.map(|request| {
            request.upgrade = true;
            Ok(())
        })
    }

    pub(crate) fn map_uri(self, f: impl FnOnce(&Uri) -> Result<Uri>) -> Self {
        self.map(|request| {
            request.uri = f(&request.uri)?;
            Ok(())
        })
    }

    pub(crate) fn has_header(&self, name: &HeaderName) -> bool {
        self.request.as_ref().is_ok_and(|r| r.headers.contains_key(name))
    }

    /// Sends the request. The returned future is boxed, so the callers' futures stay
    /// small (the exchange holds a whole connection setup).
    pub fn send(self) -> Pending {
        Box::pin(async move {
            let request = self.request?;
            if !matches!(request.uri.scheme_str(), Some("http" | "https")) {
                return Err(Error::builder(format!("unsupported URL scheme in {}", request.uri)));
            }
            self.client.execute(request).await
        })
    }
}

/// A response; its body is read once, within the request's deadline.
pub struct Response {
    status: StatusCode,
    version: Version,
    headers: HeaderMap,
    extensions: http::Extensions,
    url: Option<String>,
    body: Body,
    deadline: Option<tokio::time::Instant>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("version", &self.version)
            .field("headers", &self.headers)
            .finish()
    }
}

impl<T: Into<Body>> From<http::Response<T>> for Response {
    fn from(response: http::Response<T>) -> Self {
        let (parts, body) = response.into_parts();
        Self {
            status: parts.status,
            version: parts.version,
            headers: parts.headers,
            extensions: parts.extensions,
            url: None,
            body: body.into(),
            deadline: None,
        }
    }
}

impl Response {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn version(&self) -> Version {
        self.version
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    pub fn content_length(&self) -> Option<u64> {
        http_body::Body::size_hint(&self.body).exact()
    }

    /// The body as a stream of chunks.
    pub fn bytes_stream(self) -> BodyStream {
        BodyStream {
            body: self.body,
            deadline: self.deadline.map(|d| Box::pin(tokio::time::sleep_until(d))),
            done: false,
        }
    }

    /// The next chunk of the body; `None` at its end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        let body = std::mem::take(&mut self.body);
        let mut stream = BodyStream {
            body,
            deadline: self.deadline.map(|d| Box::pin(tokio::time::sleep_until(d))),
            done: false,
        };
        let next = futures_util::StreamExt::next(&mut stream).await;
        self.body = stream.body;
        next.transpose()
    }

    pub async fn bytes(self) -> Result<Bytes> {
        use futures_util::StreamExt;
        let mut stream = self.bytes_stream();
        let mut out = bytes::BytesMut::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out.freeze())
    }

    /// The body as text; invalid UTF-8 is replaced.
    pub async fn text(self) -> Result<String> {
        let bytes = self.bytes().await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub async fn json<T: serde::de::DeserializeOwned>(self) -> Result<T> {
        let bytes = self.bytes().await?;
        serde_json::from_slice(&bytes).map_err(Error::decode)
    }

    /// The connection after a `101 Switching Protocols` answer.
    pub async fn upgrade(self) -> Result<Upgraded> {
        let mut response = http::Response::new(());
        *response.status_mut() = self.status;
        *response.extensions_mut() = self.extensions;
        hyper::upgrade::on(&mut response)
            .await
            .map(TokioIo::new)
            .map_err(Error::upgrade)
    }
}

/// A response body's chunks; the request's deadline ends it with a timeout error.
pub struct BodyStream {
    body: Body,
    deadline: Option<Pin<Box<tokio::time::Sleep>>>,
    done: bool,
}

impl Stream for BodyStream {
    type Item = Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.done {
            return Poll::Ready(None);
        }
        loop {
            match Pin::new(&mut this.body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Poll::Ready(Some(Ok(data)));
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(Error::body(error))));
                }
                Poll::Ready(None) => {
                    this.done = true;
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    if let Some(deadline) = &mut this.deadline
                        && deadline.as_mut().poll(cx).is_ready()
                    {
                        this.done = true;
                        return Poll::Ready(Some(Err(Error::timeout())));
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}

use http_body::Body as _;
use std::future::Future as _;

#[cfg(test)]
mod tests;
