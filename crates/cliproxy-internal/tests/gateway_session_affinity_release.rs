//! `DELETE /v8/management/routing/session-affinity` (#254): client -> cliproxy-rs ->
//! loopback mock Anthropic upstream, three fake Claude API keys under fill-first with
//! session affinity, a private `auth-dir`, and the real management router.
//!
//! A binding is observed by routing: a session bound to a key keeps it after another
//! key gets a higher priority, and a released session moves to the higher-priority key.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use cliproxy_internal::config::Config;
use cliproxy_internal::gateway::management::{self, Management, Options};
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::ClaudeExecutor;
use cliproxy_internal::runtime::Runtime;
use serde_json::{Value, json};
use tokio::sync::watch;

const MANAGEMENT_KEY: &str = "fake-management-key";
const S: &str = "6f0e8a51-3c2d-4b7a-9e10-2a4b6c8d0e1f";
const T: &str = "0b5e1c2d-7a3f-4e9b-8c10-5d6e7f8a9b0c";
const V: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";

/// Holds every call of one key until opened, counting arrivals.
struct Gate {
    key: Mutex<Option<String>>,
    arrived: watch::Sender<usize>,
    open: watch::Sender<bool>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            key: Mutex::new(None),
            arrived: watch::Sender::new(0),
            open: watch::Sender::new(false),
        })
    }

    fn hold(&self, key: &str) {
        *self.key.lock().unwrap() = Some(key.to_owned());
        self.open.send_replace(false);
        self.arrived.send_replace(0);
    }

    /// Waits for `calls` held calls; fails instead of hanging when they go elsewhere.
    async fn wait_for(&self, calls: usize) {
        let mut arrived = self.arrived.subscribe();
        let wait = arrived.wait_for(|n| *n >= calls);
        if tokio::time::timeout(std::time::Duration::from_secs(30), wait)
            .await
            .is_err()
        {
            panic!("{} of {calls} held calls arrived", *self.arrived.borrow());
        }
    }

    fn release(&self) {
        *self.key.lock().unwrap() = None;
        self.open.send_replace(true);
    }
}

