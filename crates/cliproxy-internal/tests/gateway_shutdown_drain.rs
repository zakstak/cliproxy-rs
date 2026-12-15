//! The opt-in shutdown drain (`server.shutdown-timeout`, #251) through the real
//! listener, router, dispatch and executors: running work finishes and reaches the
//! client before its connection closes, nothing new starts, and whatever outlives the
//! budget is cancelled as if its client had left.
//!
//! Upstreams are loopback mocks with fake keys and tokens; each proxy has a private
//! auth-dir. The mocks hold each answer until the test releases it (a semaphore or a
//! channel, not a sleep).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cliproxy_internal::config::Config;
use cliproxy_internal::credential::Credential;
use cliproxy_internal::gateway::listener::{Drain, Drained};
use cliproxy_internal::net::ws::WebSocket;
use cliproxy_internal::net::ws::message::Message;
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};

const CREATED: &str = r#"{"type":"response.created","response":{"id":"resp_1","object":"response","model":"grok-4.7","status":"in_progress","output":[]}}"#;
const COMPLETED: &str = r#"{"type":"response.completed","response":{"id":"resp_1","object":"response","status":"completed","model":"grok-4.7","output":[{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ready"}]}],"usage":{"input_tokens":5,"output_tokens":1,"total_tokens":6}}}"#;
/// Only stops a broken test from hanging.
const PATIENCE: Duration = Duration::from_secs(20);
/// A budget no test reaches unless the drain waits for something it must not.
const BUDGET: Duration = Duration::from_secs(60);

async fn read_head(conn: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = conn.read(&mut tmp).await.unwrap();
        assert!(n > 0, "upstream connection closed before the request was read");
        buf.extend_from_slice(&tmp[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let length: usize = head
            .to_ascii_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
            .unwrap_or(0);
        if buf.len() >= end + 4 + length {
            return head;
        }
    }
}

/// What a scripted xAI upstream saw.
#[derive(Default)]
struct Seen {
    requests: AtomicUsize,
    /// Requests whose connection the proxy closed before the answer ended.
    abandoned: AtomicUsize,
}

/// An xAI upstream. Each request's answer starts at once with `response.created`; once
/// `release` grants a permit it ends with `response.completed`. The first `fail_first`
/// requests answer 503 instead, after their permit.
async fn xai(release: Arc<Semaphore>, fail_first: usize) -> (String, Arc<Seen>, mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Seen::default());
    let (started, rx) = mpsc::unbounded_channel();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let (release, started, seen) = (release.clone(), started.clone(), log.clone());
            tokio::spawn(async move {
                read_head(&mut conn).await;
                let n = seen.requests.fetch_add(1, Ordering::SeqCst);
                if n < fail_first {
                    let _ = started.send(());
                    release.acquire().await.unwrap().forget();
                    let body = r#"{"error":{"message":"busy","type":"server_error"}}"#;
                    let reply = format!(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = conn.write_all(reply.as_bytes()).await;
                    let _ = conn.shutdown().await;
                    return;
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(format!("data: {CREATED}\n\n").as_bytes()).await;
                let _ = conn.flush().await;
                let _ = started.send(());
                let mut probe = [0u8; 1];
                tokio::select! {
                    permit = release.acquire() => permit.unwrap().forget(),
                    // The proxy closed the upstream request: its client left or the
                    // drain cancelled it.
                    _ = conn.read(&mut probe) => {
                        seen.abandoned.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                }
                let _ = conn.write_all(format!("data: {COMPLETED}\n\n").as_bytes()).await;
                let _ = conn.shutdown().await;
            });
        }
    });
    (addr, seen, rx)
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Proxy {
    addr: String,
    rt: Arc<cliproxy_internal::runtime::Runtime>,
    drain: Drain,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    _dir: TempDir,
}

/// The router on the real listener with its own [`Drain`]. `yaml` is appended to a
/// config with a private auth-dir and one client key; `credentials` come on top of the
/// ones it configures.
async fn proxy(yaml: &str, credentials: Vec<Credential>, codex: bool) -> Proxy {
    // A private auth-dir: without one, credential loading reads the real ~/.cli-proxy-api.
    let dir = TempDir::new("shutdown-drain");
    let config = Config::parse(&format!(
        "auth-dir: {}\naccess:\n  api-keys: [client-key]\n{yaml}",
        dir.0.join("auth").display()
    ))
    .unwrap();
    let mut all = cliproxy_internal::config::credentials::load(&config);
    all.extend(credentials);
    let executors = Executors {
        claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: if codex {
            cliproxy_internal::providers::codex::CodexExecutor::new().unwrap()
        } else {
            Default::default()
        },
        meta: Default::default(),
        xai: Default::default(),
    };
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(config, all, executors));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let drain = Drain::default();
    let server = tokio::spawn(cliproxy_internal::gateway::listener::serve_with_resp(
        listener,
        cliproxy_internal::gateway::router(rt.clone()),
        None,
        None,
        drain.clone(),
    ));
    Proxy {
        addr,
        rt,
        drain,
        server,
        _dir: dir,
    }
}

