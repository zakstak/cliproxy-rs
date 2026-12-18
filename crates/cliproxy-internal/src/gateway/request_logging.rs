//! Go request_logging.go / response_writer.go and request_logger_writer.go.
//! Request bodies in these files are intentionally unredacted, as in Go. Headers
//! and URL queries are masked before writing; management routes are never captured.

use crate::text::GoStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use axum::body::{Body, HttpBody};
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use bytes::Bytes;
use chrono::{DateTime, Local, SecondsFormat};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::gateway::management::Management;
use crate::gateway::observability::{RequestId, hide_key, mask_query, mask_upstream_query, redact_upstream_query};
use crate::runtime::Runtime;

const SMALL_BODY: u64 = 1 << 20;
/// What marks a logged request body as a streaming one, for a response without a type.
const STREAM_HINTS: &[&[u8]] = &[b"\"stream\":true", b"\"stream\": true"];
const DEFERRED_BODY: u64 = 32 << 20;
/// The largest zstd window a captured request body is decoded with: 2^23 bytes, 8 MiB,
/// enough for every compression level up to 19 (Go v8.0.67 ad8bdd3f
/// `maxCapturedZstdWindowBytes`). libzstd's own limit is 2^27
/// (`ZSTD_WINDOWLOG_LIMIT_DEFAULT`, 128 MiB), and its streaming decoder allocates the
/// declared window, or for a single-segment frame the declared content size, before it
/// writes a byte. A frame that declares more is not decoded: the log keeps the raw bytes.
/// Only the log's copy is decoded here; the handler reads the request on its own.
const CAPTURE_ZSTD_WINDOW_LOG: u32 = 23;

/// The most decoded bytes a captured request body is logged with: the request's own
/// `server.max-request-body-bytes`, never above `ceiling`. Without a configured limit
/// the ceiling applies, so a small compressed body cannot expand without bound.
fn decoded_limit(configured: Option<u64>, ceiling: u64) -> u64 {
    configured.map_or(ceiling, |limit| limit.min(ceiling))
}
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

tokio::task_local! { static CURRENT: RequestLog; }

pub(crate) fn current() -> Option<RequestLog> {
    CURRENT.try_with(Clone::clone).ok()
}

#[derive(Clone)]
struct Captured;

/// Marks a response from gin's NoRoute equivalents: the management router's fallback
/// and the API router's unregistered-method fallback. An unrouted 404 with no upstream
/// activity and no actionable API error is never logged (Go v8.0.67 4b3f2c7e), so
/// scanners cannot evict real dumps from the `error-logs-max-files` ring.
#[derive(Clone, Copy)]
struct Unrouted;

pub(crate) fn unrouted(mut response: Response) -> Response {
    response.extensions_mut().insert(Unrouted);
    response
}

/// Install at the handler boundary, before axum synthesizes Content-Length or
/// suppresses HEAD bodies. The outer middleware still owns request capture.
pub(crate) async fn response(request: Request, next: Next) -> Response {
    let sink = request.extensions().get::<RequestLog>().cloned();
    let head = request.method() == "HEAD";
    let cors = request.extensions().get::<crate::gateway::management::Cors>().cloned();
    let mut response = next.run(request).await;
    if let Some(cors) = &cors {
        crate::gateway::management::cors_headers(&mut response, cors);
    }
    match sink {
        Some(sink) => capture_response(sink, head, response).await,
        None => response,
    }
}

fn setting<'a>(config: &'a crate::config::Config, key: &str) -> Option<&'a serde_yaml_ng::Value> {
    config.document.get("observability")?.get("logs")?.get(key)
}

#[derive(Clone)]
struct CaptureState {
    rt: Arc<Runtime>,
    dir: PathBuf,
}

/// Install inside access logging so the UUID is already in request extensions.
/// Commercial mode is a construction-time choice, exactly like Go's server.
pub fn router(management: &Arc<Management>, app: axum::Router) -> axum::Router {
    if management
        .rt
        .config()
        .document
        .get("server")
        .and_then(|s| s.get("commercial-mode"))
        .and_then(serde_yaml_ng::Value::as_bool)
        == Some(true)
    {
        return app;
    }
    // Go resolves relative request-log directories against the config directory.
    let dir = if management.log_dir.is_absolute() {
        management.log_dir.clone()
    } else {
        management
            .path
            .parent()
            .unwrap_or(Path::new("."))
            .join(&management.log_dir)
    };
    sweep_spools_at_start(&dir);
    app.layer(axum::middleware::from_fn_with_state(
        CaptureState {
            rt: management.rt.clone(),
            dir,
        },
        capture,
    ))
}

fn eligible(request: &Request, path: &str) -> bool {
    if ["/v0/management", "/v8/management", "/management"]
        .iter()
        .any(|p| path.starts_with(p))
    {
        return false;
    }
    request.method() != "GET"
        || (matches!(path, "/v1/responses" | "/backend-api/codex/responses")
            && request
                .headers()
                .get("upgrade")
                .is_some_and(|v| trim(v.as_bytes()).eq_ignore_ascii_case(b"websocket")))
}

/// Opens the request's log. Nothing here reads the request body: the client-key
/// middlewares hand an admitted request to [`authenticated_body`], so a client that
/// never authenticates cannot hold a connection open by never finishing its body (Go
/// v8.0.67 477605dc, GHSA-j4xx-x47j-7h54).
async fn capture(State(state): State<CaptureState>, mut request: Request, next: Next) -> Response {
    let path = crate::gateway::management::percent_decode(request.uri().path());
    if !eligible(&request, &path) {
        return next.run(request).await;
    }
    let config = state.rt.config();
    let enabled = setting(&config, "request-log").and_then(serde_yaml_ng::Value::as_bool) == Some(true);
    let body_limit = request
        .extensions()
        .get::<crate::gateway::body_limit::Limit>()
        .and_then(|l| l.0);
    let query = mask_query(request.uri().query().unwrap_or_default());
    let url = if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    };
    let id = request
        .extensions()
        .get::<RequestId>()
        .map(|id| id.0.clone())
        .unwrap_or_default();
    let sink = RequestLog(
        Arc::new(Mutex::new(Some(Record {
            state,
            enabled,
            url,
            method: request.method().to_string(),
            id,
            timestamp: Local::now(),
            headers: request.headers().clone(),
            request_body: Section::new(),
            request_undecoded: false,
            request_streams: false,
            body_limit,
            deferred: None,
            body_pending: true,
            status: 200,
            unrouted: false,
            response_headers: HeaderMap::new(),
            response: Section::new(),
            response_body: Section::new(),
            response_spool: None,
            streaming: false,
            stream_capture: StreamCapture::Intact,
            detached: false,
            metadata_ready: false,
            websocket_done: false,
            timeline: None,
            api_timeline: Section::new(),
            api_request: Section::new(),
            deferred_api_request: Vec::new(),
            api_response: Section::new(),
            api_timestamp: None,
            api_errors: Vec::new(),
            upstream: UpstreamCapture::default(),
            redact_sdp: false,
        }))),
        Arc::new(Finished::default()),
    );
    request.extensions_mut().insert(sink.clone());
    let mut guard = Completion(Some(sink.clone()));
    let head = request.method() == "HEAD";
    let response = CURRENT.scope(sink.clone(), next.run(request)).await;
    guard.0 = None;
    capture_response(sink, head, response).await
}

/// The request body capture [`capture`] leaves until client authentication admits the
/// request: the client-key middlewares call this before the handler runs. A body of at
/// most 1 MiB with a declared length, or any body while `request-log` is on, is read
/// whole here and logged as read; any other body is copied to the log as the handler
/// reads it. A request that is never admitted is never read for the log, so its log has
/// no request body. `Err` is the answer when the read stops at
/// `server.max-request-body-bytes`. Runs once per request; later calls do nothing.
pub(crate) async fn authenticated_body(mut request: Request) -> Result<Request, Box<Response>> {
    let Some(sink) = request.extensions().get::<RequestLog>().cloned() else {
        return Ok(request);
    };
    let (enabled, dir, body_limit) = {
        let mut locked = sink.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = locked.as_mut().filter(|record| record.body_pending) else {
            return Ok(request);
        };
        record.body_pending = false;
        (record.enabled, record.state.dir.clone(), record.body_limit)
    };
    let multipart = request.headers().get("content-type").is_some_and(|v| {
        String::from_utf8_lossy(trim(v.as_bytes()))
            .go_lower()
            .starts_with("multipart/form-data")
    });
    let length = request
        .headers()
        .get("content-length")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if enabled || (!multipart && length.is_some_and(|n| n > 0 && n <= SMALL_BODY)) {
        let body = std::mem::replace(request.body_mut(), Body::empty());
        let bytes = match axum::body::to_bytes(body, usize::MAX).await {
            Ok(bytes) => bytes,
            // Go answers before it logs anything.
            Err(error) if crate::gateway::body_limit::is_too_large(&error) => {
                sink.discard();
                return Err(Box::new(crate::gateway::body_limit::too_large()));
            }
            Err(error) => {
                // Preserve the transport error downstream; never turn it into
                // a successful empty body when capture cannot read the input.
                sink.discard();
                *request.body_mut() = Body::from_stream(futures_util::stream::once(async move {
                    Err::<Bytes, _>(io::Error::other(error.to_string()))
                }));
                return Ok(request);
            }
        };
        *request.body_mut() = Body::from(bytes.clone());
        // Eager capture logs what the handler may accept: at most its own decoded limit.
        let limit = decoded_limit(body_limit, crate::gateway::MAX_REQUEST_BYTES as u64);
        let (body, undecoded) = decode_logged_request(Raw::Slice(&bytes), request.headers(), limit, &dir).await;
        // The response decides whether it streams by this, when it has no content type.
        let streams = if request.headers().contains_key("content-encoding") {
            body.contains(STREAM_HINTS).await.unwrap_or(false)
        } else {
            STREAM_HINTS
                .iter()
                .any(|needle| memchr::memmem::find(&bytes, needle).is_some())
        };
        if let Some(record) = sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            (record.request_body, record.request_undecoded) = (body, undecoded);
            record.request_streams = streams;
        }
        return Ok(request);
    }
    if multipart || length == Some(0) || request.body().is_end_stream() {
        return Ok(request);
    }
    let Ok(spool) = Spool::new(&dir) else {
        return Ok(request);
    };
    let deferred = Arc::new(Mutex::new(Deferred {
        spool: Some(spool),
        length,
        read: 0,
        captured: 0,
        eof: false,
        truncated: false,
        failed: false,
    }));
    match sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
        Some(record) => record.deferred = Some(deferred.clone()),
        None => return Ok(request),
    }
    let body = std::mem::replace(request.body_mut(), Body::empty());
    *request.body_mut() = Body::new(RequestBody { body, deferred });
    Ok(request)
}

async fn capture_response(sink: RequestLog, head: bool, mut response: Response) -> Response {
    if response.extensions().get::<Captured>().is_some() {
        return response;
    }
    response.extensions_mut().insert(Captured);
    let mut guard = Completion(Some(sink.clone()));
    let (rt, enabled) = {
        let locked = sink.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = locked.as_ref() else { return response };
        (record.state.rt.clone(), record.enabled)
    };
    let current_enabled = setting(&rt.config(), "request-log").and_then(serde_yaml_ng::Value::as_bool) == Some(true);
    if head && (current_enabled || (!enabled && response.status().as_u16() >= 400 && response.status().as_u16() != 499))
    {
        // Axum strips HEAD bodies after route middleware returns, so a lazy
        // response-body tee would never see these handler writes. Gin logs them
        // before net/http suppresses transport output; collect them here.
        if let Some(record) = sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            record.status = response.status().as_u16();
            record.response_headers = response.headers().clone();
        }
        let body = std::mem::replace(response.body_mut(), Body::empty());
        if let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await {
            if let Some(record) = sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                record.response.append(&record.state.dir, &bytes);
            }
            *response.body_mut() = Body::from(bytes);
        }
    }
    let mut locked = sink.0.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(record) = locked.as_mut() else {
        return response;
    };
    record.status = response.status().as_u16();
    record.unrouted = response.extensions().get::<Unrouted>().is_some();
    record.response_headers = response.headers().clone();
    record.metadata_ready = true;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    record.streaming = current_enabled
        && (content_type.contains("text/event-stream") || (content_type.trim().is_empty() && record.request_streams));
    let chunks = if record.streaming && !head {
        match Spool::new(&record.state.dir) {
            Ok(spool) => match spool.file.try_clone() {
                Ok(file) => {
                    record.response_spool = Some(spool);
                    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(100);
                    tokio::spawn(spool_response(file, rx, sink.clone()));
                    guard.0 = None;
                    Some(tx)
                }
                Err(_) => None,
            },
            Err(_) => None,
        }
    } else {
        None
    };
    // Only the error-only policy is fixed at entry; Go checks current logger
    // enablement on every write, including reloads during a lazy response body.
    let buffer = !enabled && record.status >= 400 && record.status != 499;
    let complete_now = record.detached && record.websocket_done;
    drop(locked);
    if complete_now {
        schedule(sink.clone(), false);
    }
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(ResponseBody {
            body,
            sink,
            guard,
            chunks,
            buffer,
        }),
    )
}

/// Cloneable per-request sink carried in HTTP extensions. Capture helpers must
/// mask upstream credentials before passing preformatted API sections, as in Go.
#[derive(Clone)]
pub struct RequestLog(Arc<Mutex<Option<Record>>>, Arc<Finished>);

/// A busy response should not start a new recording on the pressured filesystem.
pub(crate) fn skip_unadmitted(request: &Request) {
    if let Some(log) = request.extensions().get::<RequestLog>() {
        log.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

#[derive(Default)]
struct Finished {
    done: AtomicBool,
    notify: tokio::sync::Notify,
}

impl RequestLog {
    /// Executors receive this through ExecRequest::capture(); WebSocket owners
    /// can retain it across connection tasks, independently of task-local state.
    pub fn capture_sink(&self) -> crate::execution::CaptureSink {
        crate::execution::CaptureSink::new(Arc::new(self.clone()))
    }

    /// Full middleware UUID (the filename uses its trailing eight characters).
    pub fn request_id(&self) -> String {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default()
    }

    /// Transfer finalization to the connection task before returning HTTP 101.
    /// Returns None for disabled logging, a second detach, or an already finalized
    /// request. This keeps disabled websocket logging free of disk/body capture.
    pub fn detach_websocket(&self) -> Option<WebsocketLog> {
        let mut locked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let record = locked.as_mut()?;
        if !record.enabled || record.detached {
            return None;
        }
        record.detached = true;
        Some(WebsocketLog(Some(self.clone())))
    }

    /// Logs this request's bodies, downstream and upstream, without SDP ICE credentials
    /// (`crate::providers::codex_live::redact_sdp`). The bytes on the wire are unchanged.
    pub fn redact_sdp(&self) {
        if let Some(record) = self.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            record.redact_sdp = true;
        }
    }

    pub fn api_request(&self, bytes: &[u8]) {
        if let Some(record) = self.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            record.api_request.append(&record.state.dir, bytes);
        }
    }

    pub fn api_response(&self, bytes: &[u8], timestamp: DateTime<Local>) {
        if let Some(record) = self.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            record.api_response.append(&record.state.dir, bytes);
            record.api_timestamp.get_or_insert(timestamp);
        }
    }

    pub fn api_websocket_timeline(&self, bytes: &[u8]) {
        if let Some(record) = self.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            record.api_timeline.append(&record.state.dir, bytes);
        }
    }

    /// Go API_RESPONSE_ERROR: actionable upstream failures can force an error
    /// log even when the downstream HTTP response started with 200.
    pub fn api_error(&self, status: u16, message: String) {
        if let Some(record) = self.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            record.api_errors.push((status, message));
        }
    }

    async fn finish(&self, websocket: bool) {
        let record = {
            let mut record = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(record) = record.as_mut() {
                record.websocket_done |= websocket;
            }
            if record
                .as_ref()
                .is_some_and(|r| r.detached && !(r.metadata_ready && r.websocket_done))
            {
                None
            } else {
                record.take()
            }
        };
        if let Some(record) = record {
            record.finish().await;
            self.1.done.store(true, Ordering::Release);
            self.1.notify.notify_waiters();
        }
        if websocket {
            self.finished().await;
        }
    }

    /// Drops the record unlogged and finalizes it, as when request capture cannot read
    /// the body.
    fn discard(&self) {
        let record = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if record.is_some() {
            self.1.done.store(true, Ordering::Release);
            self.1.notify.notify_waiters();
        }
    }

    /// Resolves once this request's capture is finalized: its log written, or its
    /// captured bytes dropped when no log is due. For HTTP that happens in a task of its
    /// own after the response's last byte (or its drop).
    pub async fn finished(&self) {
        loop {
            let notified = self.1.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.1.done.load(Ordering::Acquire) {
                break;
            }
            notified.await;
        }
    }
}

#[derive(Default)]
struct UpstreamCapture {
    attempts: usize,
    deferred_requests: usize,
    deferred_bytes: usize,
    intro: bool,
    status: bool,
    headers: bool,
    body: bool,
    event: bool,
    error: bool,
}

fn commercial_mode(config: &crate::config::Config) -> bool {
    config
        .document
        .get("server")
        .and_then(|s| s.get("commercial-mode"))
        .and_then(serde_yaml_ng::Value::as_bool)
        == Some(true)
}

fn request_log_on(config: &crate::config::Config) -> bool {
    setting(config, "request-log").and_then(serde_yaml_ng::Value::as_bool) == Some(true)
}

impl crate::execution::CaptureObserver for RequestLog {
    fn logs_responses(&self) -> bool {
        let locked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        locked.as_ref().is_some_and(|record| {
            let config = record.state.rt.config();
            !commercial_mode(&config) && request_log_on(&config)
        })
    }

    fn record(&self, event: crate::execution::CaptureEvent<'_>, sent: &crate::execution::SentCredentials) {
        self.capture(event, None, sent);
    }

    fn record_request(&self, info: crate::execution::UpstreamRequest<'_>, body: &Bytes) {
        let info = crate::execution::UpstreamRequest {
            body: &body[..],
            ..info
        };
        self.capture(
            crate::execution::CaptureEvent::Request(info),
            Some(body),
            &crate::execution::SentCredentials::default(),
        );
    }
}

impl RequestLog {
    /// `shared` is the request event's body as the caller holds it: the deferred copy
    /// for an error log keeps a handle to it instead of a copy.
    ///
    /// `sent` are the authentication values the exchange's upstream request or socket
    /// carried (#25): everything recorded here of the exchange, apart from the request
    /// body, is scrubbed of them before it is kept, in memory, spooled or written
    /// ([`crate::execution::SentCredentials::scrub`]). The request body is the client's own
    /// bytes, sent as they came: the upstream's answer is what can carry a value back.
    fn capture(
        &self,
        event: crate::execution::CaptureEvent<'_>,
        shared: Option<&Bytes>,
        sent: &crate::execution::SentCredentials,
    ) {
        use crate::execution::CaptureEvent::*;
        let mut locked = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = locked.as_mut() else { return };
        let config = record.state.rt.config();
        if commercial_mode(&config) {
            return;
        }
        let enabled = request_log_on(&config);
        // Upstream bodies are redacted as they enter the log. The live call handler
        // records each body whole, as one event (bounded by its read limits), so an SDP
        // line never spans two events.
        let redacted;
        let shared = shared.filter(|_| !record.redact_sdp);
        let event = match event {
            Request(info) if record.redact_sdp => {
                redacted = crate::providers::codex_live::redact_sdp(info.body);
                Request(crate::execution::UpstreamRequest {
                    body: &redacted,
                    ..info
                })
            }
            ResponseChunk(chunk) if record.redact_sdp => {
                redacted = crate::providers::codex_live::redact_sdp(chunk);
                ResponseChunk(&redacted)
            }
            event => event,
        };
        match event {
            Request(info) => {
                let capture = &mut record.upstream;
                let (index, limit) = if enabled {
                    let index = capture.attempts + 1;
                    let deferred_requests = capture.deferred_requests;
                    let deferred_bytes = capture.deferred_bytes;
                    *capture = UpstreamCapture {
                        attempts: index,
                        deferred_requests,
                        deferred_bytes,
                        ..Default::default()
                    };
                    (index, info.body.len())
                } else {
                    capture.deferred_requests += 1;
                    let length = info
                        .body
                        .len()
                        .min((DEFERRED_BODY as usize).saturating_sub(capture.deferred_bytes));
                    capture.deferred_bytes += length;
                    (capture.deferred_requests, length)
                };
                let mut head = Vec::new();
                write!(
                    head,
                    "=== API REQUEST {index} ===\nTimestamp: {}\nUpstream URL: {}\n",
                    timestamp(Local::now()),
                    if info.url.is_empty() {
                        String::from("<unknown>")
                    } else {
                        logged_url(&sent.scrub_str(info.url))
                    }
                )
                .unwrap();
                if !info.method.is_empty() {
                    writeln!(head, "HTTP Method: {}", info.method).unwrap();
                }
                upstream_auth(&mut head, &info);
                head.extend_from_slice(b"\nHeaders:\n");
                upstream_headers(&mut head, info.headers);
                head.extend_from_slice(b"\nBody:\n");
                let head = sent.scrub(&head).into_owned();
                let body: &[u8] = if info.body.is_empty() {
                    b"<empty>"
                } else {
                    &info.body[..limit]
                };
                let mut tail = Vec::new();
                if limit < info.body.len() {
                    write!(tail, "\n[API REQUEST BODY TRUNCATED: captured first {limit} bytes]").unwrap();
                }
                tail.extend_from_slice(b"\n\n");
                if enabled {
                    // The body goes straight to the section, so a large one is not
                    // copied into a second buffer first.
                    for part in [&head[..], body, &tail[..]] {
                        record.api_request.append(&record.state.dir, part);
                    }
                } else {
                    // Kept until the exchange ends, possibly for a whole stream: a
                    // handle to the body being sent where the caller gave one and the
                    // log keeps all of it. A slice would keep the whole body alive past
                    // the cap, so a truncated body is copied.
                    let body = match shared {
                        Some(shared) if !shared.is_empty() && limit == shared.len() => shared.clone(),
                        _ => Bytes::copy_from_slice(body),
                    };
                    record
                        .deferred_api_request
                        .extend([Bytes::from(head), body, Bytes::from(tail)]);
                }
            }
            _ if !enabled => {}
            ResponseMetadata(status, headers) => {
                upstream_intro(record);
                let mut part = Vec::new();
                if status > 0 && !record.upstream.status {
                    writeln!(part, "Status: {status}").unwrap();
                    record.upstream.status = true;
                }
                if !record.upstream.headers {
                    part.extend_from_slice(b"Headers:\n");
                    upstream_headers(&mut part, headers);
                    part.push(b'\n');
                    record.upstream.headers = true;
                }
                record.api_response.append(&record.state.dir, &sent.scrub(&part));
            }
            ResponseError(error) => {
                upstream_intro(record);
                let mut part = Vec::new();
                if record.upstream.error {
                    part.push(b'\n');
                }
                writeln!(part, "Error: {}", logged_text(&sent.scrub_str(error))).unwrap();
                record.api_response.append(&record.state.dir, &sent.scrub(&part));
                record.upstream.error = true;
            }
            ResponseChunk(chunk) => {
                let chunk = trim(chunk);
                if chunk.is_empty() {
                    return;
                }
                let scrubbed = sent.scrub(chunk);
                let chunk = &*scrubbed;
                upstream_intro(record);
                let dir = &record.state.dir;
                if !record.upstream.headers {
                    record.api_response.append(dir, b"Headers:\n<none>\n\n");
                    record.upstream.headers = true;
                }
                if !record.upstream.body {
                    record.api_response.append(dir, b"Body:\n");
                } else {
                    record.api_response.append(
                        dir,
                        if record.upstream.event && chunk.starts_with(b"data:") {
                            b"\n"
                        } else {
                            b"\n\n"
                        },
                    );
                }
                record.api_response.append(dir, chunk);
                record.upstream.body = true;
                record.upstream.event = chunk.starts_with(b"event:");
            }
            WebsocketRequest(info) => {
                let mut part = websocket_event("api.websocket.request");
                if !info.url.is_empty() {
                    writeln!(part, "Upstream URL: {}", logged_url(&sent.scrub_str(info.url))).unwrap();
                }
                upstream_auth(&mut part, &info);
                part.extend_from_slice(b"Headers:\n");
                upstream_headers(&mut part, info.headers);
                part.extend_from_slice(b"\nBody:\n");
                let mut part = sent.scrub(&part).into_owned();
                part.extend_from_slice(if info.body.is_empty() { b"<empty>" } else { info.body });
                upstream_timeline(&mut record.api_timeline, &record.state.dir, &part);
            }
            WebsocketHandshake(status, headers) => {
                let mut part = websocket_event("api.websocket.handshake");
                if status > 0 {
                    writeln!(part, "Status: {status}").unwrap();
                }
                part.extend_from_slice(b"Headers:\n");
                upstream_headers(&mut part, headers);
                upstream_timeline(&mut record.api_timeline, &record.state.dir, &sent.scrub(&part));
            }
            WebsocketResponse(payload) => {
                let payload = trim(payload);
                if payload.is_empty() {
                    return;
                }
                record.api_timestamp.get_or_insert_with(Local::now);
                let mut part = websocket_event("api.websocket.response");
                part.extend_from_slice(&sent.scrub(payload));
                upstream_timeline(&mut record.api_timeline, &record.state.dir, &part);
            }
            WebsocketError { stage, error, cause } => {
                record.api_timestamp.get_or_insert_with(Local::now);
                let mut part = websocket_event("api.websocket.error");
                let stage = crate::gateway::gojson::trim(stage);
                if !stage.is_empty() {
                    writeln!(part, "Stage: {stage}").unwrap();
                }
                writeln!(part, "Error: {}", logged_text(&sent.scrub_str(error))).unwrap();
                if let Some(cause) = cause.filter(|c| !c.trim().is_empty()) {
                    writeln!(part, "Cause: {}", logged_cause(cause)).unwrap();
                }
                upstream_timeline(&mut record.api_timeline, &record.state.dir, &sent.scrub(&part));
            }
        }
    }
}

