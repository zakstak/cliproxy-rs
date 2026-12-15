//! The dashboard's reads and writes. Each one runs the Management API's own handler in
//! process (`Handler::call`), after the dashboard authenticated the session, so the two
//! front ends share every rule and answer. Nothing here goes back over HTTP.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::handler::Handler;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::gateway::management::{self, Management};

/// A management answer: status, headers and body.
pub(crate) struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Answer {
    pub(crate) fn ok(&self) -> bool {
        self.status.is_success()
    }
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub(crate) fn etag(&self) -> Option<String> {
        self.headers
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }
    /// The server's words for a refusal: its `message`, else its `error`, else the status.
    pub(crate) fn message(&self) -> String {
        let v = self.json();
        ["message", "error"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .find(|m| !m.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("HTTP {}", self.status.as_u16()))
    }
    fn code(&self) -> String {
        self.json()
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }
    pub(crate) fn not_found(&self) -> bool {
        self.status == StatusCode::NOT_FOUND && self.code() == "not_found"
    }
}

async fn answer(response: Response) -> Answer {
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap_or_default();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body,
    }
}

/// Runs a management handler on a request built here, as an authenticated caller.
pub(crate) async fn call<H, T>(
    state: &Arc<Management>,
    handler: H,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> Answer
where
    H: Handler<T, Arc<Management>>,
    T: 'static,
{
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    let request = request.body(body.into()).expect("a valid request");
    answer(handler.call(request, state.clone()).await).await
}

/// [`call`] for a handler that reads path parameters: routed through a one-route router
/// so its `Path` extractor sees them.
pub(crate) async fn routed(
    state: &Arc<Management>,
    route: &str,
    method_router: axum::routing::MethodRouter<Arc<Management>>,
    uri: &str,
) -> Answer {
    use tower::ServiceExt;
    let app = axum::Router::new()
        .route(route, method_router)
        .with_state(state.clone());
    let request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("a valid request");
    match app.oneshot(request).await {
        Ok(response) => answer(response).await,
        Err(never) => match never {},
    }
}

/// [`call`] with a JSON body.
pub(crate) async fn call_json<H, T>(
    state: &Arc<Management>,
    handler: H,
    method: Method,
    uri: &str,
    body: &Value,
) -> Answer
where
    H: Handler<T, Arc<Management>>,
    T: 'static,
{
    call(state, handler, method, uri, Some("application/json"), body.to_string()).await
}

/// [`call`] without a body.
pub(crate) async fn get<H, T>(state: &Arc<Management>, handler: H, uri: &str) -> Answer
where
    H: Handler<T, Arc<Management>>,
    T: 'static,
{
    call(state, handler, Method::GET, uri, None, Body::empty()).await
}

/// `/v8/management/config` (`path` empty), one of its paths, or `config.yaml`.
fn config_uri(path: &str) -> String {
    match path {
        "" => "/v8/management/config".into(),
        "config.yaml" => "/v8/management/config.yaml".into(),
        p => format!("/v8/management/config/{p}"),
    }
}

/// The config handler, under its disk lock, off the async threads.
async fn config(
    state: &Arc<Management>,
    path: &str,
    method: Method,
    if_match: Option<String>,
    body: Vec<u8>,
) -> Answer {
    let state = state.clone();
    let uri = config_uri(path);
    let response = tokio::task::spawn_blocking(move || {
        let if_match: Vec<String> = if_match.into_iter().collect();
        management::config_sync(&state, &uri, method, &if_match, Ok(&body))
    })
    .await
    .unwrap_or_else(|_| management::json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"));
    answer(response).await
}

pub(crate) async fn config_get(state: &Arc<Management>, path: &str) -> Answer {
    config(state, path, Method::GET, None, Vec::new()).await
}

pub(crate) async fn config_put(state: &Arc<Management>, path: &str, etag: Option<String>, body: Vec<u8>) -> Answer {
    config(state, path, Method::PUT, etag, body).await
}

/// The whole config as the Management API reads it (auth indexes included).
pub(crate) async fn config_value(state: &Arc<Management>) -> Result<Value, String> {
    let a = config_get(state, "").await;
    if a.ok() { Ok(a.json()) } else { Err(a.message()) }
}

/// A config value with the file version it was read at. An unset value answers 404
/// without an ETag, so the file's version is read first and the value read again.
pub(crate) async fn versioned(state: &Arc<Management>, path: &str) -> Result<(Option<Value>, Option<String>), String> {
    let first = config_get(state, path).await;
    if first.ok() {
        return Ok((Some(first.json()), first.etag()));
    }
    if !first.not_found() {
        return Err(first.message());
    }
    let file = config_get(state, "config.yaml").await;
    if !file.ok() {
        return Err(file.message());
    }
    let again = config_get(state, path).await;
    if again.ok() {
        Ok((Some(again.json()), again.etag()))
    } else if again.not_found() {
        Ok((None, file.etag()))
    } else {
        Err(again.message())
    }
}

/// Removes `auth_index` metadata where the server adds it to reads (management
/// `auth_index::strip_update`): on groups and their keys.
pub(crate) fn without_indexes(path: &str, value: &Value) -> Value {
    fn strip(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter(|(k, _)| *k != "auth_index" && *k != "auth-index")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    fn group(v: &Value) -> Value {
        match strip(v) {
            Value::Object(m) => Value::Object(
                m.into_iter()
                    .map(|(k, v)| match (&*k, &v) {
                        ("keys", Value::Array(keys)) => (k, Value::Array(keys.iter().map(strip).collect())),
                        _ => (k, v),
                    })
                    .collect(),
            ),
            other => other,
        }
    }
    fn groups(v: &Value) -> Value {
        match v {
            Value::Array(items) => Value::Array(items.iter().map(group).collect()),
            other => group(other),
        }
    }
    fn providers(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), groups(v))).collect()),
            other => other.clone(),
        }
    }
    if path.is_empty() {
        return match value {
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, v)| (k.clone(), if k == "api-keys" { providers(v) } else { v.clone() }))
                    .collect(),
            ),
            other => other.clone(),
        };
    }
    if path == "api-keys" {
        return providers(value);
    }
    if path.starts_with("api-keys/") {
        return groups(value);
    }
    value.clone()
}

