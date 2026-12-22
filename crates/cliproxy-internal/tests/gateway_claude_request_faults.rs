//! Request faults and safe quota evidence for Claude (#94): client -> cliproxy-rs ->
//! loopback mock Anthropic upstream, fake API keys and OAuth tokens in private
//! `auth-dir`s, under a network-denied runtime.
//!
//! - Anthropic's exhausted-credit 400 is a payment failure of that credential: the
//!   request fails over and the credential cools for 30 minutes (Go v8.0.67 d00267c3);
//!   any other 400 stays a request fault.
//! - A 401 a request-scoped rule matches is the rule's to handle: no refresh, and usage
//!   records the rule's classification in `fail.code` (4138edb1, 18883a57).
//! - A local Claude cooldown 429 tells the client when to retry and, when the cooldown
//!   came from a rejected Anthropic unified quota, replays exactly the quota headers
//!   Anthropic sent, nothing else and nothing invented; per-minute limits and Cloudflare
//!   challenges carry none. The evidence stays with the model it cools and survives a
//!   restart with `save-cooldown-status` (cb70eacf, e458999b).
//! - An upstream 429 that reaches the client as is hands it only its documented
//!   rate-limit headers, under `requests.passthrough-headers`, and no `Retry-After`; a
//!   local cooldown 429's message labels its delay `retry after` (#265; Go 1256eef2,
//!   a5b377ee).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use cliproxy_internal::config::Config;
use cliproxy_internal::credential::Credential;
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use serde_json::{Value, json};

const MODEL: &str = "claude-opus-4-6";
const OK: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
const CREDIT: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."},"request_id":"req_credit"}"#;
const BAD_REQUEST: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: at least one message is required"}}"#;

/// What the mock answers, by the request's API key or OAuth token and its body.
type Script = Arc<dyn Fn(&str, &str) -> Response + Send + Sync>;

#[derive(Clone)]
struct Mock {
    calls: Arc<Mutex<Vec<String>>>,
    script: Script,
}

