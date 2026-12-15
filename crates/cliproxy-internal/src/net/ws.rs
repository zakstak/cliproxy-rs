//! WebSocket client handshakes (RFC 6455 over HTTP/1.1) on the [`super::Client`]: the
//! same dial, proxy and TLS trust as its HTTP requests, on a dedicated connection with
//! ALPN `http/1.1`, then tokio-tungstenite over the upgraded stream.

use std::ops::{Deref, DerefMut};

use http::header::{
    CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
};
use http::{HeaderMap, HeaderName, HeaderValue, Uri};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

use super::{Error, RequestBuilder, Response, Result, Upgraded};

/// A WebSocket over an upgraded client connection: a `Stream` of messages and a `Sink`
/// for them, with inherent `send`, `recv` and `close` for callers without the futures
/// traits in scope.
pub struct WebSocket {
    inner: WebSocketStream<Upgraded>,
    protocol: Option<HeaderValue>,
}

type WsError = tokio_tungstenite::tungstenite::Error;

impl WebSocket {
    pub async fn send(&mut self, message: message::Message) -> std::result::Result<(), WsError> {
        futures_util::SinkExt::send(&mut self.inner, message).await
    }

    /// The next message; `None` once the stream ended.
    pub async fn recv(&mut self) -> Option<std::result::Result<message::Message, WsError>> {
        futures_util::StreamExt::next(&mut self.inner).await
    }

    /// Sends a close frame and flushes it.
    pub async fn close(
        mut self,
        code: impl Into<message::CloseCode>,
        reason: &str,
    ) -> std::result::Result<(), WsError> {
        let frame = message::CloseFrame {
            code: code.into(),
            reason: reason.into(),
        };
        self.inner.close(Some(frame)).await
    }

    /// The subprotocol the server selected (`Sec-WebSocket-Protocol`).
    pub fn protocol(&self) -> Option<&HeaderValue> {
        self.protocol.as_ref()
    }

    pub fn into_inner(self) -> WebSocketStream<Upgraded> {
        self.inner
    }
}

