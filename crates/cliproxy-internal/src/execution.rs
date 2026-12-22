//! The execution envelope: what the runtime hands an executor and what comes back.
//!
//! Transport-neutral on purpose. Executors own their HTTP clients; nothing here knows
//! about wreq or axum (sdk/cliproxy/executor/types.go).
//!
//! Ownership: the executor owns request translation, provider preparation (cloak,
//! aliases) and response restoration, in that order. Nothing before the executor
//! translates; nothing after it un-aliases.

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use http::HeaderMap;

use crate::format::Format;
pub use crate::sent::SentCredentials;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Generate a response (Messages, Chat Completions, Responses, generateContent).
    Generate,
    CountTokens,
}

/// The authenticated downstream caller. Private request context: it seeds stable
/// per-caller state such as Claude tool aliases and must never be sent upstream.
#[derive(Clone, PartialEq, Eq)]
pub struct Caller {
    /// The configured client key that matched, or empty when client auth is disabled.
    pub principal: String,
    /// Where the key came from: `authorization`, `x-api-key`, `query-key`, ...
    pub source: &'static str,
    /// The access provider that accepted the key (Go gin `accessProvider`): `config-inline`
    /// for a configured client key; empty when access is open.
    pub provider: String,
}

impl fmt::Debug for Caller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caller")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct ExecRequest {
    pub operation: Operation,
    /// Format of the inbound request.
    pub source_format: Format,
    /// Format the client expects back.
    pub response_format: Format,
    /// Model named by the client, trimmed.
    pub requested_model: String,
    /// Model after alias resolution, sent upstream.
    pub model: String,
    /// Inbound body exactly as received.
    pub original_body: Bytes,
    /// Body in `source_format`, after request-level rewrites (payload rules) but before
    /// any translation. The executor translates it.
    pub body: Bytes,
    /// The client asked for a stream. The upstream mode is the executor's decision.
    pub stream: bool,
    /// Alternate operation from `alt` / `$alt` (for example `responses/compact`).
    pub alt: Option<String>,
    /// Session key for affinity and provider session identity, when one was derived:
    /// Go `ExtractSessionID` (see `crate::protocol::session`). Explicit client sessions carry
    /// their family prefix (`claude:`, `codex:`, `header:`, `pck:`, ...); `derived:<id>`
    /// means Go's `derived_session_id` metadata is `<id>`; `msg:` is the first-messages
    /// hash.
    pub session: Option<String>,
    /// Go `execution_session_id` metadata: a long-lived execution session that outlives
    /// one HTTP request. Set only by transports that own such a session (the Responses
    /// WebSocket uses its connection's session ID); `None` for ordinary HTTP routes.
    /// Provider replay caches (Codex and Kimi reasoning replay) key on
    /// `execution:<id>` before falling back to payload or header identity.
    pub execution_session: Option<String>,
    /// Go `derived_session_id` metadata (`ctx:v1:<sha256>`, from
    /// `crate::protocol::session::derive_id`): set only when the request carries no explicit
    /// session signal and no execution session, exactly when Go's `session.Enrich` sets
    /// it. Go `helps.ProviderSessionUUID` falls back to it after the execution session.
    pub derived_session: Option<String>,
    /// Go `request_path` metadata (gin `FullPath()`): the matched route template, for
    /// example `/v1/chat/completions` or `/v1beta/models/*action`; the URI path when no
    /// route matched; empty for internal executions. Pass it to
    /// `crate::protocol::payload::Request::request_path` (the `disable-image-generation: chat`
    /// gate keeps image generation on `/v1/images/*`).
    pub request_path: String,
    /// Inbound headers. Executors forward only what their provider profile allows.
    /// Contains client credentials: never log or forward wholesale.
    pub headers: HeaderMap,
    pub caller: Caller,
    /// Registrations from the dispatching runtime. Standalone requests use the pinned catalog.
    pub registry: Option<std::sync::Arc<crate::catalog::dynamic::Registry>>,
    /// Go `cliproxyauth.ResolvedModelInfo(req)`: the model capabilities the dispatch
    /// loop bound to this attempt for the selected credential and upstream model (Go
    /// `attachResolvedExecutionModelInfo`, sdk/cliproxy/auth/api_key_model_capabilities.go).
    /// `None` when Go binds nothing; executors then fall back to the registry lookup
    /// (`crate::catalog::lookup_model`), as Go's helpers do. Callers outside the
    /// dispatch loop set `None`.
    pub resolved_model: Option<ResolvedModel>,
    /// Usage accounting for this attempt (Go's per-executor `UsageReporter`). Optional:
    /// without reports the server parses the client-format response, which matches Go
    /// whenever the upstream speaks the client's format. Executors that translate
    /// should forward the upstream payloads Go parses; `UsageSink::default()` is a
    /// no-op.
    pub usage: UsageSink,
}

