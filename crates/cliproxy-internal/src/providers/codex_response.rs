//! Codex responses: Go's status and terminal-event error classification
//! (codex_executor_terminal.go, codex_websockets_errors.go), per-event SSE processing,
//! bootstrap buffering, and buffered (non-streaming) assembly.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::execution::{ExecError, ExecStream, FailureScope};
use crate::protocol::rawjson::{self, Kind};
use bytes::Bytes;
use futures_util::StreamExt;
use http::HeaderMap;

use crate::providers::codex_json::{set_raw, set_str};

pub(crate) const INCOMPLETE_MESSAGE: &str =
    "stream error: stream disconnected before completion: stream closed before response.completed";
/// `codexBootstrapMaxBufferedFrames` / `codexBootstrapMaxBufferedBytes`.
pub(crate) const BOOTSTRAP_MAX_FRAMES: usize = 48;
pub(crate) const BOOTSTRAP_MAX_BYTES: usize = 1 << 20;

fn lower(v: &rawjson::Value<'_>) -> String {
    v.str().trim().to_ascii_lowercase()
}

fn text(body: &str, path: &str) -> String {
    rawjson::get(body, path).str().to_owned()
}

/// `isCodexUsageLimitError`.
pub(crate) fn is_usage_limit(body: &str) -> bool {
    ["error.type", "type"].iter().any(|p| {
        rawjson::get(body, p)
            .str()
            .trim()
            .eq_ignore_ascii_case("usage_limit_reached")
    })
}

/// OpenAI's Sign in with ChatGPT usage limit, a 429 whose `error.code` is
/// `subscription_sharing_usage_limit_exceeded`. The documentation says to pause new
/// requests that use the user's ChatGPT plan, and that an app-specific limit can apply
/// (https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery,
/// FP5): every model of the credential, never a reset time (#245).
fn is_plan_usage_limit(status: u16, body: &str) -> bool {
    status == 429
        && rawjson::get(body, "error.code")
            .str()
            .trim()
            .eq_ignore_ascii_case("subscription_sharing_usage_limit_exceeded")
}

/// `isCodexModelCapacityError`.
pub(crate) fn is_capacity(body: &str) -> bool {
    [text(body, "error.message"), text(body, "message"), body.to_owned()]
        .iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .any(|l| {
            !l.is_empty()
                && (l.contains("model is at capacity")
                    || l.contains("model_at_capacity")
                    || l.contains("model_is_at_capacity")
                    || (l.contains("model") && l.contains("at capacity")))
        })
}

/// `codexStatusErrorClassification`, except for two first-party rules (FP2,
/// `crate::providers::codex_terminal`, docs/DIFFERENCES-FROM-GO.md): `context_length_exceeded` is a
/// context-window failure only with 400 (`error.rs:110-112` at 5c3ff1dabf64), and a 5xx
/// is never one, since first-party Codex retries it whatever it says.
pub(crate) fn classification(status: u16, body: &str) -> Option<(&'static str, &'static str)> {
    let mut message = lower(&rawjson::get(body, "error.message"));
    if message.is_empty() {
        message = lower(&rawjson::get(body, "message"));
    }
    let all = body.trim().to_ascii_lowercase();
    let code = lower(&rawjson::get(body, "error.code"));
    let kind = lower(&rawjson::get(body, "error.type"));
    let invalid = kind.is_empty() || kind == "invalid_request_error";
    let coded_elsewhere = code == "context_length_exceeded" && status != 400;
    if status < 500
        && !coded_elsewhere
        && (status == 413
            || code == "context_length_exceeded"
            || code == "context_too_large"
            || (invalid
                && ["context length", "context_length", "maximum context", "too many tokens"]
                    .iter()
                    .any(|s| message.contains(s))))
    {
        return Some(("context_too_large", "invalid_request_error"));
    }
    if all.contains("invalid signature in thinking block") || all.contains("invalid_encrypted_content") {
        return Some(("thinking_signature_invalid", "invalid_request_error"));
    }
    if code == "previous_response_not_found"
        || all.contains("previous_response_not_found")
        || (all.contains("previous_response_id") && all.contains("not found"))
    {
        return Some(("previous_response_not_found", "invalid_request_error"));
    }
    if status == 401
        || kind == "authentication_error"
        || code == "invalid_api_key"
        || all.contains("invalid or expired token")
        || all.contains("refresh_token_reused")
    {
        return Some(("auth_unavailable", "authentication_error"));
    }
    None
}

