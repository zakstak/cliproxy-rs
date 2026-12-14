//! The retry advice a Codex upstream gives with a failure (#245), read where and as the
//! pinned client reads it (`codex_http_client::RetryAfter`, `http-client/src/retry_after.rs`
//! at 44ccf394573c):
//!
//! - an HTTP error or a refused WebSocket upgrade: its `Retry-After` header;
//! - a wrapped WebSocket status frame (`map_wrapped_websocket_error_event`,
//!   `endpoint/responses_websocket.rs:712-764`): the `Retry-After` of `error.headers`,
//!   else of the frame's `headers`;
//! - a `response.failed` event (`parse_failed_response`, `sse/responses_error.rs:26-31`):
//!   the `Retry-After` of `response.error.headers`.
//!
//! A status-less `error` event carries none (`process_responses_event`,
//! `sse/responses.rs:375-385`). The advice only sets how long the scheduler keeps the
//! answering account out ([`crate::execution::ExecError::retry_after`]); the scheduler's
//! per-status rules decide whether it applies, and a usage limit's own reset outranks it.
//! The client still receives the failure as the upstream sent it: nothing here is written
//! to a response or a frame.

use std::borrow::Cow;
use std::fmt;
use std::time::{Duration, Instant, SystemTime};

use http::HeaderMap;
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

use crate::providers::codex_event::{get, resolved};

/// `RetryAfter::from_header`: nonnegative delay seconds (ASCII digits only), or an HTTP
/// date, from now (zero once it has passed). The value is trimmed first. `None` for any
/// other value and for a delay no clock can hold.
fn advice(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        Duration::from_secs(value.parse().ok()?)
    } else {
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(now)
            .unwrap_or_default()
    };
    Instant::now().checked_add(delay)?;
    Some(delay)
}

/// `RetryAfter::from_headers`: the first `Retry-After` value of an HTTP response, when it
/// is visible ASCII.
pub(crate) fn from_headers(headers: &HeaderMap) -> Option<Duration> {
    advice(
        headers.get(http::header::RETRY_AFTER)?.to_str().ok()?,
        SystemTime::now(),
    )
}

/// The `Retry-After` advice of a JSON object of headers as received
/// (`json_headers_to_http_headers`, `responses_headers.rs` at 44ccf394573c, then
/// `RetryAfter::from_headers`). The object is the first-party `Map`: a repeated key keeps
/// its first position and its last value (`serde_json`'s `preserve_order` map, which the
/// Codex binary's crates enable). Names compare as HTTP header names do, ignoring ASCII
/// case, so a later spelling of `Retry-After` replaces an earlier one. A string, number
/// (as written) or boolean that is a valid header value replaces the one before it; any
/// other value is skipped. The value left must be visible ASCII. `None` for anything but
/// an object.
fn from_json_headers(object: &str, now: SystemTime) -> Option<Duration> {
    struct Last;
    impl<'de> Visitor<'de> for Last {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            // Each spelling of the name once, at its first position with its last value.
            let mut spellings: Vec<(Cow<'de, str>, &'de RawValue)> = Vec::new();
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                let value = map.next_value::<&'de RawValue>()?;
                if !key.eq_ignore_ascii_case("retry-after") {
                    continue;
                }
                match spellings.iter_mut().find(|(seen, _)| *seen == key) {
                    Some(slot) => slot.1 = value,
                    None => spellings.push((key, value)),
                }
            }
            // The last spelling whose value converts is the one left in the header map.
            Ok(spellings
                .iter()
                .rev()
                .find_map(|(_, value)| header_value(&resolved(value.get()))))
        }
    }
    let value = serde_json::Deserializer::from_str(object.trim())
        .deserialize_map(Last)
        .ok()??;
    // `HeaderValue::to_str`: visible ASCII and tab only.
    if !value.bytes().all(|b| b == b'\t' || (b' '..=b'~').contains(&b)) {
        return None;
    }
    advice(&value, now)
}

/// `json_header_value`: a JSON string's text, a number's text or `true`/`false`, when it
/// is a valid `HeaderValue` (no control character but tab, no DEL); `None` otherwise.
fn header_value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let text = match raw.as_bytes().first()? {
        b'"' => serde_json::from_str::<String>(raw).ok()?,
        // serde_json 1.0.149 (the pinned lockfile) reads the integer `-0` as `I64(0)`,
        // which prints as `0`; any other number keeps its written text.
        b'-' if raw == "-0" => "0".to_owned(),
        b'-' | b'0'..=b'9' | b't' | b'f' => raw.to_owned(),
        _ => return None,
    };
    text.bytes()
        .all(|b| b == b'\t' || (b >= b' ' && b != 0x7f))
        .then_some(text)
}

