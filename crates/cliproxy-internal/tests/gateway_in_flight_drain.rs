//! Request lifetime at shutdown and for operators (#251, #252): the standalone
//! in-flight counts (`GET /v8/management/observability/requests/in-flight`) and the
//! opt-in drain `server.shutdown-timeout` runs, through the real listener, router,
//! dispatch and xAI executor. The upstream is a loopback mock with a fake API key, the
//! auth-dir is private, and the mock holds each answer after its first event until the
//! test releases it (a semaphore, not a sleep).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cliproxy_internal::config::Config;
use cliproxy_internal::gateway::listener::Connections;
use cliproxy_internal::gateway::management::{Management, Options};
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use cliproxy_internal::runtime::Runtime;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use wreq::ws::message::Message;

const CREATED: &str = r#"{"type":"response.created","response":{"id":"resp_1","object":"response","model":"grok-4.7","status":"in_progress","output":[]}}"#;
const COMPLETED: &str = r#"{"type":"response.completed","response":{"id":"resp_1","object":"response","status":"completed","model":"grok-4.7","output":[{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ready"}]}],"usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}}"#;
const PASSWORD: &str = "fake-management-in-flight";
/// Only stops a broken test from hanging.
const PATIENCE: Duration = Duration::from_secs(20);

async fn read_request(conn: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = conn.read(&mut tmp).await.unwrap();
        assert!(n > 0, "upstream connection closed before the request was read");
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
            return;
        }
    }
}

/// An upstream that answers each request with `response.created` at once, reports on
/// `started`, and sends `response.completed` once `release` grants a permit.
async fn mock(release: Arc<Semaphore>) -> (String, mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (started, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let (release, started) = (release.clone(), started.clone());
            tokio::spawn(async move {
                read_request(&mut conn).await;
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(format!("data: {CREATED}\n\n").as_bytes()).await;
                let _ = conn.flush().await;
                let _ = started.send(());
                release.acquire().await.unwrap().forget();
                let _ = conn.write_all(format!("data: {COMPLETED}\n\n").as_bytes()).await;
                let _ = conn.shutdown().await;
            });
        }
    });
    (addr, rx)
}

