//! Native Claude SSE relay (claude_executor_stream.go).
//!
//! Upstream bytes are read as lines like Go's `bufio.Scanner` (LF split, one
//! trailing CR dropped), MCP aliases are restored per line, and each blank line ends
//! an event. The relay stops after the event carrying `message_stop`, so anything an
//! upstream appends after the terminal event is never forwarded. A transport read
//! failure before `message_stop` becomes Go's `unexpected EOF`.
//!
//! Only `message_stop` completes a stream (#262, Go v8.0.35 `observeClaudeSSEEvent`).
//! An `error` event ends it once the event is relayed, and a clean end of the body
//! after relayed events but before `message_stop` ends it too: each is the attempt's
//! 502 failure, after the events the client already has. A consumer that drops the
//! stream before either ending records the attempt as canceled
//! ([`crate::providers::cancel`]), keeping the usage reported so far, as Go's
//! `StreamUsageBuffer.PublishFailure` does for Claude.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::execution::{ExecError, ExecStream, FailureScope};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;

use super::alias::{self, Reverse};
use crate::protocol::rawjson;

/// Go `bufio.Scanner` buffer limit (50 MB).
const MAX_LINE: usize = 52_428_800;

/// `observeClaudeStreamLine`, and the first `error` event's payload (Go
/// `observeClaudeSSEEvent`'s `streamErr`).
fn observe(line: &[u8], message_id: &mut String, completed: &mut bool, error: &mut Option<String>) {
    let line = line.trim_ascii();
    let Some(payload) = line.strip_prefix(b"data:") else {
        return;
    };
    let Ok(payload) = std::str::from_utf8(payload.trim_ascii()) else {
        return;
    };
    if !rawjson::valid(payload) {
        return;
    }
    match rawjson::get(payload, "type").str() {
        "message_start" => {
            let id = rawjson::string(payload, "message.id");
            if !id.trim().is_empty() {
                *message_id = id.trim().to_owned();
            }
        }
        "message_stop" => *completed = true,
        "error" if error.is_none() => *error = Some(payload.to_owned()),
        _ => {}
    }
}

/// The failure that ends a stream without `message_stop`: Go's `statusErr{502}`,
/// classified by status like any upstream 502.
fn unfinished(message: String) -> ExecError {
    ExecError::local(502, crate::providers::upstream::scope_for(502), message)
}

/// `reverseRemapOAuthToolNamesFromStreamLine` on one raw line.
pub(crate) fn restore_line(line: &[u8], reverse: &Reverse) -> Result<Vec<u8>, String> {
    if reverse.is_empty() {
        return Ok(line.to_vec());
    }
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() || trimmed == b"[DONE]" || trimmed.starts_with(b"event:") {
        return Ok(line.to_vec());
    }
    let is_data = trimmed.starts_with(b"data:");
    let payload = if is_data { trimmed[5..].trim_ascii() } else { trimmed };
    let Ok(payload) = std::str::from_utf8(payload) else {
        return Ok(line.to_vec());
    };
    Ok(match alias::restore_event_payload(payload, reverse)? {
        Some(updated) if is_data => [b"data: ".as_slice(), updated.as_bytes()].concat(),
        Some(updated) => updated.into_bytes(),
        None => line.to_vec(),
    })
}

/// Message ID of a completed stream; `None` when `message_stop` was never seen.
pub(crate) type OnComplete = Box<dyn FnOnce(String) + Send>;

