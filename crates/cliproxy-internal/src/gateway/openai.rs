//! OpenAI routes: Chat Completions, legacy Completions, Responses and compact
//! (sdk/api/handlers/openai/openai_handlers.go, openai_responses_handlers.go).

use crate::text::GoStr;
use std::sync::Arc;

use crate::execution::{Caller, ExecError, Operation};
use crate::format::Format;
use axum::Extension;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{MatchedPath, OriginalUri, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::Value;

use crate::gateway::claude::{alt, peek, read_failed};
use crate::gateway::dispatch::{self, Call, Done};
use crate::gateway::errors;
use crate::gateway::gojson;
use crate::gateway::request_body;
use crate::gateway::respond::{self, Writer};
use crate::protocol::json_output::Object;
use crate::runtime::Runtime;

struct Request {
    caller: Caller,
    peer: Option<std::net::SocketAddr>,
    query: String,
    headers: HeaderMap,
    path: String,
}

fn call(
    req: Request,
    entry: Format,
    model: String,
    body: Bytes,
    stream: bool,
    alt: Option<String>,
    native: Option<Arc<dispatch::NativeRequest>>,
) -> Call {
    Call {
        entry,
        response: entry,
        operation: Operation::Generate,
        model,
        body,
        stream,
        alt,
        headers: req.headers,
        caller: req.caller,
        forced_provider: None,
        selection_model: None,
        execution_session: None,
        request_path: req.path,
        peer: req.peer,
        native,
        mode: dispatch::CallMode::Ordinary,
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn chat_completions(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    peer: dispatch::Peer,
    matched: Option<MatchedPath>,
    OriginalUri(uri): OriginalUri,
    mut headers: HeaderMap,
    limit: crate::gateway::body_limit::Limit,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let mut body = match body {
        Ok(body) => match request_body::read(&mut headers, body, limit.0) {
            Ok(body) => body,
            Err(response) => return *response,
        },
        Err(rejection) => return read_failed(&rejection),
    };
    let fields = peek(&body);
    let mut stream = fields.get("stream") == Some(&Value::Bool(true));
    // Go converts Responses-shaped payloads sent to this route into Chat Completions.
    // Like Go, the handler ignores the conversion's refusal of an emptied user turn and
    // sends the converted body; a tool output the Chat body cannot carry is refused
    // before any upstream request, as a translation refusal is on every route.
    if responses_shaped(&body) {
        let model = gojson::gjson_string(fields.get("model"));
        body = match crate::translation::responses_to_chat_completions_body(&model, &body, stream) {
            Ok(converted) => Bytes::from(converted),
            Err(refused) => {
                return respond::json(400, "application/json", errors::openai_body(400, &refused.0));
            }
        };
        stream = peek(&body)
            .get("stream")
            .is_some_and(|v| v.as_bool() == Some(true) || truthy(v));
    }
    let model = gojson::gjson_string(peek(&body).get("model"));
    let query = uri.query().unwrap_or_default().to_owned();
    let path = dispatch::route_path(matched.as_ref(), &uri);
    let req = Request {
        caller,
        peer: dispatch::peer(peer),
        query,
        headers,
        path,
    };
    let alt = alt(&req.query);
    let keepalive = respond::keepalive(&rt.config());
    dispatch::serve(
        &rt,
        call(req, Format::OpenAI, model, body, stream, alt, None),
        move |result| async move {
            match result {
                Err(failure) => errors::openai(&failure),
                Ok(Done::Buffered { body, .. }) => respond::json(200, "application/json", body),
                Ok(Done::Stream { first, rest, .. }) => {
                    respond::sse(respond::stream(first, rest, ChatSse::new(false), keepalive))
                }
            }
        },
    )
    .await
}

/// gjson `Bool()` on a non-boolean value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => matches!(s.as_str(), "1" | "t" | "T" | "TRUE" | "true" | "True"),
        _ => false,
    }
}

/// Go `shouldTreatAsResponsesFormat`.
fn responses_shaped(body: &[u8]) -> bool {
    #[derive(serde::Deserialize, Default)]
    struct Keys {
        messages: Option<serde::de::IgnoredAny>,
        input: Option<serde::de::IgnoredAny>,
        instructions: Option<serde::de::IgnoredAny>,
    }
    let keys: Keys = serde_json::from_slice(body).unwrap_or_default();
    keys.messages.is_none() && (keys.input.is_some() || keys.instructions.is_some())
}

#[allow(clippy::too_many_arguments)]
pub async fn completions(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    peer: dispatch::Peer,
    matched: Option<MatchedPath>,
    original: OriginalUri,
    mut headers: HeaderMap,
    limit: crate::gateway::body_limit::Limit,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => match request_body::read(&mut headers, body, limit.0) {
            Ok(body) => body,
            Err(response) => return *response,
        },
        Err(rejection) => return read_failed(&rejection),
    };
    let root: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let stream = root.get("stream") == Some(&Value::Bool(true));
    let chat = match completions_to_chat(&root) {
        Ok(chat) => chat,
        Err(refusal) => return respond::error_detail(400, refusal, "invalid_request_error"),
    };
    let model = gojson::gjson_string(root.get("model"));
    let req = Request {
        caller,
        peer: dispatch::peer(peer),
        query: String::new(),
        headers,
        path: dispatch::route_path(matched.as_ref(), &original.0),
    };
    let keepalive = respond::keepalive(&rt.config());
    dispatch::serve(
        &rt,
        call(req, Format::OpenAI, model, Bytes::from(chat), stream, None, None),
        move |result| async move {
            match result {
                Err(failure) => errors::openai(&failure),
                Ok(Done::Buffered { body, .. }) => {
                    let chat: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    respond::json(200, "application/json", chat_to_completions(&chat))
                }
                Ok(Done::Stream { first, rest, .. }) => {
                    respond::sse(respond::stream(first, rest, ChatSse::new(true), keepalive))
                }
            }
        },
    )
    .await
}

/// strconv.FormatFloat(f, 'f', -1, 64).
fn go_float(v: &Value) -> String {
    let f = match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => 0.0,
    };
    let s = format!("{f}");
    s.strip_suffix(".0").map(str::to_owned).unwrap_or(s)
}

/// gjson `Int()`.
fn go_int(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Value::String(s) => s.trim().parse::<f64>().map(|f| f as i64).unwrap_or(0),
        Value::Bool(b) => i64::from(*b),
        _ => 0,
    }
}