/// `classifyCodexStatusError`: rewrites recognised failures into an OpenAI error object.
fn classify(status: u16, body: &str) -> String {
    let Some((code, kind)) = classification(status, body) else {
        return body.to_owned();
    };
    let mut message = text(body, "error.message");
    if message.is_empty() {
        message = text(body, "message");
    }
    if message.is_empty() {
        message = body.trim().to_owned();
    }
    if message.is_empty() {
        message = http::StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or_default()
            .to_owned();
    }
    let out = set_str(r#"{"error":{}}"#, "error.message", &message);
    let out = set_str(&out, "error.type", kind);
    set_str(&out, "error.code", code)
}

/// `parseCodexRetryAfter`: only quota exhaustion carries a reset hint.
fn usage_retry_after(status: u16, body: &str, now: SystemTime) -> Option<Duration> {
    if status != 429 || body.is_empty() {
        return None;
    }
    let root = rawjson::parse(body);
    for quota in [root.get("error"), rawjson::parse(body)] {
        if !quota
            .get("type")
            .str()
            .trim()
            .eq_ignore_ascii_case("usage_limit_reached")
        {
            continue;
        }
        let at = quota.get("resets_at").i64();
        if at > 0 {
            let reset = UNIX_EPOCH + Duration::from_secs(at as u64);
            if let Ok(wait) = reset.duration_since(now)
                && !wait.is_zero()
            {
                return Some(wait);
            }
        }
        let secs = quota.get("resets_in_seconds").i64();
        if secs > 0 {
            return Some(Duration::from_secs(secs as u64));
        }
    }
    None
}

/// `clienterror.IsRequestFault`: the caller's request is wrong; no credential can help.
/// First-party Codex readings (`ExecError::sourced`) are applied on top of it
/// ([`with_sourced`]), never inside it.
pub(crate) fn request_fault(status: u16, body: &str) -> bool {
    if status == 402 || status == 429 {
        return false;
    }
    let field = |paths: &[&str]| {
        paths
            .iter()
            .map(|p| rawjson::get(body, p).str().trim().to_ascii_lowercase())
            .collect::<Vec<_>>()
    };
    let valid = rawjson::valid(body.trim());
    let types = if valid {
        field(&["error.type", "type", "response.error.type", "body.error.type"])
    } else {
        Vec::new()
    };
    let codes = if valid {
        field(&["error.code", "code", "response.error.code", "body.error.code"])
    } else {
        Vec::new()
    };
    if status == 401 && types.iter().any(|t| t == "authentication_error") {
        return false;
    }
    if codes
        .iter()
        .any(|c| c == "model_not_found" || c == "model_not_found_error")
    {
        return false;
    }
    const CODES: [&str; 9] = [
        "cyber_policy",
        "context_length_exceeded",
        "message_too_big",
        "string_above_max_length",
        "invalid_prompt",
        "invalid_value",
        "unsupported_value",
        "invalid_request_error",
        "previous_response_not_found",
    ];
    const TYPES: [&str; 4] = [
        "invalid_request",
        "invalid_request_error",
        "bad_request_error",
        "invalid_prompt",
    ];
    if codes.iter().any(|c| CODES.contains(&c.as_str())) || types.iter().any(|t| TYPES.contains(&t.as_str())) {
        return true;
    }
    let l = body.to_ascii_lowercase();
    if l.contains("item with id")
        && l.contains("not found")
        && l.contains("items are not persisted when `store` is set to false")
    {
        return true;
    }
    matches!(status, 400 | 409 | 413 | 422)
}

/// `newCodexStatusErrWithCooling` as an [`ExecError`]: usage-limit exhaustion is
/// credential-wide unless model-level cooling is on; capacity and usage limits are 429.
///
/// A first-party Codex reading of the status and the body as sent (FP2,
/// `crate::providers::codex_terminal`, `x-error-json` included) is carried on the error
/// ([`sourced_status_error`]). It is read first: first-party Codex decides a terminal
/// rejection from its code and status before anything else the body says, so a usage or
/// capacity message does not turn it into a 429 (review finding 1).
///
/// The response's `Retry-After` is the retry advice ([`advised`]).
pub(crate) fn status_error(status: u16, body: &[u8], headers: HeaderMap, model_level_cooling: bool) -> ExecError {
    let raw = String::from_utf8_lossy(body);
    let sourced = crate::providers::codex_terminal::reading(status, &raw, &headers);
    let advice = crate::providers::codex_retry::from_headers(&headers);
    advised(
        sourced_status_error(status, &raw, headers, model_level_cooling, sourced),
        advice,
    )
}

/// `error` with the upstream's retry advice (`crate::providers::codex_retry`, #245) as its
/// retry hint, unless it already has one: a usage limit's own reset (`resets_at`,
/// `resets_in_seconds`) describes when the account's quota recovers and outranks it.
pub(crate) fn advised(mut error: ExecError, advice: Option<Duration>) -> ExecError {
    if error.retry_after.is_none() {
        error.retry_after = advice;
    }
    error
}

/// The error for `status` and body `raw` with the first-party reading `sourced`. A
/// terminal rejection keeps its own status and the body as sent: Go's usage, capacity and
/// context rewrites belong to failures first-party Codex reads otherwise. Any other
/// failure takes Go's classification ([`go_status_error`]), then the reading.
fn sourced_status_error(
    status: u16,
    raw: &str,
    headers: HeaderMap,
    model_level_cooling: bool,
    sourced: Option<crate::execution::SourcedFault>,
) -> ExecError {
    let error = if sourced == Some(crate::execution::SourcedFault::RequestTerminal) {
        status_error_raw(status, raw, headers, model_level_cooling)
    } else {
        go_status_error(status, raw, headers, model_level_cooling)
    };
    with_sourced(error, sourced)
}

/// [`status_error`] by Go's rules alone, for a failure first-party Codex reads without
/// a status: an in-stream event ([`terminal_failure`]).
fn go_status_error(status: u16, raw: &str, headers: HeaderMap, model_level_cooling: bool) -> ExecError {
    // A first-party context-window failure is read from its code first (FP2).
    let limited =
        (is_usage_limit(raw) || is_capacity(raw)) && !crate::providers::codex_terminal::context_window(status, raw);
    let code = if limited { 429 } else { status };
    let classified = classify(code, raw);
    status_error_raw(code, &classified, headers, model_level_cooling)
}

/// `error` with the first-party reading `sourced` (FP2): a terminal rejection is a
/// request fault, and a retryable one is no request fault whatever Go's rules made of its
/// code, so its status decides its scope again. The scheduler reads `sourced` too
/// (`crate::runtime::classify`), so both agree.
pub(crate) fn with_sourced(mut error: ExecError, sourced: Option<crate::execution::SourcedFault>) -> ExecError {
    use crate::execution::SourcedFault;
    match sourced {
        Some(SourcedFault::RequestTerminal) => error.scope = FailureScope::Request,
        Some(SourcedFault::Retryable) if error.scope == FailureScope::Request => {
            error.scope = match error.status {
                429 | 404 => FailureScope::Model,
                _ => FailureScope::Credential,
            };
        }
        Some(SourcedFault::Retryable) | None => {}
    }
    error.sourced = sourced;
    error
}

/// A plain `statusErr{code, msg}` with Go's retry hint and credential scope.
pub(crate) fn status_error_raw(code: u16, message: &str, headers: HeaderMap, model_level_cooling: bool) -> ExecError {
    let retry_after = usage_retry_after(code, message, SystemTime::now());
    let scope = if (is_usage_limit(message) && !model_level_cooling) || is_plan_usage_limit(code, message) {
        FailureScope::Credential
    } else if request_fault(code, message) {
        FailureScope::Request
    } else {
        match code {
            429 | 404 => FailureScope::Model,
            _ => FailureScope::Credential,
        }
    };
    let message = if message.is_empty() {
        format!("status {code}")
    } else {
        message.to_owned()
    };
    ExecError {
        status: code,
        scope,
        body: Bytes::from(message),
        headers: Box::new(headers),
        retry_after,
        direct: false,
        delivered_status: None,
        delivery: crate::execution::Delivery::Classified,
        addon: None,
        diagnostic: None,
        sourced: None,
        renewal_rejection: None,
    }
}

/// Request-scoped stream failures (`codexIncompleteStreamError` and friends).
pub(crate) fn request_scoped(status: u16, message: &str) -> ExecError {
    ExecError::local(status, FailureScope::Request, message)
}

fn error_body(event: &str, path: &str) -> Option<String> {
    let found = rawjson::get(event, path);
    if !found.exists() {
        return None;
    }
    let mut body = String::from(r#"{"error":{}}"#);
    if matches!(found.kind(), Kind::Object | Kind::Array) {
        body = set_raw(&body, "error", found.json());
    } else if !found.str().trim().is_empty() {
        body = set_str(&body, "error.message", found.str().trim());
    }
    let missing = |b: &str| rawjson::get(b, "error.message").str().trim().is_empty();
    if missing(&body) {
        let m = text(event, "response.error.message");
        if !m.trim().is_empty() {
            body = set_str(&body, "error.message", m.trim());
        }
    }
    for fallback in ["error.code", "error.type"] {
        if missing(&body) {
            let v = text(&body, fallback);
            if !v.trim().is_empty() {
                body = set_str(&body, "error.message", v.trim());
            }
        }
    }
    Some(body)
}

fn top_level_error_body(event: &str) -> Option<String> {
    let get = |p: &str| text(event, p).trim().to_owned();
    let (message, code, kind, param) = (get("message"), get("code"), get("error_type"), get("param"));
    if message.is_empty() && code.is_empty() && kind.is_empty() && param.is_empty() {
        return None;
    }
    let mut body = String::from(r#"{"error":{}}"#);
    for (key, value) in [
        ("error.message", &message),
        ("error.code", &code),
        ("error.type", &kind),
        ("error.param", &param),
    ] {
        if !value.is_empty() {
            body = set_str(&body, key, value);
        }
    }
    if message.is_empty() {
        if !code.is_empty() {
            body = set_str(&body, "error.message", &code);
        } else if !kind.is_empty() {
            body = set_str(&body, "error.message", &kind);
        }
    }
    Some(body)
}

/// `codexTerminalFailureBody`: the error object of an `error` or `response.failed` event.
pub(crate) fn terminal_failure_body(event: &str) -> Option<String> {
    let body = match rawjson::get(event, "type").str() {
        "error" => error_body(event, "error").or_else(|| top_level_error_body(event)),
        "response.failed" => error_body(event, "response.error").or_else(|| error_body(event, "error")),
        _ => return None,
    };
    let mut body = body
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| r#"{"error":{"message":"upstream stream failed without error details"}}"#.into());
    let seq = rawjson::get(event, "sequence_number");
    if seq.exists() {
        body = set_raw(&body, "sequence_number", &seq.i64().to_string());
    }
    Some(body)
}

fn context_length(body: &str) -> bool {
    let code = lower(&rawjson::get(body, "error.code"));
    let message = lower(&rawjson::get(body, "error.message"));
    code == "context_length_exceeded"
        || code == "context_too_large"
        || ["context window", "context length", "too many tokens"]
            .iter()
            .any(|s| message.contains(s))
}

/// `codexTerminalFailureStatus`.
fn terminal_status(body: &str) -> u16 {
    for path in ["error.status_code", "error.status"] {
        let status = rawjson::get(body, path).i64();
        if (400..=599).contains(&status) {
            return status as u16;
        }
    }
    let kind = lower(&rawjson::get(body, "error.type"));
    let code = lower(&rawjson::get(body, "error.code"));
    match () {
        _ if code == "cyber_policy" => 400,
        _ if kind == "not_found_error" || code == "not_found" || code == "model_not_found" => 404,
        _ if kind == "authentication_error" || code == "invalid_api_key" || code == "unauthorized" => 401,
        _ if kind == "permission_error" || code == "forbidden" || code == "permission_denied" => 403,
        _ if kind == "rate_limit_error" || code == "rate_limit_exceeded" => 429,
        _ if kind == "invalid_request_error" || kind == "bad_request_error" => 400,
        _ => 502,
    }
}

/// `codexTerminalFailureErrWithCooling`: an in-stream failure event as an error, with the
/// body it was built from.
///
/// A first-party terminal request rejection (`crate::providers::codex_terminal`, read with no outer
/// status: `sse/responses.rs:379-383` and `sse/responses_error.rs:32` at 5c3ff1dabf64)
/// takes the status first-party Codex pairs its code with
/// (`crate::providers::codex_terminal::stream_status`), whatever status the error object itself
/// names, and is a request fault: the request stops on this account (FP2).
///
/// `event` is read as given: as written, or a view a caller took. The routes classify an
/// upstream event with [`received_failure`]; this reading also serves the account-safety
/// readings (`codex_ws::account_reading`), which read a frame as written and as viewed.
pub(crate) fn terminal_failure(event: &str, model_level_cooling: bool) -> Option<(ExecError, String)> {
    let body = terminal_failure_body(event)?;
    let rejection = crate::providers::codex_terminal::stream_rejection_status(&body);
    failure(body, rejection, model_level_cooling)
}

/// [`terminal_failure`] of an upstream event as received, the reading every route
/// classifies with. Go's classification reads the event as the pinned reader decodes it
/// ([`failure_view`]), with Go's fallback error locations. FP2 reads its terminal codes
/// only where first-party Codex does (`crate::providers::codex_terminal::event_rejection_status`):
/// an `error` event's `error`, a `response.failed`'s `response.error`, from the logical
/// value before the positional `Error` projection (`crate::providers::codex_event::logical_view`;
/// `sse/responses.rs:379-383`, `sse/responses_error.rs:26-34` at 5c3ff1dabf64; third and
/// fourth review findings).
///
/// Only an event the pinned client decodes gets a first-party reading
/// (`crate::providers::codex_event::decode`, `sse/responses.rs:630-640` at 5c3ff1dabf64): one it skips
/// keeps Go's classification alone, with no sourced reading (seventh review finding 3).
/// The native routes decode first; the translated routes reach this with any event.
///
/// `event` is the event as received, untrimmed: first-party parses it as it is, which
/// admits JSON whitespace around it and nothing else, so an event led by U+00A0 is no
/// event there (eighth review finding 1). Go's classification reads it trimmed, as Go's
/// `strings.TrimSpace` does.
pub(crate) fn received_failure(event: &str, model_level_cooling: bool) -> Option<(ExecError, String)> {
    let body = terminal_failure_body(&failure_view(event.trim()))?;
    let Some(decoded) = crate::providers::codex_event::decode(event) else {
        let status = go_failure_status_of(&body);
        return Some((
            sourced_status_error(status, &body, HeaderMap::new(), model_level_cooling, None),
            body,
        ));
    };
    let logical = crate::providers::codex_event::logical_view(crate::providers::codex_event::json_trim(event));
    let rejection = crate::providers::codex_terminal::event_rejection_status(&logical);
    // A `response.failed` advises in `response.error.headers`; an `error` event never
    // (`crate::providers::codex_retry`, #245).
    let advice = match (decoded.kind.as_ref(), decoded.response) {
        ("response.failed", Some(response)) => crate::providers::codex_retry::failed(response),
        _ => None,
    };
    failure(body, rejection, model_level_cooling).map(|(error, body)| (advised(error, advice), body))
}

/// Whether a failure classified as `error`, with failure body `body`, is a bootstrap
/// overload another credential may serve: Go's reading ([`is_overload`]), unless the
/// failure is a first-party terminal rejection (FP2, review finding 1).
pub(crate) fn failure_overload(error: &ExecError, body: &str) -> bool {
    error.sourced != Some(crate::execution::SourcedFault::RequestTerminal) && is_overload(body)
}

/// The status Go v8.0.35 classifies the failure event `event` with
/// (`codexTerminalFailureErrWithCooling`, read as written: the first of a repeated key),
/// for the account-safety reading alone (`codex_ws::account_reading`, #6). FP2 classifies
/// a first-party rejection with its own status ([`terminal_failure`]), but a frame Go reads
/// as an account failure (an inner 403, a usage limit) can still name the pooled account,
/// so it stays withheld whatever FP2 decides (re-review finding 1).
pub(crate) fn go_failure_status(event: &str) -> Option<u16> {
    let body = terminal_failure_body(event)?;
    Some(if is_usage_limit(&body) || is_capacity(&body) {
        429
    } else {
        go_failure_status_of(&body)
    })
}

/// The status Go classifies an in-stream failure body with before its usage-limit and
/// capacity reclassification (`codexTerminalFailureStatus` and its stream-handled 400).
fn go_failure_status_of(body: &str) -> u16 {
    let stream_handled = context_length(body)
        || is_usage_limit(body)
        || is_capacity(body)
        || classification(400, body).is_some_and(|(code, _)| code == "thinking_signature_invalid");
    if stream_handled { 400 } else { terminal_status(body) }
}

/// The status FP2 pairs with a first-party rejection in `event` read as written (the first
/// of a repeated key), for the account-safety reading alone (`codex_ws::account_reading`,
/// #6): [`terminal_failure`] reads the pinned view, and safety also takes the other
/// readings a client could give the frame.
pub(crate) fn written_rejection_status(event: &str) -> Option<u16> {
    terminal_failure_body(event).and_then(|body| crate::providers::codex_terminal::stream_rejection_status(&body))
}

/// The error for the failure body `body`, with the status FP2 pairs with a first-party
/// terminal rejection (`rejection`), when there is one. A failure Go's reading names a
/// first-party code for but first-party Codex does not read as one (an accepted positional
/// array its struct decode reaches, or a Go fallback location) reaches first-party's
/// retryable branches (`ApiError::Retryable` or `ApiError::Stream`,
/// `sse/responses_error.rs:35-44`, `100-103`): `Retryable`, with Go's status.
fn failure(body: String, rejection: Option<u16>, model_level_cooling: bool) -> Option<(ExecError, String)> {
    use crate::execution::SourcedFault;
    let (sourced, status) = match rejection {
        Some(status) => (Some(SourcedFault::RequestTerminal), status),
        None => {
            let projected = crate::providers::codex_terminal::stream_rejection_status(&body).is_some();
            (
                projected.then_some(SourcedFault::Retryable),
                go_failure_status_of(&body),
            )
        }
    };
    Some((
        sourced_status_error(status, &body, HeaderMap::new(), model_level_cooling, sourced),
        body,
    ))
}

/// The reading a failure event `payload` is classified from, on every route, as the
/// pinned reader decodes it (`crate::providers::codex_event::classification_view`: the last of a
/// repeated key, private values resolved; FP2, re-review finding 3). Only a payload that
/// can be a failure event pays for the view: one that names `error` or `failed`, or holds
/// an escape that could spell either.
fn failure_view(payload: &str) -> std::borrow::Cow<'_, str> {
    if ["error", "failed", "\\u"].iter().any(|s| payload.contains(s)) {
        crate::providers::codex_event::classification_view(payload)
    } else {
        std::borrow::Cow::Borrowed(payload)
    }
}

/// `isCodexOverloadBootstrapFailure`: transient capacity rejections another credential may serve.
/// `body` is an in-stream failure's error body ([`terminal_failure`]); a first-party
/// context-window failure is never one, whatever its message says (FP2). The routes ask
/// [`failure_overload`], which also excludes a first-party terminal rejection.
pub(crate) fn is_overload(body: &str) -> bool {
    if crate::providers::codex_terminal::context_window(400, body) {
        return false;
    }
    if is_capacity(body) {
        return true;
    }
    let kind = lower(&rawjson::get(body, "error.type"));
    let code = lower(&rawjson::get(body, "error.code"));
    let mut message = lower(&rawjson::get(body, "error.message"));
    if message.is_empty() {
        message = lower(&rawjson::get(body, "message"));
    }
    kind == "service_unavailable_error"
        || code == "server_is_overloaded"
        || kind == "rate_limit_error"
        || code == "rate_limit_exceeded"
        || ((kind == "server_error" || code == "server_error") && message.contains("you can retry your request"))
}

/// `newCodexBootstrapOverloadErr`: the 503 the upstream refused to put on the wire. It
/// keeps the in-stream failure's retry hint (`failed`), the upstream's advice for the
/// overload (#245).
pub(crate) fn bootstrap_overload(body: &str, failed: &ExecError) -> ExecError {
    advised(
        status_error(503, body.as_bytes(), HeaderMap::new(), false),
        failed.retry_after,
    )
}

/// The failure for a `response.incomplete` that the translated route's clients cannot
/// read as a stop (`docs/codex/CONTRACT.md` "Translated route", Responses). Claude
/// Messages and Chat Completions each have a stop for `max_output_tokens` (`max_tokens`,
/// `length`) and `content_filter` (`refusal`, `content_filter`), which the response
/// translators set. Neither has one for any other reason: `interrupted`, which the
/// pinned client reads as a turn that did not end, or a reason it reads as a terminal
/// `ResponseIncomplete`, `unknown` when missing or not a string
/// (`codex-api/src/sse/responses.rs:451-506` at 44ccf394573c). Such a response fails with
/// a request-scoped 502 that names the reason, whatever output came before, instead of
/// reaching the client as a normal stop or a complete call.
///
/// A response that `called` a tool (an earlier event carried a call item) or whose
/// output carries one fails whatever its reason: a Claude client reads a call as a
/// `tool_use` stop, ahead of `max_tokens` or `refusal`, and a buffered one gets `{}` for
/// arguments that were cut off.
///
/// Only the translated route ([`Processor`]) applies it. Native HTTP and WebSocket routes
/// deliver every `response.incomplete` as sent (#25).
pub(crate) fn untranslatable_incomplete(payload: &str, called: bool) -> Option<ExecError> {
    if rawjson::get(payload, "type").str() != "response.incomplete" {
        return None;
    }
    let reason = rawjson::get(payload, "response.incomplete_details.reason");
    let reason = match reason.kind() {
        Kind::String if !reason.str().is_empty() => reason.str(),
        _ => "unknown",
    };
    let calls = || {
        let output = rawjson::get(payload, "response.output");
        output.kind() == Kind::Array && output.items().iter().any(|item| is_call(item.get("type").str()))
    };
    if matches!(reason, "max_output_tokens" | "content_filter") && !called && !calls() {
        return None;
    }
    Some(request_scoped(502, &format!("upstream response incomplete: {reason}")))
}

/// Whether an output item of `kind` is a call of a client tool, which the translated
/// route's clients read as a tool call.
fn is_call(kind: &str) -> bool {
    matches!(kind, "function_call" | "custom_tool_call")
}

/// Whether `payload` is an output-item event that carries a call ([`is_call`]).
fn carries_call(payload: &str) -> bool {
    matches!(
        rawjson::get(payload, "type").str(),
        "response.output_item.added" | "response.output_item.done"
    ) && is_call(rawjson::get(payload, "item.type").str())
}

/// `isCodexBootstrapBufferableEvent`: frames that show the client nothing yet.
///
/// `response.metadata` is notification metadata, not output: the pinned first-party
/// reader takes headers, turn state, moderation, guardian and safety-buffering notices
/// from it and reports no response content (`sse/responses.rs:213-290` and 545 at
/// 44ccf394573c). It is held like `codex.response.metadata`, so an explicit overload after
/// it still fails over and a failed attempt's metadata never reaches the client; a
/// serving attempt releases the held frames unchanged and in order (N1 #111 W3; Go
/// v8.0.67 `9e79552f` holds it too).
pub(crate) fn bufferable(payload: &str) -> bool {
    if payload.trim().is_empty() {
        return true;
    }
    let empty_list = |list: rawjson::Value<'_>| {
        list.items().iter().all(|entry| match entry.get("type").str() {
            "output_text" | "summary_text" | "text" | "reasoning_text" => entry.get("text").str().is_empty(),
            "refusal" => entry.get("refusal").str().is_empty(),
            _ => false,
        })
    };
    let empty_part = |payload: &str| {
        let part = rawjson::get(payload, "part");
        match part.get("type").str() {
            "output_text" | "summary_text" | "text" | "reasoning_text" => part.get("text").str().is_empty(),
            "refusal" => part.get("refusal").str().is_empty(),
            _ => false,
        }
    };
    match rawjson::get(payload, "type").str() {
        "response.created"
        | "response.in_progress"
        | "codex.rate_limits"
        | "codex.response.metadata"
        | "response.metadata"
        | "keepalive" => true,
        "response.output_item.added" => {
            let item = rawjson::get(payload, "item");
            match item.get("type").str() {
                "message" => empty_list(item.get("content")),
                "reasoning" => {
                    item.get("encrypted_content").str().is_empty()
                        && empty_list(item.get("summary"))
                        && empty_list(item.get("content"))
                }
                "function_call" => item.get("arguments").str().is_empty(),
                "custom_tool_call" => item.get("input").str().is_empty(),
                _ => false,
            }
        }
        "response.content_part.added" | "response.reasoning_summary_part.added" => empty_part(payload),
        _ => false,
    }
}

/// `normalizeCodexWebsocketCompletion`: `response.done` is reported as `response.completed`.
pub(crate) fn normalize_completion(payload: String) -> String {
    if rawjson::get(&payload, "type").str().trim() == "response.done" {
        set_str(&payload, "type", "response.completed")
    } else {
        payload
    }
}

/// Go `http.StatusText` (where the `http` crate's reason phrases differ).
pub(crate) fn go_status_text(status: u16) -> &'static str {
    match status {
        103 => "Early Hints",
        413 => "Request Entity Too Large",
        414 => "Request URI Too Long",
        416 => "Requested Range Not Satisfiable",
        418 => "I'm a teapot",
        422 => "Unprocessable Entity",
        425 => "Too Early",
        s => http::StatusCode::from_u16(s)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or_default(),
    }
}