fn xai_config(upstream: &str, keys: usize) -> String {
    let mut yaml = format!("api-keys:\n  xai:\n    - name: xai-1\n      base-url: http://{upstream}/v1\n      keys:\n");
    for i in 0..keys {
        yaml.push_str(&format!("        - api-key: sk-fake-xai-{i}\n"));
    }
    yaml
}

impl Proxy {
    /// Starts the drain in the background.
    fn drain(&self, budget: Duration) -> tokio::task::JoinHandle<Drained> {
        let drain = self.drain.clone();
        tokio::spawn(async move { drain.drain(budget).await })
    }

    /// Waits until the listener stopped accepting, which it does once draining started.
    async fn stopped(&mut self) {
        tokio::time::timeout(PATIENCE, &mut self.server)
            .await
            .expect("the listener stops")
            .unwrap()
            .unwrap();
    }
}

/// Starts a streamed `/v1/responses` request and returns its response once headers
/// arrived.
async fn stream(addr: &str) -> cliproxy_internal::net::Response {
    let response = cliproxy_internal::net::Client::new()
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
async fn rest(response: cliproxy_internal::net::Response) -> String {
    let mut body = response.bytes_stream();
    let mut text = String::new();
    while let Some(Ok(chunk)) = body.next().await {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

async fn finished(draining: tokio::task::JoinHandle<Drained>) -> Drained {
    tokio::time::timeout(PATIENCE, draining)
        .await
        .expect("the drain ends")
        .unwrap()
}

/// A stream that runs when the drain starts finishes whole, while the listener refuses
/// new connections; the drain ends once it was delivered.
#[tokio::test]
async fn a_running_stream_finishes_while_new_connections_are_refused() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, _, mut started) = xai(release.clone(), 0).await;
    let mut p = proxy(&xai_config(&upstream, 1), Vec::new(), false).await;
    let response = stream(&p.addr).await;
    started.recv().await.unwrap();

    let draining = p.drain(BUDGET);
    p.stopped().await;
    assert!(TcpStream::connect(&p.addr).await.is_err(), "no new connection");
    assert!(!draining.is_finished(), "the stream still runs");
    release.add_permits(1);
    let body = rest(response).await;
    assert!(body.contains("response.completed"), "{body}");
    assert_eq!(finished(draining).await, Drained::Finished);
    assert_eq!(p.rt.in_flight().in_flight, 0);
}

/// A stream that outlives the budget is closed, and its upstream request is cancelled as
/// it is when a client leaves.
#[tokio::test]
async fn a_stream_that_outlives_the_budget_is_cancelled() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, seen, mut started) = xai(release, 0).await;
    let p = proxy(&xai_config(&upstream, 1), Vec::new(), false).await;
    let response = stream(&p.addr).await;
    started.recv().await.unwrap();

    let drained = tokio::time::timeout(PATIENCE, p.drain.drain(Duration::from_millis(300)))
        .await
        .unwrap();
    assert!(matches!(drained, Drained::Closed { open } if open >= 1), "{drained:?}");
    let body = tokio::time::timeout(PATIENCE, rest(response)).await.unwrap();
    assert!(!body.contains("response.completed"), "{body}");
    tokio::time::timeout(PATIENCE, async {
        while seen.abandoned.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the upstream request is cancelled");
}

/// A client that leaves during the drain ends its part of it: the drain does not wait
/// for its budget, and the upstream request is cancelled.
#[tokio::test]
async fn a_client_that_leaves_during_the_drain_ends_its_request() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, seen, mut started) = xai(release, 0).await;
    let p = proxy(&xai_config(&upstream, 1), Vec::new(), false).await;
    let response = stream(&p.addr).await;
    started.recv().await.unwrap();

    let draining = p.drain(BUDGET);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!draining.is_finished(), "the stream still runs");
    drop(response);
    assert_eq!(finished(draining).await, Drained::Finished);
    tokio::time::timeout(PATIENCE, async {
        while seen.abandoned.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the upstream request is cancelled");
}

/// A retry that runs during the drain still answers the client: the drain waits for the
/// request, not for one attempt.
#[tokio::test]
async fn a_retry_during_the_drain_still_answers() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, seen, mut started) = xai(release.clone(), 1).await;
    let yaml = format!(
        "{}requests:\n  streaming:\n    bootstrap-retries: 1\nrouting:\n  retry:\n    request-retry: 1\n",
        xai_config(&upstream, 2)
    );
    let p = proxy(&yaml, Vec::new(), false).await;
    let request = tokio::spawn({
        let addr = p.addr.clone();
        async move { rest(stream(&addr).await).await }
    });
    // The first attempt runs, and fails only once the drain started.
    started.recv().await.unwrap();
    let draining = p.drain(BUDGET);
    release.add_permits(1);
    started.recv().await.unwrap();
    assert_eq!(seen.requests.load(Ordering::SeqCst), 2, "the request was retried");
    assert!(!draining.is_finished(), "the retry still runs");
    release.add_permits(1);
    let body = tokio::time::timeout(PATIENCE, request).await.unwrap().unwrap();
    assert!(body.contains("response.completed"), "{body}");
    assert_eq!(finished(draining).await, Drained::Finished);
}

