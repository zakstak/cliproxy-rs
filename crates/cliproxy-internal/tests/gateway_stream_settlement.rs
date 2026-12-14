//! How a retained provider's stream settles (#262): once, with the usage, response
//! status and credential classification of the way it ended. Each case goes through the
//! real router, dispatch, usage tracker and scheduler, against a loopback mock upstream
//! with a fake key from a private auth-dir.
//!
//! - The client leaving before the first event or mid-stream is a cancellation: one
//!   `context canceled` record with the proxy's status 499
//!   (`cliproxy_internal::providers::cancel`), the abandoned upstream request closed, no
//!   replay, and an attempt the scheduler counts as cancelled.
//! - A stream ends with its upstream's terminal event, even when the upstream keeps its
//!   body open after it or the event arrives split across reads. The client's response
//!   ends there, and a client that leaves as soon as it has the event (as Codex does)
//!   leaves a completed attempt with the event's usage.
//! - A Claude stream completes only on `message_stop`: an `error` event, or a clean end
//!   of the body before `message_stop`, is a failure (Go v8.0.35
//!   `claude_executor_stream.go`), never a success.
//!
//! Each phase waits on a signal (the mock read the request, wrote its last piece, saw
//! the proxy close the connection, or the client read an event), never a fixed sleep.
//! Expected values come from the provider event examples here, not from running the
//! proxy.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cliproxy_internal::config::Config;
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use cliproxy_internal::runtime::AttemptStats;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Every wait in these tests ends by this deadline.
const BOUND: Duration = Duration::from_secs(10);
/// How long a test watches for a second record after the first.
const QUIET: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Claude,
    Codex,
    Xai,
    Meta,
}

impl Provider {
    fn config(self, upstream: &str) -> String {
        let (section, base) = match self {
            Provider::Claude => ("claude-api-key", format!("http://{upstream}")),
            Provider::Codex => ("codex-api-key", format!("http://{upstream}/v1")),
            Provider::Xai => ("xai-api-key", format!("http://{upstream}/v1")),
            Provider::Meta => ("meta-api-key", format!("http://{upstream}/v1")),
        };
        format!("{section}:\n  - api-key: sk-FAKE-LOCAL-ONLY\n    base-url: {base}\n")
    }

    fn model(self) -> &'static str {
        match self {
            Provider::Claude => "claude-opus-4-6",
            Provider::Codex => "gpt-5.5",
            Provider::Xai => "grok-4.7",
            Provider::Meta => "muse-spark-1.3",
        }
    }
}

/// The client formats, each on its own route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Client {
    Messages,
    Chat,
    Responses,
}

const CLIENTS: [Client; 3] = [Client::Messages, Client::Chat, Client::Responses];

impl Client {
    fn request(self, model: &str) -> (&'static str, String) {
        let body = match self {
            Client::Messages => {
                json!({"model": model, "max_tokens": 16, "stream": true, "messages": [{"role": "user", "content": "hi"}]})
            }
            Client::Chat => json!({"model": model, "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
            Client::Responses => json!({"model": model, "stream": true, "input": "hi"}),
        };
        let path = match self {
            Client::Messages => "/v1/messages",
            Client::Chat => "/v1/chat/completions",
            Client::Responses => "/v1/responses",
        };
        (path, body.to_string())
    }

    /// Text that appears in this client's rendering of the upstream's terminal event.
    fn terminal_marker(self) -> &'static str {
        match self {
            Client::Messages => "\"type\":\"message_stop\"",
            Client::Chat => "\"finish_reason\":\"stop\"",
            Client::Responses => "\"type\":\"response.completed\"",
        }
    }
}

// --- upstream events -------------------------------------------------------------------

fn named(event: &Value) -> String {
    format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())
}

/// A Claude Messages stream (Anthropic's streaming example shape): 7 input tokens, 3
/// output tokens.
mod claude {
    use super::*;

    pub fn start() -> String {
        named(
            &json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant",
            "model": "claude-opus-4-6", "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 7, "output_tokens": 1}}}),
        )
    }