/// Output items seen in `response.output_item.done`, used to patch an empty
/// `response.completed.response.output` (`collectCodexOutputItemDone`,
/// `patchCodexCompletedOutput`).
#[derive(Default)]
pub(crate) struct OutputItems {
    by_index: BTreeMap<i64, String>,
    fallback: Vec<String>,
}

impl OutputItems {
    pub fn len(&self) -> usize {
        self.by_index.len() + self.fallback.len()
    }

    pub fn collect(&mut self, payload: &str) {
        let item = rawjson::get(payload, "item");
        if !matches!(item.kind(), Kind::Object | Kind::Array) {
            return;
        }
        let index = rawjson::get(payload, "output_index");
        if index.exists() {
            self.by_index.insert(index.i64(), item.json().to_owned());
        } else {
            self.fallback.push(item.json().to_owned());
        }
    }

    pub fn patch(&self, payload: String) -> String {
        let output = rawjson::get(&payload, "response.output");
        let outputs = output.items();
        if output.kind() == Kind::Array && !outputs.is_empty() {
            // hydrateCodexCompletedOutputItemIDs: fill missing ids from done items.
            let mut patched = payload.clone();
            for (i, item) in outputs.iter().enumerate() {
                let id = item.get("id");
                let has_id = id.exists()
                    && id.kind() != Kind::Null
                    && (id.kind() != Kind::String || !id.str().trim().is_empty());
                if has_id {
                    continue;
                }
                let Some(done) = self.by_index.get(&(i as i64)) else {
                    continue;
                };
                let done_id = rawjson::get(done, "id");
                if done_id.kind() == Kind::String && !done_id.str().trim().is_empty() {
                    patched = set_raw(&patched, &format!("response.output.{i}.id"), done_id.json());
                }
            }
            return patched;
        }
        if self.len() == 0 {
            return payload;
        }
        let items: Vec<&str> = self
            .by_index
            .values()
            .chain(self.fallback.iter())
            .map(String::as_str)
            .collect();
        set_raw(&payload, "response.output", &format!("[{}]", items.join(",")))
    }
}

/// Go's 50 MB scanner line limit on the streaming path.
const SCANNER_MAX_LINE: usize = 52_428_800;