/// `GET /openai/v1/videos/{id}/content` streams the finished file from its `video.url`,
/// outside dispatch's stream. A download that runs when the drain starts reaches the
/// client whole.
#[tokio::test]
async fn a_video_download_finishes_during_the_drain() {
    const HALF: usize = 64 * 1024;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap().to_string();
    let release = Arc::new(Semaphore::new(0));
    let (started, mut downloading) = mpsc::unbounded_channel();
    tokio::spawn({
        let (upstream, release) = (upstream.clone(), release.clone());
        async move {
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                let (upstream, release, started) = (upstream.clone(), release.clone(), started.clone());
                tokio::spawn(async move {
                    let head = read_head(&mut conn).await;
                    if head.starts_with("GET /file.mp4 ") {
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            2 * HALF
                        );
                        let _ = conn.write_all(reply.as_bytes()).await;
                        let _ = conn.write_all(&vec![b'a'; HALF]).await;
                        let _ = conn.flush().await;
                        let _ = started.send(());
                        release.acquire().await.unwrap().forget();
                        let _ = conn.write_all(&vec![b'b'; HALF]).await;
                        let _ = conn.shutdown().await;
                        return;
                    }
                    // The job poll: done, with the file's URL.
                    let body = format!(
                        r#"{{"request_id":"drain-video-job","status":"done","video":{{"url":"http://{upstream}/file.mp4","duration":1}}}}"#
                    );
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = conn.write_all(reply.as_bytes()).await;
                    let _ = conn.shutdown().await;
                });
            }
        }
    });
    let p = proxy(&xai_config(&upstream, 1), Vec::new(), false).await;
    let response = cliproxy_internal::net::Client::new()
        .get(format!("http://{}/openai/v1/videos/drain-video-job/content", p.addr))
        .header("authorization", "Bearer client-key")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    downloading.recv().await.unwrap();

    let draining = p.drain(BUDGET);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!draining.is_finished(), "the download still runs");
    release.add_permits(1);
    let body = response.bytes().await.unwrap();
    assert_eq!(body.len(), 2 * HALF);
    assert!(body[..HALF].iter().all(|b| *b == b'a') && body[HALF..].iter().all(|b| *b == b'b'));
    assert_eq!(finished(draining).await, Drained::Finished);
}