/// Answers every call with a message whose ID names the key that served it.
async fn mock(gate: Arc<Gate>) -> String {
    let app = axum::Router::new().fallback(move |req: Request| {
        let gate = gate.clone();
        async move {
            let key = req
                .headers()
                .get("x-api-key")
                .or_else(|| req.headers().get("authorization"))
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .trim_start_matches("Bearer ")
                .to_owned();
            if gate.key.lock().unwrap().as_deref() == Some(key.as_str()) {
                let mut open = gate.open.subscribe();
                gate.arrived.send_modify(|n| *n += 1);
                open.wait_for(|o| *o).await.unwrap();
            }
            let body = json!({"id": format!("msg_{key}"), "type": "message", "role": "assistant", "model": "claude-opus-4-6", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}});
            let mut response = (StatusCode::OK, body.to_string()).into_response();
            response
                .headers_mut()
                .insert("content-type", "application/json".parse().unwrap());
            response
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("affinity-release-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("auth")).unwrap();
    dir
}

struct Server {
    rt: Arc<Runtime>,
    url: String,
    gate: Arc<Gate>,
}

/// Keys `sk-fake-a`, `sk-fake-b` and `sk-fake-c`, fill-first, affinity as given.
async fn start(name: &str, affinity: bool) -> Server {
    let dir = dir(name);
    let gate = Gate::new();
    let upstream = mock(gate.clone()).await;
    let keys: String = ["a", "b", "c"]
        .iter()
        .map(|k| format!("  - api-key: sk-fake-{k}\n    base-url: {upstream}\n"))
        .collect();
    let path = dir.join("config.yaml");
    std::fs::write(
        &path,
        format!(
            "api-keys: [client-key]\nauth-dir: {}\nrouting:\n  strategy: fill-first\n  session-affinity: {affinity}\nclaude-api-key:\n{keys}",
            dir.join("auth").display()
        ),
    )
    .unwrap();
    let config = Config::load(&path).unwrap();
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
    let state = Management::with_options(
        rt.clone(),
        path,
        Options {
            management_password: Some(MANAGEMENT_KEY.into()),
            auth_dir: Some(dir.join("auth")),
            log_dir: Some(dir.join("logs")),
            ..Default::default()
        },
    );
    let app = cliproxy_internal::gateway::app(rt.clone(), management::router(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap()
    });
    Server { rt, url, gate }
}

/// A request's identity: a Claude Code session (with an optional subagent), a prompt
/// cache key on a conversation, or none (matched by its messages).
#[derive(Clone, Copy)]
enum Who<'a> {
    Session(&'a str),
    Agent(&'a str, &'a str),
    PromptCache(&'a str, &'a str),
    Messages(&'a str),
}

impl Server {
    fn id(&self, key: &str) -> String {
        let key = format!("sk-fake-{key}");
        self.rt
            .store()
            .snapshot()
            .into_iter()
            .find(|c| c.attributes.get("api_key") == Some(&key))
            .unwrap()
            .id
            .clone()
    }

    fn auth_index(&self, key: &str) -> String {
        let id = self.id(key);
        cliproxy_internal::config::credentials::auth_index(&self.rt.store().get(&id).unwrap())
    }

    /// Gives `key` the highest priority. Bindings stay.
    fn prefer(&self, key: &str) {
        let preferred = format!("sk-fake-{key}");
        for c in self.rt.store().snapshot() {
            let mut c = (*c).clone();
            let priority = if c.attributes.get("api_key") == Some(&preferred) {
                "1"
            } else {
                "0"
            };
            c.attributes.insert("priority".into(), priority.into());
            self.rt.store().upsert(c);
        }
    }

    /// Sends one request and returns the key that served it.
    async fn send(&self, who: Who<'_>) -> String {
        let mut body =
            json!({"model": "claude-opus-4-6", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]});
        let mut request = cliproxy_internal::net::Client::new()
            .post(format!("{}/v1/messages", self.url))
            .header("x-api-key", "client-key")
            .header("content-type", "application/json");
        match who {
            Who::Session(session) => request = request.header("x-claude-code-session-id", session),
            Who::Agent(session, agent) => {
                request = request
                    .header("x-claude-code-session-id", session)
                    .header("x-claude-code-agent-id", agent)
            }
            Who::PromptCache(key, conversation) => {
                body["prompt_cache_key"] = json!(key);
                body["conversation"] = json!(conversation);
            }
            Who::Messages(text) => body["messages"][0]["content"] = json!(text),
        }
        let response = request.body(body.to_string()).send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, 200, "{text}");
        let answer: Value = serde_json::from_str(&text).unwrap();
        let id = answer["id"].as_str().unwrap();
        id.strip_prefix("msg_sk-fake-").unwrap_or(id).to_owned()
    }

    async fn release(&self, query: &str) -> (u16, Value) {
        self.management(
            &format!("/v8/management/routing/session-affinity{query}"),
            Some(MANAGEMENT_KEY),
        )
        .await
    }

    async fn management(&self, route: &str, key: Option<&str>) -> (u16, Value) {
        let mut request = cliproxy_internal::net::Client::new().delete(format!("{}{route}", self.url));
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
}

fn removed(cache: u64, lcp: u64) -> Value {
    json!({"removed": cache + lcp, "cache_removed": cache, "lcp_removed": lcp, "active": true})
}

fn counts(answer: &Value) -> Value {
    json!({
        "removed": answer["removed"],
        "cache_removed": answer["cache_removed"],
        "lcp_removed": answer["lcp_removed"],
        "active": answer["active"],
    })
}

/// A released session (named by the client's own ID) moves to the preferred key and
/// binds there; another session and the released session's subagent keep their key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_released_session_moves_and_rebinds_while_other_sessions_stay() {
    let server = start("session", true).await;
    server.prefer("b");
    assert_eq!(server.send(Who::Session(S)).await, "b");
    assert_eq!(server.send(Who::Session(T)).await, "b");
    assert_eq!(server.send(Who::Agent(S, "worker")).await, "b");
    server.prefer("a");
    assert_eq!(server.send(Who::Session(S)).await, "b", "bound");

    let (status, answer) = server.release(&format!("?session_id={S}")).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["status"], "ok");
    assert_eq!(answer["session_id"], S);
    assert_eq!(counts(&answer), removed(1, 0), "{answer}");

    assert_eq!(server.send(Who::Session(S)).await, "a", "released");
    assert_eq!(server.send(Who::Session(T)).await, "b", "another session stays");
    assert_eq!(
        server.send(Who::Agent(S, "worker")).await,
        "b",
        "the subagent has its own binding"
    );
    // The released session bound again, under its prefixed key.
    server.prefer("c");
    assert_eq!(server.send(Who::Session(S)).await, "a", "bound again");
    let (_, answer) = server.release(&format!("?session_id=claude:{S}")).await;
    assert_eq!(counts(&answer), removed(1, 0), "{answer}");
    assert_eq!(server.send(Who::Session(S)).await, "c");
    // Releasing what is not bound removes nothing.
    let (status, answer) = server.release("?session_id=unknown-session").await;
    assert_eq!(status, 200);
    assert_eq!(counts(&answer), removed(0, 0), "{answer}");
}

/// A prompt-cache session and its conversation alias share one binding: releasing the
/// alias releases every prompt-cache key bound with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_a_conversation_alias_releases_its_prompt_cache_sessions() {
    let server = start("alias", true).await;
    server.prefer("b");
    assert_eq!(server.send(Who::PromptCache("pck-1", "conv-1")).await, "b");
    server.prefer("a");
    // A new prompt-cache key on the same conversation joins its binding.
    assert_eq!(server.send(Who::PromptCache("pck-2", "conv-1")).await, "b");
    assert_eq!(server.send(Who::PromptCache("pck-1", "conv-1")).await, "b");

    let (_, answer) = server.release("?session_id=conv-1").await;
    assert_eq!(counts(&answer), removed(1, 0), "{answer}");
    assert_eq!(server.send(Who::PromptCache("pck-2", "conv-1")).await, "a");
    assert_eq!(server.send(Who::PromptCache("pck-1", "conv-1")).await, "a");
    // The prompt-cache key names the same binding.
    server.prefer("c");
    let (_, answer) = server.release("?session_id=pck:pck-1").await;
    assert_eq!(counts(&answer), removed(1, 0), "{answer}");
    assert_eq!(server.send(Who::PromptCache("pck-1", "conv-1")).await, "c");
}