/// Processed lines as one SSE frame; `None` for no lines.
fn framed(lines: &[String]) -> Option<Bytes> {
    if lines.is_empty() {
        return None;
    }
    let mut out = lines.join("\n");
    out.push_str("\n\n");
    Some(Bytes::from(out))
}

/// What one upstream event, or the end of the upstream body, means for the stream.
pub(crate) enum Step {
    /// Forward this (normalised) event.
    Event(Bytes),
    /// Forward this event; it ends the response.
    Terminal(Bytes),
    /// The upstream rejected or broke the response; nothing more is forwarded after
    /// `before`, the event's lines that preceded the failure (Go sends each line as read).
    Fail {
        error: ExecError,
        body: Option<String>,
        before: Option<Bytes>,
    },
}

/// Per-response SSE processing shared by streaming and buffered paths.
pub(crate) struct Processor {
    items: OutputItems,
    preserve_native: bool,
    model_level_cooling: bool,
    /// Whether an output-item event carried a call ([`untranslatable_incomplete`]).
    called: bool,
    /// The last completed payload (response.completed/incomplete), for buffered callers.
    pub completed: Option<String>,
    /// Usage records see every upstream payload in Codex format (`observeCodexTokenEvent`).
    usage: crate::execution::UsageSink,
    /// The attempt's wire capture: every scanned line and each stream failure.
    wire: crate::providers::codex_capture::Wire,
    /// Joins an event's data split across `data:` lines (`CodexSSEScanner`, 50 MB lines).
    sse: crate::providers::codex_sse::DataLines,
}

impl Processor {
    pub fn new(preserve_native: bool, model_level_cooling: bool) -> Self {
        Self {
            items: OutputItems::default(),
            preserve_native,
            model_level_cooling,
            called: false,
            completed: None,
            usage: Default::default(),
            wire: Default::default(),
            sse: crate::providers::codex_sse::DataLines::new(SCANNER_MAX_LINE),
        }
    }

    /// Records every scanned line and each stream failure (Go `AppendAPIResponseChunk`
    /// and `RecordAPIResponseError` in the stream loops).
    pub fn capturing(mut self, wire: crate::providers::codex_capture::Wire) -> Self {
        self.wire = wire;
        self
    }

    /// `RecordAPIResponseError` for a failure the stream reports.
    fn record(&self, error: &ExecError) {
        self.wire.exec_error(error);
    }

    /// Reports each upstream payload to the attempt's usage record.
    // ponytail: Go also publishes `response.tool_usage.image_gen` as a second record under
    // the request's image_generation tool model (`publishCodexImageToolUsage`, default
    // gpt-image-2); `UsageSink` has no per-model record yet (a Server contract change).
    pub fn reporting(mut self, usage: crate::execution::UsageSink) -> Self {
        self.usage = usage;
        self
    }

    /// One framed SSE event in. Go scans lines: `data:` payloads are trimmed and
    /// re-prefixed with `data: `, other lines pass through, CR is dropped.
    pub fn event(&mut self, event: &[u8]) -> Step {
        self.event_with(event, None)
    }

    fn event_with(&mut self, event: &[u8], gate: Option<&mut Gate>) -> Step {
        let step = self.event_step(event, gate);
        if let Step::Fail { error, .. } = &step {
            self.record(error);
        }
        step
    }

    /// Processes `event` line by line, in Go's order. While `gate` holds the stream, each
    /// delivered line spends its budgets before the next is read, and the gate releases
    /// at the line that passes them; the rest of the event is processed as streamed.
    fn event_step(&mut self, event: &[u8], mut gate: Option<&mut Gate>) -> Step {
        let mut lines = Vec::new();
        let mut terminal = false;
        let mut physical = event.split(|b| *b == b'\n');
        let mut scanned = Vec::new();
        let mut read_all = false;
        'read: while !read_all {
            match physical.next() {
                Some(raw) => {
                    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
                    // Go records each physical line as read, and none after a terminal.
                    self.wire.chunk(raw);
                    self.sse.push(raw, &mut scanned);
                    let held = self.sse.holding();
                    if held.0 > 0 && raw.starts_with(b"data:") {
                        // Go's budget check inside the scanner, on a data line it holds.
                        if let Some(gate) = gate.as_deref_mut() {
                            gate.assembling(held);
                        }
                    }
                }
                None => {
                    self.sse.finish(&mut scanned);
                    read_all = true;
                }
            }
            let held = self.sse.holding();
            for item in scanned.drain(..) {
                let line = String::from_utf8_lossy(&item.line);
                let line = line.as_ref();
                if line.is_empty() {
                    continue;
                }
                let before = lines.len();
                let handshake = if let Some(data) = line.strip_prefix("data:") {
                    let payload = data.trim();
                    if self.usage.enabled() {
                        self.usage
                            .response_line(crate::format::Format::Codex, payload.as_bytes());
                    }
                    // As received: the first-party gate admits JSON whitespace only.
                    if let Some((error, body)) = received_failure(data, self.model_level_cooling) {
                        return Step::Fail {
                            error,
                            body: Some(body),
                            before: framed(&lines),
                        };
                    }
                    self.called |= carries_call(payload);
                    if let Some(error) = untranslatable_incomplete(payload, self.called) {
                        return Step::Fail {
                            error,
                            body: None,
                            before: framed(&lines),
                        };
                    }
                    let handshake = bufferable(payload);
                    let mut payload = payload.to_owned();
                    match rawjson::get(&payload, "type").str() {
                        "response.output_item.done" => self.items.collect(&payload),
                        "response.completed" | "response.incomplete" | "response.done" => {
                            terminal = true;
                            payload = normalize_completion(payload);
                            if !self.preserve_native {
                                payload = self.items.patch(payload);
                            }
                            self.completed = Some(payload.clone());
                        }
                        _ => {}
                    }
                    lines.push(format!("data: {payload}"));
                    if terminal {
                        break 'read;
                    }
                    handshake
                } else {
                    lines.push(line.to_owned());
                    true
                };
                if let Some(gate) = gate.as_deref_mut() {
                    let translated = lines[before..].iter().map(String::len).sum();
                    gate.line(handshake, held, (item.raw_lines, item.raw_bytes), translated);
                }
            }
        }
        if !terminal && let Some(gate) = gate {
            // The blank line that ends the event (Go delivers it as a line too).
            gate.line(true, (0, 0), (1, 0), 0);
        }
        let out = framed(&lines).unwrap_or_else(|| Bytes::from_static(b"\n\n"));
        if terminal {
            Step::Terminal(out)
        } else {
            Step::Event(out)
        }
    }

    /// Buffered (`Execute`) handling of one event's data payloads: always patches output.
    pub fn buffered(&mut self, event: &[u8]) -> Result<Option<String>, ExecError> {
        // Go scans the whole body with a line limit one past its length.
        let mut sse = crate::providers::codex_sse::DataLines::new(event.len() + 1);
        let mut physical = event.split(|b| *b == b'\n');
        let mut scanned = Vec::new();
        let mut read_all = false;
        while !read_all {
            match physical.next() {
                Some(raw) => sse.push(raw.strip_suffix(b"\r").unwrap_or(raw), &mut scanned),
                None => {
                    sse.finish(&mut scanned);
                    read_all = true;
                }
            }
            for line in scanned.drain(..) {
                let line = String::from_utf8_lossy(&line.line);
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = data.trim();
                if self.usage.enabled() {
                    self.usage
                        .response_line(crate::format::Format::Codex, payload.as_bytes());
                }
                // As received: the first-party gate admits JSON whitespace only.
                if let Some((error, _)) = received_failure(data, self.model_level_cooling) {
                    return Err(error);
                }
                self.called |= carries_call(payload);
                match rawjson::get(payload, "type").str() {
                    "response.output_item.done" => self.items.collect(payload),
                    "response.completed" | "response.incomplete" => {
                        if let Some(error) = untranslatable_incomplete(payload, self.called) {
                            return Err(error);
                        }
                        return Ok(Some(self.items.patch(payload.to_owned())));
                    }
                    _ => {}
                }
            }
        }
        Ok(None)
    }
}

/// Processed upstream steps, in order: events, then at most one [`Step::Terminal`] or
/// [`Step::Fail`], which ends them. The consumer sees how the upstream ended in the step
/// that ends it, before it delivers that step's lines.
pub(crate) type Steps = futures_util::stream::BoxStream<'static, Step>;

/// Upstream events → processed steps. Stops after a terminal event or the first error; a
/// read error ends in that error, and a clean EOF before any terminal event in Go's
/// request-scoped 408.
pub(crate) fn processed(upstream: ExecStream, processor: Processor, emitted: usize) -> Steps {
    struct State {
        upstream: ExecStream,
        processor: Processor,
        emitted: usize,
        done: bool,
    }
    futures_util::stream::unfold(
        State {
            upstream,
            processor,
            emitted,
            done: false,
        },
        |mut st| async move {
            if st.done {
                return None;
            }
            let step = match st.upstream.next().await {
                Some(Ok(event)) => st.processor.event(&event),
                Some(Err(error)) => {
                    // Go records the scan error, then how the stream ended.
                    st.processor.record(&error);
                    st.processor.record(&ended(st.emitted));
                    Step::Fail {
                        error,
                        body: None,
                        before: None,
                    }
                }
                None => {
                    st.done = true;
                    let end = ended(st.emitted);
                    st.processor.record(&end);
                    // Go ends silently when nothing at all was emitted.
                    if st.emitted == 0 {
                        return None;
                    }
                    Step::Fail {
                        error: end,
                        body: None,
                        before: None,
                    }
                }
            };
            match step {
                Step::Event(_) => st.emitted += 1,
                Step::Terminal(_) | Step::Fail { .. } => st.done = true,
            }
            Some((step, st))
        },
    )
    .boxed()
}

/// How a stream that ended without a terminal event is reported: Go's 502 "upstream
/// stream closed before first payload" when nothing was emitted, else the 408.
fn ended(emitted: usize) -> ExecError {
    if emitted == 0 {
        request_scoped(502, "upstream stream closed before first payload")
    } else {
        request_scoped(408, INCOMPLETE_MESSAGE)
    }
}

/// Result of holding back the frames that precede generation.
pub(crate) enum Bootstrap {
    /// Failed before anything was shown: the attempt may fail over.
    Reject(ExecError),
    /// The steps to deliver: the held ones first, then `rest`, the upstream after them.
    /// `rest` is `None` when the upstream already ended: in the last held step (a
    /// terminal event or a failure), or with no event at all.
    Stream { held: VecDeque<Step>, rest: Option<Steps> },
}

/// Go's bootstrap budgets (codex_executor_stream.go): the lines held so far, their raw
/// and translated bytes, and whether the stream has been released.
pub(crate) struct Gate {
    frames: usize,
    bytes: usize,
    timeout: Option<Duration>,
    started: Instant,
    released: bool,
}

