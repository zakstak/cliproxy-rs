//! Usage records of the native Codex HTTP route (`/v1/responses`) when the client goes
//! away (#54), through the real router, dispatch and usage tracker, against a loopback
//! mock upstream with a fake API key and a private auth-dir.
//!
//! An attempt the client abandons is recorded once, as a failure with status 499 and
//! `context canceled`: the proxy's own accounting convention (`cliproxy_internal::providers::cancel`), which
//! no Codex source defines. An attempt that ended before the client left keeps the
//! record it already settled, and a cancellation changes nothing the scheduler sees.
//!
//! Each phase is synchronized on a signal, not a sleep: the mock reports when it has
//! read the request and when the proxy closed the upstream connection, a streamed
//! client reads the first event, and a buffered attempt waits for the quota header the
//! executor observes when the upstream response head arrives.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cliproxy_internal::config::Config;
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const CREATED: &str = r#"{"type":"response.created","response":{"id":"resp_1","object":"response","model":"gpt-5.5","status":"in_progress","output":[]}}"#;
const DELTA: &str =
    r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"hi"}"#;
const COMPLETED_USAGE: &str = r#"{"type":"response.completed","response":{"id":"resp_1","object":"response","model":"gpt-5.5","status":"completed","output":[],"usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}}"#;
const COMPLETED_BARE: &str = r#"{"type":"response.completed","response":{"id":"resp_1","object":"response","model":"gpt-5.5","status":"completed","output":[]}}"#;

/// Every wait in these tests ends by this deadline.
const BOUND: Duration = Duration::from_secs(5);
/// How long a test watches for a second record or a replayed request after the first.
const QUIET: Duration = Duration::from_millis(150);

/// What the mock upstream does on one connection, after reading the request.
#[derive(Clone, Copy)]
enum Upstream {
    /// Never answers.
    Hang,
    /// Sends the SSE head, `response.created` and a text delta, then waits.
    PartialStream,
    /// Sends a JSON head announcing 4096 bytes and only the first few, then waits.
    PartialJson,
    /// Sends what `PartialStream` sends, then closes the connection mid-body.
    Reset,
    /// A complete SSE body: `response.created`, then this terminal event.
    Complete(&'static str),
}

fn chunk(data: &str) -> String {
    format!("{:x}\r\n{data}\r\n", data.len())
}

fn sse(event: &str) -> String {
    format!("data: {event}\n\n")
}

/// The quota header marks, for the test, that the executor saw the response head.
const QUOTA: &str = "x-ratelimit-remaining-requests: 9\r\n";

fn sse_head() -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{QUOTA}Transfer-Encoding: chunked\r\n\r\n")
}

/// Reads one HTTP/1.1 request (headers and Content-Length body).
async fn read_request(conn: &mut TcpStream) -> bool {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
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
    /// One message per request read, once the mock answered as far as it will.
    answered: mpsc::UnboundedReceiver<()>,
    /// One message per connection the proxy closed.
    closed: mpsc::UnboundedReceiver<()>,
    requests: Arc<AtomicUsize>,
}