/// The single prompt a legacy Completions request carries, as Chat Completions text.
///
/// The Completions API takes a string, an array of strings, an array of token IDs or
/// an array of token-ID arrays. A flat token-ID array is one prompt; in the other
/// array forms each element is a separate prompt that gets its own choices. One chat turn carries one text prompt, so a one-string array is that
/// string, and several prompts or token IDs are refused instead of being joined or
/// sent as JSON text. A missing, null or empty prompt keeps the default.
fn completion_prompt(prompt: Option<&Value>) -> Result<String, &'static str> {
    let text = match prompt {
        None | Some(Value::Null) => "",
        Some(Value::String(text)) => text,
        Some(Value::Array(items)) => match items.as_slice() {
            [Value::String(text)] => text,
            [] => return Err("`prompt` is an empty array; send a string prompt"),
            items if items.iter().all(Value::is_string) => {
                return Err(
                    "`prompt` holds more than one prompt, which asks for a completion per prompt; \
                     this route sends one prompt per request",
                );
            }
            items if items.iter().all(is_tokens) || items.iter().all(Value::is_number) => {
                return Err("`prompt` holds token IDs, which this route cannot send; send the prompt as text");
            }
            _ => return Err("`prompt` must be a string or an array of strings"),
        },
        Some(_) => return Err("`prompt` must be a string or an array of strings"),
    };
    Ok(if text.is_empty() { "Complete this:" } else { text }.to_owned())
}

/// A token-ID array: one tokenized prompt.
fn is_tokens(v: &Value) -> bool {
    v.as_array().is_some_and(|ids| ids.iter().all(Value::is_number))
}

/// Go `convertCompletionsRequestToChatCompletions` (v8.1.19 9b1484c7 for null fields
/// and integer `logprobs`): a null option is the API default and is left out.
fn completions_to_chat(root: &Value) -> Result<String, &'static str> {
    let prompt = completion_prompt(root.get("prompt"))?;
    let model = gojson::gjson_string(root.get("model"));
    let message = Object::new()
        .str("role", "user")
        .raw("content", &gojson::sjson_string(&prompt))
        .finish_string();
    let mut out = Object::new()
        .raw("model", &gojson::sjson_string(&model))
        .raw("messages", &format!("[{message}]"));
    let get = |k: &str| root.get(k).filter(|v| !v.is_null());
    if let Some(v) = get("max_tokens") {
        out = out.raw("max_tokens", &go_int(v).to_string());
    }
    for key in ["temperature", "top_p", "frequency_penalty", "presence_penalty"] {
        if let Some(v) = get(key) {
            out = out.raw(key, &go_float(v));
        }
    }
    if let Some(v) = get("stop") {
        out = out.raw("stop", &v.to_string());
    }
    if let Some(v) = get("stream") {
        out = out.raw("stream", &truthy(v).to_string());
    }
    // The Completions `logprobs` is a count of the most likely tokens to return beside
    // the sampled one (0 returns only the sampled token's); Chat Completions splits it
    // into `logprobs: true` and `top_logprobs`. An explicit `top_logprobs` wins.
    let mut top_logprobs = get("top_logprobs").map(go_int);
    match get("logprobs") {
        Some(v @ Value::Number(_)) => {
            out = out.raw("logprobs", "true");
            top_logprobs.get_or_insert(go_int(v));
        }
        Some(v) => out = out.raw("logprobs", &truthy(v).to_string()),
        None => {}
    }
    if let Some(n) = top_logprobs {
        out = out.raw("top_logprobs", &n.to_string());
    }
    if let Some(v) = get("echo") {
        out = out.raw("echo", &truthy(v).to_string());
    }
    Ok(out.finish_string())
}

fn completion_head(root: &Value) -> Object {
    Object::new()
        .raw("id", &gojson::sjson_string(&gojson::gjson_string(root.get("id"))))
        .str("object", "text_completion")
        .raw("created", &root.get("created").map_or(0, go_int).to_string())
        .raw("model", &gojson::sjson_string(&gojson::gjson_string(root.get("model"))))
}

/// A Completions `finish_reason`: the Chat reason, or null while a choice is unfinished
/// (a Chat null or empty reason; Go v8.1.19 9b1484c7).
fn finish_reason(reason: &Value) -> Value {
    match gojson::gjson_string(Some(reason)) {
        r if r.is_empty() || r == "null" => Value::Null,
        r => r.into(),
    }
}

/// The Chat `usage` object; a null `usage` (sent on chunks before the last) is absent.
fn usage(root: &Value) -> Option<&Value> {
    root.get("usage").filter(|u| u.is_object())
}

/// Go `convertChatCompletionsResponseToCompletions`.
fn chat_to_completions(root: &Value) -> String {
    let mut choices = Vec::new();
    for choice in root.get("choices").and_then(Value::as_array).into_iter().flatten() {
        let mut c = serde_json::Map::new();
        c.insert("index".into(), choice.get("index").map_or(0, go_int).into());
        let source = choice.get("message").or_else(|| choice.get("delta"));
        if let Some(content) = source.and_then(|m| m.get("content")) {
            c.insert("text".into(), gojson::gjson_string(Some(content)).into());
        }
        if let Some(reason) = choice.get("finish_reason") {
            c.insert("finish_reason".into(), finish_reason(reason));
        }
        if let Some(logprobs) = choice.get("logprobs") {
            c.insert("logprobs".into(), logprobs.clone());
        }
        choices.push(Value::Object(c));
    }
    let choices = if choices.is_empty() {
        "[]".into()
    } else {
        gojson::sorted(&Value::Array(choices))
    };
    let mut out = completion_head(root).raw("choices", &choices);
    if let Some(usage) = usage(root) {
        out = out.raw("usage", &usage.to_string());
    }
    out.finish_string()
}

/// Go `convertChatCompletionsStreamChunkToCompletions`; `None` drops the chunk.
fn chat_chunk_to_completions(root: &Value) -> Option<String> {
    let chat_choices = root.get("choices").and_then(Value::as_array);
    let has_content = chat_choices.into_iter().flatten().any(|choice| {
        let text = choice
            .get("delta")
            .and_then(|d| d.get("content"))
            .map(|c| gojson::gjson_string(Some(c)));
        let reason = choice.get("finish_reason").map(|r| gojson::gjson_string(Some(r)));
        text.is_some_and(|t| !t.is_empty()) || reason.is_some_and(|r| !r.is_empty() && r != "null")
    });
    if !has_content && usage(root).is_none() {
        return None;
    }
    let mut choices = Vec::new();
    for choice in chat_choices.into_iter().flatten() {
        let mut c = serde_json::Map::new();
        c.insert("index".into(), choice.get("index").map_or(0, go_int).into());
        let text = choice
            .get("delta")
            .and_then(|d| d.get("content"))
            .map(|c| gojson::gjson_string(Some(c)))
            .unwrap_or_default();
        c.insert("text".into(), text.into());
        if let Some(reason) = choice.get("finish_reason") {
            c.insert("finish_reason".into(), finish_reason(reason));
        }
        if let Some(logprobs) = choice.get("logprobs") {
            c.insert("logprobs".into(), logprobs.clone());
        }
        choices.push(Value::Object(c));
    }
    let choices = if choices.is_empty() {
        "[]".into()
    } else {
        gojson::sorted(&Value::Array(choices))
    };
    let mut out = completion_head(root).raw("choices", &choices);
    if let Some(usage) = usage(root) {
        out = out.raw("usage", &usage.to_string());
    }
    Some(out.finish_string())
}

