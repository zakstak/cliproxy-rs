//! The API listener (Go internal/api/server.go `Start`): plain HTTP, or HTTPS when
//! `server.tls.enable` is set, with `server.tls.cert` and `server.tls.key` loaded once at
//! startup.
//!
//! By default shutdown closes the server at once, as Go's `Server.Stop` does with
//! `http.Server.Close` ("without graceful draining"): the caller drops the serve
//! future. With `server.shutdown-timeout` (Go 73b86c7f, [`shutdown_timeout`]) the caller
//! drains the listener's [`Drain`] instead: running work may finish within that budget,
//! and whatever is left is then closed.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use crate::config::Config;
use axum::Router;
use socket2::{Domain, Socket, Type};
use tokio::net::{TcpListener, TcpStream};

/// Binds like Go's `net.Listen("tcp", host:port)`. An empty host is one dual-stack socket
/// on `[::]` with `IPV6_V6ONLY` cleared, falling back to `0.0.0.0` only when the host has
/// no usable IPv6. Other errors, such as the port being in use, are returned.
pub fn bind(host: &str, port: u16) -> io::Result<std::net::TcpListener> {
    if !host.is_empty() {
        let listener = std::net::TcpListener::bind((host, port))?;
        listener.set_nonblocking(true)?;
        return Ok(listener);
    }
    match listen(Domain::IPV6, SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)), true) {
        Err(e) if no_ipv6(&e) => listen(Domain::IPV4, SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)), false),
        other => other,
    }
}

/// The host has no usable IPv6: the address family is unsupported or `::` cannot be
/// assigned.
fn no_ipv6(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::AddrNotAvailable || e.raw_os_error() == Some(libc::EAFNOSUPPORT)
}

fn listen(domain: Domain, addr: SocketAddr, dual_stack: bool) -> io::Result<std::net::TcpListener> {
    let socket = Socket::new(domain, Type::STREAM, None)?;
    if dual_stack {
        socket.set_only_v6(false)?;
    }
    // Go sets SO_REUSEADDR (net/sockopt_posix.go).
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// ALPN protocols in Go's order (`NextProtos: {"h2", "http/1.1"}`); the server's
/// preference wins, as in Go's `negotiateALPN` and rustls.
const ALPN: [&[u8]; 2] = [b"h2", b"http/1.1"];

/// The listener's TLS server: rustls on ring, TLS 1.2 and 1.3.
pub type TlsAcceptor = tokio_rustls::TlsAcceptor;

/// Go `muxSniffDeadline`: a connection must finish its handshake and send its first
/// byte within this. Go v8.0.67 (477605dc) also uses it as the HTTP server's
/// `ReadHeaderTimeout` and as the read deadline of a Redis connection until `AUTH`
/// succeeds; see [`serve_with_resp`].
const HANDSHAKE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// The configured TLS settings (`server.tls`, legacy `tls`).
fn tls_settings(cfg: &Config) -> (bool, String, String) {
    let tls = cfg.document.get("server").and_then(|s| s.get("tls"));
    let get = |k: &str| tls.and_then(|t| t.get(k));
    let text = |k: &str| {
        get(k)
            .and_then(serde_yaml_ng::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let enable = get("enable").and_then(serde_yaml_ng::Value::as_bool).unwrap_or(false);
    (enable, text("cert"), text("key"))
}

/// `server.shutdown-timeout` (legacy top-level `shutdown-timeout`, Go 73b86c7f): how
/// long a standalone shutdown lets running work finish, in whole seconds. `None` (`0`,
/// a negative value or no setting, the default) closes at once.
pub fn shutdown_timeout(cfg: &Config) -> Option<std::time::Duration> {
    let seconds = cfg
        .document
        .get("server")
        .and_then(|s| s.get("shutdown-timeout"))
        .and_then(serde_yaml_ng::Value::as_i64)?;
    u64::try_from(seconds)
        .ok()
        .filter(|s| *s > 0)
        .map(std::time::Duration::from_secs)
}

/// How long a forced close waits for handlers to finish their own bounded cleanup: a
/// Responses WebSocket sends its close frame and flushes, each within one second, and
/// writes its request-log timeline.
const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The work one listener serves, for shutdown (Go `http.Server.Shutdown`, then
/// `Close`): its HTTP connections, the HTTP/2 streams they run, and every upgraded
/// socket whose handler holds the drain ([`Drain::hold`]). A connection task ends only
/// once hyper wrote its last response and flushed it to the socket, so waiting for the
/// tasks waits for delivery, not for a count of requests.
///
/// The listener puts a clone in each request's extensions. A RESP client is not part
/// of it: it ends with the process, as before.
#[derive(Clone, Default)]
pub struct Drain {
    /// Shutdown started draining: accept nothing, start no new request, close what is
    /// idle.
    draining: Arc<crate::execution::DrainAdmission>,
    /// The budget ran out: close what is still open.
    closing: tokio_util::sync::CancellationToken,
    tasks: tokio_util::task::TaskTracker,
    /// When a forced close stops waiting: set by the first [`Drain::close`], so a later
    /// call waits for the same moment.
    closed_by: Arc<std::sync::OnceLock<tokio::time::Instant>>,
}

/// How a [`Drain::drain`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drained {
    /// Everything finished within the budget.
    Finished,
    /// The budget ran out with `open` connections, streams or sockets still running;
    /// they were closed.
    Closed { open: usize },
}

impl Drain {
    /// Stops accepting connections and lets running work finish within `budget`:
    /// each HTTP/1.1 connection closes after its running request (an idle one at once),
    /// each HTTP/2 connection sends GOAWAY and closes after its open streams, a
    /// connection still in its TLS handshake or first-byte check closes, and each
    /// upgraded socket closes once its handler has nothing running. Whatever is still
    /// open when the budget runs out is closed ([`Drain::close`]).
    pub async fn drain(&self, budget: std::time::Duration) -> Drained {
        self.draining.start();
        self.tasks.close();
        if tokio::time::timeout(budget, self.tasks.wait()).await.is_ok() {
            return Drained::Finished;
        }
        let open = self.tasks.len();
        self.close().await;
        Drained::Closed { open }
    }

    /// Closes everything at once: connections and HTTP/2 streams drop mid-request, which
    /// cancels their work as a client that left does, and each upgraded socket's handler
    /// cancels its turn and closes. Waits at most [`CLOSE_GRACE`] for those handlers.
    pub async fn close(&self) {
        let deadline = *self.closed_by.get_or_init(|| tokio::time::Instant::now() + CLOSE_GRACE);
        self.draining.start();
        self.closing.cancel();
        self.tasks.close();
        let _ = tokio::time::timeout_at(deadline, self.tasks.wait()).await;
    }

    /// Keeps [`Drain::drain`] waiting until the returned token drops. An upgraded
    /// socket's handler takes it while its HTTP connection still runs, so the drain
    /// never sees a gap between the two.
    pub(crate) fn hold(&self) -> tokio_util::task::task_tracker::TaskTrackerToken {
        self.tasks.token()
    }

    /// The drain shared with executors that admit more work on an open connection.
    pub(crate) fn admission(&self) -> Arc<crate::execution::DrainAdmission> {
        self.draining.clone()
    }

    /// Resolves once draining starts.
    pub(crate) async fn draining(&self) {
        self.draining.draining().await;
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining.is_draining()
    }

    /// Resolves once the drain's budget ran out and everything must close now.
    pub(crate) async fn closing(&self) {
        self.closing.cancelled().await;
    }
}

/// Runs the HTTP/2 streams of a connection as [`Drain`] tasks, so a drain waits for each
/// stream's handler and response and a forced close drops them.
#[derive(Clone)]
struct Streams(Drain);

impl<F> hyper::rt::Executor<F> for Streams
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, stream: F) {
        let closing = self.0.closing.clone();
        self.0.tasks.spawn(closing.run_until_cancelled_owned(stream));
    }
}

/// Go's TLS setup in `Server.Start`: `None` when `server.tls.enable` is off; an error,
/// worded as Go's, when the certificate or key path is empty or the pair does not load.
/// The key is PEM PKCS#8, PKCS#1 RSA or SEC1 EC: RSA, ECDSA P-256, P-384 or P-521
/// ([`crate::net::tls::certified_key`]), or Ed25519.
// ponytail: load failures carry rustls's reason, not Go's `tls.LoadX509KeyPair`
// text; the "failed to start HTTPS server: " prefix and the startup abort match.
pub fn tls_acceptor(cfg: &Config) -> anyhow::Result<Option<TlsAcceptor>> {
    let (enable, cert, key) = tls_settings(cfg);
    if !enable {
        return Ok(None);
    }
    if cert.is_empty() || key.is_empty() {
        anyhow::bail!("failed to start HTTPS server: tls.cert or tls.key is empty");
    }
    let fail = |e: &dyn std::fmt::Display| anyhow::anyhow!("failed to start HTTPS server: {e}");
    let read = |path: &str| std::fs::read(path).map_err(|e| fail(&format!("open {path}: {e}")));
    // Read first so a missing file reports the path, as Go's os.ReadFile error does.
    let chain = crate::net::tls::pem_certificates(&read(&cert)?).map_err(|e| fail(&e))?;
    if chain.is_empty() {
        return Err(fail(&"tls: failed to find any PEM data in certificate input"));
    }
    let key = crate::net::tls::pem_private_key(&read(&key)?).map_err(|e| fail(&e))?;
    let certified = crate::net::tls::certified_key(chain, key).map_err(|e| match e {
        rustls::Error::InconsistentKeys(_) => fail(&"tls: private key does not match public key"),
        other => fail(&other),
    })?;
    let mut config = rustls::ServerConfig::builder_with_provider(crate::net::tls::provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| fail(&e))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(certified)));
    // Go `negotiateALPN`: a client offering ALPN without a common protocol fails the
    // handshake with no_application_protocol; one offering none gets no protocol.
    config.alpn_protocols = ALPN.iter().map(|p| p.to_vec()).collect();
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