/// A short digest of a value as shown, so a form can say which version it was based on
/// without carrying the value (provider and client keys) itself.
pub(crate) fn version_of(path: &str, value: &Value) -> String {
    let canonical = crate::gateway::gojson::sorted(&without_indexes(path, value));
    Sha256::digest(canonical.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn digest_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// How a compare-and-swap write ended.
pub(crate) enum Outcome {
    Written,
    /// The server already had the new value; nothing was sent.
    Already,
    /// The server copy is not the one the form showed; nothing was written.
    Changed,
    Refused(String),
    Invalid(String),
}

impl Outcome {
    /// What happened, in words; `None` for success.
    pub(crate) fn failure(&self) -> Option<String> {
        match self {
            Outcome::Written | Outcome::Already => None,
            Outcome::Changed => Some(
                "It changed on the server since this page showed it. Nothing was written; the page now shows the server's copy."
                    .into(),
            ),
            Outcome::Refused(m) => Some(format!("The server refused it: {m}.")),
            Outcome::Invalid(m) => Some(m.clone()),
        }
    }
}

/// Replaces the value at `path` with `op(current)` if the server still has the version
/// `expected` names (see [`version_of`]); `absent` stands for an unset value. A 412 from a
/// change elsewhere in the file repeats the read and the comparison, twice at most.
pub(crate) async fn replace(
    state: &Arc<Management>,
    path: &str,
    expected: &str,
    absent: Value,
    op: impl Fn(Value) -> Result<Value, String>,
) -> Outcome {
    for _ in 0..3 {
        let (found, etag) = match versioned(state, path).await {
            Ok(v) => v,
            Err(m) => return Outcome::Refused(m),
        };
        let latest = without_indexes(path, &found.filter(|v| !v.is_null()).unwrap_or_else(|| absent.clone()));
        if version_of(path, &latest) != expected {
            return Outcome::Changed;
        }
        let next = match op(latest.clone()) {
            Ok(v) => without_indexes(path, &v),
            Err(m) => return Outcome::Invalid(m),
        };
        if next == latest {
            return Outcome::Already;
        }
        let a = config_put(state, path, etag, next.to_string().into_bytes()).await;
        if a.ok() {
            return Outcome::Written;
        }
        if a.status != StatusCode::PRECONDITION_FAILED {
            return Outcome::Refused(a.message());
        }
    }
    Outcome::Changed
}

/// The server copy of config.yaml (YAML) or of one section (indented JSON; `{}` when unset).
pub(crate) async fn copy_of(state: &Arc<Management>, path: &str) -> Result<(String, Option<String>), String> {
    if path == "config.yaml" {
        let a = config_get(state, path).await;
        return if a.ok() {
            Ok((a.text(), a.etag()))
        } else {
            Err(a.message())
        };
    }
    let (found, etag) = versioned(state, path).await?;
    let text = match found {
        Some(v) => serde_json::to_string_pretty(&v).unwrap_or_default(),
        None => "{}".into(),
    };
    Ok((text, etag))
}

/// How saving reviewed text ended.
pub(crate) enum Saved {
    Written,
    Already,
    /// The server copy changed since the draft started: its newer text.
    Changed(String),
    Refused(String),
}

/// Writes `text` if the server copy still matches `base` (compared as the review shows
/// them), with the ETag of that read in `If-Match`.
pub(crate) async fn save_text(state: &Arc<Management>, path: &str, base: &str, text: &str) -> Saved {
    let json = path != "config.yaml";
    let body = if json {
        match serde_json::from_str::<Value>(text) {
            Ok(v) => v.to_string().into_bytes(),
            Err(e) => return Saved::Refused(format!("It is not valid JSON, so it cannot be written: {e}")),
        }
    } else {
        text.as_bytes().to_vec()
    };
    let same = |a: &str, b: &str| super::diff::comparable(a, json) == super::diff::comparable(b, json);
    let mut latest_text = String::new();
    for _ in 0..3 {
        let (latest, etag) = match copy_of(state, path).await {
            Ok(v) => v,
            Err(m) => return Saved::Refused(m),
        };
        if same(&latest, text) {
            return Saved::Already;
        }
        if !same(&latest, base) {
            return Saved::Changed(latest);
        }
        latest_text = latest;
        let a = config_put(state, path, etag, body.clone()).await;
        if a.ok() {
            return Saved::Written;
        }
        if a.status != StatusCode::PRECONDITION_FAILED {
            return Saved::Refused(a.message());
        }
    }
    Saved::Changed(latest_text)
}

/// Accounts as Accounts lists them: credential files and runtime keys from
/// `/credentials`, then config API keys `/credentials` leaves out.
pub(crate) struct Accounts {
    pub config: Value,
    pub list: Vec<Value>,
    pub error: Option<String>,
}

pub(crate) async fn accounts(state: &Arc<Management>) -> Accounts {
    let config = config_value(state).await;
    let files = get(state, management::auth_files::list, "/v8/management/credentials").await;
    let usage = get(
        state,
        management::observability::api_key_usage,
        "/v8/management/observability/usage/api-keys",
    )
    .await;
    let mut error = None;
    let mut list: Vec<Value> = if files.ok() {
        files
            .json()
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(Value::is_object)
            .collect()
    } else {
        error = Some(files.message());
        Vec::new()
    };
    let config = match config {
        Ok(c) => c,
        Err(e) => {
            error.get_or_insert(e);
            Value::Null
        }
    };
    let seen: std::collections::HashSet<String> = list
        .iter()
        .map(|a| super::model::s(a, "auth_index").to_owned())
        .collect();
    let usage = if usage.ok() { usage.json() } else { Value::Null };
    list.extend(
        super::model::configured_accounts(&config, &usage)
            .into_iter()
            .filter(|a| !seen.contains(super::model::s(a, "auth_index"))),
    );
    Accounts { config, list, error }
}

/// A value of the config read, by `/`-separated path.
pub(crate) fn setting<'a>(config: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('/')
        .try_fold(config, |v, k| v.get(k))
        .filter(|v| !v.is_null())
}

pub(crate) fn setting_str<'a>(config: &'a Value, path: &str) -> &'a str {
    setting(config, path).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn setting_list(config: &Value, path: &str) -> Vec<Value> {
    setting(config, path)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The configured client keys (`access.api-keys`).
pub(crate) fn client_keys(config: &Value) -> Vec<String> {
    setting_list(config, "access/api-keys")
        .into_iter()
        .filter_map(|k| k.as_str().map(str::to_owned))
        .collect()
}

/// Where a tool asking the proxy would stand: the dashboard request's peer, its
/// forwarding headers and the name it addressed. Browser-only headers (`Origin`,
/// `Sec-Fetch-*`) are left out; a tool sends none.
pub(crate) struct Vantage {
    peer: Option<std::net::SocketAddr>,
    headers: HeaderMap,
    uri: axum::http::Uri,
}

impl Vantage {
    pub(crate) fn of(req: &axum::extract::Request) -> Self {
        let mut headers = req.headers().clone();
        headers.remove(header::ORIGIN);
        for name in ["sec-fetch-site", "sec-fetch-mode", "sec-fetch-dest", "sec-fetch-user"] {
            headers.remove(name);
        }
        Self {
            peer: req
                .extensions()
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|c| c.0),
            headers,
            uri: req.uri().clone(),
        }
    }
}