/// Chat Completions SSE: `data:` frames, an error frame, then `data: [DONE]`.
struct ChatSse {
    completions: bool,
    /// A chunk reached the writer (Go's peek loop received one). Go answers a stream
    /// that closes before any with `[DONE]`: `CloseError` lives in `handleStreamResult`.
    delivered: bool,
    /// A written chunk carried a `finish_reason` (Go 97dd9eec `sawFinishReason`).
    finished: bool,
}

impl ChatSse {
    fn new(completions: bool) -> Self {
        ChatSse {
            completions,
            delivered: false,
            finished: false,
        }
    }
}

/// Go `chunkHasFinishReason`: any choice with a non-null, non-empty `finish_reason`.
fn chunk_has_finish_reason(chunk: &[u8]) -> bool {
    let chunk = chunk.trim_ascii();
    let chunk = chunk.strip_prefix(b"data:").map_or(chunk, <[u8]>::trim_ascii);
    crate::protocol::json::get(chunk, "choices")
        .array()
        .iter()
        .any(|choice| !choice.get("finish_reason").bytes().is_empty())
}

impl Writer for ChatSse {
    fn chunk(&mut self, event: Bytes) -> Vec<Bytes> {
        // Set before the legacy conversion: a first chunk it drops still started the stream.
        self.delivered = true;
        if !self.completions {
            self.finished |= chunk_has_finish_reason(&event);
            return vec![respond::ensure_frame(event)];
        }
        let frame = respond::ensure_frame(event);
        let Some(payload) = crate::translation::sse::frame_data(&frame) else {
            return Vec::new();
        };
        let Ok(root) = serde_json::from_slice::<Value>(&payload) else {
            return Vec::new();
        };
        let Some(converted) = chat_chunk_to_completions(&root) else {
            return Vec::new();
        };
        self.finished |= chunk_has_finish_reason(converted.as_bytes());
        vec![Bytes::from(format!("data: {converted}\n\n"))]
    }

    fn error(&mut self, error: &ExecError) -> Vec<Bytes> {
        let status = crate::runtime::classify::response_status(error);
        let body = errors::openai_body(status, &crate::runtime::classify::error_text(error));
        vec![Bytes::from(format!("data: {body}\n\n"))]
    }

    fn end(&mut self) -> Vec<Bytes> {
        // Go 97dd9eec: a stream that closes cleanly before any chunk carried a
        // finish_reason was truncated; report it instead of completing with [DONE].
        if self.delivered && !self.finished {
            let body = errors::openai_body(502, "upstream stream closed before any chunk carried finish_reason");
            return vec![Bytes::from(format!("data: {body}\n\n"))];
        }
        vec![Bytes::from_static(b"data: [DONE]\n\n")]
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn responses(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    peer: dispatch::Peer,
    matched: Option<MatchedPath>,
    original: OriginalUri,
    mut headers: HeaderMap,
    limit: crate::gateway::body_limit::Limit,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => match request_body::read(&mut headers, body, limit.0) {
            Ok(body) => body,
            Err(response) => return *response,
        },
        Err(rejection) => return read_failed(&rejection),
    };
    // Go `prepareCodexMultiAgentV2Tools` then `prepareCodexOrphanDelegation`.
    let settings = crate::protocol::codex_client::Settings::from_config(&rt.config());
    // The spawn_agent model list comes from the Codex client catalog.
    // Cost: one header check, then one atomic load, per request.
    if crate::protocol::codex_client::multi_agent_client(&headers, settings.optimize_multi_agent_v2) {
        crate::gateway::model_updater::codex_client_catalog_wanted();
    }
    // A native Codex attempt gets the client's own bytes (#23); the rewrite below is for
    // every other provider.
    let path = dispatch::route_path(matched.as_ref(), &original.0);
    let native = dispatch::NativeRequest::new(body.clone(), headers.clone(), path.clone());
    // A body the preparation leaves alone keeps the client's buffer, so a native request
    // holds one copy of its body, not two (#29).
    let body =
        match crate::protocol::codex_client::prepare_responses_request_if_changed(&headers, &body, &settings, || {
            crate::gateway::codex_models::spawn_agent_models(&rt)
        }) {
            Some(prepared) => Bytes::from(prepared),
            None => body,
        };
    let fields = peek(&body);
    let stream = fields.get("stream") == Some(&Value::Bool(true));
    let model = gojson::gjson_string(fields.get("model"));
    let codex_client = crate::protocol::codex_client::is_codex_responses_client(&headers);
    let req = Request {
        caller,
        peer: dispatch::peer(peer),
        query: String::new(),
        headers,
        path,
    };
    let keepalive = respond::keepalive(&rt.config());
    dispatch::serve(
        &rt,
        call(
            req,
            Format::OpenAIResponse,
            model,
            body,
            stream,
            None,
            Some(native.clone()),
        ),
        move |result| async move {
            match result {
                Err(failure) if stream => {
                    let mut failure = failure;
                    // Go sanitizes initial streaming errors unless they are direct responses.
                    if failure.direct().is_none() {
                        let status = failure.status();
                        let text = sanitize_error_text(status, &failure.text());
                        failure = dispatch::Failure::Exec(ExecError::local(
                            status,
                            crate::execution::FailureScope::Request,
                            text,
                        ));
                    }
                    errors::openai(&failure)
                }
                Err(failure) => errors::openai(&failure),
                Ok(Done::Buffered { body, .. }) => respond::json(200, "application/json", body),
                // A native Codex answer: the upstream's events, byte for byte.
                Ok(Done::Stream { first, rest, .. }) if native.served() => {
                    respond::sse(respond::stream(first, rest, NativeSse, keepalive))
                }
                Ok(Done::Stream { first, mut rest, .. }) => {
                    // Go commits only once a data frame (or a terminal error) is ready.
                    let mut framer = ResponsesSse::new(codex_client);
                    let mut ready = first.map(|f| framer.chunk(f)).unwrap_or_default();
                    while framer.data_frames == 0 && framer.terminal_error.is_none() {
                        let next = futures_util::StreamExt::next(&mut rest).await;
                        if let Some(Ok(event)) = next {
                            ready.extend(framer.chunk(event));
                            continue;
                        }
                        // Go flushes the framer before deciding: a pending data frame
                        // commits the stream, which then ends with the error or the end.
                        ready.extend(framer.flush());
                        if framer.data_frames > 0 {
                            let tail = futures_util::StreamExt::boxed(futures_util::stream::iter(next));
                            return respond::sse(respond::resume(ready, tail, framer, keepalive));
                        }
                        match next {
                            Some(Ok(_)) => unreachable!("handled above"),
                            Some(Err(error)) => {
                                let status = crate::runtime::classify::response_status(&error);
                                let text = sanitize_error_text(status, &crate::runtime::classify::error_text(&error));
                                let failure = dispatch::Failure::Exec(ExecError::local(
                                    status,
                                    crate::execution::FailureScope::Request,
                                    text,
                                ));
                                return errors::openai(&failure);
                            }
                            None => {
                                let failure = dispatch::Failure::Exec(ExecError::local(
                                    502,
                                    crate::execution::FailureScope::Request,
                                    "upstream stream closed before first payload",
                                ));
                                return errors::openai(&failure);
                            }
                        }
                    }
                    respond::sse(respond::resume(ready, rest, framer, keepalive))
                }
            }
        },
    )
    .await
}

/// Go `responsesStreamErrorText`: sensitive values redacted, long text truncated, JSON
/// errors reduced to their `error` object.
pub(crate) fn sanitize_error_text(status: u16, text: &str) -> String {
    let trimmed = gojson::trim(text);
    let trimmed = if trimmed.is_empty() {
        gojson::status_text(status)
    } else {
        trimmed
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(trimmed) else {
        return truncate(&redact(trimmed), 2048);
    };
    let error = root.get("error").filter(|e| e.is_object()).or_else(|| {
        root.get("response")
            .and_then(|r| r.get("error"))
            .filter(|e| e.is_object())
    });
    if let Some(error) = error {
        let mut out = serde_json::Map::new();
        out.insert("error".into(), sanitize_node(error));
        if let Some(seq) = root.get("sequence_number") {
            out.insert("sequence_number".into(), seq.clone());
        }
        return gojson::sorted(&Value::Object(out));
    }
    gojson::sorted(&sanitize_node(&Value::Object(root)))
}

fn sensitive_key(key: &str) -> bool {
    let k = key.trim().go_lower().replace('-', "_");
    if ["tokens", "token_count", "token_limit", "token_usage"]
        .iter()
        .any(|s| k.contains(s))
    {
        return false;
    }
    matches!(
        k.as_str(),
        "authorization"
            | "secret"
            | "password"
            | "passwd"
            | "api_key"
            | "apikey"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "session_token"
            | "api_token"
            | "client_secret"
            | "client_key"
    ) || ["_secret", "_password", "_api_key", "_token"]
        .iter()
        .any(|s| k.ends_with(s))
}

fn sanitize_node(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(truncate(&redact(s), 2048)),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if sensitive_key(k) {
                            "[REDACTED]".into()
                        } else {
                            sanitize_node(v)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(sanitize_node).collect()),
        other => other.clone(),
    }
}

fn redact(text: &str) -> String {
    static VALUE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)((?:"?(?:api[_-]?key|access[_-]?token|token|authorization|secret)"?)\s*[=:]\s*"?)([^\s"&,;}]+)"#,
        )
        .unwrap()
    });
    static BEARER: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").unwrap());
    let text = VALUE.replace_all(text, "${1}[REDACTED]");
    BEARER.replace_all(&text, "Bearer [REDACTED]").into_owned()
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}