fn upstream_intro(record: &mut Record) {
    if record.upstream.intro {
        return;
    }
    if record.upstream.attempts == 0 {
        record.upstream.attempts = 1;
        record
            .api_request
            .append(&record.state.dir, b"=== API REQUEST 1 ===\n<missing>\n\n");
    }
    let mut part = Vec::new();
    if !record.api_response.is_empty() {
        part.resize(2usize.saturating_sub(record.api_response.trailing()), b'\n');
    }
    write!(
        part,
        "=== API RESPONSE {} ===\nTimestamp: {}\n\n",
        record.upstream.attempts,
        timestamp(Local::now())
    )
    .unwrap();
    record.api_response.append(&record.state.dir, &part);
    record.upstream.intro = true;
}

fn upstream_headers(out: &mut Vec<u8>, headers: &[(String, String)]) {
    if headers.is_empty() {
        out.extend_from_slice(b"<none>\n");
        return;
    }
    let mut headers: Vec<_> = headers.iter().collect();
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, value) in headers {
        write!(out, "{name}: ").unwrap();
        out.extend_from_slice(&masked_header(&name.to_ascii_lowercase(), value.as_bytes()));
        out.push(b'\n');
    }
}

fn upstream_auth(out: &mut Vec<u8>, info: &crate::execution::UpstreamRequest<'_>) {
    let mut parts = Vec::new();
    for (label, value) in [
        ("provider", info.provider),
        ("auth_id", info.auth_id),
        ("label", info.auth_label),
    ] {
        let value = crate::gateway::gojson::trim(value);
        if !value.is_empty() {
            parts.push(format!("{label}={value}"));
        }
    }
    let kind = crate::text::lower_bytes(crate::gateway::gojson::trim(info.auth_type).as_bytes());
    let value = crate::gateway::gojson::trim(info.auth_value);
    if !kind.is_empty() {
        let mut text = format!("type={kind}");
        if kind != "oauth" && !value.is_empty() {
            let value = if kind == "api_key" {
                String::from_utf8_lossy(&hide_key(value.as_bytes())).into_owned()
            } else {
                value.into()
            };
            text.push_str(&format!(" value={value}"));
        }
        parts.push(text);
    }
    if !parts.is_empty() {
        writeln!(out, "Auth: {}", parts.join(", ")).unwrap();
    }
}

fn websocket_event(event: &str) -> Vec<u8> {
    format!("Timestamp: {}\nEvent: {event}\n", timestamp(Local::now())).into_bytes()
}

fn upstream_timeline(out: &mut Section, dir: &Path, part: &[u8]) {
    if !out.is_empty() {
        out.append(dir, b"\n\n");
    }
    out.append(dir, trim(part));
}

/// Connection-owned timeline sink. Explicit `close().await` waits for the durable
/// log; dropping the sink also schedules finalization on client disconnect.
pub struct WebsocketLog(Option<RequestLog>);

impl WebsocketLog {
    /// One timeline part, scrubbed of `sent`: the authentication values of the upstream
    /// request or socket whose answer it records (#25; none for the connection's own
    /// events).
    pub fn append_part(&self, part: &[u8], sent: &crate::execution::SentCredentials) -> io::Result<()> {
        if trim(part).is_empty() {
            return Ok(());
        }
        let scrubbed = sent.scrub(part);
        let part = &*scrubbed;
        if let Some(sink) = &self.0 {
            let mut record = sink.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(record) = record.as_mut() {
                // A section: once its spool fails, it keeps what it saved and drops
                // every later part, so no event follows a damaged one.
                let dir = record.state.dir.clone();
                let timeline = record.timeline.get_or_insert_with(Section::new);
                if !timeline.is_empty() {
                    timeline.append(&dir, b"\n");
                }
                timeline.append(&dir, part);
                if !part.ends_with(b"\n") {
                    timeline.append(&dir, b"\n");
                }
            } else {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "request log finalized"));
            }
        }
        Ok(())
    }

    pub async fn close(mut self) {
        if let Some(sink) = self.0.take() {
            // Disconnect cancellation must not cancel the final delivery itself.
            let _ = tokio::spawn(async move { sink.finish(true).await }).await;
        }
    }
}

impl Drop for WebsocketLog {
    fn drop(&mut self) {
        if let Some(sink) = self.0.take() {
            schedule(sink, true);
        }
    }
}

fn schedule(sink: RequestLog, websocket: bool) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            sink.finish(websocket).await;
        });
    }
}

/// Drain even after a sticky disk error. Only EOF/drop ends capture; never
/// finalize a live HTTP stream merely because its log file could not be written.
async fn spool_response(file: File, mut rx: tokio::sync::mpsc::Receiver<Bytes>, sink: RequestLog) {
    let mut file = tokio::fs::File::from_std(file);
    let mut failed = false;
    while let Some(bytes) = rx.recv().await {
        if !failed && file.write_all(&bytes).await.is_err() {
            failed = true;
        }
    }
    failed |= file.flush().await.is_err();
    drop(file);
    if failed && let Some(record) = sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
        record.stream_capture = StreamCapture::Failed;
    }
    sink.finish(false).await;
}

struct Completion(Option<RequestLog>);
impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(sink) = self.0.take() {
            if let Some(record) = sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                // A handler that panicked before it answered is logged as 500, once
                // (Go v8.0.67 a5795047); a cancelled one keeps Go's default unwritten
                // 200. Either way, release any connection-close waiter even without
                // response headers.
                if std::thread::panicking() && !record.metadata_ready {
                    record.status = 500;
                }
                record.metadata_ready = true;
            }
            schedule(sink, false);
        }
    }
}

struct ResponseBody {
    body: Body,
    sink: RequestLog,
    guard: Completion,
    chunks: Option<tokio::sync::mpsc::Sender<Bytes>>,
    buffer: bool,
}

impl HttpBody for ResponseBody {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &result
            && let Some(bytes) = frame.data_ref()
        {
            if let Some(chunks) = &self.chunks {
                if let Some(record) = self.sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                    record.api_timestamp.get_or_insert_with(Local::now);
                    // Keep only a contiguous prefix. Hold the sender until the body ends
                    // so an overflow cannot finalize a still-open request.
                    if record.stream_capture == StreamCapture::Intact && chunks.try_send(bytes.clone()).is_err() {
                        record.stream_capture = StreamCapture::Truncated;
                    }
                }
            } else if let Some(record) = self.sink.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                // A body that does not stream, or a stream whose spool could not be
                // made: a section, so either keeps at most SECTION_MEMORY in memory.
                let config = record.state.rt.config();
                if self.buffer || setting(&config, "request-log").and_then(serde_yaml_ng::Value::as_bool) == Some(true)
                {
                    record.response.append(&record.state.dir, bytes);
                }
            }
        }
        if matches!(result, Poll::Ready(None | Some(Err(_)))) {
            self.chunks.take();
            if let Some(sink) = self.guard.0.take() {
                schedule(sink, false);
            }
        }
        result
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

struct RequestBody {
    body: Body,
    deferred: Arc<Mutex<Deferred>>,
}
impl HttpBody for RequestBody {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        let mut deferred = self.deferred.lock().unwrap_or_else(PoisonError::into_inner);
        if let Poll::Ready(Some(Ok(frame))) = &result
            && let Some(bytes) = frame.data_ref()
        {
            deferred.read += bytes.len() as u64;
            let length = bytes
                .len()
                .min(DEFERRED_BODY.saturating_sub(deferred.captured) as usize);
            deferred.truncated |= length < bytes.len();
            if !deferred.failed {
                let written = match deferred.spool.as_mut() {
                    Some(spool) => spool.file.write(&bytes[..length]),
                    None => Err(io::Error::other("request body capture already taken")),
                };
                match written {
                    Ok(n) => {
                        deferred.captured += n as u64;
                        deferred.failed = n < length;
                    }
                    Err(_) => deferred.failed = true,
                }
            }
        }
        if matches!(result, Poll::Ready(None)) {
            deferred.eof = true;
        }
        result
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

struct Deferred {
    /// Taken by [`Deferred::take`] when the log is written.
    spool: Option<Spool>,
    length: Option<u64>,
    read: u64,
    captured: u64,
    eof: bool,
    truncated: bool,
    failed: bool,
}
impl Deferred {
    /// The captured body, left in its spool, and the markers the log adds after it.
    /// `None` when the capture failed or was already taken.
    fn take(&mut self) -> Option<(Section, String)> {
        if self.failed {
            return None;
        }
        let mut markers = Vec::new();
        if self.truncated {
            markers.push(format!(
                "[REQUEST BODY TRUNCATED: captured first {} bytes]",
                self.captured
            ));
        }
        if !(self.eof || self.length.is_some_and(|n| self.read >= n)) {
            markers.push(match self.length {
                Some(n) => format!("[REQUEST BODY CAPTURE INCOMPLETE: consumed {} of {n} bytes]", self.read),
                None => format!(
                    "[REQUEST BODY CAPTURE INCOMPLETE: consumed {} bytes from an unknown-length body]",
                    self.read
                ),
            });
        }
        let section = Section::from_spool(self.spool.take()?, self.captured).ok()?;
        Some((section, markers.join("\n")))
    }
}

/// A capture spool: an unnamed file in the log directory. Nothing names it, so the
/// kernel frees it when its last descriptor closes, also when the process is killed: a
/// spool can never outlive the process as a stray file. The log is assembled by copying
/// spools into it, so no spool ever needs a name.
struct Spool {
    file: File,
}

/// Log directories where a test makes every spool creation fail.
#[cfg(test)]
mod failing_spools {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    static DIRS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

    pub(super) fn add(dir: &Path) {
        DIRS.lock().unwrap().insert(dir.to_path_buf());
    }

    pub(super) fn remove(dir: &Path) {
        DIRS.lock().unwrap().remove(dir);
    }

    pub(super) fn contains(dir: &Path) -> bool {
        DIRS.lock().unwrap().contains(dir)
    }
}

/// What a fallback spool is named during the moment between its creation and its
/// removal, where `O_TMPFILE` is unavailable. [`sweep_spools`] removes any such name a
/// killed process left.
const FALLBACK_SPOOL: &str = ".cliproxy-spool-";
/// The chunk spools are copied in.
const SPOOL_CHUNK: usize = 64 << 10;

impl Spool {
    fn new(dir: &Path) -> io::Result<Self> {
        #[cfg(test)]
        if failing_spools::contains(dir) {
            return Err(io::Error::other("spool creation fails in this test"));
        }
        std::fs::create_dir_all(dir)?;
        let file = match unnamed(dir) {
            Ok(file) => file,
            Err(error) if tmpfile_unsupported(&error) => named_then_removed(dir)?,
            Err(error) => return Err(error),
        };
        Ok(Self { file })
    }

    /// Reads the spool from `start`, at most `limit` bytes, without moving the file's
    /// write position.
    fn reader(&self, start: u64, limit: u64) -> SpoolReader<'_> {
        SpoolReader {
            file: &self.file,
            offset: start,
            end: start.saturating_add(limit),
        }
    }

    /// Copies the spool's first `limit` bytes to `out` in bounded chunks, and fails if
    /// the spool holds fewer.
    fn copy_to(&self, limit: u64, out: &mut dyn Write) -> io::Result<()> {
        let mut reader = self.reader(0, limit);
        let mut buffer = vec![0; SPOOL_CHUNK.min(usize::try_from(limit).unwrap_or(SPOOL_CHUNK))];
        let mut copied = 0;
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            out.write_all(&buffer[..n])?;
            copied += n as u64;
        }
        if copied != limit {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "capture spool is shorter than written",
            ));
        }
        Ok(())
    }
}

/// Positional reads of a spool: a reader never moves the position its writer appends at.
struct SpoolReader<'a> {
    file: &'a File,
    offset: u64,
    end: u64,
}

impl Read for SpoolReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let room = usize::try_from(self.end - self.offset).unwrap_or(usize::MAX);
        let want = buffer.len().min(room);
        if want == 0 {
            return Ok(0);
        }
        let n = std::os::unix::fs::FileExt::read_at(self.file, &mut buffer[..want], self.offset)?;
        self.offset += n as u64;
        Ok(n)
    }
}

/// An unnamed file in `dir` (`O_TMPFILE`), owner-only like the logs.
#[cfg(target_os = "linux")]
fn unnamed(dir: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_TMPFILE)
        .mode(0o600)
        .open(dir)
}

#[cfg(not(target_os = "linux"))]
fn unnamed(_: &Path) -> io::Result<File> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// The kernel or filesystem has no `O_TMPFILE` (open(2): `EISDIR` from a kernel
/// without it, `EOPNOTSUPP` from a filesystem without it).
fn tmpfile_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || matches!(
            error.raw_os_error(),
            Some(libc::EISDIR | libc::EOPNOTSUPP | libc::EINVAL)
        )
}

/// The fallback: a named file removed as soon as it is open. Only a process killed in
/// between can leave the name behind, and [`sweep_spools`] removes it at the next start.
fn named_then_removed(dir: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(format!("{FALLBACK_SPOOL}{}.tmp", uuid::Uuid::new_v4()));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    forget_name(&path)?;
    Ok(file)
}

/// Removes a fallback spool's name; a sweep that already removed it did the same.
fn forget_name(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// How old a fallback spool name must be before a sweep removes it. A live process
/// removes the name as soon as the file is open, so an older one belongs to a process
/// that was killed in between.
const STALE_SPOOL: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether `name` is one [`named_then_removed`] makes: the prefix, a UUID as
/// `Uuid::new_v4` writes it, and `.tmp`.
fn fallback_spool_name(name: &str) -> bool {
    name.strip_prefix(FALLBACK_SPOOL)
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .and_then(|id| {
            uuid::Uuid::try_parse(id)
                .ok()
                .filter(|uuid| uuid.hyphenated().to_string() == id)
        })
        .is_some()
}

/// Removes fallback spool names that a killed process left in `dir`: only names
/// [`named_then_removed`] makes, and only once they are [`STALE_SPOOL`] old, so a name
/// another process is about to remove, or any other file, stays.
fn sweep_spools(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(fallback_spool_name) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= STALE_SPOOL);
        if stale {
            let _ = forget_name(&entry.path());
        }
    }
}

/// Sweeps `dir` now and once more when a name left by a kill just before this start
/// has become stale.
fn sweep_spools_at_start(dir: &Path) {
    sweep_spools(dir);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let dir = dir.to_path_buf();
        handle.spawn(async move {
            tokio::time::sleep(STALE_SPOOL * 2).await;
            let _ = tokio::task::spawn_blocking(move || sweep_spools(&dir)).await;
        });
    }
}

/// In-memory bytes an upstream section keeps before it moves to its spool file.
const SECTION_MEMORY: usize = 64 << 10;
/// Long enough for every section header that `section` looks for.
const SECTION_HEAD: usize = 32;

/// An append-only section of the log: the request and response bodies, and the
/// upstream sections (API REQUEST, API RESPONSE, API WEBSOCKET TIMELINE). Go appends
/// these to file-backed sources (request_logging.go attachRequestLogSources), so a long
/// stream or WebSocket session does not grow in memory. Here a section stays in memory
/// until it passes SECTION_MEMORY bytes, then the buffered bytes and everything after
/// them go to its spool. If the spool cannot be written, the section keeps what it
/// saved, drops the rest and says so in the log: Go's writeAttemptResponse falls back to
/// a strings.Builder, which lets a full disk grow the process without bound.
struct Section {
    memory: Vec<u8>,
    spool: Option<Spool>,
    /// Bytes at the start of the spool that belong to the section; a failed write can
    /// leave more after them, which are never read.
    spilled: u64,
    /// Bytes dropped since the spool could not be written.
    lost: u64,
    /// The first SECTION_HEAD bytes of the section.
    head: Vec<u8>,
    /// Newlines at the end of the section.
    trailing: usize,
    /// Every byte so far is whitespace (the section trims to nothing).
    blank: bool,
}

impl Section {
    fn new() -> Self {
        Self {
            memory: Vec::new(),
            spool: None,
            spilled: 0,
            lost: 0,
            head: Vec::new(),
            trailing: 0,
            blank: true,
        }
    }

    /// A section that holds `bytes` in memory, for a buffer that is already
    /// in memory as a whole.
    fn from_vec(bytes: Vec<u8>) -> Self {
        let mut section = Self::new();
        section.track(&bytes);
        section.memory = bytes;
        section
    }

    /// A section made of the first `len` bytes already in `spool`.
    fn from_spool(spool: Spool, len: u64) -> io::Result<Self> {
        let mut section = Self::new();
        let mut reader = spool.reader(0, len);
        let mut buffer = vec![0; SPOOL_CHUNK];
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            section.track(&buffer[..n]);
            section.spilled += n as u64;
        }
        section.spool = Some(spool);
        Ok(section)
    }

    fn is_empty(&self) -> bool {
        self.spilled == 0 && self.memory.is_empty() && self.lost == 0
    }

    /// Newlines at the end of the section as the log shows it.
    fn trailing(&self) -> usize {
        if self.lost > 0 { 0 } else { self.trailing }
    }

    fn track(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let room = SECTION_HEAD.saturating_sub(self.head.len());
        self.head.extend_from_slice(&bytes[..room.min(bytes.len())]);
        let newlines = bytes.iter().rev().take_while(|&&b| b == b'\n').count();
        self.trailing = if newlines == bytes.len() {
            self.trailing + newlines
        } else {
            newlines
        };
        self.blank &= trim(bytes).is_empty();
    }

    fn append(&mut self, dir: &Path, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.track(bytes);
        if self.lost > 0 {
            self.lost += bytes.len() as u64;
        } else if self.memory.len() + bytes.len() <= SECTION_MEMORY {
            self.memory.extend_from_slice(bytes);
        } else if self.spill(dir, bytes).is_err() {
            self.lost = bytes.len() as u64;
        }
    }

    /// Moves the buffered bytes and then `bytes` to the spool. On error, whatever did
    /// not reach the spool is still in memory or in `bytes`.
    fn spill(&mut self, dir: &Path, bytes: &[u8]) -> io::Result<()> {
        if self.spool.is_none() {
            self.spool = Some(Spool::new(dir)?);
        }
        let file = &self.spool.as_ref().unwrap().file;
        // Positional writes: reading the spool never moves where it is appended.
        std::os::unix::fs::FileExt::write_all_at(file, &self.memory, self.spilled)?;
        self.spilled += self.memory.len() as u64;
        // Appends only reach memory while it stays within SECTION_MEMORY, so
        // the kept allocation is bounded too.
        self.memory.clear();
        std::os::unix::fs::FileExt::write_all_at(file, bytes, self.spilled)?;
        self.spilled += bytes.len() as u64;
        Ok(())
    }

    fn write_to(&self, out: &mut dyn Write) -> io::Result<()> {
        if let Some(spool) = self.spool.as_ref().filter(|_| self.spilled > 0) {
            spool.copy_to(self.spilled, out)?;
        }
        out.write_all(&self.memory)?;
        if self.lost > 0 {
            write!(
                out,
                "\n[LOG SECTION INCOMPLETE: {} bytes were dropped because the capture spool could not be written]",
                self.lost
            )?;
        }
        Ok(())
    }

    /// The section's bytes, for a body redacted as a whole (live calls only, which
    /// their own read limits keep small).
    fn to_vec(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        self.write_to(&mut out)?;
        Ok(out)
    }

    /// Reads the section back in bounded chunks: its spool, then what is in memory.
    fn reader(&self) -> io::Result<Pin<Box<dyn tokio::io::AsyncBufRead + Send + '_>>> {
        let Some(spool) = self.spool.as_ref().filter(|_| self.spilled > 0) else {
            return Ok(Box::pin(&self.memory[..]));
        };
        // The clone shares the spool's offset, which section writes never use: they
        // are positional.
        let mut file = spool.file.try_clone()?;
        std::io::Seek::seek(&mut file, io::SeekFrom::Start(0))?;
        let file = tokio::fs::File::from_std(file).take(self.spilled);
        Ok(Box::pin(tokio::io::BufReader::with_capacity(
            SPOOL_CHUNK,
            file.chain(&self.memory[..]),
        )))
    }

    /// Whether the section contains any of `needles`, read in bounded chunks.
    async fn contains(&self, needles: &[&[u8]]) -> io::Result<bool> {
        let longest = needles.iter().map(|n| n.len()).max().unwrap_or(0);
        let mut reader = self.reader()?;
        let mut window = Vec::with_capacity(SPOOL_CHUNK + longest);
        let mut buffer = vec![0; SPOOL_CHUNK];
        loop {
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                return Ok(false);
            }
            // Keep the tail of the previous chunk, so a needle across chunks is found.
            let keep = window.len().min(longest.saturating_sub(1));
            window.drain(..window.len() - keep);
            window.extend_from_slice(&buffer[..n]);
            if needles
                .iter()
                .any(|needle| memchr::memmem::find(&window, needle).is_some())
            {
                return Ok(true);
            }
        }
    }
}

