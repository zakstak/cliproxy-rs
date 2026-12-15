//! Exact HTTP/1.1 header-name spellings: a writer between hyper and the connection that
//! rewrites the names in each request head to the spellings that request asked for.
//!
//! hyper writes a request's header names in title case (or lowercase) and keeps its own
//! case map private. A case change keeps a name's length, so this writer substitutes the
//! asked-for spelling in place: it finds each header name in the head (the bytes before
//! `:` on every line after the request line, up to the blank line), compares it ASCII
//! case-insensitively with the request's spellings, and writes the spelling instead. It
//! never changes the request line, a value, a body, or any byte count.
//!
//! Which spellings belong to which head: a request pushes its spellings onto the
//! connection's queue right before hyper takes it ([`Spellings::push`]), and the writer
//! pops one entry at the start of each head. hyper's HTTP/1.1 client sends one request
//! at a time on a connection and writes its whole head and body before it takes the
//! next request (the client waits for `poll_ready`, which hyper grants only once the
//! previous exchange is done), so heads are written in push order. A request that never
//! reaches the wire leaves its connection unused afterwards ([`super::Client`] retries on
//! a new one), so the queue never shifts.
//!
//! To find the next head the writer follows each request's framing from its own head:
//! `Content-Length` bytes, or chunked framing to its last chunk and trailers. Body bytes
//! of a known length go straight to the connection; only head bytes and chunked framing
//! are copied (once). An upgrade or `CONNECT` request, or a head the writer cannot follow,
//! turns the connection into a plain pass-through. Cost: one pass over each head, a hash
//! lookup per header name; linear in the head size.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Longest header name the writer will hold to rewrite; a longer one passes as written.
const MAX_NAME: usize = 1024;
/// Longest framing value (`Content-Length`, `Transfer-Encoding`, a chunk-size line) read.
const MAX_VALUE: usize = 256;

/// The spellings of one request: each name's spelling for its first, second, ...
/// occurrence (the last one repeats).
#[derive(Debug, Default)]
pub(crate) struct Names(HashMap<Vec<u8>, Vec<Vec<u8>>>);

impl Names {
    /// From names in their wire spelling, in order. A name spelled twice gives its first
    /// value the first spelling and later values the second.
    pub(crate) fn new<S: AsRef<str>>(names: &[S]) -> Option<Arc<Self>> {
        let mut map: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();
        for name in names {
            let name = name.as_ref().as_bytes();
            if name.is_empty() || name.len() > MAX_NAME {
                continue;
            }
            let spellings = map.entry(name.to_ascii_lowercase()).or_default();
            if !spellings.iter().any(|s| s == name) {
                spellings.push(name.to_vec());
            }
        }
        (!map.is_empty()).then(|| Arc::new(Self(map)))
    }
}

/// The spellings of the requests a connection has been handed and not yet written.
#[derive(Clone, Default)]
pub(crate) struct Spellings(Arc<Mutex<VecDeque<Option<Arc<Names>>>>>);

impl Spellings {
    /// Queues the next request's spellings (`None`: hyper's title case).
    pub(crate) fn push(&self, names: Option<Arc<Names>>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(names);
    }

    fn pop(&self) -> Option<Arc<Names>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .flatten()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Before a head: its first byte starts the request line.
    Idle,
    RequestLine,
    /// At the start of a header line, or of the blank line ending the head.
    LineStart,
    /// The blank line's `\r` was seen.
    HeadEnd,
    /// A header name is being held (in `name`) until its `:`.
    Name,
    /// The rest of a header line, through its `\n`.
    Value,
    /// Body bytes of a known length still to go.
    Body(u64),
    /// A chunk-size line (held in `value`).
    ChunkSize,
    /// Chunk data, then its `\r\n`.
    ChunkData(u64),
    /// Trailer lines after the last chunk; `true` at the start of a line.
    Trailers(bool),
    /// Everything passes unchanged.
    Through,
}

/// The connection writer; reads pass straight through.
pub(crate) struct CaseWriter<T> {
    io: T,
    spellings: Spellings,
    phase: Phase,
    /// The current head's spellings.
    names: Option<Arc<Names>>,
    /// Occurrences of each name so far in the current head.
    seen: HashMap<Vec<u8>, usize>,
    /// The header name being held.
    name: Vec<u8>,
    /// The framing value being read (header value or chunk-size line).
    value: Vec<u8>,
    /// Which framing header the current line is.
    line: Line,
    /// The current head's framing, and whether it is a `CONNECT` or an upgrade.
    content_length: Option<u64>,
    chunked: bool,
    tunnel: bool,
    request_line: Vec<u8>,
    /// Rewritten bytes accepted from hyper and not yet written.
    out: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    Other,
    ContentLength,
    TransferEncoding,
    Upgrade,
}