/// Receives the upstream payloads Go's executors feed their usage reporter.
pub trait UsageObserver: Send + Sync {
    fn wants_claude_cache(&self) -> bool {
        false
    }
    /// Content-free Claude cache facts, taken after every request rewrite.
    fn claude_cache(&self, telemetry: ClaudeCacheTelemetry) {
        let _ = telemetry;
    }
    /// A whole upstream response body in `format` (Go `Parse*Usage` on the body).
    fn response_body(&self, format: Format, body: &[u8]);
    /// One upstream stream line in `format`, as received (Go feeds each scanner line to
    /// its `StreamUsageBuffer` and `ObserveResponseModel`).
    fn response_line(&self, format: Format, line: &[u8]);
    /// [`UsageObserver::response_line`] for usage only (Go's `StreamUsageBuffer`): the
    /// executor observes the served model on whole payloads instead.
    fn response_usage_line(&self, format: Format, line: &[u8]) {
        let _ = (format, line);
    }
    /// The translated payload sent upstream in `format` (Go
    /// `SetTranslatedReasoningEffort`: the record's `reasoning_effort`).
    fn request(&self, format: Format, payload: &[u8]);
    /// The effort an earlier response's `configuration_update` keeps in effect: the
    /// record's `reasoning_effort` instead of the one [`UsageObserver::request`] read.
    fn reasoning_effort(&self, effort: &str) {
        let _ = effort;
    }
    /// The attempt runs on another built-in executor's code (Go's Vertex openapi route
    /// calls `OpenAICompatExecutor.executeWithCredentials`, whose reporter names its
    /// own `executor_type`, picking the token rule, and `model`).
    fn delegated_executor(&self, executor_type: &str, model: &str) {
        let _ = (executor_type, model);
    }
    /// [`UsageObserver::request`] where Go passes an executor identifier instead of a
    /// format (Kimi passes `kimi`).
    fn request_for(&self, identifier: &str, payload: &[u8]) {
        let _ = (identifier, payload);
    }
    /// The request body as sent upstream, after translation and payload rules (#178):
    /// the record's `service_tier` is the tier it names (`auto` when it names none)
    /// instead of the client's. Claude Messages and xAI Responses report it; elsewhere
    /// the client's stands.
    fn request_sent(&self, payload: &[u8]) {
        let _ = payload;
    }
    /// Go `SetUpstreamModel`: the model the upstream is expected to serve, for the
    /// substitution warning only.
    fn upstream_model(&self, model: &str) {
        let _ = model;
    }
    /// Go `SetResponseModel`: the served model, unless a terminal event fixed it.
    fn response_model(&self, model: &str) {
        let _ = model;
    }
    /// Go `ObserveResponseModel` on a payload whose usage is not observed (an
    /// Antigravity payload joined from several stream lines).
    fn response_model_line(&self, line: &[u8]) {
        let _ = line;
    }
    /// Go `StartResponseTTFT`: the upstream request is being sent.
    fn round_trip_started(&self) {}
    /// Go `MarkFirstResponseByte`: the first upstream body byte arrived.
    fn first_byte(&self) {}
    /// Go `ObserveTokenEvent`: an upstream frame arrived; `is_token` when it carried
    /// output (Codex SSE marks TTFT at the first token, the first frame as fallback).
    fn token_event(&self, is_token: bool) {
        let _ = is_token;
    }
    /// Go `Publish`/`EnsurePublished` now, with the usage reported so far. The first
    /// publish of an attempt wins (Go `once.Do`); the server's later outcome is ignored.
    fn publish(&self) {}
    /// Go `PublishFailure` now with `status` (0 when the error carries none) and
    /// `body`; no usage. The first publish of an attempt wins.
    fn publish_failure(&self, status: u16, body: &str) {
        let _ = (status, body);
    }
    /// Go `StreamUsageBuffer.PublishFailure`: [`UsageObserver::publish_failure`] with the
    /// usage reported so far.
    fn publish_failure_with_usage(&self, status: u16, body: &str) {
        let _ = (status, body);
    }
    /// The Go path has no `EnsurePublished`: an attempt that ends without reported
    /// usage (a reported body, or a stream line carrying usage) publishes nothing
    /// unless it fails.
    fn usage_required(&self) {}
    /// Go returned before creating its usage reporter (Claude's `responses/compact`
    /// 501): this attempt publishes no record at all, whatever its outcome.
    fn discard(&self) {}
    /// The attempt's upstream exchange reached `stage` now. Not in Go: cliproxy-rs adds
    /// these timings and sizes to the usage record.
    fn upstream_stage(&self, stage: UpstreamStage) {
        let _ = stage;
    }
    /// For an attempt whose connection carries more than one upstream response (a Codex
    /// response-steering socket): the rest of the attempt's accounting moves to a record
    /// of its own for the response now running, and the attempt itself publishes nothing
    /// afterwards. That record publishes when the executor settles it (`publish`,
    /// `publish_failure`, `publish_failure_with_usage`), not when the attempt's stream
    /// ends; dropped unsettled, it publishes what it observed, as an attempt that ends
    /// without a settled outcome does. `None`: the observer keeps no such records (the
    /// default), or the attempt already published; its accounting then stays as it was.
    fn detach(&self) -> Option<std::sync::Arc<dyn UsageObserver>> {
        None
    }
    /// From a record [`UsageObserver::detach`] made (or one made here): a new record on
    /// the same credential, model and connection for another upstream response.
    /// `request` is the frame that asked for it, whose request facts the record takes;
    /// `None` for a response the upstream started on its own, which keeps this record's
    /// request facts. `None` from an observer that keeps no such records.
    fn successor(&self, request: Option<&[u8]>) -> Option<std::sync::Arc<dyn UsageObserver>> {
        let _ = request;
        None
    }
    /// The authentication values the attempt's upstream request or socket carried, as
    /// the executor learns which one serves it (the native Codex routes, #25): the record
    /// keeps what it has of the upstream's answer (a failure body, response headers, the
    /// reported model) [`SentCredentials::scrub`]bed of them. A later call replaces an
    /// earlier one, and the records [`UsageObserver::detach`] and
    /// [`UsageObserver::successor`] make inherit them.
    fn sent_credentials(&self, sent: &SentCredentials) {
        let _ = sent;
    }
}