    pub fn text() -> String {
        [
            named(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})),
            named(&json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}})),
            named(&json!({"type": "content_block_stop", "index": 0})),
            named(
                &json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"output_tokens": 3}}),
            ),
        ]
        .concat()
    }

    pub fn stop() -> String {
        named(&json!({"type": "message_stop"}))
    }

    /// Anthropic's mid-stream error event (docs "Error events").
    pub fn overloaded() -> String {
        named(&json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}))
    }
}

/// A Responses stream (OpenAI's streaming event shapes): 7 input tokens, 3 output.
mod responses {
    use super::*;

    pub fn created(model: &str) -> String {
        named(
            &json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_1",
            "object": "response", "model": model, "status": "in_progress", "output": []}}),
        )
    }

    pub fn delta() -> String {
        named(
            &json!({"type": "response.output_text.delta", "sequence_number": 1, "item_id": "msg_1",
            "output_index": 0, "content_index": 0, "delta": "hi"}),
        )
    }

    pub fn completed(model: &str) -> String {
        named(
            &json!({"type": "response.completed", "sequence_number": 2, "response": {"id": "resp_1",
            "object": "response", "model": model, "status": "completed",
            "output": [{"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "hi", "annotations": []}]}],
            "usage": {"input_tokens": 7, "output_tokens": 3, "total_tokens": 10}}}),
        )
    }
}

/// A whole successful stream for `provider`.
fn complete(provider: Provider) -> String {
    match provider {
        Provider::Claude => [claude::start(), claude::text(), claude::stop()].concat(),
        _ => {
            let model = provider.model();
            [
                responses::created(model),
                responses::delta(),
                responses::completed(model),
            ]
            .concat()
        }
    }
}

/// The part of a stream up to its first text, with no terminal event.
fn partial(provider: Provider) -> String {
    match provider {
        Provider::Claude => [claude::start(), claude::text()].concat(),
        _ => [responses::created(provider.model()), responses::delta()].concat(),
    }
}

/// `body` in three writes, the last two cutting into its final event.
fn fragmented(body: &str) -> Vec<String> {
    let last = body[..body.len() - 2].rfind("\n\n").unwrap() + 2;
    let cut = last + (body.len() - last) / 2;
    vec![
        body[..last + 3].to_owned(),
        body[last + 3..cut].to_owned(),
        body[cut..].to_owned(),
    ]
}

// --- mock upstream ---------------------------------------------------------------------

#[derive(Clone)]
enum After {
    /// Keep the body open: the upstream never ends it.
    Open,
    /// End the chunked body cleanly.
    End,
}

#[derive(Clone)]
enum Upstream {
    /// Never answers.
    Hang,
    /// A 200 SSE head, then each piece as its own chunk with a flush and a pause.
    Sse(Vec<String>, After),
}

async fn read_request(conn: &mut TcpStream) -> bool {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let Ok(n) = conn.read(&mut tmp).await else { return false };
        if n == 0 {
            return false;
        }
        buf.extend_from_slice(&tmp[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        if buf.len() >= end + 4 + length {
            return true;
        }
    }
}

struct Mock {
    addr: String,
    /// One message per request, once the mock wrote all it will.
    answered: mpsc::UnboundedReceiver<()>,
    /// One message per connection the proxy closed.
    closed: mpsc::UnboundedReceiver<()>,
    requests: Arc<AtomicUsize>,
}

async fn mock(upstream: Upstream) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (answered_tx, answered) = mpsc::unbounded_channel();
    let (closed_tx, closed) = mpsc::unbounded_channel();
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let (upstream, answered, closed, counter) = (
                upstream.clone(),
                answered_tx.clone(),
                closed_tx.clone(),
                counter.clone(),
            );
            tokio::spawn(async move {
                if !read_request(&mut conn).await {
                    return;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                if let Upstream::Sse(pieces, after) = upstream {
                    let head =
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                    let _ = conn.write_all(head.as_bytes()).await;
                    for piece in pieces {
                        let _ = conn
                            .write_all(format!("{:x}\r\n{piece}\r\n", piece.len()).as_bytes())
                            .await;
                        let _ = conn.flush().await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    if let After::End = after {
                        let _ = conn.write_all(b"0\r\n\r\n").await;
                        let _ = conn.flush().await;
                    }
                }
                let _ = answered.send(());
                let mut tmp = [0u8; 1024];
                while matches!(conn.read(&mut tmp).await, Ok(n) if n > 0) {}
                let _ = closed.send(());
            });
        }
    });
    Mock {
        addr,
        answered,
        closed,
        requests,
    }
}