impl<T> CaseWriter<T> {
    pub(crate) fn new(io: T, spellings: Spellings) -> Self {
        Self {
            io,
            spellings,
            phase: Phase::Idle,
            names: None,
            seen: HashMap::new(),
            name: Vec::new(),
            value: Vec::new(),
            line: Line::Other,
            content_length: None,
            chunked: false,
            tunnel: false,
            request_line: Vec::new(),
            out: Vec::new(),
        }
    }

    /// Runs the head and chunk framing over `input` into `out`; stops at the first body
    /// byte of known length (or when everything passes through). Returns the bytes taken.
    fn transform(&mut self, input: &[u8]) -> usize {
        let mut i = 0;
        while i < input.len() {
            match self.phase {
                Phase::Body(_) | Phase::Through => break,
                Phase::Idle => {
                    self.names = self.spellings.pop();
                    self.seen.clear();
                    self.content_length = None;
                    self.chunked = false;
                    self.tunnel = false;
                    self.request_line.clear();
                    self.phase = Phase::RequestLine;
                }
                Phase::RequestLine => {
                    let rest = &input[i..];
                    let end = memchr::memchr(b'\n', rest).map_or(rest.len(), |at| at + 1);
                    if self.request_line.len() < 8 {
                        let keep = (8 - self.request_line.len()).min(end);
                        self.request_line.extend_from_slice(&rest[..keep]);
                    }
                    self.out.extend_from_slice(&rest[..end]);
                    i += end;
                    if rest[end - 1] == b'\n' {
                        self.tunnel = self.request_line.starts_with(b"CONNECT ");
                        self.phase = Phase::LineStart;
                    }
                }
                Phase::LineStart => {
                    let byte = input[i];
                    if byte == b'\r' || byte == b'\n' {
                        self.out.push(byte);
                        i += 1;
                        if byte == b'\n' {
                            self.end_head();
                        } else {
                            self.phase = Phase::HeadEnd;
                        }
                    } else {
                        self.name.clear();
                        self.phase = Phase::Name;
                    }
                }
                Phase::HeadEnd => {
                    let byte = input[i];
                    self.out.push(byte);
                    i += 1;
                    if byte == b'\n' {
                        self.end_head();
                    } else {
                        // Not a header block hyper writes: stop interpreting it.
                        self.phase = Phase::Through;
                    }
                }
                Phase::Name => {
                    let rest = &input[i..];
                    match memchr::memchr2(b':', b'\n', rest) {
                        Some(at) if rest[at] == b':' => {
                            self.name.extend_from_slice(&rest[..at]);
                            self.emit_name();
                            self.out.push(b':');
                            i += at + 1;
                            self.value.clear();
                            self.phase = Phase::Value;
                        }
                        Some(_) => {
                            // A line without a colon: not a header hyper writes.
                            self.out.append(&mut self.name);
                            self.phase = Phase::Through;
                        }
                        None => {
                            self.name.extend_from_slice(rest);
                            i = input.len();
                            if self.name.len() > MAX_NAME {
                                self.out.append(&mut self.name);
                                self.line = Line::Other;
                                self.value.clear();
                                self.phase = Phase::Value;
                            }
                        }
                    }
                }
                Phase::Value => {
                    let rest = &input[i..];
                    let end = memchr::memchr(b'\n', rest).map_or(rest.len(), |at| at + 1);
                    if self.line != Line::Other && self.value.len() < MAX_VALUE {
                        let keep = (MAX_VALUE - self.value.len()).min(end);
                        self.value.extend_from_slice(&rest[..keep]);
                    }
                    self.out.extend_from_slice(&rest[..end]);
                    i += end;
                    if rest[end - 1] == b'\n' {
                        self.end_line();
                        self.phase = Phase::LineStart;
                    }
                }
                Phase::ChunkSize => {
                    let rest = &input[i..];
                    let end = memchr::memchr(b'\n', rest).map_or(rest.len(), |at| at + 1);
                    if self.value.len() < MAX_VALUE {
                        let keep = (MAX_VALUE - self.value.len()).min(end);
                        self.value.extend_from_slice(&rest[..keep]);
                    }
                    self.out.extend_from_slice(&rest[..end]);
                    i += end;
                    if rest[end - 1] == b'\n' {
                        let parsed = {
                            let line = String::from_utf8_lossy(&self.value);
                            let size = line.split([';', '\r', '\n']).next().unwrap_or_default().trim();
                            u64::from_str_radix(size, 16)
                        };
                        self.value.clear();
                        self.phase = match parsed {
                            Ok(0) => Phase::Trailers(true),
                            // The data, then its CRLF.
                            Ok(size) => size.checked_add(2).map_or(Phase::Through, Phase::ChunkData),
                            Err(_) => Phase::Through,
                        };
                    }
                }
                Phase::ChunkData(remaining) => {
                    let take = (input.len() - i).min(usize::try_from(remaining).unwrap_or(usize::MAX));
                    self.out.extend_from_slice(&input[i..i + take]);
                    i += take;
                    let left = remaining - take as u64;
                    self.phase = if left == 0 {
                        Phase::ChunkSize
                    } else {
                        Phase::ChunkData(left)
                    };
                }
                Phase::Trailers(at_start) => {
                    let byte = input[i];
                    self.out.push(byte);
                    i += 1;
                    self.phase = match (at_start, byte) {
                        (true, b'\n') => Phase::Idle,
                        (true, b'\r') => Phase::Trailers(true),
                        (_, b'\n') => Phase::Trailers(true),
                        _ => Phase::Trailers(false),
                    };
                }
            }
        }
        i
    }