/// A stage of one upstream exchange, as the shared HTTP client sees it
/// (`crate::providers::proxy::send_routed`). A redirect sends the request again: `Started`
/// comes once, `Hop`, `Connected` and `BodySent` for each hop, the rest for the final
/// response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamStage {
    /// The exchange is about to send its first request.
    Started,
    /// Hop `hop` (0 for the request, then one per redirect followed) is about to be
    /// sent, with a request body when `body`: what an earlier hop measured no longer
    /// applies. `Connected` and `BodySent` name their hop, because the client may still
    /// take an earlier hop's body after its redirect arrived.
    Hop { hop: u32, body: bool },
    /// The client has a connection, new or pooled, and has started writing the
    /// request: it asked for the body for the first time. `Connected` and `BodySent`
    /// come only from a hop that speaks HTTP/1.1 and sends a body.
    Connected { hop: u32 },
    /// The client took the last of the request body, `bytes` in all, into its write
    /// buffer. Handed to the transport is not acknowledged by the peer: the client's
    /// own buffer (it takes another 64 KiB piece while it holds less than 408 KiB, so
    /// under 472 KiB) and the kernel's socket buffer may still hold the end of the body,
    /// and nothing here learns when the peer received it.
    BodySent { hop: u32, bytes: u64 },
    /// The final response head arrived. `dialled`: a connection was dialled while the
    /// request waited for one. The client may still have sent it on a pooled connection
    /// that came free first, so only `false` says which connection served it: a pooled
    /// one.
    Headers { dialled: bool },
    /// The first response body bytes arrived.
    FirstByte,
    /// The response body ended or was dropped after `bytes`, as received (before any
    /// content decoding).
    BodyRead { bytes: u64 },
}

/// A handle executors report usage through; cloning shares the observer.
#[derive(Clone, Default)]
pub struct UsageSink(
    Option<std::sync::Arc<dyn UsageObserver>>,
    CaptureSink,
    Option<std::sync::Arc<dyn WebSocketObserver>>,
);

/// Receives the upstream WebSocket frames Go's executors pass to
/// `helps.EmitWebSocketResponseEvent` (the Codex and xAI WebSockets).
pub trait WebSocketObserver: Send + Sync {
    /// One non-empty upstream frame as the executor read it, on `credential` for the
    /// upstream `model`; `provider` is the executor identifier. The executor awaits the
    /// returned future before it handles the frame, as Go calls the observer inside its
    /// read loop.
    fn response<'a>(
        &'a self,
        provider: &'a str,
        credential: &'a crate::credential::Credential,
        model: &'a str,
        payload: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, ()>;
}

