//! Route error shapes: Go's `BuildErrorResponseBody` (OpenAI, Responses, Gemini and
//! Interactions routes) and `toClaudeError` (Claude routes).

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use serde_json::Value;

use crate::gateway::dispatch::Failure;
use crate::gateway::gojson;
use crate::protocol::json_output::Object;

/// Go `WriteErrorResponse`'s text: the error text trimmed, else the status text.
fn text_for(status: u16, text: &str) -> String {
    let v = gojson::trim(text);
    if v.is_empty() {
        gojson::status_text(status).to_owned()
    } else {
        v.to_owned()
    }
}

/// Go `json.Compact` of valid JSON: the white space between tokens dropped, strings
/// untouched (no HTML escaping), so an upstream error fits on one SSE `data:` line.
pub(crate) fn compact_json(json: &str) -> String {
    let mut out = Vec::with_capacity(json.len());
    let (mut in_string, mut escaped) = (false, false);
    for &b in json.as_bytes() {
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            in_string = b == b'"';
            out.push(b);
        }
    }
    // Only ASCII white space was removed, outside strings.
    String::from_utf8(out).expect("compacting valid UTF-8 JSON keeps it UTF-8")
}

/// Go `BuildErrorResponseBody`: valid JSON passes through compacted (v8.0.35
/// cd9e5ace), anything else is wrapped in an OpenAI error envelope typed by status.
pub fn openai_body(status: u16, text: &str) -> String {
    let status = if status == 0 { 500 } else { status };
    let text = if gojson::trim(text).is_empty() {
        gojson::status_text(status)
    } else {
        text
    };
    let trimmed = gojson::trim(text);
    if !trimmed.is_empty() && serde_json::from_str::<Value>(trimmed).is_ok() {
        return compact_json(trimmed);
    }
    let (kind, code) = match status {
        401 => ("authentication_error", "invalid_api_key"),
        403 => ("permission_error", "insufficient_quota"),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        404 => ("invalid_request_error", "model_not_found"),
        408 => ("server_error", "request_timeout"),
        500.. => ("server_error", "internal_server_error"),
        _ => ("invalid_request_error", ""),
    };
    let mut detail = Object::new().str("message", text).str("type", kind);
    if !code.is_empty() {
        detail = detail.str("code", code);
    }
    Object::new().raw("error", &detail.finish_string()).finish_string()
}

/// Go `claudeErrorTypeFromStatus`.
fn claude_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        // v8.0.27 (42d484f) adds 408.
        408 | 504 => "timeout_error",
        529 => "overloaded_error",
        500.. => "api_error",
        _ => "invalid_request_error",
    }
}

/// Go `toClaudeError` + `claudeErrorDetailFromText`. A missing thread state also gets
/// `details.error_code: thread_not_found`, Anthropic's signal to replay the whole
/// conversation (v8.0.27, 5c959cb).
pub fn claude_body(status: u16, text: &str) -> String {
    claude_body_with(status, text, "")
}