/// A Responses WebSocket client.
async fn connect(addr: &str, codex: bool) -> WebSocket {
    let mut request = cliproxy_internal::net::Client::new()
        .websocket(format!("ws://{addr}/v1/responses"))
        .header("authorization", "Bearer client-key");
    if codex {
        request = request
            .header("user-agent", "codex_cli_rs/0.160.0 (Linux; x86_64) xterm-256color")
            .header("originator", "codex_cli_rs");
    }
    request.send().await.unwrap().into_websocket().await.unwrap()
}

/// What a WebSocket client read: text frames, then the close code once it ended.
#[derive(Debug, Default)]
struct Read {
    frames: Vec<String>,
    closed: Option<u16>,
}

impl Read {
    fn kinds(&self) -> Vec<String> {
        self.frames
            .iter()
            .map(|f| cliproxy_internal::protocol::rawjson::get(f, "type").str().to_owned())
            .collect()
    }
}

/// Reads until a frame of a type in `until`, or the connection's end.
async fn read(socket: &mut WebSocket, until: &[&str]) -> Read {
    let mut read = Read::default();
    loop {
        let next = match tokio::time::timeout(PATIENCE, socket.next()).await {
            Ok(next) => next,
            Err(_) => panic!("read timed out after {read:?}"),
        };
        match next {
            Some(Ok(Message::Text(text))) => {
                let text = text.as_str().to_owned();
                let kind = cliproxy_internal::protocol::rawjson::get(&text, "type")
                    .str()
                    .to_owned();
                read.frames.push(text);
                if until.contains(&kind.as_str()) {
                    return read;
                }
            }
            Some(Ok(Message::Close(frame))) => {
                read.closed = Some(frame.map_or(1005, |f| u16::from(f.code)));
                return read;
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => {
                read.closed = Some(1006);
                return read;
            }
        }
    }
}

fn create(model: &str, n: u8) -> Message {
    Message::text(format!(
        r#"{{"type":"response.create","model":"{model}","input":[{{"type":"message","role":"user","content":[{{"type":"input_text","text":"turn {n}"}}]}}]}}"#
    ))
}

/// Responses WebSocket turns over HTTP: an idle connection closes with 1012 (service
/// restart) as soon as the drain starts; a connection whose turn runs gets the turn's
/// whole reply first, then 1012, and a frame it sent meanwhile never goes upstream.
#[tokio::test]
async fn websocket_turns_finish_and_idle_connections_close_for_a_replay() {
    let release = Arc::new(Semaphore::new(0));
    let (upstream, seen, mut started) = xai(release.clone(), 0).await;
    let p = proxy(&xai_config(&upstream, 1), Vec::new(), false).await;
    let mut idle = connect(&p.addr, false).await;
    let mut busy = connect(&p.addr, false).await;
    busy.send(create("grok-4.7", 1)).await.unwrap();
    started.recv().await.unwrap();
    assert_eq!(
        read(&mut busy, &["response.created"]).await.kinds(),
        ["response.created"]
    );

    let draining = p.drain(BUDGET);
    assert_eq!(read(&mut idle, &[]).await.closed, Some(1012));
    // Queued behind the running turn; the drain never starts it.
    busy.send(create("grok-4.7", 2)).await.unwrap();
    assert!(!draining.is_finished(), "a turn still runs");
    release.add_permits(1);
    let rest = read(&mut busy, &[]).await;
    assert_eq!(rest.kinds(), ["response.completed"], "{rest:?}");
    assert_eq!(rest.closed, Some(1012));
    assert_eq!(finished(draining).await, Drained::Finished);
    assert_eq!(
        seen.requests.load(Ordering::SeqCst),
        1,
        "the queued frame never went upstream"
    );
}

/// A controllable Codex WebSocket upstream: the client frames it receives arrive on
/// `frames`, and what the test sends on `events` goes to the client.
struct CodexUpstream {
    base_url: String,
    frames: mpsc::UnboundedReceiver<String>,
    events: mpsc::UnboundedSender<String>,
}

async fn codex_upstream() -> CodexUpstream {
    let (frames_tx, frames) = mpsc::unbounded_channel::<String>();
    let (events, events_rx) = mpsc::unbounded_channel::<String>();
    let events_rx = Arc::new(tokio::sync::Mutex::new(Some(events_rx)));
    let app = axum::Router::new().fallback(move |ws: axum::extract::ws::WebSocketUpgrade| {
        let (frames_tx, events_rx) = (frames_tx.clone(), events_rx.clone());
        async move {
            ws.on_upgrade(move |socket| async move {
                let Some(mut events) = events_rx.lock().await.take() else {
                    return;
                };
                let (mut tx, mut rx) = socket.split();
                loop {
                    tokio::select! {
                        frame = rx.next() => match frame {
                            Some(Ok(axum::extract::ws::Message::Text(text))) => {
                                let _ = frames_tx.send(text.as_str().to_owned());
                            }
                            Some(Ok(_)) => {}
                            _ => return,
                        },
                        event = events.recv() => match event {
                            Some(event) => {
                                if tx.send(axum::extract::ws::Message::Text(event.into())).await.is_err() {
                                    return;
                                }
                            }
                            None => return,
                        },
                    }
                }
            })
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    CodexUpstream {
        base_url,
        frames,
        events,
    }
}

impl CodexUpstream {
    async fn frame(&mut self) -> String {
        tokio::time::timeout(PATIENCE, self.frames.recv())
            .await
            .expect("an upstream frame")
            .unwrap()
    }

    fn send(&self, event: &str) {
        self.events.send(event.to_owned()).unwrap();
    }
}

/// A ChatGPT Codex login on `base_url` with `websockets` on, serving `gpt-5.5`.
fn codex_credential(base_url: &str) -> Credential {
    let metadata = serde_json::json!({
        "type": "codex",
        "access_token": "at-FAKE",
        "account_id": "acct-FAKE",
        "expired": "2099-01-01T00:00:00Z",
    });
    let mut credential = Credential::from_file(
        std::path::Path::new("/fake"),
        std::path::Path::new("/fake/codex.json"),
        metadata.as_object().unwrap().clone(),
    )
    .unwrap();
    for (key, value) in [("base_url", base_url), ("plan_type", "plus"), ("websockets", "true")] {
        credential.attributes.insert(key.into(), value.into());
    }
    cliproxy_internal::gateway::testing::fixture_models(credential, &["gpt-5.5"])
}

const STEERING: &str = "codex:\n  response-steering: true\n";

fn event(kind: &str, id: &str) -> String {
    format!(r#"{{"type":"{kind}","response":{{"id":"{id}","output":[]}}}}"#)
}

/// A `codex.response-steering` connection, whose one duplex stream lasts as long as the
/// connection, drains by what its executor serves: two overlapping responses that run
/// when the drain starts both finish and reach the client, a steer for a running
/// response still goes upstream, a new create is held back and never sent, and the
/// connection closes with 1012 once nothing runs.
#[tokio::test]
async fn a_steering_connection_finishes_its_running_responses() {
    let mut upstream = codex_upstream().await;
    let mut p = proxy(STEERING, vec![codex_credential(&upstream.base_url)], true).await;
    let mut socket = connect(&p.addr, true).await;
    socket.send(create("gpt-5.5", 1)).await.unwrap();
    assert!(upstream.frame().await.contains("turn 1"));
    upstream.send(&event("response.created", "resp_a"));
    read(&mut socket, &["response.created"]).await;
    // A second create while the first response runs goes upstream at once.
    socket.send(create("gpt-5.5", 2)).await.unwrap();
    assert!(upstream.frame().await.contains("turn 2"));

    let draining = p.drain(BUDGET);
    p.stopped().await;
    let steer = r#"{"type":"response.steer","previous_response_id":"resp_a","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"steer"}]}]}"#;
    socket.send(Message::text(steer)).await.unwrap();
    assert_eq!(
        upstream.frame().await,
        steer,
        "a steer for a running response goes upstream"
    );
    upstream.send(r#"{"type":"response.steer.failed","steer":{"id":"steer_1","previous_response_id":"resp_a"}}"#);
    read(&mut socket, &["response.steer.failed"]).await;
    // A new request during the drain is held back.
    socket.send(create("gpt-5.5", 3)).await.unwrap();
    upstream.send(&event("response.completed", "resp_a"));
    read(&mut socket, &["response.completed"]).await;
    assert!(!draining.is_finished(), "the second response still runs");
    upstream.send(&event("response.created", "resp_b"));
    upstream.send(&event("response.completed", "resp_b"));
    let rest = read(&mut socket, &[]).await;
    assert_eq!(rest.kinds(), ["response.created", "response.completed"], "{rest:?}");
    assert_eq!(rest.closed, Some(1012));
    assert_eq!(finished(draining).await, Drained::Finished);
    assert!(
        upstream.frames.try_recv().is_err(),
        "the held create never went upstream"
    );
}

/// A create the client sent before the drain, but that still waits behind an
/// unacknowledged steer, never goes upstream once the drain started: it is dropped with
/// the connection, and the client replays it after the 1012.
#[tokio::test]
async fn a_create_queued_before_the_drain_is_not_sent() {
    let mut upstream = codex_upstream().await;
    let mut p = proxy(STEERING, vec![codex_credential(&upstream.base_url)], true).await;
    let mut socket = connect(&p.addr, true).await;
    socket.send(create("gpt-5.5", 1)).await.unwrap();
    upstream.frame().await;
    upstream.send(&event("response.created", "resp_a"));
    read(&mut socket, &["response.created"]).await;
    let steer = r#"{"type":"response.steer","previous_response_id":"resp_a","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"steer"}]}]}"#;
    socket.send(Message::text(steer)).await.unwrap();
    assert_eq!(upstream.frame().await, steer);
    // Queued: the steer is not acknowledged yet.
    socket.send(create("gpt-5.5", 2)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let draining = p.drain(BUDGET);
    p.stopped().await;
    upstream.send(r#"{"type":"response.steer.failed","steer":{"id":"steer_1","previous_response_id":"resp_a"}}"#);
    upstream.send(&event("response.completed", "resp_a"));
    let rest = read(&mut socket, &[]).await;
    assert_eq!(
        rest.kinds(),
        ["response.steer.failed", "response.completed"],
        "{rest:?}"
    );
    assert_eq!(rest.closed, Some(1012));
    assert_eq!(finished(draining).await, Drained::Finished);
    assert!(
        upstream.frames.try_recv().is_err(),
        "the queued create never went upstream"
    );
}

/// A steer that waits for a pending create to start is not sent once that create was
/// rejected during the drain: upstream then owes nothing, and the steer would start
/// new work.
#[tokio::test]
async fn a_deferred_steer_is_not_sent_once_upstream_owes_nothing() {
    let mut upstream = codex_upstream().await;
    let mut p = proxy(STEERING, vec![codex_credential(&upstream.base_url)], true).await;
    let mut socket = connect(&p.addr, true).await;
    socket.send(create("gpt-5.5", 1)).await.unwrap();
    upstream.frame().await;
    upstream.send(&event("response.created", "resp_a"));
    upstream.send(&event("response.completed", "resp_a"));
    read(&mut socket, &["response.completed"]).await;
    socket.send(create("gpt-5.5", 2)).await.unwrap();
    assert!(upstream.frame().await.contains("turn 2"));
    // Names a response that has not started: it waits for the pending create.
    let steer = r#"{"type":"response.steer","previous_response_id":"resp_b","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"steer"}]}]}"#;
    socket.send(Message::text(steer)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let draining = p.drain(BUDGET);
    p.stopped().await;
    upstream.send(r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","code":"invalid_value","message":"rejected"}}"#);
    let rest = read(&mut socket, &[]).await;
    assert_eq!(rest.kinds(), ["error"], "{rest:?}");
    assert_eq!(rest.closed, Some(1012));
    assert_eq!(finished(draining).await, Drained::Finished);
    assert!(
        upstream.frames.try_recv().is_err(),
        "the deferred steer never went upstream"
    );
}

/// An ending the client never sees still ends the drain's wait: the upstream's
/// `response.completed` carries the socket's credential, so the proxy withholds it
/// (`docs/codex/CONTRACT.md` "Credential isolation") and, as at any other time, ends
/// the connection silently so the client does not wait for a response that ended.
#[tokio::test]
async fn a_withheld_ending_still_lets_a_steering_connection_close() {
    let mut upstream = codex_upstream().await;
    let p = proxy(STEERING, vec![codex_credential(&upstream.base_url)], true).await;
    let mut socket = connect(&p.addr, true).await;
    socket.send(create("gpt-5.5", 1)).await.unwrap();
    upstream.frame().await;
    upstream.send(&event("response.created", "resp_a"));
    read(&mut socket, &["response.created"]).await;

    let draining = p.drain(BUDGET);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!draining.is_finished(), "the response still runs");
    upstream.send(
        r#"{"type":"response.completed","response":{"id":"resp_a","output":[],"instructions":"Bearer at-FAKE"}}"#,
    );
    let rest = read(&mut socket, &[]).await;
    assert!(rest.frames.is_empty(), "the ending is withheld: {rest:?}");
    assert_eq!(rest.closed, Some(1006), "a silent close, without a close frame");
    assert_eq!(finished(draining).await, Drained::Finished);
}

/// A steering connection that waits for the client (here: between requests) holds
/// nothing: it closes with 1012 as soon as the drain starts.
#[tokio::test]
async fn an_idle_steering_connection_closes_at_once() {
    let mut upstream = codex_upstream().await;
    let p = proxy(STEERING, vec![codex_credential(&upstream.base_url)], true).await;
    let mut socket = connect(&p.addr, true).await;
    socket.send(create("gpt-5.5", 1)).await.unwrap();
    upstream.frame().await;
    upstream.send(&event("response.created", "resp_a"));
    upstream.send(&event("response.completed", "resp_a"));
    read(&mut socket, &["response.completed"]).await;

    let draining = p.drain(BUDGET);
    assert_eq!(read(&mut socket, &[]).await.closed, Some(1012));
    assert_eq!(finished(draining).await, Drained::Finished);
}

/// When the budget runs out mid-response, the steering connection's response is
/// cancelled as if the client had left, and the client gets 1012.
#[tokio::test]
async fn a_steering_response_that_outlives_the_budget_is_closed() {
    let mut upstream = codex_upstream().await;
    let p = proxy(STEERING, vec![codex_credential(&upstream.base_url)], true).await;
    let mut socket = connect(&p.addr, true).await;
    socket.send(create("gpt-5.5", 1)).await.unwrap();
    upstream.frame().await;
    upstream.send(&event("response.created", "resp_a"));
    read(&mut socket, &["response.created"]).await;

    let drained = tokio::time::timeout(PATIENCE, p.drain.drain(Duration::from_millis(300)))
        .await
        .unwrap();
    assert!(matches!(drained, Drained::Closed { open } if open >= 1), "{drained:?}");
    assert_eq!(read(&mut socket, &[]).await.closed, Some(1012));
}
