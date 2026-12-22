//! Error classification the Go conductor applies on top of an executor's error
//! (sdk/cliproxy/auth/conductor_cooldown.go, internal/clienterror/client_error.go).
//!
//! Executors report a [`FailureScope`]; Go instead classifies the upstream status and
//! the error text (`err.Error()`, which is the upstream body or `status N`). Both feed
//! retry, failover and cooldown decisions here so they cannot drift apart.

use crate::execution::{ExecError, FailureScope, SourcedFault};
use crate::text::GoStr;
use serde_json::Value;

/// Go `err.Error()` of an executor status error: the body, or `status N` when empty.
pub fn error_text(e: &ExecError) -> String {
    if e.body.is_empty() {
        format!("status {}", e.status)
    } else {
        String::from_utf8_lossy(&e.body).into_owned()
    }
}

/// The text a cooldown keeps for `e`, whose classification text is `text`: `text`,
/// unless the failure carries an upstream authentication value
/// ([`crate::execution::Delivery::Confidential`]); then only its status, since that text
/// is shown later, to other clients too ("last error").
pub fn stored_error_text(e: &ExecError, text: &str) -> String {
    if e.confidential() {
        format!("status {}", e.status)
    } else {
        text.to_owned()
    }
}

/// Go `extractErrorBody`, what request-scoped error rules match: the error's text,
/// except for the Claude executor's own missing-thread error, whose structured body
/// (`claudeThreadNotFoundError.ResponseBody`, v8.0.27 e7b2226) is Anthropic's JSON
/// while its message stays plain. That error is the local 404 with exactly the
/// executor's message; an upstream answer carries headers.
pub fn rule_text(e: &ExecError) -> String {
    let text = error_text(e);
    if e.status == 404 && explicit_request_scoped(e) && text == crate::providers::claude::THREAD_NOT_FOUND {
        return format!(r#"{{"type":"error","error":{{"type":"not_found_error","message":"{text}"}}}}"#);
    }
    text
}

/// A local executor error (no upstream response) that the executor marked as a
/// request fault: Go's explicit `RequestScopedError`. Upstream responses always carry
/// headers, so an upstream 404 marked `Request` by a provider is still classified here
/// by status and body like Go does.
fn explicit_request_scoped(e: &ExecError) -> bool {
    e.scope == FailureScope::Request && e.headers.is_empty()
}

/// The Go status of an error: transport faults have none.
pub fn go_status(e: &ExecError) -> u16 {
    if e.scope == FailureScope::Transport {
        0
    } else {
        e.status
    }
}

/// Go's `empty_stream` error: a stream that ended before its first payload. Statusless,
/// so it cools the credential like an unclassified failure and renders as 500.
pub fn empty_stream() -> ExecError {
    ExecError::local(
        0,
        FailureScope::Credential,
        "empty_stream: upstream stream closed before first payload",
    )
}

/// Whether the failure came from an upstream attempt (Go `UpstreamAttempted`): an
/// upstream response, a connection fault, or a stream that ended empty.
pub fn upstream_attempted(e: &ExecError) -> bool {
    !e.headers.is_empty() || e.scope == FailureScope::Transport || e.status == 0
}

/// Go `isUnauthorizedError` for an attempt that was not an explicit request fault, nor a
/// sourced terminal request rejection, which never refreshes a token (FP2).
pub fn is_unauthorized(e: &ExecError) -> bool {
    !explicit_request_scoped(e) && sourced_request_fault(e) != Some(true) && names_unauthorized(e)
}

/// Go `isUnauthorizedError` itself: a 401 status or text, whatever the scope. Result
/// recording uses it with the cooldown policy, which a `*-and-cooldown` rule can force
/// on a request-scoped 401.
pub fn names_unauthorized(e: &ExecError) -> bool {
    let raw = error_text(e).go_lower();
    go_status(e) == 401 || raw.contains("status 401") || raw.contains("401 unauthorized")
}

/// Downstream status for a terminal error. Go answers status-less errors with 500.
pub fn response_status(e: &ExecError) -> u16 {
    match go_status(e) {
        0 => 500,
        s => s,
    }
}

const REQUEST_FAULT_CODES: [&str; 9] = [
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
const REQUEST_FAULT_TYPES: [&str; 4] = [
    "invalid_request",
    "invalid_request_error",
    "bad_request_error",
    "invalid_prompt",
];

fn json_body(text: &str) -> Option<Value> {
    serde_json::from_str(text.trim()).ok()
}

fn path_str<'a>(v: &'a Value, path: &str) -> Option<&'a str> {
    path.split('.').try_fold(v, |v, k| v.get(k))?.as_str()
}