/// [`claude_body`] with `suffix` appended to the message.
fn claude_body_with(status: u16, text: &str, suffix: &str) -> String {
    let mut message = text_for(status, text);
    let thread_not_found = crate::runtime::classify::is_claude_thread_not_found(status, &message);
    let mut kind = claude_type(status).to_owned();
    if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&message) {
        let field = |obj: &serde_json::Map<String, Value>, key: &str| {
            obj.get(key)
                .and_then(Value::as_str)
                .map(gojson::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if let Some(Value::Object(err)) = payload.get("error") {
            kind = field(err, "type").unwrap_or(kind);
            if let Some(m) = field(err, "message").or_else(|| field(err, "code")) {
                message = m;
            }
        } else {
            kind = field(&payload, "type").filter(|t| t != "error").unwrap_or(kind);
            if let Some(m) = field(&payload, "message") {
                message = m;
            }
        }
    }
    message.push_str(suffix);
    let mut detail = Object::new().str("type", &kind).str("message", &message);
    if thread_not_found {
        detail = detail.raw("details", r#"{"error_code":"thread_not_found"}"#);
    }
    Object::new()
        .str("type", "error")
        .raw("error", &detail.finish_string())
        .finish_string()
}

/// Writes a failure with the route's body shape.
pub fn write(failure: &Failure, body: fn(u16, &str) -> String) -> Response {
    write_with(failure, body, |_, raw| raw.clone())
}

/// [`write`] with the direct response's body rewritten by `direct_body`.
fn write_with(
    failure: &Failure,
    body: fn(u16, &str) -> String,
    direct_body: impl FnOnce(u16, &bytes::Bytes) -> bytes::Bytes,
) -> Response {
    // Go `writeDirectErrorResponse`: the filtered headers as given, JSON by default.
    if let Some(e) = failure.direct() {
        let delivered = e.delivered_status.map_or(e.status, std::num::NonZeroU16::get);
        let status = StatusCode::from_u16(delivered).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut res = Response::new(axum::body::Body::from(direct_body(delivered, &e.body)));
        *res.status_mut() = status;
        let headers = crate::gateway::respond::filter_upstream_headers(&e.headers);
        for name in headers.keys() {
            for value in headers.get_all(name) {
                res.headers_mut().append(name.clone(), value.clone());
            }
        }
        if !res.headers().contains_key(header::CONTENT_TYPE) {
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        return res;
    }
    let status = failure.status();
    let text = text_for(status, &failure.text());
    let mut res = crate::gateway::respond::json(status, "application/json", body(status, &text));
    if let Some(seconds) = failure.retry_after() {
        res.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    }
    res
}

pub fn openai(failure: &Failure) -> Response {
    write(failure, openai_body)
}

pub fn claude(failure: &Failure) -> Response {
    if let Failure::Cooldown { signals, .. } = failure {
        return claude_cooldown(failure, signals);
    }
    // Go's Claude `WriteErrorResponse` marks a direct missing-thread answer too.
    write_with(failure, claude_body, |status, raw| {
        let text = String::from_utf8_lossy(raw);
        if crate::runtime::classify::is_claude_thread_not_found(status, &text) {
            bytes::Bytes::from(claude_body(status, &text))
        } else {
            raw.clone()
        }
    })
}

/// A local cooldown 429 on a Claude route. The message ends with the local retry delay
/// that `Retry-After` carries, `(retry after 1m30s)` (Go v8.0.67 e458999b; a5b377ee
/// renamed it from `reset after`: the delay is when this proxy routes again, not when a
/// provider window resets). The upstream's own wording stays in the message as sent. A
/// cooldown a rejected Anthropic unified quota caused replays the quota headers Anthropic
/// sent with that rejection, as sent (cb70eacf). Unlike Go, nothing is synthesized: no claim, window status or
/// reset Anthropic did not send, and no evidence at all for a per-minute limit, a
/// Cloudflare challenge or a 429 without a rejected window. `Retry-After` stays the
/// local retry time.
fn claude_cooldown(failure: &Failure, signals: &std::collections::BTreeMap<String, String>) -> Response {
    let status = failure.status();
    let retry = failure.retry_after().filter(|s| *s > 0);
    let suffix = retry.map_or(String::new(), |seconds| {
        format!(
            " (retry after {})",
            gojson::duration(std::time::Duration::from_secs(seconds))
        )
    });
    let body = claude_body_with(status, &failure.text(), &suffix);
    let mut res = crate::gateway::respond::json(status, "application/json", body);
    if let Some(seconds) = failure.retry_after() {
        res.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    }
    if retry.is_some() {
        for (name, value) in signals {
            if let (Ok(name), Ok(value)) = (
                axum::http::HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                res.headers_mut().insert(name, value);
            }
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #94 (Go v8.0.67 e458999b, cb70eacf): a Claude route's local cooldown 429 names
    /// its retry time and replays the retained quota headers; with none retained it
    /// carries only `Retry-After`.
    #[tokio::test]
    async fn claude_cooldown_names_its_retry_time_and_retained_evidence() {
        let cooldown = |signals: &[(&str, &str)]| Failure::Cooldown {
            model: "m".into(),
            provider: "claude".into(),
            wait: std::time::Duration::from_millis(89_400),
            cause: Some(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#.into()),
            signals: Box::new(signals.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()),
        };
        let res = claude(&cooldown(&[("Anthropic-Ratelimit-Unified-Status", "rejected")]));
        assert_eq!(res.status(), 429);
        assert_eq!(res.headers()["retry-after"], "90");
        assert_eq!(res.headers()["anthropic-ratelimit-unified-status"], "rejected");
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            String::from_utf8(body.to_vec()).unwrap(),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"All credentials for model m are cooling down via provider claude (last error: rate_limit_error: slow down) (retry after 1m30s)"}}"#
        );
        let res = claude(&cooldown(&[]));
        assert!(
            !res.headers()
                .keys()
                .any(|k| k.as_str().starts_with("anthropic-ratelimit-unified-"))
        );
        // Other routes keep their bodies and carry no Anthropic headers.
        let res = openai(&cooldown(&[("Anthropic-Ratelimit-Unified-Status", "rejected")]));
        assert!(!res.headers().contains_key("anthropic-ratelimit-unified-status"));
    }

    /// #265 (Go a5b377ee): the suffix names the local retry delay and leaves the upstream's
    /// own reset wording as sent; no delay, no suffix. An upstream 429 that reached the
    /// client as is (no local deadline) keeps its message and carries no `Retry-After`.
    #[tokio::test]
    async fn claude_cooldown_labels_the_local_retry_delay_and_keeps_upstream_wording() {
        let read = |res: Response| async move {
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            let v: Value = serde_json::from_slice(&body).unwrap();
            v["error"]["message"].as_str().unwrap().to_owned()
        };
        let upstream = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limit reached. Your quota will reset after 2h."}}"#;
        let cooldown = |wait: std::time::Duration| Failure::Cooldown {
            model: "m".into(),
            provider: "claude".into(),
            wait,
            cause: Some(upstream.into()),
            signals: Box::default(),
        };
        let res = claude(&cooldown(std::time::Duration::from_secs(1024)));
        assert_eq!(res.headers()["retry-after"], "1024");
        let message = read(res).await;
        assert!(
            message.ends_with("Rate limit reached. Your quota will reset after 2h.) (retry after 17m4s)"),
            "{message}"
        );
        assert_eq!(
            message.matches("reset after").count(),
            1,
            "only the upstream's: {message}"
        );
        let message = read(claude(&cooldown(std::time::Duration::ZERO))).await;
        assert!(!message.contains("retry after"), "{message}");

        let mut error = crate::execution::ExecError::local(429, crate::execution::FailureScope::Model, upstream);
        error
            .headers
            .insert(header::RETRY_AFTER, HeaderValue::from_static("7200"));
        let res = claude(&Failure::Exec(error));
        assert_eq!(res.status(), 429);
        assert!(!res.headers().contains_key(header::RETRY_AFTER));
        assert_eq!(read(res).await, "Rate limit reached. Your quota will reset after 2h.");
    }

    // Generated client JSON is a schema contract; member order and escape spelling are not.
    fn assert_json(actual: impl AsRef<str>, expected: impl AsRef<str>) {
        let actual: serde_json::Value = serde_json::from_str(actual.as_ref()).unwrap();
        let expected: serde_json::Value = serde_json::from_str(expected.as_ref()).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn openai_errors_preserve_details_and_status_category() {
        assert_json(
            openai_body(500, "status 500"),
            r#"{"error":{"message":"status 500","type":"server_error","code":"internal_server_error"}}"#,
        );
        assert_json(openai_body(400, " {\"a\":1} "), r#"{"a":1}"#);
        // JSON error details retain their values, including whitespace inside strings.
        for (text, want) in [
            (
                "{\n  \"error\": {\n    \"code\": 500,\n    \"message\": \"Internal error encountered.\",\n    \"status\": \"INTERNAL\"\n  }\n}",
                r#"{"error":{"code":500,"message":"Internal error encountered.","status":"INTERNAL"}}"#,
            ),
            (" [ 1 ,\t2 ]\r\n", "[1,2]"),
            (
                "{\"a b\" : \"x  y\\n <&> \\u2028 \u{2028}\", \"n\" : [ ] }",
                "{\"a b\":\"x  y\\n <&> \\u2028 \u{2028}\",\"n\":[]}",
            ),
            ("{\"q\":\"a\\\" b\" , \"r\" : 1}", r#"{"q":"a\" b","r":1}"#),
            ("\"  spaced  \"", "\"  spaced  \""),
        ] {
            assert_json(openai_body(502, text), want);
        }
        assert_json(
            openai_body(422, "bad <x>"),
            r#"{"error":{"message":"bad \u003cx\u003e","type":"invalid_request_error"}}"#,
        );
        assert_json(
            openai_body(429, ""),
            r#"{"error":{"message":"Too Many Requests","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#,
        );
    }

    #[test]
    fn claude_errors_expose_message_and_status_category() {
        assert_json(
            claude_body(
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
            ),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
        );
        assert_json(
            claude_body(400, r#"{"error":{"code":"bad_thing"}}"#),
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad_thing"}}"#,
        );
        assert_json(
            claude_body(529, r#"{"type":"error","message":"busy"}"#),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
        );
        // A missing upstream detail retains the status context.
        assert_json(
            claude_body(500, "status 500"),
            r#"{"type":"error","error":{"type":"api_error","message":"status 500"}}"#,
        );
        assert_json(
            claude_body(502, "  "),
            r#"{"type":"error","error":{"type":"api_error","message":"Bad Gateway"}}"#,
        );
        assert_json(
            claude_body(408, "stream closed"),
            r#"{"type":"error","error":{"type":"timeout_error","message":"stream closed"}}"#,
        );
    }

    /// v8.0.27 TestClaudeErrorMarks*MissingThreadForClientReplay: the executor's plain
    /// message and Anthropic's own JSON both get the replay marker; nothing else does.
    #[test]
    fn missing_thread_is_marked_for_client_replay() {
        const THREAD: &str = "No thread state was found for the requested previous_message_id. Replay the full conversation with thread create to start a new Thread.";
        let marked = format!(
            r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}","details":{{"error_code":"thread_not_found"}}}}}}"#
        );
        assert_eq!(claude_body(404, THREAD), marked);
        let upstream = format!(r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}"}}}}"#);
        assert_eq!(claude_body(404, &upstream), marked);
        assert_eq!(
            claude_body(404, r#"{"error":{"type":"not_found_error","message":"Not Found"}}"#),
            r#"{"type":"error","error":{"type":"not_found_error","message":"Not Found"}}"#
        );
        assert!(!claude_body(500, THREAD).contains("thread_not_found"));
        // A direct (fast-mode) answer is rewritten on Claude routes only
        // (TestWriteClaudeDirectErrorMarksMissingThreadForClientReplay).
        let direct = |body: &str| {
            let mut error =
                crate::execution::ExecError::local(404, crate::execution::FailureScope::Request, body.to_owned());
            error.direct = true;
            Failure::Exec(error)
        };
        let read = |res: Response| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(axum::body::to_bytes(res.into_body(), usize::MAX))
                .unwrap()
        };
        assert_eq!(read(claude(&direct(&upstream))), marked.as_bytes());
        assert_eq!(read(openai(&direct(&upstream))), upstream.as_bytes());
        assert_eq!(read(claude(&direct("not found"))), "not found".as_bytes());
    }
}
