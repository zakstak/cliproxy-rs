//! The client's error: what failed (building, dialing, the exchange, the body), the
//! cause chain, and the request URL, which callers drop before showing the text
//! ([`Error::without_url`]) because a configured URL can carry a key.

use std::error::Error as StdError;
use std::fmt;

pub(crate) type BoxError = Box<dyn StdError + Send + Sync>;

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub struct Error {
    kind: Kind,
    source: Option<BoxError>,
    url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The request could not be built (an invalid URL, header or body).
    Builder,
    /// No connection: DNS, TCP, a proxy, TLS, or a refused gate.
    Connect,
    /// The exchange failed once a connection was up.
    Request,
    /// The request's deadline passed.
    Timeout,
    /// Reading the response body failed.
    Body,
    /// The body was not what the caller asked for (JSON, UTF-8).
    Decode,
    /// The HTTP upgrade failed.
    Upgrade,
}

impl Error {
    pub(crate) fn new(kind: Kind, source: Option<BoxError>) -> Self {
        Self {
            kind,
            source,
            url: None,
        }
    }

    pub(crate) fn builder(source: impl Into<BoxError>) -> Self {
        Self::new(Kind::Builder, Some(source.into()))
    }

    pub(crate) fn connect(source: impl Into<BoxError>) -> Self {
        Self::new(Kind::Connect, Some(source.into()))
    }

    pub(crate) fn request(source: impl Into<BoxError>) -> Self {
        Self::new(Kind::Request, Some(source.into()))
    }

    pub(crate) fn timeout() -> Self {
        Self::new(Kind::Timeout, Some(Box::new(TimedOut)))
    }

    pub(crate) fn body(source: impl Into<BoxError>) -> Self {
        Self::new(Kind::Body, Some(source.into()))
    }

    pub(crate) fn decode(source: impl Into<BoxError>) -> Self {
        Self::new(Kind::Decode, Some(source.into()))
    }

    pub(crate) fn upgrade(source: impl Into<BoxError>) -> Self {
        Self::new(Kind::Upgrade, Some(source.into()))
    }

    pub(crate) fn with_url(mut self, url: impl fmt::Display) -> Self {
        self.url = Some(url.to_string());
        self
    }

    /// The same error without the request URL in its text.
    pub fn without_url(mut self) -> Self {
        self.url = None;
        self
    }

    /// [`Self::without_url`] by reference.
    pub fn without_uri(&self) -> WithoutUrl<'_> {
        WithoutUrl(self)
    }

    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    pub fn is_builder(&self) -> bool {
        self.kind == Kind::Builder
    }

    /// No connection was made: nothing of the request reached the upstream.
    pub fn is_connect(&self) -> bool {
        self.kind == Kind::Connect
    }

    /// The proxy could not be reached or refused the tunnel.
    pub fn is_proxy_connect(&self) -> bool {
        self.kind == Kind::Connect && self.chain().any(|e| e.is::<ProxyConnect>())
    }

    pub fn is_dns(&self) -> bool {
        self.kind == Kind::Connect && self.chain().any(|e| e.is::<Dns>())
    }

    pub fn is_tls(&self) -> bool {
        self.chain().any(|e| e.is::<Tls>() || e.is::<rustls::Error>())
    }

    pub fn is_timeout(&self) -> bool {
        self.kind == Kind::Timeout
            || self.chain().any(|e| {
                e.is::<TimedOut>()
                    || e.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
            })
    }

    pub fn is_request(&self) -> bool {
        self.kind == Kind::Request
    }

    pub fn is_body(&self) -> bool {
        self.kind == Kind::Body
    }

    pub fn is_decode(&self) -> bool {
        self.kind == Kind::Decode
    }

    pub fn is_upgrade(&self) -> bool {
        self.kind == Kind::Upgrade
    }

    /// Each cause below this error, the error inside an `io::Error` included.
    fn chain(&self) -> impl Iterator<Item = &(dyn StdError + 'static)> {
        let first = self.source.as_deref().map(|e| e as &(dyn StdError + 'static));
        std::iter::successors(first, |&e| {
            match e.downcast_ref::<std::io::Error>().and_then(std::io::Error::get_ref) {
                Some(inner) => Some(inner as &(dyn StdError + 'static)),
                None => e.source(),
            }
        })
        .take(16)
    }

    fn text(&self) -> &'static str {
        match self.kind {
            Kind::Builder => "builder error",
            Kind::Connect | Kind::Request => "error sending request",
            Kind::Timeout => "operation timed out",
            Kind::Body => "error reading a body from connection",
            Kind::Decode => "error decoding response body",
            Kind::Upgrade => "error upgrading connection",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())?;
        if let Some(url) = &self.url {
            write!(f, " for url ({url})")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("net::Error");
        d.field("kind", &self.kind);
        if let Some(url) = &self.url {
            d.field("url", url);
        }
        if let Some(source) = &self.source {
            d.field("source", source);
        }
        d.finish()
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source.as_deref().map(|e| e as &(dyn StdError + 'static))
    }
}

/// [`Error::without_uri`]: the error's text and causes, without the URL.
pub struct WithoutUrl<'a>(&'a Error);

impl fmt::Display for WithoutUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.text())
    }
}

/// A local deadline passed.
#[derive(Debug)]
pub(crate) struct TimedOut;

impl fmt::Display for TimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("operation timed out")
    }
}

impl StdError for TimedOut {}

macro_rules! marker {
    ($name:ident, $text:literal) => {
        /// Marks the failed dial step in the cause chain.
        #[derive(Debug)]
        pub(crate) struct $name(pub(crate) BoxError);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($text, ": {}"), self.0)
            }
        }

        impl StdError for $name {
            fn source(&self) -> Option<&(dyn StdError + 'static)> {
                Some(&*self.0)
            }
        }
    };
}

marker!(Dns, "dns error");
marker!(ProxyConnect, "proxy connect error");
marker!(Tls, "tls handshake error");