/// No payloads or credentials: keyed fingerprints and serialized byte lengths only.
/// Replay estimates token positions offline from returned aggregate usage.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CacheFingerprint {
    pub hash: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CacheBreakpoint {
    pub path: String,
    pub ttl: String,
    pub prefix: CacheFingerprint,
    /// Earlier boundaries within 20 lookup positions including this breakpoint;
    /// consecutive tool_use/tool_result blocks share a position.
    pub lookback: Vec<CacheFingerprint>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ClaudeCacheTelemetry {
    pub schema_version: u8,
    pub media_present: bool,
    pub session_hash: String,
    pub account_hash: String,
    pub scope_hash: String,
    pub model: String,
    pub thinking_type: String,
    pub thinking_budget: Option<i64>,
    pub thinking_hash: String,
    pub effort: String,
    pub betas: Vec<String>,
    pub speed: String,
    pub service_tier: String,
    pub request_type: String,
    pub base_request_type: String,
    pub attempt: usize,
    pub tools: CacheFingerprint,
    pub system: CacheFingerprint,
    pub history_prefix: CacheFingerprint,
    pub automatic_cache_ttl: Option<String>,
    pub breakpoints: Vec<CacheBreakpoint>,
    pub request_start_unix_ms: Option<i64>,
    pub first_response_byte_unix_ms: Option<i64>,
    pub end_unix_ms: Option<i64>,
}

impl UsageSink {
    pub fn new(observer: std::sync::Arc<dyn UsageObserver>) -> Self {
        Self(Some(observer), CaptureSink::default(), None)
    }

    /// Attach the attempt's WebSocket response observer.
    pub fn with_websocket(mut self, observer: Option<std::sync::Arc<dyn WebSocketObserver>>) -> Self {
        self.2 = observer;
        self
    }

    /// The attached WebSocket response observer, if any.
    pub fn websocket(&self) -> Option<std::sync::Arc<dyn WebSocketObserver>> {
        self.2.clone()
    }

    /// Attach request capture without changing ExecRequest construction sites.
    pub fn with_capture(mut self, capture: CaptureSink) -> Self {
        self.1 = capture;
        self
    }

    /// Whether anyone listens; executors can skip the work otherwise.
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub fn wants_claude_cache(&self) -> bool {
        self.0.as_ref().is_some_and(|o| o.wants_claude_cache())
    }

    pub fn claude_cache(&self, telemetry: ClaudeCacheTelemetry) {
        if let Some(o) = &self.0 {
            o.claude_cache(telemetry);
        }
    }

    pub fn response_body(&self, format: Format, body: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_body(format, body);
        }
    }

    pub fn response_line(&self, format: Format, line: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_line(format, line);
        }
    }

    /// [`UsageObserver::response_usage_line`].
    pub fn response_usage_line(&self, format: Format, line: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_usage_line(format, line);
        }
    }

    pub fn request(&self, format: Format, payload: &[u8]) {
        if let Some(o) = &self.0 {
            o.request(format, payload);
        }
    }

    /// [`UsageObserver::reasoning_effort`].
    pub fn reasoning_effort(&self, effort: &str) {
        if let Some(o) = &self.0 {
            o.reasoning_effort(effort);
        }
    }

    pub fn delegated_executor(&self, executor_type: &str, model: &str) {
        if let Some(o) = &self.0 {
            o.delegated_executor(executor_type, model);
        }
    }

    pub fn publish_failure_with_usage(&self, status: u16, body: &str) {
        if let Some(o) = &self.0 {
            o.publish_failure_with_usage(status, body);
        }
    }

    pub fn request_for(&self, identifier: &str, payload: &[u8]) {
        if let Some(o) = &self.0 {
            o.request_for(identifier, payload);
        }
    }

    /// [`UsageObserver::request_sent`].
    pub fn request_sent(&self, payload: &[u8]) {
        if let Some(o) = &self.0 {
            o.request_sent(payload);
        }
    }

    pub fn upstream_model(&self, model: &str) {
        if let Some(o) = &self.0 {
            o.upstream_model(model);
        }
    }

    pub fn response_model(&self, model: &str) {
        if let Some(o) = &self.0 {
            o.response_model(model);
        }
    }

    /// [`UsageObserver::response_model_line`].
    pub fn response_model_line(&self, line: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_model_line(line);
        }
    }

    pub fn round_trip_started(&self) {
        if let Some(o) = &self.0 {
            o.round_trip_started();
        }
    }

    pub fn first_byte(&self) {
        if let Some(o) = &self.0 {
            o.first_byte();
        }
    }

    pub fn token_event(&self, is_token: bool) {
        if let Some(o) = &self.0 {
            o.token_event(is_token);
        }
    }

    pub fn publish(&self) {
        if let Some(o) = &self.0 {
            o.publish();
        }
    }

    pub fn publish_failure(&self, status: u16, body: &str) {
        if let Some(o) = &self.0 {
            o.publish_failure(status, body);
        }
    }

    pub fn usage_required(&self) {
        if let Some(o) = &self.0 {
            o.usage_required();
        }
    }

    /// See [`UsageObserver::discard`].
    pub fn discard(&self) {
        if let Some(o) = &self.0 {
            o.discard();
        }
    }

    /// See [`UsageObserver::upstream_stage`].
    pub fn upstream_stage(&self, stage: UpstreamStage) {
        if let Some(o) = &self.0 {
            o.upstream_stage(stage);
        }
    }

    /// See [`UsageObserver::detach`]: the detached record's sink, with this sink's
    /// capture and WebSocket observer. `None` leaves the attempt's accounting as it was.
    pub fn detach(&self) -> Option<UsageSink> {
        let record = self.0.as_ref()?.detach()?;
        Some(Self(Some(record), self.1.clone(), self.2.clone()))
    }

    /// See [`UsageObserver::successor`]: the new record's sink, or a sink that reports
    /// nothing when this one keeps no such records.
    pub fn successor(&self, request: Option<&[u8]>) -> UsageSink {
        let record = self.0.as_ref().and_then(|o| o.successor(request));
        Self(record, self.1.clone(), self.2.clone())
    }

    /// See [`UsageObserver::sent_credentials`].
    pub fn sent_credentials(&self, sent: &SentCredentials) {
        if let Some(o) = &self.0 {
            o.sent_credentials(sent);
        }
    }
}

impl fmt::Debug for UsageSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UsageSink").field(&self.enabled()).finish()
    }
}

impl ExecRequest {
    /// Optional per-call wire capture, independent of usage accounting. Capture
    /// the handle before spawning a stream task; clones retain the same observer.
    pub fn capture(&self) -> &CaptureSink {
        &self.usage.1
    }

    /// The attempt's WebSocket response observer bound to the executor `provider`, the
    /// selected credential and this request's upstream model; `None` without one.
    pub fn websocket_emitter(
        &self,
        provider: &'static str,
        credential: &crate::credential::Credential,
    ) -> Option<WebSocketEmitter> {
        self.usage.2.clone().map(|observer| WebSocketEmitter {
            observer,
            provider,
            credential: std::sync::Arc::new(credential.clone()),
            model: self.model.clone(),
        })
    }
}

/// Go `helps.EmitWebSocketResponseEvent` for one attempt.
#[derive(Clone)]
pub struct WebSocketEmitter {
    observer: std::sync::Arc<dyn WebSocketObserver>,
    provider: &'static str,
    credential: std::sync::Arc<crate::credential::Credential>,
    model: String,
}

