//! The Codex upstream read deadline (#264, Go 46c3467a): heartbeats count only while the
//! reading turn waits for the upstream, and a turn that begins on an idle socket gets a
//! full idle window.
//!
//! The deadline is checked on the socket's real reader ([`read_loop`]) against an
//! in-memory WebSocket peer under tokio's paused clock, so every timestamp asserted is
//! exact to the timer's millisecond. The test plays the turn: it takes the reader's
//! messages, finishes, marks its create written ([`Upstream::sent`]) or sets a duplex
//! stream's state ([`Upstream::set_owed`]); the turns' own calls are covered in
//! `codex_ws_tests.rs` and `codex_duplex_tests.rs`. The upstream
//! socket the reader belongs to is dialed from a loopback peer before the clock is
//! paused; only its write half is used, to close it.

use super::*;

use axum::extract::ws::WebSocketUpgrade;
use tokio::io::DuplexStream;
use tokio::time::Instant as Clock;

const IDLE: Duration = Duration::from_secs(300);

const CREATED: &str = r#"{"type":"response.created","response":{"id":"r1","output":[]}}"#;
const COMPLETED: &str = r#"{"type":"response.completed","response":{"id":"r1","output":[]}}"#;
const CREATED_2: &str = r#"{"type":"response.created","response":{"id":"r2","previous_response_id":"r1","output":[]}}"#;
const COMPLETED_2: &str = r#"{"type":"response.completed","response":{"id":"r2","output":[]}}"#;

/// The proxy end of a socket whose reader runs against an in-memory peer.
struct Socket {
    conn: Arc<Upstream>,
    session: Arc<Session>,
    peer: tokio_tungstenite::WebSocketStream<DuplexStream>,
    reader: tokio::task::JoinHandle<()>,
    /// The pool owns the session the reader holds weakly.
    pool: Pool,
}

impl Socket {
    /// A Codex socket's reader with `heartbeats`, its deadline `IDLE`, and the clock
    /// paused from here on.
    async fn start(heartbeats: Heartbeats) -> Self {
        let (url, cfg) = loopback().await;
        // An in-memory credential: nothing reads an auth directory.
        let mut credential = crate::credential::Credential::from_file(
            std::path::Path::new("/fake"),
            std::path::Path::new("/fake/codex-liveness.json"),
            serde_json::json!({"type": "codex"}).as_object().unwrap().clone(),
        )
        .unwrap();
        credential.attributes.insert("api_key".into(), "sk-FAKE".into());
        let target = Target::new(&credential, ws_url(&format!("{url}/responses")).unwrap(), &cfg);
        let executor = CodexExecutor::new().unwrap();
        let (socket, _) = executor
            .dial(&target, &HeaderMap::new(), "gpt-fixture", false, None)
            .await
            .expect("loopback dial");
        let (sink, _) = socket.split();
        let pool = Pool::default();
        let session = pool.session("liveness");
        let conn = Upstream::new(target, sink, WRITE_LIMIT, Default::default(), session.begin_socket());
        session.publish(conn.clone());
        let (proxy, peer) = tokio::io::duplex(1 << 16);
        let proxy = tokio_tungstenite::WebSocketStream::from_raw_socket(proxy, Role::Client, None).await;
        let peer = tokio_tungstenite::WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        tokio::time::pause();
        let reader = tokio::spawn(read_loop(
            proxy,
            Arc::downgrade(&session),
            conn.clone(),
            IDLE,
            heartbeats,
        ));
        Self {
            conn,
            session,
            peer,
            reader,
            pool,
        }
    }

    /// A plain turn whose create was written, as the executor starts one: activated,
    /// then [`Upstream::sent`].
    fn turn(&self) -> mpsc::Receiver<Read> {
        let rx = self.conn.activate(false);
        self.conn.sent();
        rx
    }

    /// Sends `message` and lets the reader take it. The peer is in memory, so the reader
    /// is woken by the write and runs before the clock can move.
    async fn send(&mut self, message: Message) {
        self.peer.send(message).await.expect("peer write");
        settle().await;
    }

    /// An upstream heartbeat: a Ping, or a Pong the upstream sends unasked.
    async fn heartbeat(&mut self, ping: bool) {
        let payload = Bytes::from_static(b"beat");
        self.send(if ping {
            Message::Ping(payload)
        } else {
            Message::Pong(payload)
        })
        .await;
    }

    /// Whether the reader still runs once every task had its turn.
    async fn alive(&self) -> bool {
        settle().await;
        !self.reader.is_finished()
    }

    /// Waits until the reader exits; returns the socket's loss and when it ended. The
    /// peer and the pool stay until then: dropping the peer would end the stream.
    async fn ended(self) -> (ExecError, Clock) {
        let Self {
            conn,
            session,
            peer,
            reader,
            pool,
        } = self;
        reader.await.unwrap();
        let ended = Clock::now();
        drop((peer, pool));
        // The next socket's loopback dial runs on the real clock.
        tokio::time::resume();
        let lost = conn
            .link
            .lock()
            .unwrap()
            .lost
            .clone()
            .expect("the reader recorded its loss");
        assert!(session.current().is_none(), "the session dropped its lost socket");
        (lost, ended)
    }
}

