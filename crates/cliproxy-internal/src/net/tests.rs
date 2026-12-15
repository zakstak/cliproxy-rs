//! The client against local peers: what goes on the wire, connection reuse, deadlines,
//! proxies and failure classification.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Reads one HTTP/1.1 request head and its body (Content-Length or chunked) from `io`.
async fn read_request<S: tokio::io::AsyncRead + Unpin>(io: &mut BufReader<S>) -> Option<(Vec<String>, Vec<u8>)> {
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        if io.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let line = line.trim_end_matches(['\r', '\n']).to_owned();
        if line.is_empty() {
            break;
        }
        lines.push(line);
    }
    let header = |name: &str| {
        lines
            .iter()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)))
            .map(|(_, v)| v.trim().to_owned())
    };
    if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        let mut body = Vec::new();
        loop {
            let mut size = String::new();
            io.read_line(&mut size).await.ok()?;
            let size = usize::from_str_radix(size.trim(), 16).ok()?;
            let mut chunk = vec![0; size + 2];
            io.read_exact(&mut chunk).await.ok()?;
            if size == 0 {
                return Some((lines, body));
            }
            body.extend_from_slice(&chunk[..size]);
        }
    }
    let length = header("content-length").map_or(0, |v| v.parse().unwrap());
    let mut body = vec![0; length];
    io.read_exact(&mut body).await.ok()?;
    Some((lines, body))
}

/// A plain HTTP/1.1 peer that records each request head and answers `200 ok` with
/// keep-alive; counts its connections.
async fn recording_peer() -> (
    SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<Vec<String>>,
    Arc<AtomicUsize>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            count.fetch_add(1, SeqCst);
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut io = BufReader::new(tcp);
                while let Some((head, _)) = read_request(&mut io).await {
                    let _ = tx.send(head);
                    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                    if io.get_mut().write_all(reply).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, rx, connections)
}

/// The wire carries exactly the caller's headers, after `Host`, in insertion order and
/// title case; nothing else is added (no Accept, Accept-Encoding or User-Agent).
#[tokio::test]
async fn http1_headers_go_out_in_insertion_order_after_host_in_title_case() {
    let (addr, mut seen, _) = recording_peer().await;
    let response = Client::new()
        .post(format!("http://{addr}/v1/messages?beta=true"))
        .header("x-b", "2")
        .header("content-type", "application/json")
        .header("x-a", "1")
        .header("x-a", "1b")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    assert_eq!(
        seen.recv().await.unwrap(),
        [
            "POST /v1/messages?beta=true HTTP/1.1".to_owned(),
            format!("Host: {addr}"),
            "X-B: 2".into(),
            "Content-Type: application/json".into(),
            "X-A: 1".into(),
            "X-A: 1b".into(),
            "Content-Length: 2".into(),
        ]
    );
}

/// `header_order` places listed names first, `Host` and `Content-Length` included, and
/// keeps the rest in insertion order behind them.
#[tokio::test]
async fn header_order_places_host_and_content_length() {
    let (addr, mut seen, _) = recording_peer().await;
    Client::new()
        .post(format!("http://{addr}/"))
        .header("Accept", "*/*")
        .header("X-Late", "z")
        .header("User-Agent", "probe/1")
        .header_order(&["User-Agent", "Content-Length", "Accept", "Host"])
        .body("abc")
        .send()
        .await
        .unwrap();
    assert_eq!(
        seen.recv().await.unwrap()[1..],
        [
            "User-Agent: probe/1".to_owned(),
            "Content-Length: 3".into(),
            "Accept: */*".into(),
            format!("Host: {addr}"),
            "X-Late: z".into(),
        ]
    );
}

/// A custom `Host` replaces the URL's on HTTP/1.1, at the place the order gives it.
#[tokio::test]
async fn a_custom_host_is_sent_as_written() {
    let (addr, mut seen, _) = recording_peer().await;
    Client::new()
        .get(format!("http://{addr}/x"))
        .header("Host", "upstream.example:8443")
        .send()
        .await
        .unwrap();
    assert_eq!(seen.recv().await.unwrap()[1], "Host: upstream.example:8443");
}