#[derive(PartialEq, Eq)]
enum StreamCapture {
    Intact,
    Truncated,
    Failed,
}

struct Record {
    state: CaptureState,
    enabled: bool,
    url: String,
    method: String,
    id: String,
    timestamp: DateTime<Local>,
    headers: HeaderMap,
    request_body: Section,
    /// The logged request body is still in a `Content-Encoding` the log could not
    /// decode: it holds raw bytes no text redaction can see into.
    request_undecoded: bool,
    /// The request body asks for a stream (`"stream":true`).
    request_streams: bool,
    /// The request's `server.max-request-body-bytes`, if one applied.
    body_limit: Option<u64>,
    deferred: Option<Arc<Mutex<Deferred>>>,
    /// [`authenticated_body`] has not run: nothing has read the body for the log.
    body_pending: bool,
    status: u16,
    /// The response came from a NoRoute fallback ([`Unrouted`]).
    unrouted: bool,
    response_headers: HeaderMap,
    /// The response body while the response runs, unless it streams to
    /// `response_spool`: a body that does not stream, or a stream whose spool could not
    /// be made.
    response: Section,
    /// That body as the log shows it, decoded when the log is written.
    response_body: Section,
    response_spool: Option<Spool>,
    streaming: bool,
    stream_capture: StreamCapture,
    detached: bool,
    metadata_ready: bool,
    websocket_done: bool,
    /// The downstream WebSocket timeline, from its first part.
    timeline: Option<Section>,
    api_timeline: Section,
    api_request: Section,
    deferred_api_request: Vec<Bytes>,
    api_response: Section,
    api_timestamp: Option<DateTime<Local>>,
    api_errors: Vec<(u16, String)>,
    upstream: UpstreamCapture,
    /// Set by the live call handler: bodies are logged without SDP ICE credentials,
    /// upstream ones as they are recorded and downstream ones when the log is written.
    redact_sdp: bool,
}

impl Record {
    async fn finish(mut self) {
        if self.stream_capture == StreamCapture::Failed {
            return;
        }
        let config = self.state.rt.config();
        let enabled = setting(&config, "request-log").and_then(serde_yaml_ng::Value::as_bool) == Some(true);
        let api_error = self.api_errors.iter().any(|(status, message)| {
            let lower = message.go_lower();
            *status != 499 && !lower.contains("context canceled") && !lower.contains("client closed request")
        });
        let error = api_error || (self.status >= 400 && self.status != 499);
        let forced = !self.enabled && error && !enabled;
        if !enabled && !forced {
            return;
        }
        if self.unrouted && self.status == 404 && !api_error && !self.upstream_activity() {
            return;
        }
        if forced && self.api_request.is_empty() {
            self.api_request = Section::from_vec(std::mem::take(&mut self.deferred_api_request).concat());
        }
        let dir = self.state.dir.clone();
        let deferred = (self.deferred.as_ref()).and_then(|d| d.lock().unwrap_or_else(PoisonError::into_inner).take());
        if let Some((body, marker)) = deferred {
            // Decoded from its spool in bounded chunks, never read back whole.
            let limit = decoded_limit(self.body_limit, DEFERRED_BODY);
            let (mut body, undecoded) = decode_logged_request(Raw::Section(body), &self.headers, limit, &dir).await;
            if !marker.is_empty() {
                if !body.is_empty() && body.trailing() == 0 {
                    body.append(&dir, b"\n");
                }
                body.append(&dir, marker.as_bytes());
            }
            (self.request_body, self.request_undecoded) = (body, undecoded);
        }
        let decompress_error = if !self.streaming {
            let raw = Raw::Section(std::mem::replace(&mut self.response, Section::new()));
            let (body, error) = decode_logged(raw, &self.response_headers, false, None, &dir).await;
            self.response_body = body;
            error
        } else {
            // A stream without a spool kept what its section could; a section that lost
            // bytes says so in the log.
            self.response_body = std::mem::replace(&mut self.response, Section::new());
            None
        };
        if self.redact_sdp {
            if self.request_undecoded {
                // Raw compressed SDP would carry its ICE credentials past redaction.
                self.request_body = Section::from_vec(UNDECODED_SDP.to_vec());
            }
            for body in [&mut self.request_body, &mut self.response_body] {
                match body.to_vec() {
                    Ok(bytes) => {
                        if let std::borrow::Cow::Owned(redacted) = crate::providers::codex_live::redact_sdp(&bytes) {
                            *body = Section::from_vec(redacted);
                        }
                    }
                    // Never let an unredacted body through.
                    Err(_) => *body = Section::from_vec(UNREADABLE_SDP.to_vec()),
                }
            }
        }
        if enabled && let Some(home) = self.state.rt.remote_dispatch() {
            if home.available() {
                let mut content = Vec::new();
                if self.format(&mut content, decompress_error).is_ok() {
                    let mut payload = serde_json::Map::new();
                    let mut headers: std::collections::BTreeMap<String, Vec<String>> = Default::default();
                    for (name, value) in logged_request_headers(&self.headers) {
                        headers
                            .entry(name)
                            .or_default()
                            .push(String::from_utf8_lossy(&value).into_owned());
                    }
                    if !headers.is_empty() {
                        payload.insert("headers".into(), serde_json::to_value(headers).unwrap());
                    }
                    if !self.id.trim().is_empty() {
                        payload.insert("request_id".into(), self.id.trim().into());
                    }
                    if !content.is_empty() {
                        payload.insert(
                            "request_log".into(),
                            String::from_utf8_lossy(&content).into_owned().into(),
                        );
                    }
                    if let Err(error) = home
                        .request_log(crate::gateway::gojson::sorted(&payload.into()).into_bytes())
                        .await
                    {
                        tracing::warn!("failed to forward request log to home: {error}");
                    }
                }
            }
            return;
        }
        let max = setting(&config, "error-logs-max-files")
            .and_then(serde_yaml_ng::Value::as_i64)
            .unwrap_or(10);
        let max = if max < 0 { 10 } else { max };
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = self.write(forced, max, decompress_error) {
                tracing::warn!("failed to write request log: {error}");
            }
        })
        .await;
    }

    /// Go `hasRecordedUpstreamActivity`: anything recorded of an upstream exchange.
    fn upstream_activity(&self) -> bool {
        self.upstream.attempts > 0
            || !self.deferred_api_request.is_empty()
            || !self.api_request.is_empty()
            || !self.api_response.is_empty()
            || !self.api_timeline.is_empty()
            || self.timeline.is_some()
    }

    fn write(self, forced: bool, max: i64, decompress_error: Option<String>) -> io::Result<()> {
        std::fs::create_dir_all(&self.state.dir)?;
        let filename = filename(&self.url, &self.id, Local::now(), forced);
        let mut file = unique_file(&self.state.dir, &filename)?;
        self.format(&mut file, decompress_error)?;
        drop(file);
        if forced {
            retain_errors(&self.state.dir, max)?;
        }
        Ok(())
    }

    fn format(&self, out: &mut dyn Write, decompress_error: Option<String>) -> io::Result<()> {
        let websocket = self.timeline.as_ref().is_some_and(|s| !s.is_empty());
        let downstream = if websocket
            || self
                .headers
                .get("upgrade")
                .is_some_and(|v| trim(v.as_bytes()).eq_ignore_ascii_case(b"websocket"))
        {
            "websocket"
        } else {
            "http"
        };
        let http = !self.api_request.blank || !self.api_response.blank;
        let ws = !self.api_timeline.blank;
        let upstream = match (http, ws) {
            (true, true) => "websocket+http",
            (true, false) => "http",
            (false, true) => "websocket",
            _ => "",
        };
        write!(
            out,
            "=== REQUEST INFO ===\nVersion: {}\nURL: {}\nMethod: {}\nDownstream Transport: {downstream}\n",
            concat!("cliproxy-rs-", env!("CARGO_PKG_VERSION")),
            self.url,
            self.method
        )?;
        if !upstream.is_empty() {
            writeln!(out, "Upstream Transport: {upstream}")?;
        }
        write!(out, "Timestamp: {}\n\n\n=== HEADERS ===\n", timestamp(self.timestamp))?;
        for (name, value) in logged_request_headers(&self.headers) {
            write!(out, "{name}: ")?;
            out.write_all(&value)?;
            out.write_all(b"\n")?;
        }
        out.write_all(b"\n\n")?;
        if !websocket {
            out.write_all(b"=== REQUEST BODY ===\n")?;
            self.request_body.write_to(out)?;
            pad(
                out,
                if self.request_body.is_empty() {
                    1
                } else {
                    self.request_body.trailing()
                },
            )?;
        }
        if let Some(timeline) = &self.timeline {
            out.write_all(b"=== WEBSOCKET TIMELINE ===\n")?;
            timeline.write_to(out)?;
            pad(out, timeline.trailing())?;
        }
        section(out, "API WEBSOCKET TIMELINE", &self.api_timeline, None)?;
        section(out, "API REQUEST", &self.api_request, None)?;
        if !self.streaming {
            for (status, error) in &self.api_errors {
                write!(out, "=== API ERROR RESPONSE ===\nHTTP Status: {status}\n{error}")?;
                spacing(out, error.as_bytes())?;
            }
        }
        section(out, "API RESPONSE", &self.api_response, self.api_timestamp)?;
        if websocket {
            return Ok(());
        }
        write!(out, "=== RESPONSE ===\nStatus: {}\n", self.status)?;
        response_headers(out, &self.response_headers)?;
        if let Some(spool) = &self.response_spool
            && self.redact_sdp
        {
            // A live call's response is at most `live::MAX_BODY`; redacting it whole
            // also covers a marker split across written chunks.
            let mut body = Vec::new();
            spool.reader(0, u64::MAX).read_to_end(&mut body)?;
            let body = crate::providers::codex_live::redact_sdp(&body);
            if !(body.starts_with(b"\n") || body.starts_with(b"\r\n")) {
                out.write_all(b"\n")?;
            }
            out.write_all(&body)?;
        } else if let Some(spool) = &self.response_spool {
            let mut input = spool.reader(0, u64::MAX);
            let mut first = [0; 2];
            let n = input.read(&mut first)?;
            if !(first[..n].starts_with(b"\n") || first[..n].starts_with(b"\r\n")) {
                out.write_all(b"\n")?;
            }
            out.write_all(&first[..n])?;
            io::copy(&mut input, out)?;
        } else {
            let head = &self.response_body.head;
            if !(head.starts_with(b"\n") || head.starts_with(b"\r\n")) {
                out.write_all(b"\n")?;
            }
            self.response_body.write_to(out)?;
            if let Some(error) = decompress_error {
                write!(out, "\n[DECOMPRESSION ERROR: {error}]")?;
            }
        }
        if self.stream_capture == StreamCapture::Truncated {
            out.write_all(b"\n[RESPONSE BODY TRUNCATED: capture queue full]\n")?;
        } else if !self.streaming {
            out.write_all(b"\n")?;
        }
        Ok(())
    }
}

fn trim(bytes: &[u8]) -> &[u8] {
    crate::config::go_trim_space(bytes)
}
pub(crate) fn timestamp(at: DateTime<Local>) -> String {
    let text = at.to_rfc3339_opts(SecondsFormat::Nanos, true);
    let zone = &text[29..];
    let fraction = text[20..29].trim_end_matches('0');
    if fraction.is_empty() {
        format!("{}{zone}", &text[..19])
    } else {
        format!("{}.{fraction}{zone}", &text[..19])
    }
}

fn header_name(name: &str) -> String {
    name.split('-')
        .map(|part| {
            let mut bytes = part.as_bytes().to_owned();
            if let Some(first) = bytes.first_mut() {
                first.make_ascii_uppercase();
            }
            String::from_utf8(bytes).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// Written in place of a cookie header value or URL userinfo.
const REDACTED: &str = "<redacted>";

/// Deliberate difference: Go logs Cookie and Set-Cookie values unchanged
/// (util.MaskSensitiveHeaderValue). A session cookie is a credential, so the
/// whole value of any header whose lowercase name contains "cookie" is
/// replaced, on both the masked and the unmasked header sections.
fn cookie(name: &str) -> bool {
    name.contains("cookie")
}

/// Deliberate difference: Go prints upstream URLs unchanged, and a configured
/// base-url can carry credentials. The logged copy replaces any userinfo, also in a
/// scheme-relative `//` URL, and masks sensitive query values the way the downstream
/// URL is masked, with the wider upstream names of [`mask_upstream_query`]; the
/// request itself still goes to the URL as configured.
fn logged_url(url: &str) -> String {
    logged_url_by(url, mask_upstream_query)
}

/// [`logged_url`] with `mask` for the query.
fn logged_url_by(url: &str, mask: fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = url;
    // The authority starts after `scheme://`, or after a scheme-relative `//`.
    let authority_start = if url.starts_with("//") {
        Some(2)
    } else {
        url.find("://")
            .filter(|&i| {
                i > 0
                    && url[..i]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            })
            .map(|i| i + 3)
    };
    if let Some(start) = authority_start {
        out.push_str(&url[..start]);
        rest = &url[start..];
        // Look for '@' up to the first '/', even past a '?' or '#': a
        // password with those characters unescaped still counts as userinfo,
        // and dropping too much is safer than printing a secret.
        let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
        if let Some(at) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push('@');
            rest = &rest[at + 1..];
        }
    }
    let (rest, fragment) = rest.split_at(rest.find('#').unwrap_or(rest.len()));
    match rest.split_once('?') {
        Some((base, query)) => {
            out.push_str(base);
            out.push('?');
            out.push_str(&mask(query));
        }
        None => out.push_str(rest),
    }
    out.push_str(fragment);
    out
}

/// The text of an upstream `Error:` line, with every URL in it masked like
/// [`logged_url`], except that a sensitive query value becomes `<redacted>` whole
/// ([`redact_upstream_query`]): error texts can quote the upstream URL, query key
/// included. A URL
/// starts at its scheme before `://`, or at a `//` that starts a word (a
/// scheme-relative URL), and runs to the next whitespace, quote, angle bracket or
/// backtick, so punctuation after the URL is masked with it. A span that
/// holds a second `//` after its authority (another URL glued to it) is replaced whole.
/// The caller scrubs the values the request carried first, since masking would
/// otherwise leave pieces of them that the scrub no longer recognises. Walks the text
/// once.
fn logged_text(text: &str) -> String {
    let scheme_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("//") {
        let before = rest[..i].chars().next_back();
        let start = if before == Some(':') {
            // The scheme ends at the `:`; it starts after the last non-scheme character.
            rest[..i - 1]
                .char_indices()
                .rev()
                .find(|&(_, c)| !scheme_char(c))
                .map_or(0, |(j, c)| j + c.len_utf8())
        } else if before.is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '[' | '<' | '`' | '=')) {
            i
        } else {
            out.push_str(&rest[..i + 2]);
            rest = &rest[i + 2..];
            continue;
        };
        let after = i + 2;
        let end = rest[after..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '`'))
            .map_or(rest.len(), |j| after + j);
        out.push_str(&rest[..start]);
        let masked = logged_url_by(&rest[start..end], redact_upstream_query);
        // Another URL glued to this one (`https://a/x,https://b/y?token=t`) was not
        // masked as a URL of its own, so the whole span goes.
        let head = masked.find("//").map_or(masked.len(), |j| j + 2);
        if masked[head..].contains("//") {
            out.push_str(REDACTED);
        } else {
            out.push_str(&masked);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Longest `Cause:` value written, in bytes, after redaction.
const MAX_CAUSE: usize = 1024;

/// Addition (docs/DIFFERENCES-FROM-GO.md): the `Cause:` line of an `api.websocket.error`
/// event, a transport diagnostic built from library error texts, which can embed URLs,
/// header lines and arbitrary bytes. Before writing it:
/// - control characters, and whitespace other than a space (tabs, newlines, escapes,
///   NBSP, U+2028 and U+2029), become `\u{..}`, so the text cannot start a log line or
///   section of its own; they still separate words like a space does;
/// - a URL keeps its scheme, host and path: userinfo, query and fragment become
///   `<redacted>`, as does the userinfo of a bare `user:pass@host`, and a path holding
///   another URL or userinfo;
/// - a credential field fails closed. After a credential-like name (`authorization`,
///   `cookie`, `key`, `token`, `secret`, ...) or an auth scheme followed by `:`, in any
///   case and with or without spaces around the colon, as in a header line or JSON, the
///   rest of the diagnostic becomes `<redacted>`: a header or JSON value can hold spaces,
///   quotes and escapes, so its end cannot be found safely. After `name=`, only a
///   single-token value is replaced, up to `&`, `;`, `,` or a closing bracket, or a
///   quoted value without escapes; an empty value, a value that is an auth scheme
///   (`authorization=Bearer x`), or a cookie also fail closed;
/// - the word after a standalone `Bearer`, `Basic`, `Token`, `Negotiate` or `NTLM`
///   (one token68 credential, however much whitespace precedes it) becomes `<redacted>`,
///   and everything after `Digest`, whose value is a list of parameters;
/// - the result is cut to [`MAX_CAUSE`] bytes at a space, after redaction.
///
/// A secret with no marker around it is not recognised. Walks the text once.
fn logged_cause(cause: &str) -> String {
    let mut out = String::with_capacity(cause.len().min(2 * MAX_CAUSE));
    let mut state = CauseState::default();
    let mut rest = cause;
    while out.len() <= MAX_CAUSE {
        let end = rest.find(cause_separator).unwrap_or(rest.len());
        let word = &rest[..end];
        // Repeated whitespace yields empty words, which neither carry nor consume a
        // pending credential.
        if !word.is_empty() && redact_word(word, &mut state, &mut out).is_break() {
            break;
        }
        let Some(separator) = rest[end..].chars().next() else {
            break;
        };
        if separator == ' ' {
            out.push(' ');
        } else {
            out.push_str(&format!("\\u{{{:x}}}", separator as u32));
        }
        rest = &rest[end + separator.len_utf8()..];
    }
    if out.len() > MAX_CAUSE {
        const TRUNCATED: &str = " [truncated]";
        let mut end = MAX_CAUSE - TRUNCATED.len();
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        let end = out[..end].rfind(' ').filter(|&i| i > 0).unwrap_or(end);
        out.truncate(end);
        out.push_str(TRUNCATED);
    }
    out
}

/// What the previous word of a diagnostic leaves for the next one.
#[derive(Default)]
struct CauseState {
    /// It ended in a credential name, so a word starting with `:` or `=` is its value.
    name: bool,
    /// It was a token68 auth scheme, so the next word is a credential.
    scheme: bool,
}

fn cause_separator(c: char) -> bool {
    c.is_whitespace() || c.is_control()
}

/// Appends one whitespace-free word of a diagnostic, redacted. `Break` means a credential
/// field whose end cannot be bounded starts here: `<redacted>` was written for it and
/// everything after it.
fn redact_word(word: &str, state: &mut CauseState, out: &mut String) -> ControlFlow<()> {
    if std::mem::take(&mut state.scheme) {
        out.push_str(REDACTED);
        // `Bearer Bearer x`: the credential is still to come.
        state.scheme = auth_scheme(word);
        return ControlFlow::Continue(());
    }
    if std::mem::take(&mut state.name) && word.starts_with([':', '=']) {
        out.push_str(&word[..1]);
        out.push_str(REDACTED);
        return ControlFlow::Break(());
    }
    let url = url_span(word);
    let (mut emitted, mut at) = (0, 0);
    if url.is_none()
        && let Some(i) = bare_userinfo(word)
    {
        out.push_str(REDACTED);
        (emitted, at) = (i, i);
    }
    let bytes = word.as_bytes();
    while at < word.len() {
        if let Some((start, end)) = url
            && at == start
        {
            out.push_str(&word[emitted..start]);
            out.push_str(&cause_url(&word[start..end]));
            (emitted, at) = (end, end);
            continue;
        }
        let b = bytes[at];
        if matches!(b, b':' | b'=') {
            let name = name_before(word, at);
            if credential_name(name) || auth_scheme(name) {
                out.push_str(&word[emitted..=at]);
                out.push_str(REDACTED);
                let value_end = (b == b'=' && !cookie(&name.to_ascii_lowercase()))
                    .then(|| param_value_end(word, at + 1))
                    .flatten();
                let Some(mut value_end) = value_end else {
                    return ControlFlow::Break(());
                };
                // A URL that starts inside the value goes with it.
                if let Some((start, end)) = url
                    && start > at
                    && start < value_end
                {
                    value_end = value_end.max(end);
                }
                (emitted, at) = (value_end, value_end);
                continue;
            }
        }
        at += 1;
    }
    out.push_str(&word[emitted..]);
    if word
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .eq_ignore_ascii_case("digest")
    {
        out.push(' ');
        out.push_str(REDACTED);
        return ControlFlow::Break(());
    }
    state.scheme = auth_scheme(word);
    state.name = credential_name(name_before(word, word.len()));
    ControlFlow::Continue(())
}

/// The name a `:` or `=` at `at` belongs to: the run of name characters before it,
/// past closing quotes, escapes and brackets (`"key":`, `\"key\":`, `headers[key]=`).
fn name_before(word: &str, at: usize) -> &str {
    let head = word[..at].trim_end_matches(['"', '\'', '\\', ']']);
    let len = head
        .bytes()
        .rev()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        .count();
    &head[head.len() - len..]
}

/// Where a `name=value` value starting at `start` ends, if it is one bounded token: up to
/// `&`, `;`, `,` or a closing bracket, or a quoted value without escapes. `None` when it
/// cannot be bounded within the word: empty (the value follows a space), an auth scheme
/// (`authorization=Bearer x`), or quoted or escaped across a space.
fn param_value_end(word: &str, start: usize) -> Option<usize> {
    let value = &word[start..];
    let (value, len, quotes) = match value.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let body = &value[1..];
            let len = body.find(quote)?;
            (&body[..len], len, 2)
        }
        _ => {
            let len = value
                .find(['&', ';', ',', ')', ']', '}', '"', '\'', '\\'])
                .unwrap_or(value.len());
            if value[len..].starts_with(['"', '\'', '\\']) {
                return None;
            }
            (&value[..len], len, 0)
        }
    };
    if value.contains('\\') || value.trim_matches(|c: char| !c.is_ascii_alphanumeric()).is_empty() || auth_scheme(value)
    {
        return None;
    }
    Some(start + len + quotes)
}

/// `Bearer`, `Basic` and the other HTTP auth schemes a header value starts with.
fn auth_scheme(token: &str) -> bool {
    let word = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    ["bearer", "basic", "digest", "negotiate", "ntlm", "token"]
        .iter()
        .any(|scheme| word.eq_ignore_ascii_case(scheme))
}

