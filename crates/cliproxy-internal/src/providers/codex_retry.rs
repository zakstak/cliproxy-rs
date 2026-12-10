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
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;

use crate::providers::codex_event::member;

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

/// The `Retry-After` advice of a JSON object of headers (`json_headers_to_http_headers`,
/// `responses_headers.rs` at 44ccf394573c, then `RetryAfter::from_headers`). Names compare
/// as HTTP header names do, ignoring ASCII case. A string, number (as written) or boolean
/// that is a valid header value replaces the one before it; any other value is skipped.
/// The value left must be visible ASCII. `None` for anything but an object.
///
/// A repeated key keeps its last value, as the first-party `Map` does. ponytail: two
/// spellings of the name (`Retry-After` and `retry-after`) in one object are read in
/// the order of their first appearance, `serde_json`'s `preserve_order` map. A build
/// without that feature sorts them, and a pinned view moves a repeated key to its last
/// position, so such an object can advise another of its values there; deciding the
/// pinned build's map order and reading the frame as received would close the gap.
fn from_json_headers(object: &str, now: SystemTime) -> Option<Duration> {
    struct Last;
    impl<'de> Visitor<'de> for Last {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            // Each spelling of the name once, at its first position with its last value,
            // as the first-party map holds a repeated key.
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
            Ok(spellings
                .iter()
                .filter_map(|(_, value)| header_value(value.get()))
                .last())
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
        b'-' | b'0'..=b'9' | b't' | b'f' => raw.to_owned(),
        _ => return None,
    };
    text.bytes()
        .all(|b| b == b'\t' || (b >= b' ' && b != 0x7f))
        .then_some(text)
}

/// The advice of a wrapped WebSocket status frame, `view` being the frame as the pinned
/// reader decodes it (`crate::providers::codex_event::classification_view`): `error.headers`
/// when it is an object that advises, else the frame's `headers`.
pub(crate) fn wrapped(view: &str) -> Option<Duration> {
    let now = SystemTime::now();
    let nested = member(view, "error").and_then(|error| member(error, "headers"));
    nested
        .and_then(|headers| from_json_headers(headers, now))
        .or_else(|| from_json_headers(member(view, "headers")?, now))
}

/// The advice of a `response.failed` event, `logical` being the event as the pinned
/// `Value` reads it, before any positional projection of `response.error`
/// (`crate::providers::codex_event::logical_view`): `Value::get` finds no `headers` in an
/// array.
pub(crate) fn failed(logical: &str) -> Option<Duration> {
    let headers = member(member(member(logical, "response")?, "error")?, "headers")?;
    from_json_headers(headers, SystemTime::now())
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
            assert_eq!(failed(event), expected, "{event}");
        }
    }
}