/// Keep-alive connections are reused; a client keeping no idle connection dials one per
/// request.
#[tokio::test]
async fn idle_connections_are_reused_only_when_kept() {
    let (addr, _seen, connections) = recording_peer().await;
    let client = Client::new();
    for _ in 0..3 {
        let response = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(response.bytes().await.unwrap(), "ok");
    }
    assert_eq!(connections.load(SeqCst), 1);
    let client = Client::builder().pool_max_idle_per_host(0).build().unwrap();
    for _ in 0..3 {
        let response = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(response.bytes().await.unwrap(), "ok");
    }
    assert_eq!(connections.load(SeqCst), 4);
}

/// A request's timeout is one deadline for the headers and the whole body.
#[tokio::test]
async fn the_timeout_bounds_the_body_too() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(tcp);
        read_request(&mut io).await.unwrap();
        io.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let started = std::time::Instant::now();
    let response = Client::new()
        .get(format!("http://{addr}/"))
        .timeout(Duration::from_millis(300))
        .send()
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(10), response.bytes())
        .await
        .expect("the deadline ends the body")
        .unwrap_err();
    assert!(error.is_timeout(), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A body the upstream cuts short fails with an `UnexpectedEof` in its cause chain.
#[tokio::test]
async fn a_truncated_body_reports_unexpected_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut io = BufReader::new(tcp);
        read_request(&mut io).await.unwrap();
        let _ = io
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
            .await;
    });
    let response = Client::new().get(format!("http://{addr}/")).send().await.unwrap();
    let error = response.bytes().await.unwrap_err();
    assert!(error.is_body(), "{error:?}");
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    let mut eof = false;
    while let Some(current) = cause {
        eof |= current
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof);
        cause = current.source();
    }
    assert!(eof, "{error:?}");
}

/// Plain HTTP through an HTTP proxy: the proxy gets the absolute-form request with the
/// proxy URL's credentials; nothing goes to the origin.
#[tokio::test]
async fn plain_http_is_forwarded_to_an_http_proxy() {
    let (proxy, mut seen, _) = recording_peer().await;
    let client = Client::builder()
        .proxy(format!("http://user:pa%20ss@{proxy}"))
        .build()
        .unwrap();
    client.get("http://origin.invalid:8080/path?q=1").send().await.unwrap();
    let head = seen.recv().await.unwrap();
    assert_eq!(head[0], "GET http://origin.invalid:8080/path?q=1 HTTP/1.1");
    assert_eq!(head[1], "Host: origin.invalid:8080");
    // base64("user:pa ss")
    assert!(
        head.contains(&"Proxy-Authorization: Basic dXNlcjpwYSBzcw==".to_owned()),
        "{head:?}"
    );
}