fn any_path(v: &Value, paths: &[&str], pred: impl Fn(&str) -> bool) -> bool {
    paths
        .iter()
        .filter_map(|p| path_str(v, p))
        .any(|s| pred(&s.trim().go_lower()))
}

const CODE_PATHS: [&str; 4] = ["error.code", "code", "response.error.code", "body.error.code"];
const TYPE_PATHS: [&str; 4] = ["error.type", "type", "response.error.type", "body.error.type"];

/// `clienterror.IsClaudeThreadNotFound` (v8.0.27, 5c959cb, e7b2226): Claude's 404 for
/// a stale `previous_message_id` continuation, as a JSON error or plain text. Only a
/// replay of the whole conversation helps, so no credential is cooled or rotated.
pub fn is_claude_thread_not_found(status: u16, text: &str) -> bool {
    let body = text.trim();
    if status != 404 || body.is_empty() {
        return false;
    }
    let names_thread = |message: &str| {
        let lower = message.go_lower();
        lower.contains("thread state") && lower.contains("previous_message_id")
    };
    match json_body(body) {
        Some(value) => {
            path_str(&value, "error.type").is_some_and(|t| t.trim().eq_ignore_ascii_case("not_found_error"))
                && names_thread(path_str(&value, "error.message").unwrap_or_default())
        }
        None => names_thread(body),
    }
}

/// Go `clienterror.IsCreditBalanceTooLow` (v8.0.67 d00267c3): Anthropic answers a
/// credential whose API credit balance is exhausted with a 400 `invalid_request_error`
/// whose message starts "Your credit balance is too low". That is the credential's
/// payment state, not the request's fault.
pub fn is_credit_balance_too_low(status: u16, text: &str) -> bool {
    if status != 400 {
        return false;
    }
    let Some(body) = json_body(text) else {
        return false;
    };
    [
        "error.message",
        "message",
        "response.error.message",
        "body.error.message",
    ]
    .iter()
    .any(|path| {
        path_str(&body, path).is_some_and(|m| m.trim().go_lower().starts_with("your credit balance is too low"))
    })
}

/// `clienterror.IsRequestFault`, Go's provider-neutral rules. A provider's own sourced
/// reading of one failure ([`sourced_request_fault`]) decides ahead of it where the
/// failure is at hand.
pub fn is_request_fault(status: u16, text: &str) -> bool {
    // A 405 (Go c59cd6c1) is about the endpoint or method, whatever its body names.
    if status == 405 {
        return true;
    }
    if status == 402 || status == 429 || is_credit_balance_too_low(status, text) {
        return false;
    }
    let body = json_body(text);
    if let Some(body) = &body
        && status == 401
        && any_path(body, &TYPE_PATHS, |t| t == "authentication_error")
    {
        return false;
    }
    // Cloudflare's 1010 (Go 6cbfa06e) rejects the client's signature, such as its
    // `User-Agent`, whatever the credential.
    if is_claude_thread_not_found(status, text) || (status == 403 && text.trim() == "error code: 1010") {
        return true;
    }
    if let Some(body) = &body {
        if any_path(body, &CODE_PATHS, |c| {
            c == "model_not_found" || c == "model_not_found_error"
        }) {
            return false;
        }
        if any_path(body, &CODE_PATHS, |c| REQUEST_FAULT_CODES.contains(&c))
            || any_path(body, &TYPE_PATHS, |t| REQUEST_FAULT_TYPES.contains(&t))
        {
            return true;
        }
    }
    let lower = text.go_lower();
    if lower.contains("item with id")
        && lower.contains("not found")
        && lower.contains("items are not persisted when `store` is set to false")
    {
        return true;
    }
    matches!(status, 400 | 409 | 413 | 422)
}

fn model_support_message(text: &str) -> bool {
    let lower = text.trim().go_lower();
    !lower.is_empty()
        && [
            "model_not_supported",
            "requested model is not supported",
            "requested model is unsupported",
            "requested model is unavailable",
            "model is not supported",
            "model not supported",
            "unsupported model",
            "model unavailable",
            "not available for your plan",
            "not available for your account",
        ]
        .iter()
        .any(|p| lower.contains(p))
}

/// `isModelSupportError`.
pub fn is_model_support(status: u16, text: &str) -> bool {
    explicit_model_not_found(text, "") || (matches!(status, 400 | 404 | 422) && model_support_message(text))
}

/// `isInvalidGrantError`.
pub fn is_invalid_grant(status: u16, text: &str) -> bool {
    text.go_lower().contains("invalid_grant") && matches!(status, 0 | 400 | 401)
}