/// Serves `app` on `listener` with the peer address as connect info, over TLS when
/// `tls` is set. Returns only if accepting fails for good; drop the future to stop.
/// RESP connections are closed, as Go does while management is disabled; see
/// [`serve_with_resp`].
pub async fn serve(listener: TcpListener, app: Router, tls: Option<TlsAcceptor>) -> std::io::Result<()> {
    serve_with_resp(listener, app, tls, None, Drain::default()).await
}

/// [`serve`] with Go's protocol routing (protocol_multiplexer.go `routeMuxConnection`):
/// a TLS connection that negotiated `h2` goes to the HTTP/2 server and one that
/// negotiated `http/1.1` to the HTTP/1.1 server. Any other connection, plain or TLS
/// without ALPN, is sniffed: a RESP type prefix goes to the Redis protocol
/// (`management`'s usage queue, closed without it), anything else to HTTP/1.1, which
/// never speaks h2c. A connection must finish its handshake and send its first byte
/// within Go's 10 s sniff deadline.
///
/// No client can hold a connection open without authenticating (Go v8.0.67 477605dc,
/// GHSA-j4xx-x47j-7h54): an HTTP/1.1 request head must arrive within the same 10 s,
/// an unauthenticated Redis client must finish its commands within 10 s, and request
/// capture never reads a body before client authentication admits the request
/// ([`crate::gateway::request_logging`]). hyper closes the connection after answering a request
/// whose body was not read whole.
///
/// Every connection it serves belongs to `drain`. Once [`Drain::drain`] starts, the
/// listener accepts nothing more and this returns, closing the listening socket.
pub async fn serve_with_resp(
    listener: TcpListener,
    app: Router,
    tls: Option<TlsAcceptor>,
    management: Option<Arc<crate::gateway::management::Management>>,
    drain: Drain,
) -> std::io::Result<()> {
    accept(listener, app, tls, management, HANDSHAKE_DEADLINE, drain).await
}