/// HTTPS through an HTTP proxy: a `CONNECT` tunnel with the proxy credentials, then TLS
/// to the origin with its own name.
#[tokio::test]
async fn https_tunnels_through_connect() {
    let origin = tls::testing::Server::new(&["origin.test".to_owned()], &[b"http/1.1"]);
    let ca = origin.ca_pem();
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = origin_listener.accept().await.unwrap();
        let tls = origin.accept(tcp).await.unwrap();
        let mut io = BufReader::new(tls.stream);
        let (head, _) = read_request(&mut io).await.unwrap();
        assert_eq!(head[0], "GET /secure HTTP/1.1");
        io.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
    });
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let (connect_tx, connect_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (tcp, _) = proxy.accept().await.unwrap();
        let mut io = BufReader::new(tcp);
        let (head, _) = read_request(&mut io).await.unwrap();
        let _ = connect_tx.send(head);
        let mut client = io.into_inner();
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await
            .unwrap();
        let mut upstream = TcpStream::connect(origin_addr).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });
    let client = Client::builder()
        .proxy(format!("http://u:p@{proxy_addr}"))
        .tls_cert_store(tls::CertStore::from_pem_stack(ca).unwrap())
        .build()
        .unwrap();
    let response = client
        .get(format!("https://origin.test:{}/secure", origin_addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    let connect = connect_rx.await.unwrap();
    assert_eq!(
        connect[0],
        format!("CONNECT origin.test:{} HTTP/1.1", origin_addr.port())
    );
    assert!(
        connect.contains(&"Proxy-Authorization: Basic dTpw".to_owned()),
        "{connect:?}"
    );
}

/// SOCKS5h: the proxy resolves the name; the client sends the host name, never an
/// address, and authenticates with the URL's credentials.
#[tokio::test]
async fn socks5h_sends_the_host_name_to_the_proxy() {
    let (origin, mut seen, _) = recording_peer().await;
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let (target_tx, target_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut tcp, _) = proxy.accept().await.unwrap();
        let mut greeting = [0u8; 2];
        tcp.read_exact(&mut greeting).await.unwrap();
        let mut methods = vec![0; usize::from(greeting[1])];
        tcp.read_exact(&mut methods).await.unwrap();
        assert!(methods.contains(&2), "user/password offered: {methods:?}");
        tcp.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0u8; 2];
        tcp.read_exact(&mut auth).await.unwrap();
        let mut user = vec![0; usize::from(auth[1])];
        tcp.read_exact(&mut user).await.unwrap();
        let mut len = [0u8; 1];
        tcp.read_exact(&mut len).await.unwrap();
        let mut pass = vec![0; usize::from(len[0])];
        tcp.read_exact(&mut pass).await.unwrap();
        assert_eq!((user.as_slice(), pass.as_slice()), (&b"su"[..], &b"sp"[..]));
        tcp.write_all(&[1, 0]).await.unwrap();
        let mut request = [0u8; 4];
        tcp.read_exact(&mut request).await.unwrap();
        assert_eq!(request[3], 3, "a domain name, resolved by the proxy");
        tcp.read_exact(&mut len).await.unwrap();
        let mut name = vec![0; usize::from(len[0])];
        tcp.read_exact(&mut name).await.unwrap();
        let mut port = [0u8; 2];
        tcp.read_exact(&mut port).await.unwrap();
        let _ = target_tx.send((String::from_utf8(name).unwrap(), u16::from_be_bytes(port)));
        tcp.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await.unwrap();
        let mut upstream = TcpStream::connect(origin).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut upstream).await;
    });
    let client = Client::builder()
        .proxy(format!("socks5h://su:sp@{proxy_addr}"))
        .build()
        .unwrap();
    let response = client.get("http://named.invalid:8080/s").send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    assert_eq!(target_rx.await.unwrap(), ("named.invalid".to_owned(), 8080));
    assert_eq!(seen.recv().await.unwrap()[0], "GET /s HTTP/1.1");
}

/// Dial failures are classified: a refused connection, a refused proxy, and a TLS
/// failure are all connect errors; only the proxy one is a proxy error, only the TLS
/// one a TLS error.
#[tokio::test]
async fn dial_failures_are_classified() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let refused = Client::new().get(format!("http://{closed}/")).send().await.unwrap_err();
    assert!(
        refused.is_connect() && !refused.is_proxy_connect() && !refused.is_tls(),
        "{refused:?}"
    );

    let through = Client::builder().proxy(format!("http://{closed}")).build().unwrap();
    let proxy = through.get("https://origin.invalid/").send().await.unwrap_err();
    assert!(proxy.is_connect() && proxy.is_proxy_connect(), "{proxy:?}");

    let (plain, _seen, _) = recording_peer().await;
    let tls = Client::new().get(format!("https://{plain}/")).send().await.unwrap_err();
    assert!(tls.is_connect() && tls.is_tls() && !tls.is_proxy_connect(), "{tls:?}");
    assert!(tls.to_string().contains(&plain.to_string()), "{tls}");
    assert!(!tls.without_uri().to_string().contains(&plain.to_string()));
}

/// An unusable proxy URL fails the build rather than turning into a direct client.
#[test]
fn an_unusable_proxy_url_fails_the_build() {
    assert!(Client::builder().proxy("ftp://proxy.invalid:21").build().is_err());
    assert!(Client::builder().proxy("not a url").build().is_err());
}