/// `isCloudflareChallengeError`.
pub fn is_cloudflare(status: u16, text: &str) -> bool {
    let lower = text.trim().go_lower();
    status < 500
        && (lower.contains("challenge-platform")
            || lower.contains("cf-mitigated")
            || lower.contains("cloudflare challenge")
            || (lower.contains("just a moment") && lower.contains("cloudflare")))
}

/// The executor's reading of `e` from its provider's own first-party sources
/// ([`crate::execution::SourcedFault`]), which decides ahead of Go's request-fault rules:
/// `Some(true)` a terminal request rejection, `Some(false)` a failure the provider's
/// client retries. Only the Codex executor sets it (FP2, #116); every other provider's
/// failures keep Go's rules unchanged.
pub fn sourced_request_fault(e: &ExecError) -> Option<bool> {
    e.sourced.map(|s| s == SourcedFault::RequestTerminal)
}

/// `isRequestInvalidError`: never failed over, never cooled. A sourced reading decides
/// first ([`sourced_request_fault`]).
pub fn is_request_invalid(e: &ExecError) -> bool {
    if let Some(fault) = sourced_request_fault(e) {
        return fault;
    }
    if explicit_request_scoped(e) {
        return true;
    }
    let status = go_status(e);
    let text = error_text(e);
    if is_cloudflare(status, &text)
        || is_invalid_grant(status, &text)
        || (status != 405 && is_model_support(status, &text))
    {
        return false;
    }
    is_request_fault(status, &text)
}

/// Faults that stop a `responses/compact` request without failover. A sourced reading
/// decides first ([`sourced_request_fault`]).
pub fn is_compact_fault(e: &ExecError) -> bool {
    if let Some(fault) = sourced_request_fault(e) {
        return fault;
    }
    let status = go_status(e);
    let text = error_text(e);
    if credential_scoped(e)
        || is_cloudflare(status, &text)
        || is_invalid_grant(status, &text)
        || is_credit_balance_too_low(status, &text)
    {
        return false;
    }
    is_request_fault(status, &text) || matches!(status, 400 | 404 | 405 | 409 | 413 | 422 | 501)
}

/// Compact failures that must not change credential availability.
pub fn is_compact_neutral(e: &ExecError) -> bool {
    let status = go_status(e);
    let text = error_text(e);
    !(credential_scoped(e)
        || is_cloudflare(status, &text)
        || is_invalid_grant(status, &text)
        || is_credit_balance_too_low(status, &text)
        || matches!(status, 401 | 402 | 403 | 429))
}

/// A count_tokens failure that leaves the model usable through the Messages endpoint
/// (Go `isCountTokensEndpointNotFoundError`, v8.0.67 1c537211): a 404 or a 501 that
/// names no model. A 501 that names the model, or says it is unsupported, still counts.
/// Go's credential, payment, Cloudflare and invalid-grant checks are kept, though each
/// recognises only its own statuses and so never matches a 501. Go's status-less unsupported-capability codes come only from
/// plugin executors, which this fork does not load (#47).
pub fn is_count_endpoint_missing(e: &ExecError, requested_model: &str) -> bool {
    let base = crate::runtime::scheduler::canonical_model(requested_model);
    let (status, text) = (go_status(e), error_text(e));
    if explicit_model_not_found(&text, base) {
        return false;
    }
    match status {
        404 => true,
        501 => {
            !(credential_scoped(e)
                || is_cloudflare(status, &text)
                || is_invalid_grant(status, &text)
                || is_credit_balance_too_low(status, &text)
                || model_support_message(&text))
        }
        _ => false,
    }
}

/// Executor-reported credential-wide quota (`IsCredentialScoped`).
pub fn credential_scoped(e: &ExecError) -> bool {
    e.scope == FailureScope::Credential && e.status == 429
}

/// A statusless model-scoped error: a built-in executor's Go `fmt.Errorf` that is no
/// connection fault (the
/// Claude and Antigravity compaction summary extraction and seal). Built-in executors
/// report connection faults as transport. Go classifies such an error by its message, in three separate decisions
/// (sdk/cliproxy/auth/conductor_cooldown.go): the result code (`resultErrorFromError`),
/// the cooldown skip on that result (`shouldSkipCredentialCooldown`) and the retry round
/// on the error (`isRequestRetryRoundError`).
fn statusless(e: &ExecError) -> Option<(String, String)> {
    (e.status == 0 && e.scope == FailureScope::Model).then(|| {
        let text = error_text(e);
        let lower = text.trim().go_lower();
        (text, lower)
    })
}