// --- proxy -----------------------------------------------------------------------------

/// A private auth-dir, removed with the test: without one, credential loading reads the
/// real `~/.cli-proxy-api`.
struct AuthDir(std::path::PathBuf);

impl Drop for AuthDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Proxy {
    provider: Provider,
    addr: String,
    rt: Arc<cliproxy_internal::runtime::Runtime>,
    upstream: Mock,
    _auth_dir: AuthDir,
}

async fn proxy(provider: Provider, upstream: Upstream) -> Proxy {
    let upstream = mock(upstream).await;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "cpa-stream-settlement-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let auth_dir = AuthDir(dir);
    let config = Config::parse(&format!(
        "auth-dir: {}\naccess:\n  api-keys: [client-key]\nrequest-retry: 0\n{}",
        auth_dir.0.display(),
        provider.config(&upstream.addr)
    ))
    .unwrap();
    let credentials = cliproxy_internal::config::credentials::load(&config);
    assert_eq!(credentials.len(), 1, "one configured {provider:?} key");
    let executors = Executors {
        claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        meta: Default::default(),
        xai: Default::default(),
    };
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
        config,
        credentials,
        executors,
    ));
    rt.usage_queue().configure(
        true,
        &Config::parse("observability: {usage: {usage-statistics-enabled: true}}\n").unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let app = cliproxy_internal::gateway::router(rt.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Proxy {
        provider,
        addr,
        rt,
        upstream,
        _auth_dir: auth_dir,
    }
}

impl Proxy {
    /// Opens a client connection and sends a streamed request in `client`'s format.
    async fn request(&self, client: Client) -> TcpStream {
        let (path, body) = client.request(self.provider.model());
        self.send(path, body).await
    }

    async fn send(&self, path: &str, body: String) -> TcpStream {
        let mut conn = TcpStream::connect(&self.addr).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer client-key\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        conn.write_all(head.as_bytes()).await.unwrap();
        conn
    }

    async fn answered(&mut self) {
        timeout(BOUND, self.upstream.answered.recv())
            .await
            .expect("the upstream received the request")
            .unwrap();
    }

    async fn upstream_closed(&mut self, case: &str) {
        timeout(BOUND, self.upstream.closed.recv())
            .await
            .unwrap_or_else(|_| panic!("{case}: the proxy closes the upstream connection"))
            .unwrap();
    }

    /// Waits until the scheduler has counted `want`.
    async fn settled(&self, want: AttemptStats, case: &str) {
        let store = self.rt.store();
        if timeout(BOUND, async {
            while store.stats() != want {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_err()
        {
            panic!("{case}: attempts {:?}, want {want:?}", store.stats());
        }
        tokio::time::sleep(QUIET).await;
        assert_eq!(store.stats(), want, "{case}: counted once");
    }

    /// The one usage record of the request, after waiting for any extra one.
    async fn record(&self, case: &str) -> Value {
        let queue = self.rt.usage_queue();
        let mut got = Vec::new();
        let _ = timeout(BOUND, async {
            while got.is_empty() {
                got.extend(queue.pop_oldest(10));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        tokio::time::sleep(QUIET).await;
        got.extend(queue.pop_oldest(10));
        assert_eq!(got.len(), 1, "{case}: one record, got {}", got.len());
        serde_json::from_slice(&got[0]).unwrap()
    }
}

fn stats(success: u64, failure: u64, cancelled: u64) -> AttemptStats {
    AttemptStats {
        success,
        failure,
        cancelled,
    }
}

/// (failed, status, failure text, input tokens, total tokens).
fn outcome(record: &Value) -> (bool, i64, String, i64, i64) {
    (
        record["failed"].as_bool().unwrap(),
        record["fail"]["status_code"].as_i64().unwrap(),
        record["fail"]["body"].as_str().unwrap().to_owned(),
        record["tokens"]["input_tokens"].as_i64().unwrap(),
        record["tokens"]["total_tokens"].as_i64().unwrap(),
    )
}

/// Reads until `marker` arrived; the bytes read.
async fn read_until(conn: &mut TcpStream, marker: &str, case: &str) -> String {
    let mut seen = Vec::new();
    let mut tmp = [0u8; 8192];
    while !String::from_utf8_lossy(&seen).contains(marker) {
        let n = timeout(BOUND, conn.read(&mut tmp))
            .await
            .unwrap_or_else(|_| panic!("{case}: {marker} never arrived: {}", String::from_utf8_lossy(&seen)))
            .unwrap();
        assert!(
            n > 0,
            "{case}: ended before {marker}: {}",
            String::from_utf8_lossy(&seen)
        );
        seen.extend_from_slice(&tmp[..n]);
    }
    String::from_utf8_lossy(&seen).into_owned()
}

/// Reads the whole response: the proxy must end it.
async fn read_all(conn: &mut TcpStream, case: &str) -> String {
    let mut raw = Vec::new();
    timeout(BOUND, conn.read_to_end(&mut raw))
        .await
        .unwrap_or_else(|_| panic!("{case}: the response never ended: {}", String::from_utf8_lossy(&raw)))
        .unwrap();
    String::from_utf8_lossy(&raw).into_owned()
}

const PROVIDERS: [Provider; 4] = [Provider::Claude, Provider::Codex, Provider::Xai, Provider::Meta];

/// Every provider and client format whose stream goes through the shared lifecycle. A
/// Codex credential serves a Responses client on its native route.
fn cases() -> impl Iterator<Item = (Provider, Client)> {
    PROVIDERS
        .into_iter()
        .flat_map(|p| CLIENTS.into_iter().map(move |c| (p, c)))
}

// --- tests -----------------------------------------------------------------------------

/// The client leaves while the upstream has not answered: one cancellation, no tokens,
/// and the abandoned upstream request is closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_before_the_first_event_cancels_once() {
    for (provider, client) in cases() {
        let case = format!("{provider:?}/{client:?}");
        let mut p = proxy(provider, Upstream::Hang).await;
        let conn = p.request(client).await;
        p.answered().await;
        drop(conn);
        p.upstream_closed(&case).await;
        p.settled(stats(0, 0, 1), &case).await;
        let record = p.record(&case).await;
        assert_eq!(outcome(&record), (true, 499, "context canceled".into(), 0, 0), "{case}");
        assert_eq!(p.upstream.requests.load(Ordering::SeqCst), 1, "{case}: no replay");
    }
}

/// The client leaves mid-stream, after its first text: one cancellation, the upstream
/// request closed and not replayed. A Claude stream's record keeps the input tokens its
/// `message_start` reported, as Go's failure record does; the others reported none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_mid_stream_cancels_once() {
    for (provider, client) in cases() {
        let case = format!("{provider:?}/{client:?}");
        let mut p = proxy(provider, Upstream::Sse(vec![partial(provider)], After::Open)).await;
        let mut conn = p.request(client).await;
        p.answered().await;
        read_until(&mut conn, "hi", &case).await;
        drop(conn);
        p.upstream_closed(&case).await;
        p.settled(stats(0, 0, 1), &case).await;
        let (failed, status, text, input, _) = outcome(&p.record(&case).await);
        let input_want = if provider == Provider::Claude { 7 } else { 0 };
        assert_eq!(
            (failed, status, text.as_str(), input),
            (true, 499, "context canceled", input_want),
            "{case}"
        );
        assert_eq!(p.upstream.requests.load(Ordering::SeqCst), 1, "{case}: no replay");
    }
}

/// The terminal event arrives split across reads and the upstream then keeps its body
/// open. The client's response still ends after the event, the attempt completes once
/// with the event's usage, and the proxy closes the upstream body it no longer needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_split_terminal_event_ends_the_stream_while_the_upstream_stays_open() {
    for (provider, client) in cases() {
        let case = format!("{provider:?}/{client:?}");
        let mut p = proxy(provider, Upstream::Sse(fragmented(&complete(provider)), After::Open)).await;
        let mut conn = p.request(client).await;
        let body = read_all(&mut conn, &case).await;
        assert!(body.starts_with("HTTP/1.1 200"), "{case}: {body}");
        assert_eq!(body.matches(client.terminal_marker()).count(), 1, "{case}: {body}");
        p.upstream_closed(&case).await;
        p.settled(stats(1, 0, 0), &case).await;
        assert_eq!(
            outcome(&p.record(&case).await),
            (false, 200, String::new(), 7, 10),
            "{case}"
        );
    }
}

/// The client leaves as soon as it has the terminal event, while the upstream keeps its
/// body open (Codex closes its connection on `response.completed`): a completed attempt
/// with the event's usage, not a cancellation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_after_the_terminal_event_keeps_the_completion() {
    for (provider, client) in cases() {
        let case = format!("{provider:?}/{client:?}");
        let mut p = proxy(provider, Upstream::Sse(vec![complete(provider)], After::Open)).await;
        let mut conn = p.request(client).await;
        read_until(&mut conn, client.terminal_marker(), &case).await;
        drop(conn);
        p.upstream_closed(&case).await;
        p.settled(stats(1, 0, 0), &case).await;
        assert_eq!(
            outcome(&p.record(&case).await),
            (false, 200, String::new(), 7, 10),
            "{case}"
        );
    }
}

/// A Claude stream that ends without `message_stop` failed: after an `error` event,
/// which every client format still receives once, or at a clean end of the body. The
/// attempt is one failure with a 502 record, never a success; the client's response
/// ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_stream_without_message_stop_fails_once() {
    let endings = [
        ("error event", vec![claude::start(), claude::overloaded()], "Overloaded"),
        (
            "clean end",
            vec![claude::start(), claude::text()],
            "upstream stream closed before message_stop",
        ),
    ];
    for (ending, pieces, text) in endings {
        for client in CLIENTS {
            let case = format!("{ending}/{client:?}");
            let p = proxy(Provider::Claude, Upstream::Sse(pieces.clone(), After::End)).await;
            let mut conn = p.request(client).await;
            let body = read_all(&mut conn, &case).await;
            assert!(body.starts_with("HTTP/1.1 200"), "{case}: {body}");
            assert!(body.contains(text), "{case}: {body}");
            if client == Client::Messages {
                assert_eq!(body.matches("event: error").count(), 1, "{case}: {body}");
            }
            p.settled(stats(0, 1, 0), &case).await;
            let (failed, status, fail_text, input, _) = outcome(&p.record(&case).await);
            assert_eq!((failed, status, input), (true, 502, 7), "{case}");
            assert!(fail_text.contains(text), "{case}: {fail_text}");
        }
    }
}

/// A Grok or Muse `response.failed` event ends the response, while the upstream keeps
/// its body open: every client format gets the provider's message, and the attempt is
/// one failure with the provider's 502, never a success or a client that left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_event_ends_the_stream_as_one_failure() {
    const MESSAGE: &str = "Upstream generation failed.";
    for provider in [Provider::Xai, Provider::Meta] {
        let failed = named(
            &json!({"type": "response.failed", "sequence_number": 2, "response": {"id": "resp_1",
            "object": "response", "status": "failed",
            "error": {"type": "server_error", "code": "server_error", "message": MESSAGE}}}),
        );
        // A named event whose data is plain text is a failure by its name.
        let plain = format!("event: error\ndata: {MESSAGE}\n\n");
        let endings = match provider {
            Provider::Xai => vec![failed, plain],
            _ => vec![failed],
        };
        for (ending, client) in endings.into_iter().flat_map(|e| CLIENTS.map(|c| (e.clone(), c))) {
            let pieces = vec![responses::created(provider.model()), responses::delta(), ending];
            let case = format!("{provider:?}/{client:?}/{}", pieces[2].lines().next().unwrap());
            let mut p = proxy(provider, Upstream::Sse(pieces, After::Open)).await;
            let mut conn = p.request(client).await;
            let body = read_all(&mut conn, &case).await;
            assert!(body.starts_with("HTTP/1.1 200"), "{case}: {body}");
            assert!(body.contains(MESSAGE), "{case}: {body}");
            p.upstream_closed(&case).await;
            p.settled(stats(0, 1, 0), &case).await;
            let (failed, status, text, _, _) = outcome(&p.record(&case).await);
            assert_eq!((failed, status), (true, 502), "{case}");
            assert!(text.contains(MESSAGE), "{case}: {text}");
        }
    }
}

/// A Grok or Muse terminal event ends the stream on its data line: the upstream sends no
/// blank line after it and keeps its body open, and the client's response still ends
/// with the event once, as one completed attempt with the event's usage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_event_ends_the_stream_before_its_blank_line() {
    for provider in [Provider::Xai, Provider::Meta] {
        let whole = complete(provider);
        let open = whole.strip_suffix('\n').unwrap().to_owned();
        for client in CLIENTS {
            let case = format!("{provider:?}/{client:?}");
            let mut p = proxy(provider, Upstream::Sse(vec![open.clone()], After::Open)).await;
            let mut conn = p.request(client).await;
            let body = read_all(&mut conn, &case).await;
            assert_eq!(body.matches(client.terminal_marker()).count(), 1, "{case}: {body}");
            p.upstream_closed(&case).await;
            p.settled(stats(1, 0, 0), &case).await;
            assert_eq!(
                outcome(&p.record(&case).await),
                (false, 200, String::new(), 7, 10),
                "{case}"
            );
        }
    }
}