impl WebSocketEmitter {
    /// One upstream frame, delivered before the executor goes on; empty frames are not
    /// reported, as in Go.
    pub async fn emit(&self, payload: &[u8]) {
        if !payload.is_empty() {
            self.observer
                .response(self.provider, &self.credential, &self.model, payload)
                .await;
        }
    }
}

/// Go helps.UpstreamRequestLog. Credentials and bodies intentionally have no
/// Debug implementation. The observer owns Go's masking and formatting policy.
#[derive(Default)]
pub struct UpstreamRequest<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub provider: &'a str,
    pub auth_id: &'a str,
    pub auth_label: &'a str,
    pub auth_type: &'a str,
    pub auth_value: &'a str,
}

pub enum CaptureEvent<'a> {
    Request(UpstreamRequest<'a>),
    ResponseMetadata(u16, &'a [(String, String)]),
    ResponseError(&'a str),
    ResponseChunk(&'a [u8]),
    WebsocketRequest(UpstreamRequest<'a>),
    WebsocketHandshake(u16, &'a [(String, String)]),
    WebsocketResponse(&'a [u8]),
    /// `RecordAPIWebsocketError`. `cause` is the error's [`Diagnostic`], which Go has no
    /// counterpart for; the request log redacts it before writing.
    WebsocketError {
        stage: &'a str,
        error: &'a str,
        cause: Option<&'a str>,
    },
}

pub trait CaptureObserver: Send + Sync {
    /// `event` of an upstream exchange whose request or socket carried `sent` (none when
    /// the caller does not bind them): an observer that keeps anything of the response
    /// side keeps it [`SentCredentials::scrub`]bed of them (#25).
    fn record(&self, event: CaptureEvent<'_>, sent: &SentCredentials);
    /// [`CaptureEvent::Request`] for a body the caller already holds as [`Bytes`]: an
    /// observer that keeps the body may keep this handle instead of a copy of it.
    fn record_request(&self, info: UpstreamRequest<'_>, body: &Bytes) {
        self.record(
            CaptureEvent::Request(UpstreamRequest {
                body: &body[..],
                ..info
            }),
            &SentCredentials::default(),
        );
    }
    /// Whether response events are kept right now (Go's `requestLogCaptureEnabled`).
    /// An observer that drops them while logging is off says so, so executors need not
    /// buffer data that exists only to be logged.
    fn logs_responses(&self) -> bool {
        true
    }
}

/// Default no-op; providers call this at Go's logging_helpers call sites.
#[derive(Clone, Default)]
pub struct CaptureSink(Option<std::sync::Arc<dyn CaptureObserver>>);

impl CaptureSink {
    pub fn new(observer: std::sync::Arc<dyn CaptureObserver>) -> Self {
        Self(Some(observer))
    }
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }
    /// Whether response chunks reach a log now: an observer is attached and keeps them.
    pub fn logs_responses(&self) -> bool {
        self.0.as_ref().is_some_and(|observer| observer.logs_responses())
    }
    /// [`CaptureObserver::record`] with no values bound: the providers without the #25
    /// guard.
    pub fn record(&self, event: CaptureEvent<'_>) {
        self.record_sent(event, &SentCredentials::default());
    }
    /// [`CaptureObserver::record`] for an exchange whose request or socket carried `sent`.
    pub fn record_sent(&self, event: CaptureEvent<'_>, sent: &SentCredentials) {
        if let Some(observer) = &self.0 {
            observer.record(event, sent);
        }
    }
    /// [`CaptureObserver::record_request`].
    pub fn record_request(&self, info: UpstreamRequest<'_>, body: &Bytes) {
        if let Some(observer) = &self.0 {
            observer.record_request(info, body);
        }
    }
}

/// Capabilities bound to one execution attempt (Go `*registry.ModelInfo` stored under a
/// request metadata key).
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    /// Go's `modelconfig.ResolveModelInfo` snapshot for configured API-key models (the
    /// static definition of the suffix-free upstream name, renamed to it, typed for the
    /// provider, configured thinking normalized, never user-defined), or the static
    /// Codex plan catalog entry for Codex OAuth. `info.raw` carries `is_compat` and
    /// `support_configuration_update` when set; `info.is_compat()` is Go's
    /// `helps.APIKeyModelIsCompat`.
    pub info: crate::catalog::ModelInfo,
    pub source: ResolvedSource,
}

impl ResolvedModel {
    /// Go `ModelInfo.IsCompat` of the bound model (`helps.APIKeyModelIsCompat`).
    pub fn is_compat(&self) -> bool {
        self.info.is_compat()
    }
}

/// Which request metadata key Go stores the binding under. Go's `ResolvedModelInfo`
/// reads either; `ResolvedAPIKeyModelInfo` reads only [`ResolvedSource::ApiKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedSource {
    /// `cliproxy.resolved_api_key_model_info`: a configured API-key model (any
    /// family, OpenAI compatibility included) or an unlisted Codex API-key model.
    ApiKey,
    /// `cliproxy.resolved_codex_oauth_model_info`: a Codex OAuth credential's plan
    /// catalog model.
    CodexOAuth,
    /// `cliproxy.resolved_home_model_info`: Home's definition of the model it
    /// dispatched (Go `attachResolvedHomeModelInfo`); Go's `ResolvedModelInfo` reads it
    /// before the other two.
    Home,
}

impl fmt::Debug for ExecRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecRequest")
            .field("operation", &self.operation)
            .field("source_format", &self.source_format)
            .field("response_format", &self.response_format)
            .field("model", &self.model)
            .field("stream", &self.stream)
            .field("alt", &self.alt)
            .field("execution_session", &self.execution_session)
            .field("derived_session", &self.derived_session)
            .field("request_path", &self.request_path)
            .field(
                "resolved_model",
                &self.resolved_model.as_ref().map(|r| (&r.info.id, r.source)),
            )
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// One framed unit of a streaming response (for SSE: one complete event).
/// An `Err` item is terminal: consumers stop polling after it.
pub type ExecStream = BoxStream<'static, Result<Bytes, ExecError>>;

pub enum ResponseBody {
    Buffered(Bytes),
    Stream(ExecStream),
}

pub struct ExecResponse {
    pub status: u16,
    /// Upstream headers. The server decides which, if any, reach the client.
    pub headers: HeaderMap,
    pub body: ResponseBody,
    /// The stream frames an outbound delivery guard left out of `body` ([`Omissions`]).
    pub omitted: Omissions,
}

/// Whether an outbound delivery guard (the native Codex routes' credential guard, #25)
/// left a frame out of a response's stream. Such a frame was served: the executor
/// processed it as it processes a delivered one, and only its delivery was dropped. So
/// the stream's bootstrap commits on an omitted frame as on a delivered one: an omission
/// never makes the stream empty, and never lets an attempt the upstream served run again
/// on another credential. The default tracks nothing (a response without such a guard).
#[derive(Clone, Default)]
pub struct Omissions(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);

impl Omissions {
    /// A record the guard [`Omissions::omit`]s into, for its response's [`ExecResponse::omitted`].
    pub fn tracked() -> Self {
        Self(Some(std::sync::Arc::default()))
    }

    /// The guard left a served frame out. Set before the stream yields its next item.
    pub fn omit(&self) {
        if let Some(any) = &self.0 {
            any.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Whether a served frame was left out so far.
    pub fn any(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|any| any.load(std::sync::atomic::Ordering::Acquire))
    }
}

/// What a failure says about the attempt, for retry and cooldown decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureScope {
    /// The request itself is bad; retrying with another credential will not help.
    Request,
    /// This credential cannot serve this model right now.
    Model,
    /// This credential is unusable right now (auth, quota, upstream fault).
    Credential,
    /// Connection/transport lifecycle fault: may fail over, must not cool credentials.
    Transport,
}

/// What a WebSocket client receives for a failure. The native Codex routes decide it
/// where they read the provider's frame (docs/codex/CONTRACT.md "Native WebSocket
/// route"); every other route keeps [`Delivery::Classified`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Delivery {
    /// The route's own rendering of `status` and `body`.
    #[default]
    Classified,
    /// The provider's own failure frame, as sent. Boxed: errors are the cold path.
    AsSent(Box<Bytes>),
    /// The frame can name the pooled account or carry its tokens (#6), and so can
    /// `body`: the client gets only the allowlisted subscription-limit event or a silent
    /// close, never a rendering of the frame or of `body`. The frame stays with the
    /// failure, never to be delivered: the outbound credential guard still reads its
    /// original bytes ([`ExecError::original_frame`]), because a member that no reading
    /// keeps, and so `body` lacks, can carry the upstream credential.
    Withheld(WithheldFrame),
    /// The failure, or the frame it would deliver, carries an authentication value the
    /// upstream request or socket that produced it used (the native Codex routes' outbound
    /// credential guard). Nothing derived from it reaches the client: no frame, no
    /// rendering of `body`, no subscription-limit event, no close reason, no passthrough
    /// headers. A WebSocket client gets a silent close, an HTTP client a status-only
    /// error. `status`, `scope` and `body` stay the scheduler's classification. It holds
    /// the values it was checked against, which a log of `body` is scrubbed of
    /// ([`SentCredentials::scrub`]).
    Confidential(SentCredentials),
}

/// The original bytes of a failure frame the client must not receive
/// ([`Delivery::Withheld`]). Its `Debug` shows only the length: the frame can name the
/// pooled account. Boxed: errors are the cold path.
#[derive(Clone, PartialEq, Eq)]
pub struct WithheldFrame(Box<Bytes>);

impl WithheldFrame {
    pub fn new(frame: Bytes) -> Self {
        Self(Box::new(frame))
    }

    pub fn bytes(&self) -> &Bytes {
        &self.0
    }
}

impl fmt::Debug for WithheldFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WithheldFrame({} bytes)", self.0.len())
    }
}

#[derive(Debug, Clone)]
pub struct ExecError {
    pub status: u16,
    pub scope: FailureScope,
    /// Upstream error body (bounded), or a message for locally generated errors.
    pub body: Bytes,
    /// Upstream response headers, for the scheduler and passthrough policy. The server
    /// never emits these by default. Boxed: errors are the cold path.
    pub headers: Box<HeaderMap>,
    /// Scheduler hint parsed from upstream. Not permission to send `Retry-After` downstream.
    pub retry_after: Option<Duration>,
    /// Send status, body and filtered headers to the client unchanged instead of the
    /// route's normal error shape (claude_executor_fast_error.go).
    pub direct: bool,
    /// For a `direct` error, the status the client receives when it differs from
    /// `status`, which stays the scheduler's classification (the Codex native route
    /// delivers the upstream's own status while a usage limit is classified as 429). An
    /// HTTP status is never zero; `NonZeroU16` also keeps this struct its size beside
    /// [`Self::sourced`], so no error type that holds one grows (clippy
    /// `result_large_err`).
    pub delivered_status: Option<std::num::NonZeroU16>,
    /// How a WebSocket client learns of this failure ([`Delivery`]), apart from `status`
    /// and `body`, which stay the scheduler's classification.
    pub delivery: Delivery,
    /// Headers this error hands the client under `requests.passthrough-headers` (Go
    /// `ErrorMessage.Addon`, filled only from errors with `Headers()`: Codex and xAI
    /// WebSocket error frames and stream bootstrap failures). `headers` stays the
    /// classification copy and is never sent, except as a `direct` response's headers.
    pub addon: Option<Box<HeaderMap>>,
    /// Why a transport failed, for the request log only (see [`Diagnostic`]).
    pub diagnostic: Option<Diagnostic>,
    /// The executor's classification from its provider's own sources, which the server's
    /// provider-neutral Go request-fault rules defer to ([`SourcedFault`]). `None` keeps
    /// those rules.
    pub sourced: Option<SourcedFault>,
    /// A definitive OAuth renewal rejection, classified before dropping the raw provider body.
    pub renewal_rejection: Option<RenewalRejection>,
}

/// Terminal reasons for which OAuth renewal cannot recover the current grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenewalRejection {
    RefreshTokenExpired,
    AccountOnHold,
}