/// Go `shouldSkipCredentialCooldown`: request faults and transport or connection
/// lifecycle faults never cool a credential. For a statusless error, the code
/// `resultErrorFromError` assigns (model-not-found first, then lifecycle, then
/// transient) and the result's message fallbacks decide; a model-not-found code leaves
/// both fallbacks to the message, where the transient one ignores a message naming a
/// TLS handshake timeout.
pub fn skips_cooldown(e: &ExecError) -> bool {
    if is_request_invalid(e) || is_transport(e) {
        return true;
    }
    let Some((text, lower)) = statusless(e) else {
        return false;
    };
    let (lifecycle, transient) = (lifecycle_message(&lower), transient_message(&lower));
    if explicit_model_not_found(&text, "") {
        lifecycle || (transient && !lower.contains("tls handshake timeout"))
    } else {
        lifecycle || transient
    }
}

/// Go `isConnectionLifecycleMessage` on a trimmed, lowercased message.
fn lifecycle_message(lower: &str) -> bool {
    matches!(
        lower,
        "context canceled" | "context deadline exceeded" | "eof" | "unexpected eof"
    ) || [
        "websocket: close 1000",
        "websocket: close 1001",
        "websocket: close 1006",
        "unexpected eof",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || http2_closed(lower)
}

/// Go `isTransientTransportMessage` on a trimmed, lowercased message.
fn transient_message(lower: &str) -> bool {
    const NEEDLES: [&str; 16] = [
        "tls: tls handshake",
        "tls handshake timeout",
        "wsarecv",
        "wsasend",
        "a connection attempt failed",
        "connection refused",
        "connection reset",
        "i/o timeout",
        "no such host",
        "server misbehaving",
        "network is unreachable",
        "no route to host",
        "broken pipe",
        "connection aborted",
        "use of closed network connection",
        "unexpected eof",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle)) || http2_closed(lower)
}

/// Go `isHTTP2ClosedConnectionMessage`.
fn http2_closed(lower: &str) -> bool {
    lower.contains("http2: client connection force closed via clientconn.close")
        || lower.contains("http2: client conn is closed")
}

/// Transport, timeout and connection-lifecycle faults: no cooldown, retry-round eligible.
pub fn is_transport(e: &ExecError) -> bool {
    if e.scope == FailureScope::Transport {
        return true;
    }
    let lower = error_text(e).trim().go_lower();
    // ponytail: compatibility for executors that report transport faults untyped.
    e.headers.is_empty() && lower.starts_with("upstream request failed")
}

/// `isCredentialRetryRoundStatus` or a transport fault (`isRequestRetryRoundError`).
/// A statusless error counts when its message is Go's transient transport text
/// (`isTransientTransportError`), which leaves out the lifecycle-only texts.
pub fn is_retry_round(e: &ExecError) -> bool {
    is_transport(e)
        || matches!(e.status, 403 | 408 | 429 | 500 | 502 | 503 | 504)
        || statusless(e).is_some_and(|(_, lower)| transient_message(&lower))
}

/// `isExplicitModelNotFoundError` on an error text.
pub fn explicit_model_not_found(text: &str, requested: &str) -> bool {
    json_body(text).is_some_and(|v| structured_not_found(&v, requested))
}

fn structured_not_found(v: &Value, requested: &str) -> bool {
    match v {
        Value::Object(map) => {
            let mut not_found_type = false;
            let mut exact_reference = false;
            for (key, item) in map {
                if let Value::String(text) = item {
                    match key.trim().go_lower().as_str() {
                        "code" if model_not_found_identifier(text) => return true,
                        "type" => {
                            if model_not_found_identifier(text) {
                                return true;
                            }
                            not_found_type |= not_found_identifier(text);
                        }
                        "error" | "message" | "detail" | "error_description" | "title" => {
                            if explicit_not_found_message(text, requested) {
                                return true;
                            }
                            exact_reference |= exact_model_reference(text, requested);
                        }
                        _ => {}
                    }
                }
                if matches!(item, Value::Object(_) | Value::Array(_)) && structured_not_found(item, requested) {
                    return true;
                }
            }
            not_found_type && exact_reference
        }
        Value::Array(items) => items.iter().any(|item| {
            item.as_str().is_some_and(|t| explicit_not_found_message(t, requested))
                || structured_not_found(item, requested)
        }),
        _ => false,
    }
}

fn normalize_identifier(s: &str) -> String {
    s.replace(['-', ' '], "_")
}