fn stream_error_class(status: u16) -> (&'static str, &'static str) {
    match status {
        401 => ("invalid_api_key", "invalid_request_error"),
        403 => ("insufficient_quota", "invalid_request_error"),
        429 => ("rate_limit_exceeded", "invalid_request_error"),
        404 => ("model_not_found", "invalid_request_error"),
        408 => ("request_timeout", "server_error"),
        500.. => ("internal_server_error", "server_error"),
        400.. => ("invalid_request_error", "invalid_request_error"),
        _ => ("unknown_error", "invalid_request_error"),
    }
}

/// Go `applyOpenAIResponsesNestedErrorCode` (v8.0.67 43f27e3a). Anthropic reports a
/// prompt over the context window as an `invalid_request_error` whose message starts
/// with `prompt is too long`, with no code; Responses clients such as Codex key their
/// context-window handling on `context_length_exceeded`. A code the error already has
/// is kept.
fn with_overflow_code(mut detail: Value) -> Value {
    let has_code = match detail.get("code") {
        None | Some(Value::Null) => false,
        Some(Value::String(code)) => !gojson::trim(code).is_empty(),
        Some(_) => true,
    };
    if !has_code
        && detail.get("type").and_then(Value::as_str) == Some("invalid_request_error")
        && detail
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with("prompt is too long"))
    {
        detail["code"] = "context_length_exceeded".into();
    }
    detail
}

/// Go `openAIResponsesStreamErrorDetail`.
fn stream_error_detail(status: u16, text: &str) -> Value {
    let (mut code, kind) = stream_error_class(status);
    let mut message = gojson::trim(text).to_owned();
    if message.is_empty() {
        message = gojson::status_text(status).into();
    }
    let payload = serde_json::from_str::<Value>(gojson::trim(text))
        .ok()
        .filter(Value::is_object);
    let code_owned;
    if let Some(p) = &payload {
        if let Some(e) = p.get("error").filter(|e| e.is_object()) {
            return with_overflow_code(e.clone());
        }
        if let Some(e) = p.get("response").and_then(|r| r.get("error")).filter(|e| e.is_object()) {
            return with_overflow_code(e.clone());
        }
        if let Some(m) = p
            .get("message")
            .and_then(Value::as_str)
            .filter(|m| !m.trim().is_empty())
        {
            message = m.trim().to_owned();
        }
        if let Some(c) = p.get("code").filter(|c| !c.is_null()) {
            code_owned = gojson::trim(&gojson::gjson_string(Some(c))).to_owned();
            code = &code_owned;
        }
    }
    let mut detail = serde_json::json!({"type": kind, "code": code, "message": message, "param": null});
    if let Some(p) = &payload {
        if let Some(t) = p
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != "error")
        {
            detail["type"] = t.into();
        }
        if let Some(param) = p.get("param") {
            detail["param"] = param.clone();
        }
    }
    detail
}

/// gjson `Get(text, "sequence_number").Int()`, when present.
fn sequence_from(text: &str) -> Option<i64> {
    let seq = crate::protocol::json::get(text.as_bytes(), "sequence_number");
    seq.exists().then(|| seq.int())
}