struct Relay {
    body: ExecStream,
    reverse: Arc<Reverse>,
    line: BytesMut,
    event: BytesMut,
    ready: VecDeque<Result<Bytes, ExecError>>,
    message_id: String,
    completed: bool,
    /// The payload of the first `error` event.
    stream_error: Option<String>,
    /// An event reached the output: a later end without `message_stop` is a failure,
    /// not an empty stream.
    relayed: bool,
    finished: bool,
    /// Translated clients: end on the `message_stop` data line itself, as Go's
    /// translated loop does, instead of waiting for the event's blank line.
    eager_terminal: bool,
    done: Option<OnComplete>,
    /// Go's usage reporter: every upstream line, before alias restore.
    usage: crate::execution::UsageSink,
    /// Request logs: every scanner line before restore (`AppendAPIResponseChunk`) and
    /// the error that ends the stream (`RecordAPIResponseError`).
    capture: crate::execution::CaptureSink,
    /// The attempt's record if the consumer drops the stream first.
    outcome: crate::providers::cancel::StreamOutcome,
}

impl Relay {
    /// Handles one line; returns false once the relay has finished.
    fn accept(&mut self, line: &[u8]) -> bool {
        if self.finished {
            return false;
        }
        observe(line, &mut self.message_id, &mut self.completed, &mut self.stream_error);
        // reporter.ObserveResponseModel and StreamUsageBuffer.ObserveClaudeStream.
        self.usage.response_line(crate::format::Format::Claude, line);
        self.capture.record(crate::execution::CaptureEvent::ResponseChunk(line));
        let restored = match restore_line(line, &self.reverse) {
            Ok(restored) => restored,
            Err(message) => {
                self.fail(super::plain_error(format!(
                    "restore Claude OAuth tool name from streaming response: {message}"
                )));
                return false;
            }
        };
        self.event.extend_from_slice(&restored);
        self.event.extend_from_slice(b"\n");
        if self.eager_terminal && self.completed {
            self.flush();
            self.finish();
            return false;
        }
        if restored.trim_ascii().is_empty() {
            self.flush();
            if self.completed {
                self.finish();
                return false;
            }
            if let Some(message) = self.stream_error.take() {
                self.fail(unfinished(message));
                return false;
            }
        }
        true
    }

    fn take_partial(&mut self) {
        let mut partial = std::mem::take(&mut self.line);
        if partial.is_empty() {
            return;
        }
        if partial.last() == Some(&b'\r') {
            partial.truncate(partial.len() - 1);
        }
        self.accept(&partial);
    }

    fn flush(&mut self) {
        if !self.event.is_empty() {
            let event = std::mem::take(&mut self.event).freeze();
            self.ready.push_back(Ok(event));
            self.relayed = true;
        }
    }

    fn fail(&mut self, error: ExecError) {
        self.capture_error(&error);
        self.outcome.failed(&error);
        self.event.clear();
        self.ready.push_back(Err(error));
        self.finished = true;
        self.done = None;
    }

    fn capture_error(&self, error: &ExecError) {
        if self.capture.enabled() {
            let text = String::from_utf8_lossy(&error.body);
            self.capture
                .record(crate::execution::CaptureEvent::ResponseError(&text));
        }
    }

    fn finish(&mut self) {
        self.finished = true;
        if self.completed {
            self.outcome.settled();
            if let Some(done) = self.done.take() {
                done(std::mem::take(&mut self.message_id));
            }
        }
    }

    fn chunk(&mut self, chunk: &[u8]) {
        self.line.extend_from_slice(chunk);
        while let Some(pos) = self.line.iter().position(|b| *b == b'\n') {
            // bufio.Scanner holds at most MAX_LINE bytes: the line and its newline must fit.
            if pos + 1 > MAX_LINE {
                self.fail(super::plain_error("bufio.Scanner: token too long"));
                return;
            }
            let mut line = self.line.split_to(pos + 1);
            line.truncate(pos);
            if line.last() == Some(&b'\r') {
                line.truncate(line.len() - 1);
            }
            if !self.accept(&line) {
                return;
            }
        }
        if self.line.len() > MAX_LINE {
            self.fail(super::plain_error("bufio.Scanner: token too long"));
        }
    }