impl RenewalRejection {
    pub const fn code(self) -> &'static str {
        match self {
            Self::RefreshTokenExpired => "refresh_token_expired",
            Self::AccountOnHold => "account_on_hold",
        }
    }
}

/// A failure classification an executor read from its own provider's first-party
/// sources. The server's request-fault rules are Go's and provider-neutral; this carries
/// the provider's reading past them for one failure without changing them for any other
/// provider. Only the Codex executor sets it, for the first-party terminal rejections of
/// FP2 (#116, `crate::providers::codex_terminal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourcedFault {
    /// The provider's client never retries it, and it says nothing about the account's
    /// health: the request stops on this account, with no failover, no cooldown and no
    /// token refresh.
    RequestTerminal,
    /// The provider's client retries it, whatever its code names: not a request fault.
    /// Its status keeps its own classification.
    Retryable,
}

impl ExecError {
    pub fn local(status: u16, scope: FailureScope, message: impl Into<String>) -> Self {
        Self {
            status,
            scope,
            body: Bytes::from(message.into()),
            headers: Box::default(),
            retry_after: None,
            direct: false,
            delivered_status: None,
            delivery: Delivery::Classified,
            addon: None,
            diagnostic: None,
            sourced: None,
            renewal_rejection: None,
        }
    }