/// Go `BuildOpenAIResponsesStreamErrorChunk` / `...FailedChunk` as an SSE frame.
fn stream_error_frame(codex: bool, status: u16, text: &str, seq: i64, lead: bool) -> Bytes {
    let seq = sequence_from(text).unwrap_or(seq).max(0);
    let detail = gojson::sorted(&stream_error_detail(status, text));
    let lead = if lead { "\n" } else { "" };
    if codex {
        let response = Object::new()
            .str("status", "failed")
            .raw("error", &detail)
            .finish_string();
        let chunk = Object::new()
            .str("type", "response.failed")
            .raw("sequence_number", &seq.to_string())
            .raw("response", &response)
            .finish_string();
        Bytes::from(format!("{lead}event: response.failed\ndata: {chunk}\n\n"))
    } else {
        let chunk = Object::new()
            .str("type", "error")
            .raw("error", &detail)
            .raw("sequence_number", &seq.to_string())
            .finish_string();
        Bytes::from(format!("{lead}event: error\ndata: {chunk}\n\n"))
    }
}

/// A native Codex stream (#23): every upstream event is written as it arrived. A
/// failure after the stream started ends it without a local event, so a truncated
/// response stays visible as one.
struct NativeSse;

impl Writer for NativeSse {
    fn chunk(&mut self, event: Bytes) -> Vec<Bytes> {
        vec![event]
    }
    fn error(&mut self, _: &ExecError) -> Vec<Bytes> {
        Vec::new()
    }
    fn end(&mut self) -> Vec<Bytes> {
        Vec::new()
    }
}

/// Go `responsesSSEFramer`: join executor chunks at the HTTP boundary, after interceptors.
struct ResponsesSse {
    framer: crate::translation::stream::ResponsesFramer,
    codex: bool,
    data_frames: i64,
    last_event: String,
    terminal_event: String,
    terminal_error: Option<(u16, String)>,
    output: std::collections::BTreeMap<i64, String>,
    unindexed: Vec<String>,
}

impl ResponsesSse {
    fn new(codex: bool) -> Self {
        Self {
            framer: Default::default(),
            codex,
            data_frames: 0,
            last_event: String::new(),
            terminal_event: String::new(),
            terminal_error: None,
            output: Default::default(),
            unindexed: Vec::new(),
        }
    }

    fn private(&self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || matches!(name, "response.failed" | "response.error" | "error") {
            return false;
        }
        name.starts_with("responsesapi.")
            || if self.codex {
                name == "codex.rate_limits"
            } else {
                name.starts_with("codex.")
            }
    }

    /// Go `repairFrame`: drops private events, rewrites error payloads, records output
    /// items and restores them into an empty `response.completed` output.
    fn repair(&mut self, frame: Bytes) -> Option<Bytes> {
        use crate::protocol::json;
        let event = respond::event_name(&frame);
        if !event.is_empty() && self.private(&event) {
            return None;
        }
        let Some(payload) = crate::translation::sse::frame_data(&frame).filter(|p| !p.is_empty()) else {
            return Some(frame);
        };
        if payload.as_ref() == b"[DONE]" {
            self.data_frames += 1;
            return Some(frame);
        }
        if !json::valid(&payload) {
            return Some(frame);
        }
        let kind = json::get(&payload, "type").str().into_owned();
        if self.private(&event) || self.private(&kind) {
            return None;
        }
        self.data_frames += 1;
        // A Codex client gets the upstream's context-window failure unchanged, as the
        // terminal event Codex compacts on; the executor's error after it only ends the
        // attempt. Go v8.0.35 rewrites it (docs/DIFFERENCES-FROM-GO.md).
        if self.codex && crate::protocol::codex_client::is_context_window_failure(&payload) {
            self.last_event = "response.failed".into();
            self.terminal_event = "response.failed".into();
            return Some(frame);
        }
        let has_error = ["error", "response.error"].iter().any(|p| {
            let r = json::get(&payload, p);
            r.exists() && r.kind != json::Kind::Null
        }) || (json::get(&payload, "code").exists() && json::get(&payload, "message").exists());
        let error_event = |t: &str| matches!(t, "response.failed" | "response.error" | "error");
        let terminal = |t: &str| {
            matches!(
                t,
                "response.completed"
                    | "response.incomplete"
                    | "response.failed"
                    | "response.done"
                    | "response.error"
                    | "error"
            )
        };
        if error_event(&kind) || has_error {
            if !kind.is_empty() {
                self.last_event = kind.clone();
            }
            return Some(self.error_payload(&payload));
        }
        let terminal_name = terminal(&event);
        let mismatched_terminal = terminal_name && !kind.is_empty() && !terminal(&kind);
        let event_type = if (terminal_name && !mismatched_terminal) || kind.is_empty() {
            event.as_str()
        } else {
            kind.as_str()
        };
        if !event_type.is_empty() {
            event_type.clone_into(&mut self.last_event);
        }
        if error_event(event_type) {
            return Some(self.error_payload(&payload));
        }
        if terminal(event_type) {
            event_type.clone_into(&mut self.terminal_event);
        }
        match event_type {
            "response.output_item.done" => {
                let item = json::get(&payload, "item");
                if item.is_object() && !item.get("type").str().is_empty() {
                    let raw = String::from_utf8_lossy(item.raw()).into_owned();
                    let index = json::get(&payload, "output_index");
                    if index.exists() {
                        self.output.insert(index.int(), raw);
                    } else {
                        self.unindexed.push(raw);
                    }
                }
            }
            "response.completed" if !self.output.is_empty() || !self.unindexed.is_empty() => {
                let output = json::get(&payload, "response.output");
                if output.exists() && (!output.is_array() || !output.array().is_empty()) {
                    return Some(frame);
                }
                let items: Vec<&str> = self
                    .output
                    .values()
                    .map(String::as_str)
                    .chain(self.unindexed.iter().map(String::as_str))
                    .collect();
                let Ok(repaired) = json::try_set_raw(&payload, "response.output", format!("[{}]", items.join(",")))
                else {
                    return Some(frame);
                };
                if repaired.as_slice() != payload.as_ref() {
                    return Some(frame_with_data(&frame, &repaired));
                }
            }
            _ => {}
        }
        if mismatched_terminal {
            return Some(frame_with_event(&frame, event_type));
        }
        Some(frame)
    }