/// A request in flight when its session is released finishes on its key and does not
/// bind the session to it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_in_flight_request_does_not_restore_a_released_session() {
    let server = Arc::new(start("in-flight-session", true).await);
    server.prefer("b");
    assert_eq!(server.send(Who::Session(S)).await, "b");
    server.prefer("a");
    server.gate.hold("sk-fake-b");
    let running = tokio::spawn({
        let server = server.clone();
        async move { server.send(Who::Session(S)).await }
    });
    server.gate.wait_for(1).await;
    let (_, answer) = server.release(&format!("?session_id={S}")).await;
    assert_eq!(counts(&answer), removed(1, 0), "{answer}");
    server.gate.release();
    assert_eq!(running.await.unwrap(), "b", "finished on its key");
    assert_eq!(server.send(Who::Session(S)).await, "a", "not bound to b again");
}

/// Releasing a credential frees every session and message-matched conversation bound
/// to it, including requests in flight, and leaves other credentials' bindings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_released_credential_frees_its_sessions_and_conversations() {
    let server = Arc::new(start("credential", true).await);
    server.prefer("c");
    assert_eq!(server.send(Who::Session(V)).await, "c");
    assert_eq!(server.send(Who::Messages("other conversation")).await, "c");
    server.prefer("b");
    assert_eq!(server.send(Who::Session(S)).await, "b");
    assert_eq!(server.send(Who::Session(T)).await, "b");
    assert_eq!(server.send(Who::Messages("conversation")).await, "b");
    server.prefer("a");
    assert_eq!(server.send(Who::Messages("conversation")).await, "b", "bound");

    // One session and one conversation are in flight on b during the release.
    server.gate.hold("sk-fake-b");
    let running: Vec<_> = [Who::Session(S), Who::Messages("conversation")]
        .into_iter()
        .map(|who| {
            let server = server.clone();
            tokio::spawn(async move { server.send(who).await })
        })
        .collect();
    server.gate.wait_for(2).await;
    let index = server.auth_index("b");
    let (status, answer) = server.release(&format!("?auth_index={index}")).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["auth_index"], index.as_str());
    assert_eq!(counts(&answer), removed(2, 1), "{answer}");
    server.gate.release();
    for running in running {
        assert_eq!(running.await.unwrap(), "b", "finished on its key");
    }

    assert_eq!(server.send(Who::Session(S)).await, "a");
    assert_eq!(server.send(Who::Session(T)).await, "a");
    assert_eq!(
        server.send(Who::Messages("conversation")).await,
        "a",
        "the in-flight success did not bind the conversation to b again"
    );
    assert_eq!(
        server.send(Who::Session(V)).await,
        "c",
        "another credential's session stays"
    );
    assert_eq!(
        server.send(Who::Messages("other conversation")).await,
        "c",
        "another credential's conversation stays"
    );
    // An `auth_index` the credential no longer has (a file replaced since the lookup)
    // releases nothing.
    assert_eq!(
        server
            .rt
            .store()
            .release_credential_affinity(&server.id("c"), "stale-index"),
        None
    );
    assert_eq!(server.send(Who::Session(V)).await, "c", "kept");
    // By name (the credential ID), now with nothing bound.
    let (status, answer) = server.release(&format!("?name={}", server.id("b"))).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["auth_index"], index.as_str());
    assert_eq!(counts(&answer), removed(0, 0), "{answer}");
}