/// ALPN: `h2` is spoken when the server picks it, HTTP/1.1 otherwise; an HTTP/1.1-only
/// client never offers `h2`.
#[tokio::test]
async fn alpn_picks_the_protocol() {
    for (server_alpn, http1_only, want) in [
        (&[&b"h2"[..], b"http/1.1"][..], false, Version::HTTP_2),
        (&[&b"h2"[..], b"http/1.1"][..], true, Version::HTTP_11),
        (&[&b"http/1.1"[..]][..], false, Version::HTTP_11),
    ] {
        let server = tls::testing::Server::new(&["alpn.test".to_owned()], server_alpn);
        let ca = server.ca_pem();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let offered = Arc::new(std::sync::Mutex::new(None));
        let record = offered.clone();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = server.accept(tcp).await.unwrap();
            *record.lock().unwrap() = tls.offered.clone();
            if tls.alpn() == Some(b"h2") {
                let mut conn = h2::server::handshake(tls.stream).await.unwrap();
                while let Some(Ok((_, mut respond))) = conn.accept().await {
                    let response = http::Response::builder().status(200).body(()).unwrap();
                    let mut body = respond.send_response(response, false).unwrap();
                    body.send_data(Bytes::from_static(b"ok"), true).unwrap();
                }
            } else {
                let mut io = BufReader::new(tls.stream);
                read_request(&mut io).await.unwrap();
                io.get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await
                    .unwrap();
            }
        });
        let mut builder = Client::builder()
            .resolve("alpn.test", addr)
            .tls_cert_store(tls::CertStore::from_pem_stack(ca).unwrap());
        if http1_only {
            builder = builder.http1_only();
        }
        let response = builder
            .build()
            .unwrap()
            .get(format!("https://alpn.test:{}/", addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.version(), want);
        assert_eq!(response.text().await.unwrap(), "ok");
        let offered = offered.lock().unwrap().clone().unwrap();
        assert_eq!(offered.contains(&b"h2".to_vec()), !http1_only, "{offered:?}");
    }
}

/// A body handed over in pieces, with an exact size hint (the timed and gated request
/// bodies).
struct Pieces(Bytes);

impl http_body::Body for Pieces {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<http_body::Frame<Bytes>, Self::Error>>> {
        if self.0.is_empty() {
            return Poll::Ready(None);
        }
        let n = self.0.len().min(64 << 10);
        let piece = self.0.split_to(n);
        Poll::Ready(Some(Ok(http_body::Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_empty()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.0.len() as u64)
    }
}

/// A wrapped body of known length goes out with `Content-Length`, never chunked, and
/// leaves its connection reusable.
#[tokio::test]
async fn a_wrapped_body_of_known_length_keeps_content_length() {
    let (addr, mut seen, connections) = recording_peer().await;
    let client = Client::new();
    for _ in 0..2 {
        let response = client
            .post(format!("http://{addr}/"))
            .body(Body::wrap(Pieces(Bytes::from(vec![b'a'; 200_000]))))
            .send()
            .await
            .unwrap();
        assert_eq!(response.bytes().await.unwrap(), "ok");
        let head = seen.recv().await.unwrap();
        assert!(head.contains(&"Content-Length: 200000".to_owned()), "{head:?}");
        assert!(!head.iter().any(|l| l.starts_with("Transfer-Encoding")), "{head:?}");
    }
    assert_eq!(connections.load(SeqCst), 1);
}

/// An HTTP/2 stream the upstream refused (`REFUSED_STREAM`: not processed) is sent once
/// more on a new connection when its body is held in memory, and never when it streams.
#[tokio::test]
async fn a_refused_http2_stream_is_resent_once_on_a_new_connection() {
    let server = tls::testing::Server::new(&["refuse.test".to_owned()], &[b"h2"]);
    let ca = server.ca_pem();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let streams = Arc::new(AtomicUsize::new(0));
    let (count, connections) = (streams.clone(), Arc::new(AtomicUsize::new(0)));
    let dialled = connections.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            dialled.fetch_add(1, SeqCst);
            let (server, count) = (server.clone(), count.clone());
            tokio::spawn(async move {
                let tls = server.accept(tcp).await.unwrap();
                let mut conn = h2::server::handshake(tls.stream).await.unwrap();
                while let Some(Ok((_, mut respond))) = conn.accept().await {
                    // Every odd stream is refused, every even one answered.
                    if count.fetch_add(1, SeqCst) % 2 == 0 {
                        respond.send_reset(h2::Reason::REFUSED_STREAM);
                        continue;
                    }
                    let response = http::Response::builder().status(200).body(()).unwrap();
                    let mut body = respond.send_response(response, false).unwrap();
                    body.send_data(Bytes::from_static(b"ok"), true).unwrap();
                }
            });
        }
    });
    let client = Client::builder()
        .resolve("refuse.test", addr)
        .tls_cert_store(tls::CertStore::from_pem_stack(ca).unwrap())
        .build()
        .unwrap();
    let url = format!("https://refuse.test:{}/", addr.port());
    let response = client.post(&url).body("{}").send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    assert_eq!((streams.load(SeqCst), connections.load(SeqCst)), (2, 2));

    let streamed = Body::wrap_stream(futures_util::stream::iter([Ok::<_, std::io::Error>(
        Bytes::from_static(b"{}"),
    )]));
    let error = client.post(&url).body(streamed).send().await.unwrap_err();
    assert!(error.is_request(), "{error:?}");
    assert_eq!(streams.load(SeqCst), 3, "a streamed body is not resent");
}

