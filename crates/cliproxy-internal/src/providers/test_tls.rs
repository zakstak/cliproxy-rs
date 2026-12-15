//! Local TLS servers for tests: a throwaway CA per call; nothing leaves loopback.

pub(crate) use crate::net::tls::testing::Server;

/// A throwaway CA and a leaf for `hosts`: (CA PEM, server). The server picks the first
/// of the client's ALPN protocols that `alpn` (wire format: length-prefixed names, in
/// server preference order) lists, and completes without ALPN otherwise.
pub(crate) fn acceptor(hosts: &[String], alpn: &[u8]) -> (Vec<u8>, Server) {
    let server = Server::wire(hosts, alpn);
    (server.ca_pem(), server)
}

/// A local TLS upstream for `host` that counts the TCP connections it accepts and answers
/// every request `200 ok`: over HTTP/2 when `alpn` selects `h2`, otherwise over HTTP/1.1
/// with keep-alive. Returns (CA PEM, address, accepted connections).
#[cfg(test)]
pub(crate) async fn counting_upstream(
    host: &str,
    alpn: &'static [u8],
) -> (
    Vec<u8>,
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (ca, server) = acceptor(&[host.to_owned()], alpn);
    let accepted = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = accepted.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let server = server.clone();
            tokio::spawn(async move {
                let Ok(tls) = server.accept(tcp).await else {
                    return;
                };
                if tls.alpn() == Some(b"h2") {
                    let Ok(mut conn) = h2::server::handshake(tls.stream).await else {
                        return;
                    };
                    while let Some(Ok((_, mut respond))) = conn.accept().await {
                        let response = http::Response::builder().status(200).body(()).unwrap();
                        let mut body = respond.send_response(response, false).unwrap();
                        body.send_data(bytes::Bytes::from_static(b"ok"), true).unwrap();
                    }
                } else {
                    serve_h1(tls.stream).await;
                }
            });
        }
    });
    (ca, addr, accepted)
}

/// HTTP/1.1 keep-alive: every request (any body announced by Content-Length is read)
/// gets `200 ok` on the same connection until the client closes it.
#[cfg(test)]
async fn serve_h1<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(mut io: S) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = Vec::new();
    loop {
        let head_end = loop {
            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let mut chunk = [0u8; 4096];
            match io.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() < head_end + length {
            let mut chunk = [0u8; 4096];
            match io.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        buf.drain(..head_end + length);
        let reply = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok";
        if io.write_all(reply).await.is_err() {
            return;
        }
    }
}