async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// A loopback upstream that accepts the upgrade and holds the socket.
async fn loopback() -> (String, Config) {
    let app = axum::Router::new().fallback(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(|mut socket| async move { while let Some(Ok(_)) = socket.recv().await {} })
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, Config::default())
}

/// The next message the reader handed the turn.
async fn text(rx: &mut mpsc::Receiver<Read>) -> String {
    match rx.recv().await {
        Some(Read::Text(text)) => text,
        Some(Read::Failed(error)) => panic!("the turn failed: {error}"),
        None => panic!("the read channel closed"),
    }
}

/// The reader ended `secs` after `start`. The timer wheel rounds each deadline up to the
/// next millisecond, so the end may come a few milliseconds later, never earlier.
fn at(start: Clock, ended: Clock, secs: u64, case: &str) {
    let (elapsed, want) = (ended - start, Duration::from_secs(secs));
    assert!(
        elapsed >= want && elapsed < want + Duration::from_millis(10),
        "{case}: ended after {elapsed:?}, want {want:?}"
    );
}

fn idle_timeout(error: &ExecError) -> bool {
    error.body.as_ref() == b"codex websockets executor: read idle timeout"
}

/// Acceptance (#264): an active turn whose upstream sends heartbeats goes on past the
/// idle bound and completes. A Pong the upstream sends unasked counts as a Ping does.
#[tokio::test]
async fn heartbeats_keep_an_owed_response_past_the_idle_bound() {
    for ping in [true, false] {
        let mut socket = Socket::start(Heartbeats::WhileOwed).await;
        let start = Clock::now();
        let mut rx = socket.turn();
        socket.send(Message::text(CREATED)).await;
        assert_eq!(text(&mut rx).await, CREATED);
        for second in [240, 480, 720] {
            tokio::time::sleep_until(start + Duration::from_secs(second)).await;
            assert!(socket.alive().await, "ping {ping}: alive at {second}s");
            socket.heartbeat(ping).await;
        }
        tokio::time::sleep_until(start + Duration::from_secs(1000)).await;
        assert!(
            socket.alive().await,
            "ping {ping}: alive at 1000s, 280s after the last heartbeat"
        );
        socket.send(Message::text(COMPLETED)).await;
        assert_eq!(text(&mut rx).await, COMPLETED);
        assert!(socket.conn.link.lock().unwrap().lost.is_none());
        // Nothing is owed any more: the next timeout is the idle bound after COMPLETED.
        let (lost, ended) = socket.ended().await;
        assert!(idle_timeout(&lost), "{lost}");
        at(start, ended, 1300, &format!("ping {ping}"));
    }
}

/// An upstream that sends nothing, or stops its heartbeats, is still cut off at the
/// idle bound after the last thing it sent.
#[tokio::test]
async fn an_unresponsive_upstream_times_out_at_the_idle_bound() {
    for beats in [0, 2] {
        let mut socket = Socket::start(Heartbeats::WhileOwed).await;
        let start = Clock::now();
        let mut rx = socket.turn();
        socket.send(Message::text(CREATED)).await;
        assert_eq!(text(&mut rx).await, CREATED);
        for second in (1..=beats).map(|n| n * 100) {
            tokio::time::sleep_until(start + Duration::from_secs(second)).await;
            socket.heartbeat(true).await;
        }
        let (lost, ended) = socket.ended().await;
        assert!(idle_timeout(&lost), "{lost}");
        at(start, ended, beats * 100 + 300, &format!("{beats} heartbeats"));
        match rx.recv().await {
            Some(Read::Failed(error)) => assert!(idle_timeout(&error), "{error}"),
            _ => panic!("the turn reads the loss"),
        }
    }
}

/// The turn's state between its responses, in [`a_socket_with_nothing_owed_closes_idle_despite_heartbeats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum After {
    /// A plain turn took its terminal event and stopped reading.
    Finished,
    /// A duplex stream took its events and waits for its client.
    DuplexIdle,
    /// A plain turn whose client is slow: the terminal event waits in its channel.
    Untaken,
    /// A turn abandoned after its create was written, before it read anything: its
    /// receiver is gone, though the socket still lists it.
    Abandoned,
}

