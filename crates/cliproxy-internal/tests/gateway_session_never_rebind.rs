//! `routing.session-affinity-rebind-on: never` (#97) and its per-model form
//! `session-affinity-rebind-on-models` (#255): client -> cliproxy-rs -> loopback
//! mock Anthropic upstream, two fake Claude API keys, private `auth-dir`s, under a
//! network-denied runtime.
//!
//! A bound session never moves to the other key: an upstream failure reaches the
//! client as the bound key's own error, retry rounds retry only the bound key, and while
//! the bound key is cooling or removed the client gets `session_auth_unavailable`
//! naming no account. The default policy keeps moving the session.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use cliproxy_internal::config::Config;
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use serde_json::json;

const OK: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
const LIMIT: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
const BROKEN: &str = r#"{"type":"error","error":{"type":"api_error","message":"upstream broke"}}"#;
const SESSION: &str = "6f0e8a51-3c2d-4b7a-9e10-2a4b6c8d0e1f";

/// The upstream key of every call, in order.
type Calls = Arc<Mutex<Vec<String>>>;

/// The statuses `sk-fake-a` answers with, in order; the last one repeats.
type Statuses = Arc<Mutex<Vec<u16>>>;

fn statuses(first: &[u16]) -> Statuses {
    Arc::new(Mutex::new(first.to_vec()))
}

fn set(a: &Statuses, next: &[u16]) {
    *a.lock().unwrap() = next.to_vec();
}