/// A Grok stream whose body ends cleanly after its first events but before a terminal
/// event is the request-scoped fault a buffered Grok answer reports for it: one failure,
/// and the credential stays available.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncated_grok_stream_fails_once() {
    const TEXT: &str = "stream closed before response.completed or response.incomplete";
    for client in CLIENTS {
        let case = format!("{client:?}");
        let p = proxy(Provider::Xai, Upstream::Sse(vec![partial(Provider::Xai)], After::End)).await;
        let mut conn = p.request(client).await;
        let body = read_all(&mut conn, &case).await;
        assert!(body.contains(TEXT), "{case}: {body}");
        p.settled(stats(0, 1, 0), &case).await;
        let (failed, status, text, _, _) = outcome(&p.record(&case).await);
        assert_eq!((failed, status), (true, 502), "{case}");
        assert!(text.contains(TEXT), "{case}: {text}");
        assert!(
            p.rt.store().cooldowns(&p.rt.store().snapshot()[0].id).is_empty(),
            "{case}"
        );
    }
}

/// The client leaves as soon as it has a Grok or Muse failure event, while the upstream
/// keeps its body open: the attempt is still the failure the event named, not a client
/// that left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_after_a_failure_event_keeps_the_failure() {
    const MESSAGE: &str = "Upstream generation failed.";
    for provider in [Provider::Xai, Provider::Meta] {
        let failed = named(
            &json!({"type": "response.failed", "sequence_number": 2, "response": {"id": "resp_1",
            "object": "response", "status": "failed",
            "error": {"type": "server_error", "code": "server_error", "message": MESSAGE}}}),
        );
        let pieces = vec![responses::created(provider.model()), responses::delta(), failed];
        for client in CLIENTS {
            let case = format!("{provider:?}/{client:?}");
            let mut p = proxy(provider, Upstream::Sse(pieces.clone(), After::Open)).await;
            let mut conn = p.request(client).await;
            read_until(&mut conn, MESSAGE, &case).await;
            drop(conn);
            p.upstream_closed(&case).await;
            p.settled(stats(0, 1, 0), &case).await;
            let (failed, status, _, _, _) = outcome(&p.record(&case).await);
            assert_eq!((failed, status), (true, 502), "{case}");
        }
    }
}