fn model_not_found_identifier(value: &str) -> bool {
    let mut candidate = value.trim().go_lower();
    match candidate.rfind('#') {
        Some(i) if i + 1 < candidate.len() => candidate = candidate[i + 1..].to_owned(),
        _ => {
            if let Some(q) = candidate.find('?') {
                candidate.truncate(q);
            }
            let trimmed = candidate.trim_end_matches('/');
            candidate = match trimmed.rfind(['/', ':']) {
                Some(i) => trimmed[i + 1..].to_owned(),
                None => trimmed.to_owned(),
            };
        }
    }
    matches!(
        normalize_identifier(&candidate).as_str(),
        "model_not_found" | "model_not_found_error" | "unknown_model" | "model_does_not_exist" | "model_not_exist"
    )
}

fn not_found_identifier(value: &str) -> bool {
    matches!(
        normalize_identifier(&value.trim().go_lower()).as_str(),
        "not_found" | "not_found_error"
    )
}

fn trim_sentence(s: &str) -> String {
    s.trim()
        .go_lower()
        .trim_matches(|c| " .!;\t\r\n".contains(c))
        .to_owned()
}

fn strip_prefix<'a>(lower: &'a str, prefix: &str) -> Option<&'a str> {
    if lower == prefix {
        return Some("");
    }
    let rest = lower
        .strip_prefix(&format!("{prefix} "))
        .or_else(|| lower.strip_prefix(&format!("{prefix}:")))?;
    let rest = rest.trim();
    Some(rest.strip_prefix(':').unwrap_or(rest).trim())
}

fn explicit_not_found_message(message: &str, requested: &str) -> bool {
    let lower = trim_sentence(message);
    if lower.is_empty() || lower.contains("in request") || lower.contains("in body") || lower.contains("request body") {
        return false;
    }
    let normalized = lower.replace('-', "_");
    if normalized.contains("model_not_found") || normalized.contains("unknown_model") {
        return true;
    }
    for prefix in ["no such model", "unknown model"] {
        if let Some(rest) = strip_prefix(&lower, prefix) {
            if rest.is_empty() {
                return true;
            }
            return trim_model_reference(rest, requested).is_some_and(|s| s.is_empty());
        }
    }
    for prefix in ["the requested model", "requested model", "the model", "model"] {
        if let Some(rest) = strip_prefix(&lower, prefix) {
            if missing_phrase(rest) {
                return true;
            }
            return trim_model_reference(rest, requested).is_some_and(missing_phrase);
        }
    }
    false
}

fn exact_model_reference(message: &str, requested: &str) -> bool {
    let lower = trim_sentence(message);
    for prefix in ["the requested model", "requested model", "the model", "model"] {
        if let Some(rest) = strip_prefix(&lower, prefix) {
            return trim_model_reference(rest, requested).is_some_and(|s| s.is_empty());
        }
    }
    false
}

fn trim_model_reference<'a>(value: &'a str, requested: &str) -> Option<&'a str> {
    let model = requested.trim().go_lower();
    if model.is_empty() {
        return None;
    }
    for candidate in [
        model.clone(),
        format!("'{model}'"),
        format!("\"{model}\""),
        format!("`{model}`"),
    ] {
        if value == candidate {
            return Some("");
        }
        if let Some(rest) = value.strip_prefix(&candidate)
            && (rest.is_empty() || rest.starts_with([' ', ':', ',']))
        {
            return Some(rest.trim_start_matches([' ', ':', ',']));
        }
    }
    None
}