/// Acceptance (#264): a socket with nothing owed closes at the idle bound after its last
/// application message, whatever heartbeats arrive.
#[tokio::test]
async fn a_socket_with_nothing_owed_closes_idle_despite_heartbeats() {
    for after in [After::Finished, After::DuplexIdle, After::Untaken, After::Abandoned] {
        let mut socket = Socket::start(Heartbeats::WhileOwed).await;
        let start = Clock::now();
        let mut rx = socket.turn();
        if after == After::Abandoned {
            drop(rx);
            rx = mpsc::channel(1).1;
        }
        tokio::time::sleep_until(start + Duration::from_secs(10)).await;
        socket.send(Message::text(CREATED)).await;
        socket.send(Message::text(COMPLETED)).await;
        if matches!(after, After::Finished | After::DuplexIdle) {
            assert_eq!(text(&mut rx).await, CREATED);
            assert_eq!(text(&mut rx).await, COMPLETED);
        }
        match after {
            After::Finished => assert!(!socket.conn.finish("r1"), "no interrupt awaits an acknowledgement"),
            After::DuplexIdle => socket.conn.set_owed(false),
            After::Untaken | After::Abandoned => {}
        }
        for second in [60, 120, 180, 240, 300] {
            tokio::time::sleep_until(start + Duration::from_secs(second)).await;
            socket.heartbeat(true).await;
        }
        let (lost, ended) = socket.ended().await;
        assert!(idle_timeout(&lost), "{lost}");
        at(start, ended, 310, &format!("{after:?}"));
    }
}

/// How the second turn in [`a_turn_on_an_idle_socket_gets_the_whole_idle_bound`] goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Second {
    /// Its create was written, and the upstream answers late in the renewed bound.
    Answered,
    /// Its create was written, and the upstream sends nothing.
    Silent,
    /// The client's key lost its authority: nothing was written, and the turn stopped.
    Refused,
}

/// Acceptance (#264): a turn that writes its create on a socket idle for most of the
/// bound gets the whole bound for the reply, and the socket stays reusable. A turn that
/// wrote nothing leaves the idle socket's deadline as it was.
#[tokio::test]
async fn a_turn_on_an_idle_socket_gets_the_whole_idle_bound() {
    for second in [Second::Answered, Second::Silent, Second::Refused] {
        let mut socket = Socket::start(Heartbeats::WhileOwed).await;
        let start = Clock::now();
        let mut rx = socket.turn();
        socket.send(Message::text(CREATED)).await;
        socket.send(Message::text(COMPLETED)).await;
        assert_eq!(text(&mut rx).await, CREATED);
        assert_eq!(text(&mut rx).await, COMPLETED);
        assert!(!socket.conn.finish("r1"));
        // 290 s idle, then the continuation (`previous_response_id: r1`) on this socket.
        tokio::time::sleep_until(start + Duration::from_secs(290)).await;
        let mut rx = socket.conn.activate(false);
        match second {
            Second::Answered => {
                socket.conn.sent();
                tokio::time::sleep_until(start + Duration::from_secs(580)).await;
                assert!(socket.alive().await);
                socket.send(Message::text(CREATED_2)).await;
                socket.send(Message::text(COMPLETED_2)).await;
                assert_eq!(text(&mut rx).await, CREATED_2);
                assert_eq!(text(&mut rx).await, COMPLETED_2);
                assert!(socket.conn.link.lock().unwrap().lost.is_none());
            }
            Second::Silent => socket.conn.sent(),
            Second::Refused => socket.conn.deactivate(),
        }
        let (lost, ended) = socket.ended().await;
        assert!(idle_timeout(&lost), "{lost}");
        let want = match second {
            Second::Answered => 880,
            Second::Silent => 590,
            Second::Refused => 300,
        };
        at(start, ended, want, &format!("{second:?}"));
    }
}

/// A duplex stream that sends a request after its responses ended renews the deadline.
/// One that sends a request while a reply is still owed only publishes that it waits:
/// an upstream that went silent during a response stays bounded from its last message.
#[tokio::test]
async fn only_a_request_on_an_idle_duplex_stream_renews_the_deadline() {
    for idle_first in [true, false] {
        let mut socket = Socket::start(Heartbeats::WhileOwed).await;
        let start = Clock::now();
        let mut rx = socket.turn();
        socket.send(Message::text(CREATED)).await;
        assert_eq!(text(&mut rx).await, CREATED);
        if idle_first {
            socket.send(Message::text(COMPLETED)).await;
            assert_eq!(text(&mut rx).await, COMPLETED);
            socket.conn.set_owed(false);
        }
        tokio::time::sleep_until(start + Duration::from_secs(200)).await;
        if idle_first {
            socket.conn.renew();
        }
        socket.conn.set_owed(true);
        let (lost, ended) = socket.ended().await;
        assert!(idle_timeout(&lost), "{lost}");
        at(
            start,
            ended,
            if idle_first { 500 } else { 300 },
            &format!("idle {idle_first}"),
        );
    }
}

/// Under [`Heartbeats::Ignored`] (the xAI socket) nothing but an application message
/// renews the deadline, as before #264.
#[tokio::test]
async fn ignored_heartbeats_and_turn_starts_renew_nothing() {
    let mut socket = Socket::start(Heartbeats::Ignored).await;
    let start = Clock::now();
    let mut rx = socket.turn();
    socket.send(Message::text(CREATED)).await;
    assert_eq!(text(&mut rx).await, CREATED);
    for second in [100, 200] {
        tokio::time::sleep_until(start + Duration::from_secs(second)).await;
        socket.heartbeat(true).await;
    }
    let _rx = socket.turn();
    socket.conn.renew();
    let (lost, ended) = socket.ended().await;
    assert!(idle_timeout(&lost), "{lost}");
    at(start, ended, 300, "");
}