/// A Grok event whose JSON spans several `data:` lines settles whole: a split
/// `response.completed` still completes the attempt with its usage, and a split `error`
/// is the request fault it names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grok_event_split_across_data_lines_is_read_whole() {
    let model = Provider::Xai.model();
    let completed = responses::completed(model);
    let data = completed.lines().nth(1).unwrap().strip_prefix("data: ").unwrap();
    let at = data.find(r#""usage""#).unwrap();
    let split_completed = format!(
        "event: response.completed\ndata: {}\ndata: {}\n\n",
        &data[..at],
        &data[at..]
    );
    let split_error = "event: error\ndata: {\"type\":\"error\",\ndata: \"error\":{\"type\":\"invalid_request_error\",\"code\":\"invalid_argument\",\"message\":\"Multiline error.\"}}\n\n".to_owned();
    // The Responses framer delivers the joined event before its blank line, which the
    // upstream withholds here: the stream still ends with it.
    let delta = responses::delta();
    for (case, delta) in [
        ("completed without its blank line", delta.as_str()),
        (
            "a named delta without its blank line",
            delta.strip_suffix('\n').unwrap(),
        ),
    ] {
        let unended = split_completed.strip_suffix('\n').unwrap().to_owned();
        let pieces = vec![responses::created(model), delta.to_owned(), unended];
        let mut p = proxy(Provider::Xai, Upstream::Sse(pieces, After::Open)).await;
        let mut conn = p.request(Client::Responses).await;
        let body = read_all(&mut conn, case).await;
        assert!(body.contains("response.output_text.delta"), "{case}: {body}");
        assert!(body.contains("response.completed"), "{case}: {body}");
        p.upstream_closed(case).await;
        p.settled(stats(1, 0, 0), case).await;
        assert_eq!(
            outcome(&p.record(case).await),
            (false, 200, String::new(), 7, 10),
            "{case}"
        );
    }
    // So does a split failure, also one named only by its SSE event, and also when the
    // request declares an `apply_patch` tool: the upstream's failure settles first.
    let untyped = "event: error\ndata: {\"error\":{\"type\":\"invalid_request_error\",\ndata: \"code\":\"invalid_argument\",\"message\":\"Multiline error.\"}}\n\n".to_owned();
    let late_name =
        "data: {\"code\":\"invalid_argument\",\nevent: error\ndata: \"message\":\"Multiline error.\"}\n\n".to_owned();
    let name_after_whole = "data: {\"code\":\"invalid_argument\",\"message\":\"Multiline error.\"}\nevent: error\n\n";
    let adjacent_data = format!("{}\n{name_after_whole}", responses::delta().lines().nth(1).unwrap());
    let adjacent_named = format!("{}{name_after_whole}", responses::delta().strip_suffix('\n').unwrap());
    let (_, plain) = Client::Responses.request(model);
    let mut with_patch: Value = serde_json::from_str(&plain).unwrap();
    with_patch["tools"] = json!([{"type": "custom", "name": "apply_patch", "description": "Apply a patch."}]);
    for (case, event, body) in [
        (
            "error without its blank line",
            split_error.strip_suffix('\n').unwrap(),
            plain.clone(),
        ),
        (
            "untyped error without its blank line",
            untyped.strip_suffix('\n').unwrap(),
            plain.clone(),
        ),
        (
            "error name after the first data line",
            late_name.strip_suffix('\n').unwrap(),
            plain.clone(),
        ),
        ("error name after a whole payload", name_after_whole, plain.clone()),
        (
            "late-named error after a data-only delta",
            adjacent_data.as_str(),
            plain.clone(),
        ),
        (
            "late-named error after a named delta",
            adjacent_named.as_str(),
            plain.clone(),
        ),
        (
            "error without its blank line, apply_patch declared",
            split_error.strip_suffix('\n').unwrap(),
            with_patch.to_string(),
        ),
    ] {
        let pieces = vec![responses::created(model), responses::delta(), event.to_owned()];
        let mut p = proxy(Provider::Xai, Upstream::Sse(pieces, After::Open)).await;
        let mut conn = p.send("/v1/responses", body).await;
        let body = read_all(&mut conn, case).await;
        assert!(body.contains("Multiline error."), "{case}: {body}");
        p.upstream_closed(case).await;
        p.settled(stats(0, 1, 0), case).await;
        let (failed, status, _, _, _) = outcome(&p.record(case).await);
        assert_eq!((failed, status), (true, 400), "{case}");
    }
    for client in CLIENTS {
        let case = format!("completed/{client:?}");
        let pieces = vec![responses::created(model), responses::delta(), split_completed.clone()];
        let mut p = proxy(Provider::Xai, Upstream::Sse(pieces, After::Open)).await;
        let mut conn = p.request(client).await;
        read_all(&mut conn, &case).await;
        p.upstream_closed(&case).await;
        p.settled(stats(1, 0, 0), &case).await;
        assert_eq!(
            outcome(&p.record(&case).await),
            (false, 200, String::new(), 7, 10),
            "{case}"
        );

        let case = format!("error/{client:?}");
        let pieces = vec![responses::created(model), responses::delta(), split_error.clone()];
        let mut p = proxy(Provider::Xai, Upstream::Sse(pieces, After::Open)).await;
        let mut conn = p.request(client).await;
        let body = read_all(&mut conn, &case).await;
        // Only the Responses framer joins the data lines for the client; the Chat and
        // Messages translators read each line alone, as before #262.
        if client == Client::Responses {
            assert!(body.contains("Multiline error."), "{case}: {body}");
        }
        p.upstream_closed(&case).await;
        p.settled(stats(0, 1, 0), &case).await;
        let (failed, status, _, _, _) = outcome(&p.record(&case).await);
        assert_eq!((failed, status), (true, 400), "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn muse_settles_a_terminal_responses_frame_split_across_data_lines() {
    let model = Provider::Meta.model();
    let completed = responses::completed(model);
    let data = completed.lines().nth(1).unwrap().strip_prefix("data: ").unwrap();
    let usage_prefix = "\"usage\":{";
    let split_at = data.find(usage_prefix).unwrap() + usage_prefix.len();
    let (_, plain) = Client::Responses.request(model);
    let mut with_patch: Value = serde_json::from_str(&plain).unwrap();
    with_patch["tools"] = json!([{"type": "custom", "name": "apply_patch", "description": "Apply a patch."}]);
    for (case, name, body) in [
        ("unnamed Muse completion", "", plain.clone()),
        ("named Muse completion", "event: response.completed\n", plain),
        (
            "Muse completion through apply_patch",
            "event: response.completed\n",
            with_patch.to_string(),
        ),
    ] {
        let terminal = format!("{name}data: {}\ndata: {}\n\n", &data[..split_at], &data[split_at..]);
        let pieces = vec![responses::created(model), responses::delta(), terminal];
        let mut p = proxy(Provider::Meta, Upstream::Sse(pieces, After::Open)).await;
        let mut conn = p.send("/v1/responses", body).await;
        let body = read_all(&mut conn, case).await;
        assert_eq!(
            body.matches("\"type\":\"response.completed\"").count(),
            1,
            "{case}: {body}"
        );
        assert!(
            body.contains(&format!("\ndata: {}", &data[split_at..])),
            "{case}: {body}"
        );
        p.upstream_closed(case).await;
        p.settled(stats(1, 0, 0), case).await;
        assert_eq!(
            outcome(&p.record(case).await),
            (false, 200, String::new(), 7, 10),
            "{case}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn muse_settles_a_split_failure_when_the_client_receives_it() {
    let model = Provider::Meta.model();
    let event = concat!(
        "{\"sequence_number\":2,\"type\":\"response.failed\",\"error\":{\"code\":503,\"message\":\"Muse unavailable\"},",
        "\"response\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":3,\"total_tokens\":10}}}",
    );
    for split_after in ["\"sequence_number\":2,", "\"usage\":{"] {
        let case = format!("Muse failure split after {split_after}");
        let split_at = event.find(split_after).unwrap() + split_after.len();
        let failure = format!(
            "event: response.failed\ndata: {}\ndata: {}\n\n",
            &event[..split_at],
            &event[split_at..]
        );
        let pieces = vec![responses::created(model), responses::delta(), failure];
        let mut p = proxy(Provider::Meta, Upstream::Sse(pieces, After::Open)).await;
        let mut conn = p.request(Client::Responses).await;
        read_until(&mut conn, "Muse unavailable", &case).await;
        drop(conn);
        p.upstream_closed(&case).await;
        p.settled(stats(0, 1, 0), &case).await;
        let (failed, status, _, input, total) = outcome(&p.record(&case).await);
        assert_eq!((failed, status, input, total), (true, 503, 7, 10));
    }
}