/// [`serve_with_resp`] with `limit` in place of [`HANDSHAKE_DEADLINE`], so tests can
/// observe it.
async fn accept(
    listener: TcpListener,
    app: Router,
    tls: Option<TlsAcceptor>,
    management: Option<Arc<crate::gateway::management::Management>>,
    limit: std::time::Duration,
    drain: Drain,
) -> std::io::Result<()> {
    loop {
        let accepted = tokio::select! {
            biased;
            () = drain.draining() => return Ok(()),
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(conn) => conn,
            // As axum's serve loop: connection errors are the peer's problem; anything
            // else (EMFILE) backs off.
            Err(e) if is_connection_error(&e) => continue,
            Err(e) => {
                tracing::error!("accept error: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        go_socket_defaults(&stream);
        let (app, management, tls) = (app.clone(), management.clone(), tls.clone());
        let deadline = tokio::time::Instant::now() + limit;
        let connection = drain.clone();
        // Until it is served, a connection closes as soon as a drain starts.
        let serving = async move {
            let drain = connection;
            let Some(acceptor) = tls else {
                let mut first = [0u8; 1];
                let peek = tokio::time::timeout_at(deadline, stream.peek(&mut first));
                match drain.draining.run_until_draining(peek).await {
                    Some(Ok(Ok(n))) if n > 0 => {}
                    _ => return,
                }
                if crate::gateway::resp::is_resp_prefix(first[0]) {
                    // A RESP client is not drained: it ends with the process, as before.
                    if let Some(management) = management {
                        tokio::spawn(crate::gateway::resp::serve(stream, peer, management, limit));
                    }
                    return;
                }
                return serve_connection(stream, peer, app, false, false, limit, drain).await;
            };
            let handshake = handshake(&acceptor, stream, peer, deadline);
            let Some(Some(mut tls)) = drain.draining.run_until_draining(handshake).await else {
                return;
            };
            match tls.get_ref().1.alpn_protocol() {
                Some(b"h2") => return serve_connection(tls, peer, app, true, true, limit, drain).await,
                Some(b"http/1.1") => return serve_connection(tls, peer, app, false, true, limit, drain).await,
                _ => {}
            }
            let read = tokio::time::timeout_at(deadline, tokio::io::AsyncReadExt::read_u8(&mut tls));
            let first = match drain.draining.run_until_draining(read).await {
                Some(Ok(Ok(byte))) => byte,
                _ => return,
            };
            let io = Prefixed {
                first: Some(first),
                inner: tls,
            };
            if crate::gateway::resp::is_resp_prefix(first) {
                if let Some(management) = management {
                    tokio::spawn(crate::gateway::resp::serve(io, peer, management, limit));
                }
                return;
            }
            serve_connection(io, peer, app, false, true, limit, drain).await;
        };
        drain
            .tasks
            .spawn(drain.closing.clone().run_until_cancelled_owned(serving));
    }
}

/// A stream whose first byte was already read for sniffing (Go `bufferedConn`).
struct Prefixed<I> {
    first: Option<u8>,
    inner: I,
}

impl<I: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Prefixed<I> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() > 0
            && let Some(byte) = this.first.take()
        {
            buf.put_slice(&[byte]);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<I: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Prefixed<I> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

fn is_connection_error(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
    matches!(e.kind(), ConnectionRefused | ConnectionAborted | ConnectionReset)
}

/// Go's accepted TCP connections: `TCP_NODELAY` and keep-alive probes after 15 s idle,
/// every 15 s, 9 times (net `newTCPConn`, `defaultTCPKeepAlive*`).
fn go_socket_defaults(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let interval = std::time::Duration::from_secs(15);
    let keepalive = socket2::TcpKeepalive::new().with_time(interval).with_interval(interval);
    let keepalive = keepalive.with_retries(9);
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

/// Marks a request that arrived over TLS on this listener (the dashboard's cookies
/// carry `Secure` then).
#[derive(Clone, Copy, Debug)]
pub struct Tls;

/// The TLS handshake within Go's sniff deadline; failures close the connection.
async fn handshake(
    acceptor: &TlsAcceptor,
    stream: TcpStream,
    peer: SocketAddr,
    deadline: tokio::time::Instant,
) -> Option<tokio_rustls::server::TlsStream<TcpStream>> {
    match tokio::time::timeout_at(deadline, acceptor.accept(stream)).await {
        Ok(Ok(tls)) => Some(tls),
        Ok(Err(e)) => {
            tracing::debug!(%peer, "TLS handshake error: {e}");
            None
        }
        Err(_) => {
            tracing::debug!(%peer, "TLS handshake timed out");
            None
        }
    }
}

/// Serves one connection as HTTP/2 or HTTP/1.1 (with upgrades, for WebSockets). The
/// HTTP/2 server keeps Go's defaults where they are visible to clients: 250 concurrent
/// streams and no extended CONNECT (x/net http2 `defaultMaxStreams`,
/// `disableExtendedConnectProtocol`).
///
/// HTTP/1.1 request heads must arrive within `head_limit` (Go v8.0.67
/// `ReadHeaderTimeout`). hyper starts that clock whenever the connection waits for a
/// request, including between keep-alive requests, so an idle keep-alive connection is
/// closed after it too. The clock never runs while a request body is read or a
/// response is written.
///
/// Once `drain` starts draining, the connection takes no new request and closes after
/// the running ones (hyper `graceful_shutdown`): hyper resolves it only once the last
/// response was written and flushed to the socket.
// ponytail: other HTTP/2 settings (window sizes, frame and header-list limits) are
// hyper's defaults, not Go's, and HTTP/2 has no request-head or idle deadline. Add
// hyper's HTTP/2 keep-alive or a stream-open deadline if h2 clients need bounding.
async fn serve_connection<I>(
    io: I,
    peer: SocketAddr,
    app: Router,
    h2: bool,
    secure: bool,
    head_limit: std::time::Duration,
    drain: Drain,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // Whether a request arrived; see the HTTP/2 drain below.
    let requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let service = hyper::service::service_fn({
        let (requested, drain) = (requested.clone(), drain.clone());
        move |mut req: hyper::Request<hyper::body::Incoming>| {
            requested.store(true, std::sync::atomic::Ordering::Relaxed);
            // An HTTP/1.1 request hyper read in the same poll in which the drain started
            // (a pipelined one): the connection closes after this answer, and the client
            // sends the request again elsewhere, as Go's Shutdown reads no further
            // request. HTTP/2 tells its client which streams it took (GOAWAY).
            let refused = !h2 && drain.is_draining();
            req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
            req.extensions_mut().insert(drain.clone());
            if secure {
                req.extensions_mut().insert(Tls);
            }
            let mut app = app.clone();
            async move {
                if refused {
                    return Ok(refused_while_draining());
                }
                tower_service::Service::call(&mut app, req.map(axum::body::Body::new)).await
            }
        }
    });
    let io = hyper_util::rt::TokioIo::new(io);
    let result = if h2 {
        let conn = hyper::server::conn::http2::Builder::new(Streams(drain.clone()))
            .max_concurrent_streams(250)
            .serve_connection(io, service);
        tokio::pin!(conn);
        tokio::select! {
            // Before the connection reads another request.
            biased;
            () = drain.draining() => {
                // hyper completes the HTTP/2 handshake before it closes gracefully, and
                // the handshake has no deadline: a connection that never sent a request
                // closes now, as Go's Shutdown closes an idle one.
                if requested.load(std::sync::atomic::Ordering::Relaxed) {
                    conn.as_mut().graceful_shutdown();
                    conn.await
                } else {
                    Ok(())
                }
            }
            result = conn.as_mut() => result,
        }
    } else {
        let conn = hyper::server::conn::http1::Builder::new()
            .timer(hyper_util::rt::TokioTimer::new())
            .header_read_timeout(head_limit)
            .serve_connection(io, service)
            .with_upgrades();
        tokio::pin!(conn);
        tokio::select! {
            // Before the connection reads another request.
            biased;
            () = drain.draining() => {
                conn.as_mut().graceful_shutdown();
                conn.await
            }
            result = conn.as_mut() => result,
        }
    };
    if let Err(e) = result {
        tracing::trace!(%peer, "connection error: {e}");
    }
}

/// The answer to an HTTP/1.1 request that arrived after draining started: `503` with
/// `Connection: close`, before any handler runs.
fn refused_while_draining() -> axum::response::Response {
    let mut response = axum::response::Response::new(axum::body::Body::from("server shutting down\n"));
    *response.status_mut() = axum::http::StatusCode::SERVICE_UNAVAILABLE;
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CONNECTION,
        axum::http::HeaderValue::from_static("close"),
    );
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

#[cfg(test)]
#[path = "listener_tests.rs"]
mod bounds_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_missing_ipv6_falls_back_to_ipv4() {
        assert!(no_ipv6(&io::Error::from_raw_os_error(libc::EAFNOSUPPORT)));
        assert!(no_ipv6(&io::Error::from_raw_os_error(libc::EADDRNOTAVAIL)));
        assert!(!no_ipv6(&io::Error::from_raw_os_error(libc::EADDRINUSE)));
        assert!(!no_ipv6(&io::Error::from_raw_os_error(libc::EACCES)));
    }

    fn cfg(yaml: &str) -> Config {
        Config::parse(yaml).unwrap()
    }

    fn error(yaml: &str) -> String {
        match tls_acceptor(&cfg(yaml)) {
            Ok(_) => panic!("expected an error for {yaml}"),
            Err(e) => e.to_string(),
        }
    }

    /// A throwaway self-signed P-256 certificate for 127.0.0.1, written as PEM files.
    fn self_signed(dir: &std::path::Path) -> (String, String) {
        let (cert_pem, key_pem) = crate::net::tls::testing::self_signed(&["127.0.0.1"]);
        let (cert, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, cert_pem).unwrap();
        std::fs::write(&key_path, key_pem).unwrap();
        (cert.display().to_string(), key_path.display().to_string())
    }

    /// A TLS client handshake to `addr` that trusts any certificate and offers `alpn`.
    async fn insecure_handshake(
        addr: SocketAddr,
        alpn: &[&[u8]],
    ) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let connector = crate::net::tls::testing::insecure_connector(alpn);
        let tcp = TcpStream::connect(addr).await.unwrap();
        connector
            .connect(crate::net::tls::server_name("127.0.0.1").unwrap(), tcp)
            .await
    }

    #[test]
    // Product policy: Listener tests verify enabled TLS configuration and actual accepted-socket keepalive settings used by long-running client streams.
    fn tls_configuration_requires_both_certificate_and_key() {
        assert!(tls_acceptor(&cfg("{}\n")).unwrap().is_none());
        assert!(
            tls_acceptor(&cfg("server: {tls: {enable: false, cert: x, key: y}}\n"))
                .unwrap()
                .is_none()
        );
        let err = error("server: {tls: {enable: true, cert: ' ', key: k.pem}}\n");
        assert_eq!(err, "failed to start HTTPS server: tls.cert or tls.key is empty");
        // Legacy top-level `tls` maps to server.tls.
        let err = error("tls: {enable: true, cert: /nonexistent/c.pem, key: /nonexistent/k.pem}\n");
        assert!(
            err.starts_with("failed to start HTTPS server: open /nonexistent/c.pem"),
            "{err}"
        );
        let dir = std::env::temp_dir().join(format!("cpa-tls-mismatch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, _) = self_signed(&dir);
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let (_, key) = self_signed(&other);
        let err = error(&format!(
            "server: {{tls: {{enable: true, cert: {cert}, key: {key}}}}}\n"
        ));
        assert!(err.starts_with("failed to start HTTPS server: "), "{err}");
    }

    /// The route every listener test serves: the protocol version the server saw and the
    /// peer address from connect info.
    fn app() -> Router {
        Router::new().route(
            "/peer",
            axum::routing::get(
                |axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
                 req: axum::extract::Request| async move { format!("{:?} {}", req.version(), peer.ip()) },
            ),
        )
    }

    /// Sends the HTTP/2 client preface and returns what came back before the connection
    /// closed or went quiet.
    async fn h2_preface<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(mut io: S) -> Vec<u8> {
        io.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await.unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), io.read_to_end(&mut buf)).await;
        buf
    }

    /// An HTTP/2 SETTINGS frame header (type 4) starts the server's h2 preface.
    fn is_h2_settings(reply: &[u8]) -> bool {
        reply.len() >= 9 && reply[3] == 4
    }

    /// One DER element: `tag`, its definite length, `content`.
    fn der(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else {
            let bytes: Vec<u8> = len.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
            out.push(0x80 | bytes.len() as u8);
            out.extend_from_slice(&bytes);
        }
        out.extend_from_slice(content);
        out
    }

    fn pem(label: &str, der: &[u8]) -> String {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(der);
        let lines: Vec<&str> = encoded
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
    }

    /// A self-signed ECDSA P-521 certificate for `127.0.0.1` (rcgen cannot make one on
    /// ring), and its key: (certificate PEM, PKCS#8 key PEM, SEC1 key PEM, key).
    fn p521_certificate() -> (String, String, String, p521::SecretKey) {
        use p521::ecdsa::signature::Signer as _;
        use p521::pkcs8::{EncodePrivateKey, EncodePublicKey};
        let secret = p521::SecretKey::random(&mut p521::elliptic_curve::rand_core::OsRng);
        let spki = secret.public_key().to_public_key_der().unwrap();
        // ecdsa-with-SHA512, and the name CN=127.0.0.1.
        let algorithm = der(0x30, &der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04]));
        let cn = [der(0x06, &[0x55, 0x04, 0x03]), der(0x0c, b"127.0.0.1")].concat();
        let name = der(0x30, &der(0x31, &der(0x30, &cn)));
        let validity = der(
            0x30,
            &[der(0x17, b"250101000000Z"), der(0x17, b"491231235959Z")].concat(),
        );
        // subjectAltName: IP 127.0.0.1.
        let san = der(0x30, &der(0x87, &[127, 0, 0, 1]));
        let extension = der(0x30, &[der(0x06, &[0x55, 0x1d, 0x11]), der(0x04, &san)].concat());
        let tbs = der(
            0x30,
            &[
                der(0xa0, &der(0x02, &[2])),
                der(0x02, &[0x2a]),
                algorithm.clone(),
                name.clone(),
                validity,
                name,
                spki.as_bytes().to_vec(),
                der(0xa3, &der(0x30, &extension)),
            ]
            .concat(),
        );
        let signing = p521::ecdsa::SigningKey::from_bytes(&secret.to_bytes()).unwrap();
        let signature: p521::ecdsa::Signature = signing.sign(&tbs);
        let signature = signature.to_der();
        let bits = [&[0u8][..], signature.as_bytes()].concat();
        let certificate = der(0x30, &[tbs, algorithm, der(0x03, &bits)].concat());
        let pkcs8 = secret.to_pkcs8_pem(p521::pkcs8::LineEnding::LF).unwrap().to_string();
        let sec1 = secret.to_sec1_pem(p521::pkcs8::LineEnding::LF).unwrap().to_string();
        (pem("CERTIFICATE", &certificate), pkcs8, sec1, secret)
    }

    /// Checks handshake signatures for ECDSA P-521 only (rustls's ring provider has no
    /// P-521), and trusts any certificate.
    #[derive(Debug)]
    struct P521Only;

    impl P521Only {
        fn verify(
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            use p521::ecdsa::signature::Verifier as _;
            let bad = || rustls::Error::General("bad P-521 signature".into());
            if dss.scheme != rustls::SignatureScheme::ECDSA_NISTP521_SHA512 {
                return Err(bad());
            }
            let (_, parsed) = x509_parser::parse_x509_certificate(cert).map_err(|_| bad())?;
            let point = &parsed.public_key().subject_public_key.data;
            let key = p521::ecdsa::VerifyingKey::from_sec1_bytes(point).map_err(|_| bad())?;
            let signature = p521::ecdsa::Signature::from_der(dss.signature()).map_err(|_| bad())?;
            key.verify(message, &signature).map_err(|_| bad())?;
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
    }

    impl rustls::client::danger::ServerCertVerifier for P521Only {
        fn verify_server_cert(
            &self,
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &[rustls::pki_types::CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Self::verify(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Self::verify(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            vec![rustls::SignatureScheme::ECDSA_NISTP521_SHA512]
        }
    }

    /// An existing ECDSA P-521 `server.tls.key`, PKCS#8 or SEC1, starts the listener,
    /// which then completes TLS 1.2 and 1.3 handshakes signed with it; a P-521 key that
    /// is not the certificate's is refused at startup.
    #[tokio::test]
    async fn serves_https_with_an_ecdsa_p521_key() {
        let dir = std::env::temp_dir().join(format!("cpa-tls-p521-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, pkcs8, sec1, _) = p521_certificate();
        let cert_path = dir.join("cert.pem");
        std::fs::write(&cert_path, cert).unwrap();
        for (form, key) in [("pkcs8", pkcs8), ("sec1", sec1)] {
            let key_path = dir.join(format!("{form}.pem"));
            std::fs::write(&key_path, key).unwrap();
            let acceptor = tls_acceptor(&cfg(&format!(
                "server: {{tls: {{enable: true, cert: {}, key: {}}}}}\n",
                cert_path.display(),
                key_path.display()
            )))
            .unwrap_or_else(|e| panic!("{form}: {e}"))
            .unwrap();
            let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = tcp.local_addr().unwrap();
            tokio::spawn(serve(tcp, app(), Some(acceptor)));
            for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
                let config = rustls::ClientConfig::builder_with_provider(crate::net::tls::provider())
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(P521Only))
                    .with_no_client_auth();
                let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
                let tcp = TcpStream::connect(addr).await.unwrap();
                let mut tls = connector
                    .connect(crate::net::tls::server_name("127.0.0.1").unwrap(), tcp)
                    .await
                    .unwrap_or_else(|e| panic!("{form} {version:?}: {e}"));
                tls.write_all(b"GET /peer HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                let mut reply = String::new();
                tls.read_to_string(&mut reply).await.unwrap();
                assert!(reply.starts_with("HTTP/1.1 200 OK"), "{form} {version:?}: {reply}");
            }
        }
        let (_, other, _, _) = p521_certificate();
        let other_path = dir.join("other.pem");
        std::fs::write(&other_path, other).unwrap();
        let err = error(&format!(
            "server: {{tls: {{enable: true, cert: {}, key: {}}}}}\n",
            cert_path.display(),
            other_path.display()
        ));
        assert_eq!(
            err,
            "failed to start HTTPS server: tls: private key does not match public key"
        );
    }

    /// HTTPS end to end with a locally generated certificate, against Go's
    /// `NextProtos: {"h2", "http/1.1"}` and `negotiateALPN`: the server's preference
    /// wins, `h2` is served as HTTP/2, `http/1.1` and no ALPN as HTTP/1.1, a client
    /// without a common protocol fails the handshake, and handlers see the peer address.
    #[tokio::test]
    async fn serves_https_h2_and_http1_by_alpn() {
        let dir = std::env::temp_dir().join(format!("cpa-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = self_signed(&dir);
        let acceptor = tls_acceptor(&cfg(&format!(
            "server: {{tls: {{enable: true, cert: {cert}, key: {key}}}}}\n"
        )))
        .unwrap()
        .unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        tokio::spawn(serve(tcp, app(), Some(acceptor)));

        let handshake = |alpn: Option<&'static [&'static [u8]]>| insecure_handshake(addr, alpn.unwrap_or_default());
        let selected =
            |tls: &tokio_rustls::client::TlsStream<TcpStream>| tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        // Server preference, whatever the client's order.
        let both = handshake(Some(&[b"http/1.1", b"h2"])).await.unwrap();
        assert_eq!(selected(&both), Some(b"h2".to_vec()));
        // No common protocol: Go sends no_application_protocol and fails the handshake.
        assert!(handshake(Some(&[b"spdy/3"])).await.is_err());

        // A real HTTP/2 request.
        let client = crate::net::Client::builder()
            .tls_cert_verification(false)
            .http2_only()
            .build()
            .unwrap();
        let res = client.get(format!("https://{addr}/peer")).send().await.unwrap();
        assert_eq!(res.version(), crate::net::Version::HTTP_2);
        assert_eq!(res.text().await.unwrap(), "HTTP/2.0 127.0.0.1");

        // http/1.1, and no ALPN at all, are served as HTTP/1.1.
        const HTTP1: &[&[u8]] = &[b"http/1.1"];
        for alpn in [Some(HTTP1), None] {
            let mut http1 = handshake(alpn).await.unwrap();
            let want = alpn.map(|_| b"http/1.1".to_vec());
            assert_eq!(selected(&http1), want);
            http1
                .write_all(b"GET /peer HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut reply = String::new();
            http1.read_to_string(&mut reply).await.unwrap();
            assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
            assert!(reply.ends_with("HTTP/1.1 127.0.0.1"), "{reply}");
        }
        // Without ALPN, Go hands the connection to the HTTP/1.1 server: no HTTP/2.
        let reply = h2_preface(handshake(None).await.unwrap()).await;
        assert!(!is_h2_settings(&reply), "{reply:?}");

        // Plain HTTP on the TLS port fails the handshake and is never served.
        let mut plain = TcpStream::connect(addr).await.unwrap();
        plain.write_all(b"GET /peer HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), plain.read_to_end(&mut buf)).await;
        assert!(!String::from_utf8_lossy(&buf).contains("200 OK"));
    }

    /// Go 73b86c7f: `server.shutdown-timeout` (legacy top-level `shutdown-timeout`) is
    /// whole seconds; `0`, a negative value or none closes at once.
    #[test]
    fn shutdown_timeout_is_an_opt_in_number_of_seconds() {
        let timeout = |yaml: &str| shutdown_timeout(&cfg(yaml)).map(|d| d.as_secs());
        assert_eq!(timeout("{}\n"), None);
        assert_eq!(timeout("server: {shutdown-timeout: 0}\n"), None);
        assert_eq!(timeout("server: {shutdown-timeout: -5}\n"), None);
        assert_eq!(timeout("server: {shutdown-timeout: 30}\n"), Some(30));
        assert_eq!(timeout("shutdown-timeout: 7\n"), Some(7));
        assert_eq!(timeout("shutdown-timeout: 7\nserver: {shutdown-timeout: 9}\n"), Some(9));
        assert!(Config::parse("server: {shutdown-timeout: soon}\n").is_err());
    }

    /// Only stops a broken test from hanging.
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);

    /// A route that answers once `release` has a permit and reports on `started` when
    /// its handler runs.
    fn gated(release: Arc<tokio::sync::Semaphore>, started: Arc<tokio::sync::Notify>) -> Router {
        app().route(
            "/slow",
            axum::routing::get(move || {
                let (release, started) = (release.clone(), started.clone());
                async move {
                    started.notify_one();
                    release.acquire().await.unwrap().forget();
                    "done"
                }
            }),
        )
    }

    /// Reads until `needle` arrived or the connection ended.
    async fn read_until<S: tokio::io::AsyncRead + Unpin>(io: &mut S, needle: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !buf.windows(needle.len()).any(|w| w == needle) {
            match tokio::time::timeout(PATIENCE, io.read(&mut chunk))
                .await
                .expect("read timed out")
            {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        buf
    }

    /// A drain stops accepting, closes an idle keep-alive connection and a connection
    /// that sent nothing yet, and lets a running request answer before its connection
    /// closes.
    #[tokio::test]
    async fn a_drain_closes_idle_connections_and_lets_running_requests_answer() {
        let (release, started) = (
            Arc::new(tokio::sync::Semaphore::new(0)),
            Arc::new(tokio::sync::Notify::new()),
        );
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let drain = Drain::default();
        let server = tokio::spawn(serve_with_resp(
            tcp,
            gated(release.clone(), started.clone()),
            None,
            None,
            drain.clone(),
        ));

        // A keep-alive connection that answered one request and waits for the next.
        let mut idle = TcpStream::connect(addr).await.unwrap();
        idle.write_all(b"GET /peer HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let reply = read_until(&mut idle, b"127.0.0.1").await;
        assert!(
            reply.starts_with(b"HTTP/1.1 200 OK"),
            "{}",
            String::from_utf8_lossy(&reply)
        );
        // A request that runs, and a connection that never sends its first byte.
        let mut busy = TcpStream::connect(addr).await.unwrap();
        busy.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        tokio::time::timeout(PATIENCE, started.notified()).await.unwrap();
        let mut silent = TcpStream::connect(addr).await.unwrap();

        let draining = tokio::spawn({
            let drain = drain.clone();
            async move { drain.drain(PATIENCE).await }
        });
        tokio::time::timeout(PATIENCE, server).await.unwrap().unwrap().unwrap();
        assert!(TcpStream::connect(addr).await.is_err(), "the listener is closed");
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(PATIENCE, idle.read_to_end(&mut rest))
            .await
            .unwrap();
        assert!(rest.is_empty(), "the idle connection closes without an answer");
        let _ = tokio::time::timeout(PATIENCE, silent.read_to_end(&mut rest))
            .await
            .unwrap();
        assert!(rest.is_empty());
        assert!(!draining.is_finished(), "a request still runs");

        release.add_permits(1);
        let mut reply = Vec::new();
        tokio::time::timeout(PATIENCE, busy.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with("HTTP/1.1 200 OK") && reply.ends_with("done"),
            "{reply}"
        );
        assert_eq!(draining.await.unwrap(), Drained::Finished);
    }

    /// The drain waits for the connection, not for the handler: here the response body
    /// ended while most of it still waits for a client that reads nothing. The drain ends
    /// once hyper wrote the last byte and closed.
    #[tokio::test]
    async fn a_drain_waits_until_the_response_is_written_to_the_connection() {
        const SIZE: usize = 300 * 1024;
        let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let body_ended = ended.clone();
        let app = Router::new().route(
            "/big",
            axum::routing::get(move || {
                let ended = body_ended.clone();
                async move {
                    let chunk =
                        futures_util::stream::iter([Ok::<_, io::Error>(axum::body::Bytes::from(vec![b'x'; SIZE]))]);
                    let end = futures_util::stream::poll_fn(move |_| {
                        ended.store(true, std::sync::atomic::Ordering::SeqCst);
                        std::task::Poll::<Option<Result<axum::body::Bytes, io::Error>>>::Ready(None)
                    });
                    axum::body::Body::from_stream(futures_util::StreamExt::chain(chunk, end))
                }
            }),
        );
        let drain = Drain::default();
        // A small in-memory connection: hyper's writes stop once it is full.
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let peer = SocketAddr::from(([127, 0, 0, 1], 1));
        drain.tasks.spawn(serve_connection(
            server,
            peer,
            app,
            false,
            false,
            HANDSHAKE_DEADLINE,
            drain.clone(),
        ));
        client.write_all(b"GET /big HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        tokio::time::timeout(PATIENCE, async {
            while !ended.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("hyper took the whole body");

        let draining = tokio::spawn({
            let drain = drain.clone();
            async move { drain.drain(PATIENCE).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!draining.is_finished(), "the response is not written yet");
        let mut reply = Vec::new();
        tokio::time::timeout(PATIENCE, client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(draining.await.unwrap(), Drained::Finished);
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with("HTTP/1.1 200 OK"),
            "{}",
            &reply[..64.min(reply.len())]
        );
        assert!(reply.ends_with("\r\n0\r\n\r\n"), "the chunked body ended");
        assert_eq!(reply.matches('x').count(), SIZE);
    }

    /// A request pipelined behind one that runs as the drain starts never reaches a
    /// handler: the connection answers it `503` or closes before reading it.
    #[tokio::test]
    async fn a_pipelined_request_after_the_drain_starts_runs_no_handler() {
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = ran.clone();
        let app = Router::new()
            .route(
                "/first",
                axum::routing::get(|axum::Extension(drain): axum::Extension<Drain>| async move {
                    tokio::spawn({
                        let drain = drain.clone();
                        async move { drain.drain(PATIENCE).await }
                    });
                    while !drain.is_draining() {
                        tokio::task::yield_now().await;
                    }
                    "first"
                }),
            )
            .route(
                "/second",
                axum::routing::get(move || {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { "second" }
                }),
            );
        let drain = Drain::default();
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let peer = SocketAddr::from(([127, 0, 0, 1], 1));
        drain.tasks.spawn(serve_connection(
            server,
            peer,
            app,
            false,
            false,
            HANDSHAKE_DEADLINE,
            drain.clone(),
        ));
        client
            .write_all(b"GET /first HTTP/1.1\r\nHost: x\r\n\r\nGET /second HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut reply = Vec::new();
        tokio::time::timeout(PATIENCE, client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with("HTTP/1.1 200 OK") && reply.contains("first"),
            "{reply}"
        );
        assert!(!reply.contains("second"), "{reply}");
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Whatever outlives the budget is closed: the stuck response never ends, and its
    /// client sees the connection close.
    #[tokio::test]
    async fn a_drain_closes_what_outlives_its_budget() {
        let app = app().route(
            "/stuck",
            axum::routing::get(|| async {
                let first = futures_util::stream::iter([Ok::<_, io::Error>(axum::body::Bytes::from_static(b"first"))]);
                axum::body::Body::from_stream(futures_util::StreamExt::chain(first, futures_util::stream::pending()))
            }),
        );
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let drain = Drain::default();
        tokio::spawn(serve_with_resp(tcp, app, None, None, drain.clone()));
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /stuck HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let head = read_until(&mut client, b"first").await;
        assert!(head.ends_with(b"first\r\n"), "{}", String::from_utf8_lossy(&head));

        let drained = tokio::time::timeout(PATIENCE, drain.drain(std::time::Duration::from_millis(300)))
            .await
            .unwrap();
        assert_eq!(drained, Drained::Closed { open: 1 });
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(PATIENCE, client.read_to_end(&mut rest))
            .await
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&rest).contains("0\r\n\r\n"),
            "the body never ended"
        );
    }

    /// A forced close waits [`CLOSE_GRACE`] once: a second close, as a second signal
    /// during the first one's wait makes, does not start the wait over.
    #[tokio::test(start_paused = true)]
    async fn a_forced_close_waits_its_grace_once() {
        let drain = Drain::default();
        let _stuck = drain.hold();
        let start = tokio::time::Instant::now();
        let first = tokio::spawn({
            let drain = drain.clone();
            async move { drain.close().await }
        });
        tokio::time::sleep(CLOSE_GRACE / 2).await;
        drain.close().await;
        first.await.unwrap();
        assert_eq!(tokio::time::Instant::now() - start, CLOSE_GRACE);
    }

    /// HTTP/2: a running stream finishes before its connection closes, and a connection
    /// that negotiated `h2` but never sent its preface or a request does not hold the
    /// drain (hyper would hold it until the handshake ends).
    #[tokio::test]
    async fn an_http2_drain_finishes_running_streams_and_skips_silent_connections() {
        let dir = std::env::temp_dir().join(format!("cpa-tls-drain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = self_signed(&dir);
        let acceptor = tls_acceptor(&cfg(&format!(
            "server: {{tls: {{enable: true, cert: {cert}, key: {key}}}}}\n"
        )))
        .unwrap()
        .unwrap();
        let (release, started) = (
            Arc::new(tokio::sync::Semaphore::new(0)),
            Arc::new(tokio::sync::Notify::new()),
        );
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let drain = Drain::default();
        tokio::spawn(serve_with_resp(
            tcp,
            gated(release.clone(), started.clone()),
            Some(acceptor),
            None,
            drain.clone(),
        ));
        let mut silent = insecure_handshake(addr, &[b"h2"]).await.unwrap();
        assert_eq!(silent.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        // The server's SETTINGS shows the connection is being served.
        let mut settings = [0u8; 9];
        tokio::time::timeout(PATIENCE, silent.read_exact(&mut settings))
            .await
            .unwrap()
            .unwrap();
        assert!(is_h2_settings(&settings));

        let client = crate::net::Client::builder()
            .tls_cert_verification(false)
            .http2_only()
            .build()
            .unwrap();
        let request = tokio::spawn(async move {
            let res = client.get(format!("https://{addr}/slow")).send().await.unwrap();
            assert_eq!(res.version(), crate::net::Version::HTTP_2);
            res.text().await.unwrap()
        });
        tokio::time::timeout(PATIENCE, started.notified()).await.unwrap();
        let draining = tokio::spawn({
            let drain = drain.clone();
            async move { drain.drain(PATIENCE).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!draining.is_finished(), "a stream still runs");
        release.add_permits(1);
        assert_eq!(request.await.unwrap(), "done");
        assert_eq!(draining.await.unwrap(), Drained::Finished);
    }

    /// Plain HTTP is HTTP/1.1 only, as Go's server without `UnencryptedHTTP2`: no h2c by
    /// prior knowledge.
    #[tokio::test]
    async fn plain_http_is_http1_only() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        tokio::spawn(serve(tcp, app(), None));
        let res = crate::net::Client::new()
            .get(format!("http://{addr}/peer"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.version(), crate::net::Version::HTTP_11);
        assert_eq!(res.text().await.unwrap(), "HTTP/1.1 127.0.0.1");
        let reply = h2_preface(TcpStream::connect(addr).await.unwrap()).await;
        assert!(!is_h2_settings(&reply), "{reply:?}");
    }

    /// Go net `newTCPConn` on accepted connections: no delay, keep-alive 15 s / 15 s / 9.
    #[tokio::test]
    // Product policy: Listener tests verify enabled TLS configuration and actual accepted-socket keepalive settings used by long-running client streams.
    async fn accepted_sockets_enable_keepalive_for_long_lived_clients() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(tcp.local_addr().unwrap()).await.unwrap();
        let (accepted, _) = tcp.accept().await.unwrap();
        go_socket_defaults(&accepted);
        assert!(accepted.nodelay().unwrap());
        let socket = socket2::SockRef::from(&accepted);
        assert!(socket.keepalive().unwrap());
        {
            assert_eq!(socket.tcp_keepalive_time().unwrap(), std::time::Duration::from_secs(15));
            assert_eq!(
                socket.tcp_keepalive_interval().unwrap(),
                std::time::Duration::from_secs(15)
            );
            assert_eq!(socket.tcp_keepalive_retries().unwrap(), 9);
        }
    }

    /// WebSocket upgrades (the Responses and realtime sockets) work through the listener
    /// over plain HTTP and over TLS with http/1.1.
    #[tokio::test]
    async fn websocket_upgrades_over_http1() {
        let echo = Router::new().route(
            "/ws",
            axum::routing::get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(message)) = socket.recv().await {
                        if socket.send(message).await.is_err() {
                            break;
                        }
                    }
                })
            }),
        );
        let dir = std::env::temp_dir().join(format!("cpa-tls-ws-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = self_signed(&dir);
        let acceptor = tls_acceptor(&cfg(&format!(
            "server: {{tls: {{enable: true, cert: {cert}, key: {key}}}}}\n"
        )))
        .unwrap()
        .unwrap();
        for (scheme, tls) in [("ws", None), ("wss", Some(acceptor))] {
            let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = tcp.local_addr().unwrap();
            tokio::spawn(serve(tcp, echo.clone(), tls));
            let client = crate::net::Client::builder()
                .tls_cert_verification(false)
                .http1_only()
                .build()
                .unwrap();
            let mut socket = client
                .websocket(format!("{scheme}://{addr}/ws"))
                .send()
                .await
                .unwrap()
                .into_websocket()
                .await
                .unwrap();
            socket
                .send(crate::net::ws::message::Message::text("ping"))
                .await
                .unwrap();
            let reply = socket.recv().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(reply.as_str(), "ping", "{scheme}");
        }
    }
}