    fn end(&mut self, error: Option<ExecError>) {
        // bufio.Scanner hands an unterminated final line to the split function on EOF
        // and on read errors alike (atEOF is true once any error is set).
        self.take_partial();
        if self.finished {
            return;
        }
        self.flush();
        if !self.completed {
            // Go: the scanner's error, else the `error` event's, else the clean end of
            // a stream that relayed events.
            let error = match (error, self.stream_error.take()) {
                (Some(mut error), _) => {
                    if error.scope == FailureScope::Transport {
                        error.body = Bytes::from_static(b"unexpected EOF");
                    }
                    Some(error)
                }
                (None, Some(message)) => Some(unfinished(message)),
                (None, None) if self.relayed => Some(unfinished("upstream stream closed before message_stop".into())),
                // Nothing reached the output: the dispatcher records the empty stream.
                (None, None) => {
                    self.outcome.settled();
                    None
                }
            };
            if let Some(error) = error {
                return self.fail(error);
            }
        }
        self.finish();
    }
}

/// Relays decoded upstream bytes as whole native SSE events. `done` runs once with
/// the message ID when the upstream completed with `message_stop`.
/// Every upstream line is reported to `usage` and `capture` before alias restore.
pub(crate) fn relay(
    body: ExecStream,
    reverse: Arc<Reverse>,
    done: OnComplete,
    usage: crate::execution::UsageSink,
    capture: crate::execution::CaptureSink,
) -> ExecStream {
    relay_with(body, reverse, done, false, usage, capture)
}

/// [`relay`] for a translated client: the stream ends on the `message_stop` data line.
pub(crate) fn relay_translated(
    body: ExecStream,
    reverse: Arc<Reverse>,
    done: OnComplete,
    usage: crate::execution::UsageSink,
    capture: crate::execution::CaptureSink,
) -> ExecStream {
    relay_with(body, reverse, done, true, usage, capture)
}

fn relay_with(
    body: ExecStream,
    reverse: Arc<Reverse>,
    done: OnComplete,
    eager_terminal: bool,
    usage: crate::execution::UsageSink,
    capture: crate::execution::CaptureSink,
) -> ExecStream {
    let relay = Relay {
        outcome: crate::providers::cancel::StreamOutcome::keeping_usage(usage.clone()),
        usage,
        capture,
        body,
        reverse,
        line: BytesMut::new(),
        event: BytesMut::new(),
        ready: VecDeque::new(),
        message_id: String::new(),
        completed: false,
        stream_error: None,
        relayed: false,
        finished: false,
        eager_terminal,
        done: Some(done),
    };
    futures_util::stream::unfold(relay, |mut st| async move {
        loop {
            if let Some(item) = st.ready.pop_front() {
                if item.is_err() {
                    // The consumer settles the failure it takes (always the last item).
                    st.outcome.settled();
                }
                return Some((item, st));
            }
            if st.finished {
                return None;
            }
            match st.body.next().await {
                Some(Ok(chunk)) => st.chunk(&chunk),
                Some(Err(error)) => st.end(Some(error)),
                None => st.end(None),
            }
        }
    })
    .boxed()
}

/// `validateClaudeStreamingResponse` for buffered SSE behind a non-stream client.
pub(crate) fn validate_buffered(data: &[u8]) -> Result<(), ExecError> {
    // statusErr{502}: classified by status like any upstream 502.
    let bad = |m: &str| ExecError::local(502, crate::providers::upstream::scope_for(502), m.to_owned());
    let (mut has_data, mut start, mut delta) = (false, false, false);
    for line in data.split(|b| *b == b'\n') {
        let line = line.trim_ascii();
        let Some(payload) = line.strip_prefix(b"data:") else {
            continue;
        };
        let payload = payload.trim_ascii();
        if payload.is_empty() || payload == b"[DONE]" {
            continue;
        }
        has_data = true;
        let payload = std::str::from_utf8(payload).unwrap_or("");
        if !rawjson::valid(payload) {
            return Err(bad("claude executor: upstream returned malformed stream data"));
        }
        match rawjson::get(payload, "type").str() {
            "error" => {
                let mut message = rawjson::string(payload, "error.message").trim().to_owned();
                if message.is_empty() {
                    message = rawjson::string(payload, "error.type").trim().to_owned();
                }
                if message.is_empty() {
                    message = "unknown upstream error".into();
                }
                return Err(bad(&format!(
                    "claude executor: upstream returned error event: {message}"
                )));
            }
            "message_start" => {
                if rawjson::string(payload, "message.id").trim().is_empty()
                    || rawjson::string(payload, "message.model").trim().is_empty()
                {
                    return Err(bad(
                        "claude executor: upstream stream message_start is missing id or model",
                    ));
                }
                start = true;
            }
            "message_delta" => delta = true,
            _ => {}
        }
    }
    if !has_data {
        return Err(bad("claude executor: upstream returned empty stream response"));
    }
    if !start {
        return Err(bad(
            "claude executor: upstream stream response is missing message_start",
        ));
    }
    if !delta {
        return Err(bad(
            "claude executor: upstream stream response ended before message completion",
        ));
    }
    Ok(())
}