/// `header_order` spellings reach the wire exactly, mixed case included, request after
/// request on one kept connection (a streamed, chunked body in between), while names it
/// does not list and requests without an order stay in title case.
#[tokio::test]
async fn http1_names_keep_the_spellings_the_request_lists() {
    let (addr, mut seen, connections) = recording_peer().await;
    let client = Client::new();
    let url = format!("http://{addr}/v1/messages?beta=true");
    let claude = || {
        client
            .post(&url)
            .header("x-api-key", "fake-key")
            .header("anthropic-version", "2023-06-01")
            .header("x-stainless-os", "Linux")
            .header("x-unlisted", "1")
            .header_order(&[
                "Host",
                "X-Stainless-OS",
                "anthropic-version",
                "x-api-key",
                "Content-Length",
            ])
            .body("{}")
    };
    claude().send().await.unwrap().bytes().await.unwrap();
    let want = [
        "POST /v1/messages?beta=true HTTP/1.1".to_owned(),
        format!("Host: {addr}"),
        "X-Stainless-OS: Linux".into(),
        "anthropic-version: 2023-06-01".into(),
        "x-api-key: fake-key".into(),
        "Content-Length: 2".into(),
        "X-Unlisted: 1".into(),
    ];
    assert_eq!(seen.recv().await.unwrap(), want);

    let streamed = Body::wrap_stream(futures_util::stream::iter([Ok::<_, std::io::Error>(
        Bytes::from_static(b"x-api-key: in a chunk"),
    )]));
    client
        .post(&url)
        .header("x-app", "cli")
        .body(streamed)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let head = seen.recv().await.unwrap();
    assert!(head.contains(&"X-App: cli".to_owned()), "{head:?}");
    assert!(head.contains(&"Transfer-Encoding: chunked".to_owned()), "{head:?}");

    claude().send().await.unwrap().bytes().await.unwrap();
    assert_eq!(seen.recv().await.unwrap(), want);
    assert_eq!(connections.load(SeqCst), 1, "one kept connection");
}

/// A plain-HTTP request forwarded to a proxy (absolute form) keeps its spellings too.
#[tokio::test]
async fn forwarded_requests_keep_their_spellings() {
    let (proxy, mut seen, _) = recording_peer().await;
    let client = Client::builder().proxy(format!("http://{proxy}")).build().unwrap();
    client
        .get("http://origin.invalid/p")
        .header("anthropic-beta", "b")
        .header_order(&["anthropic-beta", "Host"])
        .send()
        .await
        .unwrap();
    assert_eq!(
        seen.recv().await.unwrap(),
        [
            "GET http://origin.invalid/p HTTP/1.1",
            "anthropic-beta: b",
            "Host: origin.invalid",
        ]
    );
}