async fn upstream(State(mock): State<Mock>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let key = parts
        .headers
        .get("x-api-key")
        .or_else(|| parts.headers.get("authorization"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim_start_matches("Bearer ")
        .to_owned();
    mock.calls.lock().unwrap().push(format!("{} {key}", parts.uri.path()));
    (mock.script)(&key, &String::from_utf8_lossy(&body))
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn mock(script: impl Fn(&str, &str) -> Response + Send + Sync + 'static) -> (String, Mock) {
    let mock = Mock {
        calls: Arc::default(),
        script: Arc::new(script),
    };
    let url = serve(axum::Router::new().fallback(upstream).with_state(mock.clone())).await;
    (url, mock)
}

fn auth_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("claude-faults-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An API-key credential file `id` in `dir`, with extra metadata.
fn api_key(dir: &Path, id: &str, key: &str, upstream: &str, extra: Value) -> Credential {
    let mut meta = json!({"type": "claude", "api_key": key, "base_url": upstream});
    meta.as_object_mut()
        .unwrap()
        .extend(extra.as_object().cloned().unwrap_or_default());
    std::fs::write(dir.join(id), meta.to_string()).unwrap();
    let mut c = Credential::from_file(dir, &dir.join(id), meta.as_object().unwrap().clone()).unwrap();
    c.attributes.insert("api_key".into(), key.into());
    c.attributes.insert("base_url".into(), upstream.into());
    c
}

fn runtime(
    dir: &Path,
    extra_yaml: &str,
    credentials: Vec<Credential>,
    executors: Executors,
) -> Arc<cliproxy_internal::runtime::Runtime> {
    let yaml = format!(
        "api-keys: [client-key]\nauth-dir: {}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\n{extra_yaml}",
        dir.display()
    );
    let config = Config::parse(&yaml).unwrap();
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
        config.clone(),
        credentials,
        executors,
    ));
    rt.usage_queue().configure(true, &config);
    rt
}

fn executors(claude: ClaudeExecutor) -> Executors {
    Executors {
        claude,
        codex: Default::default(),
        meta: Default::default(),
        xai: Default::default(),
    }
}

async fn app(rt: &Arc<cliproxy_internal::runtime::Runtime>) -> String {
    serve(cliproxy_internal::gateway::app(rt.clone(), axum::Router::new())).await
}

async fn post(url: &str, path: &str, body: Value) -> (u16, HeaderMap, String) {
    let response = wreq::Client::new()
        .post(format!("{url}{path}"))
        .header("x-api-key", "client-key")
        .header("authorization", "Bearer client-key")
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let mut headers = HeaderMap::new();
    for (name, value) in response.headers() {
        headers.append(
            axum::http::HeaderName::from_bytes(name.as_str().as_bytes()).unwrap(),
            axum::http::HeaderValue::from_bytes(value.as_bytes()).unwrap(),
        );
    }
    (status, headers, response.text().await.unwrap())
}

fn messages(model: &str, text: &str, stream: bool) -> Value {
    json!({"model": model, "max_tokens": 16, "stream": stream, "messages": [{"role": "user", "content": text}]})
}

async fn usage(rt: &cliproxy_internal::runtime::Runtime, want: usize) -> Vec<Value> {
    let mut got = Vec::new();
    for _ in 0..300 {
        got.extend(rt.usage_queue().pop_oldest(50));
        if got.len() >= want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    got.extend(rt.usage_queue().pop_oldest(50));
    got.iter().map(|r| serde_json::from_slice(r).unwrap()).collect()
}

fn ok() -> Response {
    ([("content-type", "application/json")], OK).into_response()
}

fn error(status: u16, body: &'static str, headers: Vec<(&'static str, String)>) -> Response {
    let mut res = (StatusCode::from_u16(status).unwrap(), body).into_response();
    res.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    for (name, value) in headers {
        res.headers_mut().insert(name, value.parse().unwrap());
    }
    res
}

/// The calls the mock saw, as `path key`.
fn calls(m: &Mock) -> Vec<String> {
    m.calls.lock().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_credit_fails_over_and_cools_that_credential() {
    let dir = auth_dir("credit");
    let (upstream_url, m) = mock(|key, _| {
        if key == "sk-fake-a" {
            error(400, CREDIT, vec![("request-id", "req_credit".into())])
        } else {
            ok()
        }
    })
    .await;
    let a = api_key(
        &dir,
        "claude-a.json",
        "sk-fake-a",
        &upstream_url,
        json!({"priority": 1}),
    );
    let b = api_key(&dir, "claude-b.json", "sk-fake-b", &upstream_url, json!({}));
    let rt = runtime(
        &dir,
        "",
        vec![a, b],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;

    let (status, _, body) = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
    assert_eq!(status, 200, "fails over to the funded credential: {body}");
    assert_eq!(calls(&m), ["/v1/messages sk-fake-a", "/v1/messages sk-fake-b"]);
    let cooling = rt.store().cooldowns("claude-a.json");
    assert_eq!(cooling.len(), 1, "{cooling:?}");
    assert!(
        cooling[0].remaining > Duration::from_secs(1700) && cooling[0].remaining <= Duration::from_secs(1800),
        "a 30-minute payment cooldown: {cooling:?}"
    );
    assert!(!cooling[0].quota, "not a quota window: {cooling:?}");
    assert!(rt.store().cooldowns("claude-b.json").is_empty());
    // The cooling credential is skipped from now on.
    let (status, _, _) = post(&url, "/v1/messages", messages(MODEL, "again", false)).await;
    assert_eq!(status, 200);
    assert_eq!(calls(&m).len(), 3);
    assert_eq!(calls(&m)[2], "/v1/messages sk-fake-b");
    // One record per attempt: the refused one keeps the upstream status and body.
    let records = usage(&rt, 3).await;
    assert_eq!(records.len(), 3, "{records:?}");
    let failed: Vec<&Value> = records.iter().filter(|r| r["failed"] == true).collect();
    assert_eq!(failed.len(), 1, "{records:?}");
    assert_eq!(failed[0]["fail"]["status_code"], 400);
    assert!(failed[0]["fail"]["body"].as_str().unwrap().contains("credit balance"));
    assert!(failed[0]["fail"].get("code").is_none(), "{:?}", failed[0]["fail"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Control: any other 400 is the request's fault. No failover, no cooldown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_400s_stay_request_faults() {
    let dir = auth_dir("bad-request");
    let (upstream_url, m) = mock(|key, _| {
        if key == "sk-fake-a" {
            error(400, BAD_REQUEST, vec![])
        } else {
            ok()
        }
    })
    .await;
    let a = api_key(
        &dir,
        "claude-a.json",
        "sk-fake-a",
        &upstream_url,
        json!({"priority": 1}),
    );
    let b = api_key(&dir, "claude-b.json", "sk-fake-b", &upstream_url, json!({}));
    let rt = runtime(
        &dir,
        "",
        vec![a, b],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;
    let (status, _, body) = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("at least one message"), "{body}");
    assert_eq!(calls(&m), ["/v1/messages sk-fake-a"]);
    assert!(rt.store().cooldowns("claude-a.json").is_empty());
    let records = usage(&rt, 1).await;
    assert_eq!(records.len(), 1);
    assert!(records[0]["fail"].get("code").is_none(), "{:?}", records[0]["fail"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// #313: Cloudflare's 1010 (the client's signature) and a 405 (the endpoint) say nothing
/// about the key: the client gets them, without failover or cooldown. Any other 403
/// still cools the key and fails over, and so does an operator's rule for these two.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signature_block_and_a_405_are_request_faults() {
    const FORCED: &str = "continue-and-cooldown";
    for (n, (status, body, rule, fault)) in [
        (403, "error code: 1010", None, true),
        (405, "Method Not Allowed", None, true),
        (403, "error code: 1020", None, false),
        (403, "error code: 1010", Some(FORCED), false),
        (405, "Method Not Allowed", Some(FORCED), false),
    ]
    .into_iter()
    .enumerate()
    {
        for stream in [false, true] {
            let case = format!("{status} {body} {rule:?} stream={stream}");
            let dir = auth_dir(&format!("signature-{n}-{stream}"));
            let (upstream_url, m) = mock(move |key, _| {
                if key == "sk-fake-a" {
                    (StatusCode::from_u16(status).unwrap(), body).into_response()
                } else {
                    ok()
                }
            })
            .await;
            let mut extra = json!({"priority": 1});
            if let Some(action) = rule {
                extra["request_scoped_errors"] = json!([{"status": status, "match": [body], "action": action}]);
            }
            let a = api_key(&dir, "claude-a.json", "sk-fake-a", &upstream_url, extra);
            let b = api_key(&dir, "claude-b.json", "sk-fake-b", &upstream_url, json!({}));
            let rt = runtime(
                &dir,
                "",
                vec![a, b],
                executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
            );
            let url = app(&rt).await;
            let (got, _, text) = post(&url, "/v1/messages", messages(MODEL, "hi", stream)).await;
            let cooling = rt.store().cooldowns("claude-a.json");
            if fault {
                assert_eq!(got, status, "{case}: {text}");
                assert!(text.contains(body), "{case}: {text}");
                assert_eq!(calls(&m), ["/v1/messages sk-fake-a"], "{case}");
                assert!(cooling.is_empty(), "{case}: {cooling:?}");
            } else {
                assert_eq!(
                    calls(&m),
                    ["/v1/messages sk-fake-a", "/v1/messages sk-fake-b"],
                    "{case}"
                );
                assert_eq!(cooling.len(), 1, "{case}: {cooling:?}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// #313: a token count answered while a message is in flight is no recovery: the
/// message's 429 still cools the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_count_does_not_hide_an_older_429() {
    let dir = auth_dir("count-in-flight");
    let (arrived, answer) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (seen, wait) = (arrived.clone(), answer.clone());
    let limited = move || {
        let (seen, wait) = (seen.clone(), wait.clone());
        async move {
            seen.notify_one();
            wait.notified().await;
            error(
                429,
                r#"{"error":{"type":"rate_limit_error","message":"limit"}}"#,
                vec![],
            )
        }
    };
    let upstream_url = serve(axum::Router::new().route("/v1/messages", axum::routing::post(limited))).await;
    let a = api_key(&dir, "claude-a.json", "sk-fake-a", &upstream_url, json!({}));
    let rt = runtime(
        &dir,
        "",
        vec![a],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;
    let message = tokio::spawn({
        let url = url.clone();
        async move { post(&url, "/v1/messages", messages(MODEL, "hi", false)).await }
    });
    arrived.notified().await;
    // This origin's counts are local, so only the message reaches the mock.
    let (status, _, body) = post(&url, "/v1/messages/count_tokens", messages(MODEL, "hi", false)).await;
    assert_eq!(status, 200, "{body}");
    answer.notify_one();
    assert_eq!(message.await.unwrap().0, 429);
    assert_eq!(rt.store().cooldowns("claude-a.json").len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An OAuth login whose upstream refuses its token, with a token endpoint on the mock.
async fn oauth_login(
    name: &str,
    rule: Option<&str>,
) -> (Arc<cliproxy_internal::runtime::Runtime>, String, Mock, PathBuf) {
    let dir = auth_dir(name);
    let (upstream_url, m) = mock(|key, _| match key {
        "sk-ant-oat01-old-fake" => error(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"token expired"}}"#,
            vec![],
        ),
        _ => ok(),
    })
    .await;
    // The token endpoint shares the mock: a refresh shows up as a `/token` call.
    let token_mock = m.clone();
    let token_url = serve(axum::Router::new().fallback(move |req: Request| {
        let m = token_mock.clone();
        async move {
            m.calls.lock().unwrap().push(req.uri().path().to_owned());
            axum::Json(
                json!({"access_token": "sk-ant-oat01-new-fake", "refresh_token": "fake-rotated",
                        "expires_in": 3600, "account": {"uuid": "acct-fake", "email_address": "a@example.invalid"}}),
            )
            .into_response()
        }
    }))
    .await;
    let mut meta = json!({"type": "claude", "access_token": "sk-ant-oat01-old-fake", "refresh_token": "fake-refresh",
        "expired": "2099-01-01T00:00:00Z", "account_uuid": "acct-fake", "email": "a@example.invalid",
        "claude_device_ids": ["b".repeat(64)]});
    if let Some(action) = rule {
        meta["request_scoped_errors"] = json!([{"status": 401, "match": ["token expired"], "action": action}]);
    }
    std::fs::write(dir.join("claude.json"), meta.to_string()).unwrap();
    let mut credential =
        Credential::from_file(&dir, &dir.join("claude.json"), meta.as_object().unwrap().clone()).unwrap();
    credential.attributes.insert("base_url".into(), upstream_url.clone());
    let oauth = cliproxy_internal::providers::oauth::OAuth::with_endpoints(
        wreq::Client::new(),
        &format!("{token_url}/token"),
        &format!("{token_url}/profile"),
        &format!("{token_url}/roles"),
    );
    let rt = runtime(
        &dir,
        "",
        vec![credential],
        executors(ClaudeExecutor::new(&upstream_url).unwrap().with_oauth(oauth)),
    );
    (rt, upstream_url, m, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_401_a_rule_matches_is_never_refreshed() {
    for (action, cools, code) in [
        ("stop", false, "request_scoped"),
        ("stop-and-cooldown", true, "force_cooldown"),
    ] {
        let (rt, _, m, dir) = oauth_login(&format!("rule-{action}"), Some(action)).await;
        let url = app(&rt).await;
        let revision = rt.store().get("claude.json").unwrap().revision;
        let (status, _, body) = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
        assert_eq!(status, 401, "{action}: {body}");
        assert_eq!(
            calls(&m),
            ["/v1/messages sk-ant-oat01-old-fake"],
            "{action}: no refresh and no retry"
        );
        assert_eq!(
            rt.store().get("claude.json").unwrap().revision,
            revision,
            "{action}: no credential write"
        );
        assert_eq!(!rt.store().cooldowns("claude.json").is_empty(), cools, "{action}");
        let records = usage(&rt, 1).await;
        assert_eq!(records.len(), 1, "{action}: {records:?}");
        assert_eq!(records[0]["fail"]["status_code"], 401);
        assert_eq!(records[0]["fail"]["code"], code, "{action}: {:?}", records[0]["fail"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Control: without a rule, a refused token is refreshed once and the request retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_401_without_a_rule_refreshes_once() {
    let (rt, _, m, dir) = oauth_login("no-rule", None).await;
    let url = app(&rt).await;
    let (status, _, body) = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
    assert_eq!(status, 200, "{body}");
    let seen: Vec<String> = calls(&m)
        .iter()
        .map(|c| c.split(' ').next().unwrap().to_owned())
        .collect();
    assert_eq!(seen, ["/v1/messages", "/token", "/profile", "/v1/messages"]);
    let records = usage(&rt, 2).await;
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(records.iter().all(|r| r["fail"].get("code").is_none()));
    let _ = std::fs::remove_dir_all(&dir);
}

fn epoch_in(d: Duration) -> String {
    (SystemTime::now() + d)
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string()
}

/// The Anthropic headers of a local 429, by name.
fn unified(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = headers
        .iter()
        .filter(|(n, _)| n.as_str().starts_with("anthropic-ratelimit-unified-"))
        .map(|(n, v)| (n.as_str().to_owned(), v.to_str().unwrap().to_owned()))
        .collect();
    out.sort();
    out
}

fn retry_after(headers: &HeaderMap) -> u64 {
    headers["retry-after"].to_str().unwrap().parse().unwrap()
}

/// A local cooldown 429 on the Claude route: its retry time in the message and the
/// `Retry-After` header.
fn assert_local_cooldown(status: u16, headers: &HeaderMap, body: &str, label: &str) {
    assert_eq!(status, 429, "{label}: {body}");
    let v: Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["type"], "error", "{label}: {body}");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("cooling down"), "{label}: {message}");
    assert!(
        message.contains(" (retry after "),
        "{label}: the retry delay: {message}"
    );
    assert!(
        !message.contains(" (reset after "),
        "{label}: the local delay is no reset: {message}"
    );
    assert!(retry_after(headers) > 0, "{label}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_cooldown_429_replays_only_the_rejected_quota_evidence() {
    let dir = auth_dir("unified");
    let reset = epoch_in(Duration::from_secs(1800));
    let sent = vec![
        ("anthropic-ratelimit-unified-status", "rejected".to_owned()),
        ("anthropic-ratelimit-unified-5h-status", "rejected".to_owned()),
        ("anthropic-ratelimit-unified-5h-reset", reset.clone()),
        ("anthropic-ratelimit-unified-5h-utilization", "1.0".to_owned()),
        ("anthropic-ratelimit-unified-7d-status", "allowed".to_owned()),
        ("anthropic-ratelimit-unified-7d-utilization", "0.42".to_owned()),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour".to_owned(),
        ),
        ("anthropic-ratelimit-unified-reset", reset.clone()),
        // Not quota evidence: never replayed.
        ("request-id", "req_secret_trace".to_owned()),
        ("anthropic-organization-id", "org-secret".to_owned()),
        ("x-secret", "nope".to_owned()),
    ];
    let reply = sent.clone();
    let (upstream_url, m) = mock(move |_, _| {
        error(
            429,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"limit reached"}}"#,
            reply.clone(),
        )
    })
    .await;
    let a = api_key(&dir, "claude-a.json", "sk-fake-a", &upstream_url, json!({}));
    let rt = runtime(
        &dir,
        "",
        vec![a],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;
    let (status, _, _) = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
    assert_eq!(status, 429, "the upstream's own answer");
    let mut want: Vec<(String, String)> = sent
        .iter()
        .filter(|(n, _)| n.starts_with("anthropic-ratelimit-unified-"))
        .map(|(n, v)| (n.to_string(), v.clone()))
        .collect();
    want.sort();
    for stream in [false, true] {
        let (status, headers, body) = post(&url, "/v1/messages", messages(MODEL, "again", stream)).await;
        assert_local_cooldown(status, &headers, &body, &format!("stream {stream}"));
        assert_eq!(
            unified(&headers),
            want,
            "stream {stream}: the provider's quota headers as sent"
        );
        for secret in [
            "request-id",
            "anthropic-organization-id",
            "x-secret",
            "x-api-key",
            "authorization",
        ] {
            assert!(!headers.contains_key(secret), "stream {stream}: {secret} leaked");
        }
        assert!(!body.contains("req_secret_trace") && !body.contains("org-secret"));
    }
    assert_eq!(calls(&m).len(), 1, "the cooling credential is not sent upstream");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Per-minute limits and Cloudflare challenges cool the credential too, but are no
/// subscription quota: their local 429 carries no Anthropic quota headers. Nor does a
/// 429 whose unified status Anthropic reported as allowed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_minute_and_cloudflare_cooldowns_carry_no_quota_headers() {
    let per_minute = r#"{"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed the requests per minute rate limit. Please try again later."}}"#;
    let cloudflare =
        "<html><head><title>Just a moment...</title></head><body>cloudflare challenge-platform</body></html>";
    for (label, status, body, headers) in [
        (
            "per-minute",
            429,
            per_minute,
            vec![
                ("retry-after", "30".to_owned()),
                ("anthropic-ratelimit-unified-status", "allowed".to_owned()),
                ("anthropic-ratelimit-unified-5h-status", "allowed".to_owned()),
            ],
        ),
        ("cloudflare", 403, cloudflare, vec![]),
        (
            "plain 429",
            429,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
            vec![],
        ),
    ] {
        let dir = auth_dir(&format!("no-quota-{}", label.replace(' ', "-")));
        let (upstream_url, _) = mock(move |_, _| error(status, body, headers.clone())).await;
        let a = api_key(&dir, "claude-a.json", "sk-fake-a", &upstream_url, json!({}));
        let rt = runtime(
            &dir,
            "",
            vec![a],
            executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
        );
        let url = app(&rt).await;
        let _ = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
        let (status, headers, body) = post(&url, "/v1/messages", messages(MODEL, "again", false)).await;
        assert_local_cooldown(status, &headers, &body, label);
        assert_eq!(unified(&headers), [], "{label}: no quota headers");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A Fable-only weekly rejection is model-scoped: its evidence answers that model's local
/// 429 only, and a sibling model on the same credential still serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_scoped_quota_evidence_stays_with_its_model() {
    let dir = auth_dir("fable");
    let reset = epoch_in(Duration::from_secs(1200));
    let sent = vec![
        ("anthropic-ratelimit-unified-status", "rejected".to_owned()),
        ("anthropic-ratelimit-unified-7d-status", "allowed".to_owned()),
        ("anthropic-ratelimit-unified-7d-utilization", "0.40".to_owned()),
        ("anthropic-ratelimit-unified-7d_oi-status", "rejected".to_owned()),
        ("anthropic-ratelimit-unified-7d_oi-reset", reset.clone()),
        ("retry-after", "1200".to_owned()),
    ];
    let reply = sent.clone();
    let (upstream_url, _) = mock(move |_, body| {
        if body.contains("claude-fable-5-1") {
            error(
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"weekly limit"}}"#,
                reply.clone(),
            )
        } else {
            ok()
        }
    })
    .await;
    let a = api_key(&dir, "claude-a.json", "sk-fake-a", &upstream_url, json!({}));
    let rt = runtime(
        &dir,
        "",
        vec![a],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;
    let _ = post(&url, "/v1/messages", messages("claude-fable-5-1", "hi", false)).await;
    let (status, headers, body) = post(&url, "/v1/messages", messages("claude-fable-5-1", "again", false)).await;
    assert_local_cooldown(status, &headers, &body, "fable");
    let names: Vec<String> = unified(&headers).into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        names,
        [
            "anthropic-ratelimit-unified-7d-status",
            "anthropic-ratelimit-unified-7d-utilization",
            "anthropic-ratelimit-unified-7d_oi-reset",
            "anthropic-ratelimit-unified-7d_oi-status",
            "anthropic-ratelimit-unified-status",
        ]
    );
    let (status, _, body) = post(&url, "/v1/messages", messages(MODEL, "sibling", false)).await;
    assert_eq!(status, 200, "a sibling model still serves: {body}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// With `save-cooldown-status`, a restart restores the cooldown with its evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_quota_evidence_survives_a_restart() {
    let dir = auth_dir("restart");
    let reset = epoch_in(Duration::from_secs(1500));
    let sent = vec![
        ("anthropic-ratelimit-unified-status", "rejected".to_owned()),
        ("anthropic-ratelimit-unified-7d-status", "rejected".to_owned()),
        ("anthropic-ratelimit-unified-7d-reset", reset.clone()),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day".to_owned(),
        ),
    ];
    let reply = sent.clone();
    let (upstream_url, m) = mock(move |_, _| {
        error(
            429,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"weekly limit"}}"#,
            reply.clone(),
        )
    })
    .await;
    let yaml = "routing:\n  cooldown:\n    save-cooldown-status: true\n";
    let start = |dir: &Path| {
        let a = api_key(dir, "claude-a.json", "sk-fake-a", &upstream_url, json!({}));
        runtime(
            dir,
            yaml,
            vec![a],
            executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
        )
    };
    let rt = start(&dir);
    let url = app(&rt).await;
    let _ = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
    let (_, before, _) = post(&url, "/v1/messages", messages(MODEL, "again", false)).await;
    assert!(!unified(&before).is_empty());
    let saved = std::fs::read_to_string(dir.join("claude-a.cds")).expect("the cooldown is saved");
    assert!(saved.contains("cooldown_signals"), "{saved}");
    assert!(!saved.contains("sk-fake-a"), "no credential in the saved state");
    drop(rt);
    let restarted = start(&dir);
    let url = app(&restarted).await;
    let (status, after, body) = post(&url, "/v1/messages", messages(MODEL, "after restart", false)).await;
    assert_local_cooldown(status, &after, &body, "restart");
    assert_eq!(unified(&after), unified(&before), "the same evidence after a restart");
    assert_eq!(calls(&m).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sol review of #128: a prefixed header that is no provider quota field (credentials,
/// cookies, personal data) is neither replayed nor saved, even beside a rejection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_quota_prefixed_fields_are_never_replayed_or_saved() {
    let dir = auth_dir("non-quota");
    let (upstream_url, _) = mock(|_, _| {
        error(
            429,
            r#"{"error":{"type":"rate_limit_error","message":"quota"}}"#,
            vec![
                ("retry-after", "600".into()),
                ("anthropic-ratelimit-unified-status", "rejected".into()),
                ("anthropic-ratelimit-unified-authorization", "Bearer fake-secret".into()),
                ("anthropic-ratelimit-unified-cookie", "fake-session=private".into()),
                (
                    "anthropic-ratelimit-unified-user-email",
                    "private@example.invalid".into(),
                ),
            ],
        )
    })
    .await;
    let a = api_key(&dir, "claude-a.json", "fake-key", &upstream_url, json!({}));
    let rt = runtime(
        &dir,
        "routing:\n  cooldown:\n    save-cooldown-status: true\n",
        vec![a],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;
    assert_eq!(post(&url, "/v1/messages", messages(MODEL, "first", false)).await.0, 429);
    let (status, headers, body) = post(&url, "/v1/messages", messages(MODEL, "second", false)).await;
    assert_local_cooldown(status, &headers, &body, "non-quota");
    assert_eq!(
        unified(&headers),
        [("anthropic-ratelimit-unified-status".to_owned(), "rejected".to_owned())]
    );
    let saved = std::fs::read_to_string(dir.join("claude-a.cds")).unwrap();
    for secret in ["fake-secret", "fake-session", "private@example.invalid", "fake-key"] {
        assert!(!saved.contains(secret), "{secret} saved: {saved}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sol review of #128: a different account under the same credential ID never answers
/// with its predecessor's quota evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_account_never_replays_its_predecessors_evidence() {
    let dir = auth_dir("replaced");
    let (upstream_url, _) = mock(|key, _| {
        if key == "account-a-key" {
            error(
                429,
                r#"{"error":{"type":"rate_limit_error","message":"quota"}}"#,
                vec![
                    ("retry-after", "600".into()),
                    ("anthropic-ratelimit-unified-status", "rejected".into()),
                    ("anthropic-ratelimit-unified-5h-utilization", "0.92345".into()),
                ],
            )
        } else {
            ok()
        }
    })
    .await;
    let a = api_key(
        &dir,
        "claude-a.json",
        "account-a-key",
        &upstream_url,
        json!({"account_uuid": "account-a"}),
    );
    let rt = runtime(
        &dir,
        "",
        vec![a],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;
    assert_eq!(post(&url, "/v1/messages", messages(MODEL, "a", false)).await.0, 429);
    let (_, headers, _) = post(&url, "/v1/messages", messages(MODEL, "a again", false)).await;
    assert!(!unified(&headers).is_empty(), "account A's own evidence");
    let b = api_key(
        &dir,
        "claude-a.json",
        "account-b-key",
        &upstream_url,
        json!({"account_uuid": "account-b"}),
    );
    rt.store().upsert(b);
    let (status, headers, body) = post(&url, "/v1/messages", messages(MODEL, "b", false)).await;
    assert!(
        unified(&headers).is_empty(),
        "account B got account A's evidence: {status} {:?} {body}",
        unified(&headers)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sol review of #128: what a saved cooldown file restores goes through the same
/// boundary as a live 429. An unbounded name, a non-quota field and a rewritten value
/// are dropped.
#[test]
fn restored_evidence_names_and_values_are_bounded() {
    let long = format!("anthropic-ratelimit-unified-{}", "x".repeat(1_000_000));
    let kept = cliproxy_internal::providers::claude::sanitize_cooldown_signals(
        [
            ("anthropic-ratelimit-unified-status".to_owned(), "rejected".to_owned()),
            (long, "private".to_owned()),
            ("anthropic-ratelimit-unified-cookie".to_owned(), "session".to_owned()),
            (
                "anthropic-ratelimit-unified-representative-claim".to_owned(),
                "\u{fffd}".to_owned(),
            ),
        ]
        .into_iter()
        .collect(),
    );
    assert_eq!(
        kept.into_iter().collect::<Vec<_>>(),
        [("Anthropic-Ratelimit-Unified-Status".to_owned(), "rejected".to_owned())]
    );
}

/// Sol review of #128: a value that is not printable ASCII (invalid UTF-8 here) is
/// dropped, not rewritten into new evidence.
#[test]
fn invalid_text_is_dropped_not_rewritten() {
    let mut h = HeaderMap::new();
    h.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
    h.insert(
        "anthropic-ratelimit-unified-representative-claim",
        axum::http::HeaderValue::from_bytes(b"\xff").unwrap(),
    );
    let kept = cliproxy_internal::providers::claude::rejected_cooldown_signals(&h, b"{}");
    assert!(
        !kept.contains_key("Anthropic-Ratelimit-Unified-Representative-Claim"),
        "{kept:?}"
    );
    assert!(kept.values().all(|v| !v.contains('\u{fffd}')));
}

/// Sol review of #128: a longer credential-wide per-minute cooldown that extends a
/// model's short quota cooldown leaves that model no stale evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_longer_per_minute_window_does_not_inherit_model_evidence() {
    let dir = auth_dir("per-minute-extends");
    let (upstream_url, _) = mock(|_, body| {
        if body.contains("claude-fable-5-1") {
            error(
                429,
                r#"{"error":{"type":"rate_limit_error","message":"weekly limit"}}"#,
                vec![
                    ("retry-after", "30".into()),
                    ("anthropic-ratelimit-unified-status", "rejected".into()),
                    ("anthropic-ratelimit-unified-7d-status", "allowed".into()),
                    ("anthropic-ratelimit-unified-7d_oi-status", "rejected".into()),
                ],
            )
        } else {
            error(
                429,
                r#"{"error":{"type":"rate_limit_error","message":"This request would exceed the requests per minute rate limit. Please try again later."}}"#,
                vec![
                    ("retry-after", "600".into()),
                    ("anthropic-ratelimit-unified-status", "rejected".into()),
                    ("anthropic-ratelimit-unified-5h-status", "rejected".into()),
                ],
            )
        }
    })
    .await;
    let a = api_key(&dir, "claude-a.json", "fake", &upstream_url, json!({}));
    let rt = runtime(
        &dir,
        "",
        vec![a],
        executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
    );
    let url = app(&rt).await;
    assert_eq!(
        post(&url, "/v1/messages", messages("claude-fable-5-1", "a", false))
            .await
            .0,
        429
    );
    let (_, headers, _) = post(&url, "/v1/messages", messages("claude-fable-5-1", "a again", false)).await;
    assert!(!unified(&headers).is_empty(), "the model's own short quota evidence");
    assert_eq!(post(&url, "/v1/messages", messages(MODEL, "b", false)).await.0, 429);
    let (status, headers, body) = post(&url, "/v1/messages", messages("claude-fable-5-1", "c", false)).await;
    assert_local_cooldown(status, &headers, &body, "extended");
    assert!(retry_after(&headers) > 100, "the credential's longer window governs");
    assert!(unified(&headers).is_empty(), "stale evidence: {:?}", unified(&headers));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Control: a token refresh of the same OAuth account keeps its quota evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_same_account_refresh_keeps_its_evidence() {
    let dir = auth_dir("same-account");
    let (upstream_url, _) = mock(|_, _| {
        error(
            429,
            r#"{"error":{"type":"rate_limit_error","message":"quota"}}"#,
            vec![
                ("retry-after", "600".into()),
                ("anthropic-ratelimit-unified-status", "rejected".into()),
                ("anthropic-ratelimit-unified-5h-status", "rejected".into()),
            ],
        )
    })
    .await;
    let login = |token: &str| {
        let meta = json!({"type": "claude", "access_token": token, "account_uuid": "acct-fake",
            "email": "a@example.invalid", "claude_device_ids": ["b".repeat(64)]});
        std::fs::write(dir.join("claude.json"), meta.to_string()).unwrap();
        cliproxy_internal::gateway::testing::local(
            Credential::from_file(&dir, &dir.join("claude.json"), meta.as_object().unwrap().clone()).unwrap(),
        )
    };
    let rt = runtime(
        &dir,
        "",
        vec![login("sk-ant-oat01-first-fake")],
        executors(ClaudeExecutor::new(&upstream_url).unwrap()),
    );
    let url = app(&rt).await;
    assert_eq!(post(&url, "/v1/messages", messages(MODEL, "a", false)).await.0, 429);
    rt.store().upsert(login("sk-ant-oat01-refreshed-fake"));
    let (status, headers, body) = post(&url, "/v1/messages", messages(MODEL, "after refresh", false)).await;
    assert_local_cooldown(status, &headers, &body, "same account");
    assert_eq!(unified(&headers).len(), 2, "{:?}", unified(&headers));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Control: `continue` rules fail over without a refresh, with one usage record per
/// attempt and the rule's code on the failed one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_rules_fail_over_without_refresh() {
    for (action, cools, code) in [
        ("continue", false, "request_scoped"),
        ("continue-and-cooldown", true, "force_cooldown"),
    ] {
        let (rt, upstream_url, m, dir) = oauth_login(&format!("continue-{action}"), Some(action)).await;
        let b = api_key(&dir, "claude-b.json", "fake-funded-key", &upstream_url, json!({}));
        let mut a = (*rt.store().get("claude.json").unwrap()).clone();
        a.metadata.insert("priority".into(), json!(1));
        rt.store().upsert(a);
        rt.store().upsert(b);
        let url = app(&rt).await;
        let (status, _, body) = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
        assert_eq!(status, 200, "{action}: {body}");
        assert_eq!(
            calls(&m),
            ["/v1/messages sk-ant-oat01-old-fake", "/v1/messages fake-funded-key"],
            "{action}"
        );
        assert_eq!(!rt.store().cooldowns("claude.json").is_empty(), cools, "{action}");
        let current = rt.store().get("claude.json").unwrap();
        assert!(!rt.store().tokens_rejected(&current), "{action}");
        let records = usage(&rt, 2).await;
        assert_eq!(records.len(), 2, "{action}: {records:?}");
        let failed: Vec<&Value> = records.iter().filter(|r| r["failed"] == true).collect();
        assert_eq!(failed.len(), 1, "{action}");
        assert_eq!(failed[0]["fail"]["status_code"], 401);
        assert_eq!(failed[0]["fail"]["code"], code, "{action}");
        assert!(
            records
                .iter()
                .filter(|r| r["failed"] == false)
                .all(|r| r["fail"].get("code").is_none())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The documented rate-limit headers a 429 test upstream sends, and what must not leak.
fn rate_limited_headers(rejected: bool) -> Vec<(&'static str, String)> {
    let mut sent = vec![
        ("anthropic-ratelimit-requests-limit", "50".to_owned()),
        ("anthropic-ratelimit-requests-remaining", "0".to_owned()),
        ("anthropic-ratelimit-requests-reset", "2026-12-09T00:00:30Z".to_owned()),
        (
            "anthropic-ratelimit-unified-status",
            if rejected { "rejected" } else { "allowed" }.to_owned(),
        ),
        ("anthropic-ratelimit-unified-5h-utilization", "1.0".to_owned()),
        ("retry-after", "120".to_owned()),
        ("set-cookie", "session=fake-private".to_owned()),
        ("request-id", "req_fake_private".to_owned()),
        (
            "anthropic-ratelimit-unified-user-email",
            "private@example.invalid".to_owned(),
        ),
    ];
    if rejected {
        sent.push(("anthropic-ratelimit-unified-5h-status", "rejected".to_owned()));
    }
    sent
}

/// The Anthropic rate-limit headers of a response, by name.
fn rate_limit(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = headers
        .iter()
        .filter(|(n, _)| n.as_str().starts_with("anthropic-ratelimit-"))
        .map(|(n, v)| (n.as_str().to_owned(), v.to_str().unwrap().to_owned()))
        .collect();
    out.sort();
    out
}

/// #265 (Go 1256eef2): an upstream 429 that is a rate limit, model- or account-scoped,
/// buffered or streamed, hands the client its documented rate-limit headers under
/// `requests.passthrough-headers`, and nothing without it. The upstream `Retry-After`,
/// cookies, request IDs and unknown prefixed names never reach the client, and the
/// message is the upstream's own, with no local retry delay. An entitlement refusal is
/// no rate limit and hands none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_429_forwards_only_its_documented_rate_limit_headers() {
    const LIMITED: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limit reached. Your quota will reset after 2h."}}"#;
    const FAST: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Fast request rejected: usage credits are required for fast mode"}}"#;
    for (label, body, rejected, forwarded) in [
        ("model-scoped", LIMITED, false, true),
        ("account-scoped", LIMITED, true, true),
        ("entitlement", FAST, false, false),
    ] {
        for passthrough in [false, true] {
            let dir = auth_dir(&format!("ordinary-429-{label}-{passthrough}"));
            let sent = rate_limited_headers(rejected);
            let reply = sent.clone();
            let (upstream_url, m) = mock(move |_, _| error(429, body, reply.clone())).await;
            let a = api_key(&dir, "claude-a.json", "sk-fake-a", &upstream_url, json!({}));
            // Cooling off: every request reaches the upstream and gets its own answer.
            let rt = runtime(
                &dir,
                &format!(
                    "requests: {{passthrough-headers: {passthrough}}}\nrouting: {{cooldown: {{disable-cooling: true}}}}\n"
                ),
                vec![a],
                executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
            );
            let url = app(&rt).await;
            let mut want: Vec<(String, String)> = sent
                .iter()
                .filter(|(n, _)| n.starts_with("anthropic-ratelimit-") && !n.ends_with("-user-email"))
                .map(|(n, v)| (n.to_string(), v.clone()))
                .collect();
            want.sort();
            if !(passthrough && forwarded) {
                want.clear();
            }
            for stream in [false, true] {
                let case = format!("{label} passthrough {passthrough} stream {stream}");
                let (status, headers, text) = post(&url, "/v1/messages", messages(MODEL, "hi", stream)).await;
                assert_eq!(status, 429, "{case}: {text}");
                assert_eq!(rate_limit(&headers), want, "{case}");
                for leaked in ["retry-after", "set-cookie", "request-id"] {
                    assert!(!headers.contains_key(leaked), "{case}: {leaked} leaked");
                }
                let v: Value = serde_json::from_str(&text).unwrap();
                let message = v["error"]["message"].as_str().unwrap();
                assert_eq!(
                    message,
                    serde_json::from_str::<Value>(body).unwrap()["error"]["message"],
                    "{case}"
                );
                assert!(!message.contains("retry after"), "{case}: no local delay: {message}");
            }
            if passthrough {
                // Every client format gets the same headers for the same failure.
                let chat = json!({"model": MODEL, "messages": [{"role": "user", "content": "hi"}]});
                let (status, headers, _) = post(&url, "/v1/chat/completions", chat).await;
                assert_eq!(status, 429, "{label}");
                assert_eq!(rate_limit(&headers), want, "{label}: chat completions");
                assert!(!headers.contains_key("retry-after"), "{label}");
            }
            assert_eq!(
                calls(&m).len(),
                if passthrough { 3 } else { 2 },
                "{label}: no retry, no failover"
            );
            assert!(
                rt.store().cooldowns("claude-a.json").is_empty(),
                "{label}: cooling is off"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// #265: once the pool is exhausted, the local cooldown 429 is the routing's answer. It
/// carries the local `Retry-After` and the `retry after` delay, replays only retained
/// rejected quota evidence (never the documented per-request headers of the 429 that
/// caused it), with or without passthrough, buffered or streamed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exhausted_pool_answers_with_its_local_retry_delay() {
    for passthrough in [false, true] {
        let dir = auth_dir(&format!("exhausted-{passthrough}"));
        // Each account reports its own limit: the answer must carry the last one's.
        let reply = |key: &str| {
            let mut sent = rate_limited_headers(true);
            sent[0].1 = if key == "sk-fake-a" { "50" } else { "60" }.to_owned();
            sent
        };
        let (upstream_url, m) = mock(move |key, _| {
            error(
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limit reached. Your quota will reset after 2h."}}"#,
                reply(key),
            )
        })
        .await;
        let a = api_key(
            &dir,
            "claude-a.json",
            "sk-fake-a",
            &upstream_url,
            json!({"priority": 1}),
        );
        let b = api_key(&dir, "claude-b.json", "sk-fake-b", &upstream_url, json!({}));
        let rt = runtime(
            &dir,
            &format!("requests: {{passthrough-headers: {passthrough}}}\n"),
            vec![a, b],
            executors(ClaudeExecutor::new("http://127.0.0.1:1").unwrap()),
        );
        let url = app(&rt).await;
        let (status, first, _) = post(&url, "/v1/messages", messages(MODEL, "hi", false)).await;
        assert_eq!(status, 429, "the last credential's own answer");
        assert_eq!(
            calls(&m),
            ["/v1/messages sk-fake-a", "/v1/messages sk-fake-b"],
            "both credentials were tried"
        );
        assert!(!first.contains_key("retry-after"));
        let mut want: Vec<(String, String)> = reply("sk-fake-b")
            .into_iter()
            .filter(|(n, _)| n.starts_with("anthropic-ratelimit-") && !n.ends_with("-user-email"))
            .map(|(n, v)| (n.to_owned(), v))
            .collect();
        want.sort();
        if !passthrough {
            want.clear();
        }
        assert_eq!(rate_limit(&first), want, "passthrough {passthrough}");
        for stream in [false, true] {
            let case = format!("passthrough {passthrough} stream {stream}");
            let (status, headers, body) = post(&url, "/v1/messages", messages(MODEL, "again", stream)).await;
            assert_local_cooldown(status, &headers, &body, &case);
            assert!(
                body.contains("reset after 2h."),
                "{case}: the upstream's wording: {body}"
            );
            let names: Vec<String> = rate_limit(&headers).into_iter().map(|(n, _)| n).collect();
            assert_eq!(
                names,
                [
                    "anthropic-ratelimit-unified-5h-status",
                    "anthropic-ratelimit-unified-5h-utilization",
                    "anthropic-ratelimit-unified-status",
                ],
                "{case}: the retained evidence only"
            );
            for leaked in ["set-cookie", "request-id"] {
                assert!(!headers.contains_key(leaked), "{case}: {leaked} leaked");
            }
        }
        assert_eq!(calls(&m).len(), 2, "the cooling pool is not sent upstream");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