/// `claudeMessageIDFromSSE`: the message ID only when the buffered stream completed.
pub(crate) fn buffered_message_id(data: &[u8]) -> String {
    let (mut id, mut completed) = (String::new(), false);
    for line in data.split(|b| *b == b'\n') {
        observe(line, &mut id, &mut completed, &mut None);
    }
    if completed { id } else { String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(items: Vec<Result<&'static [u8], ExecError>>) -> ExecStream {
        futures_util::stream::iter(items.into_iter().map(|r| r.map(Bytes::from_static))).boxed()
    }

    /// Request logs: every scanner line before restore, then Go's
    /// RecordAPIResponseError for the scanner error (`unexpected EOF`) or the restore
    /// failure that ends the stream.
    #[tokio::test]
    async fn request_logs_record_lines_then_the_ending_error() {
        let run = |body: ExecStream, reverse: Arc<Reverse>| async move {
            let captured = std::sync::Arc::new(crate::providers::claude::tests::Captured::default());
            let _: Vec<_> = relay(
                body,
                reverse,
                Box::new(|_| {}),
                Default::default(),
                crate::execution::CaptureSink::new(captured.clone()),
            )
            .collect()
            .await;
            std::mem::take(&mut *captured.0.lock().unwrap())
        };
        let broken = chunks(vec![
            Ok(b"event: ping\r\ndata: {}\n\npartial"),
            Err(ExecError::local(502, FailureScope::Transport, "connection reset")),
        ]);
        assert_eq!(
            run(broken, Arc::default()).await,
            [
                "chunk event: ping",
                "chunk data: {}",
                "chunk ",
                "chunk partial",
                "error unexpected EOF"
            ]
        );
        // Two declared aliases share the suffix: the restore fails on the alias line.
        let mut reverse = Reverse::new();
        reverse.insert("mcp__srv1__query".into(), "mcp__srv1__query".into());
        reverse.insert("mcp__srv2__query".into(), "mcp__srv2__query".into());
        reverse.insert("mcp__virt__word_other".into(), "other".into());
        let ambiguous = chunks(vec![Ok(
            b"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__virt__query\",\"input\":{}}}\n\n",
        )]);
        let events = run(ambiguous, Arc::new(reverse)).await;
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].starts_with("chunk data: "), "{events:?}");
        assert!(
            events[1].starts_with("error restore Claude OAuth tool name from streaming response: "),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn translated_streams_end_on_the_message_stop_line() {
        // Go's translated loop breaks right after the message_stop data line; the
        // native loop waits for the event's blank line. The upstream stays open.
        let input = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n";
        let open = || {
            futures_util::stream::iter([Ok(Bytes::from_static(input))])
                .chain(futures_util::stream::pending())
                .boxed()
        };
        let out: Vec<_> = relay_translated(
            open(),
            Arc::default(),
            Box::new(|_| {}),
            Default::default(),
            Default::default(),
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert_eq!(
            out[1],
            Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n")
        );
        let mut native = relay(
            open(),
            Arc::default(),
            Box::new(|_| {}),
            Default::default(),
            Default::default(),
        );
        assert!(native.next().await.is_some());
        let waited = tokio::time::timeout(std::time::Duration::from_millis(50), native.next()).await;
        assert!(waited.is_err(), "native output waits for the blank line");
    }

    /// A caller that abandons a stream releases its upstream stream immediately.
    /// Cancellation must not claim a completed message or manufacture a provider error:
    /// the attempt records the client leaving once (the proxy's 499 `context canceled`,
    /// `crate::providers::cancel`), with the usage reported so far, and captures nothing.
    #[tokio::test]
    async fn dropping_a_partial_stream_releases_upstream_and_records_one_cancellation() {
        struct HeldStream(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl futures_util::Stream for HeldStream {
            type Item = Result<Bytes, ExecError>;
            fn poll_next(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                std::task::Poll::Pending
            }
        }
        impl Drop for HeldStream {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        for started in [false, true] {
            let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let held = HeldStream(dropped.clone());
            let start: Vec<_> = if started {
                vec![Ok(Bytes::from_static(
                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"partial\"}}\n\n",
                ))]
            } else {
                Vec::new()
            };
            let upstream = futures_util::stream::iter(start).chain(held).boxed();
            let usage = std::sync::Arc::new(crate::providers::claude::tests::Usage::default());
            let capture = std::sync::Arc::new(crate::providers::claude::tests::Captured::default());
            let mut output = relay(
                upstream,
                Arc::default(),
                Box::new(|_| panic!("partial stream completed")),
                crate::execution::UsageSink::new(usage.clone()),
                crate::execution::CaptureSink::new(capture.clone()),
            );
            if started {
                assert!(output.next().await.unwrap().is_ok());
            }
            drop(output);
            assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
            let failures: Vec<_> = usage
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|(kind, _, _)| kind.contains("failure"))
                .map(|(kind, _, value)| (*kind, value.clone()))
                .collect();
            assert_eq!(
                failures,
                [("publish_failure_with_usage", "499 context canceled".to_owned())],
                "started={started}"
            );
            assert!(
                !capture
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event.starts_with("error "))
            );
        }
    }

    #[tokio::test]
    async fn split_crlf_streams_stop_at_the_terminal_event_and_report_truncation() {
        let done = std::sync::Arc::new(std::sync::Mutex::new(None));
        let seen = done.clone();
        let body = chunks(vec![
            Ok(b"event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\r\n\r\nevent: message_st"),
            Ok(b"op\r\ndata: {\"type\":\"message_stop\"}\r\n\r\nevent: ping\r\ndata: {}\r\n\r\n"),
        ]);
        let out: Vec<_> = relay(
            body,
            Arc::default(),
            Box::new(move |id| *seen.lock().unwrap() = Some(id)),
            Default::default(),
            Default::default(),
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert_eq!(
            out,
            [
                Bytes::from_static(
                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n"
                ),
                Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"),
            ]
        );
        assert_eq!(done.lock().unwrap().as_deref(), Some("msg_1"));

        let body = chunks(vec![
            Ok(b"event: content_block_delta\ndata: {}\n\nevent: x\ndata: {"),
            Err(ExecError::local(
                502,
                FailureScope::Transport,
                "upstream request failed",
            )),
        ]);
        let out: Vec<_> = relay(
            body,
            Arc::default(),
            Box::new(|_| panic!("not completed")),
            Default::default(),
            Default::default(),
        )
        .collect()
        .await;
        assert_eq!(out.len(), 3);
        assert_eq!(out[1].as_ref().unwrap().as_ref(), b"event: x\ndata: {\n");
        assert_eq!(out[2].as_ref().unwrap_err().body.as_ref(), b"unexpected EOF");
    }

    #[tokio::test]
    async fn every_upstream_line_is_reported_before_alias_restore() {
        let usage = std::sync::Arc::new(crate::providers::claude::tests::Usage::default());
        let mut reverse = Reverse::new();
        reverse.insert("mcp__poem_real__leisure_fixture_lookup".into(), "fixture_lookup".into());
        let body = chunks(vec![
            Ok(b"event: content_block_start\r\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__poem_real__leisure_fixture_lookup\",\"input\":{}}}\r\n\r\n"),
            Ok(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\nevent: ping\n"),
        ]);
        let out: Vec<_> = relay(
            body,
            Arc::new(reverse),
            Box::new(|_| {}),
            crate::execution::UsageSink::new(usage.clone()),
            Default::default(),
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert!(String::from_utf8_lossy(&out[0]).contains("\"name\":\"fixture_lookup\""));
        let lines: Vec<String> = usage.0.lock().unwrap().iter().map(|(_, _, l)| l.clone()).collect();
        // Scanner lines (CR dropped), the alias as upstream sent it, up to the terminal
        // event's blank line where the relay stops reading.
        assert_eq!(
            lines,
            [
                "event: content_block_start",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__poem_real__leisure_fixture_lookup\",\"input\":{}}}",
                "",
                "event: message_stop",
                "data: {\"type\":\"message_stop\"}",
                "",
            ]
        );
    }

    /// #262 (Go v8.0.35 `observeClaudeSSEEvent`): only `message_stop` completes a stream.
    /// An `error` event reaches the output whole and then ends the stream with a 502
    /// carrying its payload, before anything later is read; a clean end after relayed
    /// events is a 502 too. A body that relayed nothing ends empty for the dispatcher.
    #[tokio::test]
    async fn streams_without_message_stop_end_in_one_failure() {
        const START: &[u8] = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n";
        const ERROR: &str = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        // The upstream stays open after its last event: the relay ends on its own.
        let run = |items: Vec<Result<&'static [u8], ExecError>>, translated: bool| {
            relay_with(
                chunks(items).chain(futures_util::stream::pending()).boxed(),
                Arc::default(),
                Box::new(|_| panic!("not completed")),
                translated,
                Default::default(),
                Default::default(),
            )
            .collect::<Vec<_>>()
        };
        let error_event = format!("event: error\ndata: {ERROR}\n\n");
        for translated in [false, true] {
            let body: &'static [u8] = Box::leak(
                [
                    START,
                    error_event.as_bytes(),
                    b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                ]
                .concat()
                .into_boxed_slice(),
            );
            let out = run(vec![Ok(body)], translated).await;
            assert_eq!(out.len(), 3, "translated={translated}: {out:?}");
            assert_eq!(out[0].as_ref().unwrap().as_ref(), START);
            assert_eq!(out[1].as_ref().unwrap().as_ref(), error_event.as_bytes());
            let error = out[2].as_ref().unwrap_err();
            assert_eq!((error.status, error.body.as_ref()), (502, ERROR.as_bytes()));
        }
        // A clean end after an event, the body closed by the upstream (no pending tail).
        for translated in [false, true] {
            let out: Vec<_> = relay_with(
                chunks(vec![Ok(START)]),
                Arc::default(),
                Box::new(|_| panic!("not completed")),
                translated,
                Default::default(),
                Default::default(),
            )
            .collect()
            .await;
            assert_eq!(out.len(), 2, "translated={translated}: {out:?}");
            assert_eq!(out[0].as_ref().unwrap().as_ref(), START);
            let error = out[1].as_ref().unwrap_err();
            assert_eq!(
                (error.status, error.body.as_ref()),
                (502, &b"upstream stream closed before message_stop"[..])
            );
            let empty: Vec<_> = relay_with(
                chunks(vec![]),
                Arc::default(),
                Box::new(|_| panic!("not completed")),
                translated,
                Default::default(),
                Default::default(),
            )
            .collect()
            .await;
            assert!(empty.is_empty(), "{empty:?}");
        }
    }
}