/// A header or parameter name whose value is a credential.
fn credential_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "auth",
        "cookie",
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "credential",
        "session",
        "signature",
    ]
    .iter()
    .any(|word| name.contains(word))
}

/// The `@` of `user:pass@host` outside a URL.
fn bare_userinfo(token: &str) -> Option<usize> {
    let at = token.rfind('@')?;
    token[..at].contains(':').then_some(at)
}

/// The URL in a word, from its scheme up to closing punctuation (`for uri (...):`).
fn url_span(word: &str) -> Option<(usize, usize)> {
    let separator = word.find("://")?;
    let start = word[..separator]
        .bytes()
        .rposition(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
        .map_or(0, |i| i + 1);
    let trimmed = word[start..].trim_end_matches([')', ']', '>', '"', '\'', ',', ';', ':', '.']);
    Some((start, start + trimmed.len()))
}

/// A URL in a diagnostic: scheme, host and path only.
fn cause_url(url: &str) -> String {
    let (lead, mut rest) = url.split_at(url.find("://").expect("a URL") + 3);
    let mut out = lead.to_owned();
    // Userinfo up to the first `/`, even past `?` or `#`, as in `logged_url`.
    let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
    if let Some(at) = authority.rfind('@') {
        out.push_str(REDACTED);
        out.push('@');
        rest = &rest[at + 1..];
    }
    let (rest, query) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    out.push_str(host);
    // A path holding another URL or userinfo (`/redirect/https://u:p@host`).
    if path.contains("://") || bare_userinfo(path).is_some() {
        out.push('/');
        out.push_str(REDACTED);
    } else {
        out.push_str(path);
    }
    if let Some(separator) = query.chars().next() {
        out.push(separator);
        out.push_str(REDACTED);
    }
    out
}

fn masked_header(name: &str, value: &[u8]) -> Vec<u8> {
    if cookie(name) {
        return REDACTED.as_bytes().to_vec();
    }
    if name.contains("authorization") {
        let trimmed = trim(value);
        if let Some(i) = trimmed.iter().position(|b| *b == b' ') {
            return [&trimmed[..i + 1], &hide_key(&trimmed[i + 1..])].concat();
        }
        return hide_key(value);
    }
    if ["api-key", "apikey", "token", "secret"]
        .iter()
        .any(|key| name.contains(key))
    {
        hide_key(value)
    } else {
        value.to_vec()
    }
}

/// Both the formatted request log and Home's separate header map use these values.
fn logged_request_headers(headers: &HeaderMap) -> impl Iterator<Item = (String, Vec<u8>)> {
    headers.iter().map(|(name, value)| {
        let name = name.as_str();
        (header_name(name), masked_header(name, value.as_bytes()))
    })
}

fn response_headers(out: &mut dyn Write, headers: &HeaderMap) -> io::Result<()> {
    for (name, value) in headers {
        write!(out, "{}: ", header_name(name.as_str()))?;
        if cookie(name.as_str()) {
            out.write_all(REDACTED.as_bytes())?;
        } else {
            out.write_all(value.as_bytes())?;
        }
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn spacing(out: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
    pad(
        out,
        if bytes.is_empty() {
            1
        } else {
            bytes.iter().rev().take_while(|&&b| b == b'\n').count()
        },
    )
}

fn pad(out: &mut dyn Write, trailing: usize) -> io::Result<()> {
    for _ in trailing..3 {
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn section(out: &mut dyn Write, name: &str, bytes: &Section, at: Option<DateTime<Local>>) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    if !bytes.head.starts_with(format!("=== {name}").as_bytes()) {
        writeln!(out, "=== {name} ===")?;
        if let Some(at) = at {
            writeln!(out, "Timestamp: {}", timestamp(at))?;
        }
    }
    bytes.write_to(out)?;
    pad(out, bytes.trailing())
}

fn filename(url: &str, id: &str, at: DateTime<Local>, error: bool) -> String {
    let path = url
        .split('?')
        .next()
        .unwrap_or_default()
        .strip_prefix('/')
        .unwrap_or(url.split('?').next().unwrap_or_default());
    let mut sanitized = String::new();
    for ch in path.chars() {
        let ch = if matches!(
            ch,
            '/' | ':' | '<' | '>' | '"' | '|' | '?' | '*' | ' ' | '\t' | '\n' | '\r' | '\x0c'
        ) {
            '-'
        } else {
            ch
        };
        if ch != '-' || !sanitized.ends_with('-') {
            sanitized.push(ch);
        }
    }
    let path = sanitized.trim_matches('-');
    let path = if path.is_empty() { "root" } else { path };
    let id = if id.is_empty() {
        NEXT_ID.fetch_add(1, Ordering::Relaxed).wrapping_add(1).to_string()
    } else {
        id[id.len().saturating_sub(8)..].to_owned()
    };
    format!(
        "{}{path}-{}-{id}.log",
        if error { "error-" } else { "" },
        at.format("%Y-%m-%dT%H%M%S")
    )
}

fn unique_file(dir: &Path, filename: &str) -> io::Result<File> {
    let (prefix, id) = filename
        .trim_end_matches(".log")
        .rsplit_once('-')
        .unwrap_or((filename, ""));
    for index in 0..=1000 {
        let name = if index == 0 {
            filename.to_owned()
        } else {
            format!("{prefix}_{index}-{id}.log")
        };
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        // Deliberate difference: Go creates request logs 0644. They hold prompts and
        // responses, so only the owner may read them, like the spool files above.
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(dir.join(name)) {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "too many conflicting log files for {filename}"
    )))
}

fn retain_errors(dir: &Path, max: i64) -> io::Result<()> {
    if max <= 0 {
        return Ok(());
    }
    let mut files = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("error-") || !name.ends_with(".log") {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            if metadata.is_dir() {
                return None;
            }
            Some((metadata.modified().ok(), entry.path()))
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    for (_, path) in files.into_iter().skip(max as usize) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

/// What a redacted log shows for a body it could not read back to redact.
const UNREADABLE_SDP: &[u8] = b"[BODY OMITTED: it could not be read back, so its SDP could not be redacted]";

/// What a redacted request log shows for a body it could not decode.
const UNDECODED_SDP: &[u8] =
    b"[REQUEST BODY OMITTED: its Content-Encoding could not be decoded, so its SDP could not be redacted]";

/// A captured body to decode for the log.
enum Raw<'a> {
    /// Bytes the request still holds; the log keeps a copy only in its section.
    Slice(&'a [u8]),
    Section(Section),
}

impl Raw<'_> {
    fn is_empty(&self) -> bool {
        match self {
            Self::Slice(bytes) => bytes.is_empty(),
            Self::Section(section) => section.is_empty(),
        }
    }

    fn reader(&self) -> io::Result<Pin<Box<dyn tokio::io::AsyncBufRead + Send + '_>>> {
        match self {
            Self::Slice(bytes) => Ok(Box::pin(*bytes)),
            Self::Section(section) => section.reader(),
        }
    }

    /// The raw bytes as the log's section.
    fn keep(self, dir: &Path) -> Section {
        match self {
            Self::Slice(bytes) => {
                let mut section = Section::new();
                section.append(dir, bytes);
                section
            }
            Self::Section(section) => section,
        }
    }
}

/// A captured request body as the log shows it, decoded to at most `limit` bytes, and
/// whether it is still encoded (unsupported encoding, refused window, corrupt data).
async fn decode_logged_request(raw: Raw<'_>, headers: &HeaderMap, limit: u64, dir: &Path) -> (Section, bool) {
    let (body, _, undecoded) = decode_body(raw, headers, true, Some(limit), dir).await;
    (body, undecoded)
}

/// A captured response body as the log shows it, and the decompression error Go writes.
async fn decode_logged(
    raw: Raw<'_>,
    headers: &HeaderMap,
    request: bool,
    limit: Option<u64>,
    dir: &Path,
) -> (Section, Option<String>) {
    let (body, error, _) = decode_body(raw, headers, request, limit, dir).await;
    (body, error)
}

/// Shared decoder; the flag is true when encoded bytes come back undecoded. Each stage
/// streams through the decoder into a section, which spools all but its first
/// SECTION_MEMORY bytes, so a large body is never held whole in memory.
async fn decode_body(
    raw: Raw<'_>,
    headers: &HeaderMap,
    request: bool,
    limit: Option<u64>,
    dir: &Path,
) -> (Section, Option<String>, bool) {
    let encoding = if request {
        // Repeated fields form one ordered coding list. Invalid fields must not
        // look absent: their bytes may still conceal SDP credentials.
        let mut encoding = String::new();
        for value in headers.get_all("content-encoding") {
            let Ok(value) = value.to_str() else {
                return (raw.keep(dir), None, true);
            };
            for coding in value.split(',') {
                let coding = coding.trim();
                if coding.is_empty() {
                    return (raw.keep(dir), None, true);
                }
                if !encoding.is_empty() {
                    encoding.push(',');
                }
                encoding.push_str(coding);
            }
        }
        encoding
    } else {
        headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    if raw.is_empty() || encoding.is_empty() {
        return (raw.keep(dir), None, false);
    }
    // Go's response logger accepts one exact encoding, not stacked encodings.
    if !request
        && !matches!(
            encoding.to_ascii_lowercase().as_str(),
            "gzip" | "deflate" | "br" | "zstd"
        )
    {
        return (raw.keep(dir), None, true);
    }
    let stages: Vec<String> = encoding
        .split(',')
        .rev()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    // The output of the stages so far; `None` while it is still `raw`.
    // A body whose capture already lost bytes is not decoded: the log keeps what it has,
    // with its marker.
    if matches!(&raw, Raw::Section(section) if section.lost > 0) {
        return (raw.keep(dir), None, true);
    }
    let mut body: Option<Section> = None;
    for (stage, encoding) in stages.iter().enumerate() {
        if matches!(encoding.as_str(), "" | "identity") {
            continue;
        }
        let supported = matches!(encoding.as_str(), "zstd" | "gzip" | "x-gzip")
            || (!request && matches!(encoding.as_str(), "deflate" | "br"));
        if !supported {
            return (raw.keep(dir), None, true);
        }
        let decoded = {
            let input = match &body {
                Some(section) => section.reader(),
                None => raw.reader(),
            };
            match input {
                Ok(input) => decode_stage(input, encoding, request, limit, dir).await,
                Err(error) => Err(error),
            }
        };
        let (mut output, over) = match decoded {
            Ok(decoded) => decoded,
            Err(error) => {
                // ponytail: M4-0254 accepted partial: malformed Brotli can withhold
                // partial decoded bytes that Go accepts, and codec diagnostic text
                // differs. Keep the complete raw fallback; port decoder edge behavior
                // and Go's error classifier only if exact corrupt-stream logs are needed.
                return (
                    raw.keep(dir),
                    (!request).then(|| format!("failed to decompress {encoding} data: {error}")),
                    true,
                );
            }
        };
        if over {
            if output.trailing() == 0 {
                output.append(dir, b"\n");
            }
            output.append(dir, b"[DECOMPRESSED REQUEST BODY TRUNCATED]");
            // Cut short before an outer encoding was undone: still encoded.
            let encoded = stages[stage + 1..]
                .iter()
                .any(|e| !matches!(e.as_str(), "" | "identity"));
            return (output, None, encoded);
        }
        // An intermediate stage that lost bytes to its spool would feed the next decoder
        // a prefix that can decode cleanly: keep the raw body instead, still encoded.
        let later = stages[stage + 1..]
            .iter()
            .any(|e| !matches!(e.as_str(), "" | "identity"));
        if output.lost > 0 && later {
            return (
                raw.keep(dir),
                (!request)
                    .then(|| format!("failed to decompress {encoding} data: the capture spool could not be written")),
                true,
            );
        }
        body = Some(output);
    }
    (body.unwrap_or_else(|| raw.keep(dir)), None, false)
}

/// Streams one decoding stage into a section, at most `limit` bytes of it; the flag is
/// true when the stage had more.
async fn decode_stage(
    input: Pin<Box<dyn tokio::io::AsyncBufRead + Send + '_>>,
    encoding: &str,
    request: bool,
    limit: Option<u64>,
    dir: &Path,
) -> io::Result<(Section, bool)> {
    use async_compression::tokio::bufread::{BrotliDecoder, DeflateDecoder, GzipDecoder, ZstdDecoder};
    let mut reader: Pin<Box<dyn AsyncRead + Send + '_>> = match encoding {
        "zstd" => {
            let mut decoder = if request {
                let window = async_compression::zstd::DParameter::window_log_max(CAPTURE_ZSTD_WINDOW_LOG);
                ZstdDecoder::with_params(input, &[window])
            } else {
                ZstdDecoder::new(input)
            };
            decoder.multiple_members(true);
            Box::pin(decoder)
        }
        // Requests and responses; only a request may use the `x-gzip` alias, as the
        // handler's decoder accepts it (a response allows the exact list above).
        "gzip" | "x-gzip" => {
            let mut decoder = GzipDecoder::new(input);
            decoder.multiple_members(true);
            Box::pin(decoder)
        }
        "deflate" => Box::pin(DeflateDecoder::new(input)),
        _ => Box::pin(BrotliDecoder::new(input)),
    };
    let mut output = Section::new();
    let mut buffer = vec![0; SPOOL_CHUNK];
    let mut produced: u64 = 0;
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            return Ok((output, false));
        }
        let room = limit.map_or(n, |limit| {
            usize::try_from(limit - produced).map_or(n, |room| room.min(n))
        });
        output.append(dir, &buffer[..room]);
        produced += room as u64;
        if room < n {
            return Ok((output, true));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::response::IntoResponse;
    use tower_service::Service;

    /// A file every write to fails, on any OS (Linux-only `/dev/full` is not needed).
    fn unwritable(dir: &Path) -> File {
        let path = dir.join("unwritable");
        File::create(&path).unwrap();
        File::options().read(true).open(path).unwrap()
    }

    fn management(dir: &Path, enabled: bool, commercial: bool) -> Arc<Management> {
        let config = crate::config::Config::parse(&format!(
            "observability: {{logs: {{request-log: {enabled}}}}}\nserver: {{commercial-mode: {commercial}}}\n"
        ))
        .unwrap();
        let rt = Arc::new(crate::gateway::testing::runtime(
            config,
            Vec::new(),
            crate::providers::Executors {
                claude: crate::providers::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
                codex: Default::default(),
                meta: Default::default(),
                xai: Default::default(),
            },
        ));
        Management::with_options(
            rt,
            dir.join("config.yaml"),
            crate::gateway::management::Options {
                log_dir: Some(dir.to_owned()),
                management_password: Some(String::new()),
                ..Default::default()
            },
        )
    }

    /// `app` behind client-key authentication, as the API serves it: an admitted
    /// request reaches [`authenticated_body`] before its handler.
    fn authed(app: axum::Router) -> axum::Router {
        app.layer(axum::middleware::from_fn(|request: Request, next: Next| async move {
            match authenticated_body(request).await {
                Ok(request) => next.run(request).await,
                Err(response) => *response,
            }
        }))
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cpa-request-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The production decoder over an in-memory body, read back whole for assertions.
    async fn decode_request(raw: Vec<u8>, headers: &HeaderMap, limit: u64) -> (Vec<u8>, bool) {
        let dir = scratch();
        let (body, undecoded) = decode_logged_request(Raw::Slice(&raw), headers, limit, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
        (contents(&body), undecoded)
    }

    async fn decode(raw: Vec<u8>, headers: &HeaderMap, request: bool, limit: Option<u64>) -> (Vec<u8>, Option<String>) {
        let dir = scratch();
        let (body, error) = decode_logged(Raw::Slice(&raw), headers, request, limit, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
        (contents(&body), error)
    }

    fn spool_bytes(spool: &Spool) -> Vec<u8> {
        let mut bytes = Vec::new();
        spool.reader(0, u64::MAX).read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn contents(section: &Section) -> Vec<u8> {
        let mut out = Vec::new();
        section.write_to(&mut out).unwrap();
        out
    }

    fn logs(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "log"))
            .collect()
    }

    #[tokio::test]
    async fn upstream_capture_retains_events_metadata_and_redacts_authentication() {
        use crate::execution::{CaptureEvent::*, UpstreamRequest};
        assert!(!crate::execution::CaptureSink::default().enabled());
        assert!(!crate::execution::CaptureSink::default().logs_responses());
        for kind in ["http", "missing", "websocket", "disabled", "oauth", "reload"] {
            let case = serde_json::json!({"kind": kind});
            let dir = scratch();
            let state = management(&dir, case["kind"] != "disabled" && case["kind"] != "reload", false);
            let rt = state.rt.clone();
            let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
                let case = case.clone();
                let rt = rt.clone();
                async move {
                    let sink = log.capture_sink();
                    let headers = [
                        ("Authorization".into(), "Bearer 1234567890".into()),
                        ("X-Token".into(), "abcdefghi".into()),
                        ("Z-Header".into(), "first".into()),
                        ("Z-Header".into(), "second".into()),
                    ];
                    let response_headers = [("X-Secret".into(), "1234567890".into())];
                    let info = |oauth, empty| UpstreamRequest {
                        url: "https://fixture.invalid/private",
                        method: "POST",
                        headers: &headers,
                        body: if empty { b"" } else { b"request body" },
                        provider: " codex ",
                        auth_id: " fixture-id ",
                        auth_label: " fixture-label ",
                        auth_type: if oauth { "oauth" } else { " API_KEY " },
                        auth_value: if oauth { "never-print-oauth" } else { " 1234567890 " },
                    };
                    let kind = case["kind"].as_str().unwrap();
                    // Executors skip buffering response-only log data on this signal.
                    let logging = !matches!(kind, "disabled" | "reload");
                    assert_eq!(sink.logs_responses(), logging, "{kind}: responses logged");
                    if !matches!(kind, "missing" | "websocket") {
                        sink.record(Request(info(kind == "oauth", false)));
                    }
                    if kind == "websocket" {
                        sink.record(WebsocketRequest(info(false, false)));
                        sink.record(WebsocketHandshake(101, &response_headers));
                        sink.record(WebsocketResponse(b"  {\"type\":\"response.created\"} \n"));
                        sink.record(WebsocketError {
                            stage: " read ",
                            error: "fixture disconnect",
                            cause: None,
                        });
                    } else {
                        if kind == "reload" {
                            rt.publish_config(
                                crate::config::Config::parse("observability: {logs: {request-log: true}}\n").unwrap(),
                            );
                            assert!(sink.logs_responses(), "reload: responses logged");
                        }
                        sink.record(ResponseMetadata(201, &response_headers));
                        sink.record(ResponseMetadata(202, &[("Ignored".into(), "yes".into())]));
                        sink.record(ResponseChunk(b"  event: first\n"));
                        sink.record(ResponseChunk(b"data: {\"a\":1}\n"));
                        sink.record(ResponseChunk(b"\n data: second \n"));
                        sink.record(ResponseError("fixture error"));
                        sink.record(ResponseError("second error"));
                        if kind == "http" {
                            sink.record(Request(info(true, true)));
                            sink.record(ResponseError("failed before response"));
                        }
                    }
                    let locked = log.0.lock().unwrap();
                    let record = locked.as_ref().unwrap();
                    for (name, bytes) in [
                        (
                            "request",
                            if kind == "disabled" {
                                record.deferred_api_request.concat()
                            } else {
                                contents(&record.api_request)
                            },
                        ),
                        ("response", contents(&record.api_response)),
                        ("timeline", contents(&record.api_timeline)),
                    ] {
                        let text = std::str::from_utf8(&bytes).unwrap();
                        let expected_empty = match (kind, name) {
                            ("websocket", "request" | "response") => true,
                            ("disabled", "response" | "timeline") => true,
                            (_, "timeline") => kind != "websocket",
                            _ => false,
                        };
                        assert_eq!(text.is_empty(), expected_empty, "{kind} {name}: {text}");
                        if !expected_empty {
                            if name == "request" && !matches!(kind, "missing" | "reload") {
                                for field in ["https://fixture.invalid/private", "POST", "request body"] {
                                    assert!(text.contains(field), "{kind}: {field}: {text}");
                                }
                            }
                            if name == "response" {
                                for field in [
                                    "201",
                                    "event: first",
                                    "data: {\"a\":1}",
                                    "second",
                                    "fixture error",
                                    "second error",
                                ] {
                                    assert!(text.contains(field), "{kind}: {field}: {text}");
                                }
                            }
                            if name == "timeline" {
                                for field in ["response.created", "fixture disconnect", "101", "request body"] {
                                    assert!(text.contains(field), "{field}: {text}");
                                }
                            }
                            assert!(!text.contains("1234567890"), "unmasked credential: {text}");
                        }
                        assert!(!String::from_utf8_lossy(&bytes).contains("never-print-oauth"));
                    }
                    "ok"
                }
            });
            let mut app = router(&state, authed(app));
            let response = app
                .call(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/fixture")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    struct HomeLogs {
        available: bool,
        logs: Mutex<Vec<Vec<u8>>>,
        gate: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
    }
    impl crate::gateway::remote::RemoteDispatch for HomeLogs {
        fn available(&self) -> bool {
            self.available
        }
        fn dispatch(
            &self,
            _: crate::gateway::remote::RemoteRequest,
        ) -> futures_util::future::BoxFuture<
            '_,
            Result<crate::gateway::remote::RemoteGrant, crate::gateway::remote::RemoteError>,
        > {
            Box::pin(async { panic!("no dispatch") })
        }
        fn models(
            &self,
            _: Vec<(String, String)>,
            _: Vec<(String, String)>,
        ) -> futures_util::future::BoxFuture<'_, Result<Vec<u8>, crate::gateway::remote::ModelsError>> {
            Box::pin(async { Err(crate::gateway::remote::ModelsError::Unavailable) })
        }
        fn request_log(&self, payload: Vec<u8>) -> futures_util::future::BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if let Some(gate) = &self.gate {
                    gate.0.notify_one();
                    gate.1.notified().await;
                }
                self.logs.lock().unwrap().push(payload);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn home_forwards_full_logs_but_forced_errors_remain_local() {
        for (enabled, available) in [(true, true), (true, false), (false, true)] {
            let dir = scratch();
            let state = management(&dir, enabled, false);
            let home = Arc::new(HomeLogs {
                available,
                logs: Mutex::new(Vec::new()),
                gate: None,
            });
            state.rt.set_remote_dispatch(Some(home.clone()));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
                let _ = tx.send(log);
                async { (StatusCode::INTERNAL_SERVER_ERROR, "fixture error") }
            });
            let mut app = router(&state, authed(app));
            let mut request = HttpRequest::builder()
                .method("POST")
                .uri("/fixture")
                .header("authorization", "Bearer 1234567890")
                .header("x-api-key", "ab")
                .header("cookie", "sid=first-session")
                .header("cookie", "sid=second-session")
                .header("x-trace", "first")
                .header("x-trace", "second")
                .body(Body::empty())
                .unwrap();
            request.extensions_mut().insert(RequestId("fixture-request-id".into()));
            let response = app.call(request).await.unwrap();
            axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            // The handler ran inside `app.call`, so its log is already queued.
            let log = rx.try_recv().expect("handler sent its RequestLog");
            // The log is finalized in a spawned task after the body ends: forwarded to
            // Home, or written on the blocking pool. Wait for that task, not a fixed time,
            // so the counts below are final.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            while !log.1.done.load(Ordering::Acquire) {
                assert!(tokio::time::Instant::now() < deadline, "request log never finalized");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let captured = home.logs.lock().unwrap();
            assert_eq!(captured.len(), usize::from(enabled && available));
            assert_eq!(logs(&dir).len(), usize::from(!enabled));
            if let Some(payload) = captured.first() {
                let payload: serde_json::Value = serde_json::from_slice(payload).unwrap();
                assert_eq!(payload["request_id"], "fixture-request-id");
                let headers = &payload["headers"];
                assert_eq!(headers["Authorization"][0], "Bearer 1234...7890");
                assert_eq!(headers["X-Api-Key"][0], "...");
                assert_eq!(headers["Cookie"], serde_json::json!([REDACTED, REDACTED]));
                assert_eq!(headers["X-Trace"], serde_json::json!(["first", "second"]));
                let content = payload["request_log"].as_str().unwrap();
                assert!(content.contains("Authorization: Bearer 1234...7890"));
                assert!(content.contains("X-Api-Key: ..."));
                assert_eq!(content.matches("Cookie: <redacted>").count(), 2);
                assert!(content.contains(
                    "=== RESPONSE ===\nStatus: 500\nContent-Type: text/plain; charset=utf-8\n\nfixture error\n"
                ));
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn served_composition_captures_before_head_stripping_and_length_inference() {
        let dir = scratch();
        let state = management(&dir, true, false);
        let rest = axum::Router::new().route(
            "/fixture",
            axum::routing::post(|| async { ([("content-type", "application/json")], "outbound\n") }).head(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [("content-length", "9")],
                    "outbound\n",
                )
            }),
        );
        let mut app = router(
            &state,
            crate::gateway::app(state.rt.clone(), rest).layer(axum::middleware::from_fn_with_state(
                state.rt.clone(),
                crate::gateway::management::cors,
            )),
        );
        for method in ["POST", "HEAD"] {
            let response = app
                .call(
                    HttpRequest::builder()
                        .method(method)
                        .uri("/fixture")
                        // No client keys: CORS goes to loopback origins only.
                        .header("origin", "http://localhost:5173")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(body, if method == "HEAD" { "" } else { "outbound\n" });
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let contents: Vec<_> = logs(&dir).iter().map(|p| std::fs::read_to_string(p).unwrap()).collect();
            if contents.len() == 2 && contents.iter().all(|s| s.ends_with("outbound\n\n")) {
                for content in contents {
                    assert!(content.contains("Access-Control-Allow-Origin: http://localhost:5173"));
                    assert_eq!(content.contains("Content-Length: 9"), content.contains("Method: HEAD"));
                }
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "missing pre-framing capture: {contents:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cancelling_websocket_close_does_not_cancel_final_delivery() {
        let dir = scratch();
        let state = management(&dir, true, false);
        let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        let home = Arc::new(HomeLogs {
            available: true,
            logs: Mutex::new(Vec::new()),
            gate: Some(gate.clone()),
        });
        state.rt.set_remote_dispatch(Some(home.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            let tx = tx.clone();
            async move {
                tx.send((log.clone(), log.detach_websocket().unwrap())).await.unwrap();
                StatusCode::SWITCHING_PROTOCOLS
            }
        });
        let mut app = router(&state, authed(app));
        let response = app
            .call(
                HttpRequest::builder()
                    .uri("/v1/responses")
                    .header("upgrade", "websocket")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        drop(response);
        let (log, socket) = rx.recv().await.unwrap();
        socket
            .append_part(
                b"Timestamp: fixture\nEvent: websocket.disconnect\nbye\n",
                &Default::default(),
            )
            .unwrap();
        let caller = tokio::spawn(socket.close());
        gate.0.notified().await;
        caller.abort();
        gate.1.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !log.1.done.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(home.logs.lock().unwrap().len(), 1);
        assert!(logs(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn request_capture_obeys_enablement_status_and_body_consumption() {
        // Full capture, success-only suppression, client errors, cancellation, HEAD,
        // GET/management exclusions, partial reads, and SSE are independent policies.
        for (enabled, method, path, status, payload, partial, streaming, retained) in [
            (
                true,
                "POST",
                "/v1/responses?key=1234567890",
                200,
                "inbound-secret\n",
                false,
                false,
                true,
            ),
            (false, "POST", "/v1/responses", 200, "ok", false, false, false),
            (false, "POST", "/v1/responses", 400, "client-error", false, false, true),
            (false, "POST", "/v1/responses", 499, "cancel", false, false, false),
            (false, "HEAD", "/v1/responses", 500, "head", false, false, true),
            (true, "GET", "/v1/responses", 500, "get", false, false, false),
            (
                true,
                "POST",
                "/v8/management/config",
                500,
                "management-secret",
                false,
                false,
                false,
            ),
            (false, "POST", "/v1/responses", 500, "", true, false, true),
            (
                true,
                "POST",
                "/v1/responses",
                200,
                "{\"stream\":true}",
                false,
                true,
                true,
            ),
        ] {
            let dir = scratch();
            let state = management(&dir, enabled, false);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let app = axum::Router::new().fallback(move |request: Request| {
                let tx = tx.clone();
                async move {
                    if let Some(log) = request.extensions().get::<RequestLog>() {
                        tx.send(log.clone()).unwrap();
                    }
                    if partial {
                        use futures_util::StreamExt;
                        let mut body = request.into_body().into_data_stream();
                        assert_eq!(body.next().await.unwrap().unwrap(), Bytes::from_static(b"xxxxx"));
                    } else {
                        let _ = axum::body::to_bytes(request.into_body(), usize::MAX).await.unwrap();
                    }
                    Response::builder()
                        .status(status)
                        .header(
                            "content-type",
                            if streaming {
                                "text/event-stream"
                            } else {
                                "application/json"
                            },
                        )
                        .body(Body::from("outbound\n"))
                        .unwrap()
                }
            });
            let mut app = router(&state, authed(app));
            let body = if partial {
                Body::from_stream(futures_util::stream::iter([
                    Ok::<_, io::Error>(Bytes::from_static(b"xxxxx")),
                    Ok(Bytes::from(vec![b'x'; 1 << 20])),
                ]))
            } else {
                Body::from(payload)
            };
            let mut request = HttpRequest::builder()
                .method(method)
                .uri(path)
                .header("authorization", "Bearer 1234567890")
                .body(body)
                .unwrap();
            request.extensions_mut().insert(RequestId("0198-aaaa-a1b2c3d4".into()));
            let response = app.call(request).await.unwrap();
            assert_eq!(response.status().as_u16(), status);
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(response_body, if method == "HEAD" { "" } else { "outbound\n" });
            if let Ok(log) = rx.try_recv() {
                log.finished().await;
            }
            let files = logs(&dir);
            assert_eq!(
                files.len(),
                usize::from(retained),
                "{method} {path}, status={status}, enabled={enabled}"
            );
            if let Some(file) = files.first() {
                let content = std::fs::read_to_string(file).unwrap();
                assert!(content.contains(&format!("Status: {status}")));
                assert!(content.contains(&format!("Method: {method}")));
                assert!(!content.contains("1234567890"));
                assert!(content.contains("Bearer 1234...7890"));
                if partial {
                    assert!(content.contains("xxxxx"));
                    assert!(!content.contains(&"x".repeat(6)));
                } else {
                    assert!(content.contains(payload));
                }
                if method != "HEAD" {
                    assert!(content.contains("outbound\n"));
                }
                assert_eq!(
                    file.file_name().unwrap().to_str().unwrap().starts_with("error-"),
                    !enabled
                );
            }
            assert!(
                std::fs::read_dir(&dir)
                    .unwrap()
                    .flatten()
                    .all(|e| e.path().extension().is_none_or(|e| e != "tmp"))
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn websocket_capture_stays_open_until_the_session_ends() {
        let dir = scratch();
        let state = management(&dir, true, false);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            let tx = tx.clone();
            async move {
                assert_eq!(log.request_id(), "0198-aaaa-a1b2c3d4");
                tx.send(log.detach_websocket().unwrap()).await.unwrap();
                StatusCode::SWITCHING_PROTOCOLS.into_response()
            }
        });
        let mut app = router(&state, authed(app));
        let mut request = HttpRequest::builder()
            .uri("/v1/responses")
            .header("upgrade", "websocket")
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(RequestId("0198-aaaa-a1b2c3d4".into()));
        drop(app.call(request).await.unwrap());
        let sink = rx.recv().await.unwrap();
        assert!(logs(&dir).is_empty(), "HTTP 101 does not finish a WebSocket session");
        let parts = [
            "Event: websocket.request\nrequest-payload\n",
            "Event: websocket.response\nresponse-payload\n",
            "Event: websocket.disconnect\ndisconnect-payload\n",
        ];
        for part in parts {
            sink.append_part(part.as_bytes(), &Default::default()).unwrap();
        }
        sink.close().await;
        let files = logs(&dir);
        assert_eq!(files.len(), 1);
        let content = std::fs::read_to_string(&files[0]).unwrap();
        let mut previous = 0;
        for part in parts {
            let position = content
                .find(part)
                .unwrap_or_else(|| panic!("missing {part}: {content}"));
            assert!(position >= previous, "WebSocket events retain order");
            previous = position + part.len();
        }
        assert!(content.contains("Downstream Transport: websocket"));
        assert!(!content.contains("REQUEST BODY") && !content.contains("=== RESPONSE ==="));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn credentials_are_masked_and_log_collisions_and_retention_are_safe() {
        for name in [
            "authorization",
            "proxy-authorization",
            "x-api-key",
            "x-apikey",
            "x-token",
            "x-secret",
            "cookie",
            "set-cookie",
        ] {
            for secret in ["ab", "abc", "abcdefgh", "abcdefghi", "Bearer 1234567890"] {
                let masked = String::from_utf8(masked_header(name, secret.as_bytes())).unwrap();
                assert_ne!(masked, secret, "{name}: the complete credential never reaches the log");
                if cookie(name) {
                    assert_eq!(masked, REDACTED);
                } else {
                    assert!(masked.contains("..."));
                }
            }
        }
        assert_eq!(masked_header("x-request-id", b"request-123"), b"request-123");
        let dir = scratch();
        let name = "error-v1-responses-2026-10-03T040506-a1b2c3d4.log";
        unique_file(&dir, name).unwrap().write_all(b"original").unwrap();
        unique_file(&dir, name).unwrap().write_all(b"second").unwrap();
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"original");
        let second = dir.join("error-v1-responses-2026-10-03T040506_1-a1b2c3d4.log");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
        for log in [dir.join(name), second.clone()] {
            let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&log).unwrap().permissions());
            assert_eq!(mode & 0o777, 0o600, "{}", log.display());
        }
        File::options()
            .write(true)
            .open(&second)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        std::fs::write(dir.join("main.log"), b"protected").unwrap();
        retain_errors(&dir, 0).unwrap();
        assert_eq!(logs(&dir).len(), 3);
        retain_errors(&dir, 1).unwrap();
        assert!(!second.exists());
        assert!(dir.join(name).exists() && dir.join("main.log").exists());
        let at = DateTime::parse_from_rfc3339("2026-10-03T04:05:06.12001Z")
            .unwrap()
            .with_timezone(&Local);
        assert!(timestamp(at).contains(".12001"));
        assert_eq!(
            filename("/v1//x:  y?secret=not-in-name", "0198-aaaa-a1b2c3d4", at, true),
            format!("error-v1-x-y-{}-a1b2c3d4.log", at.format("%Y-%m-%dT%H%M%S"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    async fn send(app: &mut axum::Router, method: &str, uri: &str) -> StatusCode {
        let response = app
            .call(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"model":"probe"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        status
    }

    async fn next_frame(body: &mut Body) -> Option<Result<hyper::body::Frame<Bytes>, axum::Error>> {
        std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
    }

    /// Waits until every scheduled finalization has written or dropped its record.
    async fn settle() {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn unrouted_404s_are_not_logged_and_cannot_evict_real_error_logs() {
        for enabled in [false, true] {
            let dir = scratch();
            let state = management(&dir, enabled, false);
            let mut app = router(
                &state,
                crate::gateway::app(state.rt.clone(), crate::gateway::management::router(state.clone())),
            );
            // A routed refusal is logged: the removed-provider answer (#49).
            assert_eq!(
                send(&mut app, "POST", "/v1beta/models/m:generateContent").await,
                StatusCode::GONE
            );
            settle().await;
            let first = logs(&dir);
            assert_eq!(first.len(), 1, "enabled={enabled}");
            // More probes than the ring keeps: NoRoute paths, an unregistered method on a
            // registered path, and a HEAD that gin answers through NoRoute.
            for i in 0..6 {
                for (method, uri) in [
                    ("POST", format!("/wp-login-{i}.php")),
                    ("PUT", "/v1/chat/completions".to_owned()),
                    ("HEAD", "/v1/messages".to_owned()),
                ] {
                    assert_eq!(
                        send(&mut app, method, &uri).await,
                        StatusCode::NOT_FOUND,
                        "{method} {uri}"
                    );
                }
            }
            settle().await;
            assert_eq!(
                logs(&dir),
                first,
                "enabled={enabled}: probes leave no log and evict none"
            );
            let name = first[0].file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(name.starts_with("error-"), !enabled, "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// Claude Code's start-up `HEAD /api/hello` (#232) is a routed 200: it writes no forced
    /// error log with `request-log` off and an ordinary request log with it on, like any
    /// other answered request.
    #[tokio::test]
    async fn claude_code_hello_probe_is_logged_as_a_success() {
        for enabled in [false, true] {
            let dir = scratch();
            let state = management(&dir, enabled, false);
            let mut app = router(
                &state,
                crate::gateway::app(state.rt.clone(), crate::gateway::management::router(state.clone())),
            );
            let response = app
                .call(
                    HttpRequest::builder()
                        .method("HEAD")
                        .uri("/api/hello")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "enabled={enabled}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert!(body.is_empty(), "enabled={enabled}: {body:?}");
            // Control: a routed refusal after the probe shows that capture ran.
            assert_eq!(
                send(&mut app, "POST", "/v1beta/models/m:generateContent").await,
                StatusCode::GONE
            );
            settle().await;
            let mut names = logs(&dir)
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            names.sort();
            if enabled {
                assert_eq!(names.len(), 2, "{names:?}");
                assert!(names[0].starts_with("api-hello-"), "{names:?}");
                assert!(names[1].starts_with("v1beta-models-m-generateContent-"), "{names:?}");
                let probe = std::fs::read_to_string(dir.join(&names[0])).unwrap();
                assert!(probe.contains("Status: 200\n"), "{probe}");
            } else {
                assert_eq!(names.len(), 1, "{names:?}");
                assert!(
                    names[0].starts_with("error-v1beta-models-m-generateContent-"),
                    "{names:?}"
                );
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn unrouted_404s_with_upstream_evidence_or_api_errors_are_still_logged() {
        for evidence in ["api-request", "deferred-request", "api-error"] {
            let dir = scratch();
            let state = management(&dir, false, false);
            let app =
                axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| async move {
                    match evidence {
                        "api-request" => log.api_request(b"=== API REQUEST 1 ===\n"),
                        "deferred-request" => crate::execution::CaptureObserver::record_request(
                            &log,
                            upstream_request("https://api.example.test/v1/messages", &[], b"{}"),
                            &Bytes::from_static(b"{}"),
                        ),
                        _ => log.api_error(502, "upstream failure".into()),
                    }
                    unrouted(StatusCode::NOT_FOUND.into_response())
                });
            let mut app = router(&state, authed(app));
            assert_eq!(send(&mut app, "POST", "/anything").await, StatusCode::NOT_FOUND);
            settle().await;
            assert_eq!(logs(&dir).len(), 1, "{evidence}");
            std::fs::remove_dir_all(dir).unwrap();
        }
        // Control: a routed 404 without evidence is still an error log.
        let dir = scratch();
        let state = management(&dir, false, false);
        let mut app = router(
            &state,
            authed(axum::Router::new().fallback(|| async { StatusCode::NOT_FOUND })),
        );
        assert_eq!(send(&mut app, "POST", "/anything").await, StatusCode::NOT_FOUND);
        settle().await;
        assert_eq!(logs(&dir).len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_handler_panic_is_logged_once_as_500() {
        for enabled in [false, true] {
            let dir = scratch();
            let state = management(&dir, enabled, false);
            async fn panics() -> StatusCode {
                panic!("handler panic for the request log test")
            }
            let app = axum::Router::new().fallback(panics);
            let mut app = router(&state, authed(app));
            let call = tokio::spawn(async move {
                app.call(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/v1/responses")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
            });
            assert!(call.await.unwrap_err().is_panic());
            settle().await;
            let files = logs(&dir);
            assert_eq!(files.len(), 1, "enabled={enabled}: exactly one final record");
            let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(name.starts_with("error-"), !enabled, "{name}");
            let content = std::fs::read_to_string(&files[0]).unwrap();
            assert!(content.contains("Status: 500\n"), "enabled={enabled}:\n{content}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// Audit control: a successful stream is never kept whole. Error-only capture keeps
    /// no response bytes at all; full capture of an event stream spools them to disk.
    #[tokio::test]
    async fn successful_streams_are_not_retained_in_memory() {
        for enabled in [false, true] {
            let dir = scratch();
            let state = management(&dir, enabled, false);
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
            let rx = Arc::new(Mutex::new(Some(rx)));
            let (sink_tx, mut sink_rx) = tokio::sync::mpsc::channel(1);
            let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
                let mut rx = rx.lock().unwrap().take().unwrap();
                let sink_tx = sink_tx.clone();
                async move {
                    sink_tx.send(log).await.unwrap();
                    let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
                    ([("content-type", "text/event-stream")], body).into_response()
                }
            });
            let mut app = router(&state, authed(app));
            let response = app
                .call(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/v1/responses")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            let log = sink_rx.recv().await.unwrap();
            let mut body = response.into_body();
            let chunk = Bytes::from(vec![b'x'; 1 << 20]);
            for _ in 0..8 {
                tx.send(Ok(chunk.clone())).await.unwrap();
                let frame = next_frame(&mut body).await.unwrap().unwrap();
                assert_eq!(frame.data_ref().map(Bytes::len), Some(chunk.len()));
                let locked = log.0.lock().unwrap();
                let record = locked.as_ref().expect("stream still open");
                assert!(record.response.is_empty(), "enabled={enabled}: no whole-body retention");
                assert_eq!(record.response_spool.is_some(), enabled);
            }
            drop(tx);
            assert!(next_frame(&mut body).await.is_none());
            log.finished().await;
            assert_eq!(logs(&dir).len(), usize::from(enabled), "success: no error log");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// Audit control (Go 4cb98e3c): with error-only capture, a WebSocket's record is
    /// finalized with its upgrade answer, so later turns retain nothing.
    #[tokio::test]
    async fn error_only_websocket_turns_retain_nothing_after_the_upgrade() {
        let dir = scratch();
        let state = management(&dir, false, false);
        let (sink_tx, mut sink_rx) = tokio::sync::mpsc::channel(1);
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            let sink_tx = sink_tx.clone();
            async move {
                assert!(log.detach_websocket().is_none(), "error-only capture keeps no timeline");
                sink_tx.send(log).await.unwrap();
                StatusCode::SWITCHING_PROTOCOLS
            }
        });
        let mut app = router(&state, authed(app));
        let response = app
            .call(
                HttpRequest::builder()
                    .method("GET")
                    .uri("/v1/responses")
                    .header("upgrade", "websocket")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let log = sink_rx.recv().await.unwrap();
        drop(response);
        log.finished().await;
        let big = Bytes::from(vec![b'{'; 4 << 20]);
        for _ in 0..64 {
            crate::execution::CaptureObserver::record_request(
                &log,
                upstream_request("https://chatgpt.com/backend-api/codex/responses", &[], &big),
                &big,
            );
        }
        assert!(
            log.0.lock().unwrap().is_none(),
            "nothing is retained after finalization"
        );
        assert!(logs(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Audit control (Go 179d43dc): whatever the URL, a log file is created inside the
    /// log directory. Paths are percent-decoded before they reach `filename`.
    #[test]
    fn log_filenames_stay_inside_the_log_directory() {
        let dir = scratch();
        let at = Local::now();
        for url in [
            "/../../etc/passwd",
            "/v1/../../../tmp/x",
            "/..\\..\\windows\\system32",
            "/./.",
            "/..",
            "..",
            "",
            "/v1/responses?redirect=/../../x",
            "/a\u{0}b",
            "/\u{e9}t\u{e9}/\u{1F600}",
        ] {
            for error in [false, true] {
                let name = filename(url, "0198-aaaa-a1b2c3d4", at, error);
                assert!(!name.contains('/'), "{url:?} -> {name:?}");
                assert!(name.ends_with("-a1b2c3d4.log"), "{url:?} -> {name:?}");
                assert_eq!(Path::new(&name).components().count(), 1, "{url:?} -> {name:?}");
                if name.contains('\0') {
                    continue; // The open fails; nothing is written anywhere.
                }
                drop(unique_file(&dir, &name).unwrap());
                assert!(dir.join(&name).is_file(), "{url:?} -> {name:?}");
            }
        }
        let outside: Vec<_> = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("etc-passwd"))
            .collect();
        assert!(outside.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A zstd frame of `data` with a `window_log` window; `pledged` declares the content
    /// size, which makes a frame no larger than its window single-segment.
    fn zstd_frame(data: &[u8], window_log: u32, pledged: bool) -> Vec<u8> {
        use zstd::stream::raw::CParameter;
        let mut raw = zstd::stream::raw::Encoder::new(1).unwrap();
        raw.set_parameter(CParameter::WindowLog(window_log)).unwrap();
        if pledged {
            raw.set_pledged_src_size(Some(data.len() as u64)).unwrap();
        }
        let mut out = zstd::stream::write::Encoder::with_encoder(Vec::new(), raw);
        out.write_all(data).unwrap();
        out.finish().unwrap()
    }

    /// RFC 8878 frame header: (single-segment, the window the decoder must allocate).
    fn zstd_window(frame: &[u8]) -> (bool, u64) {
        assert_eq!(frame[..4], [0x28, 0xB5, 0x2F, 0xFD], "zstd magic");
        let descriptor = frame[4];
        if descriptor & 0x20 == 0 {
            let window = frame[5];
            let base = 1u64 << (10 + u32::from(window >> 3));
            return (false, base + base / 8 * u64::from(window & 7));
        }
        let start = 5 + [0, 1, 2, 4][usize::from(descriptor & 3)];
        let width = [1, 2, 4, 8][usize::from(descriptor >> 6)];
        let mut size = frame[start..start + width]
            .iter()
            .rev()
            .fold(0u64, |size, byte| size << 8 | u64::from(*byte));
        if width == 2 {
            size += 256;
        }
        (true, size)
    }

    /// Text that compresses but never repeats a long run, so a decoded copy is
    /// recognisable in a log and its first bytes locate it.
    fn sample_text(len: usize) -> Vec<u8> {
        const WORDS: [&str; 8] = ["model", "tool", "delta", "usage", "token", "input", "cache", "patch"];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            out.extend_from_slice(WORDS[(seed >> 61) as usize].as_bytes());
            out.extend_from_slice(format!("{} ", (seed >> 40) & 0xfff).as_bytes());
        }
        out.truncate(len);
        out
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect()
    }

    fn find(haystack: &[u8], needle: &[u8]) -> bool {
        let head = &needle[..needle.len().min(64)];
        haystack
            .windows(head.len())
            .enumerate()
            .any(|(at, window)| window == head && haystack[at..].starts_with(needle))
    }

    /// Sends one captured POST and returns (what the handler read, the one log written).
    async fn logged_post(
        dir: &Path,
        enabled: bool,
        encoding: &str,
        body: Vec<u8>,
        limit: Option<u64>,
        sdp: bool,
    ) -> (Bytes, Vec<u8>) {
        logged_post_headers(dir, enabled, &[encoding.parse().unwrap()], body, limit, sdp, true).await
    }

    async fn logged_post_headers(
        dir: &Path,
        enabled: bool,
        encodings: &[axum::http::HeaderValue],
        body: Vec<u8>,
        limit: Option<u64>,
        sdp: bool,
        declare_length: bool,
    ) -> (Bytes, Vec<u8>) {
        let state = management(dir, enabled, false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().fallback(move |request: Request| {
            let tx = tx.clone();
            async move {
                if sdp && let Some(log) = request.extensions().get::<RequestLog>() {
                    log.redact_sdp();
                }
                tx.send(axum::body::to_bytes(request.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
                StatusCode::BAD_REQUEST
            }
        });
        let mut app = router(&state, authed(app));
        let mut builder = HttpRequest::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-fake-0123456789MIDDLEPART9876543210");
        for encoding in encodings {
            builder = builder.header("content-encoding", encoding);
        }
        if declare_length {
            builder = builder.header("content-length", body.len());
        }
        let mut request = builder.body(Body::from(body)).unwrap();
        if limit.is_some() {
            request
                .extensions_mut()
                .insert(crate::gateway::body_limit::Limit(limit));
        }
        let response = app.call(request).await.unwrap();
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        let forwarded = rx.recv().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let files = logs(dir);
        assert_eq!(files.len(), 1, "exactly one record");
        let log = std::fs::read(&files[0]).unwrap();
        std::fs::remove_file(&files[0]).unwrap();
        assert!(!find(&log, b"MIDDLEPART"), "credentials stay masked");
        (forwarded, log)
    }

    #[tokio::test]
    async fn zstd_request_logs_refuse_large_windows_and_forward_the_sent_bytes() {
        let dir = scratch();
        let text = sample_text(4 << 20);
        let cases = [
            ("8 MiB window", zstd_frame(&text, 23, false), true),
            ("16 MiB declared window", zstd_frame(&text, 24, false), false),
            (
                "64 MiB single-segment bomb",
                zstd_frame(&vec![0; 64 << 20], 26, true),
                false,
            ),
        ];
        assert_eq!(zstd_window(&cases[0].1), (false, 8 << 20));
        assert_eq!(zstd_window(&cases[1].1), (false, 16 << 20));
        assert_eq!(zstd_window(&cases[2].1), (true, 64 << 20));
        for (name, frame, decoded) in cases {
            let (forwarded, log) = logged_post(&dir, true, "zstd", frame.clone(), None, false).await;
            assert_eq!(forwarded, frame, "{name}: the handler reads the bytes as sent");
            if decoded {
                assert!(find(&log, &text), "{name}: decoded in the log");
            } else {
                assert!(find(&log, &frame), "{name}: raw bytes in the log");
                assert!(log.len() < frame.len() + (64 << 10), "{name}: {} log bytes", log.len());
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn zstd_request_logs_stay_bounded_without_a_configured_limit() {
        let dir = scratch();
        let bomb = zstd_frame(&vec![0; 80 << 20], 20, false);
        let chained = zstd_frame(&bomb, 20, false);
        for (encoding, body) in [("zstd", bomb.clone()), ("zstd, zstd", chained)] {
            let (forwarded, log) = logged_post(&dir, true, encoding, body.clone(), None, false).await;
            assert_eq!(forwarded, body);
            assert!(
                find(&log, b"[DECOMPRESSED REQUEST BODY TRUNCATED]"),
                "{encoding}: truncated"
            );
            assert!(
                log.len() <= (64 << 20) + (64 << 10),
                "{encoding}: {} log bytes",
                log.len()
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn zstd_request_logs_honour_a_configured_small_limit() {
        let dir = scratch();
        let mut data = noise(3 << 19);
        data.resize(data.len() + (8 << 20), 0);
        let frame = zstd_frame(&data, 20, false);
        assert!(frame.len() as u64 > SMALL_BODY, "error-only capture defers this body");
        for enabled in [false, true] {
            let limit = 2u64 << 20;
            let (forwarded, log) = logged_post(&dir, enabled, "zstd", frame.clone(), Some(limit), false).await;
            assert_eq!(forwarded, frame);
            assert!(
                find(&log, b"[DECOMPRESSED REQUEST BODY TRUNCATED]"),
                "enabled={enabled}"
            );
            assert!(
                (log.len() as u64) < limit + (64 << 10),
                "enabled={enabled}: {} log bytes",
                log.len()
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The log's copy of a gzip request body is decoded like the handler's (Go 6e7a1b29),
    /// and stops at the request's configured limit.
    #[tokio::test]
    async fn gzip_request_logs_decode_within_the_configured_limit() {
        use async_compression::tokio::bufread::GzipEncoder;
        let dir = scratch();
        let text = sample_text(64 << 10);
        let mut gzip = Vec::new();
        GzipEncoder::new(text.as_slice()).read_to_end(&mut gzip).await.unwrap();
        for encoding in ["gzip", "x-gzip", "identity, GZIP"] {
            let (forwarded, log) = logged_post(&dir, true, encoding, gzip.clone(), None, false).await;
            assert_eq!(forwarded, gzip, "{encoding}: the handler reads the bytes as sent");
            assert!(find(&log, &text), "{encoding}: decoded in the log");
            assert!(!find(&log, b"[DECOMPRESSED REQUEST BODY TRUNCATED]"), "{encoding}");
        }
        let limit = 16u64 << 10;
        for enabled in [false, true] {
            let (forwarded, log) = logged_post(&dir, enabled, "gzip", gzip.clone(), Some(limit), false).await;
            assert_eq!(forwarded, gzip);
            assert!(
                find(&log, &text[..limit as usize]),
                "enabled={enabled}: the permitted prefix"
            );
            assert!(
                !find(&log, &text[..limit as usize + 1]),
                "enabled={enabled}: nothing past it"
            );
            assert!(
                find(&log, b"[DECOMPRESSED REQUEST BODY TRUNCATED]"),
                "enabled={enabled}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn undecodable_sdp_bodies_never_reach_the_log_raw() {
        use async_compression::tokio::bufread::BrotliEncoder;
        let dir = scratch();
        let sdp = b"v=0\r\na=ice-ufrag:SECRETUFRAG\r\na=ice-pwd:SECRETPASSWORD0123456789\r\n".repeat(64);
        let mut brotli = Vec::new();
        BrotliEncoder::new(sdp.as_slice())
            .read_to_end(&mut brotli)
            .await
            .unwrap();
        // br is never decoded for a captured request; the 16 MiB window is refused.
        for (encoding, body) in [("br", brotli), ("zstd", zstd_frame(&sdp, 24, false))] {
            for enabled in [false, true] {
                let (forwarded, log) = logged_post(&dir, enabled, encoding, body.clone(), None, true).await;
                assert_eq!(forwarded, body);
                assert!(!find(&log, &body), "{encoding} enabled={enabled}: raw body withheld");
                assert!(!find(&log, b"SECRET"), "{encoding} enabled={enabled}");
                assert!(find(&log, b"[REQUEST BODY OMITTED"), "{encoding} enabled={enabled}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn all_request_encoding_fields_guard_sdp_in_eager_and_deferred_logs() {
        use async_compression::tokio::bufread::GzipEncoder;
        use axum::http::HeaderValue;
        let dir = scratch();
        let sdp = b"v=0\r\na=ice-ufrag:SECRETUFRAG\r\na=ice-pwd:SECRETPASSWORD0123456789\r\n".repeat(64);
        let mut gzip = Vec::new();
        GzipEncoder::new(sdp.as_slice()).read_to_end(&mut gzip).await.unwrap();
        let cases = [
            vec![HeaderValue::from_static("gzip"), HeaderValue::from_static("br")],
            vec![HeaderValue::from_bytes(b"gzip\xff").unwrap()],
            vec![
                HeaderValue::from_static("identity"),
                HeaderValue::from_bytes(b"gzip\xff").unwrap(),
            ],
            vec![HeaderValue::from_static("identity,")],
            vec![HeaderValue::from_static("")],
        ];
        for (case, encodings) in cases.iter().enumerate() {
            for enabled in [false, true] {
                // No declared length with logging off exercises deferred capture.
                let (forwarded, log) =
                    logged_post_headers(&dir, enabled, encodings, gzip.clone(), None, true, enabled).await;
                assert_eq!(forwarded, gzip, "case {case}: forwarded bytes");
                assert!(find(&log, b"[REQUEST BODY OMITTED"), "case {case} enabled={enabled}");
                assert!(
                    !find(&log, &gzip),
                    "case {case} enabled={enabled}: compressed SDP withheld"
                );
            }
        }
        // A valid repeated list is decoded in reverse field order, then redacted.
        let zstd_gzip = zstd_frame(&gzip, 20, false);
        let valid = [
            (["identity", "zstd"], zstd_frame(&sdp, 20, false)),
            (["identity", "gzip"], gzip.clone()),
            (["identity", "x-gzip"], gzip.clone()),
            (["gzip", "zstd"], zstd_gzip),
        ];
        for (names, body) in valid {
            let encodings = names.map(HeaderValue::from_static);
            for enabled in [false, true] {
                let (forwarded, log) =
                    logged_post_headers(&dir, enabled, &encodings, body.clone(), None, true, enabled).await;
                assert_eq!(forwarded, body, "{names:?}");
                assert!(!find(&log, b"SECRET"), "{names:?} enabled={enabled}");
                assert!(
                    !find(&log, b"[REQUEST BODY OMITTED"),
                    "{names:?} enabled={enabled}: supported coding decoded"
                );
                assert!(find(&log, b"v=0"), "{names:?} enabled={enabled}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// libzstd allocates outside Rust's allocator, so its context reports the cost:
    /// what decoding a frame's header allocates with and without the capture limit.
    fn zstd_context_bytes(frame: &[u8], window_log_max: Option<u32>) -> (bool, usize) {
        use zstd::zstd_safe::{DCtx, DParameter, InBuffer, OutBuffer};
        let mut context = DCtx::create();
        if let Some(log) = window_log_max {
            context.set_parameter(DParameter::WindowLogMax(log)).unwrap();
        }
        let mut out = vec![0u8; 64 << 10];
        let mut output = OutBuffer::around(&mut out[..]);
        let mut input = InBuffer::around(frame);
        let ok = context.decompress_stream(&mut output, &mut input).is_ok();
        (ok, context.sizeof())
    }

    #[tokio::test]
    async fn capture_window_limit_refuses_before_the_decoder_allocates() {
        let mut zstd = HeaderMap::new();
        zstd.insert("content-encoding", "zstd".parse().unwrap());
        let text = sample_text(64 << 10);
        let fits = zstd_frame(&text, CAPTURE_ZSTD_WINDOW_LOG, false);
        let wide = zstd_frame(&text, CAPTURE_ZSTD_WINDOW_LOG + 1, false);
        let single = zstd_frame(&vec![0; 64 << 20], 26, true);
        assert_eq!(
            decode_request(fits.clone(), &zstd, 1 << 20).await,
            (text.clone(), false)
        );
        assert_eq!(decode_request(wide.clone(), &zstd, 1 << 20).await, (wide.clone(), true));
        assert_eq!(
            decode_request(single.clone(), &zstd, 1 << 20).await,
            (single.clone(), true)
        );
        for (frame, window) in [(&wide, 16usize << 20), (&single, 64 << 20)] {
            let (ok, unbounded) = zstd_context_bytes(frame, None);
            assert!(
                ok && unbounded >= window,
                "libzstd's default allocates {unbounded} bytes"
            );
            let (ok, bounded) = zstd_context_bytes(frame, Some(CAPTURE_ZSTD_WINDOW_LOG));
            assert!(!ok && bounded < 1 << 20, "the capture limit allocates {bounded} bytes");
            eprintln!("declared window {window}: libzstd default {unbounded} bytes, capture limit {bounded} bytes");
        }
        // Configured limits only lower the ceiling; chained zstd stays bounded and a
        // truncation before an outer encoding was undone counts as still encoded.
        assert_eq!(decoded_limit(None, DEFERRED_BODY), DEFERRED_BODY);
        assert_eq!(decoded_limit(Some(1), DEFERRED_BODY), 1);
        assert_eq!(decoded_limit(Some(u64::MAX), DEFERRED_BODY), DEFERRED_BODY);
        let inner = zstd_frame(&vec![0; 4 << 20], 20, false);
        let twice = zstd_frame(&inner, 20, false);
        zstd.insert("content-encoding", "zstd, zstd".parse().unwrap());
        let (body, undecoded) = decode_request(twice, &zstd, 1 << 20).await;
        assert!(!undecoded && body.len() < (1 << 20) + 64 && body.ends_with(b"TRUNCATED]"));
        let incompressible = zstd_frame(&noise(4096), 20, false);
        let (_, undecoded) = decode_request(zstd_frame(&incompressible, 20, false), &zstd, 64).await;
        assert!(undecoded, "the outer frame was cut before the inner one was undone");
    }

    #[tokio::test]
    async fn commercial_mode_disables_only_request_capture_and_is_startup_only() {
        for commercial in [false, true] {
            let dir = scratch();
            let state = management(&dir, true, commercial);
            let app = axum::Router::new().fallback(move |request: Request| async move {
                assert_eq!(request.extensions().get::<RequestLog>().is_none(), commercial);
                StatusCode::BAD_REQUEST
            });
            let mut app = router(&state, authed(app));
            let new = crate::config::Config::parse(&format!(
                "server: {{commercial-mode: {}}}\nobservability: {{logs: {{request-log: true}}}}\n",
                !commercial
            ))
            .unwrap();
            state.rt.publish_config(new);
            let response = app
                .call(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/v1/responses")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            drop(response);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert_eq!(logs(&dir).len(), usize::from(!commercial));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn capture_preserves_transport_errors_and_classifies_cancellation() {
        let dir = scratch();
        let state = management(&dir, true, false);
        let app = axum::Router::new().fallback(|request: Request| async move {
            assert!(axum::body::to_bytes(request.into_body(), usize::MAX).await.is_err());
            StatusCode::BAD_REQUEST
        });
        let mut app = router(&state, authed(app));
        let body = Body::from_stream(futures_util::stream::iter([
            Ok(Bytes::from_static(b"partial")),
            Err(io::Error::other("broken transport")),
        ]));
        let response = app
            .call(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        drop(response);
        assert!(logs(&dir).is_empty(), "capture failure bypasses logging as in Go");
        std::fs::remove_dir_all(dir).unwrap();

        for (status, error, expected) in [
            (500, "context CANCELED", false),
            (500, "client closed request", false),
            (499, "gone", false),
            (502, "upstream failure", true),
        ] {
            let dir = scratch();
            let state = management(&dir, false, false);
            let app =
                axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| async move {
                    assert!(
                        log.detach_websocket().is_none(),
                        "disabled capture has no timeline work"
                    );
                    log.api_error(status, error.into());
                    StatusCode::OK
                });
            let mut app = router(&state, authed(app));
            let response = app
                .call(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/v1/responses")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            drop(response);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert_eq!(logs(&dir).len(), usize::from(expected));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// #103 (Go v8.0.67 477605dc): a request that client authentication refuses is
    /// never read for the log, whatever its framing and whether `request-log` is on.
    /// Its answer does not wait for a body that never ends, no spool file is created,
    /// and its error or request log has an empty request body.
    #[tokio::test]
    async fn refused_requests_are_never_read_for_the_log() {
        for enabled in [false, true] {
            for (length, chunked) in [(Some(16), false), (Some(SMALL_BODY + 1), false), (None, true)] {
                let case = format!("enabled={enabled} length={length:?} chunked={chunked}");
                let dir = scratch();
                let state = management(&dir, enabled, false);
                // The client-key middleware refuses: `authenticated_body` never runs.
                let refused = axum::Router::new().fallback(|| async { (StatusCode::UNAUTHORIZED, "refused") });
                let mut app = router(&state, refused);
                let polled = Arc::new(AtomicBool::new(false));
                let seen = polled.clone();
                let body = Body::from_stream(futures_util::stream::poll_fn(move |_| {
                    seen.store(true, Ordering::Relaxed);
                    Poll::<Option<Result<Bytes, io::Error>>>::Pending
                }));
                let mut builder = HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/messages")
                    .header("content-type", "application/json");
                if let Some(length) = length {
                    builder = builder.header("content-length", length);
                }
                if chunked {
                    builder = builder.header("transfer-encoding", "chunked");
                }
                let response =
                    tokio::time::timeout(std::time::Duration::from_secs(5), app.call(builder.body(body).unwrap()))
                        .await
                        .unwrap_or_else(|_| panic!("{case}: the answer waited for the body"))
                        .unwrap();
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{case}");
                let spooled = || {
                    std::fs::read_dir(&dir)
                        .unwrap()
                        .flatten()
                        .any(|e| e.file_name().to_string_lossy().starts_with("request-body"))
                };
                assert!(!spooled(), "{case}: no request-body spool");
                axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                settle().await;
                assert!(!polled.load(Ordering::Relaxed), "{case}: the body was polled");
                assert!(!spooled(), "{case}: no request-body spool");
                let files = logs(&dir);
                assert_eq!(files.len(), 1, "{case}");
                let content = std::fs::read_to_string(&files[0]).unwrap();
                let body = content
                    .split_once("=== REQUEST BODY ===\n")
                    .and_then(|(_, rest)| rest.split_once("=== RESPONSE ==="))
                    .map(|(body, _)| body)
                    .unwrap_or_else(|| panic!("{case}: {content}"));
                assert!(body.trim().is_empty(), "{case}: request body logged: {body:?}");
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn detached_close_waits_for_http_metadata_and_drop_finalizes_once() {
        for cancel in [false, true] {
            let dir = scratch();
            let state = management(&dir, true, false);
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
                let tx = tx.clone();
                async move {
                    let sink = log.detach_websocket().unwrap();
                    assert!(log.detach_websocket().is_none(), "only one connection owner");
                    if cancel {
                        drop(sink);
                        tx.send(None).await.unwrap();
                        std::future::pending::<()>().await;
                    } else {
                        let close = tokio::spawn(sink.close());
                        tokio::task::yield_now().await;
                        assert!(!close.is_finished(), "must wait for HTTP status");
                        tx.send(Some(close)).await.unwrap();
                    }
                    StatusCode::BAD_REQUEST
                }
            });
            let mut app = router(&state, authed(app));
            let request = HttpRequest::builder()
                .method("POST")
                .uri("/v1/responses")
                .body(Body::empty())
                .unwrap();
            if cancel {
                let mut response = Box::pin(app.call(request));
                assert!(futures_util::poll!(&mut response).is_pending());
                rx.recv().await.unwrap();
                drop(response);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            } else {
                let response = app.call(request).await.unwrap();
                let close = rx.recv().await.unwrap().unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), close)
                    .await
                    .unwrap()
                    .unwrap();
                drop(response);
            }
            let files = logs(&dir);
            assert_eq!(files.len(), 1);
            let content = std::fs::read_to_string(&files[0]).unwrap();
            assert!(content.contains(if cancel { "Status: 200\n" } else { "Status: 400\n" }));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// A spool has no name from the moment it exists, so a killed process cannot leave
    /// one behind: the kernel frees an unnamed file with its last descriptor. Reads are
    /// positional, so copying a spool into the log never moves where it is appended.
    #[test]
    fn spools_are_unnamed_and_reads_leave_the_append_position() {
        let dir = scratch();
        let mut spool = Spool::new(&dir).unwrap();
        let mut fallback = Spool {
            file: named_then_removed(&dir).unwrap(),
        };
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "a spool has a name");
        for spool in [&mut spool, &mut fallback] {
            spool.file.write_all(b"first ").unwrap();
            assert_eq!(spool_bytes(spool), b"first ");
            spool.file.write_all(b"second").unwrap();
            let mut out = Vec::new();
            spool.copy_to(12, &mut out).unwrap();
            assert_eq!(out, b"first second");
            assert_eq!(spool.file.metadata().unwrap().len(), 12);
            let mut part = Vec::new();
            spool.reader(6, 3).read_to_end(&mut part).unwrap();
            assert_eq!(part, b"sec");
            assert_eq!(
                spool.copy_to(13, &mut Vec::new()).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
            let mode = std::os::unix::fs::PermissionsExt::mode(&spool.file.metadata().unwrap().permissions());
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The start-up sweep removes only names a killed fallback spool can leave, and
    /// only stale ones: never another file, nor a name a live process is about to
    /// remove.
    #[test]
    fn the_sweep_removes_only_stale_fallback_spool_names() {
        let dir = scratch();
        let stale = std::time::SystemTime::now() - STALE_SPOOL * 2;
        let generated = format!("{FALLBACK_SPOOL}{}.tmp", uuid::Uuid::new_v4());
        let fresh = format!("{FALLBACK_SPOOL}{}.tmp", uuid::Uuid::new_v4());
        let upper = format!(
            "{FALLBACK_SPOOL}{}.tmp",
            uuid::Uuid::new_v4().hyphenated().to_string().to_uppercase()
        );
        for (name, old) in [
            (generated.as_str(), true),
            (fresh.as_str(), false),
            (upper.as_str(), true),
            (".cliproxy-spool-publisher.tmp", true),
            (".cliproxy-spool-0b6f1d5e.tmp", true),
            (".cliproxy-spool-keep.txt", true),
            ("websocket-timeline-0b6f1d5e.tmp", true),
            ("v1-responses-2026-12-18T101010-0b6f1d5e.log", true),
        ] {
            let file = File::create(dir.join(name)).unwrap();
            if old {
                file.set_modified(stale).unwrap();
            }
        }
        sweep_spools(&dir);
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want = vec![
            fresh.clone(),
            upper.clone(),
            ".cliproxy-spool-0b6f1d5e.tmp".to_owned(),
            ".cliproxy-spool-keep.txt".to_owned(),
            ".cliproxy-spool-publisher.tmp".to_owned(),
            "v1-responses-2026-12-18T101010-0b6f1d5e.log".to_owned(),
            "websocket-timeline-0b6f1d5e.tmp".to_owned(),
        ];
        want.sort();
        assert_eq!(left, want);
        sweep_spools(&dir.join("missing"));
        // A creator whose name a sweep already removed still has its spool.
        forget_name(&dir.join(&generated)).unwrap();
        assert!(forget_name(&dir.join("missing").join("x")).is_ok());
        assert!(tmpfile_unsupported(&io::Error::from_raw_os_error(libc::EOPNOTSUPP)));
        assert!(tmpfile_unsupported(&io::Error::from_raw_os_error(libc::EISDIR)));
        assert!(!tmpfile_unsupported(&io::Error::from_raw_os_error(libc::EACCES)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn deferred_body_boundaries_are_transparent_and_disk_errors_are_sticky() {
        for size in [32 << 20, (32 << 20) + 1] {
            let dir = scratch();
            let capture = Arc::new(Mutex::new(Deferred {
                spool: Some(Spool::new(&dir).unwrap()),
                length: None,
                read: 0,
                captured: 0,
                eof: false,
                truncated: false,
                failed: false,
            }));
            let body = Body::new(RequestBody {
                body: Body::from(vec![b'x'; size]),
                deferred: capture.clone(),
            });
            assert_eq!(axum::body::to_bytes(body, usize::MAX).await.unwrap().len(), size);
            let (section, marker) = capture.lock().unwrap().take().unwrap();
            assert_eq!(section.spilled, 32 << 20);
            assert!(section.memory.is_empty(), "the body stays in its spool");
            assert_eq!(contents(&section), vec![b'x'; 32 << 20]);
            assert!(capture.lock().unwrap().take().is_none(), "taken once");
            assert_eq!(
                marker,
                if size == 32 << 20 {
                    ""
                } else {
                    "[REQUEST BODY TRUNCATED: captured first 33554432 bytes]"
                }
            );
            drop(capture);
            assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
            std::fs::remove_dir_all(dir).unwrap();
        }
        let dir = scratch();
        let mut spool = Spool::new(&dir).unwrap();
        spool.file = unwritable(&dir);
        let capture = Arc::new(Mutex::new(Deferred {
            spool: Some(spool),
            length: None,
            read: 0,
            captured: 0,
            eof: false,
            truncated: false,
            failed: false,
        }));
        let body = Body::new(RequestBody {
            body: Body::from("still forwarded"),
            deferred: capture.clone(),
        });
        assert_eq!(axum::body::to_bytes(body, usize::MAX).await.unwrap(), "still forwarded");
        assert!(capture.lock().unwrap().take().is_none());
        assert_eq!(capture.lock().unwrap().captured, 0);
        drop(capture);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_full_stream_log_queue_marks_the_saved_prefix_without_changing_the_response() {
        use futures_util::FutureExt;

        let dir = scratch();
        let state = management(&dir, true, false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            tx.send(log).unwrap();
            async {
                let frames = (0..102).map(|i| Ok::<_, io::Error>(Bytes::from(format!("data: {i}\n\n"))));
                let body = Body::from_stream(futures_util::stream::iter(frames));
                ([("content-type", "text/event-stream")], body).into_response()
            }
        });
        let mut app = router(&state, authed(app));
        let request = HttpRequest::post("/v1/responses").body(Body::empty()).unwrap();
        let response = app.call(request).await.unwrap();
        let log = rx.try_recv().unwrap();
        // Poll all frames before the writer can run on this single-thread runtime.
        let forwarded = axum::body::to_bytes(response.into_body(), usize::MAX)
            .now_or_never()
            .expect("capture must not wait for the writer")
            .unwrap();
        let expected: String = (0..102).map(|i| format!("data: {i}\n\n")).collect();
        assert_eq!(forwarded, expected);
        log.finished().await;
        let saved = std::fs::read_to_string(&logs(&dir)[0]).unwrap();
        assert!(saved.ends_with("data: 99\n\n\n[RESPONSE BODY TRUNCATED: capture queue full]\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn response_disk_failure_does_not_finalize_early_and_queue_is_nonblocking() {
        let dir = scratch();
        let state = management(&dir, true, false);
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            let sender = sender.clone();
            async move {
                sender.send(log).await.unwrap();
                Body::from_stream(futures_util::stream::pending::<io::Result<Bytes>>())
            }
        });
        let mut app = router(&state, authed(app));
        let response = app
            .call(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let sink = receiver.recv().await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let body = ResponseBody {
            body: Body::from_stream(futures_util::stream::iter(
                (0..102).map(|_| Ok::<_, io::Error>(Bytes::from_static(b"x"))),
            )),
            sink: sink.clone(),
            guard: Completion(None),
            chunks: Some(tx.clone()),
            buffer: false,
        };
        let forwarded = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            axum::body::to_bytes(Body::new(body), usize::MAX),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(forwarded.len(), 102, "stalled logger must not delay/drop client output");
        assert_eq!(rx.len(), 100, "logger alone drops chunks above its queue limit");
        let file = unwritable(&dir);
        let worker = tokio::spawn(spool_response(file, rx, sink.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!worker.is_finished(), "disk failure must wait for HTTP completion");
        assert!(sink.0.lock().unwrap().is_some());
        assert!(logs(&dir).is_empty());
        drop(tx);
        worker.await.unwrap();
        assert!(sink.0.lock().unwrap().is_none());
        assert!(
            logs(&dir).is_empty(),
            "failed stream is not published as a complete log"
        );
        drop(response);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    // Product policy: Request-log hot enablement captures only frames written while enabled; a session transcript remains open until its owner closes it.
    async fn hot_enable_captures_only_frames_written_while_enabled() {
        use futures_util::StreamExt;
        for before_first in [false, true] {
            let dir = scratch();
            let state = management(&dir, false, false);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
                tx.send(log).unwrap();
                async {
                    Response::builder()
                        .header("content-type", "application/json")
                        .body(Body::from_stream(futures_util::stream::iter([
                            Ok::<_, io::Error>(Bytes::from_static(b"first\n")),
                            Ok(Bytes::from_static(b"second\n")),
                        ])))
                        .unwrap()
                }
            });
            let mut app = router(&state, authed(app));
            let response = app
                .call(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/v1/responses")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let log = rx.recv().await.unwrap();
            let enable = || {
                state.rt.publish_config(
                    crate::config::Config::parse("observability: {logs: {request-log: true}}\n").unwrap(),
                )
            };
            if before_first {
                enable();
            }
            let mut body = response.into_body().into_data_stream();
            assert_eq!(body.next().await.unwrap().unwrap(), "first\n");
            enable();
            assert_eq!(body.next().await.unwrap().unwrap(), "second\n");
            assert!(body.next().await.is_none());
            log.finished().await;
            let files = logs(&dir);
            assert_eq!(files.len(), 1);
            let content = std::fs::read_to_string(&files[0]).unwrap();
            assert!(content.contains("second\n"));
            assert_eq!(content.contains("first\n"), before_first);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn codec_round_trips_and_failures_preserve_capture_bytes() {
        use tokio::io::AsyncReadExt;
        let payload = b"data: {\"type\":\"response.completed\",\"text\":\"hello <&>\"}\n\n";
        for encoding in ["gzip", "deflate", "br", "zstd"] {
            let mut encoder: Box<dyn tokio::io::AsyncRead + Unpin> = match encoding {
                "gzip" => Box::new(async_compression::tokio::bufread::GzipEncoder::new(payload.as_slice())),
                "deflate" => Box::new(async_compression::tokio::bufread::DeflateEncoder::new(
                    payload.as_slice(),
                )),
                "br" => Box::new(async_compression::tokio::bufread::BrotliEncoder::new(
                    payload.as_slice(),
                )),
                "zstd" => Box::new(async_compression::tokio::bufread::ZstdEncoder::new(payload.as_slice())),
                _ => unreachable!(),
            };
            let mut compressed = Vec::new();
            encoder.read_to_end(&mut compressed).await.unwrap();
            let mut headers = HeaderMap::new();
            headers.insert("content-encoding", encoding.parse().unwrap());
            let (body, error) = decode(compressed.clone(), &headers, false, None).await;
            assert_eq!(body, payload, "valid {encoding} frame");
            assert!(error.is_none(), "{encoding}: {error:?}");
            // Every truncated prefix either yields a valid prefix or fails without losing raw evidence.
            for end in 0..compressed.len() {
                let prefix = compressed[..end].to_vec();
                let (body, error) = decode(prefix.clone(), &headers, false, None).await;
                if error.is_some() {
                    assert_eq!(body, prefix, "{encoding}: prefix {end}");
                } else {
                    assert!(
                        payload.starts_with(&body),
                        "{encoding}: accepted output must come from the payload"
                    );
                }
            }
            let malformed = b"invalid compressed frame".to_vec();
            let (body, error) = decode(malformed.clone(), &headers, false, None).await;
            assert_eq!(body, malformed);
            assert!(error.is_some(), "{encoding}");
            if encoding == "zstd" {
                let (request, error) = decode(compressed, &headers, true, None).await;
                assert_eq!(request, payload);
                assert!(error.is_none());
                let (request, error) = decode(malformed.clone(), &headers, true, None).await;
                assert_eq!(
                    request, malformed,
                    "undecodable request bytes remain available to the handler"
                );
                assert!(error.is_none());
            }
        }
    }

    /// Serves one request (sending a Cookie) whose handler feeds `events` to the
    /// capture sink and answers `status` with a Set-Cookie, then returns the
    /// persisted log file.
    async fn persisted(
        enabled: bool,
        status: StatusCode,
        events: impl Fn(&RequestLog) + Clone + Send + Sync + 'static,
    ) -> Vec<u8> {
        let dir = scratch();
        let state = management(&dir, enabled, false);
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            let events = events.clone();
            async move {
                events(&log);
                (status, [("set-cookie", "down=c00kie-down-set")], "done")
            }
        });
        let mut app = router(&state, authed(app));
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/fixture")
            .header("cookie", "client=c00kie-client")
            .body(Body::empty())
            .unwrap();
        let response = app.call(request).await.unwrap();
        axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let mut content = Vec::new();
        for _ in 0..500 {
            if let [log] = &logs(&dir)[..] {
                content = std::fs::read(log).unwrap();
                if content.trim_ascii_end().ends_with(b"\ndone") {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(content.trim_ascii_end().ends_with(b"\ndone"), "no complete log");
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&logs(&dir)[0]).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600, "request logs are owner-only");
        drop(app);
        drop(state);
        // A spool removes its file when dropped, after its section was copied into the
        // log, so the log can be complete a moment before the file is gone.
        let mut leftovers = Vec::new();
        for _ in 0..500 {
            leftovers = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|e| e == "tmp"))
                .collect();
            if leftovers.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(leftovers.is_empty(), "spool files left behind: {leftovers:?}");
        std::fs::remove_dir_all(dir).unwrap();
        content
    }

    fn upstream_request<'a>(
        url: &'a str,
        headers: &'a [(String, String)],
        body: &'a [u8],
    ) -> crate::execution::UpstreamRequest<'a> {
        crate::execution::UpstreamRequest {
            url,
            method: "POST",
            headers,
            body,
            provider: "codex",
            auth_id: "",
            auth_label: "",
            auth_type: "",
            auth_value: "",
        }
    }

    #[tokio::test]
    async fn cookie_values_never_reach_persisted_logs() {
        use crate::execution::CaptureEvent::*;
        // Request logging on, and off with a forced error log.
        for enabled in [true, false] {
            let content = persisted(enabled, StatusCode::BAD_GATEWAY, |log| {
                let sink = log.capture_sink();
                let headers = [
                    ("Cookie".into(), "up=c00kie-up".into()),
                    ("Content-Type".into(), "application/json".into()),
                ];
                sink.record(Request(upstream_request("https://fixture.invalid/v1", &headers, b"{}")));
                sink.record(ResponseMetadata(
                    502,
                    &[("Set-Cookie".into(), "up-set=c00kie-up-set".into())],
                ));
                sink.record(ResponseChunk(b"upstream failed"));
            })
            .await;
            let content = String::from_utf8(content).unwrap();
            assert!(!content.contains("c00kie-"), "{content}");
            // Downstream request and upstream request.
            assert_eq!(content.matches("\nCookie: <redacted>\n").count(), 2, "{content}");
            // Downstream response, and the upstream response when it is captured.
            assert_eq!(
                content.matches("\nSet-Cookie: <redacted>\n").count(),
                if enabled { 2 } else { 1 },
                "{content}"
            );
            assert!(content.contains("\nContent-Type: application/json\n"));
        }
    }

    /// #25: the values an exchange's upstream request or socket carried are scrubbed
    /// before a section keeps them: in memory, in its spool file while the request still
    /// runs (a section over `SECTION_MEMORY`), and in the log written at the end. The
    /// request body is the client's own and stays. Text no request carried, and an
    /// exchange recorded without values, keep every byte.
    #[tokio::test]
    async fn sent_values_never_reach_a_section_or_its_spool() {
        use crate::execution::CaptureEvent::*;
        let dir = scratch();
        let state = management(&dir, true, false);
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            async move {
                let sink = log.capture_sink();
                let sent = crate::execution::SentCredentials::new(["at-FAKE"]);
                let headers = [("X-Echo".to_owned(), "echo at-FAKE".to_owned())];
                sink.record_sent(
                    WebsocketRequest(upstream_request("wss://up.example/v1", &headers, b"client at-FAKE")),
                    &sent,
                );
                sink.record_sent(WebsocketHandshake(101, &headers), &sent);
                let big = format!("{{\"message\":\"quoted at-FAKE {}\"}}", "x".repeat(SECTION_MEMORY));
                sink.record_sent(WebsocketResponse(big.as_bytes()), &sent);
                sink.record_sent(WebsocketResponse(br#"{"m":"at\u002dFAKE"}"#), &sent);
                sink.record_sent(
                    WebsocketError {
                        stage: "read",
                        error: "closed: reason at-FAKE",
                        cause: Some("cause at-FAKE"),
                    },
                    &sent,
                );
                sink.record_sent(WebsocketResponse(br#"{"m":"at-OTHER"}"#), &sent);
                sink.record(WebsocketResponse(br#"{"unbound":"at-FAKE-UNBOUND"}"#));
                // The spool already holds what passed the memory bound.
                let spools: Vec<Vec<u8>> = {
                    let locked = log.0.lock().unwrap();
                    let record = locked.as_ref().unwrap();
                    [&record.api_timeline, &record.api_request, &record.api_response]
                        .into_iter()
                        .filter_map(|section| section.spool.as_ref())
                        .map(spool_bytes)
                        .collect()
                };
                assert!(!spools.is_empty(), "the section spooled");
                for spool in &spools {
                    // The client's own request body aside.
                    let spool = String::from_utf8_lossy(spool).replace("client at-FAKE", "");
                    assert!(!sent.exposes(spool.as_bytes()), "{spool}");
                    assert!(spool.contains("quoted [REDACTED] xxx"), "{spool}");
                }
                (StatusCode::OK, "done")
            }
        });
        let mut app = router(&state, authed(app));
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/fixture")
            .body(Body::empty())
            .unwrap();
        let response = app.call(request).await.unwrap();
        axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        // Complete: the response and the timeline are in, and no spool file is left.
        let mut content = String::new();
        for _ in 0..500 {
            let spooling = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "tmp"));
            if let ([log], false) = (&logs(&dir)[..], spooling) {
                content = std::fs::read_to_string(log).unwrap();
                if content.contains("\ndone") && content.contains("unbound") {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            content.contains("\ndone") && content.contains("unbound"),
            "no complete log: {content} {:?}",
            std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .collect::<Vec<_>>()
        );
        let sent = crate::execution::SentCredentials::new(["at-FAKE"]);
        // The unbound exchange keeps its bytes; every bound one is scrubbed.
        let bound = content
            .replace(r#"{"unbound":"at-FAKE-UNBOUND"}"#, "")
            .replace("client at-FAKE", "");
        assert!(!sent.exposes(bound.as_bytes()), "{bound}");
        for kept in [
            "X-Echo: echo [REDACTED]",
            "quoted [REDACTED] xxx",
            "[REDACTED: 20 bytes carried an upstream credential]",
            "Error: closed: reason [REDACTED]",
            r#"{"m":"at-OTHER"}"#,
            r#"{"unbound":"at-FAKE-UNBOUND"}"#,
            "client at-FAKE",
        ] {
            assert!(content.contains(kept), "{kept}: {content}");
        }
        drop(app);
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn upstream_url_credentials_are_redacted_in_logs() {
        use crate::execution::CaptureEvent::*;
        let content = persisted(true, StatusCode::OK, |log| {
            let sink = log.capture_sink();
            sink.record(Request(upstream_request(
                "https://alice:pw-h1dden@proxy.example/v1/models?alt=sse&key=AIza-h1dden-query-123&access_token=tok-x-h1dden-x-456#frag",
                &[],
                b"",
            )));
            sink.record(WebsocketRequest(upstream_request(
                "wss://bob:pw2-h1dden@ws.example/realtime?client_secret=cs-xx-h1dden-xx-789&model=gpt",
                &[],
                b"",
            )));
            // A scheme-relative base-url is captured before the transport refuses it.
            sink.record(Request(upstream_request("//carol:pw3-h1dden@relay.example/v1", &[], b"")));
            sink.record(ResponseError(
                "error sending request for uri (https://proxy.example/v1?key=AIza-h1dden-err-1): client error (Connect)",
            ));
            sink.record(WebsocketError {
                stage: "dial",
                error: "dial failed: error sending request for uri (ws://127.0.0.1:9/v1?key=QUERY-h1dden-err-2/responses)",
                cause: None,
            });
            // A value the request carried is scrubbed before the URL is masked, so no
            // piece of it survives the masking.
            let sent = crate::execution::SentCredentials::new(["bound-placeholder-0007"]);
            sink.record_sent(
                Request(upstream_request(
                    "https://proxy.example/v1?auth=bound-placeholder-0007",
                    &[],
                    b"",
                )),
                &sent,
            );
            sink.record_sent(
                ResponseError("uri (https://proxy.example/v1?auth=bound-placeholder-0007): closed"),
                &sent,
            );
        })
        .await;
        let content = String::from_utf8(content).unwrap();
        assert!(!content.contains("h1dden"), "{content}");
        assert!(!content.contains("bound-") && !content.contains("0007"), "{content}");
        assert!(
            !content.contains("alice") && !content.contains("bob:") && !content.contains("carol"),
            "{content}"
        );
        assert!(
            content.contains(
                "Error: error sending request for uri (https://proxy.example/v1?key=<redacted> client error (Connect)"
            ),
            "{content}"
        );
        let line = |prefix: &str| {
            content
                .lines()
                .find(|l| l.starts_with(prefix))
                .unwrap_or_else(|| panic!("no {prefix} in {content}"))
                .to_owned()
        };
        let http = line("Upstream URL: https://<redacted>@proxy.example/v1/models?alt=sse&key=");
        assert!(http.contains("&access_token=") && http.ends_with("#frag"), "{http}");
        let ws = line("Upstream URL: wss://<redacted>@ws.example/realtime?client_secret=");
        assert!(ws.ends_with("&model=gpt"), "{ws}");

        for url in [
            "https://host.example/v1/users/a@b.example?alt=sse",
            "http://127.0.0.1:8080/v1#a@b",
            "https://host.example/v1?model=gpt",
        ] {
            assert_eq!(logged_url(url), url);
        }
        assert_eq!(
            logged_url("https://u:p@host.example"),
            "https://<redacted>@host.example"
        );
        assert_eq!(
            logged_url("https://user@host.example/x"),
            "https://<redacted>@host.example/x"
        );
        assert_eq!(
            logged_url("//u:p@relay.example/v1?key=SENTINEL-0006"),
            "//<redacted>@relay.example/v1?key=SENT...0006"
        );
        // Upstream URLs also mask signed and other credential-like names; the client
        // query masking keeps Go's names.
        let signed = "https://h.example/v1?sig=SIGNATURE-0001&X-Amz-Signature=abcdef-0002&password=hunter-0003&auth=bearer-0004&mykey=keyval-0005&model=gpt";
        assert_eq!(
            logged_url(signed),
            "https://h.example/v1?sig=SIGN...0001&X-Amz-Signature=abcd...0002&password=hunt...0003&auth=bear...0004&mykey=keyv...0005&model=gpt"
        );
        assert_eq!(
            mask_query("sig=SIGNATURE-0001&model=gpt"),
            "sig=SIGNATURE-0001&model=gpt"
        );
    }

    /// `Error:` lines pass every URL they quote through the upstream URL masking and keep
    /// the rest of the text. The values are synthetic.
    #[test]
    fn error_lines_mask_the_urls_they_quote() {
        // A short value is not partly shown, however much text follows the URL.
        assert_eq!(
            logged_text("uri (https://h.example/v1?key=abcdefgh): x"),
            "uri (https://h.example/v1?key=<redacted> x"
        );
        assert_eq!(
            logged_text("uri (https://h.example/v1?key=AIza-0123456789): client error (Connect)"),
            "uri (https://h.example/v1?key=<redacted> client error (Connect)"
        );
        assert_eq!(
            logged_text("a http://u:p@h.example/x b \"wss://h.example/y?token=abcdefghijkl\" c"),
            "a http://<redacted>@h.example/x b \"wss://h.example/y?token=<redacted>\" c"
        );
        assert_eq!(logged_text("no url: status 500"), "no url: status 500");
        assert_eq!(
            logged_text("Post \"https://h.example/v1?alt=sse\": EOF."),
            "Post \"https://h.example/v1?alt=sse\": EOF."
        );
        // Punctuation does not end the URL: it is masked with the value it may belong to.
        assert_eq!(
            logged_text("(https://h.example/a)b?key=SENTINEL-0001)"),
            "(https://h.example/a)b?key=<redacted>"
        );
        assert_eq!(
            logged_text("https://u:p)w@h.example/x"),
            "https://<redacted>@h.example/x"
        );
        // A URL glued to another is not masked on its own: the span goes whole.
        for glued in [
            "https://a.example/x,https://u:pw@b.example/y",
            "https://a.example/x?alt=sse,https://b.example/y?token=SENTINEL-0002",
            "https://a.example/x#f,https://b.example/y?key=SENTINEL-0003",
            "https://a.example/x,//u:pw@b.example/y",
        ] {
            assert_eq!(logged_text(&format!("({glued}): x")), "(<redacted> x", "{glued}");
        }
        // Multibyte text around a URL.
        assert_eq!(
            logged_text("\u{e9}https://h.example/v?token=abcdefghijkl \u{e9}"),
            "\u{e9}https://h.example/v?token=<redacted> \u{e9}"
        );
        assert_eq!(logged_text("\u{e9}://x"), "\u{e9}://x");
        // A scheme-relative URL that starts a word is a URL too; a `//` inside a word
        // is not.
        assert_eq!(
            logged_text("refused (//u:p@relay.example/v1?key=SENTINEL-0004): x"),
            "refused (//<redacted>@relay.example/v1?key=<redacted> x"
        );
        assert_eq!(logged_text("a//b c // d"), "a//b c // d");
        assert_eq!(logged_text("https://a.example/x//u:p@b.example/y: x"), "<redacted> x");
        assert_eq!(
            logged_text("(https://h.example/v1?alt=sse). x"),
            "(https://h.example/v1?alt=sse). x"
        );
        // A scheme-like text inside a query value is masked with the value.
        assert_eq!(
            logged_text("https://h.example/v1?token=abc://SENTINEL-0001"),
            "https://h.example/v1?token=<redacted>"
        );
    }

    /// Library error texts as a transport diagnostic carries them: URLs with userinfo and
    /// query, proxy and auth header lines, short keys, cookies and line injection.
    const HOSTILE_CAUSES: [&str; 6] = [
        "connect (ConnectionRefused): error sending request for uri (wss://alice:pw-h1dden@proxy.example/v1/responses?api_key=sk-h1dden#h1dden): tcp connect error: Connection refused (os error 111)",
        "proxy_connect: tunnel refused, sent Proxy-Authorization: Basic YWxpY2U6aDFkZGVu and authorization=Bearer%20h1dden",
        "io (Other): IO error: bad\r\n=== API RESPONSE 9 ===\nAuthorization: Bearer sk-h1dd3n\u{1b}[31m\u{2028}x-api-key: h1dden",
        "unclassified: token=ab api_key: k1 \"client_secret\":\"h1dden\" Token zz",
        "socks5: refused by bob:h1dden@10.0.0.1:1080",
        "tls: alert from upstream; Cookie: session=h1dden; other=h1dden2",
    ];

    #[test]
    fn transport_causes_are_redacted_before_logging() {
        for cause in HOSTILE_CAUSES {
            let logged = logged_cause(cause);
            assert!(!logged.contains("h1dden") && !logged.contains("h1dd3n"), "{logged}");
            assert!(
                !logged.contains("YWxpY2U6aDFkZGVu") && !logged.contains("alice"),
                "{logged}"
            );
            assert!(!logged.chars().any(|c| c.is_control() || c == '\u{2028}'), "{logged:?}");
        }
        assert_eq!(
            logged_cause(HOSTILE_CAUSES[0]),
            "connect (ConnectionRefused): error sending request for uri (wss://<redacted>@proxy.example/v1/responses?<redacted>): tcp connect error: Connection refused (os error 111)"
        );
        assert_eq!(
            logged_cause(HOSTILE_CAUSES[2]),
            "io (Other): IO error: bad\\u{d}\\u{a}=== API RESPONSE 9 ===\\u{a}Authorization:<redacted>"
        );
        // Short values are redacted whole, not shortened; a header-style value fails
        // closed to the end.
        assert_eq!(
            logged_cause(HOSTILE_CAUSES[3]),
            "unclassified: token=<redacted> api_key:<redacted>"
        );
        assert_eq!(
            logged_cause(HOSTILE_CAUSES[5]),
            "tls: alert from upstream; Cookie:<redacted>"
        );
        // Evidence without credentials passes through unchanged.
        for plain in [
            "eof: the stream ended without a close frame",
            "remote_close: code 1011",
            "local_timeout: writing a 42-byte frame took longer than 10s",
            "dns: error sending request for uri (wss://chatgpt.example/backend-api/codex/responses): dns error: failed to lookup address information",
            "connect (ConnectionRefused): error sending request for uri (http://127.0.0.1:40321/responses): client error (Connect): tcp connect error: Connection refused (os error 111)",
            "tls: error sending request for uri (https://127.0.0.1:40269/responses): client error (Connect): [WRONG_VERSION_NUMBER]",
            "eof: WebSocket protocol error: Connection reset without closing handshake",
            "local_timeout: no application message within 300ms",
        ] {
            assert_eq!(logged_cause(plain), plain);
        }
        // Bounded, cut at a space, with the cut marked.
        let long = format!("io (Other): {}", "word ".repeat(2000));
        let logged = logged_cause(&long);
        assert!(
            logged.len() <= MAX_CAUSE && logged.ends_with("word [truncated]"),
            "{}",
            logged.len()
        );
        let logged = logged_cause(&"x".repeat(5000));
        assert!(
            logged.len() <= MAX_CAUSE && logged.ends_with("x [truncated]"),
            "{}",
            logged.len()
        );
    }

    /// Credential fields in the shapes HTTP and JSON allow: no space after the colon,
    /// repeated or non-space whitespace, mixed case, `name = value`, quoted and escaped
    /// JSON, multi-word Digest values, folded lines, cookies, query strings outside a
    /// URL. Every fake secret contains `Zq9`; none of it may reach the log.
    const CREDENTIAL_FIELD_CAUSES: &[&str] = &[
        "Authorization:Bearer Zq9secretA",
        "x-api-key:  Zq9secretB",
        "authorization=Bearer Zq9secretC",
        "AUTHORIZATION:\tBasic Zq9secretD",
        "Proxy-Authorization: Digest username=\"u\", realm=\"r\", response=\"Zq9secretE\"",
        "authorization: Basic  Zq9secretF",
        "sent Bearer   Zq9secretG",
        "sent bEaReR\tZq9secretH",
        "{\"headers\":{\"Authorization\":\"Bearer Zq9secretI\"}}",
        "{\\\"api_key\\\":\\\"Zq9secretJ\\\"}",
        "model=gpt&token=Zq9secretK&x=1",
        "Authorization : Bearer Zq9secretL",
        "Authorization\r\n Bearer Zq9secretM",
        "Cookie: a=Zq9secretN; b=Zq9secretO",
        "token=\"Zq9secretP Zq9secretQ\"",
        "password='Zq9secretR'",
        "Authorization: Negotiate Zq9secretS",
        "Authorization:\u{a0}Bearer\u{a0}Zq9secretT",
        "Bearer\u{1b}Zq9secretU",
        "secret= Zq9secretV",
        "https://u:Zq9secretW@h.example/p?q=Zq9secretX#Zq9secretY",
        "proxy at u:Zq9secretZ@10.0.0.1:8080",
        "headers[authorization]=Zq9secretAA",
        "Bearer:Zq9secretAB",
        "token=Zq9secretAC\u{2028}Bearer Zq9secretAD",
        "authorization=Bearer%20Zq9secretAE",
        "token=\"Zq9\\\"secretAF Zq9secretAG\"",
        "authorization= \"Basic Zq9secretAH\"",
        "Authorization\t:\tBearer\t\tZq9secretAI",
        "Authorization: Digest\r\n\tresponse=\"Zq9secretAJ\"",
        "uri (https://h.example/r/https://u:Zq9secretAK@x.example/): refused",
        "Digest username=\"u\", response=\"Zq9secretAL\"",
        "X-Amz-Signature=Zq9secretAM;Credential=Zq9secretAN",
    ];

    #[test]
    fn credential_field_values_are_redacted_whatever_the_spacing() {
        for cause in CREDENTIAL_FIELD_CAUSES {
            let logged = logged_cause(cause);
            assert!(!logged.contains("Zq9"), "{cause:?} -> {logged:?}");
            assert!(!logged.chars().any(|c| c.is_control()), "{logged:?}");
        }
        // Near the cut: the redaction happens first, so truncation cannot expose a value.
        let long = format!("{} Authorization: Bearer Zq9secret", "x".repeat(1000));
        assert!(!logged_cause(&long).contains("Zq9"));
        // The header name and the text before the value stay readable.
        for (cause, logged) in [
            ("Authorization:Bearer Zq9secretA", "Authorization:<redacted>"),
            ("x-api-key:  Zq9secretB", "x-api-key:<redacted>"),
            ("authorization=Bearer Zq9secretC", "authorization=<redacted>"),
            ("model=gpt&token=Zq9secretK&x=1", "model=gpt&token=<redacted>&x=1"),
            ("sent Bearer   Zq9secretG then", "sent Bearer   <redacted> then"),
            ("key=a key:b", "key=<redacted> key:<redacted>"),
            (
                "proxy_connect: tunnel refused by u:Zq9secretZ@10.0.0.1:8080 (os error 111)",
                "proxy_connect: tunnel refused by <redacted>@10.0.0.1:8080 (os error 111)",
            ),
        ] {
            assert_eq!(logged_cause(cause), logged, "{cause:?}");
        }
    }

    #[tokio::test]
    async fn credential_field_values_never_reach_the_persisted_cause() {
        use crate::execution::CaptureEvent::*;
        let content = persisted(true, StatusCode::OK, |log| {
            let sink = log.capture_sink();
            for cause in CREDENTIAL_FIELD_CAUSES {
                sink.record(WebsocketError {
                    stage: "dial",
                    error: "codex websockets executor: dial failed",
                    cause: Some(cause),
                });
            }
        })
        .await;
        let content = String::from_utf8(content).unwrap();
        assert!(!content.contains("Zq9"), "{content}");
        assert_eq!(
            content
                .matches("Error: codex websockets executor: dial failed\nCause: ")
                .count(),
            CREDENTIAL_FIELD_CAUSES.len(),
            "{content}"
        );
    }

    /// The diagnostic reaches the persisted log as a `Cause:` line after Go's `Error:`
    /// line, redacted and on one line; an event without one is written as before.
    #[tokio::test]
    async fn websocket_error_causes_reach_the_log_redacted() {
        use crate::execution::CaptureEvent::*;
        let content = persisted(true, StatusCode::OK, |log| {
            let sink = log.capture_sink();
            for cause in HOSTILE_CAUSES {
                sink.record(WebsocketError {
                    stage: "dial",
                    error: "codex websockets executor: dial failed",
                    cause: Some(cause),
                });
            }
            sink.record(WebsocketError {
                stage: "upstream_error",
                error: "{\"error\":\"go text\"}",
                cause: None,
            });
        })
        .await;
        let content = String::from_utf8(content).unwrap();
        assert!(!content.contains("h1dden") && !content.contains("h1dd3n"), "{content}");
        assert!(!content.contains("\n=== API RESPONSE 9"), "{content}");
        assert_eq!(content.matches("\nCause: ").count(), HOSTILE_CAUSES.len(), "{content}");
        assert_eq!(
            content
                .matches("Error: codex websockets executor: dial failed\nCause: ")
                .count(),
            HOSTILE_CAUSES.len(),
            "{content}"
        );
        assert!(
            content.contains("Stage: upstream_error\nError: {\"error\":\"go text\"}\n\n"),
            "{content}"
        );
    }

    #[tokio::test]
    async fn large_upstream_sections_stay_bounded_in_memory() {
        use crate::execution::CaptureEvent::*;
        let body = vec![b'q'; 20 << 20];
        let chunk: Vec<u8> = (0..64 << 10).map(|i| b'a' + (i % 26) as u8).collect();
        const CHUNKS: usize = 640;
        let events = {
            let body = body.clone();
            let chunk = chunk.clone();
            move |log: &RequestLog| {
                let sink = log.capture_sink();
                sink.record(Request(upstream_request("https://fixture.invalid/v1", &[], &body)));
                sink.record(ResponseMetadata(200, &[]));
                for _ in 0..CHUNKS {
                    sink.record(ResponseChunk(&chunk));
                }
                let locked = log.0.lock().unwrap();
                let record = locked.as_ref().unwrap();
                for section in [&record.api_request, &record.api_response] {
                    assert!(section.spool.is_some());
                    assert!(
                        section.memory.capacity() <= 2 * SECTION_MEMORY,
                        "{}",
                        section.memory.capacity()
                    );
                }
            }
        };
        let content = persisted(true, StatusCode::OK, events).await;
        let find = |from: usize, needle: &[u8]| {
            from + content[from..]
                .windows(needle.len())
                .position(|w| w == needle)
                .unwrap_or_else(|| panic!("missing {}", String::from_utf8_lossy(needle)))
        };
        let expect = |at: usize, want: &[u8]| {
            assert!(content.len() >= at + want.len() && &content[at..at + want.len()] == want);
        };
        let request = find(0, b"=== API REQUEST 1 ===\n");
        let start = find(request, b"\nBody:\n") + b"\nBody:\n".len();
        expect(start, &[&body[..], b"\n\n\n=== API RESPONSE 1 ===\n"].concat());
        let response = find(start + body.len(), b"=== API RESPONSE 1 ===\n");
        let start = find(response, b"\nBody:\n") + b"\nBody:\n".len();
        let mut stream = vec![chunk.clone(); CHUNKS].join(&b"\n\n"[..]);
        stream.extend_from_slice(b"\n\n\n=== RESPONSE ===\nStatus: 200\n");
        expect(start, &stream);
    }

    /// A section writes the same bytes, and pads the log the same way, whether it kept
    /// them in memory or spooled them: written in pieces across the memory bound, or
    /// made from bytes already in a spool.
    #[test]
    fn spooled_sections_write_the_bytes_of_in_memory_ones() {
        let dir = scratch();
        let text: Vec<u8> = (0..3 * SECTION_MEMORY + 17).map(|i| b'a' + (i % 23) as u8).collect();
        for body in [
            Vec::new(),
            b"\n\n".to_vec(),
            b"=== API REQUEST 1 ===\nshort\n".to_vec(),
            vec![b'z'; SECTION_MEMORY],
            vec![b'z'; SECTION_MEMORY + 1],
            [&text[..], b"\n\n"].concat(),
            [b"\r\n".as_slice(), &text, b"\n"].concat(),
        ] {
            let memory = Section::from_vec(body.clone());
            let mut pieces = Section::new();
            for piece in body.chunks(SECTION_MEMORY / 3 + 5) {
                pieces.append(&dir, piece);
            }
            let mut whole = Section::new();
            whole.append(&dir, &body);
            let mut spool = Spool::new(&dir).unwrap();
            spool.file.write_all(&body).unwrap();
            let from_spool = Section::from_spool(spool, body.len() as u64).unwrap();
            if body.len() > SECTION_MEMORY {
                assert!(
                    pieces.spool.is_some() && whole.spool.is_some(),
                    "{} spooled",
                    body.len()
                );
                assert!(pieces.memory.len() <= SECTION_MEMORY);
            }
            for section in [&pieces, &whole, &from_spool] {
                assert_eq!(contents(section), body);
                assert_eq!(section.head, memory.head);
                assert_eq!(section.trailing(), memory.trailing());
                assert_eq!(section.blank, memory.blank);
                assert_eq!(section.is_empty(), memory.is_empty());
                let (mut logged, mut expected) = (Vec::new(), Vec::new());
                super::section(&mut logged, "API RESPONSE", section, None).unwrap();
                super::section(&mut expected, "API RESPONSE", &memory, None).unwrap();
                assert_eq!(logged, expected);
            }
        }
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "spools stay unnamed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A section whose spool fails keeps what it saved, holds nothing more in memory,
    /// and says in the log how much it dropped.
    #[test]
    fn a_failed_spool_drops_bytes_instead_of_buffering_them() {
        let dir = scratch();
        let mut section = Section::new();
        section.append(&dir, b"kept\n");
        section.spool = Some(Spool { file: unwritable(&dir) });
        for _ in 0..64 {
            section.append(&dir, &vec![b'x'; SECTION_MEMORY]);
        }
        assert!(section.memory.len() <= SECTION_MEMORY, "{}", section.memory.len());
        assert_eq!(section.lost, 64 * SECTION_MEMORY as u64);
        assert_eq!(section.trailing(), 0);
        assert_eq!(
            contents(&section),
            format!(
                "kept\n\n[LOG SECTION INCOMPLETE: {} bytes were dropped because the capture spool could not be written]",
                64 * SECTION_MEMORY
            )
            .into_bytes()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Decoding streams into a spooled section: a body larger than the memory bound
    /// decodes, and truncates at its limit, to the bytes an in-memory decode gives.
    #[tokio::test]
    async fn large_bodies_decode_from_and_into_spools() {
        let dir = scratch();
        let mut zstd = HeaderMap::new();
        zstd.insert("content-encoding", "zstd".parse().unwrap());
        let plain = sample_text(4 * SECTION_MEMORY + 3);
        let compressed = zstd::encode_all(&plain[..], 3).unwrap();
        let mut spool = Spool::new(&dir).unwrap();
        spool.file.write_all(&compressed).unwrap();
        let raw = Section::from_spool(spool, compressed.len() as u64).unwrap();
        let (body, undecoded) = decode_logged_request(Raw::Section(raw), &zstd, 1 << 30, &dir).await;
        assert!(!undecoded);
        assert!(body.spool.is_some() && body.memory.len() <= SECTION_MEMORY);
        assert_eq!(contents(&body), plain);
        let limit = 2 * SECTION_MEMORY as u64 + 1;
        let (body, undecoded) = decode_logged_request(Raw::Slice(&compressed), &zstd, limit, &dir).await;
        assert!(!undecoded);
        assert_eq!(
            contents(&body),
            [&plain[..limit as usize], b"\n[DECOMPRESSED REQUEST BODY TRUNCATED]"].concat()
        );
        assert_eq!(decode_request(compressed, &zstd, limit).await, (contents(&body), false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An eagerly captured request body leaves the record's memory for its spool while
    /// the request runs, and the log shows it byte for byte.
    #[tokio::test]
    async fn eager_request_bodies_are_spooled_not_retained() {
        let dir = scratch();
        let state = management(&dir, true, false);
        let body = [&sample_text(3 * SECTION_MEMORY)[..], b"\"stream\": true}\n"].concat();
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| async move {
            {
                let locked = log.0.lock().unwrap();
                let record = locked.as_ref().unwrap();
                assert!(record.request_body.spool.is_some());
                assert!(record.request_body.memory.len() <= SECTION_MEMORY);
                assert!(record.request_streams);
            }
            "done"
        });
        let mut app = router(&state, authed(app));
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/fixture")
            .body(Body::from(body.clone()))
            .unwrap();
        let response = app.call(request).await.unwrap();
        axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let mut content = Vec::new();
        for _ in 0..500 {
            if let [log] = &logs(&dir)[..] {
                content = std::fs::read(log).unwrap();
                if content.trim_ascii_end().ends_with(b"done") {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let expected = [b"=== REQUEST BODY ===\n".as_slice(), &body, b"\n\n=== RESPONSE ===\n"].concat();
        assert!(
            find(&content, &expected),
            "{}",
            String::from_utf8_lossy(&content[..400.min(content.len())])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A stream whose spool cannot be made keeps a bounded head in its section, and the
    /// log says how much of the rest it dropped, instead of growing in memory or
    /// writing an empty response.
    #[tokio::test]
    async fn a_stream_without_a_spool_stays_bounded_and_says_so() {
        use futures_util::StreamExt;
        let dir = scratch();
        failing_spools::add(&dir);
        let state = management(&dir, true, false);
        let chunk = vec![b'e'; 16 << 10];
        const CHUNKS: usize = 40;
        let app = axum::Router::new().fallback({
            let chunk = chunk.clone();
            move |axum::Extension(log): axum::Extension<RequestLog>| {
                let chunk = chunk.clone();
                async move {
                    let stream = futures_util::stream::iter(0..CHUNKS).map(move |i| {
                        if i + 1 == CHUNKS {
                            let locked = log.0.lock().unwrap();
                            let record = locked.as_ref().unwrap();
                            assert!(record.streaming && record.response_spool.is_none());
                            assert!(record.response.memory.len() <= SECTION_MEMORY);
                        }
                        Ok::<_, io::Error>(Bytes::from(chunk.clone()))
                    });
                    ([("content-type", "text/event-stream")], Body::from_stream(stream))
                }
            }
        });
        let mut app = router(&state, authed(app));
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/fixture")
            .body(Body::from("{}"))
            .unwrap();
        let response = app.call(request).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.len(), CHUNKS * chunk.len(), "the client gets the whole stream");
        let mut content = String::new();
        for _ in 0..500 {
            if let [log] = &logs(&dir)[..] {
                content = String::from_utf8_lossy(&std::fs::read(log).unwrap()).into_owned();
                if content.contains("[LOG SECTION INCOMPLETE") {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let kept = SECTION_MEMORY / chunk.len() * chunk.len();
        let lost = CHUNKS * chunk.len() - kept;
        let expected = format!(
            "\n{}\n[LOG SECTION INCOMPLETE: {lost} bytes were dropped because the capture spool could not be written]",
            "e".repeat(kept)
        );
        assert!(content.contains(&expected), "{}", &content[..content.len().min(600)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A decoding stage that loses bytes to a failed spool stops the decode: the next
    /// stage never sees a prefix that ends on a member boundary and decodes cleanly. The
    /// log keeps the raw body, marked as still encoded.
    #[tokio::test]
    async fn an_incomplete_intermediate_stage_stops_decoding() {
        use std::io::Write as _;
        let dir = scratch();
        failing_spools::add(&dir);
        let stored = |data: &[u8]| {
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
            encoder.write_all(data).unwrap();
            encoder.finish().unwrap()
        };
        // A first member exactly as long as the memory a section keeps.
        let first = (SECTION_MEMORY - 200..SECTION_MEMORY)
            .map(|n| stored(&sample_text(n)))
            .find(|member| member.len() == SECTION_MEMORY)
            .expect("a member of exactly SECTION_MEMORY bytes");
        let inner = [first, stored(b"the second member")].concat();
        let raw = zstd::encode_all(&inner[..], 3).unwrap();
        assert!(raw.len() < SECTION_MEMORY);
        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", "gzip, zstd".parse().unwrap());
        let (body, undecoded) = decode_logged_request(Raw::Slice(&raw), &headers, 1 << 30, &dir).await;
        assert!(undecoded);
        assert_eq!(contents(&body), raw);
        // A raw section that already lost bytes is not decoded at all.
        let mut lossy = Section::new();
        lossy.lost = 1;
        lossy.memory = raw.clone();
        let (body, undecoded) = decode_logged_request(Raw::Section(lossy), &headers, 1 << 30, &dir).await;
        assert!(undecoded && body.lost == 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A downstream timeline whose spool fails keeps what it saved and drops every later
    /// event, even once the disk recovers, and the log marks it incomplete: no event is
    /// appended after a damaged one.
    #[tokio::test]
    async fn a_failed_timeline_spool_drops_later_events_and_says_so() {
        let dir = scratch();
        failing_spools::add(&dir);
        let state = management(&dir, true, false);
        let spool_dir = dir.clone();
        let app = axum::Router::new().fallback(move |axum::Extension(log): axum::Extension<RequestLog>| {
            let spool_dir = spool_dir.clone();
            async move {
                let timeline = log.detach_websocket().unwrap();
                let sent = crate::execution::SentCredentials::default();
                timeline
                    .append_part(&[b"first ".as_slice(), &vec![b'a'; 40 << 10]].concat(), &sent)
                    .unwrap();
                timeline
                    .append_part(&[b"second ".as_slice(), &vec![b'b'; 40 << 10]].concat(), &sent)
                    .unwrap();
                failing_spools::remove(&spool_dir);
                timeline.append_part(b"after recovery", &sent).unwrap();
                drop(timeline);
                StatusCode::OK
            }
        });
        let mut app = router(&state, authed(app));
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/fixture")
            .body(Body::empty())
            .unwrap();
        let response = app.call(request).await.unwrap();
        axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let mut content = String::new();
        for _ in 0..500 {
            if let [log] = &logs(&dir)[..] {
                content = String::from_utf8_lossy(&std::fs::read(log).unwrap()).into_owned();
                if content.contains("=== WEBSOCKET TIMELINE") {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // The second part's separator still fitted in memory; the part, its newline and
        // everything after it were dropped.
        let lost = "second ".len() + (40 << 10) + "\n".len() + "\n".len() + "after recovery".len() + 1;
        let expected = format!(
            "=== WEBSOCKET TIMELINE ===\nfirst {}\n\n\n[LOG SECTION INCOMPLETE: {lost} bytes were dropped because the capture spool could not be written]\n\n\n",
            "a".repeat(40 << 10)
        );
        assert!(content.contains(&expected), "{}", &content[..content.len().min(300)]);
        assert!(!content.contains("after recovery"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