/// The models this proxy lists for `key`, as a tool asking `GET /v1/models` from
/// `vantage` would see them, checked inside the server: the same client-key and keyless
/// admission rules as the listener, without leaving the process or reaching a provider.
pub(crate) async fn client_models(
    state: &Arc<Management>,
    key: &str,
    vantage: &Vantage,
) -> Result<Vec<String>, String> {
    let mut headers = HeaderMap::new();
    let bearer = format!("Bearer {key}");
    headers.insert(
        header::AUTHORIZATION,
        bearer
            .parse()
            .map_err(|_| "This key cannot be sent in a header.".to_owned())?,
    );
    let cfg = state.rt.config();
    // The safe-mode guard refuses the proxy API to every client while template keys
    // are configured; the check must not say otherwise.
    if !crate::gateway::safe_mode::template_keys(&cfg).is_empty() {
        return Err(
            "The proxy refuses clients while access.api-keys holds template values (your-api-key-1 and the like). Remove them first."
                .into(),
        );
    }
    let admitted = crate::gateway::access::check(&state.rt, &headers, "", || {
        crate::gateway::access::refuse_nonlocal(vantage.peer, &vantage.headers, &vantage.uri)
    });
    match admitted {
        Ok(_) => {}
        Err(crate::gateway::access::Denied::Key(_)) => {
            return Err("The proxy rejected this key. Check that it is listed under Client keys.".into());
        }
        Err(crate::gateway::access::Denied::NotLocal(why)) => {
            return Err(format!(
                "A tool where you opened this dashboard would be refused: {why}. Create a client key, or use the tool on the proxy's machine."
            ));
        }
    }
    let uri = axum::extract::OriginalUri("/v1/models".parse().expect("a valid URI"));
    let response = crate::gateway::models::unified(axum::extract::State(state.rt.clone()), uri, headers).await;
    let a = answer(response).await;
    if !a.ok() {
        return Err(format!("The proxy answered HTTP {}.", a.status.as_u16()));
    }
    Ok(a.json()
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect())
}

/// Whether the history store is recording: `None` when its status cannot be read.
pub(crate) async fn history_status(state: &Arc<Management>) -> Option<Value> {
    let a = get(state, management::history::status, "/v8/management/history/status").await;
    a.ok().then(|| a.json())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_ignore_server_added_indexes() {
        let shown = json!([{"name": "g", "auth_index": "a1", "keys": [{"api-key": "k", "auth_index": "b2"}]}]);
        let plain = json!([{"name": "g", "keys": [{"api-key": "k"}]}]);
        assert_eq!(
            version_of("api-keys/claude", &shown),
            version_of("api-keys/claude", &plain)
        );
        assert_ne!(
            version_of("api-keys/claude", &plain),
            version_of("api-keys/claude", &json!([]))
        );
        // Elsewhere an auth_index is data and counts.
        assert_ne!(
            version_of("requests/payload", &json!({"auth_index": 1})),
            version_of("requests/payload", &json!({}))
        );
    }
}