/// The mock answers its n-th connection with `script[n]` (the last entry repeats). A
/// connection task ends when the proxy closes the connection, or with the test's runtime.
async fn mock(script: Vec<Upstream>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (answered_tx, answered) = mpsc::unbounded_channel();
    let (closed_tx, closed) = mpsc::unbounded_channel();
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    tokio::spawn(async move {
        let mut n = 0;
        while let Ok((mut conn, _)) = listener.accept().await {
            let behaviour = script[n.min(script.len() - 1)];
            n += 1;
            let (answered, closed, counter) = (answered_tx.clone(), closed_tx.clone(), counter.clone());
            tokio::spawn(async move {
                if read_request(&mut conn).await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let reply = match behaviour {
                        Upstream::Hang => String::new(),
                        Upstream::PartialStream | Upstream::Reset => {
                            format!("{}{}{}", sse_head(), chunk(&sse(CREATED)), chunk(&sse(DELTA)))
                        }
                        Upstream::PartialJson => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{QUOTA}Content-Length: 4096\r\n\r\n{{\"id\":\"resp_1\","
                        ),
                        Upstream::Complete(terminal) => format!(
                            "{}{}0\r\n\r\n",
                            sse_head(),
                            chunk(&format!("{}{}", sse(CREATED), sse(terminal)))
                        ),
                    };
                    if conn.write_all(reply.as_bytes()).await.is_ok() {
                        let _ = conn.flush().await;
                    }
                    let _ = answered.send(());
                    if let Upstream::Reset = behaviour {
                        return;
                    }
                }
                // Hold the connection until the proxy closes it.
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

struct Proxy {
    addr: String,
    rt: Arc<cliproxy_internal::runtime::Runtime>,
    credential_id: String,
    upstream: Mock,
    _auth_dir: TempDir,
}

/// A private auth-dir, removed with the test: without one, credential loading reads the
/// real `~/.cli-proxy-api`.
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn proxy(script: Vec<Upstream>) -> Proxy {
    let upstream = mock(script).await;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let auth_dir = TempDir(std::env::temp_dir().join(format!("cpa-codex-usage-cancel-{}-{n}", std::process::id())));
    std::fs::create_dir_all(&auth_dir.0).unwrap();
    let config = Config::parse(&format!(
        "auth-dir: {}\naccess:\n  api-keys: [client-key]\ncodex-api-key:\n  - api-key: sk-fake-codex\n    base-url: http://{}/v1\n",
        auth_dir.0.display(),
        upstream.addr
    ))
    .unwrap();
    let credentials = cliproxy_internal::config::credentials::load(&config);
    assert_eq!(credentials.len(), 1, "one configured Codex key");
    let credential_id = credentials[0].id.clone();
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
        addr,
        rt,
        credential_id,
        upstream,
        _auth_dir: auth_dir,
    }
}

impl Proxy {
    /// Opens a client connection and sends a `/v1/responses` request.
    async fn request(&self, stream: bool) -> TcpStream {
        let body = format!(r#"{{"model":"gpt-5.5","input":"hi","stream":{stream}}}"#);
        let mut conn = TcpStream::connect(&self.addr).await.unwrap();
        let head = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer client-key\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        conn.write_all(head.as_bytes()).await.unwrap();
        conn
    }

    /// The mock read the request and answered as far as it will.
    async fn answered(&mut self) {
        timeout(BOUND, self.upstream.answered.recv())
            .await
            .expect("the upstream received the request")
            .unwrap();
    }

    /// The proxy closed the upstream connection.
    async fn upstream_closed(&mut self) {
        timeout(BOUND, self.upstream.closed.recv())
            .await
            .expect("the proxy closes the abandoned upstream connection")
            .unwrap();
    }

    /// The executor saw the response head (its quota header).
    async fn headers_observed(&self) {
        let codex = &self.rt.executors.codex;
        timeout(BOUND, async {
            while codex.quota().snapshot(&self.credential_id).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the executor observes the upstream response head");
    }

    /// The records published so far, after waiting for `want` and then [`QUIET`] for
    /// any extra one.
    async fn records(&self, want: usize) -> Vec<Value> {
        let queue = self.rt.usage_queue();
        let mut got = Vec::new();
        let _ = timeout(BOUND, async {
            while got.len() < want {
                got.extend(queue.pop_oldest(10));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        tokio::time::sleep(QUIET).await;
        got.extend(queue.pop_oldest(10));
        got.iter().map(|r| serde_json::from_slice(r).unwrap()).collect()
    }
}

/// (failed, status, failure text, total tokens).
fn outcome(record: &Value) -> (bool, i64, String, i64) {
    (
        record["failed"].as_bool().unwrap(),
        record["fail"]["status_code"].as_i64().unwrap(),
        record["fail"]["body"].as_str().unwrap().to_owned(),
        record["tokens"]["total_tokens"].as_i64().unwrap(),
    )
}

fn canceled() -> (bool, i64, String, i64) {
    (true, 499, "context canceled".into(), 0)
}

/// The record carries the upstream response head the server received (a stream's).
fn upstream_head(record: &Value) -> bool {
    record["response_headers"]["X-Ratelimit-Remaining-Requests"].is_array()
}

/// Reads the whole client response: its status line and de-chunked body.
async fn read_response(conn: &mut TcpStream) -> (String, Vec<u8>) {
    let mut raw = Vec::new();
    timeout(BOUND, conn.read_to_end(&mut raw))
        .await
        .expect("the proxy ends the response")
        .unwrap();
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("response head");
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut rest = &raw[end + 4..];
    if !head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        return (head, rest.to_vec());
    }
    let mut body = Vec::new();
    loop {
        let line = rest.windows(2).position(|w| w == b"\r\n").expect("chunk size");
        let size = usize::from_str_radix(std::str::from_utf8(&rest[..line]).unwrap().trim(), 16).unwrap();
        rest = &rest[line + 2..];
        if size == 0 {
            return (head, body);
        }
        body.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// The client leaves while the executor waits for the upstream response head, streamed
/// or buffered: one canceled record, and the abandoned upstream request is closed.
#[tokio::test]
async fn cancel_while_awaiting_headers_records_one_cancellation() {
    for stream in [true, false] {
        let mut p = proxy(vec![Upstream::Hang]).await;
        let conn = p.request(stream).await;
        p.answered().await;
        drop(conn);
        p.upstream_closed().await;
        let got = p.records(1).await;
        assert_eq!(got.len(), 1, "stream={stream}: {got:?}");
        assert_eq!(outcome(&got[0]), canceled(), "stream={stream}");
        assert!(!upstream_head(&got[0]), "stream={stream}: {}", got[0]);
    }
}

/// The client leaves while the stream waits for the next upstream event, after the first
/// event reached it.
#[tokio::test]
async fn cancel_while_awaiting_stream_data_records_one_cancellation() {
    let mut p = proxy(vec![Upstream::PartialStream]).await;
    let mut conn = p.request(true).await;
    p.answered().await;
    let mut seen = Vec::new();
    let mut tmp = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains("response.created") {
        let n = timeout(BOUND, conn.read(&mut tmp))
            .await
            .expect("the first event reaches the client")
            .unwrap();
        assert!(n > 0, "stream ended early: {}", String::from_utf8_lossy(&seen));
        seen.extend_from_slice(&tmp[..n]);
    }
    drop(conn);
    p.upstream_closed().await;
    let got = p.records(1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(outcome(&got[0]), canceled());
    assert!(upstream_head(&got[0]), "{}", got[0]);
}

/// A buffered client leaves while the executor reads the upstream body.
#[tokio::test]
async fn cancel_while_reading_buffered_body_records_one_cancellation() {
    let mut p = proxy(vec![Upstream::PartialJson]).await;
    let conn = p.request(false).await;
    p.answered().await;
    p.headers_observed().await;
    drop(conn);
    p.upstream_closed().await;
    let got = p.records(1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(outcome(&got[0]), canceled());
}

/// A completed stream keeps its usage, and the client its exact bytes, when the client
/// then leaves; so does a completion without usage, which stays a success with no
/// tokens rather than becoming a cancellation.
#[tokio::test]
async fn a_completion_keeps_its_record_when_the_client_then_leaves() {
    for (terminal, tokens) in [(COMPLETED_USAGE, 10), (COMPLETED_BARE, 0)] {
        let mut p = proxy(vec![Upstream::Complete(terminal)]).await;
        let mut conn = p.request(true).await;
        p.answered().await;
        let (head, body) = read_response(&mut conn).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            format!("{}{}", sse(CREATED), sse(terminal))
        );
        drop(conn);
        let got = p.records(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(outcome(&got[0]), (false, 200, String::new(), tokens));
    }
}

/// An upstream failure the stream already reported keeps its own record when the client
/// then leaves.
#[tokio::test]
async fn an_upstream_failure_keeps_its_record_when_the_client_then_leaves() {
    let mut p = proxy(vec![Upstream::Reset]).await;
    let mut conn = p.request(true).await;
    p.answered().await;
    let (head, _) = read_response(&mut conn).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    drop(conn);
    let got = p.records(1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    let (failed, status, body, tokens) = outcome(&got[0]);
    assert!(failed, "{got:?}");
    assert_ne!((status, body.as_str()), (499, "context canceled"), "{got:?}");
    assert_eq!(tokens, 0);
}

/// A cancellation is accounting only: the abandoned request is not replayed, and the only
/// credential is not cooled down, so the next request on it succeeds.
#[tokio::test]
async fn a_cancellation_neither_replays_nor_cools_the_credential() {
    let mut p = proxy(vec![Upstream::Hang, Upstream::Complete(COMPLETED_USAGE)]).await;
    let conn = p.request(true).await;
    p.answered().await;
    drop(conn);
    p.upstream_closed().await;
    let got = p.records(1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(outcome(&got[0]), canceled());
    assert_eq!(
        p.upstream.requests.load(Ordering::SeqCst),
        1,
        "no replay after the client left"
    );

    let mut conn = p.request(true).await;
    p.answered().await;
    let (head, body) = read_response(&mut conn).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(String::from_utf8_lossy(&body).contains("response.completed"));
    let got = p.records(1).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(outcome(&got[0]), (false, 200, String::new(), 10));
    assert_eq!(p.upstream.requests.load(Ordering::SeqCst), 2);
}

/// The next text frame a WebSocket client receives.
async fn next_text(socket: &mut cliproxy_internal::net::ws::WebSocket) -> String {
    use futures_util::StreamExt;
    match timeout(BOUND, socket.next()).await {
        Ok(Some(Ok(cliproxy_internal::net::ws::message::Message::Text(text)))) => text.as_str().to_owned(),
        other => panic!("no text frame: {other:?}"),
    }
}

/// A Responses WebSocket turn on a credential without `websockets` goes upstream as an
/// HTTP stream. The client leaving mid-turn, or interrupting it (the proxy then ends the
/// turn itself, docs/DIFFERENCES-FROM-GO.md), cancels the upstream request: one canceled
/// record, and no second upstream request.
#[tokio::test]
async fn a_websocket_turn_over_http_records_its_cancellation() {
    use cliproxy_internal::net::ws::message::Message;
    const CREATE: &str = r#"{"type":"response.create","model":"gpt-5.5","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#;
    const INTERRUPT: &str = r#"{"type":"response.interrupt","response_id":"resp_1"}"#;
    for interrupt in [false, true] {
        let mut p = proxy(vec![Upstream::PartialStream]).await;
        let mut socket = cliproxy_internal::net::Client::new()
            .websocket(format!("ws://{}/v1/responses", p.addr))
            .header("Authorization", "Bearer client-key")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        socket.send(Message::text(CREATE)).await.unwrap();
        p.answered().await;
        assert!(
            next_text(&mut socket).await.contains("response.created"),
            "interrupt={interrupt}"
        );
        if interrupt {
            socket.send(Message::text(INTERRUPT)).await.unwrap();
            let mut frames = Vec::new();
            while !frames.iter().any(|f: &String| f.contains("response.incomplete")) {
                frames.push(next_text(&mut socket).await);
            }
            // Events already in flight may come first; the acknowledgement precedes the
            // interrupted terminal event.
            let accepted = frames.iter().position(|f| f.contains("response.interrupt.accepted"));
            assert_eq!(accepted, Some(frames.len() - 2), "{frames:?}");
        }
        drop(socket);
        p.upstream_closed().await;
        let got = p.records(1).await;
        assert_eq!(got.len(), 1, "interrupt={interrupt}: {got:?}");
        assert_eq!(outcome(&got[0]), canceled(), "interrupt={interrupt}");
        assert_eq!(p.upstream.requests.load(Ordering::SeqCst), 1, "interrupt={interrupt}");
    }
}