    /// The provider's own failure frame the client receives as sent
    /// ([`Delivery::AsSent`]).
    pub fn delivered_event(&self) -> Option<&Bytes> {
        match &self.delivery {
            Delivery::AsSent(frame) => Some(frame),
            Delivery::Classified | Delivery::Withheld(_) | Delivery::Confidential(_) => None,
        }
    }

    /// The provider's own failure frame, as the upstream sent it: the frame the client
    /// receives ([`Delivery::AsSent`]) or the one it must not receive
    /// ([`Delivery::Withheld`]). The outbound credential guard reads it; a withheld frame
    /// is never delivered.
    pub fn original_frame(&self) -> Option<&Bytes> {
        match &self.delivery {
            Delivery::AsSent(frame) => Some(frame),
            Delivery::Withheld(frame) => Some(frame.bytes()),
            Delivery::Classified | Delivery::Confidential(_) => None,
        }
    }

    /// Whether the client must get nothing of this failure but a fixed rendering
    /// ([`Delivery::Withheld`] or [`Delivery::Confidential`]).
    pub fn withheld(&self) -> bool {
        matches!(self.delivery, Delivery::Withheld(_) | Delivery::Confidential(_))
    }

    /// Whether this failure carries an upstream authentication value
    /// ([`Delivery::Confidential`]).
    pub fn confidential(&self) -> bool {
        matches!(self.delivery, Delivery::Confidential(_))
    }

    pub fn with_diagnostic(mut self, diagnostic: Diagnostic) -> Self {
        self.diagnostic = Some(diagnostic);
        self
    }
}

/// The evidence behind a transport failure whose client-facing text is fixed: the stage
/// and the library's cause chain, for example `connect (ConnectionRefused): ...`. It is
/// never part of a response, `Display` or `Debug`: only the request log writes it, as
/// `CaptureEvent::WebsocketError::cause`, after redacting credentials and control
/// characters. Library messages can embed URLs, so it is unredacted until then.
// A thin pointer: `ExecError` travels in `Result`s and must stay small.
#[derive(Clone, PartialEq, Eq)]
pub struct Diagnostic(std::sync::Arc<String>);

impl Diagnostic {
    /// Longest diagnostic kept, in bytes.
    pub const MAX: usize = 4096;
    const TRUNCATED: &'static str = " [truncated]";