/// Parameter rules, management authentication, the v8-only route, and session
/// affinity turned off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_route_validates_its_target_and_requires_the_management_key() {
    let server = start("rules", true).await;
    let index = server.auth_index("a");
    let both = format!("?session_id={S}&auth_index={index}");
    let mismatched = format!("?auth_index={index}&name=other");
    for (query, status, error) in [
        ("", 400, "session_id, auth_index, or name is required"),
        (
            both.as_str(),
            400,
            "specify either session_id or credential (auth_index/name), not both",
        ),
        ("?session_id=", 400, "invalid session_id"),
        ("?session_id=%01", 400, "invalid session_id"),
        ("?auth_index=&name=", 400, "auth_index or name must not be empty"),
        ("?auth_index=missing", 404, "auth not found"),
        ("?name=missing", 404, "auth not found"),
        (mismatched.as_str(), 404, "auth not found"),
    ] {
        let (got, answer) = server.release(query).await;
        assert_eq!((got, &answer), (status, &json!({ "error": error })), "{query}");
    }

    server.prefer("b");
    assert_eq!(server.send(Who::Session(S)).await, "b");
    server.prefer("a");
    let route = format!("/v8/management/routing/session-affinity?session_id={S}");
    let (status, _) = server.management(&route, None).await;
    assert_eq!(status, 401);
    let (status, _) = server.management(&route, Some("wrong-key")).await;
    assert_eq!(status, 401);
    let (status, _) = server
        .management(
            &format!("/v0/management/routing/session-affinity?session_id={S}"),
            Some(MANAGEMENT_KEY),
        )
        .await;
    assert_eq!(status, 404, "v8 only");
    assert_eq!(server.send(Who::Session(S)).await, "b", "nothing released");

    let off = start("rules-off", false).await;
    let (status, answer) = off.release(&format!("?session_id={S}")).await;
    assert_eq!(status, 200);
    assert_eq!(
        answer,
        json!({"status": "ok", "session_id": S, "removed": 0, "cache_removed": 0, "lcp_removed": 0, "active": false})
    );
    let (status, answer) = off.release("?auth_index=missing").await;
    assert_eq!((status, answer), (404, json!({"error": "auth not found"})));
}