/// `WrappedWebsocketErrorEvent` (`endpoint/responses_websocket.rs:692-702`), by name or
/// by position, for its two header slots only; the other members are decoded for their
/// place, not read.
#[derive(Deserialize)]
#[allow(dead_code)]
struct WrappedFrame<'a> {
    #[serde(rename = "type")]
    kind: IgnoredAny,
    #[serde(alias = "status_code")]
    status: Option<IgnoredAny>,
    #[serde(default, borrow)]
    error: Option<WrappedError<'a>>,
    #[serde(default, borrow)]
    headers: Option<&'a RawValue>,
}

/// `WrappedWebsocketError` (lines 684-690): `headers` is a `Value`.
#[derive(Deserialize)]
#[allow(dead_code)]
struct WrappedError<'a> {
    code: Option<IgnoredAny>,
    message: Option<IgnoredAny>,
    #[serde(default, borrow)]
    headers: Option<&'a RawValue>,
}

/// The advice of a wrapped WebSocket status frame `frame`, as received
/// (`map_wrapped_websocket_error_event`, lines 712-731): `error.headers` when it is an
/// object that advises, else the frame's `headers`. Either may be written by position.
pub(crate) fn wrapped(frame: &str) -> Option<Duration> {
    let now = SystemTime::now();
    let frame = serde_json::from_str::<WrappedFrame<'_>>(frame.trim()).ok()?;
    // `error.headers` is a `Value`, so a private raw value is the JSON text it holds; the
    // frame's `headers` is a `Map`, which reads its keys plainly.
    let nested = frame.error.and_then(|error| error.headers);
    nested
        .and_then(|headers| from_json_headers(&resolved(headers.get()), now))
        .or_else(|| from_json_headers(frame.headers?.get(), now))
}