    /// Go `repairErrorPayload`.
    fn error_payload(&mut self, payload: &[u8]) -> Bytes {
        use crate::protocol::json;
        let status = [
            "status",
            "status_code",
            "error.status",
            "error.status_code",
            "response.error.status",
            "response.error.status_code",
        ]
        .iter()
        .map(|p| json::get(payload, p).int())
        .find(|s| (400..=599).contains(s))
        .unwrap_or(502) as u16;
        let text = sanitize_error_text(status, &String::from_utf8_lossy(payload));
        self.terminal_error = Some((status, text.clone()));
        self.terminal_event = if self.codex {
            "response.failed".into()
        } else {
            "error".into()
        };
        let own = json::get(payload, "sequence_number");
        let seq = if own.exists() {
            own.int()
        } else {
            sequence_from(&text).unwrap_or((self.data_frames - 1).max(0))
        };
        stream_error_frame(self.codex, status, &text, seq, false)
    }
}

/// Go `responsesSSEFrameWithData`: the frame's non-data lines, then the payload's lines
/// as `data:` lines.
fn frame_with_data(frame: &[u8], payload: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(frame.len() + payload.len());
    for line in frame.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() || trimmed.starts_with(b"data:") {
            continue;
        }
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    for line in payload.split(|&b| b == b'\n') {
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.push(b'\n');
    Bytes::from(out)
}

/// Replace the event name while preserving the data and other SSE fields.
fn frame_with_event(frame: &[u8], name: &str) -> Bytes {
    let mut out = Vec::with_capacity(frame.len() + name.len());
    if !name.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
        out.extend_from_slice(b"event: ");
        out.extend_from_slice(name.as_bytes());
        out.push(b'\n');
    }
    for line in frame.split_inclusive(|&byte| byte == b'\n') {
        let field = line.trim_ascii();
        if field != b"event" && !field.starts_with(b"event:") {
            out.extend_from_slice(line);
        }
    }
    Bytes::from(out)
}

impl ResponsesSse {
    /// Go `responsesSSEFramer.Flush`: the pending frame, repaired, if any.
    fn flush(&mut self) -> Vec<Bytes> {
        self.framer
            .flush()
            .into_iter()
            .filter_map(|frame| self.repair(frame))
            .collect()
    }
}

impl Writer for ResponsesSse {
    fn chunk(&mut self, event: Bytes) -> Vec<Bytes> {
        if !self.terminal_event.is_empty() {
            return Vec::new();
        }
        let event = if event.trim_ascii_start().starts_with(b"{") {
            respond::ensure_frame(event)
        } else {
            event
        };
        self.framer
            .write(&event)
            .into_iter()
            .filter_map(|frame| self.repair(frame))
            .collect()
    }

    fn stopped(&self) -> bool {
        self.terminal_error.is_some()
    }

    fn error(&mut self, error: &ExecError) -> Vec<Bytes> {
        let mut out = self.flush();
        if !self.terminal_event.is_empty() {
            return out;
        }
        let status = crate::runtime::classify::response_status(error);
        let text = sanitize_error_text(status, &crate::runtime::classify::error_text(error));
        out.push(stream_error_frame(self.codex, status, &text, self.data_frames, true));
        out
    }

