//! Connections a client keeps between requests, and one request's exchange on them.
//!
//! An HTTP/1.1 connection serves one request at a time: it returns to the pool when its
//! response body has been read to the end (a body dropped early closes it), and a
//! request that takes it waits until hyper has it ready for another request. An HTTP/2 connection is shared while it stays open. A
//! client that keeps no idle connection (`pool_max_idle_per_host(0)`) dials one
//! connection per request and never shares one. Unlike hyper-util's pool, a request
//! never races a new dial against the pool: it takes an idle connection when there is
//! one and dials otherwise, so a dial always serves the request that made it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use http::Uri;
use hyper::client::conn::{http1, http2};

/// Origin of a request: scheme, host and port.
pub(crate) type Key = (String, String, u16);

pub(crate) fn key(uri: &Uri) -> Key {
    let scheme = uri.scheme_str().unwrap_or("http").to_ascii_lowercase();
    let port = uri.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    (scheme, uri.host().unwrap_or_default().to_ascii_lowercase(), port)
}

pub(crate) enum Sender {
    /// The sender and the spellings queue of its connection's writer.
    H1(http1::SendRequest<super::Body>, super::case::Spellings),
    H2(http2::SendRequest<super::Body>),
}

struct Idle {
    sender: Sender,
    since: Instant,
}

pub(crate) struct Pool {
    inner: Arc<Inner>,
}

struct Inner {
    max_idle_per_host: usize,
    idle_timeout: Option<Duration>,
    idle: Mutex<State>,
}

#[derive(Default)]
struct State {
    conns: HashMap<Key, Vec<Idle>>,
    sweeping: bool,
}

impl Pool {
    pub(crate) fn new(max_idle_per_host: usize, idle_timeout: Option<Duration>) -> Self {
        Self {
            inner: Arc::new(Inner {
                max_idle_per_host,
                idle_timeout,
                idle: Mutex::default(),
            }),
        }
    }

    /// Whether connections are kept at all.
    pub(crate) fn keeps(&self) -> bool {
        self.inner.max_idle_per_host > 0
    }

    /// An open connection for `key`: a shared HTTP/2 one, or an idle HTTP/1.1 one.
    pub(crate) fn checkout(&self, key: &Key) -> Option<Sender> {
        if !self.keeps() {
            return None;
        }
        let mut state = self
            .inner
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let conns = state.conns.get_mut(key)?;
        let now = Instant::now();
        let fresh = |idle: &Idle| {
            self.inner
                .idle_timeout
                .is_none_or(|t| now.duration_since(idle.since) < t)
        };
        conns.retain(|idle| fresh(idle) && !is_closed(&idle.sender));
        let found = match conns.iter().position(|idle| matches!(idle.sender, Sender::H2(_))) {
            Some(i) => {
                let idle = &mut conns[i];
                idle.since = now;
                match &idle.sender {
                    Sender::H2(sender) => Some(Sender::H2(sender.clone())),
                    Sender::H1(..) => None,
                }
            }
            None => conns.pop().map(|idle| idle.sender),
        };
        if conns.is_empty() {
            state.conns.remove(key);
        }
        found
    }

    /// Stops sharing `key`'s HTTP/2 connection (it failed or is going away).
    pub(crate) fn discard_h2(&self, key: &Key) {
        let mut state = self
            .inner
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(conns) = state.conns.get_mut(key) {
            conns.retain(|idle| !matches!(idle.sender, Sender::H2(_)));
            if conns.is_empty() {
                state.conns.remove(key);
            }
        }
    }

    /// Shares a new HTTP/2 connection with later requests.
    pub(crate) fn share_h2(&self, key: Key, sender: &http2::SendRequest<super::Body>) {
        if !self.keeps() {
            return;
        }
        self.inner.put(key, Sender::H2(sender.clone()));
    }

    /// `response` with a body that returns its HTTP/1.1 connection to the pool once the
    /// body has been read to the end.
    pub(crate) fn release_h1(
        &self,
        key: Key,
        sender: http1::SendRequest<super::Body>,
        spellings: super::case::Spellings,
        response: http::Response<hyper::body::Incoming>,
    ) -> http::Response<super::Body> {
        let release = self.keeps().then(|| Release {
            pool: Arc::downgrade(&self.inner),
            key,
            sender,
            spellings,
        });
        response.map(|body| super::Body::wrap(Returning::new(body, release)))
    }
}

struct Release {
    pool: Weak<Inner>,
    key: Key,
    sender: http1::SendRequest<super::Body>,
    spellings: super::case::Spellings,
}

/// A response body that hands its connection back at its end.
struct Returning {
    body: hyper::body::Incoming,
    release: Option<Release>,
}

impl Returning {
    fn new(body: hyper::body::Incoming, release: Option<Release>) -> Self {
        let mut this = Self { body, release };
        if http_body::Body::is_end_stream(&this.body) {
            this.release();
        }
        this
    }

    fn release(&mut self) {
        if let Some(release) = self.release.take()
            && let Some(pool) = release.pool.upgrade()
        {
            pool.put(release.key, Sender::H1(release.sender, release.spellings));
        }
    }
}

impl http_body::Body for Returning {
    type Data = bytes::Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<bytes::Bytes>, hyper::Error>>> {
        let frame = std::task::ready!(std::pin::Pin::new(&mut self.body).poll_frame(cx));
        match &frame {
            None => self.release(),
            Some(Ok(_)) if http_body::Body::is_end_stream(&self.body) => self.release(),
            // An error leaves the connection unusable: it closes with the sender.
            Some(Err(_)) => self.release = None,
            Some(Ok(_)) => {}
        }
        std::task::Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

impl Inner {
    fn put(self: &Arc<Self>, key: Key, sender: Sender) {
        let mut state = self.idle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let conns = state.conns.entry(key).or_default();
        if let Sender::H2(_) = sender {
            conns.retain(|idle| !matches!(idle.sender, Sender::H2(_)));
        }
        if conns.len() >= self.max_idle_per_host {
            return;
        }
        conns.push(Idle {
            sender,
            since: Instant::now(),
        });
        if let Some(timeout) = self.idle_timeout
            && !std::mem::replace(&mut state.sweeping, true)
        {
            tokio::spawn(sweep(Arc::downgrade(self), timeout));
        }
    }
}

/// Closes idle connections past the idle timeout; stops when the pool is empty or gone.
async fn sweep(pool: Weak<Inner>, timeout: Duration) {
    let period = timeout.max(Duration::from_millis(100));
    loop {
        tokio::time::sleep(period).await;
        let Some(pool) = pool.upgrade() else {
            return;
        };
        let mut state = pool.idle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        state.conns.retain(|_, conns| {
            conns.retain(|idle| now.duration_since(idle.since) < timeout && !is_closed(&idle.sender));
            !conns.is_empty()
        });
        if state.conns.is_empty() {
            state.sweeping = false;
            return;
        }
    }
}

fn is_closed(sender: &Sender) -> bool {
    match sender {
        Sender::H1(s, _) => s.is_closed(),
        Sender::H2(s) => s.is_closed(),
    }
}