struct Proxy {
    addr: String,
    rt: Arc<Runtime>,
    connections: Connections,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The served stack on the drainable listener, with one xAI key on `upstream`.
async fn proxy(upstream: &str) -> Proxy {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    // A private auth-dir: without one, credential loading reads the real ~/.cli-proxy-api.
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("in-flight-{}-{n}", std::process::id()));
    let auth_dir = dir.join("auth");
    std::fs::create_dir_all(&auth_dir).unwrap();
    let config = Config::parse(&format!(
        "auth-dir: {}\naccess:\n  api-keys: [client-key]\napi-keys:\n  xai:\n    - name: xai-1\n      base-url: http://{upstream}/v1\n      keys:\n        - api-key: sk-fake-xai\n",
        auth_dir.display()
    ))
    .unwrap();
    let credentials = cliproxy_internal::config::credentials::load(&config);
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
    let management = Management::with_options(
        rt.clone(),
        dir.join("config.yaml"),
        Options {
            log_dir: Some(dir.join("logs")),
            management_password: Some(PASSWORD.into()),
            ..Default::default()
        },
    );
    let app = cliproxy_internal::gateway::app(
        rt.clone(),
        cliproxy_internal::gateway::management::router(management.clone()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let connections = Connections::default();
    let server = tokio::spawn(cliproxy_internal::gateway::listener::serve_with_resp(
        listener,
        app,
        None,
        Some(management),
        connections.clone(),
    ));
    Proxy {
        addr,
        rt,
        connections,
        server,
        _dir: TempDir(dir),
    }
}

impl Proxy {
    async fn in_flight(&self) -> Value {
        let response = wreq::Client::new()
            .get(format!(
                "http://{}/v8/management/observability/requests/in-flight",
                self.addr
            ))
            .bearer_auth(PASSWORD)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        serde_json::from_str(&response.text().await.unwrap()).unwrap()
    }

    /// Waits until the counts report `want` running requests.
    async fn settle(&self, want: u64) -> Value {
        tokio::time::timeout(PATIENCE, async {
            loop {
                let counts = self.in_flight().await;
                if counts["in_flight"] == want {
                    return counts;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("in-flight count never reached {want}"))
    }

    /// What main.rs does at shutdown: the listener stops, then the drain starts.
    async fn stop_accepting(&self) {
        self.server.abort();
        while !self.server.is_finished() {
            tokio::task::yield_now().await;
        }
    }

    fn drain(&self) -> tokio::task::JoinHandle<()> {
        let (connections, rt) = (self.connections.clone(), self.rt.clone());
        tokio::spawn(async move {
            connections.drain().await;
            rt.in_flight().idle().await;
        })
    }
}

/// Starts a streamed `/v1/responses` request and returns its response once headers
/// arrived.
async fn stream(addr: &str) -> wreq::Response {
    let response = wreq::Client::new()
        .post(format!("http://{addr}/v1/responses"))
        .header("authorization", "Bearer client-key")
        .header("content-type", "application/json")
        .body(r#"{"model":"grok-4.7","input":"hi","stream":true}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    response
}

/// Reads a client body to its end, or until the connection fails.
async fn rest(response: wreq::Response) -> String {
    let mut body = response.bytes_stream();
    let mut text = String::new();
    while let Some(Ok(chunk)) = body.next().await {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

/// The counts follow a request from dispatch to the end of its stream, name the
/// provider of the selected credential and nothing else, and drop when the client
/// goes away mid-stream.
#[tokio::test]
async fn in_flight_counts_follow_a_stream_to_its_end() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, mut started) = mock(release.clone()).await;
    let p = proxy(&upstream).await;
    assert_eq!(p.in_flight().await, json!({"in_flight": 0, "by_provider": {}}));

    let before = chrono::Utc::now();
    let response = stream(&p.addr).await;
    started.recv().await.unwrap();
    let counts = p.in_flight().await;
    let keys: Vec<&str> = counts.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["in_flight", "oldest_started_at", "by_provider"], "{counts}");
    assert_eq!(counts["in_flight"], 1);
    assert_eq!(counts["by_provider"], json!({"xai": 1}));
    let oldest = chrono::DateTime::parse_from_rfc3339(counts["oldest_started_at"].as_str().unwrap()).unwrap();
    assert!(oldest >= before && oldest <= chrono::Utc::now(), "{counts}");
    // Counts only: neither the key, the credential, the client nor the request.
    let text = counts.to_string();
    for secret in ["sk-fake-xai", "xai-1", "client-key", "grok-4.7", "127.0.0.1"] {
        assert!(!text.contains(secret), "{text}");
    }

    release.add_permits(1);
    let body = rest(response).await;
    assert!(body.contains("response.completed"), "{body}");
    assert_eq!(p.settle(0).await, json!({"in_flight": 0, "by_provider": {}}));

    // A client that leaves mid-stream ends its request.
    let response = stream(&p.addr).await;
    started.recv().await.unwrap();
    p.settle(1).await;
    drop(response);
    p.settle(0).await;
    release.add_permits(1);
}

/// With a drain, the listener stops taking connections, an idle keep-alive connection
/// closes at once, and a running stream finishes whole before the drain ends.
#[tokio::test]
async fn a_drain_lets_a_running_stream_finish() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, mut started) = mock(release.clone()).await;
    let p = proxy(&upstream).await;
    let mut idle = TcpStream::connect(&p.addr).await.unwrap();
    idle.write_all(b"GET /healthz HTTP/1.1\r\nHost: proxy\r\n\r\n")
        .await
        .unwrap();
    let mut head = [0u8; 12];
    idle.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");

    let response = stream(&p.addr).await;
    started.recv().await.unwrap();
    p.stop_accepting().await;
    let mut drain = p.drain();
    assert!(TcpStream::connect(&p.addr).await.is_err(), "the listener still accepts");
    let mut leftover = Vec::new();
    tokio::time::timeout(PATIENCE, idle.read_to_end(&mut leftover))
        .await
        .expect("the idle connection closes when the drain starts")
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut drain)
            .await
            .is_err(),
        "the drain ended while a stream was running"
    );

    release.add_permits(1);
    let body = rest(response).await;
    assert!(body.contains("response.created"), "{body}");
    assert!(body.contains("response.completed"), "{body}");
    tokio::time::timeout(PATIENCE, drain)
        .await
        .expect("the drain ends once the stream is done")
        .unwrap();
    assert_eq!(p.rt.in_flight().snapshot().in_flight, 0);
}

/// A stream still running when the budget ends is closed: the drain is bounded.
#[tokio::test]
async fn closing_after_the_budget_ends_a_stuck_stream() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, mut started) = mock(release.clone()).await;
    let p = proxy(&upstream).await;
    let response = stream(&p.addr).await;
    started.recv().await.unwrap();
    p.stop_accepting().await;
    let drain = p.drain();
    assert!(
        tokio::time::timeout(Duration::from_millis(500), drain).await.is_err(),
        "the drain ended while the stream was stuck"
    );
    tokio::time::timeout(PATIENCE, p.connections.close())
        .await
        .expect("closing waits only for the connections to go");
    let body = tokio::time::timeout(PATIENCE, rest(response))
        .await
        .expect("the client's stream ends when its connection closes");
    assert!(!body.contains("response.completed"), "{body}");
    tokio::time::timeout(PATIENCE, p.rt.in_flight().idle())
        .await
        .expect("the closed request is no longer in flight");
    release.add_permits(1);
}

/// An upgraded Responses WebSocket is not a drained HTTP connection, but its running
/// turn is in flight: the drain waits for the turn, which completes.
#[tokio::test]
async fn a_drain_waits_for_a_running_websocket_turn() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, mut started) = mock(release.clone()).await;
    let p = proxy(&upstream).await;
    let mut socket = wreq::Client::new()
        .websocket(format!("ws://{}/v1/responses", p.addr))
        .header("authorization", "Bearer client-key")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    socket
        .send(Message::text(
            r#"{"type":"response.create","model":"grok-4.7","input":[{"type":"message","role":"user","content":"hi"}]}"#,
        ))
        .await
        .unwrap();
    started.recv().await.unwrap();
    assert_eq!(p.settle(1).await["by_provider"], json!({"xai": 1}));
    p.stop_accepting().await;
    tokio::time::timeout(PATIENCE, p.connections.drain())
        .await
        .expect("an upgraded connection does not hold the HTTP drain");
    let mut idle = Box::pin(p.rt.in_flight().idle());
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut idle)
            .await
            .is_err(),
        "the turn stopped counting before it ended"
    );

    release.add_permits(1);
    let completed = tokio::time::timeout(PATIENCE, async {
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Text(text) = message
                && text.as_str().contains("response.completed")
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(completed, "the turn completes during the drain");
    tokio::time::timeout(PATIENCE, idle)
        .await
        .expect("the drain ends with the turn");
}