    fn end(&mut self) -> Vec<Bytes> {
        let mut out = self.flush();
        if self.terminal_error.is_some() || !self.terminal_event.is_empty() {
            out.push(Bytes::from_static(b"\n"));
            return out;
        }
        let last = if self.last_event.is_empty() {
            "none"
        } else {
            &self.last_event
        };
        let text = format!("upstream stream closed before a terminal event (last event: {last})");
        out.push(stream_error_frame(self.codex, 502, &text, self.data_frames, true));
        out
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn compact(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    peer: dispatch::Peer,
    matched: Option<MatchedPath>,
    original: OriginalUri,
    mut headers: HeaderMap,
    limit: crate::gateway::body_limit::Limit,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => match request_body::read(&mut headers, body, limit.0) {
            Ok(body) => body,
            Err(response) => return *response,
        },
        Err(rejection) => return read_failed(&rejection),
    };
    // A native Codex attempt gets the client's own bytes (#23), before the rewrites below.
    let path = dispatch::route_path(matched.as_ref(), &original.0);
    let native = dispatch::NativeRequest::new(body.clone(), headers.clone(), path.clone());
    // Go `prepareCodexOrphanDelegation` (compact skips the multi-agent tool step).
    let settings = crate::protocol::codex_client::Settings::from_config(&rt.config());
    let mut body = Bytes::from(crate::protocol::codex_client::rewrite_orphan_delegation_input(
        &headers,
        &body,
        settings.orphan_delegation,
    ));
    let fields = peek(&body);
    match fields.get("stream") {
        Some(Value::Bool(true)) => {
            return respond::error_detail(
                400,
                "Streaming not supported for compact responses",
                "invalid_request_error",
            );
        }
        Some(_) => {
            if let Ok(updated) = crate::protocol::json::try_delete(&body, "stream") {
                body = Bytes::from(updated);
            }
        }
        None => {}
    }
    let model = gojson::gjson_string(fields.get("model"));
    let req = Request {
        caller,
        peer: dispatch::peer(peer),
        query: String::new(),
        headers,
        path,
    };
    let call = call(
        req,
        Format::OpenAIResponse,
        model,
        body,
        false,
        Some("responses/compact".into()),
        Some(native),
    );
    dispatch::serve(&rt, call, |result| async move {
        match result {
            Err(failure) => errors::openai(&failure),
            Ok(Done::Buffered { body, .. }) => respond::json(200, "application/json", body),
            Ok(Done::Stream { .. }) => unreachable!("non-stream calls are buffered"),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_json(actual: impl AsRef<str>, expected: &str) {
        assert_eq!(
            serde_json::from_str::<Value>(actual.as_ref()).unwrap(),
            serde_json::from_str::<Value>(expected).unwrap()
        );
    }

    fn to_chat(body: &str) -> Result<Value, &'static str> {
        let root: Value = serde_json::from_str(body).unwrap();
        completions_to_chat(&root).map(|chat| serde_json::from_str(&chat).unwrap())
    }

    #[test]
    fn completions_requests_map_prompt_options_and_streaming() {
        let root: Value = serde_json::from_str(
            r#"{"model":"m","prompt":"hi <b>","max_tokens":5,"temperature":1,"top_p":0.25,"stop":["\n"],"stream":true,"echo":false}"#,
        )
        .unwrap();
        assert_json(
            completions_to_chat(&root).unwrap(),
            r#"{"model":"m","messages":[{"role":"user","content":"hi <b>"}],"max_tokens":5,"temperature":1,"top_p":0.25,"stop":["\n"],"stream":true,"echo":false}"#,
        );
        let empty: Value = serde_json::from_str(r#"{"model":"m"}"#).unwrap();
        assert!(
            completions_to_chat(&empty)
                .unwrap()
                .contains(r#""content":"Complete this:""#)
        );
    }

    /// The Completions API's `prompt` forms: a string, an array of strings, an array of
    /// token IDs or an array of token-ID arrays, where each array element is one prompt.
    #[test]
    fn completions_prompts_carry_one_text_prompt_and_refuse_the_rest() {
        let accepted = [
            (r#""def fib(n):""#, "def fib(n):"),
            (r#"["def fib(n):"]"#, "def fib(n):"),
            // Text that looks like JSON stays text.
            (r#""[\"a\", \"b\"]""#, r#"["a", "b"]"#),
            (r#"["{\"k\": 1}"]"#, r#"{"k": 1}"#),
            (r#""""#, "Complete this:"),
            (r#"[""]"#, "Complete this:"),
            ("null", "Complete this:"),
        ];
        for (prompt, content) in accepted {
            let chat = to_chat(&format!(r#"{{"model":"m","prompt":{prompt}}}"#)).unwrap();
            assert_eq!(
                chat["messages"],
                serde_json::json!([{"role": "user", "content": content}]),
                "{prompt}"
            );
        }
        let refused = [
            (r#"["a","b"]"#, "more than one prompt"),
            (r#"["","hello"]"#, "more than one prompt"),
            ("[]", "empty array"),
            ("[1212, 318]", "token IDs"),
            ("[[1212, 318]]", "token IDs"),
            ("[[1212], [318]]", "token IDs"),
            (r#"["a", 1]"#, "string or an array of strings"),
            (r#"[["a"]]"#, "string or an array of strings"),
            ("[null]", "string or an array of strings"),
            ("7", "string or an array of strings"),
            ("true", "string or an array of strings"),
            (r#"{"text":"a"}"#, "string or an array of strings"),
        ];
        for (prompt, reason) in refused {
            let refusal = to_chat(&format!(r#"{{"model":"m","prompt":{prompt}}}"#)).unwrap_err();
            assert!(refusal.contains(reason), "{prompt}: {refusal}");
            assert!(
                !refusal.contains(prompt),
                "{prompt}: the refusal names no prompt content"
            );
        }
    }

    /// Every optional Completions parameter is nullable; null is the API default.
    #[test]
    fn completions_null_options_are_left_out() {
        let chat = to_chat(
            r#"{"model":"m","prompt":"hi","max_tokens":null,"temperature":null,"top_p":null,"frequency_penalty":null,"presence_penalty":null,"stop":null,"stream":null,"logprobs":null,"top_logprobs":null,"echo":null}"#,
        )
        .unwrap();
        assert_eq!(
            chat,
            serde_json::json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]})
        );
        let chat = to_chat(
            r#"{"model":"m","prompt":"hi","max_tokens":128,"temperature":0,"frequency_penalty":0.2,"presence_penalty":-0.1,"stop":"END","stream":false,"echo":true}"#,
        )
        .unwrap();
        assert_eq!(chat["max_tokens"], 128);
        assert_eq!(chat["temperature"], 0);
        assert_eq!(chat["frequency_penalty"], 0.2);
        assert_eq!(chat["presence_penalty"], -0.1);
        assert_eq!(chat["stop"], "END");
        assert_eq!(chat["stream"], false);
        assert_eq!(chat["echo"], true);
    }

    /// The Completions `logprobs` is a count of top tokens; Chat takes a flag and a count.
    #[test]
    fn completions_logprobs_counts_become_chat_top_logprobs() {
        let cases = [
            (r#""logprobs":3"#, Some(true), Some(3)),
            (r#""logprobs":0"#, Some(true), Some(0)),
            (r#""logprobs":3,"top_logprobs":5"#, Some(true), Some(5)),
            (r#""logprobs":3,"top_logprobs":null"#, Some(true), Some(3)),
            (r#""logprobs":true,"top_logprobs":2"#, Some(true), Some(2)),
            (r#""logprobs":false"#, Some(false), None),
            (r#""top_logprobs":2"#, None, Some(2)),
        ];
        for (fields, logprobs, top) in cases {
            let chat = to_chat(&format!(r#"{{"model":"m","prompt":"hi",{fields}}}"#)).unwrap();
            assert_eq!(chat.get("logprobs").and_then(Value::as_bool), logprobs, "{fields}");
            assert_eq!(chat.get("top_logprobs").and_then(Value::as_i64), top, "{fields}");
        }
    }

    #[test]
    fn completions_responses_keep_text_finish_reason_and_usage() {
        let chat: Value = serde_json::from_str(
            r#"{"id":"c1","created":7,"model":"m","choices":[{"index":0,"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"total_tokens":3}}"#,
        )
        .unwrap();
        assert_json(
            chat_to_completions(&chat),
            r#"{"id":"c1","object":"text_completion","created":7,"model":"m","choices":[{"finish_reason":"stop","index":0,"text":"ok"}],"usage":{"total_tokens":3}}"#,
        );
        let role_only: Value = serde_json::from_str(
            r#"{"id":"c","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#,
        )
        .unwrap();
        assert_eq!(chat_chunk_to_completions(&role_only), None);
        let delta: Value = serde_json::from_str(r#"{"id":"c","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"x"},"finish_reason":null}]}"#).unwrap();
        assert_json(
            chat_chunk_to_completions(&delta).unwrap(),
            r#"{"id":"c","object":"text_completion","created":1,"model":"m","choices":[{"finish_reason":null,"index":0,"text":"x"}]}"#,
        );
    }

    /// Chat sends `usage: null` on every chunk before the last when usage is streamed,
    /// and `finish_reason: null` until a choice ends; neither is a Completions value.
    #[test]
    fn completions_responses_treat_null_usage_and_finish_reason_as_absent() {
        let empty: Value = serde_json::from_str(
            r#"{"id":"c","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}],"usage":null}"#,
        )
        .unwrap();
        assert_eq!(chat_chunk_to_completions(&empty), None);
        let last: Value = serde_json::from_str(
            r#"{"id":"c","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":null}"#,
        )
        .unwrap();
        assert_json(
            chat_chunk_to_completions(&last).unwrap(),
            r#"{"id":"c","object":"text_completion","created":1,"model":"m","choices":[{"finish_reason":"stop","index":0,"text":""}]}"#,
        );
        let usage_only: Value = serde_json::from_str(
            r#"{"id":"c","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#,
        )
        .unwrap();
        assert_json(
            chat_chunk_to_completions(&usage_only).unwrap(),
            r#"{"id":"c","object":"text_completion","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#,
        );
        let buffered: Value = serde_json::from_str(
            r#"{"id":"c","created":1,"model":"m","choices":[{"index":0,"message":{"content":"hi"},"finish_reason":null}],"usage":null}"#,
        )
        .unwrap();
        assert_json(
            chat_to_completions(&buffered),
            r#"{"id":"c","object":"text_completion","created":1,"model":"m","choices":[{"finish_reason":null,"index":0,"text":"hi"}]}"#,
        );
    }

    #[test]
    fn responses_framer_repairs_errors_and_requires_terminal_events() {
        let mut f = ResponsesSse::new(false);
        assert!(
            f.chunk(Bytes::from_static(b"event: codex.rate_limits\ndata: {}\n\n"))
                .is_empty()
        );
        let out = f.chunk(Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
        ));
        assert_eq!(out.len(), 1);
        let out = f.chunk(Bytes::from_static(
            b"data: {\"type\":\"error\",\"error\":{\"message\":\"bad\",\"code\":\"x\"},\"sequence_number\":4}\n\n",
        ));
        assert_eq!(
            String::from_utf8(out[0].to_vec()).unwrap(),
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"x\",\"message\":\"bad\"},\"sequence_number\":4}\n\n"
        );
        assert!(f.stopped());
        let mut g = ResponsesSse::new(true);
        g.chunk(Bytes::from_static(
            b"data: {\"type\":\"response.output_text.delta\"}\n\n",
        ));
        let end = String::from_utf8(g.end()[0].to_vec()).unwrap();
        assert!(end.starts_with("\nevent: response.failed\n"), "{end}");
        assert!(
            end.contains("upstream stream closed before a terminal event (last event: response.output_text.delta)")
        );
        let mut h = ResponsesSse::new(false);
        h.chunk(Bytes::from_static(
            b"data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\n",
        ));
        let done = h.chunk(Bytes::from_static(
            b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
        ));
        assert_eq!(
            String::from_utf8(done[0].to_vec()).unwrap(),
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\"}]}}\n\n"
        );
        assert_eq!(h.end(), [Bytes::from_static(b"\n")]);

        // Go splices the recorded raw items with sjson: every other byte is kept.
        let mut k = ResponsesSse::new(false);
        k.chunk(Bytes::from_static(
            b"data: {\"type\":\"response.output_item.done\",\"output_index\":\"1\",\"item\":{\"type\": \"message\", \"id\":\"m\\u00e9\"}}\n\n",
        ));
        k.chunk(Bytes::from_static(
            b"data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\"}}\n\n",
        ));
        let done = k.chunk(Bytes::from_static(
            b"event: response.completed\r\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\\u003c1\",\"usage\":{\"x\":1.50}},\"sequence_number\":7}\r\n\r\n",
        ));
        assert_eq!(
            String::from_utf8(done[0].to_vec()).unwrap(),
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\\u003c1\",\"usage\":{\"x\":1.50},\"output\":[{\"type\":\"reasoning\"},{\"type\": \"message\", \"id\":\"m\\u00e9\"}]},\"sequence_number\":7}\n\n"
        );
    }

    #[test]
    fn responses_framer_uses_the_payload_type_over_a_terminal_event_name() {
        const DELTA: &str = r#"{"type":"response.output_text.delta","delta":"hello"}"#;
        const DONE: &[u8] = b"event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n";
        for event in [
            "response.completed",
            "response.incomplete",
            "response.failed",
            "response.done",
            "response.error",
            "error",
        ] {
            let mut framer = ResponsesSse::new(false);
            let delta = format!("event: {event}\r\nid: 10\r\ndata: {DELTA}\r\n\r\n");
            assert_eq!(
                framer.chunk(Bytes::from(delta)),
                [Bytes::from(format!(
                    "event: response.output_text.delta\nid: 10\r\ndata: {DELTA}\r\n\r\n"
                ))],
                "{event}"
            );
            assert_eq!(
                framer.chunk(Bytes::from_static(DONE)),
                [Bytes::from_static(DONE)],
                "{event}"
            );
            assert_eq!(framer.end(), [Bytes::from_static(b"\n")], "{event}");
        }

        let mut framer = ResponsesSse::new(false);
        let payload = r#"{"type":"response.output_text.delta\nevent: error"}"#;
        framer.chunk(Bytes::from(format!("event: response.done\ndata: {DELTA}\n\n")));
        let end = framer.end();
        assert!(String::from_utf8_lossy(&end[0]).contains("upstream stream closed before a terminal event"));

        let mut framer = ResponsesSse::new(false);
        assert_eq!(
            framer.chunk(Bytes::from(format!("event: response.done\ndata: {payload}\n\n"))),
            [Bytes::from(format!("data: {payload}\n\n"))]
        );
    }

    #[test]
    fn stream_error_sanitizing_redacts_and_reduces() {
        assert_eq!(
            sanitize_error_text(
                401,
                r#"{"error":{"message":"bad Bearer abc.def","api_key":"k"},"other":1}"#
            ),
            r#"{"error":{"api_key":"[REDACTED]","message":"bad Bearer [REDACTED]"}}"#
        );
        assert_eq!(sanitize_error_text(500, "token=abc rest"), "token=[REDACTED] rest");
    }

    /// #72: Anthropic's prompt overflow carries no code; the Responses stream error
    /// names it `context_length_exceeded` for both the `error` and the Codex
    /// `response.failed` frames. Other errors and existing codes are unchanged.
    #[test]
    fn prompt_overflow_stream_error_gets_context_length_code() {
        let code = |codex: bool, text: &str| -> Value {
            let frame = stream_error_frame(codex, 400, &sanitize_error_text(400, text), 0, false);
            let frame = String::from_utf8(frame.to_vec()).unwrap();
            let data = frame.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
            let v: Value = serde_json::from_str(data).unwrap();
            if codex {
                v["response"]["error"]["code"].clone()
            } else {
                v["error"]["code"].clone()
            }
        };
        let overflow = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"},"request_id":"req_1"}"#;
        for codex in [false, true] {
            assert_eq!(code(codex, overflow), "context_length_exceeded", "codex {codex}");
            let nested = r#"{"response":{"error":{"type":"invalid_request_error","message":"prompt is too long: 1 > 0","code":" "}}}"#;
            assert_eq!(code(codex, nested), "context_length_exceeded", "codex {codex}");
            let kept = r#"{"error":{"type":"invalid_request_error","message":"prompt is too long","code":"other"}}"#;
            assert_eq!(code(codex, kept), "other");
            let other = r#"{"error":{"type":"invalid_request_error","message":"max_tokens: too large"}}"#;
            assert_eq!(code(codex, other), Value::Null);
            let not_request = r#"{"error":{"type":"api_error","message":"prompt is too long"}}"#;
            assert_eq!(code(codex, not_request), Value::Null);
        }
    }
}