/// A mock where `sk-fake-a` answers with the statuses in `a` (200; 429 with a one-hour
/// reset; 500 without a hint) and `sk-fake-b` always succeeds.
async fn mock(a: Statuses) -> (String, Calls) {
    let calls: Calls = Arc::default();
    let seen = calls.clone();
    let app = axum::Router::new().fallback(move |req: Request| {
        let (seen, a) = (seen.clone(), a.clone());
        async move {
            let key = req
                .headers()
                .get("x-api-key")
                .or_else(|| req.headers().get("authorization"))
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .trim_start_matches("Bearer ")
                .to_owned();
            seen.lock().unwrap().push(key.clone());
            let status = if key == "sk-fake-a" {
                let mut a = a.lock().unwrap();
                if a.len() > 1 { a.remove(0) } else { a[0] }
            } else {
                200
            };
            let body = match status {
                200 => OK,
                429 => LIMIT,
                _ => BROKEN,
            };
            let mut response = (StatusCode::from_u16(status).unwrap(), body).into_response();
            response
                .headers_mut()
                .insert("content-type", "application/json".parse().unwrap());
            if status == 429 {
                response.headers_mut().insert("retry-after", "3600".parse().unwrap());
            }
            response
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, calls)
}

fn auth_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("never-rebind-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Two keys under fill-first with affinity on; `sk-fake-a` takes precedence.
fn config(dir: &Path, upstream: &str, routing: &str) -> Config {
    Config::parse(&format!(
        "api-keys: [client-key]\nauth-dir: {}\nrouting:\n  strategy: fill-first\n  session-affinity: true\n{routing}\
         claude-api-key:\n  - api-key: sk-fake-a\n    base-url: {upstream}\n    priority: 1\n  \
         - api-key: sk-fake-b\n    base-url: {upstream}\n",
        dir.display()
    ))
    .unwrap()
}

async fn start(config: Config) -> (Arc<cliproxy_internal::runtime::Runtime>, String) {
    let credentials = cliproxy_internal::config::credentials::load(&config);
    let executors = Executors {
        claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        meta: Default::default(),
        xai: Default::default(),
    };
    let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
        config,
        credentials,
        executors,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = cliproxy_internal::gateway::app(rt.clone(), axum::Router::new());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (rt, url)
}

struct Reply {
    status: u16,
    retry_after: Option<String>,
    body: String,
}

async fn post(url: &str, session: Option<&str>) -> Reply {
    post_to(url, "/v1/messages", session).await
}

async fn post_to(url: &str, path: &str, session: Option<&str>) -> Reply {
    post_model(url, path, "claude-opus-4-6", session).await
}

async fn post_model(url: &str, path: &str, model: &str, session: Option<&str>) -> Reply {
    let body = json!({"model": model, "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]});
    let mut request = cliproxy_internal::net::Client::new()
        .post(format!("{url}{path}"))
        .header("x-api-key", "client-key")
        .header("content-type", "application/json");
    if let Some(session) = session {
        request = request.header("x-claude-code-session-id", session);
    }
    let response = request.body(body.to_string()).send().await.unwrap();
    Reply {
        status: response.status().as_u16(),
        retry_after: response
            .headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap().to_owned()),
        body: response.text().await.unwrap(),
    }
}

/// The refusal names neither key nor any credential ID or label.
fn assert_anonymous(reply: &Reply, rt: &cliproxy_internal::runtime::Runtime) {
    assert!(reply.body.contains("session_auth_unavailable"), "{}", reply.body);
    assert!(!reply.body.contains("sk-fake"), "{}", reply.body);
    for c in rt.store().snapshot() {
        assert!(!reply.body.contains(&c.id), "{}", reply.body);
        if !c.label.is_empty() {
            assert!(!reply.body.contains(&c.label), "{}", reply.body);
        }
    }
}

/// An exhausted bound key: the client gets that key's own 429, then the refusal with
/// the key's cooldown as `Retry-After`, while another session uses the other key. The
/// default policy moves the session to the other key at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exhausted_bound_account_fails_the_session_instead_of_moving_it() {
    let dir = auth_dir("exhausted");
    let a = statuses(&[200]);
    let (upstream, calls) = mock(a.clone()).await;
    let (rt, url) = start(config(&dir, &upstream, "  session-affinity-rebind-on: never\n")).await;

    assert_eq!(post(&url, Some(SESSION)).await.status, 200);
    set(&a, &[429]);
    let limited = post(&url, Some(SESSION)).await;
    assert_eq!(limited.status, 429, "the bound key's own error: {}", limited.body);
    assert!(limited.body.contains("slow down"), "{}", limited.body);
    let refused = post(&url, Some(SESSION)).await;
    assert_eq!(refused.status, 503, "{}", refused.body);
    assert_anonymous(&refused, &rt);
    let wait: u64 = refused.retry_after.as_deref().expect("Retry-After").parse().unwrap();
    assert!((3000..=3600).contains(&wait), "the bound key's cooldown: {wait}");
    // An OpenAI-shaped route carries the code as `error.code`.
    let chat = post_to(&url, "/v1/chat/completions", Some(SESSION)).await;
    assert_eq!(chat.status, 503, "{}", chat.body);
    assert_anonymous(&chat, &rt);
    let parsed: serde_json::Value = serde_json::from_str(&chat.body).unwrap();
    assert_eq!(parsed["error"]["code"], "session_auth_unavailable", "{}", chat.body);
    assert_eq!(
        *calls.lock().unwrap(),
        ["sk-fake-a", "sk-fake-a"],
        "never the other key"
    );

    // Another session, and a request without one, use the other key.
    assert_eq!(post(&url, Some("another-session")).await.status, 200);
    assert_eq!(post(&url, None).await.status, 200);
    assert_eq!(calls.lock().unwrap()[2..], ["sk-fake-b", "sk-fake-b"]);
    let _ = std::fs::remove_dir_all(&dir);

    let dir = auth_dir("exhausted-default");
    let a = statuses(&[200]);
    let (upstream, calls) = mock(a.clone()).await;
    let (_rt, url) = start(config(&dir, &upstream, "")).await;
    assert_eq!(post(&url, Some(SESSION)).await.status, 200);
    set(&a, &[429]);
    assert_eq!(post(&url, Some(SESSION)).await.status, 200, "default moves the session");
    assert_eq!(*calls.lock().unwrap(), ["sk-fake-a", "sk-fake-a", "sk-fake-b"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With `request-retry`, a transient failure of the bound key is retried on that key
/// alone; without a retry round left, the client gets the key's own error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_rounds_retry_only_the_bound_account() {
    let dir = auth_dir("retry");
    let a = statuses(&[200]);
    let (upstream, calls) = mock(a.clone()).await;
    let routing = "  session-affinity-rebind-on: never\n  retry: {request-retry: 1}\n  \
                   cooldown: {transient-error-cooldown-seconds: -1}\n";
    let (_rt, url) = start(config(&dir, &upstream, routing)).await;
    assert_eq!(post(&url, Some(SESSION)).await.status, 200);
    set(&a, &[500]);
    let failed = post(&url, Some(SESSION)).await;
    assert_eq!(failed.status, 500, "{}", failed.body);
    assert!(failed.body.contains("upstream broke"), "{}", failed.body);
    assert_eq!(
        *calls.lock().unwrap(),
        ["sk-fake-a", "sk-fake-a", "sk-fake-a"],
        "two rounds, both on the bound key"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The retry wait follows the bound key alone: with a ready spare, the next round still
/// waits out the bound key's one-second cooldown and retries it, instead of starting at
/// once and ending on the refusal. Also when `max-retry-credentials: 1` ends the round
/// right after the bound key's attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_rounds_wait_for_the_bound_account_not_a_spare() {
    for (name, cap) in [("retry-wait", ""), ("retry-wait-capped", ", max-retry-credentials: 1")] {
        let dir = auth_dir(name);
        let a = statuses(&[200]);
        let (upstream, calls) = mock(a.clone()).await;
        let routing = format!(
            "  session-affinity-rebind-on: never\n  retry: {{request-retry: 1, max-retry-interval: 5{cap}}}\n  \
             cooldown: {{transient-error-cooldown-seconds: 1}}\n"
        );
        let (_rt, url) = start(config(&dir, &upstream, &routing)).await;
        assert_eq!(post(&url, Some(SESSION)).await.status, 200);
        set(&a, &[500, 200]);
        let retried = post(&url, Some(SESSION)).await;
        assert_eq!(retried.status, 200, "{name}: {}", retried.body);
        assert_eq!(
            *calls.lock().unwrap(),
            ["sk-fake-a", "sk-fake-a", "sk-fake-a"],
            "{name}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A removed bound key refuses the session (without `Retry-After`) until the binding
/// expires one TTL after the last request the key served; then the session starts
/// again on the remaining key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_bound_account_fails_the_session_until_the_pin_expires() {
    let dir = auth_dir("removed");
    let a = statuses(&[200]);
    let (upstream, calls) = mock(a.clone()).await;
    let routing = "  session-affinity-rebind-on: never\n  session-affinity-ttl: 1s\n";
    let (rt, url) = start(config(&dir, &upstream, routing)).await;
    assert_eq!(post(&url, Some(SESSION)).await.status, 200);
    let remaining: Vec<_> = rt
        .store()
        .snapshot()
        .iter()
        .filter(|c| c.attributes.get("api_key").map(String::as_str) == Some("sk-fake-b"))
        .map(|c| cliproxy_internal::credential::Credential::clone(c))
        .collect();
    assert_eq!(remaining.len(), 1);
    rt.store().reconcile(remaining);

    let refused = post(&url, Some(SESSION)).await;
    assert_eq!(refused.status, 503, "{}", refused.body);
    assert_anonymous(&refused, &rt);
    assert_eq!(refused.retry_after, None);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(post(&url, Some(SESSION)).await.status, 200, "the pin expired");
    assert_eq!(*calls.lock().unwrap(), ["sk-fake-a", "sk-fake-b"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// #255: with `session-affinity-rebind-on-models`, a session on a listed model is kept
/// on its key and refused while that key is cooling, with a message naming the setting;
/// the same session on an unlisted model moves to the other key as by default.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_model_never_moves_while_unlisted_models_do() {
    let dir = auth_dir("models");
    let a = statuses(&[200]);
    let (upstream, calls) = mock(a.clone()).await;
    let routing = "  session-affinity-rebind-on-models: [Claude-Opus-4-6]\n";
    let (rt, url) = start(config(&dir, &upstream, routing)).await;
    let (listed, unlisted) = ("claude-opus-4-6", "claude-sonnet-4-6");
    for model in [listed, unlisted] {
        assert_eq!(post_model(&url, "/v1/messages", model, Some(SESSION)).await.status, 200);
    }
    set(&a, &[429]);
    let limited = post_model(&url, "/v1/messages", listed, Some(SESSION)).await;
    assert_eq!(limited.status, 429, "the bound key's own error: {}", limited.body);
    let refused = post_model(&url, "/v1/messages", listed, Some(SESSION)).await;
    assert_eq!(refused.status, 503, "{}", refused.body);
    assert_anonymous(&refused, &rt);
    assert!(
        refused.body.contains("session-affinity-rebind-on-models"),
        "{}",
        refused.body
    );
    assert!(refused.retry_after.is_some());
    let moved = post_model(&url, "/v1/messages", unlisted, Some(SESSION)).await;
    assert_eq!(moved.status, 200, "an unlisted model moves: {}", moved.body);
    assert_eq!(
        post_model(&url, "/v1/messages", unlisted, Some(SESSION)).await.status,
        200
    );
    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls[..3], ["sk-fake-a"; 3], "{calls:?}");
    assert_eq!(calls[calls.len() - 2..], ["sk-fake-b"; 2], "{calls:?}");
    assert_eq!(
        calls.iter().filter(|k| *k == "sk-fake-b").count(),
        2,
        "the listed session never reached sk-fake-b; the unlisted one moved there: {calls:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