impl Gate {
    fn new(timeout: Option<Duration>, started: Instant) -> Self {
        Self {
            frames: 0,
            bytes: 0,
            timeout,
            started,
            released: false,
        }
    }

    fn timed_out(&self) -> bool {
        self.timeout.is_some_and(|t| self.started.elapsed() >= t)
    }

    /// The scanner's budget check while it holds `held` (lines, bytes) of an unfinished
    /// event: the stream is released at the limit itself.
    fn assembling(&mut self, held: (usize, usize)) {
        if !self.released
            && (self.timed_out()
                || self.frames + held.0 >= BOOTSTRAP_MAX_FRAMES
                || self.bytes + held.1 >= BOOTSTRAP_MAX_BYTES)
        {
            self.released = true;
        }
    }

    /// One delivered line read from `raw` (lines, bytes) and `translated` bytes out, with
    /// `held` (lines, bytes) still collected: a handshake within the budgets, which it may
    /// fill exactly, stays held; anything else releases the stream.
    // ponytail: `translated` is the Codex-format line: Go's translator output for a Codex
    // client and for Responses events it leaves alone (it inserts a missing
    // `response.model`); Claude and Chat sizes differ. That matters only when a total
    // straddles 1 MiB. Exact needs client translation inside bootstrap.
    fn line(&mut self, handshake: bool, held: (usize, usize), raw: (usize, usize), translated: usize) {
        if self.released {
            return;
        }
        let frames = self.frames + held.0 + raw.0;
        let bytes = self.bytes + held.1 + raw.1 + translated;
        if handshake && !self.timed_out() && frames <= BOOTSTRAP_MAX_FRAMES && bytes <= BOOTSTRAP_MAX_BYTES {
            self.frames += raw.0;
            self.bytes += raw.1 + translated;
        } else {
            self.released = true;
        }
    }
}

/// Codex stream bootstrap buffering (`codex.stream-bootstrap-buffering`, M5-0025): hold
/// handshake frames (created, rate limits, empty `*.added`, heartbeats) up to 48 frames,
/// 1 MiB and the optional timeout, so an overload/rate-limit rejection smuggled into a 200
/// stream fails over before headers are committed. Lines count as frames, as in Go.
pub(crate) async fn bootstrap(
    mut upstream: ExecStream,
    mut processor: Processor,
    timeout: Option<Duration>,
    started: Instant,
) -> Bootstrap {
    let mut held = VecDeque::new();
    let mut gate = Gate::new(timeout, started);
    loop {
        let event = match upstream.next().await {
            Some(Ok(event)) => event,
            Some(Err(error)) => {
                processor.record(&error);
                return Bootstrap::Reject(error);
            }
            None if held.is_empty() => {
                // "upstream stream closed before first payload": an empty stream.
                processor.record(&ended(0));
                return Bootstrap::Stream { held, rest: None };
            }
            None => {
                let error = request_scoped(408, INCOMPLETE_MESSAGE);
                processor.record(&error);
                return Bootstrap::Reject(error);
            }
        };
        match processor.event_with(&event, Some(&mut gate)) {
            // Once a line has released the stream, the overload is delivered in-stream.
            Step::Fail { error, body, .. }
                if !gate.released
                    && !gate.timed_out()
                    && body.as_deref().is_some_and(|body| failure_overload(&error, body)) =>
            {
                return Bootstrap::Reject(bootstrap_overload(body.as_deref().unwrap_or_default(), &error));
            }
            ended @ (Step::Fail { .. } | Step::Terminal(_)) => {
                held.push_back(ended);
                return Bootstrap::Stream { held, rest: None };
            }
            event @ Step::Event(_) => {
                held.push_back(event);
                if gate.released {
                    let emitted = held.len();
                    let rest = processed(upstream, processor, emitted);
                    return Bootstrap::Stream { held, rest: Some(rest) };
                }
            }
        }
    }
}

#[cfg(test)]
mod incomplete_tests {
    use super::untranslatable_incomplete;

    fn incomplete(details: &str) -> String {
        format!(
            r#"{{"type":"response.incomplete","response":{{"id":"r1","output":[],{details}"usage":{{"output_tokens":0}}}}}}"#
        )
    }