/// The advice of a `response.failed` event whose `response` member, as received, is
/// `response` (`crate::providers::codex_event::Event::response`): `Value::get` of
/// `error`, then of `headers`, so an array `error` has none.
pub(crate) fn failed(response: &str) -> Option<Duration> {
    let headers = get(&get(response, "error")?, "headers")?;
    from_json_headers(&headers, SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Option<Duration> {
        Some(Duration::from_secs(n))
    }

    /// `retry_after_tests.rs` at 44ccf394573c, and the HTTP date and value rules around it.
    #[test]
    fn values_read_as_the_pinned_client_reads_them() {
        let now = SystemTime::now();
        let in_an_hour = httpdate::fmt_http_date(now + Duration::from_secs(3600));
        let an_hour_ago = httpdate::fmt_http_date(now - Duration::from_secs(3600));
        for (value, expected) in [
            ("120", secs(120)),
            ("0", secs(0)),
            (" 7\t", secs(7)),
            ("", None),
            ("1.5", None),
            ("-5", None),
            ("+5", None),
            ("5s", None),
            ("99999999999999999999", None),
            (an_hour_ago.as_str(), secs(0)),
            ("Wed, 21 Oct 2015 07:28:00 GMT", secs(0)),
            ("not a date", None),
        ] {
            assert_eq!(advice(value, now), expected, "{value:?}");
        }
        let later = advice(&in_an_hour, now).unwrap();
        assert!(
            later > Duration::from_secs(3590) && later <= Duration::from_secs(3600),
            "{later:?}"
        );
    }

    #[test]
    fn an_http_response_advises_with_its_first_retry_after() {
        let mut headers = HeaderMap::new();
        assert_eq!(from_headers(&headers), None);
        headers.append(http::header::RETRY_AFTER, "30".parse().unwrap());
        headers.append(http::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(from_headers(&headers), secs(30));
        let mut opaque = HeaderMap::new();
        opaque.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_bytes(b"3\xff").unwrap(),
        );
        assert_eq!(from_headers(&opaque), None, "not visible ASCII");
    }

    /// `wrapped_websocket_retry_after_uses_http_header_validation`
    /// (`endpoint/responses_websocket.rs:1236-1262` at 44ccf394573c), plus the value kinds
    /// `json_header_value` takes.
    #[test]
    fn a_wrapped_frame_reads_its_error_headers_before_its_own() {
        for (error_headers, expected) in [
            (r#""invalid""#, 12),
            (r#"{"retry-after":"\n5\n"}"#, 12),
            (r#"{"retry-after":"\t5\t"}"#, 5),
            (r#"{"Retry-After":"5","retry-after":"30"}"#, 30),
            (r#"{"RETRY-AFTER":9}"#, 9),
            (r#"{"retry-after":-0}"#, 0),
            (r#"{"retry-after":-0.0}"#, 12),
            (r#"{"retry-after":"-0"}"#, 12),
            (r#"{"retry-after":true}"#, 12),
            (r#"{"retry-after":{"seconds":5}}"#, 12),
            // A repeated key holds its last value, which may be no header at all.
            (r#"{"retry-after":"5","retry-after":null}"#, 12),
            (r#"{"retry-after":"5","retry-after":"\u0000"}"#, 12),
            (r#"{"retry-after":null,"retry-after":"5"}"#, 5),
            // Another spelling is another key: an invalid value leaves the earlier one,
            // a valid header that is not visible ASCII replaces it and advises nothing.
            (r#"{"retry-after":"5","Retry-After":"\u0000"}"#, 5),
            (r#"{"retry-after":"5","Retry-After":"é"}"#, 12),
            (r#"{"retry-after":"5","x-other":"1"}"#, 5),
            (r#"{}"#, 12),
            // A repeated key keeps its first position and its last value, so the later
            // spelling decides.
            (r#"{"retry-after":"1","Retry-After":"2","retry-after":"3"}"#, 2),
        ] {
            let frame = format!(
                r#"{{"type":"error","status":429,"error":{{"code":"rate_limit_exceeded","headers":{error_headers}}},"headers":{{"retry-after":"12"}}}}"#
            );
            assert_eq!(wrapped(&frame), secs(expected), "{error_headers}");
        }
        assert_eq!(
            wrapped(r#"{"type":"error","status":503,"error":{"code":"server_is_overloaded"}}"#),
            None
        );
        assert_eq!(
            wrapped(r#"{"type":"error","status":503,"headers":{"Retry-After":"45"}}"#),
            secs(45)
        );
        // `WrappedWebsocketError` and the frame written by position.
        assert_eq!(
            wrapped(
                r#"{"type":"error","status":429,"error":["rate_limit_exceeded","m",{"retry-after":"7"}],"headers":{"retry-after":"12"}}"#
            ),
            secs(7)
        );
        assert_eq!(
            wrapped(r#"["error",503,["server_is_overloaded","m",{"retry-after":"8"}],{"retry-after":"12"}]"#),
            secs(8)
        );
        assert_eq!(wrapped(r#"["error",503,null,{"retry-after":"12"}]"#), secs(12));
        // A frame the wrapped struct refuses advises nothing.
        assert_eq!(wrapped(r#"{"status":503,"headers":{"retry-after":"12"}}"#), None);
    }

    /// `parse_failed_response` reads `response.error.headers` with `Value::get`.
    #[test]
    fn a_failed_response_reads_its_error_headers() {
        for (event, expected) in [
            (
                r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded","headers":{"retry-after":"90"}}}}"#,
                secs(90),
            ),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"Please try again in 11.054s.","headers":{"Retry-After":"20"}}}}"#,
                secs(20),
            ),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded"}}}"#,
                None,
            ),
            (
                r#"{"type":"response.failed","headers":{"retry-after":"90"},"response":{"error":{"code":"server_is_overloaded"}}}"#,
                None,
            ),
            (
                r#"{"type":"response.failed","response":{"error":["server_error","server_is_overloaded","busy",null,null]}}"#,
                None,
            ),
            (r#"{"type":"response.failed","response":[]}"#, None),
            (r#"{"type":"response.failed","response":null}"#, None),
        ] {
            let decoded = crate::providers::codex_event::decode(event).expect("a decoded event");
            assert_eq!(decoded.response.and_then(failed), expected, "{event}");
        }
        // A private raw value is the `Value` it holds.
        let private = r#"{"error":{"$serde_json::private::RawValue":"{\"headers\":{\"retry-after\":\"7\"}}"}}"#;
        assert_eq!(failed(private), secs(7));
    }
}