fn missing_phrase(value: &str) -> bool {
    matches!(
        value.trim_matches(|c| " .!;\t\r\n".contains(c)),
        "not found"
            | "was not found"
            | "could not be found"
            | "does not exist"
            | "doesn't exist"
            | "not exist"
            | "is unknown"
            | "does not exist or you do not have access to it"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    /// The Claude and Antigravity compaction summary failures (Go `fmt.Errorf`, v8.0.35
    /// 2bc236d2): a normal model failure on the trigger path, availability-neutral on the
    /// compact alt, and never a retry round.
    #[test]
    // Product policy: Retry classification is a local scheduling policy: request faults stay request-local, transient transport failures may retry, and sourced provider evidence takes precedence.
    fn compaction_summary_errors_are_request_local() {
        for message in [
            "extract summary: no summary text found in upstream response",
            "seal compaction capsule: generate nonce: x",
        ] {
            let e = ExecError::local(0, FailureScope::Model, message);
            assert!(!skips_cooldown(&e), "{message}");
            assert!(!is_retry_round(&e), "{message}");
            assert!(!is_transport(&e), "{message}");
            assert!(is_compact_neutral(&e) && !is_compact_fault(&e), "{message}");
            assert!(!is_request_invalid(&e), "{message}");
        }
    }

    /// Go 56eee6a4 (TestManager_MarkResult_ConnectionLifecycleDoesNotCooldown and the
    /// shouldRetryAfterError table): a statusless HTTP/2 closed-connection error, bare or
    /// wrapped as a `url.Error`, is a connection drop: no cooldown, and a retry round.
    #[test]
    // Product policy: Retry classification is a local scheduling policy: request faults stay request-local, transient transport failures may retry, and sourced provider evidence takes precedence.
    fn closed_http2_transport_connections_are_transient() {
        for message in [
            "http2: client connection force closed via ClientConn.Close",
            "http2: client conn is closed",
            "Post \"https://example.com\": http2: client conn is closed",
        ] {
            let e = ExecError::local(0, FailureScope::Model, message);
            assert!(skips_cooldown(&e), "{message}");
            assert!(is_retry_round(&e), "{message}");
        }
        let other = ExecError::local(0, FailureScope::Model, "http2: server sent GOAWAY");
        assert!(!skips_cooldown(&other) && !is_retry_round(&other));
    }

    fn upstream(status: u16, body: &str) -> ExecError {
        let mut e = ExecError::local(status, FailureScope::Request, body.to_owned());
        e.headers.insert("content-type", "application/json".parse().unwrap());
        e
    }

    /// #94 (Go v8.0.67 d00267c3): Anthropic's exhausted-credit 400 is the credential's
    /// payment failure, found at any of Go's message paths; any other 400, a credit
    /// message on another status or an unparsable body stays what it was.
    #[test]
    fn exhausted_credit_is_a_credential_failure_not_a_request_fault() {
        let credit = |path: &str| {
            let message = "  Your credit balance is too low to access the Anthropic API.";
            let mut body = serde_json::json!({});
            let parts: Vec<&str> = path.split('.').collect();
            let mut node = &mut body;
            for part in &parts[..parts.len() - 1] {
                node = node
                    .as_object_mut()
                    .unwrap()
                    .entry(*part)
                    .or_insert(serde_json::json!({}));
            }
            node[parts[parts.len() - 1]] = message.into();
            body["error"]["type"] = "invalid_request_error".into();
            body.to_string()
        };
        for path in [
            "error.message",
            "message",
            "response.error.message",
            "body.error.message",
        ] {
            let body = credit(path);
            assert!(is_credit_balance_too_low(400, &body), "{path}");
            assert!(!is_request_fault(400, &body), "{path}");
            let e = upstream(400, &body);
            assert!(!is_request_invalid(&e) && !skips_cooldown(&e), "{path}");
            assert!(!is_compact_fault(&e) && !is_compact_neutral(&e), "{path}");
        }
        let upper = r#"{"error":{"type":"invalid_request_error","message":"YOUR CREDIT BALANCE IS TOO LOW"}}"#;
        assert!(is_credit_balance_too_low(400, upper));
        for (status, body) in [
            (402, credit("error.message")),
            (403, credit("error.message")),
            (400, "Your credit balance is too low".to_owned()),
            (
                400,
                r#"{"error":{"type":"invalid_request_error","message":"credit balance is too low"}}"#.to_owned(),
            ),
            (
                400,
                r#"{"error":{"type":"invalid_request_error","message":"max_tokens: too large"}}"#.to_owned(),
            ),
        ] {
            assert!(!is_credit_balance_too_low(status, &body), "{status} {body}");
        }
        assert!(is_request_fault(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"max_tokens: too large"}}"#
        ));
    }

    /// #94 (Go v8.0.67 1c537211): a count_tokens 501 leaves the model available, like a
    /// 404 that names no model; credential, payment, Cloudflare and model-support
    /// evidence still counts, and other statuses are unchanged.
    #[test]
    fn count_tokens_501_is_availability_neutral() {
        let neutral = |status: u16, body: &str| is_count_endpoint_missing(&upstream(status, body), "claude-x");
        assert!(neutral(
            501,
            r#"{"type":"error","error":{"type":"api_error","message":"Not Implemented"}}"#
        ));
        assert!(neutral(501, ""));
        assert!(neutral(
            404,
            r#"{"error":{"type":"not_found_error","message":"Not Found"}}"#
        ));
        // Go also checks credential, payment, Cloudflare and invalid-grant evidence, but
        // each is recognised only on its own statuses (429, 400, below 500, 0/400/401),
        // so on a 501 only a named model counts.
        for body in [
            r#"{"error":{"type":"not_found_error","message":"model: claude-x"}}"#,
            r#"{"error":{"message":"The requested model is not supported"}}"#,
        ] {
            assert!(!neutral(501, body), "{body}");
        }
        for status in [400, 403, 429, 500, 502, 503] {
            assert!(!neutral(status, r#"{"error":{"message":"x"}}"#), "{status}");
        }
        let mut quota = upstream(501, "limit");
        quota.scope = FailureScope::Credential;
        quota.status = 429;
        assert!(!is_count_endpoint_missing(&quota, "claude-x"), "a credential quota");
    }

    #[test]
    // Product policy: Retry classification is a local scheduling policy: request faults stay request-local, transient transport failures may retry, and sourced provider evidence takes precedence.
    fn request_faults_are_distinguished_by_status_and_provider_body() {
        // Anthropic's invalid_request_error envelope is a request fault even on 500.
        assert!(is_request_invalid(&upstream(
            500,
            r#"{"type":"error","error":{"type":"invalid_request_error"}}"#
        )));
        // 429/402 stay credential failures whatever the body says.
        assert!(!is_request_invalid(&upstream(
            429,
            r#"{"error":{"type":"invalid_request_error"}}"#
        )));
        // 401 authentication_error is a credential failure.
        assert!(!is_request_invalid(&upstream(
            401,
            r#"{"error":{"type":"authentication_error"}}"#
        )));
        // An upstream 404 marked Request by the executor is not a request fault in Go.
        assert!(!is_request_invalid(&upstream(404, "not found")));
        // Except Claude's missing thread state (v8.0.27 TestIsRequestFault cases): only
        // the client can recover, by replaying the conversation.
        const THREAD: &str = "No thread state was found for the requested previous_message_id. Replay the full conversation with thread create to start a new Thread.";
        let json = format!(r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}"}}}}"#);
        assert!(is_request_invalid(&upstream(404, &json)));
        assert!(is_request_invalid(&upstream(404, THREAD)));
        assert!(!is_request_invalid(&upstream(
            404,
            r#"{"error":{"type":"not_found_error","message":"Not Found"}}"#
        )));
        assert!(!is_request_fault(500, &json));
        assert!(is_request_invalid(&upstream(422, "bad")));
        // #313: a 405 is about the endpoint, and Cloudflare's plain-text 1010 about the
        // client's signature. Any other 403 stays the credential's.
        for (status, body, fault) in [
            (405, "Method Not Allowed", true),
            (405, "", true),
            (405, r#"{"error":{"code":"model_not_found"}}"#, true),
            (405, "<title>Just a moment...</title> cloudflare", false),
            (403, "error code: 1010", true),
            (403, " error code: 1010\r\n", true),
            (403, "error code: 10100", false),
            (403, "error code: 1020", false),
            (403, "blocked, error code: 1010", false),
            (403, r#"{"error":"error code: 1010"}"#, false),
            (403, r#""error code: 1010""#, false),
            (
                403,
                "<title>Just a moment...</title> cloudflare error code: 1010",
                false,
            ),
            (503, "error code: 1010", false),
        ] {
            let e = upstream(status, body);
            assert_eq!(is_request_invalid(&e), fault, "{status} {body}");
            assert_eq!(skips_cooldown(&e), fault, "{status} {body}");
        }
        // Model-not-found is a capability mismatch, even on 400.
        assert!(!is_request_invalid(&upstream(
            400,
            r#"{"error":{"code":"model_not_found"}}"#
        )));
        assert!(!is_request_invalid(&upstream(400, "invalid_grant")));
        // A local Request error (no upstream headers) is explicit.
        assert!(is_request_invalid(&ExecError::local(
            501,
            FailureScope::Request,
            "not supported"
        )));
        let transport = ExecError::local(502, FailureScope::Transport, "reset");
        assert!(!is_request_invalid(&transport) && is_retry_round(&transport));
        assert_eq!(response_status(&transport), 500);
    }

    /// FP2 (#116): the Codex executor's sourced reading decides ahead of Go's rules, and
    /// only where the executor set it. A terminal rejection stops the request without a
    /// cooldown or a token refresh, though its 403 is otherwise a credential retry round
    /// and its body names no Go request fault. A retryable `context_length_exceeded` on a
    /// 5xx is no request fault, beside Anthropic's type or not, and fails over on the
    /// compact route too.
    #[test]
    fn sourced_codex_readings_decide_before_go() {
        let sourced = |status: u16, body: &str, s: SourcedFault| {
            let mut e = upstream(status, body);
            e.sourced = Some(s);
            e
        };
        for (status, body) in [
            (403, r#"{"error":{"code":"inference_hook_denied"}}"#),
            (403, r#"{"detail":{"code":"invalid_workspace_selected"}}"#),
            (403, ""),
            (400, r#"{"error":{"code":"content_policy_violation"}}"#),
            // Even a body that names a 401: a sourced rejection never refreshes.
            (403, "status 401 401 Unauthorized"),
        ] {
            let e = sourced(status, body, SourcedFault::RequestTerminal);
            assert_eq!(sourced_request_fault(&e), Some(true), "{status} {body}");
            assert!(is_request_invalid(&e) && skips_cooldown(&e), "{status} {body}");
            assert!(!is_unauthorized(&e), "{status} {body}: no token refresh");
            assert!(is_compact_fault(&e), "{status} {body}");
        }
        for body in [
            r#"{"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}"#,
            r#"{"error":{"code":"context_length_exceeded","type":"invalid_request_error"}}"#,
        ] {
            for status in [403, 413, 500, 503] {
                let e = sourced(status, body, SourcedFault::Retryable);
                assert_eq!(sourced_request_fault(&e), Some(false));
                assert!(
                    !is_request_invalid(&e) && is_retry_round(&e) == (status != 413),
                    "{status} {body}"
                );
                assert!(!skips_cooldown(&e), "{status} {body}");
                assert!(!is_compact_fault(&e), "{status} {body}");
            }
        }
    }

    /// FP2 controls: a failure without a sourced reading, which every other provider's
    /// executor reports (Claude, xAI, Meta), uses the local fallback policy. Bodies the
    /// Codex executor reads as terminal rejections stay ordinary failures there: a 403
    /// rejection code is a credential retry round with a cooldown, and a context-labelled
    /// 5xx is a request fault.
    #[test]
    // Product policy: Retry classification is a local scheduling policy: request faults stay request-local, transient transport failures may retry, and sourced provider evidence takes precedence.
    fn unsourced_failures_use_the_local_fallback_policy() {
        for (status, body) in [
            (403, r#"{"error":{"code":"inference_hook_denied"}}"#),
            (403, r#"{"error":{"code":"access_program_not_enabled"}}"#),
            (403, r#"{"detail":{"code":"invalid_workspace_selected"}}"#),
        ] {
            let e = upstream(status, body);
            assert_eq!(sourced_request_fault(&e), None);
            assert!(
                !is_request_invalid(&e) && is_retry_round(&e) && !skips_cooldown(&e),
                "{body}"
            );
            assert!(!is_request_fault(status, body), "{body}");
        }
        for status in [500, 502, 503, 504] {
            for body in [
                r#"{"error":{"code":"context_length_exceeded"}}"#,
                r#"{"type":"error","error":{"type":"invalid_request_error","code":"context_length_exceeded"}}"#,
            ] {
                assert!(is_request_fault(status, body), "{status} {body}: context code rule");
                assert!(is_request_invalid(&upstream(status, body)), "{status} {body}");
            }
        }
        // A context or content-policy code on a 400 is a request fault; a bare 503 is not.
        assert!(is_request_fault(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#
        ));
        assert!(is_request_fault(
            400,
            r#"{"error":{"code":"content_policy_violation"}}"#
        ));
        assert!(!is_request_fault(503, "unavailable"));
    }

    #[test]
    // Product policy: Retry classification is a local scheduling policy: request faults stay request-local, transient transport failures may retry, and sourced provider evidence takes precedence.
    fn special_provider_errors_have_explicit_categories() {
        assert!(is_model_support(404, "The model is not supported for this account"));
        assert!(!is_model_support(500, "model not supported"));
        assert!(!is_model_support(
            500,
            r#"{"error":{"type":"not_found_error","message":"model: claude-x"}}"#
        ));
        assert!(explicit_model_not_found(
            r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-x"}}"#,
            "claude-x"
        ));
        assert!(explicit_model_not_found(
            r#"{"error":{"message":"The model `gpt-9` does not exist"}}"#,
            "gpt-9"
        ));
        assert!(!explicit_model_not_found(
            r#"{"error":{"message":"model field missing in request body"}}"#,
            ""
        ));
        assert!(is_invalid_grant(400, r#"{"error":"invalid_grant"}"#));
        assert!(!is_invalid_grant(403, "invalid_grant"));
        assert!(is_cloudflare(403, "<title>Just a moment...</title> cloudflare"));
        assert!(!is_cloudflare(503, "challenge-platform"));
        let count_404 = upstream(404, "Not Found");
        assert!(is_count_endpoint_missing(&count_404, "claude-x(high)"));
        assert!(!is_count_endpoint_missing(
            &upstream(404, r#"{"error":{"code":"model_not_found"}}"#),
            "claude-x"
        ));
        assert!(is_compact_fault(&upstream(404, "nope")) && is_compact_neutral(&upstream(404, "nope")));
        assert!(!is_compact_neutral(&upstream(429, "quota")));
        let mut empty = upstream(500, "");
        empty.body = Bytes::new();
        assert_eq!(error_text(&empty), "status 500");
    }
}