    /// A reason with a client stop translates unless a call was made; every other reason
    /// fails and is named, `unknown` when missing, null, empty or not a string.
    #[test]
    fn only_reasons_with_a_client_stop_translate() {
        for reason in ["content_filter", "max_output_tokens"] {
            let payload = incomplete(&format!(r#""incomplete_details":{{"reason":"{reason}"}},"#));
            assert!(untranslatable_incomplete(&payload, false).is_none(), "{reason}");
            assert!(
                untranslatable_incomplete(&payload, true).is_some(),
                "{reason} after a call"
            );
            let call = payload.replace(
                r#""output":[]"#,
                r#""output":[{"type":"function_call","status":"incomplete","arguments":"{"}]"#,
            );
            assert!(
                untranslatable_incomplete(&call, false).is_some(),
                "{reason} with a call"
            );
        }
        for (details, named) in [
            ("", "unknown"),
            (r#""incomplete_details":null,"#, "unknown"),
            (r#""incomplete_details":{"reason":null},"#, "unknown"),
            (r#""incomplete_details":{"reason":""},"#, "unknown"),
            (r#""incomplete_details":{"reason":7},"#, "unknown"),
            (r#""incomplete_details":{"reason":"interrupted"},"#, "interrupted"),
            (
                r#""incomplete_details":{"reason":"invalid_recipient"},"#,
                "invalid_recipient",
            ),
        ] {
            let error = untranslatable_incomplete(&incomplete(details), false).expect(details);
            assert_eq!(error.status, 502, "{details}");
            assert_eq!(error.scope, crate::execution::FailureScope::Request, "{details}");
            assert!(
                error.body.as_ref() == format!("upstream response incomplete: {named}").as_bytes(),
                "{details}: {}",
                String::from_utf8_lossy(&error.body)
            );
        }
        let completed = r#"{"type":"response.completed","response":{"id":"r1","output":[]}}"#;
        assert!(untranslatable_incomplete(completed, true).is_none());
    }
}

#[cfg(test)]
mod bufferable_tests {
    use super::bufferable;

    /// N1 (#111) W3: notification metadata is held for bootstrap like the other
    /// non-output events; output still releases the window.
    #[test]
    fn response_metadata_is_held_and_output_is_not() {
        for held in [
            r#"{"type":"response.metadata","response_id":"r1","sequence_number":2,"metadata":{"openai_chatgpt_moderation_metadata":{"prompt":{}}}}"#,
            r#"{"type":"response.metadata","headers":{"x-codex-turn-state":"ts"}}"#,
            r#"{"type":"codex.response.metadata"}"#,
            r#"{"type":"response.created","response":{"id":"r1"}}"#,
        ] {
            assert!(bufferable(held), "{held}");
        }
        for released in [
            r#"{"type":"response.output_text.delta","delta":"x"}"#,
            r#"{"type":"response.completed","response":{"id":"r1"}}"#,
            r#"{"type":"response.metadata.unknown"}"#,
        ] {
            assert!(!bufferable(released), "{released}");
        }
    }
}

/// FP2 (#116): first-party Codex terminal rejections at research main
/// `5c3ff1dabf644169f4bd74b215719f381e4fdb3f`, on each surface a Codex failure reaches
/// the executor by: an HTTP status (with `x-error-json`), an in-stream `error` or
/// `response.failed` event with no outer status, and a WebSocket `error` frame read as a
/// wrapped HTTP status, as a notice, or with a status the wrapped struct cannot read. The
/// fixtures are the first-party tests' own payloads (`codex_contract` manifest). Each case
/// keeps the provider's bytes; only the classification is asserted.
#[cfg(test)]
mod first_party_terminal_tests {
    use super::*;
    use crate::execution::SourcedFault;
    use base64::Engine;

    const TERMINAL: Option<SourcedFault> = Some(SourcedFault::RequestTerminal);
    const RETRYABLE: Option<SourcedFault> = Some(SourcedFault::Retryable);

    fn http(status: u16, body: &str, headers: HeaderMap) -> ExecError {
        status_error(status, body.as_bytes(), headers, false)
    }

    fn text(f: &str) -> String {
        String::from_utf8(crate::providers::codex_contract::fixture(f).bytes().to_vec()).unwrap()
    }

    fn frames(f: &str) -> Vec<String> {
        crate::providers::codex_contract::fixture(f)
            .frames()
            .iter()
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect()
    }

    fn x_error_json(json: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let value = base64::engine::general_purpose::STANDARD.encode(json.trim());
        headers.insert("x-error-json", value.parse().unwrap());
        headers
    }

    /// The proxy's reading of one WebSocket frame, as the session reader makes it.
    fn ws(frame: &str) -> Option<ExecError> {
        let event = crate::providers::codex_event::decode(frame);
        match crate::providers::codex_ws::reading(frame, event.as_ref(), false) {
            crate::providers::codex_ws::Reading::Failure { error, .. } => Some(error),
            _ => None,
        }
    }

    /// HTTP: the terminal codes with their first-party status are request faults carried
    /// as `RequestTerminal`, with their bodies as sent; the same bodies on a 503 keep Go's
    /// transient credential failure, `Retryable` when they name a first-party code.
    #[test]
    fn http_rejections_stop_on_the_account_with_their_bytes() {
        let provider = text("http-error-workspace-provider");
        for (status, body, headers) in [
            (
                403,
                r#"{"error":{"code":"inference_hook_denied","message":"m","param":null}}"#.to_owned(),
                HeaderMap::new(),
            ),
            (
                400,
                r#"{"error":{"code":"content_policy_violation","message":"m"}}"#.to_owned(),
                HeaderMap::new(),
            ),
            (
                403,
                r#"{"error":{"code":"access_program_not_enabled"}}"#.to_owned(),
                HeaderMap::new(),
            ),
            (403, text("http-error-workspace-detail"), HeaderMap::new()),
            (403, provider.clone(), HeaderMap::new()),
            (
                403,
                r#"{"detail":{"code":"codex_workspace_access_denied"}}"#.to_owned(),
                HeaderMap::new(),
            ),
            (403, String::new(), x_error_json(&provider)),
        ] {
            let error = http(status, &body, headers.clone());
            assert_eq!((error.status, error.scope), (status, FailureScope::Request), "{body}");
            assert_eq!(error.sourced, TERMINAL, "{body}");
            assert_eq!(error.retry_after, None, "{body}");
            if !body.is_empty() {
                assert_eq!(error.body, body.as_bytes(), "{body}: the provider's body");
            }
            let named = !body.is_empty();
            let error = http(503, &body, headers);
            assert_eq!(
                (error.status, error.scope, error.sourced),
                (503, FailureScope::Credential, if named { RETRYABLE } else { None }),
                "{body}"
            );
        }
        // Controls: a bare 403, another 403 code, and a runtime authentication denial
        // stay Go's credential failures; a 401 never reads the workspace match.
        for (status, body, headers) in [
            (403, String::new(), HeaderMap::new()),
            (
                403,
                r#"{"detail":{"code":"route_rate_limited"}}"#.to_owned(),
                x_error_json(&provider),
            ),
            (
                403,
                r#"{"error":{"code":"runtime_instance_revoked"}}"#.to_owned(),
                HeaderMap::new(),
            ),
        ] {
            let error = http(status, &body, headers);
            assert_eq!(
                (error.scope, error.sourced),
                (FailureScope::Credential, None),
                "{status} {body}"
            );
        }
        // A 401 never reads the workspace match: first-party retries the code there.
        let error = http(401, &text("http-error-workspace-detail"), x_error_json(&provider));
        assert_eq!((error.scope, error.sourced), (FailureScope::Credential, RETRYABLE));
    }

    /// Review finding 1: a terminal code decides before Go's usage and capacity readings
    /// of the message, on HTTP and in-stream. The rejection keeps its first-party status
    /// and body, is no bootstrap overload, and is no 429.
    #[test]
    fn a_capacity_message_does_not_override_a_terminal_code() {
        let capacity = r#"{"error":{"code":"inference_hook_denied","message":"model is at capacity"}}"#;
        let usage = r#"{"error":{"code":"inference_hook_denied","type":"usage_limit_reached","message":"m"}}"#;
        for body in [capacity, usage] {
            let error = http(403, body, HeaderMap::new());
            assert_eq!(
                (error.status, error.scope, error.sourced),
                (403, FailureScope::Request, TERMINAL),
                "{body}"
            );
            assert_eq!(error.body, body.as_bytes(), "{body}: the body as sent");
            assert_eq!(error.retry_after, None, "{body}");
        }
        for event in [
            r#"{"type":"response.failed","response":{"id":"r1","error":{"code":"inference_hook_denied","message":"model is at capacity"}}}"#,
            r#"{"type":"error","error":{"code":"content_policy_violation","message":"Selected model is at capacity."}}"#,
        ] {
            let (error, body) = terminal_failure(event, false).unwrap();
            let want = crate::providers::codex_terminal::stream_rejection_status(&body).unwrap();
            assert_eq!(
                (error.status, error.scope, error.sourced),
                (want, FailureScope::Request, TERMINAL),
                "{event}"
            );
            assert!(!failure_overload(&error, &body), "{event}: no bootstrap failover");
        }
        // Controls: without a terminal code the capacity message is still Go's overload.
        let plain = r#"{"type":"response.failed","response":{"id":"r1","error":{"code":"server_error","message":"model is at capacity"}}}"#;
        let (error, body) = terminal_failure(plain, false).unwrap();
        assert!(failure_overload(&error, &body) && error.status == 429 && error.sourced.is_none());
        let http_plain = http(503, r#"{"error":{"message":"model is at capacity"}}"#, HeaderMap::new());
        assert_eq!((http_plain.status, http_plain.sourced), (429, None));
    }

    /// Review finding 2: a first-party code on a status first-party retries is no request
    /// fault, even with Go's `invalid_request_error` type; on 400 it is terminal.
    #[test]
    fn a_first_party_code_on_a_retried_status_is_no_request_fault() {
        let typed = r#"{"error":{"code":"content_policy_violation","type":"invalid_request_error","message":"m"}}"#;
        for (status, scope) in [(503, FailureScope::Credential), (403, FailureScope::Credential)] {
            let error = http(status, typed, HeaderMap::new());
            assert_eq!(
                (error.status, error.scope, error.sourced),
                (status, scope, RETRYABLE),
                "{status}"
            );
            assert_eq!(error.body, typed.as_bytes(), "{status}");
        }
        let error = http(400, typed, HeaderMap::new());
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, TERMINAL)
        );
        let invalid = r#"{"error":{"code":"invalid_access_program","type":"invalid_request_error"}}"#;
        let error = http(400, invalid, HeaderMap::new());
        assert_eq!(
            (error.scope, error.sourced),
            (FailureScope::Request, TERMINAL),
            "first-party InvalidRequest"
        );
    }

    /// Re-review finding 1: an in-stream rejection that FP2 classifies with 400, but whose
    /// own error names an account status (or a usage limit), stays withheld from a native
    /// client: Go's reading of the frame is still an account failure (#6).
    #[test]
    fn an_inner_account_status_keeps_the_frame_withheld() {
        let frame = r#"{"type":"response.failed","response":{"error":{"code":"content_policy_violation","status":403,"message":"workspace org-private denied"}}}"#;
        let (error, _) = terminal_failure(frame, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, TERMINAL)
        );
        assert_eq!(go_failure_status(frame), Some(403));
        let error = ws(frame).unwrap();
        assert_eq!((error.status, error.sourced), (400, TERMINAL));
        assert!(error.withheld(), "Go's 403 reading withholds it");
        let usage = r#"{"type":"error","error":{"code":"invalid_access_program","type":"usage_limit_reached","message":"plan of acct-x"}}"#;
        assert_eq!(go_failure_status(usage), Some(429));
        assert!(ws(usage).unwrap().withheld(), "{usage}");
        // Control: a 400 rejection that no reading makes an account failure is delivered.
        let plain = r#"{"type":"response.failed","response":{"error":{"code":"content_policy_violation","message":"rejected"}}}"#;
        assert!(!ws(plain).unwrap().withheld());
    }

    /// Re-review finding 2: on 400, a first-party code and the context code are read from
    /// the code before Go's usage-limit and capacity readings of the message, on HTTP and
    /// in-stream; neither becomes a 429 or a bootstrap overload.
    #[test]
    fn a_400_code_decides_before_its_message() {
        let invalid = r#"{"error":{"code":"invalid_access_program","message":"model is at capacity"}}"#;
        let error = http(400, invalid, HeaderMap::new());
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, TERMINAL)
        );
        assert_eq!(error.body, invalid.as_bytes());
        let context = r#"{"error":{"code":"context_length_exceeded","message":"model is at capacity"}}"#;
        let error = http(400, context, HeaderMap::new());
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, None)
        );
        assert_eq!(
            rawjson::get(&String::from_utf8_lossy(&error.body), "error.code").str(),
            "context_too_large",
            "the proxy's context classification stays"
        );
        let event = r#"{"type":"response.failed","response":{"id":"r1","error":{"code":"context_length_exceeded","message":"model is at capacity"}}}"#;
        let (error, body) = terminal_failure(event, false).unwrap();
        assert_eq!((error.status, error.scope), (400, FailureScope::Request));
        assert!(!is_overload(&body), "no bootstrap failover");
    }

    /// Re-review finding 3: a translated route classifies a failure event as the pinned
    /// reader decodes it, so a repeated `response.error` reads as its last occurrence.
    #[test]
    fn translated_failures_read_the_last_repeated_key() {
        let event = r#"{"type":"response.failed","response":{"error":{"code":"server_error"},"error":{"code":"inference_hook_denied"}}}"#;
        let (error, _) = received_failure(event, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (403, FailureScope::Request, TERMINAL)
        );
        let reversed = r#"{"type":"response.failed","response":{"error":{"code":"inference_hook_denied"},"error":{"code":"server_error"}}}"#;
        let (error, _) = received_failure(reversed, false).unwrap();
        assert_eq!(error.sourced, None);
        let delta = r#"{"type":"response.output_text.delta","delta":"hi"}"#;
        assert!(matches!(failure_view(delta), std::borrow::Cow::Borrowed(_)));
    }

    /// Third review finding 2: FP2 reads its terminal codes from the logical error value
    /// before the positional `Error` projection, as `parse_failed_response` does
    /// (`sse/responses_error.rs:32`). An accepted positional `response.error` array names
    /// no code there; its struct decode reaches the default `Retryable` branch
    /// (`responses_error.rs:100-103`), so it is `Retryable` with Go's status. A positional
    /// event whose `response.error` is an object still names its code.
    #[test]
    fn a_positional_error_array_is_no_terminal_rejection() {
        let positional =
            r#"{"type":"response.failed","response":{"error":[null,"content_policy_violation","denied",null,null]}}"#;
        let (error, body) = received_failure(positional, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (502, FailureScope::Credential, RETRYABLE)
        );
        assert_eq!(
            rawjson::get(&body, "error.code").str(),
            "content_policy_violation",
            "Go reads the struct"
        );
        assert_eq!(ws(positional).unwrap().sourced, RETRYABLE);
        let object =
            r#"{"type":"response.failed","response":{"error":{"code":"content_policy_violation","message":"denied"}}}"#;
        let (error, _) = received_failure(object, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, TERMINAL)
        );
        let event = r#"["response.failed",null,null,{"id":"r1","error":{"code":"content_policy_violation","message":"m"}},null,null,null,null,null,null,null,null,null,null]"#;
        let (error, _) = received_failure(event, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, TERMINAL),
            "a positional event"
        );
        // A positional array with a capacity message is still Go's bootstrap overload.
        let capacity = r#"{"type":"response.failed","response":{"error":[null,"inference_hook_denied","model is at capacity",null,null]}}"#;
        let (error, body) = received_failure(capacity, false).unwrap();
        assert!(failure_overload(&error, &body), "first-party retries it");
    }

    /// Fourth review finding 2: a positional wrapped status frame maps to the HTTP error of
    /// its status with the frame as received as its body (`responses_websocket.rs:800-806`),
    /// whose `Value` names no `/error/code`; the decoded struct's headers still count. Go's
    /// classification reads the view.
    #[test]
    fn a_positional_wrapped_frame_reads_its_body_as_received() {
        let positional = r#"["error",403,{"code":"inference_hook_denied","message":"denied"}]"#;
        let error = ws(positional).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (403, FailureScope::Credential, None)
        );
        assert!(error.withheld(), "a 403 is withheld (#6)");
        let object = r#"{"type":"error","status":403,"error":{"code":"inference_hook_denied","message":"denied"}}"#;
        assert_eq!(ws(object).unwrap().sourced, TERMINAL, "the object form names its code");
        let encoded = base64::engine::general_purpose::STANDARD.encode(text("http-error-workspace-provider").trim());
        let headed = format!(r#"["error",403,null,{{"x-error-json":"{encoded}"}}]"#);
        let error = ws(&headed).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (403, FailureScope::Request, TERMINAL),
            "decoded headers count"
        );
    }

    /// Fourth review finding 3: FP2 reads its codes only where first-party Codex does, an
    /// `error` event's `error` and a `response.failed`'s `response.error`
    /// (`sse/responses_error.rs:26-44`). A code only Go's fallback locations name reaches
    /// first-party's retryable `Stream` error: `Retryable`, with Go's status.
    #[test]
    fn go_fallback_locations_are_no_first_party_evidence() {
        let top = r#"{"type":"response.failed","response":{"id":"r1"},"error":{"code":"content_policy_violation"}}"#;
        let (error, body) = received_failure(top, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (502, FailureScope::Credential, RETRYABLE)
        );
        assert_eq!(
            rawjson::get(&body, "error.code").str(),
            "content_policy_violation",
            "Go's fallback body"
        );
        let bare = r#"{"type":"error","code":"inference_hook_denied","message":"m"}"#;
        let (error, _) = received_failure(bare, false).unwrap();
        assert_eq!((error.sourced, error.scope), (RETRYABLE, FailureScope::Credential));
        let nested = r#"{"type":"response.failed","response":{"id":"r1","error":{"code":"content_policy_violation"}}}"#;
        assert_eq!(received_failure(nested, false).unwrap().0.sourced, TERMINAL);
    }

    /// Seventh review finding 2: a wrapped frame with a retryable code is
    /// `ApiError::Retryable` in first-party before any status mapping
    /// (`responses_websocket.rs:776-792`), so FP2 reads nothing from it; Go's
    /// classification stays (a connection limit retries at once).
    #[test]
    fn a_wrapped_retryable_code_precedes_the_status_reading() {
        let limit = r#"{"type":"error","status":403,"error":{"code":"websocket_connection_limit_reached"},"detail":{"code":"invalid_workspace_selected"}}"#;
        let error = ws(limit).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (403, FailureScope::Credential, None)
        );
        assert_eq!(error.retry_after, Some(Duration::ZERO));
        let previous = r#"{"type":"error","status":403,"error":{"code":"previous_response_not_found","message":"m"},"detail":{"code":"codex_workspace_access_denied"}}"#;
        assert_eq!(ws(previous).unwrap().sourced, None);
        // Control: without the retryable code the workspace detail is terminal.
        let workspace = r#"{"type":"error","status":403,"detail":{"code":"invalid_workspace_selected"}}"#;
        assert_eq!(ws(workspace).unwrap().sourced, TERMINAL);
    }

    /// Seventh review finding 3: an event the pinned client does not decode (here a
    /// numeric `item_id`) is skipped by first-party before any terminal code is read, so a
    /// translated route keeps Go's classification alone for it.
    #[test]
    fn an_undecodable_event_gets_no_first_party_reading() {
        let event =
            r#"{"type":"response.failed","item_id":42,"response":{"error":{"code":"content_policy_violation"}}}"#;
        assert!(crate::providers::codex_event::decode(event).is_none());
        let (error, _) = received_failure(event, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (502, FailureScope::Credential, None)
        );
        let decoded =
            r#"{"type":"response.failed","item_id":"i","response":{"error":{"code":"content_policy_violation"}}}"#;
        assert_eq!(received_failure(decoded, false).unwrap().0.sourced, TERMINAL);
    }

    /// Eighth review finding 1: the first-party gate reads an event or frame as received,
    /// where only JSON whitespace may surround it; one led by U+00A0 is no event there and
    /// gets no first-party reading, though Go still reads it trimmed.
    #[test]
    fn only_json_whitespace_admits_an_event_to_the_first_party_reading() {
        let event = r#"{"type":"response.failed","response":{"error":{"code":"content_policy_violation"}}}"#;
        let (error, _) = received_failure(&format!("\u{a0}{event}"), false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (502, FailureScope::Credential, None)
        );
        let (error, _) = received_failure(&format!(" \t{event}\n"), false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, TERMINAL)
        );
        let frame = r#"{"type":"error","status":403,"error":{"code":"inference_hook_denied","message":"denied"}}"#;
        let error = ws(&format!("\u{a0}{frame}")).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (403, FailureScope::Credential, None)
        );
        assert!(error.withheld(), "a 403 stays withheld (#6)");
        let error = ws(&format!("\n{frame} ")).unwrap();
        assert_eq!((error.status, error.sourced), (403, TERMINAL));
        let stream = r#"{"type":"error","error":{"code":"inference_hook_denied"}}"#;
        assert!(
            ws(&format!("\u{a0}{stream}")).is_none(),
            "an undecoded stream event is passed"
        );
    }

    /// Review finding 4: a refused upgrade with status 426 keeps Go's plain rendering and
    /// carries the first-party reading; any other status is the ordinary status error.
    #[test]
    fn an_upgrade_refusal_carries_its_first_party_reading() {
        let context = br#"{"error":{"code":"context_length_exceeded","message":"m"}}"#;
        let error = crate::providers::codex_ws::upgrade_refusal(426, context, HeaderMap::new(), false);
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (426, FailureScope::Credential, RETRYABLE)
        );
        assert_eq!(error.body, &context[..], "the plain rendering");
        let plain = crate::providers::codex_ws::upgrade_refusal(426, b"upgrade required", HeaderMap::new(), false);
        assert_eq!(
            (plain.status, plain.scope, plain.sourced),
            (426, FailureScope::Credential, None)
        );
        let workspace = text("http-error-workspace-detail");
        let error = crate::providers::codex_ws::upgrade_refusal(403, workspace.as_bytes(), HeaderMap::new(), false);
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (403, FailureScope::Request, TERMINAL)
        );
    }

    /// `error.rs:110-112`: `context_length_exceeded` is a context-window failure only
    /// with 400. Any other status is retryable: no request fault, no `context_too_large`
    /// rewrite, the body as sent. A 5xx context message is never rewritten either.
    #[test]
    fn a_context_code_is_a_context_failure_only_with_400() {
        let coded = r#"{"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}"#;
        let error = http(400, coded, HeaderMap::new());
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, None)
        );
        assert_eq!(
            rawjson::get(&String::from_utf8_lossy(&error.body), "error.code").str(),
            "context_too_large"
        );
        let typed = r#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":null}}"#;
        for body in [coded, typed] {
            for (status, scope) in [
                (403, FailureScope::Credential),
                (413, FailureScope::Credential),
                (500, FailureScope::Credential),
                (503, FailureScope::Credential),
                (404, FailureScope::Model),
            ] {
                let error = http(status, body, HeaderMap::new());
                assert_eq!(
                    (error.status, error.scope, error.sourced),
                    (status, scope, RETRYABLE),
                    "{status} {body}"
                );
                assert_eq!(
                    error.body,
                    body.as_bytes(),
                    "{status} {body}: not a fabricated context failure"
                );
            }
        }
        let message = r#"{"error":{"message":"maximum context length is 400000 tokens"}}"#;
        let error = http(503, message, HeaderMap::new());
        assert_eq!((error.scope, error.sourced), (FailureScope::Credential, None));
        assert_eq!(error.body, message.as_bytes());
    }

    /// The `sse-terminal-rejections` fixture (`responses_error_tests.rs:112-140`): every
    /// `error` and `response.failed` event, read with no outer status, ends the request on
    /// this account with the code's first-party status and no retry delay, whatever the
    /// error object's own retry header or status. `context_length_exceeded` keeps the
    /// proxy's context failure. Workspace codes have no stream reading.
    #[test]
    fn in_stream_rejections_read_no_outer_status() {
        let events = frames("sse-terminal-rejections");
        assert_eq!(events.len(), 12);
        for event in &events {
            let code = rawjson::get(event, "error.code").str().to_owned();
            let code = if code.is_empty() {
                rawjson::get(event, "response.error.code").str().to_owned()
            } else {
                code
            };
            let (failure, body) = terminal_failure(event, false).unwrap();
            assert_eq!(rawjson::get(&body, "error.code").str(), code, "{event}");
            assert_eq!(failure.retry_after, None, "{event}");
            assert_eq!(failure.scope, FailureScope::Request, "{event}");
            if code == "context_length_exceeded" {
                assert_eq!((failure.status, failure.sourced), (400, None), "{event}");
            } else {
                let status = crate::providers::codex_terminal::stream_status(&code).unwrap();
                assert_eq!((failure.status, failure.sourced), (status, TERMINAL), "{event}");
            }
        }
        // An inner status changes nothing: the stream has no outer status.
        let inner = r#"{"type":"error","error":{"code":"content_policy_violation","status":503,"message":"m","param":"input"}}"#;
        let (failure, body) = terminal_failure(inner, false).unwrap();
        assert_eq!(
            (failure.status, failure.scope, failure.sourced),
            (400, FailureScope::Request, TERMINAL)
        );
        assert_eq!(
            rawjson::get(&body, "error").json(),
            r#"{"code":"content_policy_violation","status":503,"message":"m","param":"input"}"#
        );
        // Workspace codes in a stream, even with an inner 403, keep Go's reading.
        for event in [
            r#"{"type":"response.failed","response":{"error":{"code":"invalid_workspace_selected","status":403}}}"#,
            r#"{"type":"error","error":{"code":"codex_workspace_access_denied"}}"#,
        ] {
            let (failure, _) = terminal_failure(event, false).unwrap();
            assert_eq!(failure.sourced, None, "{event}");
            assert_ne!(failure.scope, FailureScope::Request, "{event}");
        }
    }

    /// WebSocket frames. A wrapped status frame reads as the HTTP status it carries
    /// (fixtures `ws-error-terminal-rejections` and `ws-error-context-length-status`,
    /// and `x-error-json` in the frame's own `headers`). A frame the wrapped mapping does
    /// not turn into an HTTP error (a 2xx or out-of-range status, or one the wrapped struct
    /// cannot read) is read as research main reads it: with no status at all
    /// (`responses_websocket.rs:906-925`), so a new code fails it. A 403 classification is
    /// withheld from a native client (#6); a 400 one is not.
    #[test]
    fn websocket_frames_keep_wrapped_and_unwrapped_readings_apart() {
        let policy_frames = frames("ws-error-terminal-rejections");
        let [policy, hook] = &policy_frames[..] else {
            panic!("two frames")
        };
        for (frame, status) in [(policy, 400), (hook, 403)] {
            let error = ws(frame).unwrap();
            assert_eq!(
                (error.status, error.scope, error.sourced),
                (status, FailureScope::Request, TERMINAL)
            );
            assert_eq!(error.withheld(), status == 403, "{frame}");
        }
        let context_frames = frames("ws-error-context-length-status");
        let [context, unavailable] = &context_frames[..] else {
            panic!("two frames")
        };
        let error = ws(context).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (400, FailureScope::Request, None)
        );
        let error = ws(unavailable).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (503, FailureScope::Credential, RETRYABLE)
        );
        // The wrapped frame's headers carry `x-error-json`.
        let encoded = base64::engine::general_purpose::STANDARD.encode(text("http-error-workspace-provider").trim());
        let headed = format!(r#"{{"type":"error","status":403,"headers":{{"x-error-json":"{encoded}"}}}}"#);
        let error = ws(&headed).unwrap();
        assert_eq!(
            (error.status, error.scope, error.sourced),
            (403, FailureScope::Request, TERMINAL)
        );
        assert!(error.withheld(), "a workspace denial is withheld");
        let detail = r#"{"type":"error","status":403,"error":{"code":"invalid_workspace_selected"}}"#;
        let error = ws(detail).unwrap();
        assert_eq!((error.status, error.sourced), (403, TERMINAL), "{detail}");
        // A wrapped 503 workspace frame is an ordinary 503.
        let error = ws(r#"{"type":"error","status":503,"detail":{"code":"codex_workspace_access_denied"}}"#).unwrap();
        assert_eq!((error.scope, error.sourced), (FailureScope::Credential, RETRYABLE));

        // Unwrapped readings: a notice status and statuses the wrapped struct refuses.
        for status in ["200", "1000", r#""503""#, "429.0", r#""403""#] {
            for (code, want) in [
                ("inference_hook_denied", 403),
                ("access_program_not_enabled", 403),
                ("content_policy_violation", 400),
                ("invalid_access_program", 400),
                ("unsupported_access_program", 400),
                ("context_length_exceeded", 400),
            ] {
                let frame =
                    format!(r#"{{"type":"error","status":{status},"error":{{"code":"{code}","message":"notice"}}}}"#);
                let error = ws(&frame).unwrap_or_else(|| panic!("{frame}: research main fails it"));
                assert_eq!((error.status, error.scope), (want, FailureScope::Request), "{frame}");
                let sourced = if code == "context_length_exceeded" {
                    None
                } else {
                    TERMINAL
                };
                assert_eq!(error.sourced, sourced, "{frame}");
                // #6 safety also reads Go's integer status, which takes `429.0` and `"403"`
                // as account statuses: such a frame is withheld whatever its code.
                let account_status = matches!(status, "429.0" | r#""403""#);
                assert_eq!(error.withheld(), want == 403 || account_status, "{frame}");
            }
            // A code no first-party parser raises stays a notice.
            let other = format!(r#"{{"type":"error","status":{status},"error":{{"code":"x","message":"notice"}}}}"#);
            assert!(ws(&other).is_none(), "{other}");
        }
    }
}

/// #245: the upstream's retry advice (`crate::providers::codex_retry`) on every Codex
/// failure path, and the boundaries it must not blur: a provider overload, a rate limit
/// and an account's usage limit stay apart, a usage limit's own reset outranks the
/// advice, a request fault stays request-scoped, and nothing is derived that the upstream
/// did not send. The bodies are the documented failure shapes; only the classification is
/// asserted, never the bytes the client receives.
#[cfg(test)]
mod retry_advice_tests {
    use super::*;

    const OVERLOADED: &str = r#"{"error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"Our servers are currently overloaded. Please try again later."}}"#;
    const USAGE_LIMIT: &str = r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_in_seconds":3600}}"#;
    const RATE_LIMIT: &str = r#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"Rate limit reached. Please try again in 11.054s."}}"#;
    const INVALID: &str =
        r#"{"error":{"type":"invalid_request_error","code":"invalid_value","message":"bad","param":"input"}}"#;

    fn secs(n: u64) -> Option<Duration> {
        Some(Duration::from_secs(n))
    }

    fn retry_after(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());
        headers
    }

    fn ws(frame: &str) -> ExecError {
        let event = crate::providers::codex_event::decode(frame);
        match crate::providers::codex_ws::reading(frame, event.as_ref(), false) {
            crate::providers::codex_ws::Reading::Failure { error, .. } => error,
            _ => panic!("no failure: {frame}"),
        }
    }

    #[test]
    fn an_http_failure_takes_its_retry_after_header() {
        let soon = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(600));
        for (status, body, header, expected) in [
            // A provider overload: transient, on the account that answered.
            (503, OVERLOADED, "120", (503, FailureScope::Credential, secs(120))),
            (
                502,
                r#"{"error":{"message":"bad gateway"}}"#,
                "30",
                (502, FailureScope::Credential, secs(30)),
            ),
            // A rate limit: the model on that account, for the stated time.
            (429, RATE_LIMIT, "7", (429, FailureScope::Model, secs(7))),
            // The account's usage limit: its reset, not the generic header.
            (429, USAGE_LIMIT, "5", (429, FailureScope::Credential, secs(3600))),
            // A request fault stays one; the scheduler decides what the advice means.
            (400, INVALID, "9", (400, FailureScope::Request, secs(9))),
        ] {
            let error = status_error(status, body.as_bytes(), retry_after(header), false);
            assert_eq!(
                (error.status, error.scope, error.retry_after),
                expected,
                "{status} {body}"
            );
        }
        let error = status_error(503, OVERLOADED.as_bytes(), retry_after(&soon), false);
        let wait = error.retry_after.unwrap();
        assert!(
            wait > Duration::from_secs(590) && wait <= Duration::from_secs(600),
            "{wait:?}"
        );
        // Without a header or a reset nothing is derived: not from a SIWC usage limit
        // either, which the documentation says may be an app-specific limit.
        let siwc = r#"{"error":{"message":"m","param":null,"code":"subscription_sharing_usage_limit_exceeded"}}"#;
        for (status, body) in [(503, OVERLOADED), (429, RATE_LIMIT), (429, siwc)] {
            let error = status_error(status, body.as_bytes(), HeaderMap::new(), false);
            assert_eq!(error.retry_after, None, "{status} {body}");
        }
        // The SIWC usage limit pauses every request on the user's plan: credential-wide,
        // with model-level cooling too, and still without a derived reset.
        for model_level_cooling in [false, true] {
            let error = status_error(429, siwc.as_bytes(), HeaderMap::new(), model_level_cooling);
            assert_eq!(
                (error.status, error.scope, error.retry_after),
                (429, FailureScope::Credential, None)
            );
        }
        let frame = r#"{"type":"error","status":429,"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"m"}}"#;
        assert_eq!(ws(frame).scope, FailureScope::Credential);
        // Another status with that code keeps its own reading.
        let other = status_error(503, siwc.as_bytes(), HeaderMap::new(), false);
        assert_eq!(other.scope, FailureScope::Credential);
        assert_eq!(other.status, 503);
    }

    /// A `response.failed` advises in `response.error.headers` alone; an overload keeps
    /// that advice when it fails over as the bootstrap 503. A status-less `error` event
    /// and Go's other header locations advise nothing.
    #[test]
    fn an_in_stream_failure_takes_its_error_headers() {
        let overloaded = r#"{"type":"response.failed","response":{"id":"r1","status":"failed","error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"busy","headers":{"retry-after":"90"}}}}"#;
        let (error, body) = received_failure(overloaded, false).unwrap();
        assert_eq!((error.scope, error.retry_after), (FailureScope::Credential, secs(90)));
        assert!(failure_overload(&error, &body), "another account may serve it");
        let failed_over = bootstrap_overload(&body, &error);
        assert_eq!(
            (failed_over.status, failed_over.scope, failed_over.retry_after),
            (503, FailureScope::Credential, secs(90))
        );
        let quiet = r#"{"type":"response.failed","response":{"id":"r1","error":{"code":"server_is_overloaded","message":"busy"}}}"#;
        let (error, body) = received_failure(quiet, false).unwrap();
        assert_eq!(bootstrap_overload(&body, &error).retry_after, None);

        let limited = r#"{"type":"response.failed","response":{"id":"r1","error":{"type":"usage_limit_reached","message":"m","resets_in_seconds":600,"headers":{"retry-after":"5"}}}}"#;
        let (error, body) = received_failure(limited, false).unwrap();
        assert_eq!(
            (error.status, error.scope, error.retry_after),
            (429, FailureScope::Credential, secs(600))
        );
        assert!(!failure_overload(&error, &body), "a usage limit is no overload");

        let rate = r#"{"type":"response.failed","response":{"id":"r1","error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"m","headers":{"Retry-After":"20"}}}}"#;
        let (error, _) = received_failure(rate, false).unwrap();
        assert_eq!((error.status, error.retry_after), (429, secs(20)));

        for event in [
            r#"{"type":"error","error":{"code":"server_is_overloaded","message":"busy","headers":{"retry-after":"90"}}}"#,
            r#"{"type":"response.failed","headers":{"retry-after":"90"},"response":{"id":"r1","error":{"code":"server_is_overloaded"}}}"#,
            r#"{"type":"response.failed","response":{"id":"r1","headers":{"retry-after":"90"},"error":{"code":"server_is_overloaded"}}}"#,
        ] {
            let (error, _) = received_failure(event, false).unwrap();
            assert_eq!(error.retry_after, None, "{event}");
        }
    }

    /// A wrapped status frame advises in `error.headers`, else in its `headers`; a usage
    /// limit's reset still wins, and a connection limit without advice retries at once.
    #[test]
    fn a_wrapped_frame_takes_its_error_headers_then_its_own() {
        for (frame, expected) in [
            (
                r#"{"type":"error","status":503,"error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"busy","headers":{"retry-after":"45"}},"headers":{"retry-after":"12"}}"#,
                (503, FailureScope::Credential, secs(45)),
            ),
            (
                r#"{"type":"error","status":503,"error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"busy"},"headers":{"retry-after":"12"}}"#,
                (503, FailureScope::Credential, secs(12)),
            ),
            (
                r#"{"type":"error","status":429,"error":{"type":"usage_limit_reached","message":"m","resets_in_seconds":1800},"headers":{"retry-after":"12"}}"#,
                (429, FailureScope::Credential, secs(1800)),
            ),
            (
                r#"{"type":"error","status":429,"error":{"code":"websocket_connection_limit_reached","message":"m"},"headers":{"retry-after":"3"}}"#,
                (429, FailureScope::Model, secs(3)),
            ),
            (
                r#"{"type":"error","status":429,"error":{"code":"websocket_connection_limit_reached","message":"m"}}"#,
                (429, FailureScope::Model, secs(0)),
            ),
        ] {
            let error = ws(frame);
            assert_eq!((error.status, error.scope, error.retry_after), expected, "{frame}");
        }
        // A status the wrapped struct cannot read leaves the frame to the `error` branch,
        // which reads no advice, even where a terminal code still fails the turn.
        let unwrapped = r#"{"type":"error","status":"404","error":{"code":"model_not_found","message":"m","headers":{"retry-after":"30"}},"headers":{"retry-after":"12"}}"#;
        assert_eq!(ws(unwrapped).retry_after, None);
    }

    /// A refused upgrade advises with its handshake's `Retry-After`, 426 included.
    #[test]
    fn a_refused_upgrade_takes_its_retry_after_header() {
        let refused = crate::providers::codex_ws::upgrade_refusal(503, OVERLOADED.as_bytes(), retry_after("15"), false);
        assert_eq!((refused.status, refused.retry_after), (503, secs(15)));
        let upgrade = crate::providers::codex_ws::upgrade_refusal(426, b"upgrade required", retry_after("4"), false);
        assert_eq!((upgrade.status, upgrade.retry_after), (426, secs(4)));
    }
}