    /// Keeps at most [`Self::MAX`] bytes, cut at a space so no token (a URL with its
    /// userinfo, a header value) is split where a redactor could no longer recognise it.
    pub fn new(text: impl Into<String>) -> Self {
        let mut text = text.into();
        if text.len() > Self::MAX {
            let mut end = Self::MAX - Self::TRUNCATED.len();
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            end = text[..end].rfind(' ').unwrap_or(0);
            text.truncate(end);
            text.push_str(Self::TRUNCATED);
        }
        Self(std::sync::Arc::new(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Diagnostic(<request log only>)")
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({:?}): {}",
            self.status,
            self.scope,
            String::from_utf8_lossy(&self.body)
        )
    }
}

impl std::error::Error for ExecError {}

/// Orders an executor's admission of new work against the server starting a drain.
#[derive(Default)]
pub(crate) struct DrainAdmission {
    started: tokio_util::sync::CancellationToken,
    gate: std::sync::Mutex<()>,
}

impl DrainAdmission {
    pub(crate) fn start(&self) {
        let _gate = self.gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.started.cancel();
    }

    /// Reserves work and publishes its activity before the start signal can be observed.
    /// The reservation must be synchronous and must not perform the work itself.
    pub(crate) fn admit<T>(&self, reserve: impl FnOnce() -> T) -> Option<T> {
        let _gate = self.gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (!self.is_draining()).then(reserve)
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.started.is_cancelled()
    }

    pub(crate) async fn draining(&self) {
        self.started.cancelled().await;
    }

    pub(crate) async fn run_until_draining<F: Future>(&self, future: F) -> Option<F::Output> {
        self.started.run_until_cancelled(future).await
    }
}

/// A long-lived downstream connection (the Responses WebSocket, `GET /v1/responses`)
/// whose turns can share upstream state. It travels next to an [`ExecRequest`] in
/// `crate::providers::Executors::execute_in_session`. Executors that pool upstream sockets key
/// them by `id` and release them in `Executors::close_session` when the downstream
/// connection ends (Go: execution session id and `CloseExecutionSession`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecSession {
    /// Stable for the whole downstream connection.
    pub id: String,
    /// This turn continues upstream state (`previous_response_id` or `response.append`
    /// passed through unchanged), so it must run on the session's current upstream socket.
    /// An executor that cannot honour that fails with [`ExecError::replay_required`]
    /// instead of opening a fresh connection (Go: `RequiredUpstreamWebsocket`).
    pub continuation: bool,
    /// The Home pick this attempt runs on, when it came from Home (Go
    /// `Options.ExecutionLifecycle`). An executor that pools the upstream socket hands
    /// the pick to it; the pick then lasts as long as the socket.
    pub lease: Option<SessionLease>,
    /// The turn's place in the standalone in-flight counts (`crate::runtime::in_flight`).
    /// The turn counts as running until its response stream ends. An executor whose
    /// stream outlives the requests it answers (Codex response steering) reports through
    /// it when one runs; `None` when nothing counts (Home mode, tests).
    pub activity: Option<TurnActivity>,
}

/// Whether a request runs on a response stream that outlives the requests it answers.
pub trait StreamActivity: Send + Sync {
    /// `running`: the stream owes its client a reply, or holds one the client has not
    /// taken yet. Reported on each change.
    fn running(&self, running: bool);
}

/// A shared [`StreamActivity`], compared by identity.
#[derive(Clone)]
pub struct TurnActivity(pub std::sync::Arc<dyn StreamActivity>);

impl PartialEq for TurnActivity {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TurnActivity {}

impl fmt::Debug for TurnActivity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TurnActivity")
    }
}

/// A Home pick a pooled upstream socket can keep beyond the turn (Go
/// `ExecutionLifecycle` with `Retain`).
pub trait Retainable: Send + Sync {
    /// Go `Bind` + `Retain`: the socket takes the pick over. Home draining the pick runs
    /// `close` once, before the pick is released. False when the pick already ended; the
    /// socket must not be kept then.
    fn retain(&self, close: Box<dyn FnOnce() + Send>) -> bool;
    /// Go `End`: the socket that kept the pick was invalidated, replaced or closed.
    fn end(&self);
}

/// A shared [`Retainable`], compared by identity.
#[derive(Clone)]
pub struct SessionLease(pub std::sync::Arc<dyn Retainable>);

impl SessionLease {
    pub fn same(&self, other: &SessionLease) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl PartialEq for SessionLease {
    fn eq(&self, other: &Self) -> bool {
        self.same(other)
    }
}

impl Eq for SessionLease {}

impl fmt::Debug for SessionLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionLease")
    }
}

impl ExecError {
    /// Body of the replay signal (Go `UpstreamWebsocketReplayRequiredError`).
    pub const REPLAY_REQUIRED: &'static str = r#"{"error":{"message":"upstream transport requires full HTTP replay","type":"server_error","code":"upstream_http_replay_required","status":426}}"#;

    /// A continuation turn lost its upstream socket: the client must resend the full
    /// conversation. Request-scoped: no credential is at fault.
    pub fn replay_required() -> Self {
        Self::local(426, FailureScope::Request, Self::REPLAY_REQUIRED)
    }

    pub fn is_replay_required(&self) -> bool {
        self.status == 426
            && self.scope == FailureScope::Request
            && self.body.as_ref() == Self::REPLAY_REQUIRED.as_bytes()
    }
}