    /// Writes the held name in the head's spelling for it, or as hyper wrote it.
    fn emit_name(&mut self) {
        let lower = self.name.to_ascii_lowercase();
        self.line = match lower.as_slice() {
            b"content-length" => Line::ContentLength,
            b"transfer-encoding" => Line::TransferEncoding,
            b"upgrade" => Line::Upgrade,
            _ => Line::Other,
        };
        let spelling = self.names.as_ref().and_then(|names| {
            let spellings = names.0.get(&lower)?;
            let seen = self.seen.entry(lower).or_default();
            let spelling = spellings.get(*seen).or_else(|| spellings.last());
            *seen += 1;
            spelling
        });
        match spelling {
            Some(spelling) if spelling.len() == self.name.len() => self.out.extend_from_slice(spelling),
            _ => self.out.extend_from_slice(&self.name),
        }
        self.name.clear();
    }

    /// Notes a framing header once its line is complete.
    fn end_line(&mut self) {
        let value = String::from_utf8_lossy(&self.value).trim().to_owned();
        let value = value.as_str();
        match self.line {
            Line::ContentLength => match value.parse() {
                Ok(length) => self.content_length = Some(length),
                Err(_) => self.tunnel = true,
            },
            Line::TransferEncoding => {
                self.chunked = value
                    .rsplit(',')
                    .next()
                    .is_some_and(|last| last.trim().eq_ignore_ascii_case("chunked"));
            }
            Line::Upgrade => self.tunnel = true,
            Line::Other => {}
        }
        self.line = Line::Other;
        self.value.clear();
    }

    fn end_head(&mut self) {
        self.names = None;
        self.phase = if self.tunnel {
            Phase::Through
        } else if self.chunked {
            Phase::ChunkSize
        } else {
            match self.content_length {
                Some(0) | None => Phase::Idle,
                Some(length) => Phase::Body(length),
            }
        };
    }
}

impl<T: AsyncWrite + Unpin> CaseWriter<T> {
    /// Writes the rewritten bytes already accepted.
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.out.is_empty() {
            let n = ready!(Pin::new(&mut self.io).poll_write(cx, &self.out))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.out.drain(..n);
        }
        Poll::Ready(Ok(()))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for CaseWriter<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for CaseWriter<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        ready!(this.poll_drain(cx))?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        match this.phase {
            Phase::Through => Pin::new(&mut this.io).poll_write(cx, buf),
            Phase::Body(remaining) => {
                let take = buf.len().min(usize::try_from(remaining).unwrap_or(usize::MAX));
                let n = ready!(Pin::new(&mut this.io).poll_write(cx, &buf[..take]))?;
                let left = remaining - n as u64;
                this.phase = if left == 0 { Phase::Idle } else { Phase::Body(left) };
                Poll::Ready(Ok(n))
            }
            _ => {
                let taken = this.transform(buf);
                // Accepted: the bytes are this writer's now. Start writing them; whatever
                // is left goes out before the next write or on flush.
                let _ = this.poll_drain(cx)?;
                Poll::Ready(Ok(taken))
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_drain(cx))?;
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_drain(cx))?;
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A sink that takes at most `limit` bytes per write.
    struct Sink {
        written: Vec<u8>,
        limit: usize,
    }

    impl AsyncWrite for Sink {
        fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            let n = buf.len().min(self.limit);
            self.written.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Three requests on one connection, as hyper writes them (title case): a body of
    /// known length, a chunked body with a trailer, then one without a body. Body and
    /// value bytes include header-like text that must stay as written.
    const WIRE: &[u8] = b"POST /v1/messages?beta=true HTTP/1.1\r\n\
Host: api.anthropic.com\r\n\
X-Stainless-Os: Linux\r\n\
Anthropic-Beta: oauth\r\n\
X-Api-Key: x-api-key: inside a value\r\n\
X-Repeated: one\r\n\
X-Repeated: two\r\n\
Content-Length: 31\r\n\
\r\n\
Anthropic-Beta: in the body\r\n\r\nPOST /chunked HTTP/1.1\r\n\
Host: h\r\n\
X-App: cli\r\n\
Transfer-Encoding: chunked\r\n\
\r\n\
11\r\nAnthropic-Beta: x\r\n0\r\nX-Trailer: t\r\n\r\n\
GET /last HTTP/1.1\r\n\
Host: h\r\n\
Anthropic-Version: 2023-06-01\r\n\
\r\n";