impl futures_util::Stream for WebSocket {
    type Item = std::result::Result<message::Message, WsError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl futures_util::Sink<message::Message> for WebSocket {
    type Error = WsError;

    fn poll_ready(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), WsError>> {
        std::pin::Pin::new(&mut self.inner).poll_ready(cx)
    }

    fn start_send(mut self: std::pin::Pin<&mut Self>, item: message::Message) -> std::result::Result<(), WsError> {
        std::pin::Pin::new(&mut self.inner).start_send(item)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), WsError>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), WsError>> {
        std::pin::Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// tungstenite's message types.
pub mod message {
    pub use tokio_tungstenite::tungstenite::Message;
    pub use tokio_tungstenite::tungstenite::Utf8Bytes;
    pub use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    pub use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
}

pub struct WebSocketRequestBuilder {
    inner: RequestBuilder,
    accept_key: Option<String>,
    protocols: Vec<String>,
    config: WebSocketConfig,
}

impl WebSocketRequestBuilder {
    pub(super) fn new(inner: RequestBuilder) -> Self {
        Self {
            inner: inner.upgrade(),
            accept_key: None,
            protocols: Vec::new(),
            config: WebSocketConfig::default(),
        }
    }

    /// The `Sec-WebSocket-Key` to send (a random one otherwise).
    pub fn accept_key(mut self, key: impl Into<String>) -> Self {
        self.accept_key = Some(key.into());
        self
    }

    /// Subprotocols offered in `Sec-WebSocket-Protocol`.
    pub fn protocols<P: IntoIterator<Item = S>, S: Into<String>>(mut self, protocols: P) -> Self {
        self.protocols = protocols.into_iter().map(Into::into).collect();
        self
    }

    pub fn max_message_size(mut self, size: usize) -> Self {
        self.config = self.config.max_message_size(Some(size));
        self
    }

    pub fn max_frame_size(mut self, size: usize) -> Self {
        self.config = self.config.max_frame_size(Some(size));
        self
    }

    pub fn read_buffer_size(mut self, size: usize) -> Self {
        self.config = self.config.read_buffer_size(size);
        self
    }

    pub fn write_buffer_size(mut self, size: usize) -> Self {
        self.config = self.config.write_buffer_size(size);
        self
    }

    pub fn header<K, V>(mut self, name: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.inner = self.inner.header(name, value);
        self
    }

    pub fn headers(mut self, headers: HeaderMap) -> Self {
        self.inner = self.inner.headers(headers);
        self
    }

    pub fn bearer_auth(mut self, token: impl std::fmt::Display) -> Self {
        self.inner = self.inner.bearer_auth(token);
        self
    }

    pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Sends the handshake request (`GET` with `Upgrade: websocket`).
    pub fn send(self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<WebSocketResponse>> + Send>> {
        Box::pin(self.handshake())
    }

    async fn handshake(self) -> Result<WebSocketResponse> {
        let key = self.accept_key.unwrap_or_else(generate_key);
        let key_value = HeaderValue::from_str(&key).map_err(Error::builder);
        let mut inner = self.inner.map_uri(|uri| {
            let scheme = match uri.scheme_str() {
                Some("ws") => "http",
                Some("wss") => "https",
                Some(other) => other,
                None => return Err(Error::builder("URL has no scheme")),
            };
            let mut parts = uri.clone().into_parts();
            parts.scheme = Some(scheme.parse().map_err(Error::builder)?);
            Uri::from_parts(parts).map_err(Error::builder)
        });
        let key_value = key_value?;
        for (name, value) in [
            (SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13")),
            (UPGRADE, HeaderValue::from_static("websocket")),
            (CONNECTION, HeaderValue::from_static("upgrade")),
            (SEC_WEBSOCKET_KEY, key_value),
        ] {
            if !inner.has_header(&name) {
                inner = inner.header(name, value);
            }
        }
        if !self.protocols.is_empty() {
            inner = inner.header(SEC_WEBSOCKET_PROTOCOL, self.protocols.join(", "));
        }
        let response = inner.send().await?;
        Ok(WebSocketResponse {
            inner: response,
            key,
            config: self.config,
        })
    }
}

/// The handshake's response, before the switch to WebSocket frames.
#[derive(Debug)]
pub struct WebSocketResponse {
    inner: Response,
    key: String,
    config: WebSocketConfig,
}

impl Deref for WebSocketResponse {
    type Target = Response;

    fn deref(&self) -> &Response {
        &self.inner
    }
}

impl DerefMut for WebSocketResponse {
    fn deref_mut(&mut self) -> &mut Response {
        &mut self.inner
    }
}

impl WebSocketResponse {
    /// The `Sec-WebSocket-Key` the handshake sent.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Checks the `101` answer (`Connection`, `Upgrade`, `Sec-WebSocket-Accept`) and
    /// switches the connection to WebSocket frames.
    pub async fn into_websocket(self) -> Result<WebSocket> {
        let headers = self.inner.headers();
        if self.inner.status() != http::StatusCode::SWITCHING_PROTOCOLS {
            return Err(Error::upgrade(format!(
                "unexpected status code: {}",
                self.inner.status()
            )));
        }
        let has = |name, token: &str| {
            headers
                .get_all(name)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .any(|v| v.trim().eq_ignore_ascii_case(token))
        };
        if !has(CONNECTION, "upgrade") {
            return Err(Error::upgrade("missing connection header"));
        }
        if !has(UPGRADE, "websocket") {
            return Err(Error::upgrade("invalid upgrade header"));
        }
        let expected = derive_accept_key(self.key.as_bytes());
        if headers.get(SEC_WEBSOCKET_ACCEPT).and_then(|v| v.to_str().ok()) != Some(expected.as_str()) {
            return Err(Error::upgrade("invalid accept key"));
        }
        let config = self.config;
        let protocol = headers.get(SEC_WEBSOCKET_PROTOCOL).cloned();
        let upgraded = self.inner.upgrade().await?;
        Ok(WebSocket {
            inner: WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(config)).await,
            protocol,
        })
    }
}