/// A SOCKS4/4a or SOCKS5 peer (no authentication) that reports each target it is asked
/// for, as (host or address, port), and connects every tunnel to `origin`.
async fn socks_peer(origin: SocketAddr) -> (SocketAddr, tokio::sync::mpsc::UnboundedReceiver<(String, u16)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut version = [0u8; 1];
                tcp.read_exact(&mut version).await.unwrap();
                let target = if version[0] == 5 {
                    let mut count = [0u8; 1];
                    tcp.read_exact(&mut count).await.unwrap();
                    let mut methods = vec![0; usize::from(count[0])];
                    tcp.read_exact(&mut methods).await.unwrap();
                    tcp.write_all(&[5, 0]).await.unwrap();
                    let mut request = [0u8; 4];
                    tcp.read_exact(&mut request).await.unwrap();
                    let host = match request[3] {
                        1 => {
                            let mut ip = [0u8; 4];
                            tcp.read_exact(&mut ip).await.unwrap();
                            std::net::Ipv4Addr::from(ip).to_string()
                        }
                        _ => {
                            let mut len = [0u8; 1];
                            tcp.read_exact(&mut len).await.unwrap();
                            let mut name = vec![0; usize::from(len[0])];
                            tcp.read_exact(&mut name).await.unwrap();
                            String::from_utf8(name).unwrap()
                        }
                    };
                    let mut port = [0u8; 2];
                    tcp.read_exact(&mut port).await.unwrap();
                    tcp.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await.unwrap();
                    (host, u16::from_be_bytes(port))
                } else {
                    let mut head = [0u8; 7];
                    tcp.read_exact(&mut head).await.unwrap();
                    let port = u16::from_be_bytes([head[1], head[2]]);
                    let ip = [head[3], head[4], head[5], head[6]];
                    let mut read_string = async || {
                        let mut out = Vec::new();
                        loop {
                            let byte = tcp.read_u8().await.unwrap();
                            if byte == 0 {
                                return String::from_utf8(out).unwrap();
                            }
                            out.push(byte);
                        }
                    };
                    let _user = read_string().await;
                    // SOCKS4a: 0.0.0.x and the name after the user id.
                    let host = if ip[..3] == [0, 0, 0] && ip[3] != 0 {
                        read_string().await
                    } else {
                        std::net::Ipv4Addr::from(ip).to_string()
                    };
                    tcp.write_all(&[0, 0x5a, 0, 0, 0, 0, 0, 0]).await.unwrap();
                    (host, port)
                };
                let _ = tx.send(target);
                let mut upstream = TcpStream::connect(origin).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut upstream).await;
            });
        }
    });
    (addr, rx)
}

/// A URL without a port goes through SOCKS to its scheme's port: 80 for `http://` and
/// for a `ws://` handshake (hyper-util would otherwise ask for 443). SOCKS4 and 4a work
/// too; 4a and 5h leave the name to the proxy.
#[tokio::test]
async fn socks_targets_carry_the_schemes_port() {
    let (origin, _seen, _) = recording_peer().await;
    let (proxy, mut targets) = socks_peer(origin).await;
    for scheme in ["socks5h", "socks4a"] {
        let client = Client::builder().proxy(format!("{scheme}://{proxy}")).build().unwrap();
        let response = client.get("http://named.invalid/s").send().await.unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(
            targets.recv().await.unwrap(),
            ("named.invalid".to_owned(), 80),
            "{scheme}"
        );
        // The handshake reaches the origin (which answers 200, not 101) through port 80.
        let handshake = client.websocket("ws://named.invalid/ws").send().await.unwrap();
        assert_eq!(handshake.status(), 200);
        assert_eq!(
            targets.recv().await.unwrap(),
            ("named.invalid".to_owned(), 80),
            "{scheme} ws"
        );
    }
    let client = Client::builder().proxy(format!("socks4://{proxy}")).build().unwrap();
    client
        .get(format!("http://127.0.0.1:{}/s", origin.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(targets.recv().await.unwrap(), ("127.0.0.1".to_owned(), origin.port()));
}

/// With a TLS handshake bound, a proxy that accepts the connection and never answers
/// the `CONNECT` or the SOCKS greeting fails the dial within the bound.
#[tokio::test]
async fn a_stalled_proxy_fails_within_the_handshake_bound() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = listener.accept().await {
            held.push(tcp);
        }
    });
    for scheme in ["http", "socks5h"] {
        let client = Client::builder()
            .proxy(format!("{scheme}://{proxy}"))
            .tls_handshake_timeout(Duration::from_millis(500))
            .build()
            .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(30), client.get("https://origin.invalid/").send())
            .await
            .expect("the bound ends the dial")
            .unwrap_err();
        assert!(error.is_proxy_connect() && error.is_timeout(), "{scheme}: {error:?}");
    }
}