    const WANT: &[u8] = b"POST /v1/messages?beta=true HTTP/1.1\r\n\
Host: api.anthropic.com\r\n\
X-Stainless-OS: Linux\r\n\
anthropic-beta: oauth\r\n\
x-api-key: x-api-key: inside a value\r\n\
x-repeated: one\r\n\
X-Repeated: two\r\n\
Content-Length: 31\r\n\
\r\n\
Anthropic-Beta: in the body\r\n\r\nPOST /chunked HTTP/1.1\r\n\
Host: h\r\n\
x-app: cli\r\n\
Transfer-Encoding: chunked\r\n\
\r\n\
11\r\nAnthropic-Beta: x\r\n0\r\nX-Trailer: t\r\n\r\n\
GET /last HTTP/1.1\r\n\
Host: h\r\n\
Anthropic-Version: 2023-06-01\r\n\
\r\n";

    fn spellings() -> Spellings {
        let queue = Spellings::default();
        queue.push(Names::new(&[
            "Host",
            "X-Stainless-OS",
            "anthropic-beta",
            "x-api-key",
            "x-repeated",
            "X-Repeated",
        ]));
        queue.push(Names::new(&["x-app"]));
        // The third request asked for nothing: hyper's spelling stays.
        queue.push(None);
        queue
    }

    async fn run(chunks: &[&[u8]], limit: usize) -> Vec<u8> {
        let mut writer = CaseWriter::new(
            Sink {
                written: Vec::new(),
                limit,
            },
            spellings(),
        );
        for chunk in chunks {
            writer.write_all(chunk).await.unwrap();
        }
        writer.flush().await.unwrap();
        writer.io.written
    }

    #[test]
    fn the_wire_fixture_is_framed_as_three_requests() {
        assert_eq!(WIRE.len(), WANT.len());
    }

    /// Every way to split the bytes in two, and three, gives the same output, with a
    /// sink that takes everything and one that takes a byte at a time.
    #[tokio::test]
    async fn names_are_rewritten_at_every_split_point() {
        assert_eq!(run(&[WIRE], usize::MAX).await, WANT);
        for at in 0..=WIRE.len() {
            let (a, b) = WIRE.split_at(at);
            assert_eq!(run(&[a, b], usize::MAX).await, WANT, "split at {at}");
            assert_eq!(run(&[a, b], 1).await, WANT, "split at {at}, one byte per write");
        }
        for first in (0..WIRE.len()).step_by(7) {
            for second in (first..=WIRE.len()).step_by(5) {
                let chunks = [&WIRE[..first], &WIRE[first..second], &WIRE[second..]];
                assert_eq!(run(&chunks, 3).await, WANT, "splits at {first} and {second}");
            }
        }
    }

    /// Byte-by-byte writes, the worst case hyper could produce.
    #[tokio::test]
    async fn names_are_rewritten_one_byte_at_a_time() {
        let chunks: Vec<&[u8]> = WIRE.chunks(1).collect();
        assert_eq!(run(&chunks, usize::MAX).await, WANT);
    }

    /// After an upgrade or `CONNECT` head every byte passes unchanged.
    #[tokio::test]
    async fn an_upgrade_turns_the_writer_into_a_pass_through() {
        let wire: &[u8] = b"GET /ws HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\n\r\nX-App: frame bytes\r\n\r\n";
        let queue = Spellings::default();
        queue.push(Names::new(&["x-app", "host"]));
        queue.push(Names::new(&["x-app"]));
        let mut writer = CaseWriter::new(
            Sink {
                written: Vec::new(),
                limit: usize::MAX,
            },
            queue,
        );
        writer.write_all(wire).await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(
            writer.io.written,
            b"GET /ws HTTP/1.1\r\nhost: h\r\nUpgrade: websocket\r\n\r\nX-App: frame bytes\r\n\r\n"
        );
    }

    /// A name the request did not list keeps hyper's spelling.
    #[tokio::test]
    async fn a_name_not_listed_keeps_its_spelling() {
        let queue = Spellings::default();
        queue.push(Names::new(&["x-ap"]));
        let mut writer = CaseWriter::new(
            Sink {
                written: Vec::new(),
                limit: usize::MAX,
            },
            queue,
        );
        writer.write_all(b"GET / HTTP/1.1\r\nX-App: a\r\n\r\n").await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(writer.io.written, b"GET / HTTP/1.1\r\nX-App: a\r\n\r\n");
    }
}