/// An environment proxy URL the client cannot use fails the build rather than sending
/// requests directly.
#[test]
fn an_unusable_env_proxy_fails_the_build() {
    assert!(
        Client::builder()
            .env_proxies(None, Some("ftp://h:21".into()), "")
            .build()
            .is_err()
    );
    assert!(
        Client::builder()
            .env_proxies(Some("socks4a://h".into()), None, "")
            .build()
            .is_ok()
    );
}

/// With a handshake bound, the whole setup of a direct connection shares it: a TCP
/// connect the server never completes (its accept backlog is full) fails within it.
#[tokio::test]
async fn a_connect_that_never_completes_fails_within_the_handshake_bound() {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
    socket.listen(1).unwrap();
    let addr = socket.local_addr().unwrap().as_socket().unwrap();
    // Fill the backlog; the connection that does not complete proves it is full.
    let mut held = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => held.push(stream),
            Ok(Err(error)) => panic!("{error}"),
            Err(_) => break,
        }
        assert!(held.len() < 64, "the backlog never filled");
    }
    let client = Client::builder()
        .tls_handshake_timeout(Duration::from_millis(500))
        .build()
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(30), client.get(format!("https://{addr}/")).send())
        .await
        .expect("the bound ends the dial")
        .unwrap_err();
    assert!(
        error.is_connect() && error.is_timeout() && !error.is_proxy_connect(),
        "{error:?}"
    );
    drop((socket, held));
}

/// The shared client-certificate resolver signs with an ECDSA P-521 key (beyond ring)
/// for a server that requires and checks client certificates, and refuses a key that
/// is not the certificate's.
#[tokio::test]
async fn the_client_cert_resolver_signs_with_p521() {
    let (cert, pkcs8, _, _) = tls::testing::p521_certificate();
    let chain = tls::pem_certificates(cert.as_bytes()).unwrap();
    let key = tls::pem_private_key(pkcs8.as_bytes()).unwrap();
    let resolver = tls::client_cert_resolver(chain.clone(), key).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(tls::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(tls::AcceptAnyCertificate::new())
        .with_client_cert_resolver(resolver);
    let (addr, mut presented) = tls::testing::p521_mtls_server().await;
    let tcp = TcpStream::connect(addr).await.unwrap();
    let _stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(tls::server_name("127.0.0.1").unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(presented.recv().await.unwrap(), chain);

    let (_, other, _, _) = tls::testing::p521_certificate();
    let other = tls::pem_private_key(other.as_bytes()).unwrap();
    assert!(matches!(
        tls::client_cert_resolver(chain, other),
        Err(rustls::Error::InconsistentKeys(_))
    ));
}

/// A `CONNECT` goes out in authority form, `host:port` (RFC 9112 section 3.2.3), with
/// no path or query.
#[tokio::test]
async fn connect_requests_use_the_authority_form() {
    let (addr, mut seen, _) = recording_peer().await;
    let client = Client::new();
    for (url, want) in [
        (format!("http://{addr}/ignored?x=1"), format!("CONNECT {addr} HTTP/1.1")),
        (
            format!("http://127.0.0.1:{}", addr.port()),
            format!("CONNECT 127.0.0.1:{} HTTP/1.1", addr.port()),
        ),
    ] {
        let response = client.request(Method::CONNECT, &url).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(seen.recv().await.unwrap()[0], want);
    }
}
